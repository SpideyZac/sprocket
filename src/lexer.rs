use std::ops::Range;

use crate::diag::Diagnostic;

pub type Span = Range<usize>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenKind {
    Whitespace,
    LineComment,
    BlockComment,

    Ident,
    Int,
    Str,

    KwImport,
    KwPublic,
    KwConst,
    KwStruct,
    KwEnum,
    KwUnion,
    KwVoid,
    KwIf,
    KwElse,
    KwWhile,
    KwFor,
    KwDo,
    KwSwitch,
    KwCase,
    KwDefault,
    KwBreak,
    KwContinue,
    KwReturn,
    KwTrue,
    KwFalse,
    KwAsm,
    KwAt,
    KwIo,
    KwBits,
    KwReadonly,
    KwWriteonly,
    KwInterrupt,
    KwInline,
    KwNoinline,
    KwHot,
    KwCold,
    KwOptimize,
    KwFastRam,
    KwSram,

    LParen,
    RParen,
    LBrace,
    RBrace,
    LBracket,
    RBracket,
    Semi,
    Comma,
    Dot,
    Colon,
    Question,

    Plus,
    Minus,
    Star,
    Slash,
    Percent,
    Amp,
    Pipe,
    Caret,
    Tilde,
    Bang,
    Lt,
    Gt,
    Eq,
    LtEq,
    GtEq,
    EqEq,
    BangEq,
    AmpAmp,
    PipePipe,
    Shl,
    Shr,
    PlusPlus,
    MinusMinus,
    PlusEq,
    MinusEq,
    StarEq,
    SlashEq,
    PercentEq,
    AmpEq,
    PipeEq,
    CaretEq,
    ShlEq,
    ShrEq,
    /// `->`, only lexed so the parser can explain that Sprocket uses `.` through pointers.
    Arrow,

    /// A character or sequence the lexer could not make sense of; paired with a `LexError`.
    Error,
}

impl TokenKind {
    pub fn is_trivia(self) -> bool {
        matches!(
            self,
            TokenKind::Whitespace | TokenKind::LineComment | TokenKind::BlockComment
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Token {
    pub kind: TokenKind,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LexErrorKind {
    UnexpectedChar(char),
    UnterminatedString,
    UnterminatedBlockComment,
    BadEscape(char),
    MalformedNumber,
    LeadingZero,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LexError {
    pub kind: LexErrorKind,
    pub span: Span,
}

impl From<LexError> for Diagnostic {
    fn from(err: LexError) -> Self {
        let message = match err.kind {
            LexErrorKind::UnexpectedChar(c) => format!("unexpected character `{c}`"),
            LexErrorKind::UnterminatedString => "unterminated string literal".into(),
            LexErrorKind::UnterminatedBlockComment => "unterminated block comment".into(),
            LexErrorKind::BadEscape(c) => format!("unknown escape `\\{c}`"),
            LexErrorKind::MalformedNumber => "malformed integer literal".into(),
            LexErrorKind::LeadingZero => "decimal literals cannot start with `0`".into(),
        };
        let diag = Diagnostic::error(message, err.span);
        match err.kind {
            LexErrorKind::BadEscape(_) => diag.with_help(r#"valid escapes: \n \t \r \0 \\ \""#),
            LexErrorKind::LeadingZero => {
                diag.with_help("C would read this as octal; Sprocket has no octal literals")
            }
            _ => diag,
        }
    }
}

/// Lexes `src` losslessly: concatenating every token's text reproduces the input exactly.
pub fn lex(src: &str) -> (Vec<Token>, Vec<LexError>) {
    let mut lexer = Lexer {
        src,
        bytes: src.as_bytes(),
        pos: 0,
        tokens: Vec::new(),
        errors: Vec::new(),
    };
    while lexer.pos < lexer.bytes.len() {
        lexer.next_token();
    }
    (lexer.tokens, lexer.errors)
}

struct Lexer<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
    tokens: Vec<Token>,
    errors: Vec<LexError>,
}

impl Lexer<'_> {
    fn peek(&self, offset: usize) -> u8 {
        self.bytes.get(self.pos + offset).copied().unwrap_or(0)
    }

    fn push(&mut self, kind: TokenKind, start: usize) {
        self.tokens.push(Token {
            kind,
            span: start..self.pos,
        });
    }

    fn error(&mut self, kind: LexErrorKind, span: Span) {
        self.errors.push(LexError { kind, span });
    }

    fn next_token(&mut self) {
        let start = self.pos;
        let c = self.peek(0);
        let kind = match c {
            b' ' | b'\t' | b'\r' | b'\n' => {
                while matches!(self.peek(0), b' ' | b'\t' | b'\r' | b'\n') {
                    self.pos += 1;
                }
                TokenKind::Whitespace
            }
            b'/' if self.peek(1) == b'/' => {
                while self.pos < self.bytes.len() && self.peek(0) != b'\n' {
                    self.pos += 1;
                }
                TokenKind::LineComment
            }
            b'/' if self.peek(1) == b'*' => self.block_comment(start),
            b'a'..=b'z' | b'A'..=b'Z' | b'_' => {
                while matches!(self.peek(0), b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'_') {
                    self.pos += 1;
                }
                keyword(&self.src[start..self.pos]).unwrap_or(TokenKind::Ident)
            }
            b'0'..=b'9' => self.number(start),
            b'"' => self.string(start),
            _ if c.is_ascii() => self.punct(),
            _ => {
                let ch = self.src[start..].chars().next().unwrap();
                self.pos += ch.len_utf8();
                self.error(LexErrorKind::UnexpectedChar(ch), start..self.pos);
                TokenKind::Error
            }
        };
        self.push(kind, start);
    }

    fn block_comment(&mut self, start: usize) -> TokenKind {
        self.pos += 2;
        let mut depth = 1;
        while self.pos < self.bytes.len() {
            if self.peek(0) == b'/' && self.peek(1) == b'*' {
                depth += 1;
                self.pos += 2;
            } else if self.peek(0) == b'*' && self.peek(1) == b'/' {
                depth -= 1;
                self.pos += 2;
                if depth == 0 {
                    return TokenKind::BlockComment;
                }
            } else {
                self.pos += 1;
            }
        }
        self.error(LexErrorKind::UnterminatedBlockComment, start..self.pos);
        TokenKind::Error
    }

    fn number(&mut self, start: usize) -> TokenKind {
        let radix_digit: fn(u8) -> bool = match (self.peek(0), self.peek(1)) {
            (b'0', b'x' | b'X') => {
                self.pos += 2;
                |b| b.is_ascii_hexdigit()
            }
            (b'0', b'b' | b'B') => {
                self.pos += 2;
                |b| matches!(b, b'0' | b'1')
            }
            _ => |b| b.is_ascii_digit(),
        };
        let mut has_digit = false;
        while radix_digit(self.peek(0)) || self.peek(0) == b'_' {
            has_digit |= self.peek(0) != b'_';
            self.pos += 1;
        }
        let trailing_junk = self.peek(0).is_ascii_alphanumeric();
        while self.peek(0).is_ascii_alphanumeric() || self.peek(0) == b'_' {
            self.pos += 1;
        }
        if !has_digit || trailing_junk {
            self.error(LexErrorKind::MalformedNumber, start..self.pos);
            return TokenKind::Error;
        }
        let decimal = self.bytes[start..self.pos]
            .iter()
            .all(|b| b.is_ascii_digit() || *b == b'_');
        if decimal && self.bytes[start] == b'0' && self.pos - start > 1 {
            self.error(LexErrorKind::LeadingZero, start..self.pos);
            return TokenKind::Error;
        }
        TokenKind::Int
    }

    fn string(&mut self, start: usize) -> TokenKind {
        self.pos += 1;
        loop {
            match self.peek(0) {
                b'"' => {
                    self.pos += 1;
                    return TokenKind::Str;
                }
                b'\\' => {
                    let esc_start = self.pos;
                    self.pos += 1;
                    match self.peek(0) {
                        b'n' | b't' | b'r' | b'0' | b'\\' | b'"' => self.pos += 1,
                        b'\n' => {}
                        _ if self.pos >= self.bytes.len() => {}
                        _ => {
                            let ch = self.src[self.pos..].chars().next().unwrap();
                            self.pos += ch.len_utf8();
                            self.error(LexErrorKind::BadEscape(ch), esc_start..self.pos);
                        }
                    }
                }
                _ if self.pos >= self.bytes.len() || self.peek(0) == b'\n' => {
                    self.error(LexErrorKind::UnterminatedString, start..self.pos);
                    return TokenKind::Error;
                }
                _ => self.pos += 1,
            }
        }
    }

    fn punct(&mut self) -> TokenKind {
        use TokenKind::*;
        const TABLE: &[(&str, TokenKind)] = &[
            ("<<=", ShlEq),
            (">>=", ShrEq),
            ("<=", LtEq),
            (">=", GtEq),
            ("==", EqEq),
            ("!=", BangEq),
            ("&&", AmpAmp),
            ("||", PipePipe),
            ("<<", Shl),
            (">>", Shr),
            ("++", PlusPlus),
            ("--", MinusMinus),
            ("->", Arrow),
            ("+=", PlusEq),
            ("-=", MinusEq),
            ("*=", StarEq),
            ("/=", SlashEq),
            ("%=", PercentEq),
            ("&=", AmpEq),
            ("|=", PipeEq),
            ("^=", CaretEq),
            ("(", LParen),
            (")", RParen),
            ("{", LBrace),
            ("}", RBrace),
            ("[", LBracket),
            ("]", RBracket),
            (";", Semi),
            (",", Comma),
            (".", Dot),
            (":", Colon),
            ("?", Question),
            ("+", Plus),
            ("-", Minus),
            ("*", Star),
            ("/", Slash),
            ("%", Percent),
            ("&", Amp),
            ("|", Pipe),
            ("^", Caret),
            ("~", Tilde),
            ("!", Bang),
            ("<", Lt),
            (">", Gt),
            ("=", Eq),
        ];
        let rest = &self.src[self.pos..];
        for &(text, kind) in TABLE {
            if rest.starts_with(text) {
                self.pos += text.len();
                return kind;
            }
        }
        let start = self.pos;
        self.pos += 1;
        self.error(
            LexErrorKind::UnexpectedChar(self.bytes[start] as char),
            start..self.pos,
        );
        Error
    }
}

/// Every keyword and its token. `union` and `asm` are reserved for later.
pub const KEYWORDS: [(&str, TokenKind); 34] = [
    ("import", TokenKind::KwImport),
    ("public", TokenKind::KwPublic),
    ("const", TokenKind::KwConst),
    ("struct", TokenKind::KwStruct),
    ("enum", TokenKind::KwEnum),
    ("union", TokenKind::KwUnion),
    ("void", TokenKind::KwVoid),
    ("if", TokenKind::KwIf),
    ("else", TokenKind::KwElse),
    ("while", TokenKind::KwWhile),
    ("for", TokenKind::KwFor),
    ("do", TokenKind::KwDo),
    ("switch", TokenKind::KwSwitch),
    ("case", TokenKind::KwCase),
    ("default", TokenKind::KwDefault),
    ("break", TokenKind::KwBreak),
    ("continue", TokenKind::KwContinue),
    ("return", TokenKind::KwReturn),
    ("true", TokenKind::KwTrue),
    ("false", TokenKind::KwFalse),
    ("asm", TokenKind::KwAsm),
    ("at", TokenKind::KwAt),
    ("io", TokenKind::KwIo),
    ("bits", TokenKind::KwBits),
    ("readonly", TokenKind::KwReadonly),
    ("writeonly", TokenKind::KwWriteonly),
    ("interrupt", TokenKind::KwInterrupt),
    ("inline", TokenKind::KwInline),
    ("noinline", TokenKind::KwNoinline),
    ("hot", TokenKind::KwHot),
    ("cold", TokenKind::KwCold),
    ("optimize", TokenKind::KwOptimize),
    ("fast_ram", TokenKind::KwFastRam),
    ("sram", TokenKind::KwSram),
];

fn keyword(text: &str) -> Option<TokenKind> {
    KEYWORDS.iter().find(|k| k.0 == text).map(|k| k.1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use TokenKind::*;

    fn kinds(src: &str) -> Vec<TokenKind> {
        let (tokens, errors) = lex(src);
        assert!(errors.is_empty(), "{errors:?}");
        tokens
            .into_iter()
            .map(|t| t.kind)
            .filter(|k| !k.is_trivia())
            .collect()
    }

    #[test]
    fn lossless() {
        let src = "import \"player.spk\";\n/* a /* nested */ c */ u8 x = 0x1F; // hi\n\u{e9}";
        let (tokens, _) = lex(src);
        let rebuilt: String = tokens.iter().map(|t| &src[t.span.clone()]).collect();
        assert_eq!(rebuilt, src);
    }

    #[test]
    fn declaration() {
        assert_eq!(
            kinds("const u8 MAX_ENEMIES = 8;"),
            [KwConst, Ident, Ident, Eq, Int, Semi]
        );
    }

    #[test]
    fn longest_operator_wins() {
        assert_eq!(
            kinds("a <<= b >> c && d != e ++"),
            [
                Ident, ShlEq, Ident, Shr, Ident, AmpAmp, Ident, BangEq, Ident, PlusPlus
            ]
        );
        assert_eq!(
            kinds("p->x - -y"),
            [Ident, Arrow, Ident, Minus, Minus, Ident]
        );
    }

    #[test]
    fn numbers() {
        assert_eq!(kinds("0 255 0xFF 0b1010_0101 1_000"), [Int; 5]);
        for bad in ["0x", "12ab", "0b102", "0b_"] {
            let (_, errors) = lex(bad);
            assert_eq!(errors[0].kind, LexErrorKind::MalformedNumber, "{bad}");
        }
        for octal_looking in ["08", "010", "0_1"] {
            let (_, errors) = lex(octal_looking);
            assert_eq!(errors[0].kind, LexErrorKind::LeadingZero, "{octal_looking}");
        }
        assert_eq!(kinds("0 0x0 0b0"), [Int, Int, Int]);
    }

    #[test]
    fn strings() {
        assert_eq!(kinds(r#""hi \"there\"\n""#), [Str]);
        let (_, errors) = lex("\"open\nx");
        assert_eq!(errors[0].kind, LexErrorKind::UnterminatedString);
        let (_, errors) = lex(r#""\q""#);
        assert_eq!(errors[0].kind, LexErrorKind::BadEscape('q'));
    }

    #[test]
    fn errors_recover() {
        let (tokens, errors) = lex("a @ b /* open");
        assert_eq!(errors.len(), 2);
        assert_eq!(errors[0].kind, LexErrorKind::UnexpectedChar('@'));
        assert_eq!(errors[1].kind, LexErrorKind::UnterminatedBlockComment);
        assert_eq!(tokens.last().unwrap().kind, Error);
    }
}
