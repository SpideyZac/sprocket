//! Lowers the lossless syntax tree to the AST. Total: missing pieces become `Error` nodes or empty names.

use std::cell::Cell;

use crate::ast::*;
use crate::diag::Diagnostic;
use crate::lexer::{Span, Token, TokenKind as T};
use crate::parser;
use crate::syntax::{NodeKind as N, SyntaxNode};

/// Parses and lowers in one step.
pub fn parse_module(src: &str) -> (Module, Vec<Diagnostic>) {
    let (root, diags) = parser::parse(src);
    (lower(src, &root), diags)
}

pub fn lower(src: &str, root: &SyntaxNode) -> Module {
    let cx = Cx {
        src,
        next_expr: Cell::new(0),
    };
    let items = root.nodes().filter_map(|n| cx.item(n)).collect();
    Module {
        items,
        expr_count: cx.next_expr.get(),
    }
}

struct Cx<'a> {
    src: &'a str,
    next_expr: Cell<u32>,
}

impl Cx<'_> {
    fn text(&self, token: &Token) -> &str {
        &self.src[token.span.clone()]
    }

    fn ident(&self, node: &SyntaxNode) -> Ident {
        match node.token(T::Ident) {
            Some(t) => Ident {
                name: self.text(t).to_string(),
                span: t.span.clone(),
            },
            None => {
                let end = node.span().end;
                Ident {
                    name: String::new(),
                    span: end..end,
                }
            }
        }
    }

    fn item(&self, node: &SyntaxNode) -> Option<Item> {
        let kind = match node.kind {
            N::Import => ItemKind::Import(
                node.token(T::Str)
                    .map(|t| unescape(&self.src[t.span.start + 1..t.span.end - 1]))
                    .unwrap_or_default(),
            ),
            N::Fn => ItemKind::Fn(FnDecl {
                interrupt: node
                    .nodes()
                    .find(|n| n.kind == N::Interrupt)
                    .map(|n| self.ident(n)),
                ret: self.ty(node),
                name: self.ident(node),
                params: node
                    .nodes()
                    .find(|n| n.kind == N::ParamList)
                    .map(|list| list.nodes().map(|p| self.param(p)).collect())
                    .unwrap_or_default(),
                body: self.block(node.nodes().find(|n| n.kind == N::Block), node),
            }),
            N::Struct => ItemKind::Struct(StructDecl {
                name: self.ident(node),
                fields: node
                    .nodes()
                    .filter(|n| n.kind == N::Field)
                    .map(|f| self.param(f))
                    .collect(),
            }),
            N::Enum => ItemKind::Enum(EnumDecl {
                name: self.ident(node),
                variants: node
                    .nodes()
                    .filter(|n| n.kind == N::Variant)
                    .map(|v| Variant {
                        name: self.ident(v),
                        value: v.nodes().find(|n| n.kind.is_expr()).map(|e| self.expr(e)),
                    })
                    .collect(),
            }),
            N::Bits => ItemKind::Bits(BitsDecl {
                name: self.ident(node),
                backing: self.ty(node),
                fields: node
                    .nodes()
                    .filter(|n| n.kind == N::BitField)
                    .map(|f| BitField {
                        access: if f.token(T::KwReadonly).is_some() {
                            FieldAccess::ReadOnly
                        } else if f.token(T::KwWriteonly).is_some() {
                            FieldAccess::WriteOnly
                        } else {
                            FieldAccess::ReadWrite
                        },
                        ty: self.ty(f),
                        name: self.ident(f),
                        width: f.nodes().find(|n| n.kind.is_expr()).map(|e| self.expr(e)),
                    })
                    .collect(),
            }),
            N::VarDecl => ItemKind::Global(self.var_decl(node)),
            _ => return None,
        };
        let attrs = node
            .nodes()
            .filter(|n| n.kind == N::Attr)
            .filter_map(|a| {
                let kind = match a.tokens().next()?.kind {
                    T::KwInline => AttrKind::Inline,
                    T::KwNoinline => AttrKind::Noinline,
                    T::KwHot => AttrKind::Hot,
                    T::KwCold => AttrKind::Cold,
                    T::KwOptimize => AttrKind::Optimize(self.ident(a)),
                    T::KwFastRam => AttrKind::FastRam,
                    T::KwSram => AttrKind::Sram,
                    T::Ident => {
                        let n = a
                            .nodes()
                            .find(|n| n.kind == N::Literal)
                            .and_then(|l| l.token(T::Int))
                            .and_then(|t| parse_int(self.text(t)));
                        match self.text(a.tokens().next()?) {
                            "test" => AttrKind::Test,
                            "cycles" => AttrKind::Budget(BudgetKind::Cycles, n),
                            "bytes" => AttrKind::Budget(BudgetKind::Bytes, n),
                            _ => AttrKind::Bank(n),
                        }
                    }
                    _ => return None,
                };
                Some(Attr {
                    kind,
                    span: a.span(),
                })
            })
            .collect();
        Some(Item {
            public: node.token(T::KwPublic).is_some(),
            attrs,
            kind,
            span: node.span(),
        })
    }

    /// Field, parameter, or anything else shaped `T name [N]...`.
    fn param(&self, node: &SyntaxNode) -> Param {
        Param {
            ty: self.declared_type(node),
            name: self.ident(node),
            is_const: node.token(T::KwConst).is_some(),
        }
    }

    /// The node's type child with any C array declarators after the name applied.
    fn declared_type(&self, node: &SyntaxNode) -> Type {
        let dims: Vec<Option<Expr>> = node
            .nodes()
            .filter(|n| n.kind == N::ArraySuffix)
            .map(|s| {
                s.nodes()
                    .any(|n| n.kind.is_expr())
                    .then(|| self.expr_child(s, 0))
            })
            .collect();
        let mut ty = self.ty(node);
        let end = node
            .nodes()
            .filter(|n| n.kind == N::ArraySuffix)
            .last()
            .map_or(ty.span.end, |s| s.span().end);
        for len in dims.into_iter().rev() {
            ty = Type {
                span: ty.span.start..end,
                kind: TypeKind::Array(Box::new(ty), len.map(Box::new)),
            };
        }
        ty
    }

    /// The first type child of `parent`.
    fn ty(&self, parent: &SyntaxNode) -> Type {
        match parent.nodes().find(|n| n.kind.is_type()) {
            Some(node) => self.type_node(node),
            None => {
                let at = parent.span().start;
                Type {
                    kind: TypeKind::Error,
                    span: at..at,
                }
            }
        }
    }

    fn type_node(&self, node: &SyntaxNode) -> Type {
        let kind = match node.kind {
            N::PointerType => TypeKind::Pointer(Box::new(self.ty(node))),
            N::ArrayType => return self.declared_type(node),
            N::IoType => TypeKind::Io(Box::new(self.ty(node))),
            _ => match node.tokens().next() {
                Some(t) if t.kind == T::KwVoid => TypeKind::Void,
                Some(t) => TypeKind::Named(self.text(t).to_string()),
                None => TypeKind::Error,
            },
        };
        Type {
            kind,
            span: node.span(),
        }
    }

    fn var_decl(&self, node: &SyntaxNode) -> VarDecl {
        VarDecl {
            is_const: node.token(T::KwConst).is_some(),
            ty: self.declared_type(node),
            name: self.ident(node),
            init: node
                .nodes()
                .find(|n| n.kind.is_expr())
                .map(|e| self.expr(e)),
            at: node
                .nodes()
                .find(|n| n.kind == N::Placement)
                .map(|p| self.expr_child(p, 0)),
        }
    }

    fn block(&self, node: Option<&SyntaxNode>, parent: &SyntaxNode) -> Block {
        match node {
            Some(node) => Block {
                stmts: self.stmt_list(node),
                span: node.span(),
            },
            None => {
                let end = parent.span().end;
                Block {
                    stmts: Vec::new(),
                    span: end..end,
                }
            }
        }
    }

    fn stmt_list(&self, node: &SyntaxNode) -> Vec<Stmt> {
        node.nodes()
            .filter(|n| n.kind.is_stmt() || n.kind == N::Error)
            .map(|n| self.stmt(n))
            .collect()
    }

    /// The `i`th statement child, or an error statement if parsing gave up before it.
    fn stmt_child(&self, node: &SyntaxNode, i: usize) -> Box<Stmt> {
        Box::new(match node.nodes().filter(|n| n.kind.is_stmt()).nth(i) {
            Some(n) => self.stmt(n),
            None => {
                let end = node.span().end;
                Stmt {
                    kind: StmtKind::Error,
                    span: end..end,
                }
            }
        })
    }

    fn stmt(&self, node: &SyntaxNode) -> Stmt {
        let kind = match node.kind {
            N::Block => StmtKind::Block(self.block(Some(node), node)),
            N::VarDecl => StmtKind::Var(self.var_decl(node)),
            N::ExprStmt => StmtKind::Expr(self.expr_child(node, 0)),
            N::Assign => StmtKind::Assign {
                target: self.expr_child(node, 0),
                op: node.tokens().find_map(|t| assign_op(t.kind)).flatten(),
                value: self.expr_child(node, 1),
            },
            N::IncDec => StmtKind::IncDec {
                target: self.expr_child(node, 0),
                inc: node.token(T::PlusPlus).is_some(),
            },
            N::If => StmtKind::If {
                cond: self.expr_child(node, 0),
                then: self.stmt_child(node, 0),
                els: node.token(T::KwElse).map(|_| self.stmt_child(node, 1)),
            },
            N::While => StmtKind::While {
                cond: self.expr_child(node, 0),
                body: self.stmt_child(node, 0),
            },
            N::DoWhile => StmtKind::DoWhile {
                body: self.stmt_child(node, 0),
                cond: self.expr_child(node, 0),
            },
            N::For => {
                let part = |kind| node.nodes().find(|n| n.kind == kind);
                let sub_stmt = |kind| {
                    part(kind)
                        .and_then(|p| p.nodes().find(|n| n.kind.is_stmt()))
                        .map(|s| Box::new(self.stmt(s)))
                };
                StmtKind::For {
                    init: sub_stmt(N::ForInit),
                    cond: part(N::ForCond)
                        .and_then(|p| p.nodes().find(|n| n.kind.is_expr()))
                        .map(|e| self.expr(e)),
                    step: sub_stmt(N::ForStep),
                    body: self.stmt_child(node, 0),
                }
            }
            N::Switch => StmtKind::Switch {
                scrutinee: self.expr_child(node, 0),
                cases: node
                    .nodes()
                    .filter(|n| n.kind == N::Case)
                    .map(|c| Case {
                        patterns: c
                            .nodes()
                            .filter(|n| n.kind.is_expr())
                            .map(|e| self.expr(e))
                            .collect(),
                        body: self.stmt_list(c),
                        span: c.span(),
                    })
                    .collect(),
            },
            N::Break => StmtKind::Break,
            N::Continue => StmtKind::Continue,
            N::Return => StmtKind::Return(
                node.nodes()
                    .find(|n| n.kind.is_expr())
                    .map(|e| self.expr(e)),
            ),
            _ => StmtKind::Error,
        };
        Stmt {
            kind,
            span: node.span(),
        }
    }

    /// The `i`th expression child, or an error expression if parsing gave up before it.
    fn expr_child(&self, node: &SyntaxNode, i: usize) -> Expr {
        match node.nodes().filter(|n| n.kind.is_expr()).nth(i) {
            Some(n) => self.expr(n),
            None => {
                let end = node.span().end;
                self.new_expr(ExprKind::Error, end..end)
            }
        }
    }

    fn new_expr(&self, kind: ExprKind, span: Span) -> Expr {
        let id = ExprId(self.next_expr.get());
        self.next_expr.set(id.0 + 1);
        Expr { id, kind, span }
    }

    fn expr(&self, node: &SyntaxNode) -> Expr {
        let span = node.span();
        let boxed = |i| Box::new(self.expr_child(node, i));
        let kind = match node.kind {
            N::Literal => {
                let t = node.tokens().next().expect("literal has a token");
                match t.kind {
                    T::Int => parse_int(self.text(t)).map_or(ExprKind::Error, ExprKind::Int),
                    T::Str => ExprKind::Str(unescape(&self.src[t.span.start + 1..t.span.end - 1])),
                    T::KwTrue => ExprKind::Bool(true),
                    _ => ExprKind::Bool(false),
                }
            }
            N::Name => ExprKind::Name(self.ident(node).name),
            N::Paren => self.expr_child(node, 0).kind,
            N::Unary => {
                let op = match node.tokens().next().map(|t| t.kind) {
                    Some(T::Minus) => UnaryOp::Neg,
                    Some(T::Bang) => UnaryOp::Not,
                    Some(T::Tilde) => UnaryOp::BitNot,
                    Some(T::Amp) => UnaryOp::AddrOf,
                    _ => UnaryOp::Deref,
                };
                ExprKind::Unary(op, boxed(0))
            }
            N::Binary => match node.tokens().find_map(|t| bin_op(t.kind)) {
                Some(op) => ExprKind::Binary(op, boxed(0), boxed(1)),
                None => ExprKind::Error,
            },
            N::Ternary => ExprKind::Ternary(boxed(0), boxed(1), boxed(2)),
            N::Call => ExprKind::Call(
                boxed(0),
                node.nodes()
                    .find(|n| n.kind == N::ArgList)
                    .map(|args| {
                        args.nodes()
                            .filter(|n| n.kind.is_expr())
                            .map(|e| self.expr(e))
                            .collect()
                    })
                    .unwrap_or_default(),
            ),
            N::Index => ExprKind::Index(boxed(0), boxed(1)),
            N::FieldAccess => ExprKind::Field(boxed(0), self.ident(node)),
            N::Cast => ExprKind::Cast(self.ty(node), boxed(0)),
            N::InitList => ExprKind::InitList(
                node.nodes()
                    .filter(|n| n.kind.is_expr())
                    .map(|e| self.expr(e))
                    .collect(),
            ),
            N::Designator => ExprKind::Designated(self.ident(node), boxed(0)),
            _ => ExprKind::Error,
        };
        self.new_expr(kind, span)
    }
}

/// `Some(None)` for plain `=`, `Some(Some(op))` for compound assignment.
fn assign_op(kind: T) -> Option<Option<BinOp>> {
    Some(match kind {
        T::Eq => None,
        T::PlusEq => Some(BinOp::Add),
        T::MinusEq => Some(BinOp::Sub),
        T::StarEq => Some(BinOp::Mul),
        T::SlashEq => Some(BinOp::Div),
        T::PercentEq => Some(BinOp::Rem),
        T::AmpEq => Some(BinOp::BitAnd),
        T::PipeEq => Some(BinOp::BitOr),
        T::CaretEq => Some(BinOp::BitXor),
        T::ShlEq => Some(BinOp::Shl),
        T::ShrEq => Some(BinOp::Shr),
        _ => return None,
    })
}

fn bin_op(kind: T) -> Option<BinOp> {
    use BinOp::*;
    Some(match kind {
        T::PipePipe => Or,
        T::AmpAmp => And,
        T::Pipe => BitOr,
        T::Caret => BitXor,
        T::Amp => BitAnd,
        T::EqEq => Eq,
        T::BangEq => Ne,
        T::Lt => Lt,
        T::Gt => Gt,
        T::LtEq => Le,
        T::GtEq => Ge,
        T::Shl => Shl,
        T::Shr => Shr,
        T::Plus => Add,
        T::Minus => Sub,
        T::Star => Mul,
        T::Slash => Div,
        T::Percent => Rem,
        _ => return None,
    })
}

pub fn parse_int(text: &str) -> Option<u64> {
    let digits: String = text.chars().filter(|&c| c != '_').collect();
    let lower = digits.to_ascii_lowercase();
    if let Some(hex) = lower.strip_prefix("0x") {
        u64::from_str_radix(hex, 16).ok()
    } else if let Some(bin) = lower.strip_prefix("0b") {
        u64::from_str_radix(bin, 2).ok()
    } else {
        lower.parse().ok()
    }
}

/// Decodes escapes in a string literal body the lexer already validated.
fn unescape(body: &str) -> String {
    let mut out = String::with_capacity(body.len());
    let mut chars = body.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('0') => out.push('\0'),
            Some(other) => out.push(other),
            None => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Parses, checks the tree reproduces `src` exactly, then lowers.
    fn parse_checked(src: &str) -> (Module, Vec<Diagnostic>) {
        let (root, diags) = parser::parse(src);
        assert_eq!(root.text(src), src, "syntax tree is not lossless");
        (lower(src, &root), diags)
    }

    fn parse_ok(src: &str) -> Module {
        let (module, diags) = parse_checked(src);
        assert!(diags.is_empty(), "{diags:#?}");
        module
    }

    fn first_error(src: &str) -> Diagnostic {
        let (_, diags) = parse_checked(src);
        diags.into_iter().next().expect("expected a diagnostic")
    }

    fn fn_body(module: &Module) -> &[Stmt] {
        match &module.items.last().unwrap().kind {
            ItemKind::Fn(f) => &f.body.stmts,
            other => panic!("not a fn: {other:?}"),
        }
    }

    /// Renders an expression fully parenthesized to check precedence.
    fn show(e: &Expr) -> String {
        match &e.kind {
            ExprKind::Int(v) => v.to_string(),
            ExprKind::Name(n) => n.clone(),
            ExprKind::Binary(op, l, r) => format!("({} {op:?} {})", show(l), show(r)),
            ExprKind::Unary(op, x) => format!("({op:?} {})", show(x)),
            ExprKind::Cast(ty, x) => format!("(cast {:?} {})", ty.kind, show(x)),
            ExprKind::Ternary(c, t, f) => format!("({} ? {} : {})", show(c), show(t), show(f)),
            ExprKind::Call(f, args) => {
                let args: Vec<_> = args.iter().map(show).collect();
                format!("{}({})", show(f), args.join(", "))
            }
            ExprKind::Field(x, f) => format!("{}.{}", show(x), f.name),
            ExprKind::Index(x, i) => format!("{}[{}]", show(x), show(i)),
            other => format!("{other:?}"),
        }
    }

    fn expr_of(src: &str) -> String {
        let module = parse_ok(&format!("void f() {{ x = {src}; }}"));
        match &fn_body(&module)[0].kind {
            StmtKind::Assign { value, .. } => show(value),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn spec_game_loop() {
        let src = r#"
            import "player.spk";

            // entry point
            void main() {
                Player player = player_new(80, 72);
                while (true) {
                    wait_vblank();
                    u8 pad = joypad_read(); /* buttons */
                    player_update(&player, pad);
                    sprite_draw(player_sprite(&player), player.x, player.y);
                }
            }
            "#;
        let module = parse_ok(src);
        assert_eq!(module.items[0].kind, ItemKind::Import("player.spk".into()));
        let body = fn_body(&module);
        assert!(matches!(body[0].kind, StmtKind::Var(_)));
        assert!(matches!(body[1].kind, StmtKind::While { .. }));
        assert_eq!(&src[module.items[1].span.clone()][..9], "void main");
    }

    #[test]
    fn items() {
        let module = parse_ok(
            "public struct Player { u8 x; u8 y; i8 vx; u8 trail[4]; }
             enum Dir { Up, Down = 4, Left, }
             const u8 MAX_ENEMIES = 8;
             u8 table[3] = {1, 2, 3};
             public u16 add(u16 a, u8* b) { return a + *b; }",
        );
        assert_eq!(module.items.len(), 5);
        assert!(module.items[0].public);
        let ItemKind::Struct(s) = &module.items[0].kind else {
            panic!()
        };
        assert!(matches!(s.fields[3].ty.kind, TypeKind::Array(..)));
        let ItemKind::Enum(e) = &module.items[1].kind else {
            panic!()
        };
        assert_eq!(e.variants.len(), 3);
        assert!(matches!(
            e.variants[1].value.as_ref().unwrap().kind,
            ExprKind::Int(4)
        ));
        let ItemKind::Global(g) = &module.items[2].kind else {
            panic!()
        };
        assert!(g.is_const);
        let ItemKind::Fn(f) = &module.items[4].kind else {
            panic!()
        };
        assert!(matches!(f.params[1].ty.kind, TypeKind::Pointer(_)));
    }

    #[test]
    fn nested_arrays_are_c_declarators() {
        let module = parse_ok("u8 grid[4][8];");
        let ItemKind::Global(g) = &module.items[0].kind else {
            panic!()
        };
        let TypeKind::Array(inner, len) = &g.ty.kind else {
            panic!()
        };
        assert_eq!(len.as_ref().unwrap().kind, ExprKind::Int(4));
        assert!(matches!(&inner.kind, TypeKind::Array(_, Some(l)) if l.kind == ExprKind::Int(8)));
        let module = parse_ok("u8 t[][2] = {{1, 2}};");
        let ItemKind::Global(g) = &module.items[0].kind else {
            panic!()
        };
        assert!(matches!(&g.ty.kind, TypeKind::Array(inner, None)
            if matches!(inner.kind, TypeKind::Array(_, Some(_)))));
    }

    #[test]
    fn precedence() {
        assert_eq!(expr_of("1 + 2 * 3"), "(1 Add (2 Mul 3))");
        assert_eq!(expr_of("a - b - c"), "((a Sub b) Sub c)");
        assert_eq!(expr_of("a << 1 + b"), "(a Shl (1 Add b))");
        assert_eq!(expr_of("a & b == c"), "(a BitAnd (b Eq c))");
        assert_eq!(expr_of("a || b && c"), "(a Or (b And c))");
        assert_eq!(expr_of("-a * !b"), "((Neg a) Mul (Not b))");
        assert_eq!(expr_of("c ? a : b ? d : e"), "(c ? a : (b ? d : e))");
        assert_eq!(expr_of("f(a, b)[2].x"), "f(a, b)[2].x");
        assert_eq!(expr_of("(a + b) * c"), "((a Add b) Mul c)");
    }

    #[test]
    fn casts_only_for_builtin_types() {
        assert_eq!(expr_of("(u8)y + 1"), "((cast Named(\"u8\") y) Add 1)");
        assert_eq!(expr_of("(fix8_8)y"), "(cast Named(\"fix8_8\") y)");
        assert_eq!(expr_of("(y) - 1"), "(y Sub 1)");
    }

    #[test]
    fn statements() {
        let module = parse_ok(
            "void f() {
                for (u8 i = 0; i < 10; i++) { total += i; }
                for (;;) break;
                do { x--; } while (x != 0);
                if (a) b(); else if (c) d(); else { e(); }
                switch (dir) {
                    case Up, Down: y = 1;
                    case Left: x = 2; break;
                    default: return;
                }
                u8* p = &x;
                *p = 3;
            }",
        );
        let body = fn_body(&module);
        assert_eq!(body.len(), 7);
        let StmtKind::For {
            init, cond, step, ..
        } = &body[0].kind
        else {
            panic!()
        };
        assert!(matches!(init.as_deref().unwrap().kind, StmtKind::Var(_)));
        assert!(cond.is_some());
        assert!(matches!(
            step.as_deref().unwrap().kind,
            StmtKind::IncDec { inc: true, .. }
        ));
        let StmtKind::For {
            init, cond, step, ..
        } = &body[1].kind
        else {
            panic!()
        };
        assert!(init.is_none() && cond.is_none() && step.is_none());
        let StmtKind::If { els, .. } = &body[3].kind else {
            panic!()
        };
        assert!(matches!(
            els.as_deref().unwrap().kind,
            StmtKind::If { els: Some(_), .. }
        ));
        let StmtKind::Switch { cases, .. } = &body[4].kind else {
            panic!()
        };
        assert_eq!(cases[0].patterns.len(), 2);
        assert_eq!(cases[1].body.len(), 2);
        assert!(cases[2].patterns.is_empty());
        assert!(matches!(body[5].kind, StmtKind::Var(_)));
        assert!(matches!(body[6].kind, StmtKind::Assign { op: None, .. }));
    }

    #[test]
    fn assignment_in_condition() {
        let diag = first_error("void f() { if (a = b) {} }");
        assert_eq!(diag.message, "assignment is not allowed in a condition");
        assert_eq!(diag.help.as_deref(), Some("use `==` to compare"));
    }

    #[test]
    fn attributes() {
        let module = parse_ok(
            "public inline hot u8 f() { return 1; }
             optimize(size) noinline cold void g() {}
             fast_ram u8 x;
             interrupt(vblank) optimize ( speed ) void h() {}
             sram bank(3) u8 y;",
        );
        let attrs: Vec<Vec<String>> = module
            .items
            .iter()
            .map(|i| {
                i.attrs
                    .iter()
                    .map(|a| match &a.kind {
                        AttrKind::Optimize(goal) => format!("optimize({})", goal.name),
                        AttrKind::Bank(n) => format!("bank({n:?})"),
                        k => k.keyword().to_string(),
                    })
                    .collect()
            })
            .collect();
        assert_eq!(
            attrs,
            [
                vec!["inline", "hot"],
                vec!["optimize(size)", "noinline", "cold"],
                vec!["fast_ram"],
                vec!["optimize(speed)"],
                vec!["sram", "bank(Some(3))"],
            ]
        );
        assert!(module.items[0].public);
        assert_eq!(module.items[1].attrs[0].span, 52..66);
        let ItemKind::Fn(h) = &module.items[3].kind else {
            panic!()
        };
        assert_eq!(h.interrupt.as_ref().unwrap().name, "vblank");
        assert_eq!(
            first_error("optimize size void f() {}").message,
            "expected `(`, found `size`"
        );
        assert_eq!(
            first_error("optimize() void f() {}").message,
            "expected `size` or `speed`, found `)`"
        );
    }

    #[test]
    fn interrupt_handlers() {
        let module = parse_ok(
            "public interrupt(vblank) void tick() {}
             interrupt ( timer ) void t() {}
             void main() {}",
        );
        let names: Vec<Option<&str>> = module
            .items
            .iter()
            .map(|i| match &i.kind {
                ItemKind::Fn(f) => f.interrupt.as_ref().map(|n| n.name.as_str()),
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(names, [Some("vblank"), Some("timer"), None]);
        assert!(module.items[0].public);
        for src in [
            "interrupt(vblank) u8 x;",
            "interrupt(vblank) struct S { u8 a; }",
        ] {
            let diag = first_error(src);
            assert_eq!(diag.message, "only functions can be interrupt handlers");
            assert_eq!(diag.span, 0..9);
        }
        assert_eq!(
            first_error("interrupt vblank void f() {}").message,
            "expected `(`, found `vblank`"
        );
    }

    #[test]
    fn public_import_is_an_error() {
        let diag = first_error("public import \"a.spk\";");
        assert_eq!(diag.message, "`public` cannot apply to an `import`");
        assert_eq!(diag.span, 0..6);
    }

    #[test]
    fn arrow_explained_and_recovered_as_field() {
        let (module, diags) = parse_checked("void f() { p->x = 1; }");
        assert_eq!(diags[0].message, "`->` is not Sprocket syntax");
        let StmtKind::Assign { target, .. } = &fn_body(&module)[0].kind else {
            panic!()
        };
        assert_eq!(show(target), "p.x");
    }

    #[test]
    fn deep_nesting_is_an_error_not_a_stack_overflow() {
        let deep = [
            format!("u8 x = {}1{};", "(".repeat(5000), ")".repeat(5000)),
            format!("u8 x = {}1;", "1 + ".repeat(20000)),
            format!("u8 x = p{};", "[0]".repeat(20000)),
            format!("u8{} p;", "*".repeat(20000)),
            format!("u8 a{};", "[1]".repeat(20000)),
            format!("void f() {}{}", "{".repeat(20000), "}".repeat(20000)),
            format!("u8 x = {}1{};", "{".repeat(20000), "}".repeat(20000)),
        ];
        for src in &deep {
            let (_, diags) = parse_checked(src);
            let messages: Vec<_> = diags.iter().map(|d| d.message.as_str()).collect();
            assert_eq!(messages, ["nesting is too deep; the limit is 128 levels"]);
        }
        parse_ok(&format!("u8 x = {}1;", "1 + ".repeat(100)));
    }

    #[test]
    fn missing_semicolon_points_after_previous_token() {
        let src = "void f() { u8 x = 1\n u8 y = 2; }";
        let (module, diags) = parse_checked(src);
        assert_eq!(diags.len(), 1);
        assert_eq!(diags[0].message, "expected `;`, found `u8`");
        assert_eq!(diags[0].span, 19..19);
        assert_eq!(fn_body(&module).len(), 2);
    }

    #[test]
    fn recovers_and_reports_multiple_errors() {
        let src = "void f() { u8 x = ; u8 y = 2; y = ) ; }
             u8 g() { return 1; }
             @
             struct S { u8 a; }";
        let (module, diags) = parse_checked(src);
        let messages: Vec<_> = diags.iter().map(|d| d.message.as_str()).collect();
        assert_eq!(
            messages,
            [
                "expected an expression, found `;`",
                "expected an expression, found `)`",
                "unexpected character `@`",
            ]
        );
        assert_eq!(module.items.len(), 3);
    }

    #[test]
    fn lossless_on_broken_input() {
        for src in [
            "",
            "   // only a comment\n",
            "void f( { if (x = ) } }} struct",
            "u8 x = \"unterminated",
            "enum E { A = , B } import ; @@ public",
            "void f() { switch (x) { y; case 1: } for (;; ) do while",
            "void f() { (u8 + ; ++x; a ? b; }",
        ] {
            let (root, _) = parser::parse(src);
            assert_eq!(root.text(src), src);
        }
    }

    #[test]
    fn every_prefix_parses_losslessly() {
        let src = r#"import "a.spk";
            public struct P { u8 x; u8 t[2]; }
            enum D { Up = 1, Down }
            const u8 N = (u8)300;
            void main() {
                P p = {1, {2, 3}};
                for (u8 i = 0; i < N; i++) { p.x += f(i)[0] ? -i : ~i; }
                switch (d) { case Up, Down: break; default: return; }
                do { *q = &p; } while (a != b && c);
            }"#;
        for end in (0..=src.len()).filter(|&i| src.is_char_boundary(i)) {
            let prefix = &src[..end];
            let (root, _) = parser::parse(prefix);
            assert_eq!(root.text(prefix), prefix);
            lower(prefix, &root);
        }
    }

    #[test]
    fn literals() {
        assert_eq!(expr_of("0xFF + 0b1_0 + 1_000"), "((255 Add 2) Add 1000)");
        let diag = first_error("void f() { x = 99999999999999999999999; }");
        assert_eq!(diag.message, "integer literal is too large");
    }
}
