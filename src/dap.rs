//! `sprk dap`: the debugger as a Debug Adapter Protocol server on standard input and output, so
//! editors can set breakpoints and step through Sprocket source on the built-in emulator.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::sync::mpsc::{self, Receiver, TryRecvError};

use sprk::codegen::{OptLevel, Options};
use sprk::debug::{Info, Value};
use sprk::debugger::{Debugger, Frame, Stop};
use sprk::emu::Gameboy;
use sprk::json::{self, Value as Json};
use sprk::profile::FRAME;

use crate::window;

/// Reads one message: `Content-Length` headers, a blank line, then JSON.
pub fn read_message(r: &mut impl BufRead) -> Option<Json> {
    let mut len = None;
    loop {
        let mut line = String::new();
        if r.read_line(&mut line).ok()? == 0 {
            return None;
        }
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        if let Some(v) = line.strip_prefix("Content-Length:") {
            len = v.trim().parse::<usize>().ok();
        }
    }
    let mut body = vec![0; len?];
    r.read_exact(&mut body).ok()?;
    json::parse(&String::from_utf8_lossy(&body)).ok()
}

/// Writes one message with its header.
pub fn write_message(out: &mut impl Write, msg: &Json) {
    let text = msg.to_string();
    let _ = write!(out, "Content-Length: {}\r\n\r\n{text}", text.len());
    let _ = out.flush();
}

/// Starts a thread reading messages into a channel.
pub fn reader() -> Receiver<Json> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut input = BufReader::new(std::io::stdin().lock());
        while let Some(msg) = read_message(&mut input) {
            if tx.send(msg).is_err() {
                break;
            }
        }
    });
    rx
}

/// What a variables reference stands for, until the next stop.
enum Handle {
    Locals(usize),
    Globals,
    Registers,
    Value(Value),
}

struct Session {
    d: Debugger,
    seq: i64,
    handles: Vec<Handle>,
    /// Breakpoint ids per source path, and from function breakpoints.
    by_file: HashMap<String, Vec<u32>>,
    by_fn: Vec<u32>,
    stop_on_entry: bool,
    done: bool,
}

/// Runs the adapter until the client disconnects.
pub fn serve() {
    let rx = reader();
    let mut seq = 0;
    let mut out = std::io::stdout();
    // Until a program is launched, only `initialize` and `launch` mean anything.
    let (mut session, window) = loop {
        let Ok(msg) = rx.recv() else { return };
        let command = msg.get("command").and_then(Json::as_str).unwrap_or("");
        let args = msg.get("arguments").cloned().unwrap_or(Json::Null);
        match command {
            "initialize" => {
                let caps = Json::object([
                    ("supportsConfigurationDoneRequest", true.into()),
                    ("supportsFunctionBreakpoints", true.into()),
                    ("supportsEvaluateForHovers", true.into()),
                    ("supportsTerminateRequest", true.into()),
                ]);
                respond(&mut out, &mut seq, &msg, Ok(caps));
            }
            "launch" => match launch(&args, &mut out, &mut seq) {
                Ok((d, window)) => {
                    respond(&mut out, &mut seq, &msg, Ok(Json::Null));
                    event(&mut out, &mut seq, "initialized", Json::Null);
                    let stop_on_entry =
                        args.get("stopOnEntry").and_then(Json::as_bool) == Some(true);
                    break (
                        Session {
                            d,
                            seq,
                            handles: Vec::new(),
                            by_file: HashMap::new(),
                            by_fn: Vec::new(),
                            stop_on_entry,
                            done: false,
                        },
                        window,
                    );
                }
                Err(e) => respond(&mut out, &mut seq, &msg, Err(e)),
            },
            "disconnect" | "terminate" => {
                respond(&mut out, &mut seq, &msg, Ok(Json::Null));
                return;
            }
            _ => respond(
                &mut out,
                &mut seq,
                &msg,
                Err("launch a program first".into()),
            ),
        }
    };
    match window {
        Some((title, save)) => {
            let mut hooks = Windowed { s: session, rx };
            if let Err(e) = window::run(&title, &save, &mut hooks) {
                hooks.s.output(&format!("error: {e}\n"));
            }
            hooks.s.finish();
        }
        None => {
            while !session.done {
                if session.d.running() {
                    session.advance(FRAME * 30);
                    match rx.try_recv() {
                        Ok(msg) => session.handle(&msg),
                        Err(TryRecvError::Empty) => {}
                        Err(TryRecvError::Disconnected) => break,
                    }
                } else {
                    match rx.recv() {
                        Ok(msg) => session.handle(&msg),
                        Err(_) => break,
                    }
                }
            }
            session.finish();
        }
    }
}

fn send(out: &mut impl Write, seq: &mut i64, mut fields: Vec<(&str, Json)>) {
    *seq += 1;
    fields.insert(0, ("seq", Json::from(*seq)));
    write_message(out, &Json::object(fields));
}

fn respond(out: &mut impl Write, seq: &mut i64, req: &Json, body: Result<Json, String>) {
    let mut fields = vec![
        ("type", "response".into()),
        ("request_seq", req.get("seq").cloned().unwrap_or(Json::Null)),
        ("command", req.get("command").cloned().unwrap_or(Json::Null)),
    ];
    match body {
        Ok(b) => {
            fields.push(("success", true.into()));
            fields.push(("body", b));
        }
        Err(e) => {
            fields.push(("success", false.into()));
            fields.push(("message", e.into()));
        }
    }
    send(out, seq, fields);
}

fn event(out: &mut impl Write, seq: &mut i64, name: &str, body: Json) {
    send(
        out,
        seq,
        vec![
            ("type", "event".into()),
            ("event", name.into()),
            ("body", body),
        ],
    );
}

/// Compiles the program `launch` names. Returns the debugger and, unless `noWindow`, the
/// window's title and the battery save's path.
fn launch(
    args: &Json,
    out: &mut impl Write,
    seq: &mut i64,
) -> Result<(Debugger, Option<(String, std::path::PathBuf)>), String> {
    let program = args
        .get("program")
        .and_then(Json::as_str)
        .ok_or("`launch` needs a `program`")?;
    let opt = match args.get("optimization").and_then(Json::as_str) {
        None => OptLevel::O0,
        Some(flag) => OptLevel::from_flag(flag).ok_or(format!("unknown optimization `{flag}`"))?,
    };
    let path = Path::new(program);
    let (files, mut diags) = sprk::load::load(path, |p| std::fs::read(p))
        .map_err(|e| format!("cannot read {program}: {e}"))?;
    let mut program_info = None;
    if diags.is_empty() {
        let (p, d) = sprk::sema::check(&files);
        diags = d;
        program_info = Some(p);
    }
    let mut text = String::new();
    for (file, d) in &diags {
        let f = &files[*file];
        text.push_str(&d.render(&f.path.display().to_string(), &f.src));
    }
    let Some(program_info) = program_info.filter(|_| diags.is_empty()) else {
        return Err(format!("the program has errors:\n{text}"));
    };
    let module = sprk::build::build(&files, &program_info);
    let mut opts = Options {
        opt,
        ..Options::default()
    };
    let root = Path::new(program);
    sprk::manifest::beside(root, |p| std::fs::read(p))?.apply(root, &mut opts);
    let rom = sprk::codegen::compile(&module, &opts)?;
    for (file, d) in sprk::budget::check(&module, &files, &rom) {
        let f = &files[file];
        let text = d.render(&f.path.display().to_string(), &f.src);
        if !d.warning {
            return Err(text);
        }
        event(
            out,
            seq,
            "output",
            Json::object([("category", "stderr".into()), ("output", text.into())]),
        );
    }
    let info = Info::new(&files, &program_info, &module, &rom);
    let gb = Gameboy::new(rom.bytes)?;
    let window = (args.get("noWindow").and_then(Json::as_bool) != Some(true)).then(|| {
        let name = path
            .file_name()
            .map_or(program.into(), |n| n.to_string_lossy());
        (format!("sprk debug: {name}"), path.with_extension("sav"))
    });
    Ok((Debugger::new(gb, info), window))
}

impl Session {
    fn respond(&mut self, req: &Json, body: Result<Json, String>) {
        respond(&mut std::io::stdout(), &mut self.seq, req, body);
    }

    fn event(&mut self, name: &str, body: Json) {
        event(&mut std::io::stdout(), &mut self.seq, name, body);
    }

    fn output(&mut self, text: &str) {
        self.event(
            "output",
            Json::object([("category", "console".into()), ("output", text.into())]),
        );
    }

    /// Runs for up to `cycles` machine cycles, reporting a stop.
    fn advance(&mut self, cycles: u64) {
        if let Some(stop) = self.d.run(cycles) {
            self.stopped(stop);
        }
    }

    fn stopped(&mut self, stop: Stop) {
        self.handles.clear();
        let (reason, text) = match stop {
            Stop::Breakpoint(id) => ("breakpoint", format!("breakpoint {id}")),
            Stop::Step => ("step", String::new()),
            Stop::Pause => ("pause", String::new()),
            Stop::Trapped => ("exception", "an array index was out of bounds".to_string()),
            Stop::Locked => ("exception", "the CPU locked up on a bad opcode".to_string()),
            Stop::Exited => {
                self.event("exited", Json::object([("exitCode", Json::from(0i64))]));
                self.finish();
                return;
            }
        };
        let mut body = vec![
            ("reason", Json::from(reason)),
            ("threadId", Json::from(1i64)),
            ("allThreadsStopped", true.into()),
        ];
        if let Stop::Breakpoint(id) = stop {
            body.push(("hitBreakpointIds", vec![Json::from(i64::from(id))].into()));
        }
        if !text.is_empty() {
            body.push(("description", text.clone().into()));
            body.push(("text", text.into()));
        }
        self.event("stopped", Json::object(body));
    }

    fn finish(&mut self) {
        if !self.done {
            self.done = true;
            self.event("terminated", Json::Null);
        }
    }

    fn handle(&mut self, msg: &Json) {
        let command = msg.get("command").and_then(Json::as_str).unwrap_or("");
        let args = msg.get("arguments").cloned().unwrap_or(Json::Null);
        let body = match command {
            "setBreakpoints" => self.set_breakpoints(&args),
            "setFunctionBreakpoints" => self.set_fn_breakpoints(&args),
            "setExceptionBreakpoints" => Ok(Json::object([("breakpoints", Vec::new().into())])),
            "configurationDone" => {
                self.respond(msg, Ok(Json::Null));
                if self.stop_on_entry {
                    self.event(
                        "stopped",
                        Json::object([("reason", "entry".into()), ("threadId", Json::from(1i64))]),
                    );
                } else {
                    self.d.cont();
                }
                return;
            }
            "threads" => Ok(Json::object([(
                "threads",
                vec![Json::object([
                    ("id", Json::from(1i64)),
                    ("name", "Game Boy".into()),
                ])]
                .into(),
            )])),
            "stackTrace" => Ok(self.stack_trace()),
            "scopes" => self.scopes(&args),
            "variables" => self.variables(&args),
            "evaluate" => self.evaluate(&args),
            "continue" => {
                self.d.cont();
                Ok(Json::object([("allThreadsContinued", true.into())]))
            }
            "next" | "stepIn" | "stepOut" => {
                match command {
                    "next" => self.d.step(false),
                    "stepIn" => self.d.step(true),
                    _ => self.d.step_out(),
                }
                Ok(Json::Null)
            }
            "pause" => {
                self.respond(msg, Ok(Json::Null));
                if self.d.running() {
                    self.d.pause();
                    self.stopped(Stop::Pause);
                }
                return;
            }
            "disconnect" | "terminate" => {
                self.respond(msg, Ok(Json::Null));
                self.finish();
                return;
            }
            other => Err(format!("`{other}` is not supported")),
        };
        self.respond(msg, body);
    }

    fn file_of(&self, path: &str) -> Option<usize> {
        let want = std::fs::canonicalize(path).ok();
        self.d.info.files.iter().position(|f| {
            f.path == path.replace('\\', "/")
                || (want.is_some() && std::fs::canonicalize(&f.path).ok() == want)
        })
    }

    fn set_breakpoints(&mut self, args: &Json) -> Result<Json, String> {
        let path = args
            .get("source")
            .and_then(|s| s.get("path"))
            .and_then(Json::as_str)
            .ok_or("no source path")?
            .to_string();
        for id in self.by_file.remove(&path).unwrap_or_default() {
            self.d.delete(id);
        }
        let file = self.file_of(&path);
        let mut ids = Vec::new();
        let mut out = Vec::new();
        let wanted = args
            .get("breakpoints")
            .and_then(Json::as_array)
            .unwrap_or(&[]);
        for b in wanted {
            let line = b.get("line").and_then(Json::as_f64).unwrap_or(0.0) as u32;
            let made = file
                .zip(line.checked_sub(1))
                .and_then(|(f, l)| self.d.break_line(f, l).cloned());
            out.push(match made {
                Some(bp) => {
                    ids.push(bp.id);
                    Json::object([
                        ("id", Json::from(i64::from(bp.id))),
                        ("verified", true.into()),
                        ("line", Json::from(i64::from(bp.line + 1))),
                    ])
                }
                None => Json::object([
                    ("verified", false.into()),
                    ("line", Json::from(i64::from(line))),
                    ("message", "no code on or after this line".into()),
                ]),
            });
        }
        self.by_file.insert(path, ids);
        Ok(Json::object([("breakpoints", out.into())]))
    }

    fn set_fn_breakpoints(&mut self, args: &Json) -> Result<Json, String> {
        for id in std::mem::take(&mut self.by_fn) {
            self.d.delete(id);
        }
        let mut out = Vec::new();
        for b in args
            .get("breakpoints")
            .and_then(Json::as_array)
            .unwrap_or(&[])
        {
            let name = b.get("name").and_then(Json::as_str).unwrap_or("");
            out.push(match self.d.break_fn(name).cloned() {
                Some(bp) => {
                    self.by_fn.push(bp.id);
                    let path = self.d.info.files[bp.file].path.clone();
                    Json::object([
                        ("id", Json::from(i64::from(bp.id))),
                        ("verified", true.into()),
                        ("line", Json::from(i64::from(bp.line + 1))),
                        ("source", Json::object([("path", path.into())])),
                    ])
                }
                None => Json::object([
                    ("verified", false.into()),
                    ("message", format!("no function `{name}` in the ROM").into()),
                ]),
            });
        }
        Ok(Json::object([("breakpoints", out.into())]))
    }

    fn stack_trace(&self) -> Json {
        let frames: Vec<Json> = self
            .d
            .frames()
            .iter()
            .enumerate()
            .map(|(i, f)| {
                let mut fields = vec![
                    ("id", Json::from(i as i64)),
                    ("name", f.name.clone().into()),
                ];
                match f.pos {
                    Some(p) => {
                        let (file, line) = self.d.info.line_of(p);
                        let path = &self.d.info.files[file].path;
                        let name = path.rsplit('/').next().unwrap_or(path);
                        fields.push((
                            "source",
                            Json::object([("name", name.into()), ("path", path.clone().into())]),
                        ));
                        fields.push(("line", Json::from(i64::from(line + 1))));
                        fields.push(("column", Json::from(1i64)));
                    }
                    None => {
                        fields.push(("line", Json::from(0i64)));
                        fields.push(("column", Json::from(0i64)));
                        fields.push(("presentationHint", "label".into()));
                    }
                }
                Json::object(fields)
            })
            .collect();
        let total = frames.len() as i64;
        Json::object([
            ("stackFrames", frames.into()),
            ("totalFrames", Json::from(total)),
        ])
    }

    fn handle_for(&mut self, h: Handle) -> i64 {
        self.handles.push(h);
        self.handles.len() as i64
    }

    fn frame(&self, id: usize) -> Option<Frame> {
        self.d.frames().get(id).cloned()
    }

    fn scopes(&mut self, args: &Json) -> Result<Json, String> {
        let id = args.get("frameId").and_then(Json::as_f64).unwrap_or(0.0) as usize;
        let locals = self.handle_for(Handle::Locals(id));
        let globals = self.handle_for(Handle::Globals);
        let regs = self.handle_for(Handle::Registers);
        let scope = |name: &str, r: i64| {
            Json::object([
                ("name", name.into()),
                ("variablesReference", Json::from(r)),
                ("expensive", false.into()),
            ])
        };
        Ok(Json::object([(
            "scopes",
            vec![
                scope("Locals", locals),
                scope("Globals", globals),
                scope("Registers", regs),
            ]
            .into(),
        )]))
    }

    /// A variable entry, with a reference for its fields or elements if it has any.
    fn variable(&mut self, name: &str, v: Value) -> Json {
        let shown = self.d.show(&v);
        let ty = match &v {
            Value::At(t, _) | Value::Int(t, _) => self.d.info.type_name(t),
        };
        let r = if self.d.children(&v).is_empty() {
            0
        } else {
            self.handle_for(Handle::Value(v))
        };
        Json::object([
            ("name", name.into()),
            ("value", shown.into()),
            ("type", ty.into()),
            ("variablesReference", Json::from(r)),
        ])
    }

    fn variables(&mut self, args: &Json) -> Result<Json, String> {
        let r = args
            .get("variablesReference")
            .and_then(Json::as_f64)
            .unwrap_or(0.0) as usize;
        let entries: Vec<(String, Value)> = match self.handles.get(r.wrapping_sub(1)) {
            Some(Handle::Locals(id)) => {
                let frame = self.frame(*id).ok_or("no such frame")?;
                self.d
                    .vars(&frame)
                    .iter()
                    .map(|v| (v.name.clone(), Value::At(v.ty.clone(), u32::from(v.addr))))
                    .collect()
            }
            Some(Handle::Globals) => self
                .d
                .info
                .globals
                .iter()
                .filter_map(|g| Some((g.name.clone(), Value::At(g.ty.clone(), g.addr?))))
                .collect(),
            Some(Handle::Registers) => {
                let lines = sprk::inspect::registers(&self.d.gb);
                let list = lines
                    .iter()
                    .flat_map(|l| l.split("  "))
                    .filter_map(|pair| pair.split_once(' '))
                    .map(|(n, v)| {
                        Json::object([
                            ("name", n.into()),
                            ("value", v.into()),
                            ("variablesReference", Json::from(0i64)),
                        ])
                    })
                    .collect::<Vec<_>>();
                return Ok(Json::object([("variables", list.into())]));
            }
            Some(Handle::Value(v)) => self.d.children(&v.clone()),
            None => return Err("no such variables".into()),
        };
        let list: Vec<Json> = entries
            .into_iter()
            .map(|(n, v)| self.variable(&n, v))
            .collect();
        Ok(Json::object([("variables", list.into())]))
    }

    fn evaluate(&mut self, args: &Json) -> Result<Json, String> {
        let expr = args
            .get("expression")
            .and_then(Json::as_str)
            .ok_or("no expression")?;
        let frame = args
            .get("frameId")
            .and_then(Json::as_f64)
            .and_then(|id| self.frame(id as usize));
        let v = self.d.eval(expr, frame.as_ref())?;
        let entry = self.variable(expr, v);
        Ok(Json::object([
            ("result", entry.get("value").cloned().unwrap_or(Json::Null)),
            ("type", entry.get("type").cloned().unwrap_or(Json::Null)),
            (
                "variablesReference",
                entry
                    .get("variablesReference")
                    .cloned()
                    .unwrap_or(Json::Null),
            ),
        ]))
    }
}

/// The session with the game in a window: requests are handled between frames.
struct Windowed {
    s: Session,
    rx: Receiver<Json>,
}

impl window::Hooks for Windowed {
    fn machine(&mut self) -> &mut Gameboy {
        &mut self.s.d.gb
    }

    fn advance(&mut self) {
        loop {
            match self.rx.try_recv() {
                Ok(msg) => self.s.handle(&msg),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.s.finish();
                    break;
                }
            }
        }
        self.s.advance(FRAME);
    }

    fn status(&mut self) -> Option<String> {
        Some(
            if self.s.d.running() {
                "running"
            } else {
                "paused"
            }
            .into(),
        )
    }

    fn done(&mut self) -> bool {
        self.s.done
    }
}
