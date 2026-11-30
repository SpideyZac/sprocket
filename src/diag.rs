use std::fmt::Write;

use crate::lexer::Span;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    pub message: String,
    pub span: Span,
    pub help: Option<String>,
    /// A warning: worth knowing, but the build goes on.
    pub warning: bool,
}

impl Diagnostic {
    pub fn error(message: impl Into<String>, span: Span) -> Self {
        Diagnostic {
            message: message.into(),
            span,
            help: None,
            warning: false,
        }
    }

    pub fn warning(message: impl Into<String>, span: Span) -> Self {
        Diagnostic {
            warning: true,
            ..Diagnostic::error(message, span)
        }
    }

    pub fn with_help(mut self, help: impl Into<String>) -> Self {
        self.help = Some(help.into());
        self
    }

    /// Renders as `path:line:col: error: msg` (or `warning:`), then the source line and a caret
    /// underline.
    pub fn render(&self, path: &str, src: &str) -> String {
        let start = self.span.start.min(src.len());
        let line_start = src[..start].rfind('\n').map_or(0, |i| i + 1);
        let line_end = src[start..]
            .find(['\n', '\r'])
            .map_or(src.len(), |i| start + i);
        let line_no = src[..start].matches('\n').count() + 1;
        let col = src[line_start..start].chars().count() + 1;
        let text = &src[line_start..line_end];
        let underline_len = src[start..self.span.end.clamp(start, line_end)]
            .chars()
            .count()
            .max(1);
        let gutter = " ".repeat(line_no.to_string().len());

        let kind = if self.warning { "warning" } else { "error" };
        let mut out = format!("{path}:{line_no}:{col}: {kind}: {}\n", self.message);
        let _ = writeln!(out, "{gutter} |");
        let _ = writeln!(out, "{line_no} | {text}");
        let _ = writeln!(
            out,
            "{gutter} | {}{}",
            src[line_start..start]
                .chars()
                .map(|c| if c == '\t' { '\t' } else { ' ' })
                .collect::<String>(),
            "^".repeat(underline_len)
        );
        if let Some(help) = &self.help {
            let _ = writeln!(out, "{gutter} = help: {help}");
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_caret_under_span() {
        let src = "void main() {\r\n  u8 x = 0x1G;\r\n}\r\n";
        let start = src.find("0x1G").unwrap();
        let diag = Diagnostic::error("malformed number", start..start + 4)
            .with_help("hex digits are 0-9, a-f");
        assert_eq!(
            diag.render("t.spk", src),
            "t.spk:2:10: error: malformed number\n  |\n2 |   u8 x = 0x1G;\n  |          ^^^^\n  = help: hex digits are 0-9, a-f\n"
        );
    }

    #[test]
    fn caret_follows_tabs() {
        let src = "\tu8 é = 1;";
        let start = src.find('=').unwrap();
        let out = Diagnostic::error("x", start..start + 1).render("t.spk", src);
        assert!(out.contains("1 | \tu8 é = 1;\n  | \t     ^\n"), "{out}");
    }
}
