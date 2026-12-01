//! Drives `sprk dap` the way an editor does, with no window.

use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;

use sprk::json::{self, Value};

struct Client {
    child: Child,
    input: ChildStdin,
    messages: Receiver<Value>,
    seq: i64,
    events: Vec<Value>,
}

impl Client {
    fn start() -> Client {
        let mut child = Command::new(env!("CARGO_BIN_EXE_sprk"))
            .arg("dap")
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
                let msg = json::parse(&String::from_utf8(body).unwrap()).unwrap();
                if tx.send(msg).is_err() {
                    return;
                }
            }
        });
        Client {
            child,
            input,
            messages: rx,
            seq: 0,
            events: Vec::new(),
        }
    }

    fn next(&mut self) -> Value {
        self.messages
            .recv_timeout(Duration::from_secs(30))
            .expect("the adapter answers")
    }

    fn request(&mut self, command: &str, args: Value) -> Value {
        self.seq += 1;
        let msg = Value::object([
            ("seq", Value::from(self.seq)),
            ("type", "request".into()),
            ("command", command.into()),
            ("arguments", args),
        ])
        .to_string();
        write!(self.input, "Content-Length: {}\r\n\r\n{msg}", msg.len()).unwrap();
        self.input.flush().unwrap();
        loop {
            let m = self.next();
            if m.get("type").and_then(Value::as_str) == Some("response") {
                assert_eq!(
                    m.get("request_seq").and_then(Value::as_f64),
                    Some(self.seq as f64)
                );
                return m;
            }
            self.events.push(m);
        }
    }

    fn ok(&mut self, command: &str, args: Value) -> Value {
        let r = self.request(command, args);
        assert_eq!(r.get("success"), Some(&Value::Bool(true)), "{r}");
        r.get("body").cloned().unwrap_or(Value::Null)
    }

    fn event(&mut self, name: &str) -> Value {
        if let Some(i) = self
            .events
            .iter()
            .position(|e| e.get("event").and_then(Value::as_str) == Some(name))
        {
            return self.events.remove(i);
        }
        loop {
            let m = self.next();
            if m.get("event").and_then(Value::as_str) == Some(name) {
                return m;
            }
            self.events.push(m);
        }
    }

    fn stopped(&mut self) -> String {
        let e = self.event("stopped");
        let reason = e.get("body").and_then(|b| b.get("reason"));
        reason.and_then(Value::as_str).unwrap().to_string()
    }

    fn top(&mut self) -> (String, f64) {
        let st = self.ok(
            "stackTrace",
            Value::object([("threadId", Value::from(1i64))]),
        );
        let f = &st.get("stackFrames").and_then(Value::as_array).unwrap()[0];
        let name = f.get("name").and_then(Value::as_str).unwrap().to_string();
        (name, f.get("line").and_then(Value::as_f64).unwrap())
    }
}

fn str_of(v: &Value, key: &str) -> String {
    v.get(key).and_then(Value::as_str).unwrap_or("").to_string()
}

#[test]
fn a_debugging_session() {
    let dir = std::env::temp_dir().join(format!("sprk-dap-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("d.spk");
    std::fs::write(
        &path,
        "struct P { u8 x; u8 y; }
P p = {3, 4};
u8 add(u8 a, u8 b) {
    u8 s = a + b;
    return s;
}
void main() {
    p.x = add(p.x, 1);
    p.y = add(p.y, 2);
    u8 t[2] = {1, 2};
    p.x = t[p.x];
}
",
    )
    .unwrap();
    let program = path.to_str().unwrap().to_string();
    let mut c = Client::start();
    let caps = c.ok("initialize", Value::object([("adapterID", "sprk".into())]));
    assert_eq!(
        caps.get("supportsFunctionBreakpoints"),
        Some(&Value::Bool(true))
    );
    let early = c.request("threads", Value::Null);
    assert_eq!(early.get("success"), Some(&Value::Bool(false)));
    c.ok(
        "launch",
        Value::object([
            ("program", program.clone().into()),
            ("noWindow", true.into()),
        ]),
    );
    c.event("initialized");
    let set = c.ok(
        "setBreakpoints",
        Value::object([
            ("source", Value::object([("path", program.clone().into())])),
            (
                "breakpoints",
                vec![
                    Value::object([("line", Value::from(4i64))]),
                    Value::object([("line", Value::from(60i64))]),
                ]
                .into(),
            ),
        ]),
    );
    let bps = set.get("breakpoints").and_then(Value::as_array).unwrap();
    assert_eq!(bps[0].get("verified"), Some(&Value::Bool(true)));
    assert_eq!(bps[0].get("line").and_then(Value::as_f64), Some(4.0));
    assert_eq!(bps[1].get("verified"), Some(&Value::Bool(false)));
    c.ok("configurationDone", Value::Null);
    assert_eq!(c.stopped(), "breakpoint");
    assert_eq!(c.top(), ("add".to_string(), 4.0));
    let threads = c.ok("threads", Value::Null);
    assert_eq!(
        threads
            .get("threads")
            .and_then(Value::as_array)
            .unwrap()
            .len(),
        1
    );
    let scopes = c.ok("scopes", Value::object([("frameId", Value::from(0i64))]));
    let scopes = scopes
        .get("scopes")
        .and_then(Value::as_array)
        .unwrap()
        .to_vec();
    let names: Vec<String> = scopes.iter().map(|s| str_of(s, "name")).collect();
    assert_eq!(names, ["Locals", "Globals", "Registers"]);
    let refs: Vec<Value> = scopes
        .iter()
        .map(|s| s.get("variablesReference").cloned().unwrap())
        .collect();
    let locals = c.ok(
        "variables",
        Value::object([("variablesReference", refs[0].clone())]),
    );
    let locals = locals
        .get("variables")
        .and_then(Value::as_array)
        .unwrap()
        .to_vec();
    let shown: Vec<String> = locals
        .iter()
        .map(|v| format!("{}={}", str_of(v, "name"), str_of(v, "value")))
        .collect();
    assert_eq!(shown[..2], ["a=3", "b=1"]);
    let globals = c.ok(
        "variables",
        Value::object([("variablesReference", refs[1].clone())]),
    );
    let p = globals.get("variables").and_then(Value::as_array).unwrap()[0].clone();
    assert_eq!(str_of(&p, "value"), "{x: 3, y: 4}");
    assert_eq!(str_of(&p, "type"), "P");
    let fields = c.ok(
        "variables",
        Value::object([(
            "variablesReference",
            p.get("variablesReference").cloned().unwrap(),
        )]),
    );
    let fields = fields.get("variables").and_then(Value::as_array).unwrap();
    assert_eq!(str_of(&fields[1], "name"), "y");
    let regs = c.ok(
        "variables",
        Value::object([("variablesReference", refs[2].clone())]),
    );
    let regs = regs.get("variables").and_then(Value::as_array).unwrap();
    assert!(regs.iter().any(|r| str_of(r, "name") == "PC"));
    let e = c.ok(
        "evaluate",
        Value::object([
            ("expression", "a * 10 + b".into()),
            ("frameId", Value::from(0i64)),
        ]),
    );
    assert_eq!(str_of(&e, "result"), "31");
    let bad = c.request("evaluate", Value::object([("expression", "nope".into())]));
    assert_eq!(bad.get("success"), Some(&Value::Bool(false)));
    c.ok("next", Value::object([("threadId", Value::from(1i64))]));
    assert_eq!(c.stopped(), "step");
    assert_eq!(c.top(), ("add".to_string(), 5.0));
    c.ok("stepOut", Value::object([("threadId", Value::from(1i64))]));
    assert_eq!(c.stopped(), "step");
    assert_eq!(c.top().0, "main");
    c.ok(
        "setBreakpoints",
        Value::object([
            ("source", Value::object([("path", program.clone().into())])),
            ("breakpoints", Vec::new().into()),
        ]),
    );
    let fb = c.ok(
        "setFunctionBreakpoints",
        Value::object([(
            "breakpoints",
            vec![Value::object([("name", "add".into())])].into(),
        )]),
    );
    let fb = fb.get("breakpoints").and_then(Value::as_array).unwrap();
    assert_eq!(fb[0].get("verified"), Some(&Value::Bool(true)));
    c.ok("continue", Value::object([("threadId", Value::from(1i64))]));
    assert_eq!(c.stopped(), "breakpoint");
    c.ok(
        "setFunctionBreakpoints",
        Value::object([("breakpoints", Vec::new().into())]),
    );
    c.ok("continue", Value::object([("threadId", Value::from(1i64))]));
    // `p.x` is 4 by now: out of bounds.
    let e = c.event("stopped");
    let body = e.get("body").unwrap();
    assert_eq!(str_of(body, "reason"), "exception");
    assert_eq!(c.top(), ("main".to_string(), 11.0));
    c.ok("disconnect", Value::Null);
    c.event("terminated");
    assert!(c.child.wait().unwrap().success());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn launch_reports_errors() {
    let dir = std::env::temp_dir().join(format!("sprk-dap-bad-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("bad.spk");
    std::fs::write(&path, "void main() { u8 x = ; }").unwrap();
    let mut c = Client::start();
    c.ok("initialize", Value::Null);
    let r = c.request(
        "launch",
        Value::object([
            ("program", path.to_str().unwrap().into()),
            ("noWindow", true.into()),
        ]),
    );
    assert_eq!(r.get("success"), Some(&Value::Bool(false)));
    assert!(str_of(&r, "message").contains("bad.spk:1:"), "{r}");
    c.ok("disconnect", Value::Null);
    assert!(c.child.wait().unwrap().success());
    let _ = std::fs::remove_dir_all(&dir);
}
