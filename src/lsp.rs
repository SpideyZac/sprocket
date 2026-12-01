//! `sprk lsp`: a Language Server Protocol server on standard input and output. Diagnostics,
//! definitions, references, hovers with types and costs, completion, inlay hints, renames, and
//! formatting, from [`sprk::ide`].

use std::collections::HashMap;
use std::io::BufReader;
use std::path::{Path, PathBuf};

use sprk::codegen::OptLevel;
use sprk::debug::Lines;
use sprk::ide::{Analysis, Kind};
use sprk::json::Value as Json;

use crate::dap::{read_message, write_message};

struct Doc {
    uri: String,
    text: String,
}

struct Server {
    docs: HashMap<PathBuf, Doc>,
    opt: OptLevel,
    /// The last analysis rooted at each file that got as far as sema, for when an edit breaks
    /// the syntax.
    good: HashMap<PathBuf, Analysis>,
    /// Where copies of the standard library's files are, for going to their declarations.
    std_dir: PathBuf,
    shutdown: bool,
}

/// Runs the server until the client says `exit`. Returns whether it shut down cleanly.
pub fn serve() -> bool {
    let mut input = BufReader::new(std::io::stdin().lock());
    let mut s = Server {
        docs: HashMap::new(),
        opt: OptLevel::O0,
        good: HashMap::new(),
        std_dir: std::env::temp_dir().join(format!("sprk-std-{}", env!("CARGO_PKG_VERSION"))),
        shutdown: false,
    };
    while let Some(msg) = read_message(&mut input) {
        let method = msg
            .get("method")
            .and_then(Json::as_str)
            .unwrap_or("")
            .to_string();
        let params = msg.get("params").cloned().unwrap_or(Json::Null);
        if method == "exit" {
            return s.shutdown;
        }
        let result = s.dispatch(&method, &params);
        if let Some(id) = msg.get("id") {
            let mut reply = vec![("jsonrpc", Json::from("2.0")), ("id", id.clone())];
            match result {
                Ok(r) => reply.push(("result", r)),
                Err((code, message)) => reply.push((
                    "error",
                    Json::object([("code", Json::from(code)), ("message", message.into())]),
                )),
            }
            write_message(&mut std::io::stdout(), &Json::object(reply));
        }
    }
    false
}

fn notify(method: &str, params: Json) {
    write_message(
        &mut std::io::stdout(),
        &Json::object([
            ("jsonrpc", "2.0".into()),
            ("method", method.into()),
            ("params", params),
        ]),
    );
}

/// The path a `file:` URI names.
fn uri_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let bytes = rest.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    let mut path = String::from_utf8(out).ok()?;
    // `/c:/x` on Windows is `c:/x`.
    if path.len() > 2 && path.as_bytes()[0] == b'/' && path.as_bytes()[2] == b':' {
        path.remove(0);
    }
    Some(PathBuf::from(path))
}

/// A `file:` URI for an absolute path.
fn path_uri(path: &Path) -> String {
    let text = path.display().to_string().replace('\\', "/");
    let text = text.strip_prefix("//?/").unwrap_or(&text).to_string();
    let mut out = String::from("file://");
    if !text.starts_with('/') {
        out.push('/');
    }
    for b in text.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => {
                out.push(b as char);
            }
            // A drive's colon, as in `file:///c:/x`.
            b':' if out.len() == 9 => out.push(':'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn key(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// A byte offset from an LSP position (a line and a count of UTF-16 units).
fn offset(src: &str, lines: &Lines, pos: &Json) -> usize {
    let line = pos.get("line").and_then(Json::as_f64).unwrap_or(0.0) as u32;
    let ch = pos.get("character").and_then(Json::as_f64).unwrap_or(0.0) as usize;
    let Some(start) = lines.start(line) else {
        return src.len();
    };
    let mut units = 0;
    for (i, c) in src[start as usize..].char_indices() {
        if units >= ch || c == '\n' || c == '\r' {
            return start as usize + i;
        }
        units += c.len_utf16();
    }
    src.len()
}

fn position(src: &str, lines: &Lines, at: usize) -> Json {
    let at = at.min(src.len());
    let line = lines.line(at as u32);
    let start = lines.start(line).unwrap_or(0) as usize;
    let ch: usize = src[start..at].chars().map(char::len_utf16).sum();
    Json::object([
        ("line", Json::from(i64::from(line))),
        ("character", Json::from(ch as i64)),
    ])
}

fn range(src: &str, lines: &Lines, span: &std::ops::Range<usize>) -> Json {
    Json::object([
        ("start", position(src, lines, span.start)),
        ("end", position(src, lines, span.end)),
    ])
}

type Reply = Result<Json, (i64, String)>;

const INVALID: i64 = -32602;
const FAILED: i64 = -32803;

impl Server {
    fn dispatch(&mut self, method: &str, p: &Json) -> Reply {
        match method {
            "initialize" => {
                if let Some(flag) = p
                    .get("initializationOptions")
                    .and_then(|o| o.get("optimization"))
                    .and_then(Json::as_str)
                {
                    self.opt = OptLevel::from_flag(flag)
                        .ok_or((INVALID, format!("unknown optimization `{flag}`")))?;
                }
                Ok(Json::object([
                    (
                        "capabilities",
                        Json::object([
                            (
                                "textDocumentSync",
                                Json::object([
                                    ("openClose", true.into()),
                                    ("change", Json::from(1i64)),
                                    ("save", true.into()),
                                ]),
                            ),
                            ("hoverProvider", true.into()),
                            ("definitionProvider", true.into()),
                            ("referencesProvider", true.into()),
                            ("renameProvider", true.into()),
                            (
                                "completionProvider",
                                Json::object([("triggerCharacters", vec![Json::from(".")].into())]),
                            ),
                            ("inlayHintProvider", true.into()),
                            ("documentFormattingProvider", true.into()),
                        ]),
                    ),
                    (
                        "serverInfo",
                        Json::object([
                            ("name", "sprk".into()),
                            ("version", env!("CARGO_PKG_VERSION").into()),
                        ]),
                    ),
                ]))
            }
            "initialized"
            | "$/cancelRequest"
            | "$/setTrace"
            | "workspace/didChangeConfiguration" => Ok(Json::Null),
            "shutdown" => {
                self.shutdown = true;
                Ok(Json::Null)
            }
            "textDocument/didOpen" | "textDocument/didChange" | "textDocument/didSave" => {
                let doc = p
                    .get("textDocument")
                    .ok_or((INVALID, "no document".into()))?;
                let uri = doc
                    .get("uri")
                    .and_then(Json::as_str)
                    .unwrap_or("")
                    .to_string();
                let path = uri_path(&uri).ok_or((INVALID, format!("not a file: {uri}")))?;
                let text = match method {
                    "textDocument/didOpen" => {
                        doc.get("text").and_then(Json::as_str).map(String::from)
                    }
                    "textDocument/didChange" => p
                        .get("contentChanges")
                        .and_then(Json::as_array)
                        .and_then(|c| c.last())
                        .and_then(|c| c.get("text"))
                        .and_then(Json::as_str)
                        .map(String::from),
                    _ => None,
                };
                if let Some(text) = text {
                    self.docs.insert(key(&path), Doc { uri, text });
                }
                self.publish();
                Ok(Json::Null)
            }
            "textDocument/didClose" => {
                let uri = p
                    .get("textDocument")
                    .and_then(|d| d.get("uri"))
                    .and_then(Json::as_str)
                    .unwrap_or("");
                if let Some(path) = uri_path(uri) {
                    self.docs.remove(&key(&path));
                    self.good.remove(&key(&path));
                }
                notify(
                    "textDocument/publishDiagnostics",
                    Json::object([("uri", uri.into()), ("diagnostics", Vec::new().into())]),
                );
                Ok(Json::Null)
            }
            "textDocument/hover" => self.at(p, |_, a, file, at| {
                Ok(match a.hover(file, at) {
                    Some(text) => Json::object([(
                        "contents",
                        Json::object([("kind", "markdown".into()), ("value", text.into())]),
                    )]),
                    None => Json::Null,
                })
            }),
            "textDocument/definition" => self.at(p, |s, a, file, at| {
                Ok(match a.definition(file, at) {
                    Some((f, span)) => s.location(a, f, &span),
                    None => Json::Null,
                })
            }),
            "textDocument/references" => self.at(p, |s, a, file, at| {
                let list: Vec<Json> = a
                    .references(file, at)
                    .iter()
                    .map(|(f, span)| s.location(a, *f, span))
                    .collect();
                Ok(list.into())
            }),
            "textDocument/rename" => {
                let to = p
                    .get("newName")
                    .and_then(Json::as_str)
                    .unwrap_or("")
                    .to_string();
                self.at(p, move |s, a, file, at| {
                    let edits = a.rename(file, at, &to).map_err(|e| (FAILED, e))?;
                    let mut changes: Vec<(String, Json)> = Vec::new();
                    for (f, span) in edits {
                        let uri = s.uri_of(a, f);
                        let edit = Json::object([
                            ("range", range(&a.files[f].src, &a.lines[f], &span)),
                            ("newText", to.clone().into()),
                        ]);
                        match changes.iter_mut().find(|c| c.0 == uri) {
                            Some((_, Json::Array(list))) => list.push(edit),
                            _ => changes.push((uri, vec![edit].into())),
                        }
                    }
                    Ok(Json::object([("changes", Json::Object(changes))]))
                })
            }
            "textDocument/completion" => {
                let (path, doc) = self.doc(p)?;
                let text = doc.text.clone();
                let lines = Lines::new(&text);
                let at = offset(&text, &lines, p.get("position").unwrap_or(&Json::Null));
                self.refresh(&path);
                let Some(a) = self.good.get(&key(&path)) else {
                    return Ok(Vec::new().into());
                };
                let Some(file) = a.file_named(&path) else {
                    return Ok(Vec::new().into());
                };
                let items: Vec<Json> = a
                    .complete(file, &text, at)
                    .into_iter()
                    .map(|c| {
                        let kind = match c.kind {
                            Kind::Keyword => 14,
                            Kind::Type => 22,
                            Kind::Function => 3,
                            Kind::Variable => 6,
                            Kind::Field => 5,
                            Kind::Variant => 20,
                        };
                        Json::object([
                            ("label", c.label.into()),
                            ("kind", Json::from(kind as i64)),
                            ("detail", c.detail.into()),
                        ])
                    })
                    .collect();
                Ok(items.into())
            }
            "textDocument/inlayHint" => self.at_doc(p, |_, a, file| {
                let src = &a.files[file].src;
                let hints: Vec<Json> = a
                    .inlay_hints(file)
                    .into_iter()
                    .map(|(at, label)| {
                        let param = label.ends_with(':');
                        Json::object([
                            ("position", position(src, &a.lines[file], at)),
                            ("label", label.into()),
                            ("kind", Json::from(if param { 2i64 } else { 1 })),
                            ("paddingRight", param.into()),
                            ("paddingLeft", (!param).into()),
                        ])
                    })
                    .collect();
                Ok(hints.into())
            }),
            "textDocument/formatting" => {
                let (_, doc) = self.doc(p)?;
                let text = &doc.text;
                Ok(match sprk::fmt::format(text) {
                    Ok(out) if &out != text => {
                        let lines = Lines::new(text);
                        vec![Json::object([
                            ("range", range(text, &lines, &(0..text.len()))),
                            ("newText", out.into()),
                        ])]
                        .into()
                    }
                    _ => Vec::new().into(),
                })
            }
            m if m.starts_with("$/") => Ok(Json::Null),
            other => Err((-32601, format!("`{other}` is not supported"))),
        }
    }

    fn doc(&self, p: &Json) -> Result<(PathBuf, &Doc), (i64, String)> {
        let uri = p
            .get("textDocument")
            .and_then(|d| d.get("uri"))
            .and_then(Json::as_str)
            .ok_or((INVALID, "no document".to_string()))?;
        let path = uri_path(uri).ok_or((INVALID, format!("not a file: {uri}")))?;
        let doc = self
            .docs
            .get(&key(&path))
            .ok_or((INVALID, format!("{uri} is not open")))?;
        Ok((path, doc))
    }

    /// Answers a request about the document and position in `p`.
    fn at(&mut self, p: &Json, f: impl FnOnce(&Server, &Analysis, usize, usize) -> Reply) -> Reply {
        let (path, _) = self.doc(p)?;
        self.refresh(&path);
        let Some(a) = self.good.get(&key(&path)) else {
            return Ok(Json::Null);
        };
        let Some(file) = a.file_named(&path) else {
            return Ok(Json::Null);
        };
        let at = offset(
            &a.files[file].src,
            &a.lines[file],
            p.get("position").unwrap_or(&Json::Null),
        );
        f(self, a, file, at)
    }

    /// Answers a request about the document in `p`.
    fn at_doc(&mut self, p: &Json, f: impl FnOnce(&Server, &Analysis, usize) -> Reply) -> Reply {
        let (path, _) = self.doc(p)?;
        self.refresh(&path);
        let Some(a) = self.good.get(&key(&path)) else {
            return Ok(Vec::new().into());
        };
        match a.file_named(&path) {
            Some(file) => f(self, a, file),
            None => Ok(Vec::new().into()),
        }
    }

    /// Analyzes the program rooted at `path` with the open documents' text, keeping it if it
    /// parsed: after an edit that breaks the syntax, answers come from the last one that did.
    fn refresh(&mut self, path: &Path) {
        if let Some(a) = self.analyze(path)
            && a.parsed()
        {
            self.good.insert(key(path), a);
        }
    }

    fn analyze(&self, path: &Path) -> Option<Analysis> {
        let docs = &self.docs;
        Analysis::new(
            path,
            |p| match docs.get(&key(p)) {
                Some(d) => Ok(d.text.clone().into_bytes()),
                None => std::fs::read(p),
            },
            self.opt,
        )
        .ok()
    }

    /// The URI for file `f` of an analysis: the open document's, or a copy of a standard library
    /// file.
    fn uri_of(&self, a: &Analysis, f: usize) -> String {
        let file = &a.files[f];
        if file.std {
            let path = self.std_dir.join(&file.path);
            if let Some(dir) = path.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            if std::fs::read_to_string(&path).ok().as_deref() != Some(file.src.as_str()) {
                let _ = std::fs::write(&path, &file.src);
            }
            return path_uri(&path);
        }
        match self.docs.get(&key(&file.path)) {
            Some(d) => d.uri.clone(),
            None => path_uri(&std::path::absolute(&file.path).unwrap_or(file.path.clone())),
        }
    }

    fn location(&self, a: &Analysis, f: usize, span: &std::ops::Range<usize>) -> Json {
        Json::object([
            ("uri", self.uri_of(a, f).into()),
            ("range", range(&a.files[f].src, &a.lines[f], span)),
        ])
    }

    /// Publishes each open document's diagnostics, from the program it is the root of.
    fn publish(&mut self) {
        let paths: Vec<PathBuf> = self.docs.keys().cloned().collect();
        for path in paths {
            let Some(a) = self.analyze(&path) else {
                continue;
            };
            let list: Vec<Json> = a
                .diags
                .iter()
                .filter(|(f, _)| *f == 0)
                .map(|(_, d)| {
                    let src = &a.files[0].src;
                    let mut message = d.message.clone();
                    if let Some(h) = &d.help {
                        message.push_str(&format!("\nhelp: {h}"));
                    }
                    Json::object([
                        ("range", range(src, &a.lines[0], &d.span)),
                        ("severity", Json::from(if d.warning { 2i64 } else { 1 })),
                        ("source", "sprk".into()),
                        ("message", message.into()),
                    ])
                })
                .collect();
            let uri = self.docs[&path].uri.clone();
            notify(
                "textDocument/publishDiagnostics",
                Json::object([("uri", uri.into()), ("diagnostics", list.into())]),
            );
            if a.parsed() {
                self.good.insert(path, a);
            }
        }
    }
}
