//! Lossless concrete syntax tree. Every source byte, trivia included, lives in exactly one token.

use crate::lexer::{Span, Token, TokenKind};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeKind {
    Root,
    /// Tokens skipped during error recovery.
    Error,

    Import,
    Fn,
    /// `interrupt(kind)` before a function.
    Interrupt,
    /// An optimization attribute before an item, such as `inline` or `optimize(size)`.
    Attr,
    ParamList,
    Param,
    Struct,
    Field,
    Enum,
    Variant,
    Bits,
    BitField,
    VarDecl,
    ArraySuffix,
    /// `at(addr)` on a global.
    Placement,

    NamedType,
    PointerType,
    /// `T[N]...` in a type, such as the pointee of `u8[3]*`.
    ArrayType,
    /// `io T`, the hardware pointee of an `io T*`.
    IoType,

    Block,
    ExprStmt,
    Assign,
    IncDec,
    If,
    While,
    DoWhile,
    For,
    ForInit,
    ForCond,
    ForStep,
    Switch,
    Case,
    Break,
    Continue,
    Return,

    Literal,
    Name,
    Paren,
    Unary,
    Binary,
    Ternary,
    Call,
    ArgList,
    Index,
    FieldAccess,
    Cast,
    InitList,
    /// `.name = value` in an initializer list.
    Designator,
}

impl NodeKind {
    pub fn is_expr(self) -> bool {
        use NodeKind::*;
        matches!(
            self,
            Literal
                | Name
                | Paren
                | Unary
                | Binary
                | Ternary
                | Call
                | Index
                | FieldAccess
                | Cast
                | InitList
                | Designator
        )
    }

    pub fn is_stmt(self) -> bool {
        use NodeKind::*;
        matches!(
            self,
            Block
                | VarDecl
                | ExprStmt
                | Assign
                | IncDec
                | If
                | While
                | DoWhile
                | For
                | Switch
                | Break
                | Continue
                | Return
        )
    }

    pub fn is_type(self) -> bool {
        matches!(
            self,
            NodeKind::NamedType | NodeKind::PointerType | NodeKind::ArrayType | NodeKind::IoType
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyntaxNode {
    pub kind: NodeKind,
    pub children: Vec<SyntaxElement>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyntaxElement {
    Node(SyntaxNode),
    Token(Token),
}

impl SyntaxNode {
    pub fn nodes(&self) -> impl Iterator<Item = &SyntaxNode> {
        self.children.iter().filter_map(|c| match c {
            SyntaxElement::Node(n) => Some(n),
            SyntaxElement::Token(_) => None,
        })
    }

    /// Direct child tokens, without trivia.
    pub fn tokens(&self) -> impl Iterator<Item = &Token> {
        self.children.iter().filter_map(|c| match c {
            SyntaxElement::Token(t) if !t.kind.is_trivia() => Some(t),
            _ => None,
        })
    }

    pub fn token(&self, kind: TokenKind) -> Option<&Token> {
        self.tokens().find(|t| t.kind == kind)
    }

    /// Range from the first to the last non-trivia token, or an empty range if there are none.
    pub fn span(&self) -> Span {
        let mut tokens = Vec::new();
        self.collect_tokens(&mut tokens);
        let mut sig = tokens.iter().filter(|t| !t.kind.is_trivia());
        match sig.next() {
            Some(first) => first.span.start..sig.next_back().unwrap_or(first).span.end,
            None => {
                let at = tokens.first().map_or(0, |t| t.span.start);
                at..at
            }
        }
    }

    fn collect_tokens<'a>(&'a self, out: &mut Vec<&'a Token>) {
        for child in &self.children {
            match child {
                SyntaxElement::Node(n) => n.collect_tokens(out),
                SyntaxElement::Token(t) => out.push(t),
            }
        }
    }

    pub fn text(&self, src: &str) -> String {
        let mut tokens = Vec::new();
        self.collect_tokens(&mut tokens);
        tokens.iter().map(|t| &src[t.span.clone()]).collect()
    }
}

/// Builds a tree bottom-up. `checkpoint` + `start_at` wrap already-built siblings, as for binary operators.
#[derive(Default)]
pub struct Builder {
    stack: Vec<(NodeKind, Vec<SyntaxElement>)>,
}

impl Builder {
    pub fn start(&mut self, kind: NodeKind) {
        self.stack.push((kind, Vec::new()));
    }

    pub fn checkpoint(&self) -> usize {
        self.stack.last().map_or(0, |(_, c)| c.len())
    }

    pub fn start_at(&mut self, checkpoint: usize, kind: NodeKind) {
        let children = self.stack.last_mut().unwrap().1.split_off(checkpoint);
        self.stack.push((kind, children));
    }

    pub fn token(&mut self, token: Token) {
        self.stack
            .last_mut()
            .unwrap()
            .1
            .push(SyntaxElement::Token(token));
    }

    pub fn finish(&mut self) {
        let (kind, children) = self.stack.pop().unwrap();
        self.stack
            .last_mut()
            .unwrap()
            .1
            .push(SyntaxElement::Node(SyntaxNode { kind, children }));
    }

    pub fn finish_root(mut self) -> SyntaxNode {
        let (kind, children) = self.stack.pop().unwrap();
        assert!(self.stack.is_empty(), "unbalanced syntax nodes");
        SyntaxNode { kind, children }
    }
}
