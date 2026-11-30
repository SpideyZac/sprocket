//! A small XML parser for asset files such as Tiled maps: elements, attributes, and text, with
//! comments, processing instructions, doctypes, CDATA, and character references handled.

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Element {
    pub name: String,
    pub attrs: Vec<(String, String)>,
    pub children: Vec<Element>,
    /// The text directly inside this element, concatenated.
    pub text: String,
}

impl Element {
    pub fn attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }

    pub fn children_named<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Element> {
        self.children.iter().filter(move |c| c.name == name)
    }
}

/// Parses a document and returns its root element.
pub fn parse(src: &str) -> Result<Element, String> {
    let mut p = Parser { src, at: 0 };
    p.misc()?;
    let root = p.element(0)?;
    p.misc()?;
    if p.at < src.len() {
        return Err(p.error("content after the root element"));
    }
    Ok(root)
}

/// Deeper nesting is refused so no input can overflow the stack.
const MAX_DEPTH: usize = 256;

struct Parser<'a> {
    src: &'a str,
    at: usize,
}

impl Parser<'_> {
    fn rest(&self) -> &str {
        &self.src[self.at..]
    }

    fn error(&self, msg: &str) -> String {
        let line = self.src[..self.at].matches('\n').count() + 1;
        format!("bad XML on line {line}: {msg}")
    }

    fn skip_space(&mut self) {
        let n = self.rest().len() - self.rest().trim_start().len();
        self.at += n;
    }

    fn skip_past(&mut self, end: &str) -> Result<(), String> {
        match self.rest().find(end) {
            Some(i) => {
                self.at += i + end.len();
                Ok(())
            }
            None => Err(self.error(&format!("missing `{end}`"))),
        }
    }

    /// Whitespace, comments, processing instructions, and doctypes outside the root.
    fn misc(&mut self) -> Result<(), String> {
        loop {
            self.skip_space();
            let r = self.rest();
            if r.starts_with("<?") {
                self.skip_past("?>")?;
            } else if r.starts_with("<!--") {
                self.skip_past("-->")?;
            } else if r.starts_with("<!") {
                self.skip_past(">")?;
            } else {
                return Ok(());
            }
        }
    }

    fn name(&mut self) -> Result<String, String> {
        let r = self.rest();
        let n = r
            .find(|c: char| c.is_whitespace() || matches!(c, '/' | '>' | '=' | '<'))
            .unwrap_or(r.len());
        if n == 0 {
            return Err(self.error("expected a name"));
        }
        let name = r[..n].to_string();
        self.at += n;
        Ok(name)
    }

    fn element(&mut self, depth: usize) -> Result<Element, String> {
        if depth > MAX_DEPTH {
            return Err(self.error("elements are nested too deeply"));
        }
        if !self.rest().starts_with('<') {
            return Err(self.error("expected an element"));
        }
        self.at += 1;
        let name = self.name()?;
        let mut el = Element {
            name,
            attrs: Vec::new(),
            children: Vec::new(),
            text: String::new(),
        };
        loop {
            self.skip_space();
            let r = self.rest();
            if r.starts_with("/>") {
                self.at += 2;
                return Ok(el);
            }
            if r.starts_with('>') {
                self.at += 1;
                break;
            }
            let attr = self.name()?;
            self.skip_space();
            if !self.rest().starts_with('=') {
                return Err(self.error("expected `=` after an attribute name"));
            }
            self.at += 1;
            self.skip_space();
            let quote = self
                .rest()
                .chars()
                .next()
                .filter(|c| matches!(c, '"' | '\''))
                .ok_or_else(|| self.error("expected a quoted attribute value"))?;
            self.at += 1;
            let end = self
                .rest()
                .find(quote)
                .ok_or_else(|| self.error("unterminated attribute value"))?;
            let value = self.unescape(&self.rest()[..end])?;
            self.at += end + 1;
            el.attrs.push((attr, value));
        }
        loop {
            let r = self.rest();
            if r.starts_with("</") {
                self.at += 2;
                let close = self.name()?;
                if close != el.name {
                    return Err(self.error(&format!("`</{close}>` closes `<{}>`", el.name)));
                }
                self.skip_space();
                if !self.rest().starts_with('>') {
                    return Err(self.error("expected `>`"));
                }
                self.at += 1;
                return Ok(el);
            } else if r.starts_with("<!--") {
                self.skip_past("-->")?;
            } else if r.starts_with("<![CDATA[") {
                self.at += 9;
                let end = self
                    .rest()
                    .find("]]>")
                    .ok_or_else(|| self.error("unterminated CDATA"))?;
                el.text.push_str(&self.rest()[..end]);
                self.at += end + 3;
            } else if r.starts_with("<?") {
                self.skip_past("?>")?;
            } else if r.starts_with('<') {
                el.children.push(self.element(depth + 1)?);
            } else if r.is_empty() {
                return Err(self.error(&format!("`<{}>` is never closed", el.name)));
            } else {
                let end = r.find('<').unwrap_or(r.len());
                let text = self.unescape(&r[..end])?;
                el.text.push_str(&text);
                self.at += end;
            }
        }
    }

    fn unescape(&self, s: &str) -> Result<String, String> {
        let mut out = String::new();
        let mut rest = s;
        while let Some(i) = rest.find('&') {
            out.push_str(&rest[..i]);
            let end = rest[i..]
                .find(';')
                .ok_or_else(|| self.error("unterminated `&` reference"))?;
            let name = &rest[i + 1..i + end];
            let c = match name {
                "amp" => '&',
                "lt" => '<',
                "gt" => '>',
                "quot" => '"',
                "apos" => '\'',
                _ => {
                    let code = if let Some(h) = name.strip_prefix("#x") {
                        u32::from_str_radix(h, 16).ok()
                    } else if let Some(d) = name.strip_prefix('#') {
                        d.parse().ok()
                    } else {
                        None
                    };
                    code.and_then(char::from_u32)
                        .ok_or_else(|| self.error(&format!("unknown reference `&{name};`")))?
                }
            };
            out.push(c);
            rest = &rest[i + end + 1..];
        }
        out.push_str(rest);
        Ok(out)
    }
}

/// Decodes standard base64, ignoring whitespace.
pub fn base64(s: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut acc = 0u32;
    let mut bits = 0;
    let mut padding = 0;
    for c in s.chars().filter(|c| !c.is_whitespace()) {
        let v = match c {
            'A'..='Z' => c as u32 - 'A' as u32,
            'a'..='z' => c as u32 - 'a' as u32 + 26,
            '0'..='9' => c as u32 - '0' as u32 + 52,
            '+' => 62,
            '/' => 63,
            '=' => {
                padding += 1;
                continue;
            }
            _ => return Err(format!("bad base64 character `{c}`")),
        };
        if padding > 0 {
            return Err("base64 data continues after `=`".into());
        }
        acc = acc << 6 | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_elements_attributes_and_text() {
        let doc = parse(
            "<?xml version=\"1.0\"?>\n<!-- c --><!DOCTYPE m>\n<map w='3' name=\"a &amp; b\">\
             <layer id=\"1\"/><data>1,2,<!-- x -->&#51;<![CDATA[<4>]]></data></map>\n",
        )
        .unwrap();
        assert_eq!(doc.name, "map");
        assert_eq!(doc.attr("w"), Some("3"));
        assert_eq!(doc.attr("name"), Some("a & b"));
        assert_eq!(doc.children.len(), 2);
        assert_eq!(doc.children_named("data").next().unwrap().text, "1,2,3<4>");
    }

    #[test]
    fn errors() {
        assert_eq!(
            parse("<a><b></a>"),
            Err("bad XML on line 1: `</a>` closes `<b>`".into())
        );
        assert_eq!(
            parse("<a>\n<b>"),
            Err("bad XML on line 2: `<b>` is never closed".into())
        );
        assert_eq!(
            parse("<a x=1/>"),
            Err("bad XML on line 1: expected a quoted attribute value".into())
        );
        assert!(parse("<a>&nope;</a>").is_err());
        assert!(parse("<a/><b/>").is_err());
        let deep = "<a>".repeat(1000);
        assert!(parse(&deep).is_err());
    }

    #[test]
    fn decodes_base64() {
        assert_eq!(base64("aGVsbG8=").unwrap(), b"hello");
        assert_eq!(base64(" AAEC\nAwQF ").unwrap(), [0, 1, 2, 3, 4, 5]);
        assert!(base64("a$b").is_err());
        assert!(base64("aa=a").is_err());
    }
}
