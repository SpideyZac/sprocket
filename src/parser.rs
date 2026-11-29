use crate::ast::*;
use crate::diag::Diagnostic;
use crate::lexer::{self, Span, Token, TokenKind as T};

pub fn parse(src: &str) -> (Module, Vec<Diagnostic>) {
    let (tokens, lex_errors) = lexer::lex(src);
    let mut p = Parser {
        src,
        tokens: tokens.into_iter().filter(|t| !t.kind.is_trivia()).collect(),
        pos: 0,
        diags: lex_errors.into_iter().map(Diagnostic::from).collect(),
    };
    let module = p.module();
    p.diags.sort_by_key(|d| d.span.start);
    (module, p.diags)
}

/// Marker that a diagnostic was already reported; the caller recovers.
struct Reported;

type PResult<T> = Result<T, Reported>;

struct Parser<'a> {
    src: &'a str,
    tokens: Vec<Token>,
    pos: usize,
    diags: Vec<Diagnostic>,
}

impl Parser<'_> {
    fn kind_at(&self, n: usize) -> Option<T> {
        self.tokens.get(self.pos + n).map(|t| t.kind)
    }

    fn peek(&self) -> Option<T> {
        self.kind_at(0)
    }

    fn at(&self, kind: T) -> bool {
        self.peek() == Some(kind)
    }

    fn span(&self) -> Span {
        match self.tokens.get(self.pos) {
            Some(t) => t.span.clone(),
            None => self.src.len()..self.src.len(),
        }
    }

    fn prev_end(&self) -> usize {
        self.pos
            .checked_sub(1)
            .map_or(0, |i| self.tokens[i].span.end)
    }

    fn text(&self) -> &str {
        self.tokens
            .get(self.pos)
            .map_or("", |t| &self.src[t.span.clone()])
    }

    fn bump(&mut self) -> Token {
        let t = self.tokens[self.pos].clone();
        self.pos += 1;
        t
    }

    fn eat(&mut self, kind: T) -> bool {
        let found = self.at(kind);
        if found {
            self.pos += 1;
        }
        found
    }

    fn error<X>(&mut self, diag: Diagnostic) -> PResult<X> {
        // The lexer already reported this token.
        if !self.at(T::Error) {
            self.diags.push(diag);
        }
        Err(Reported)
    }

    fn found(&self) -> String {
        match self.peek() {
            None => "end of file".into(),
            Some(_) => format!("`{}`", self.text()),
        }
    }

    fn expect(&mut self, kind: T, what: &str) -> PResult<Span> {
        if self.at(kind) {
            return Ok(self.bump().span);
        }
        let msg = format!("expected {what}, found {}", self.found());
        if kind == T::Semi && self.pos > 0 {
            // Act as if the `;` were there, so the next line still parses normally.
            let end = self.prev_end();
            self.diags
                .push(Diagnostic::error(msg, end..end).with_help("add `;` here"));
            return Ok(end..end);
        }
        self.error(Diagnostic::error(msg, self.span()))
    }

    fn ident(&mut self, what: &str) -> PResult<Ident> {
        let span = self.expect(T::Ident, what)?;
        Ok(Ident {
            name: self.src[span.clone()].to_string(),
            span,
        })
    }

    /// Skips tokens until just past a `;` or before a `}` or an item start at the current nesting level.
    fn recover_stmt(&mut self) {
        let mut depth = 0usize;
        while let Some(kind) = self.peek() {
            match kind {
                T::LBrace => depth += 1,
                T::RBrace if depth == 0 => return,
                T::RBrace => depth -= 1,
                T::Semi if depth == 0 => {
                    self.pos += 1;
                    return;
                }
                _ => {}
            }
            self.pos += 1;
        }
    }

    fn recover_item(&mut self) {
        let mut depth = 0usize;
        while let Some(kind) = self.peek() {
            match kind {
                T::LBrace => depth += 1,
                T::RBrace => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        self.pos += 1;
                        self.eat(T::Semi);
                        return;
                    }
                }
                T::Semi if depth == 0 => {
                    self.pos += 1;
                    return;
                }
                T::KwImport | T::KwPublic | T::KwStruct | T::KwEnum if depth == 0 => return,
                _ => {}
            }
            self.pos += 1;
        }
    }

    fn module(&mut self) -> Module {
        let mut items = Vec::new();
        while self.peek().is_some() {
            let start = self.pos;
            match self.item() {
                Ok(item) => items.push(item),
                Err(Reported) => {
                    self.recover_item();
                    if self.pos == start {
                        self.pos += 1;
                    }
                }
            }
        }
        Module { items }
    }

    fn item(&mut self) -> PResult<Item> {
        let start = self.span().start;
        let public = self.eat(T::KwPublic);
        let kind = match self.peek() {
            Some(T::KwImport) => {
                self.bump();
                let span = self.expect(T::Str, "a file path string")?;
                let path = unescape(&self.src[span.start + 1..span.end - 1]);
                self.expect(T::Semi, "`;`")?;
                ItemKind::Import(path)
            }
            Some(T::KwStruct) => {
                self.bump();
                let name = self.ident("a struct name")?;
                self.expect(T::LBrace, "`{`")?;
                let mut fields = Vec::new();
                while !self.at(T::RBrace) && self.peek().is_some() {
                    let ty = self.ty()?;
                    let name = self.ident("a field name")?;
                    let ty = self.array_suffix(ty)?;
                    self.expect(T::Semi, "`;`")?;
                    fields.push(Param { ty, name });
                }
                self.expect(T::RBrace, "`}`")?;
                self.eat(T::Semi);
                ItemKind::Struct(StructDecl { name, fields })
            }
            Some(T::KwEnum) => {
                self.bump();
                let name = self.ident("an enum name")?;
                self.expect(T::LBrace, "`{`")?;
                let mut variants = Vec::new();
                while !self.at(T::RBrace) && self.peek().is_some() {
                    let name = self.ident("a variant name")?;
                    let value = if self.eat(T::Eq) {
                        Some(self.expr()?)
                    } else {
                        None
                    };
                    variants.push(Variant { name, value });
                    if !self.eat(T::Comma) {
                        break;
                    }
                }
                self.expect(T::RBrace, "`}`")?;
                self.eat(T::Semi);
                ItemKind::Enum(EnumDecl { name, variants })
            }
            Some(T::KwConst) => ItemKind::Global(self.var_decl()?),
            Some(T::KwVoid | T::Ident) => {
                let ty = self.ty()?;
                let name = self.ident("a name")?;
                if self.at(T::LParen) {
                    ItemKind::Fn(self.fn_rest(ty, name)?)
                } else {
                    ItemKind::Global(self.var_rest(false, ty, name)?)
                }
            }
            _ => {
                let msg = format!("expected an item, found {}", self.found());
                return self.error(Diagnostic::error(msg, self.span()).with_help(
                    "top level allows `import`, `struct`, `enum`, functions, and variables",
                ));
            }
        };
        Ok(Item {
            public,
            kind,
            span: start..self.prev_end(),
        })
    }

    fn fn_rest(&mut self, ret: Type, name: Ident) -> PResult<FnDecl> {
        self.expect(T::LParen, "`(`")?;
        let mut params = Vec::new();
        while !self.at(T::RParen) && self.peek().is_some() {
            let ty = self.ty()?;
            let name = self.ident("a parameter name")?;
            let ty = self.array_suffix(ty)?;
            params.push(Param { ty, name });
            if !self.eat(T::Comma) {
                break;
            }
        }
        self.expect(T::RParen, "`)`")?;
        let body = self.block()?;
        Ok(FnDecl {
            ret,
            name,
            params,
            body,
        })
    }

    fn ty(&mut self) -> PResult<Type> {
        let start = self.span().start;
        let kind = match self.peek() {
            Some(T::KwVoid) => {
                self.bump();
                TypeKind::Void
            }
            Some(T::Ident) => TypeKind::Named(self.ident("a type")?.name),
            _ => {
                let msg = format!("expected a type, found {}", self.found());
                return self.error(Diagnostic::error(msg, self.span()));
            }
        };
        let mut ty = Type {
            kind,
            span: start..self.prev_end(),
        };
        while self.eat(T::Star) {
            ty = Type {
                kind: TypeKind::Pointer(Box::new(ty)),
                span: start..self.prev_end(),
            };
        }
        Ok(ty)
    }

    /// C-style array declarators: `u8 grid[4][8]` is an array of 4 arrays of 8 `u8`.
    fn array_suffix(&mut self, elem: Type) -> PResult<Type> {
        let mut dims = Vec::new();
        while self.eat(T::LBracket) {
            dims.push(self.expr()?);
            self.expect(T::RBracket, "`]`")?;
        }
        let mut ty = elem;
        for len in dims.into_iter().rev() {
            let span = ty.span.start..self.prev_end();
            ty = Type {
                kind: TypeKind::Array(Box::new(ty), Box::new(len)),
                span,
            };
        }
        Ok(ty)
    }

    fn var_decl(&mut self) -> PResult<VarDecl> {
        let is_const = self.eat(T::KwConst);
        let ty = self.ty()?;
        let name = self.ident("a variable name")?;
        self.var_rest(is_const, ty, name)
    }

    fn var_rest(&mut self, is_const: bool, ty: Type, name: Ident) -> PResult<VarDecl> {
        let ty = self.array_suffix(ty)?;
        let init = if self.eat(T::Eq) {
            Some(self.initializer()?)
        } else {
            None
        };
        self.expect(T::Semi, "`;`")?;
        Ok(VarDecl {
            is_const,
            ty,
            name,
            init,
        })
    }

    fn initializer(&mut self) -> PResult<Expr> {
        if !self.at(T::LBrace) {
            return self.expr();
        }
        let start = self.bump().span.start;
        let mut elems = Vec::new();
        while !self.at(T::RBrace) && self.peek().is_some() {
            elems.push(self.initializer()?);
            if !self.eat(T::Comma) {
                break;
            }
        }
        self.expect(T::RBrace, "`}`")?;
        Ok(Expr {
            kind: ExprKind::InitList(elems),
            span: start..self.prev_end(),
        })
    }

    fn block(&mut self) -> PResult<Block> {
        let start = self.expect(T::LBrace, "`{`")?.start;
        let stmts = self.stmts_until(|k| k == T::RBrace);
        self.expect(T::RBrace, "`}`")?;
        Ok(Block {
            stmts,
            span: start..self.prev_end(),
        })
    }

    fn stmts_until(&mut self, end: impl Fn(T) -> bool) -> Vec<Stmt> {
        let mut stmts = Vec::new();
        while let Some(kind) = self.peek() {
            if end(kind) {
                break;
            }
            let start = self.span().start;
            match self.stmt() {
                Ok(stmt) => stmts.push(stmt),
                Err(Reported) => {
                    self.recover_stmt();
                    stmts.push(Stmt {
                        kind: StmtKind::Error,
                        span: start..self.prev_end(),
                    });
                }
            }
        }
        stmts
    }

    /// A statement is a declaration when it starts like a type followed by a name:
    /// `const ...`, `T x`, or `T* x`. So `a * b;` declares `b`; as an expression it would do nothing anyway.
    fn at_decl(&self) -> bool {
        match self.peek() {
            Some(T::KwConst) => true,
            Some(T::Ident) => {
                let mut n = 1;
                while self.kind_at(n) == Some(T::Star) {
                    n += 1;
                }
                self.kind_at(n) == Some(T::Ident)
            }
            _ => false,
        }
    }

    fn stmt(&mut self) -> PResult<Stmt> {
        let start = self.span().start;
        let kind = match self.peek() {
            Some(T::LBrace) => StmtKind::Block(self.block()?),
            Some(T::KwIf) => {
                self.bump();
                let cond = self.cond()?;
                let then = Box::new(self.stmt()?);
                let els = if self.eat(T::KwElse) {
                    Some(Box::new(self.stmt()?))
                } else {
                    None
                };
                StmtKind::If { cond, then, els }
            }
            Some(T::KwWhile) => {
                self.bump();
                let cond = self.cond()?;
                let body = Box::new(self.stmt()?);
                StmtKind::While { cond, body }
            }
            Some(T::KwDo) => {
                self.bump();
                let body = Box::new(self.stmt()?);
                self.expect(T::KwWhile, "`while`")?;
                let cond = self.cond()?;
                self.expect(T::Semi, "`;`")?;
                StmtKind::DoWhile { body, cond }
            }
            Some(T::KwFor) => self.for_stmt()?,
            Some(T::KwSwitch) => self.switch_stmt()?,
            Some(T::KwBreak) => {
                self.bump();
                self.expect(T::Semi, "`;`")?;
                StmtKind::Break
            }
            Some(T::KwContinue) => {
                self.bump();
                self.expect(T::Semi, "`;`")?;
                StmtKind::Continue
            }
            Some(T::KwReturn) => {
                self.bump();
                let value = if self.at(T::Semi) {
                    None
                } else {
                    Some(self.expr()?)
                };
                self.expect(T::Semi, "`;`")?;
                StmtKind::Return(value)
            }
            _ if self.at_decl() => StmtKind::Var(self.var_decl()?),
            _ => {
                let kind = self.simple_stmt()?;
                self.expect(T::Semi, "`;`")?;
                kind
            }
        };
        Ok(Stmt {
            kind,
            span: start..self.prev_end(),
        })
    }

    /// Expression, assignment, or increment, without the trailing `;`.
    fn simple_stmt(&mut self) -> PResult<StmtKind> {
        let target = self.expr()?;
        let op = match self.peek() {
            Some(T::Eq) => None,
            Some(T::PlusEq) => Some(BinOp::Add),
            Some(T::MinusEq) => Some(BinOp::Sub),
            Some(T::StarEq) => Some(BinOp::Mul),
            Some(T::SlashEq) => Some(BinOp::Div),
            Some(T::PercentEq) => Some(BinOp::Rem),
            Some(T::AmpEq) => Some(BinOp::BitAnd),
            Some(T::PipeEq) => Some(BinOp::BitOr),
            Some(T::CaretEq) => Some(BinOp::BitXor),
            Some(T::ShlEq) => Some(BinOp::Shl),
            Some(T::ShrEq) => Some(BinOp::Shr),
            Some(T::PlusPlus | T::MinusMinus) => {
                let inc = self.bump().kind == T::PlusPlus;
                return Ok(StmtKind::IncDec { target, inc });
            }
            _ => return Ok(StmtKind::Expr(target)),
        };
        self.bump();
        let value = self.expr()?;
        Ok(StmtKind::Assign { target, op, value })
    }

    fn simple_stmt_spanned(&mut self) -> PResult<Stmt> {
        let start = self.span().start;
        let kind = self.simple_stmt()?;
        Ok(Stmt {
            kind,
            span: start..self.prev_end(),
        })
    }

    fn cond(&mut self) -> PResult<Expr> {
        self.expect(T::LParen, "`(`")?;
        let cond = self.expr()?;
        if self.at(T::Eq) {
            let span = self.bump().span;
            self.diags.push(
                Diagnostic::error("assignment is not allowed in a condition", span)
                    .with_help("use `==` to compare"),
            );
            self.expr()?;
        }
        self.expect(T::RParen, "`)`")?;
        Ok(cond)
    }

    fn for_stmt(&mut self) -> PResult<StmtKind> {
        self.bump();
        self.expect(T::LParen, "`(`")?;
        let init = if self.eat(T::Semi) {
            None
        } else if self.at_decl() {
            let start = self.span().start;
            let decl = self.var_decl()?;
            Some(Box::new(Stmt {
                kind: StmtKind::Var(decl),
                span: start..self.prev_end(),
            }))
        } else {
            let stmt = self.simple_stmt_spanned()?;
            self.expect(T::Semi, "`;`")?;
            Some(Box::new(stmt))
        };
        let cond = if self.at(T::Semi) {
            None
        } else {
            Some(self.expr()?)
        };
        self.expect(T::Semi, "`;`")?;
        let step = if self.at(T::RParen) {
            None
        } else {
            Some(Box::new(self.simple_stmt_spanned()?))
        };
        self.expect(T::RParen, "`)`")?;
        let body = Box::new(self.stmt()?);
        Ok(StmtKind::For {
            init,
            cond,
            step,
            body,
        })
    }

    fn switch_stmt(&mut self) -> PResult<StmtKind> {
        self.bump();
        let scrutinee = self.cond()?;
        self.expect(T::LBrace, "`{`")?;
        let mut cases = Vec::new();
        while !self.at(T::RBrace) && self.peek().is_some() {
            let start = self.span().start;
            let mut patterns = Vec::new();
            if self.eat(T::KwCase) {
                loop {
                    patterns.push(self.expr()?);
                    if !self.eat(T::Comma) {
                        break;
                    }
                }
            } else if !self.eat(T::KwDefault) {
                let msg = format!("expected `case` or `default`, found {}", self.found());
                return self.error(Diagnostic::error(msg, self.span()));
            }
            self.expect(T::Colon, "`:`")?;
            let body = self.stmts_until(|k| matches!(k, T::KwCase | T::KwDefault | T::RBrace));
            cases.push(Case {
                patterns,
                body,
                span: start..self.prev_end(),
            });
        }
        self.expect(T::RBrace, "`}`")?;
        Ok(StmtKind::Switch { scrutinee, cases })
    }

    pub fn expr(&mut self) -> PResult<Expr> {
        let cond = self.binary(0)?;
        if !self.eat(T::Question) {
            return Ok(cond);
        }
        let then = self.expr()?;
        self.expect(T::Colon, "`:`")?;
        let els = self.expr()?;
        let span = cond.span.start..els.span.end;
        Ok(Expr {
            kind: ExprKind::Ternary(Box::new(cond), Box::new(then), Box::new(els)),
            span,
        })
    }

    /// Precedence climbing over C's binary operator levels.
    fn binary(&mut self, min_prec: u8) -> PResult<Expr> {
        let mut lhs = self.unary()?;
        while let Some((prec, op)) = self.peek().and_then(binop) {
            if prec < min_prec {
                break;
            }
            self.bump();
            let rhs = self.binary(prec + 1)?;
            let span = lhs.span.start..rhs.span.end;
            lhs = Expr {
                kind: ExprKind::Binary(op, Box::new(lhs), Box::new(rhs)),
                span,
            };
        }
        Ok(lhs)
    }

    fn unary(&mut self) -> PResult<Expr> {
        let start = self.span().start;
        let op = match self.peek() {
            Some(T::Minus) => Some(UnaryOp::Neg),
            Some(T::Bang) => Some(UnaryOp::Not),
            Some(T::Tilde) => Some(UnaryOp::BitNot),
            Some(T::Amp) => Some(UnaryOp::AddrOf),
            Some(T::Star) => Some(UnaryOp::Deref),
            _ => None,
        };
        if let Some(op) = op {
            self.bump();
            let operand = self.unary()?;
            return Ok(Expr {
                span: start..operand.span.end,
                kind: ExprKind::Unary(op, Box::new(operand)),
            });
        }
        if matches!(self.peek(), Some(T::PlusPlus | T::MinusMinus)) {
            let span = self.span();
            return self.error(
                Diagnostic::error("prefix increment is not supported", span)
                    .with_help("write `x++;` or `x += 1;` as its own statement"),
            );
        }
        if self.at(T::LParen)
            && self.kind_at(1) == Some(T::Ident)
            && self.kind_at(2) == Some(T::RParen)
            && is_builtin_type(&self.src[self.tokens[self.pos + 1].span.clone()])
        {
            self.bump();
            let ty = self.ty()?;
            self.bump();
            let operand = self.unary()?;
            return Ok(Expr {
                span: start..operand.span.end,
                kind: ExprKind::Cast(ty, Box::new(operand)),
            });
        }
        self.postfix()
    }

    fn postfix(&mut self) -> PResult<Expr> {
        let mut expr = self.primary()?;
        loop {
            let start = expr.span.start;
            let kind = match self.peek() {
                Some(T::LParen) => {
                    self.bump();
                    let mut args = Vec::new();
                    while !self.at(T::RParen) && self.peek().is_some() {
                        args.push(self.expr()?);
                        if !self.eat(T::Comma) {
                            break;
                        }
                    }
                    self.expect(T::RParen, "`)`")?;
                    ExprKind::Call(Box::new(expr), args)
                }
                Some(T::LBracket) => {
                    self.bump();
                    let index = self.expr()?;
                    self.expect(T::RBracket, "`]`")?;
                    ExprKind::Index(Box::new(expr), Box::new(index))
                }
                Some(T::Dot) => {
                    self.bump();
                    let field = self.ident("a field name")?;
                    ExprKind::Field(Box::new(expr), field)
                }
                Some(T::Arrow) => {
                    let span = self.span();
                    return self.error(
                        Diagnostic::error("`->` is not Sprocket syntax", span)
                            .with_help("use `.`; it reaches through pointers automatically"),
                    );
                }
                _ => return Ok(expr),
            };
            expr = Expr {
                kind,
                span: start..self.prev_end(),
            };
        }
    }

    fn primary(&mut self) -> PResult<Expr> {
        let span = self.span();
        let kind = match self.peek() {
            Some(T::Int) => {
                self.bump();
                match parse_int(&self.src[span.clone()]) {
                    Some(v) => ExprKind::Int(v),
                    None => {
                        self.diags.push(Diagnostic::error(
                            "integer literal is too large",
                            span.clone(),
                        ));
                        ExprKind::Error
                    }
                }
            }
            Some(T::Str) => {
                self.bump();
                ExprKind::Str(unescape(&self.src[span.start + 1..span.end - 1]))
            }
            Some(T::KwTrue | T::KwFalse) => ExprKind::Bool(self.bump().kind == T::KwTrue),
            Some(T::Ident) => ExprKind::Name(self.ident("a name")?.name),
            Some(T::Error) => {
                self.bump();
                ExprKind::Error
            }
            Some(T::LParen) => {
                self.bump();
                let inner = self.expr()?;
                self.expect(T::RParen, "`)`")?;
                return Ok(Expr {
                    kind: inner.kind,
                    span: span.start..self.prev_end(),
                });
            }
            _ => {
                let msg = format!("expected an expression, found {}", self.found());
                return self.error(Diagnostic::error(msg, span));
            }
        };
        Ok(Expr {
            kind,
            span: span.start..self.prev_end(),
        })
    }
}

fn binop(kind: T) -> Option<(u8, BinOp)> {
    use BinOp::*;
    Some(match kind {
        T::PipePipe => (1, Or),
        T::AmpAmp => (2, And),
        T::Pipe => (3, BitOr),
        T::Caret => (4, BitXor),
        T::Amp => (5, BitAnd),
        T::EqEq => (6, Eq),
        T::BangEq => (6, Ne),
        T::Lt => (7, Lt),
        T::Gt => (7, Gt),
        T::LtEq => (7, Le),
        T::GtEq => (7, Ge),
        T::Shl => (8, Shl),
        T::Shr => (8, Shr),
        T::Plus => (9, Add),
        T::Minus => (9, Sub),
        T::Star => (10, Mul),
        T::Slash => (10, Div),
        T::Percent => (10, Rem),
        _ => return None,
    })
}

fn parse_int(text: &str) -> Option<u64> {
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

    fn parse_ok(src: &str) -> Module {
        let (module, diags) = parse(src);
        assert!(diags.is_empty(), "{diags:#?}");
        module
    }

    fn first_error(src: &str) -> Diagnostic {
        let (_, diags) = parse(src);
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
        let module = parse_ok(
            r#"
            import "player.spk";

            void main() {
                Player player = player_new(80, 72);
                while (true) {
                    wait_vblank();
                    u8 pad = joypad_read();
                    player_update(&player, pad);
                    sprite_draw(player_sprite(&player), player.x, player.y);
                }
            }
            "#,
        );
        assert_eq!(module.items[0].kind, ItemKind::Import("player.spk".into()));
        let body = fn_body(&module);
        assert!(matches!(body[0].kind, StmtKind::Var(_)));
        assert!(matches!(body[1].kind, StmtKind::While { .. }));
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
        let ItemKind::Fn(f) = &module.items[4].kind else {
            panic!()
        };
        assert!(matches!(f.params[1].ty.kind, TypeKind::Pointer(_)));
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
        let StmtKind::Switch { cases, .. } = &body[4].kind else {
            panic!()
        };
        assert_eq!(cases[0].patterns.len(), 2);
        assert_eq!(cases[1].body.len(), 2);
        assert!(cases[2].patterns.is_empty());
        assert!(matches!(body[5].kind, StmtKind::Var(_)));
        assert!(matches!(body[6].kind, StmtKind::Assign { .. }));
    }

    #[test]
    fn assignment_in_condition() {
        let diag = first_error("void f() { if (a = b) {} }");
        assert_eq!(diag.message, "assignment is not allowed in a condition");
        assert_eq!(diag.help.as_deref(), Some("use `==` to compare"));
    }

    #[test]
    fn arrow_explained() {
        let diag = first_error("void f() { p->x = 1; }");
        assert_eq!(diag.message, "`->` is not Sprocket syntax");
    }

    #[test]
    fn missing_semicolon_points_after_previous_token() {
        let src = "void f() { u8 x = 1\n u8 y = 2; }";
        let diag = first_error(src);
        assert_eq!(diag.message, "expected `;`, found `u8`");
        assert_eq!(diag.span, 19..19);
    }

    #[test]
    fn recovers_and_reports_multiple_errors() {
        let (module, diags) = parse(
            "void f() { u8 x = ; u8 y = 2; y = ) ; }
             u8 g() { return 1; }
             @
             struct S { u8 a; }",
        );
        assert_eq!(diags.len(), 3, "{diags:#?}");
        assert_eq!(module.items.len(), 3);
    }

    #[test]
    fn literals() {
        assert_eq!(expr_of("0xFF + 0b1_0 + 1_000"), "((255 Add 2) Add 1000)");
        let diag = first_error("void f() { x = 99999999999999999999999; }");
        assert_eq!(diag.message, "integer literal is too large");
    }
}
