use crate::ast::is_builtin_type;
use crate::diag::Diagnostic;
use crate::lexer::{self, Span, Token, TokenKind as T};
use crate::lower::parse_int;
use crate::syntax::{Builder, NodeKind as N, SyntaxNode};

/// Parses `src` into a lossless syntax tree. Always produces a tree, even for broken input.
pub fn parse(src: &str) -> (SyntaxNode, Vec<Diagnostic>) {
    let (tokens, lex_errors) = lexer::lex(src);
    let sig = (0..tokens.len())
        .filter(|&i| !tokens[i].kind.is_trivia())
        .collect();
    let mut p = Parser {
        src,
        tokens,
        sig,
        cur: 0,
        emitted: 0,
        builder: Builder::default(),
        diags: lex_errors.into_iter().map(Diagnostic::from).collect(),
        last_error_at: None,
        depth: 0,
    };
    p.builder.start(N::Root);
    while !p.at_eof() {
        p.item();
    }
    p.flush_trivia(p.tokens.len());
    let Parser {
        builder, mut diags, ..
    } = p;
    diags.sort_by_key(|d| d.span.start);
    (builder.finish_root(), diags)
}

struct Parser<'a> {
    src: &'a str,
    tokens: Vec<Token>,
    /// Indices of non-trivia tokens.
    sig: Vec<usize>,
    /// Current position in `sig`.
    cur: usize,
    /// Index of the next token in `tokens` not yet added to the tree.
    emitted: usize,
    builder: Builder,
    diags: Vec<Diagnostic>,
    /// `cur` at the last reported error; further errors there are cascades and are dropped.
    last_error_at: Option<usize>,
    /// Current statement/expression nesting, bounded by `MAX_DEPTH`.
    depth: u32,
}

/// Deeper nesting is reported instead of parsed, so no input can overflow the stack here or in
/// the recursive stages after parsing.
const MAX_DEPTH: u32 = 128;

/// Tokens a broken expression or statement stops at instead of swallowing.
fn is_sync(kind: T) -> bool {
    matches!(
        kind,
        T::Semi
            | T::RParen
            | T::RBrace
            | T::RBracket
            | T::LBrace
            | T::Comma
            | T::KwIf
            | T::KwWhile
            | T::KwFor
            | T::KwDo
            | T::KwSwitch
            | T::KwReturn
            | T::KwBreak
            | T::KwContinue
            | T::KwElse
            | T::KwCase
            | T::KwDefault
            | T::KwConst
    ) || is_item_start(kind)
}

fn is_item_start(kind: T) -> bool {
    matches!(
        kind,
        T::KwImport
            | T::KwPublic
            | T::KwStruct
            | T::KwEnum
            | T::KwBits
            | T::KwInterrupt
            | T::KwInline
            | T::KwNoinline
            | T::KwHot
            | T::KwCold
            | T::KwOptimize
            | T::KwFastRam
            | T::KwSram
    )
}

impl Parser<'_> {
    fn nth(&self, n: usize) -> Option<T> {
        self.sig.get(self.cur + n).map(|&i| self.tokens[i].kind)
    }

    fn peek(&self) -> Option<T> {
        self.nth(0)
    }

    fn at(&self, kind: T) -> bool {
        self.peek() == Some(kind)
    }

    fn at_eof(&self) -> bool {
        self.peek().is_none()
    }

    fn span(&self) -> Span {
        match self.sig.get(self.cur) {
            Some(&i) => self.tokens[i].span.clone(),
            None => self.src.len()..self.src.len(),
        }
    }

    fn text(&self, n: usize) -> &str {
        self.sig
            .get(self.cur + n)
            .map_or("", |&i| &self.src[self.tokens[i].span.clone()])
    }

    fn prev_end(&self) -> usize {
        self.cur
            .checked_sub(1)
            .map_or(0, |c| self.tokens[self.sig[c]].span.end)
    }

    fn flush_trivia(&mut self, upto: usize) {
        while self.emitted < upto {
            self.builder.token(self.tokens[self.emitted].clone());
            self.emitted += 1;
        }
    }

    fn bump(&mut self) {
        let i = self.sig[self.cur];
        self.flush_trivia(i);
        self.builder.token(self.tokens[i].clone());
        self.emitted = i + 1;
        self.cur += 1;
    }

    fn eat(&mut self, kind: T) -> bool {
        let found = self.at(kind);
        if found {
            self.bump();
        }
        found
    }

    /// Leading trivia goes to the enclosing node, so each node starts at its first real token.
    fn start(&mut self, kind: N) {
        self.flush_trivia(self.sig.get(self.cur).copied().unwrap_or(self.emitted));
        self.builder.start(kind);
    }

    fn checkpoint(&mut self) -> usize {
        self.flush_trivia(self.sig.get(self.cur).copied().unwrap_or(self.emitted));
        self.builder.checkpoint()
    }

    fn start_at(&mut self, checkpoint: usize, kind: N) {
        self.builder.start_at(checkpoint, kind);
    }

    fn finish(&mut self) {
        self.builder.finish();
    }

    fn report(&mut self, diag: Diagnostic) {
        if self.last_error_at == Some(self.cur) || self.at(T::Error) {
            return;
        }
        self.last_error_at = Some(self.cur);
        self.diags.push(diag);
    }

    fn found(&self) -> String {
        match self.peek() {
            None => "end of file".into(),
            Some(_) => format!("`{}`", self.text(0)),
        }
    }

    fn expect(&mut self, kind: T, what: &str) -> bool {
        if self.eat(kind) {
            return true;
        }
        let msg = format!("expected {what}, found {}", self.found());
        let diag = if kind == T::Semi && self.cur > 0 {
            let end = self.prev_end();
            Diagnostic::error(msg, end..end).with_help("add `;` here")
        } else {
            Diagnostic::error(msg, self.span())
        };
        self.report(diag);
        false
    }

    /// Wraps the current token in an error node so parsing always makes progress.
    /// Errors at the next token are still part of the same cascade, so they stay suppressed.
    fn bump_error(&mut self) {
        self.start(N::Error);
        self.bump();
        self.finish();
        self.last_error_at = Some(self.cur);
    }

    /// Runs `f` one nesting level deeper, unless that is too deep.
    fn nested(&mut self, f: impl FnOnce(&mut Self)) {
        if self.deeper() {
            f(self);
            self.depth -= 1;
        }
    }

    /// Enters one more level of tree depth. At the limit, reports it and consumes the rest of the
    /// file instead, so every enclosing level finishes at end of file.
    fn deeper(&mut self) -> bool {
        if self.depth < MAX_DEPTH {
            self.depth += 1;
            return true;
        }
        self.too_deep();
        false
    }

    fn too_deep(&mut self) {
        let msg = format!("nesting is too deep; the limit is {MAX_DEPTH} levels");
        self.report(Diagnostic::error(msg, self.span()));
        self.start(N::Error);
        while !self.at_eof() {
            self.bump();
        }
        self.finish();
        self.last_error_at = Some(self.cur);
    }

    /// Whether `test` here starts a function: `test void f(` or `test T f(`.
    fn test_attr(&self) -> bool {
        match self.nth(1) {
            Some(T::KwVoid) => true,
            Some(T::Ident) => self.nth(2) == Some(T::Ident) && self.nth(3) == Some(T::LParen),
            _ => false,
        }
    }

    fn item(&mut self) {
        let cp = self.checkpoint();
        let public = self.cur;
        self.eat(T::KwPublic);
        let mut interrupt = None;
        loop {
            match self.peek() {
                Some(T::KwInterrupt) => {
                    interrupt.get_or_insert(self.span());
                    self.start(N::Interrupt);
                    self.bump();
                    self.expect(T::LParen, "`(`");
                    self.expect(T::Ident, "an interrupt name");
                    self.expect(T::RParen, "`)`");
                    self.finish();
                }
                Some(
                    T::KwInline | T::KwNoinline | T::KwHot | T::KwCold | T::KwFastRam | T::KwSram,
                ) => {
                    self.start(N::Attr);
                    self.bump();
                    self.finish();
                }
                Some(T::KwOptimize) => {
                    self.start(N::Attr);
                    self.bump();
                    self.expect(T::LParen, "`(`");
                    self.expect(T::Ident, "`size` or `speed`");
                    self.expect(T::RParen, "`)`");
                    self.finish();
                }
                // `cycles`, `bytes`, and `bank` are names elsewhere; before `(` at the start of an
                // item they can only be attributes.
                Some(T::Ident)
                    if matches!(self.text(0), "cycles" | "bytes" | "bank")
                        && self.nth(1) == Some(T::LParen) =>
                {
                    self.start(N::Attr);
                    self.bump();
                    self.bump();
                    self.expr();
                    self.expect(T::RParen, "`)`");
                    self.finish();
                }
                // `test` is a name elsewhere; before a function's return type it is an attribute.
                Some(T::Ident) if self.text(0) == "test" && self.test_attr() => {
                    self.start(N::Attr);
                    self.bump();
                    self.finish();
                }
                _ => break,
            }
        }
        let not_fn = |p: &mut Self| {
            if let Some(span) = &interrupt {
                p.report(Diagnostic::error(
                    "only functions can be interrupt handlers",
                    span.clone(),
                ));
            }
        };
        if !matches!(self.peek(), Some(T::KwVoid | T::Ident | T::KwIo) | None) {
            not_fn(self);
        }
        match self.peek() {
            Some(T::KwImport) => {
                if self.cur != public {
                    let span = self.tokens[self.sig[public]].span.clone();
                    self.report(
                        Diagnostic::error("`public` cannot apply to an `import`", span)
                            .with_help("imports are never re-exported"),
                    );
                }
                self.start_at(cp, N::Import);
                self.bump();
                self.expect(T::Str, "a file path string");
                self.expect(T::Semi, "`;`");
                self.finish();
            }
            Some(T::KwStruct) => {
                self.start_at(cp, N::Struct);
                self.bump();
                self.expect(T::Ident, "a struct name");
                if self.expect(T::LBrace, "`{`") {
                    while !self.at(T::RBrace) && !self.at_eof() && !self.at_item_keyword() {
                        let before = self.cur;
                        self.start(N::Field);
                        self.ty();
                        self.expect(T::Ident, "a field name");
                        self.array_suffixes();
                        self.expect(T::Semi, "`;`");
                        self.finish();
                        if self.cur == before {
                            self.bump_error();
                        }
                    }
                    self.expect(T::RBrace, "`}`");
                    self.eat(T::Semi);
                }
                self.finish();
            }
            Some(T::KwEnum) => {
                self.start_at(cp, N::Enum);
                self.bump();
                self.expect(T::Ident, "an enum name");
                if self.expect(T::LBrace, "`{`") {
                    while self.at(T::Ident) {
                        self.start(N::Variant);
                        self.bump();
                        if self.eat(T::Eq) {
                            self.expr();
                        }
                        self.finish();
                        if !self.eat(T::Comma) {
                            break;
                        }
                    }
                    self.expect(T::RBrace, "`}`");
                    self.eat(T::Semi);
                }
                self.finish();
            }
            Some(T::KwBits) => {
                self.start_at(cp, N::Bits);
                self.bump();
                self.expect(T::Ident, "a bits type name");
                self.expect(T::Colon, "`:` and the backing type");
                self.ty();
                if self.expect(T::LBrace, "`{`") {
                    while !self.at(T::RBrace) && !self.at_eof() && !self.at_item_keyword() {
                        let before = self.cur;
                        self.start(N::BitField);
                        if !self.eat(T::KwReadonly) {
                            self.eat(T::KwWriteonly);
                        }
                        self.ty();
                        self.expect(T::Ident, "a field name");
                        if self.eat(T::Colon) {
                            self.expr();
                        }
                        self.expect(T::Semi, "`;`");
                        self.finish();
                        if self.cur == before {
                            self.bump_error();
                        }
                    }
                    self.expect(T::RBrace, "`}`");
                    self.eat(T::Semi);
                }
                self.finish();
            }
            Some(T::KwConst) => {
                self.start_at(cp, N::VarDecl);
                self.var_decl_rest();
                self.finish();
            }
            Some(T::KwVoid | T::Ident | T::KwIo) => {
                self.ty();
                self.expect(T::Ident, "a name");
                if self.at(T::LParen) {
                    self.start_at(cp, N::Fn);
                    self.param_list();
                    self.block();
                } else {
                    not_fn(self);
                    self.start_at(cp, N::VarDecl);
                    self.var_decl_tail();
                }
                self.finish();
            }
            _ => {
                let msg = format!("expected an item, found {}", self.found());
                self.report(Diagnostic::error(msg, self.span()).with_help(
                    "top level allows `import`, `struct`, `enum`, functions, and variables",
                ));
                self.start_at(cp, N::Error);
                if !self.at_eof() {
                    self.bump();
                }
                while !self.at_eof() && !self.at_item_keyword() && !self.at(T::KwVoid) {
                    self.bump();
                }
                self.finish();
            }
        }
    }

    fn at_item_keyword(&self) -> bool {
        self.peek().is_some_and(is_item_start)
    }

    fn param_list(&mut self) {
        self.start(N::ParamList);
        self.bump();
        while !self.at(T::RParen) && !self.at_eof() {
            let before = self.cur;
            self.start(N::Param);
            self.eat(T::KwConst);
            self.ty();
            self.expect(T::Ident, "a parameter name");
            self.array_suffixes();
            self.finish();
            if self.cur == before || !self.eat(T::Comma) {
                break;
            }
        }
        self.expect(T::RParen, "`)`");
        self.finish();
    }

    /// `[io] Name`, then any mix of `*` and runs of `[N]`.
    fn ty(&mut self) {
        let cp = self.checkpoint();
        let io = self.at(T::KwIo);
        if io {
            self.start(N::IoType);
            self.bump();
        }
        let named = matches!(self.peek(), Some(T::KwVoid | T::Ident));
        if named {
            self.start(N::NamedType);
            self.bump();
            self.finish();
        } else {
            let msg = format!("expected a type, found {}", self.found());
            self.report(Diagnostic::error(msg, self.span()));
        }
        if io {
            self.finish();
        }
        if !named {
            return;
        }
        let depth = self.depth;
        loop {
            if self.at(T::Star) && self.deeper() {
                self.start_at(cp, N::PointerType);
                self.bump();
                self.finish();
            } else if self.at(T::LBracket) && self.deeper() {
                self.start_at(cp, N::ArrayType);
                self.array_suffixes();
                self.finish();
            } else {
                break;
            }
        }
        self.depth = depth;
    }

    /// Each suffix nests the declared type one level deeper once lowered.
    fn array_suffixes(&mut self) {
        let depth = self.depth;
        while self.at(T::LBracket) && self.deeper() {
            self.start(N::ArraySuffix);
            self.bump();
            if !self.at(T::RBracket) {
                self.expr();
            }
            self.expect(T::RBracket, "`]`");
            self.finish();
        }
        self.depth = depth;
    }

    /// After `start(VarDecl)`: `[const] T name [N]... [= init];`
    fn var_decl_rest(&mut self) {
        self.eat(T::KwConst);
        self.ty();
        self.expect(T::Ident, "a variable name");
        self.var_decl_tail();
    }

    fn var_decl_tail(&mut self) {
        self.array_suffixes();
        if self.at(T::KwAt) {
            self.start(N::Placement);
            self.bump();
            self.expect(T::LParen, "`(`");
            self.expr();
            self.expect(T::RParen, "`)`");
            self.finish();
        }
        if self.eat(T::Eq) {
            self.initializer();
        }
        self.expect(T::Semi, "`;`");
    }

    fn initializer(&mut self) {
        self.nested(Self::initializer_inner);
    }

    fn initializer_inner(&mut self) {
        if !self.at(T::LBrace) {
            self.expr();
            return;
        }
        self.start(N::InitList);
        self.bump();
        while !self.at(T::RBrace) && !self.at_eof() {
            let before = self.cur;
            if self.at(T::Dot) {
                self.start(N::Designator);
                self.bump();
                self.expect(T::Ident, "a field name");
                self.expect(T::Eq, "`=`");
                self.initializer();
                self.finish();
            } else {
                self.initializer();
            }
            if self.cur == before || !self.eat(T::Comma) {
                break;
            }
        }
        self.expect(T::RBrace, "`}`");
        self.finish();
    }

    fn block(&mut self) {
        self.start(N::Block);
        if self.expect(T::LBrace, "`{`") {
            self.stmts_until(|k| k == T::RBrace);
            self.expect(T::RBrace, "`}`");
        }
        self.finish();
    }

    fn stmts_until(&mut self, end: impl Fn(T) -> bool) {
        while let Some(kind) = self.peek() {
            if end(kind) || is_item_start(kind) {
                break;
            }
            let before = self.cur;
            self.stmt();
            if self.cur == before {
                self.bump_error();
            }
        }
    }

    /// A statement is a declaration when it starts like a type followed by a name:
    /// `const ...`, `T x`, or `T* x`. So `a * b;` declares `b`; as an expression it would do nothing anyway.
    fn at_decl(&self) -> bool {
        match self.peek() {
            Some(T::KwConst | T::KwIo) => true,
            Some(T::Ident) => {
                let mut n = 1;
                loop {
                    match self.nth(n) {
                        Some(T::Star) => n += 1,
                        Some(T::LBracket) => {
                            let mut open = 0;
                            loop {
                                match self.nth(n) {
                                    Some(T::LBracket) => open += 1,
                                    Some(T::RBracket) => open -= 1,
                                    None => return false,
                                    _ => {}
                                }
                                n += 1;
                                if open == 0 {
                                    break;
                                }
                            }
                        }
                        _ => break,
                    }
                }
                self.nth(n) == Some(T::Ident)
            }
            _ => false,
        }
    }

    fn stmt(&mut self) {
        self.nested(Self::stmt_inner);
    }

    fn stmt_inner(&mut self) {
        match self.peek() {
            Some(T::LBrace) => self.block(),
            Some(T::KwIf) => {
                self.start(N::If);
                self.bump();
                self.cond();
                self.stmt();
                if self.eat(T::KwElse) {
                    self.stmt();
                }
                self.finish();
            }
            Some(T::KwWhile) => {
                self.start(N::While);
                self.bump();
                self.cond();
                self.stmt();
                self.finish();
            }
            Some(T::KwDo) => {
                self.start(N::DoWhile);
                self.bump();
                self.stmt();
                self.expect(T::KwWhile, "`while`");
                self.cond();
                self.expect(T::Semi, "`;`");
                self.finish();
            }
            Some(T::KwFor) => self.for_stmt(),
            Some(T::KwSwitch) => self.switch_stmt(),
            Some(T::KwBreak) => self.keyword_stmt(N::Break),
            Some(T::KwContinue) => self.keyword_stmt(N::Continue),
            Some(T::KwReturn) => {
                self.start(N::Return);
                self.bump();
                if !self.at(T::Semi) {
                    self.expr();
                }
                self.expect(T::Semi, "`;`");
                self.finish();
            }
            _ if self.at_decl() => {
                self.start(N::VarDecl);
                self.var_decl_rest();
                self.finish();
            }
            _ => self.simple_stmt(true),
        }
    }

    fn keyword_stmt(&mut self, kind: N) {
        self.start(kind);
        self.bump();
        self.expect(T::Semi, "`;`");
        self.finish();
    }

    /// Expression, assignment, or increment statement.
    fn simple_stmt(&mut self, semi: bool) {
        let cp = self.checkpoint();
        self.expr();
        match self.peek() {
            Some(
                T::Eq
                | T::PlusEq
                | T::MinusEq
                | T::StarEq
                | T::SlashEq
                | T::PercentEq
                | T::AmpEq
                | T::PipeEq
                | T::CaretEq
                | T::ShlEq
                | T::ShrEq,
            ) => {
                self.start_at(cp, N::Assign);
                let plain = self.at(T::Eq);
                self.bump();
                if plain {
                    self.initializer();
                } else {
                    self.expr();
                }
            }
            Some(T::PlusPlus | T::MinusMinus) => {
                self.start_at(cp, N::IncDec);
                self.bump();
            }
            _ => self.start_at(cp, N::ExprStmt),
        }
        if semi {
            self.expect(T::Semi, "`;`");
        }
        self.finish();
    }

    fn cond(&mut self) {
        self.expect(T::LParen, "`(`");
        self.expr();
        if self.at(T::Eq) {
            self.report(
                Diagnostic::error("assignment is not allowed in a condition", self.span())
                    .with_help("use `==` to compare"),
            );
            self.start(N::Error);
            self.bump();
            self.expr();
            self.finish();
        }
        self.expect(T::RParen, "`)`");
    }

    fn for_stmt(&mut self) {
        self.start(N::For);
        self.bump();
        self.expect(T::LParen, "`(`");

        self.start(N::ForInit);
        if self.at_decl() {
            self.start(N::VarDecl);
            self.var_decl_rest();
            self.finish();
        } else if !self.eat(T::Semi) {
            self.simple_stmt(false);
            self.expect(T::Semi, "`;`");
        }
        self.finish();

        self.start(N::ForCond);
        if !self.at(T::Semi) {
            self.expr();
        }
        self.expect(T::Semi, "`;`");
        self.finish();

        self.start(N::ForStep);
        if !self.at(T::RParen) {
            self.simple_stmt(false);
        }
        self.finish();

        self.expect(T::RParen, "`)`");
        self.stmt();
        self.finish();
    }

    fn switch_stmt(&mut self) {
        self.start(N::Switch);
        self.bump();
        self.cond();
        if self.expect(T::LBrace, "`{`") {
            while !self.at(T::RBrace) && !self.at_eof() && !self.at_item_keyword() {
                if !matches!(self.peek(), Some(T::KwCase | T::KwDefault)) {
                    let msg = format!("expected `case` or `default`, found {}", self.found());
                    self.report(Diagnostic::error(msg, self.span()));
                    self.bump_error();
                    continue;
                }
                self.start(N::Case);
                if self.eat(T::KwCase) {
                    loop {
                        self.expr();
                        if !self.eat(T::Comma) {
                            break;
                        }
                    }
                } else {
                    self.bump();
                }
                self.expect(T::Colon, "`:`");
                self.stmts_until(|k| matches!(k, T::KwCase | T::KwDefault | T::RBrace));
                self.finish();
            }
            self.expect(T::RBrace, "`}`");
        }
        self.finish();
    }

    fn expr(&mut self) {
        self.nested(Self::expr_inner);
    }

    fn expr_inner(&mut self) {
        let cp = self.checkpoint();
        self.binary(0);
        if self.at(T::Question) {
            self.start_at(cp, N::Ternary);
            self.bump();
            self.expr();
            self.expect(T::Colon, "`:`");
            self.expr();
            self.finish();
        }
    }

    /// Precedence climbing over C's binary operator levels.
    fn binary(&mut self, min_prec: u8) {
        let cp = self.checkpoint();
        let depth = self.depth;
        self.unary();
        while let Some(prec) = self.peek().and_then(binop_prec) {
            if prec < min_prec || !self.deeper() {
                break;
            }
            self.start_at(cp, N::Binary);
            self.bump();
            self.binary(prec + 1);
            self.finish();
        }
        self.depth = depth;
    }

    fn unary(&mut self) {
        self.nested(Self::unary_inner);
    }

    fn unary_inner(&mut self) {
        match self.peek() {
            Some(T::Minus | T::Bang | T::Tilde | T::Amp | T::Star) => {
                self.start(N::Unary);
                self.bump();
                self.unary();
                self.finish();
            }
            Some(T::PlusPlus | T::MinusMinus) => {
                self.report(
                    Diagnostic::error("prefix increment is not supported", self.span())
                        .with_help("write `x++;` or `x += 1;` as its own statement"),
                );
                self.start(N::Error);
                self.bump();
                self.unary();
                self.finish();
            }
            Some(T::LParen)
                if self.nth(1) == Some(T::Ident)
                    && self.nth(2) == Some(T::RParen)
                    && is_builtin_type(self.text(1)) =>
            {
                self.start(N::Cast);
                self.bump();
                self.ty();
                self.bump();
                self.unary();
                self.finish();
            }
            _ => self.postfix(),
        }
    }

    fn postfix(&mut self) {
        let cp = self.checkpoint();
        if !self.primary() {
            return;
        }
        let depth = self.depth;
        while matches!(
            self.peek(),
            Some(T::LParen | T::LBracket | T::Dot | T::Arrow)
        ) && self.deeper()
        {
            match self.peek() {
                Some(T::LParen) => {
                    self.start_at(cp, N::Call);
                    self.start(N::ArgList);
                    self.bump();
                    while !self.at(T::RParen) && !self.at_eof() {
                        let before = self.cur;
                        self.expr();
                        if self.cur == before || !self.eat(T::Comma) {
                            break;
                        }
                    }
                    self.expect(T::RParen, "`)`");
                    self.finish();
                }
                Some(T::LBracket) => {
                    self.start_at(cp, N::Index);
                    self.bump();
                    self.expr();
                    self.expect(T::RBracket, "`]`");
                }
                Some(T::Dot | T::Arrow) => {
                    if self.at(T::Arrow) {
                        self.report(
                            Diagnostic::error("`->` is not Sprocket syntax", self.span())
                                .with_help("use `.`; it reaches through pointers automatically"),
                        );
                    }
                    self.start_at(cp, N::FieldAccess);
                    self.bump();
                    self.expect(T::Ident, "a field name");
                }
                _ => unreachable!("checked by the loop condition"),
            }
            self.finish();
        }
        self.depth = depth;
    }

    /// Returns false if no expression was found.
    fn primary(&mut self) -> bool {
        match self.peek() {
            Some(T::Int) => {
                if parse_int(self.text(0)).is_none() {
                    self.report(Diagnostic::error(
                        "integer literal is too large",
                        self.span(),
                    ));
                }
                self.leaf(N::Literal);
            }
            Some(T::Str | T::KwTrue | T::KwFalse) => self.leaf(N::Literal),
            Some(T::Ident) => self.leaf(N::Name),
            Some(T::Error) => self.leaf(N::Error),
            Some(T::LParen) => {
                self.start(N::Paren);
                self.bump();
                self.expr();
                self.expect(T::RParen, "`)`");
                self.finish();
            }
            other => {
                let msg = format!("expected an expression, found {}", self.found());
                self.report(Diagnostic::error(msg, self.span()));
                if other.is_some_and(|k| !is_sync(k)) {
                    self.bump_error();
                }
                return false;
            }
        }
        true
    }

    fn leaf(&mut self, kind: N) {
        self.start(kind);
        self.bump();
        self.finish();
    }
}

fn binop_prec(kind: T) -> Option<u8> {
    Some(match kind {
        T::PipePipe => 1,
        T::AmpAmp => 2,
        T::Pipe => 3,
        T::Caret => 4,
        T::Amp => 5,
        T::EqEq | T::BangEq => 6,
        T::Lt | T::Gt | T::LtEq | T::GtEq => 7,
        T::Shl | T::Shr => 8,
        T::Plus | T::Minus => 9,
        T::Star | T::Slash | T::Percent => 10,
        _ => return None,
    })
}
