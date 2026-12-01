//! Drives `sprk lsp` the way an editor does.

use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;

use sprk::json::{self, Value};

struct Client {
    child: Child,
    input: ChildStdin,
    messages: Receiver<Value>,
    id: i64,
    notes: Vec<Value>,
}

fn obj<'a>(fields: impl IntoIterator<Item = (&'a str, Value)>) -> Value {
    Value::object(fields)
}

fn num(n: i64) -> Value {
    Value::from(n)
}

impl Client {
    fn start() -> Client {
        let mut child = Command::new(env!("CARGO_BIN_EXE_sprk"))
            .arg("lsp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let input = child.stdin.take().unwrap();
        let mut output = BufReader::new(child.stdout.take().unwrap());
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            loop {
                let mut len = 0;
                loop {
                    let mut line = String::new();
                    if output.read_line(&mut line).unwrap_or(0) == 0 {
                        return;
                    }
                    let line = line.trim_end();
                    if line.is_empty() {
                        break;
                    }
                    if let Some(v) = line.strip_prefix("Content-Length: ") {
                        len = v.parse().unwrap();
                    }
                }
                let mut body = vec![0; len];
                output.read_exact(&mut body).unwrap();
                if tx
                    .send(json::parse(&String::from_utf8(body).unwrap()).unwrap())
                    .is_err()
                {
                    return;
                }
            }
        });
        Client {
            child,
            input,
            messages: rx,
            id: 0,
            notes: Vec::new(),
        }
    }

    fn send(&mut self, msg: Value) {
        let text = msg.to_string();
        write!(self.input, "Content-Length: {}\r\n\r\n{text}", text.len()).unwrap();
        self.input.flush().unwrap();
    }

    fn notify(&mut self, method: &str, params: Value) {
        self.send(obj([
            ("jsonrpc", "2.0".into()),
            ("method", method.into()),
            ("params", params),
        ]));
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.id += 1;
        let id = self.id;
        self.send(obj([
            ("jsonrpc", "2.0".into()),
            ("id", num(id)),
            ("method", method.into()),
            ("params", params),
        ]));
        loop {
            let m = self
                .messages
                .recv_timeout(Duration::from_secs(30))
                .expect("the server answers");
            if m.get("id").and_then(Value::as_f64) == Some(id as f64) {
                return m;
            }
            self.notes.push(m);
        }
    }

    fn result(&mut self, method: &str, params: Value) -> Value {
        let r = self.request(method, params);
        assert!(r.get("error").is_none(), "{r}");
        r.get("result").cloned().unwrap()
    }

    /// The diagnostics published last for `uri`, waiting for them if needed.
    fn diagnostics(&mut self, uri: &str) -> Vec<Value> {
        loop {
            if let Some(i) = self.notes.iter().rposition(|n| {
                n.get("method").and_then(Value::as_str) == Some("textDocument/publishDiagnostics")
                    && n.get("params")
                        .and_then(|p| p.get("uri"))
                        .and_then(Value::as_str)
                        == Some(uri)
            }) {
                let n = self.notes.drain(..=i).next_back().unwrap();
                let p = n.get("params").unwrap();
                return p
                    .get("diagnostics")
                    .and_then(Value::as_array)
                    .unwrap()
                    .to_vec();
            }
            let m = self
                .messages
                .recv_timeout(Duration::from_secs(30))
                .expect("diagnostics arrive");
            self.notes.push(m);
        }
    }
}

fn doc(uri: &str) -> Value {
    obj([("uri", uri.into())])
}

fn at(uri: &str, line: i64, character: i64) -> Value {
    obj([
        ("textDocument", doc(uri)),
        (
            "position",
            obj([("line", num(line)), ("character", num(character))]),
        ),
    ])
}

fn uri_of(path: &std::path::Path) -> String {
    let p = path.display().to_string().replace('\\', "/");
    if p.starts_with('/') {
        format!("file://{p}")
    } else {
        format!("file:///{p}")
    }
}

#[test]
fn an_editing_session() {
    let dir = std::env::temp_dir().join(format!("sprk-lsp-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("lib.spk"),
        "public struct P { u8 x; u8 y; }\npublic u8 twice(u8 v) { return v * 2; }\n",
    )
    .unwrap();
    let main = "import \"lib.spk\";
import \"std/gb.spk\";
u8 g;
u8 add(u8 a, u8 b) {
    return a + b;
}
void main() {
    P p = {1, 2};
    g = add(p.x, twice(p.y));
    LCDC = {};
}
";
    let path = dir.join("main.spk");
    std::fs::write(&path, main).unwrap();
    let uri = uri_of(&path);
    let mut c = Client::start();
    let init = c.result(
        "initialize",
        obj([(
            "initializationOptions",
            obj([("optimization", "-O1".into())]),
        )]),
    );
    let caps = init.get("capabilities").unwrap();
    assert_eq!(caps.get("hoverProvider"), Some(&Value::Bool(true)));
    c.notify("initialized", obj([]));
    c.notify(
        "textDocument/didOpen",
        obj([(
            "textDocument",
            obj([
                ("uri", uri.clone().into()),
                ("languageId", "sprocket".into()),
                ("version", num(1)),
                ("text", main.into()),
            ]),
        )]),
    );
    assert_eq!(c.diagnostics(&uri), Vec::<Value>::new());

    // Hover on `add` in the call: its signature and costs.
    let hover = c.result("textDocument/hover", at(&uri, 8, 9));
    let text = hover
        .get("contents")
        .and_then(|c| c.get("value"))
        .and_then(Value::as_str);
    let text = text.unwrap();
    assert!(
        text.contains("u8 add(u8 a, u8 b)") && text.contains("cycles a call"),
        "{text}"
    );

    // `twice` is declared in lib.spk.
    let def = c.result("textDocument/definition", at(&uri, 8, 17));
    let def_uri = def.get("uri").and_then(Value::as_str).unwrap();
    assert!(def_uri.ends_with("/lib.spk"), "{def}");
    let line = def
        .get("range")
        .and_then(|r| r.get("start"))
        .and_then(|s| s.get("line"));
    assert_eq!(line.and_then(Value::as_f64), Some(1.0));

    // `LCDC` comes from the standard library, shown as a copy of its file.
    let def = c.result("textDocument/definition", at(&uri, 9, 5));
    let std_uri = def.get("uri").and_then(Value::as_str).unwrap();
    assert!(std_uri.contains("/std/gb.spk"), "{def}");

    let refs = c.result("textDocument/references", at(&uri, 2, 3));
    assert_eq!(refs.as_array().unwrap().len(), 2);

    let hints = c.result(
        "textDocument/inlayHint",
        obj([
            ("textDocument", doc(&uri)),
            (
                "range",
                obj([
                    ("start", obj([("line", num(0)), ("character", num(0))])),
                    ("end", obj([("line", num(20)), ("character", num(0))])),
                ]),
            ),
        ]),
    );
    let labels: Vec<String> = hints
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h.get("label").and_then(Value::as_str).unwrap().to_string())
        .collect();
    assert!(labels.contains(&"a:".to_string()), "{labels:?}");

    let rename = c.result(
        "textDocument/rename",
        obj([
            ("textDocument", doc(&uri)),
            ("position", obj([("line", num(2)), ("character", num(3))])),
            ("newName", "score".into()),
        ]),
    );
    let edits = rename.get("changes").and_then(|ch| ch.get(&uri)).unwrap();
    assert_eq!(edits.as_array().unwrap().len(), 2);
    let bad = c.request(
        "textDocument/rename",
        obj([
            ("textDocument", doc(&uri)),
            ("position", obj([("line", num(9)), ("character", num(5))])),
            ("newName", "lcd".into()),
        ]),
    );
    assert!(bad.get("error").is_some(), "{bad}");

    // Typing `p.` breaks the syntax; completion still offers the fields.
    let typing = main.replace("    LCDC = {};", "    LCDC = {};\n    p.");
    c.notify(
        "textDocument/didChange",
        obj([
            (
                "textDocument",
                obj([("uri", uri.clone().into()), ("version", num(2))]),
            ),
            (
                "contentChanges",
                vec![obj([("text", typing.into())])].into(),
            ),
        ]),
    );
    let diags = c.diagnostics(&uri);
    assert_eq!(diags.len(), 1, "{diags:?}");
    assert_eq!(diags[0].get("severity").and_then(Value::as_f64), Some(1.0));
    let items = c.result("textDocument/completion", at(&uri, 10, 6));
    let labels: Vec<&str> = items
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|i| i.get("label").and_then(Value::as_str))
        .collect();
    assert_eq!(labels, ["x", "y"]);

    // Formatting a messy line.
    let messy = main.replace(
        "    g = add(p.x, twice(p.y));",
        "    g=add( p.x,twice(p.y) );",
    );
    c.notify(
        "textDocument/didChange",
        obj([
            (
                "textDocument",
                obj([("uri", uri.clone().into()), ("version", num(3))]),
            ),
            ("contentChanges", vec![obj([("text", messy.into())])].into()),
        ]),
    );
    assert_eq!(c.diagnostics(&uri), Vec::<Value>::new());
    let edits = c.result(
        "textDocument/formatting",
        obj([("textDocument", doc(&uri))]),
    );
    let new_text = edits.as_array().unwrap()[0]
        .get("newText")
        .and_then(Value::as_str);
    assert_eq!(new_text, Some(main));

    assert_eq!(c.result("shutdown", Value::Null), Value::Null);
    c.notify("exit", Value::Null);
    assert!(c.child.wait().unwrap().success());
    let _ = std::fs::remove_dir_all(&dir);
}
