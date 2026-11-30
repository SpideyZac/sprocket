//! The formatter. It keeps the program's line breaks and comments, and decides spacing,
//! indentation, blank lines, and where braces and `else` go. The output always has exactly the
//! same tokens and comments as the input.

use crate::diag::Diagnostic;
use crate::lexer::{self, Span, TokenKind as T};
use crate::parser;
use crate::syntax::{NodeKind as N, SyntaxElement, SyntaxNode};

const INDENT: &str = "    ";

/// Formats a source file, or returns its syntax errors.
pub fn format(src: &str) -> Result<String, Vec<Diagnostic>> {
    let (root, diags) = parser::parse(src);
    if !diags.is_empty() {
        return Err(diags);
    }
    let mut flat = Flatten {
        src,
        toks: Vec::new(),
        last_end: 0,
    };
    flat.node(&root, 0, false, false);
    let mut out = print(src, &flat.toks);
    if src.find('\n').is_some_and(|i| src[..i].ends_with('\r')) {
        out = out.replace('\n', "\r\n");
    }
    if signature(&out) != signature(src) {
        return Err(vec![Diagnostic::error(
            "the formatter would change this file's tokens; please report this as a bug",
            0..0,
        )]);
    }
    Ok(out)
}

/// The tokens and comments of `src`, with line endings normalized.
fn signature(src: &str) -> Vec<(T, String)> {
    lexer::lex(src)
        .0
        .into_iter()
        .filter(|t| t.kind != T::Whitespace)
        .map(|t| (t.kind, comment_text(&src[t.span.clone()])))
        .collect()
}

fn comment_text(text: &str) -> String {
    text.replace("\r\n", "\n")
        .trim_end_matches('\r')
        .to_string()
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Role {
    Plain,
    /// A prefix operator: `-x`, `!b`, `&g`, `*p`.
    Prefix,
    /// `*` in a pointer type.
    TypeStar,
    /// `(` right after a name or keyword: calls, parameter lists, `at(...)`, `optimize(...)`.
    CallOpen,
    /// `)` ending a cast's type.
    CastClose,
    /// `:` after a case label or a bits type's name.
    TightColon,
    InitOpen,
    /// Braces of an initializer list with designators.
    SpacedOpen,
    SpacedClose,
    InitClose,
    /// `{` and `}` around blocks and type bodies.
    BraceOpen,
    BraceClose,
    /// `.` starting a designator in an initializer list.
    Designator,
    Postfix,
}

struct Tok {
    kind: T,
    span: Span,
    role: Role,
    depth: usize,
    /// Indented at exactly `depth` when it starts a line: the first token of an item, statement,
    /// or member, a closing brace, or a dangling `else`.
    fixed: bool,
    /// Pulled up onto the previous line when only whitespace separates them.
    join: bool,
}

struct Flatten<'a> {
    src: &'a str,
    toks: Vec<Tok>,
    last_end: usize,
}

impl Flatten<'_> {
    /// Whether `node` starts on a later line than the token before it.
    fn on_new_line(&self, node: &SyntaxNode) -> bool {
        self.src[self.last_end..node.span().start].contains('\n')
    }

    /// Walks `node` at `depth`. `unit` marks a node whose first token starts an item, statement,
    /// or member; `body` a block that belongs on its owner's line.
    fn node(&mut self, node: &SyntaxNode, depth: usize, unit: bool, body: bool) {
        let mut fixed = unit;
        let mut inner = depth;
        let mut open = false;
        let mut first_token = true;
        let mut stmts = 0;
        for child in &node.children {
            match child {
                SyntaxElement::Token(t) if t.kind.is_trivia() => {}
                SyntaxElement::Token(t) => {
                    let (role, fix, join) = self.role(node, t.kind, first_token, open, body);
                    let at = match role {
                        Role::BraceOpen | Role::BraceClose => depth,
                        _ => inner,
                    };
                    self.last_end = t.span.end;
                    self.toks.push(Tok {
                        kind: t.kind,
                        span: t.span.clone(),
                        role,
                        depth: at,
                        fixed: fix || fixed,
                        join,
                    });
                    fixed = false;
                    first_token = false;
                    match role {
                        Role::BraceOpen => {
                            open = true;
                            inner = depth + 1;
                        }
                        Role::BraceClose => inner = depth,
                        _ if node.kind == N::Case && t.kind == T::Colon => open = true,
                        _ => {}
                    }
                }
                SyntaxElement::Node(n) => {
                    let in_body = n.kind.is_stmt()
                        && match node.kind {
                            N::If | N::While | N::DoWhile | N::For => true,
                            N::Case => open,
                            _ => false,
                        };
                    if in_body {
                        let stays = n.kind == N::Block
                            || (node.kind == N::If && n.kind == N::If)
                            || !self.on_new_line(n);
                        let block_body = n.kind == N::Block && (node.kind != N::Case || stmts == 0);
                        stmts += 1;
                        self.node(n, if stays { inner } else { inner + 1 }, true, block_body);
                    } else {
                        let unit = match node.kind {
                            N::Root => true,
                            N::Block => n.kind.is_stmt(),
                            N::Struct | N::Enum | N::Bits => {
                                matches!(n.kind, N::Field | N::Variant | N::BitField)
                            }
                            N::Switch => n.kind == N::Case,
                            _ => false,
                        };
                        self.node(
                            n,
                            inner,
                            unit || fixed,
                            node.kind == N::Fn && n.kind == N::Block,
                        );
                    }
                    // Whatever follows an attribute on its own line starts the item's line.
                    fixed = matches!(n.kind, N::Interrupt | N::Attr);
                    first_token = false;
                }
            }
        }
    }

    /// The role of token `kind` in `node`, and whether it is fixed and joined.
    fn role(
        &self,
        node: &SyntaxNode,
        kind: T,
        first: bool,
        open: bool,
        body: bool,
    ) -> (Role, bool, bool) {
        let braced = matches!(
            node.kind,
            N::Block | N::Struct | N::Enum | N::Bits | N::Switch
        );
        let role = match (node.kind, kind) {
            // A block standing alone as a statement keeps its own line.
            (_, T::LBrace) if braced => {
                return (Role::BraceOpen, false, node.kind != N::Block || body);
            }
            (_, T::RBrace) if braced && open => return (Role::BraceClose, true, false),
            (N::If, T::KwElse) | (N::DoWhile, T::KwWhile) => {
                let after_brace = self.toks.last().is_some_and(|t| t.role == Role::BraceClose);
                return (Role::Plain, true, after_brace);
            }
            (N::InitList, T::LBrace | T::RBrace)
                if node.nodes().any(|n| n.kind == N::Designator) =>
            {
                // `{ .a = 1 }` reads better with room inside the braces.
                if kind == T::LBrace {
                    Role::SpacedOpen
                } else {
                    Role::SpacedClose
                }
            }
            (N::InitList, T::LBrace) => Role::InitOpen,
            (N::InitList, T::RBrace) => Role::InitClose,
            (N::Unary, _) if first => Role::Prefix,
            (N::PointerType, T::Star) => Role::TypeStar,
            (N::ArgList | N::ParamList | N::Interrupt | N::Attr | N::Placement, T::LParen) => {
                Role::CallOpen
            }
            (N::Cast, T::RParen) => Role::CastClose,
            (N::Case | N::Bits, T::Colon) => Role::TightColon,
            (N::Designator, T::Dot) => Role::Designator,
            (N::IncDec, T::PlusPlus | T::MinusMinus) => Role::Postfix,
            _ => Role::Plain,
        };
        (role, false, false)
    }
}

/// Whether one space separates `a` and `b` on a line.
fn space(a: &Tok, b: &Tok) -> bool {
    use Role::*;
    if b.role == Designator {
        return !matches!(a.kind, T::LParen) && a.role != InitOpen;
    }
    if matches!(
        b.kind,
        T::Semi | T::Comma | T::RParen | T::RBracket | T::LBracket | T::Dot
    ) || matches!(
        b.role,
        Postfix | CallOpen | TightColon | TypeStar | InitClose
    ) {
        return false;
    }
    if matches!(a.kind, T::LParen | T::LBracket | T::Dot) || matches!(a.role, CastClose | InitOpen)
    {
        return false;
    }
    if a.role == Prefix {
        // Keep `- -x` and `& &x` from becoming `--x` and `&&x`.
        return matches!(
            (a.kind, b.kind),
            (T::Minus, T::Minus | T::MinusMinus) | (T::Amp, T::Amp | T::AmpAmp)
        );
    }
    !(a.role == BraceOpen && b.role == BraceClose || a.role == SpacedOpen && b.role == SpacedClose)
}

struct Printer<'a> {
    src: &'a str,
    out: String,
    /// Unclosed `(`, `[`, and initializer `{`.
    open: usize,
    /// The last thing printed was an opening brace.
    after_open: bool,
}

impl Printer<'_> {
    fn newline(&mut self, blank: bool) {
        self.out.push('\n');
        if blank {
            self.out.push('\n');
        }
    }

    fn indent(&mut self, n: usize) {
        for _ in 0..n {
            self.out.push_str(INDENT);
        }
    }

    /// The indentation of `t` when it starts a line.
    fn indent_of(&self, t: &Tok) -> usize {
        if t.fixed {
            t.depth
        } else if matches!(t.kind, T::RParen | T::RBracket)
            || matches!(t.role, Role::InitClose | Role::SpacedClose)
        {
            t.depth + self.open.saturating_sub(1)
        } else {
            t.depth + self.open.max(1)
        }
    }

    /// Prints the comments in the trivia `gap` before `next` (or the end), then the break or space
    /// that goes before `next`.
    fn gap(&mut self, gap: &str, prev: Option<&Tok>, next: Option<&Tok>) {
        let mut newlines = 0;
        let mut comments = false;
        let mut line_comment = false;
        for piece in lexer::lex(gap).0 {
            let text = &gap[piece.span.clone()];
            if piece.kind == T::Whitespace {
                newlines += text.matches('\n').count();
                continue;
            }
            if !self.out.is_empty() {
                if newlines > 0 || line_comment {
                    self.newline(newlines > 1 && !self.after_open);
                    let at = match next {
                        Some(t) if t.role == Role::BraceClose => t.depth + 1,
                        Some(t) => self.indent_of(t),
                        None => 0,
                    };
                    self.indent(at);
                } else {
                    self.out.push(' ');
                }
            }
            self.out.push_str(&comment_text(text));
            self.after_open = false;
            comments = true;
            line_comment = piece.kind == T::LineComment;
            newlines = 0;
        }
        let Some(t) = next else { return };
        let Some(p) = prev else {
            if newlines > 0 || line_comment {
                self.newline(newlines > 1);
            } else if comments {
                self.out.push(' ');
            }
            return;
        };
        let closing = matches!(
            t.role,
            Role::BraceClose | Role::InitClose | Role::SpacedClose
        );
        if (newlines > 0 || line_comment) && !(t.join && !comments) {
            self.newline(newlines > 1 && !self.after_open && !closing);
            self.indent(self.indent_of(t));
        } else if comments || space(p, t) {
            self.out.push(' ');
        }
    }

    fn token(&mut self, t: &Tok) {
        self.out.push_str(&self.src[t.span.clone()]);
        match t.kind {
            T::LParen | T::LBracket => self.open += 1,
            T::RParen | T::RBracket => self.open = self.open.saturating_sub(1),
            _ => {}
        }
        match t.role {
            Role::InitOpen | Role::SpacedOpen => self.open += 1,
            Role::InitClose | Role::SpacedClose => self.open = self.open.saturating_sub(1),
            _ => {}
        }
        self.after_open = matches!(t.role, Role::BraceOpen | Role::InitOpen | Role::SpacedOpen);
    }
}

fn print(src: &str, toks: &[Tok]) -> String {
    let mut p = Printer {
        src,
        out: String::new(),
        open: 0,
        after_open: false,
    };
    let mut end = 0;
    let mut prev = None;
    for t in toks {
        p.gap(&src[end..t.span.start], prev, Some(t));
        p.token(t);
        end = t.span.end;
        prev = Some(t);
    }
    p.gap(&src[end..], prev, None);
    if !p.out.is_empty() {
        p.out.push('\n');
    }
    p.out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fmt(src: &str) -> String {
        let out = format(src).unwrap_or_else(|d| panic!("{d:?}"));
        assert_eq!(format(&out).unwrap(), out, "not idempotent");
        out
    }

    #[test]
    fn spaces_tokens() {
        assert_eq!(
            fmt("u8 f(u8  a,u8 b){return a+-b*(u8)c;}"),
            "u8 f(u8 a, u8 b) { return a + -b * (u8)c; }\n"
        );
        assert_eq!(fmt("u8*p=&g [ 3 ] . x;"), "u8* p = &g[3].x;\n");
        assert_eq!(fmt("u8 x=- -y;u8 z=& &w;"), "u8 x = - -y; u8 z = & &w;\n");
        assert_eq!(
            fmt("P p={ .a=1,.b={1,2} };"),
            "P p = { .a = 1, .b = {1, 2} };\n"
        );
        assert_eq!(fmt("bits B : u8{ u8 a:8; }"), "bits B: u8 { u8 a : 8; }\n");
        assert_eq!(
            fmt("optimize ( size ) inline void f ( ) { }"),
            "optimize(size) inline void f() {}\n"
        );
        assert_eq!(fmt("u8 R at ( 0xFF40 ) ;"), "u8 R at(0xFF40);\n");
        assert_eq!(
            fmt("cycles ( 1140 )bytes(9) void f() {}"),
            "cycles(1140) bytes(9) void f() {}\n"
        );
        assert_eq!(fmt("u8[3] * p = &a;"), "u8[3]* p = &a;\n");
        assert_eq!(
            fmt("void f(){for(;;){x ++;}}"),
            "void f() { for (;;) { x++; } }\n"
        );
    }

    #[test]
    fn indents_blocks_and_cases() {
        let src = "void f() {\nif (a) {\nx = 1;\n}\nelse\n{\ny = 2;\n}\nswitch (d) {\ncase A: x = 1;\ncase B:\nx = 2;\ny = 3;\ndefault: {\nz = 1;\n}\n}\n}\n";
        assert_eq!(
            fmt(src),
            "void f() {\n    if (a) {\n        x = 1;\n    } else {\n        y = 2;\n    }\n    switch (d) {\n        case A: x = 1;\n        case B:\n            x = 2;\n            y = 3;\n        default: {\n            z = 1;\n        }\n    }\n}\n"
        );
    }

    #[test]
    fn unbraced_bodies() {
        let src = "void f() {\nif (a)\nx = 1;\nelse if (b)\nx = 2;\nelse\nx = 3;\nwhile (c) x++;\ndo\nx++;\nwhile (d);\n}";
        assert_eq!(
            fmt(src),
            "void f() {\n    if (a)\n        x = 1;\n    else if (b)\n        x = 2;\n    else\n        x = 3;\n    while (c) x++;\n    do\n        x++;\n    while (d);\n}\n"
        );
    }

    #[test]
    fn continuation_lines() {
        let src = "void f() {\nu8 x = g(a,\nb, h(c,\nd));\nif (a &&\nb) {\n}\nconst u8 T[] = {\n1, 2,\n3,\n};\n}";
        assert_eq!(
            fmt(src),
            "void f() {\n    u8 x = g(a,\n        b, h(c,\n            d));\n    if (a &&\n        b) {\n    }\n    const u8 T[] = {\n        1, 2,\n        3,\n    };\n}\n"
        );
    }

    #[test]
    fn keeps_comments_and_one_blank_line() {
        let src = "\n\n// top\n\n\n\nimport \"a.spk\"; // trailing\n\nstruct S {\n\nu8 x; /* b */ u8 y;\n// last\n\n}\n\n\n/* end */\n\n";
        assert_eq!(
            fmt(src),
            "// top\n\nimport \"a.spk\"; // trailing\n\nstruct S {\n    u8 x; /* b */ u8 y;\n    // last\n}\n\n/* end */\n"
        );
    }

    #[test]
    fn attributes_on_their_own_line() {
        assert_eq!(
            fmt("interrupt(vblank)\nvoid f() {\n}\nfast_ram\n  u8 g;"),
            "interrupt(vblank)\nvoid f() {\n}\nfast_ram\nu8 g;\n"
        );
    }

    #[test]
    fn comment_blocks_joining() {
        assert_eq!(
            fmt("void f() {\nif (a) // why\n{\n}\n}"),
            "void f() {\n    if (a) // why\n    {\n    }\n}\n"
        );
    }

    #[test]
    fn keeps_crlf() {
        assert_eq!(
            fmt("u8 x;\r\n// c\r\nu8  y;\r\n"),
            "u8 x;\r\n// c\r\nu8 y;\r\n"
        );
    }

    #[test]
    fn rejects_broken_input() {
        assert!(format("void f( {").is_err());
    }
}
