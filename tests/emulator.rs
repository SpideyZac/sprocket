//! Compiles programs to ROMs, runs them in mGBA, and checks that the machine ends up as the IR
//! interpreter says: same result, same globals, same hardware state.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use sprk::codegen::{self, Dump, Options};
use sprk::interp::{self, Interp, Io, Trace};
use sprk::ir::Module;
use sprk::{build, load, sema};

fn compile(src: &str) -> (Module, codegen::Rom) {
    let (files, diags) = load::load_mem(&[("main.spk", src)]);
    assert!(diags.is_empty(), "load errors: {diags:#?}");
    let (program, diags) = sema::check(&files);
    let msgs: Vec<_> = diags.iter().map(|(_, d)| &d.message).collect();
    assert!(msgs.is_empty(), "sema errors: {msgs:#?}");
    let module = build::build(&files, &program);
    module.verify().unwrap_or_else(|e| panic!("{e}"));
    let rom = codegen::compile(&module, &Options { test_dump: true }).expect("compiles");
    (module, rom)
}

fn mgba() -> (PathBuf, Vec<(&'static str, &'static str)>) {
    let tools = Path::new(env!("CARGO_MANIFEST_DIR")).join("tools/mgba");
    let (exe, env) = if cfg!(windows) {
        (
            tools.join("mgba-sdl.exe"),
            vec![("SDL_VIDEODRIVER", "dummy"), ("SDL_AUDIODRIVER", "dummy")],
        )
    } else if cfg!(target_os = "macos") {
        (
            tools.join("mGBA.app/Contents/MacOS/mGBA"),
            vec![("QT_QPA_PLATFORM", "offscreen")],
        )
    } else {
        (
            tools.join("mgba.AppImage"),
            vec![
                ("APPIMAGE_EXTRACT_AND_RUN", "1"),
                ("QT_QPA_PLATFORM", "offscreen"),
                ("SDL_AUDIODRIVER", "dummy"),
            ],
        )
    };
    assert!(
        exe.exists(),
        "missing {}; run `bash scripts/install-tools.sh`",
        exe.display()
    );
    (exe, env)
}

/// Runs a test ROM until it saves its dump.
fn emulate(rom: &[u8]) -> Dump {
    static RUN: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "sprk-emu-{}-{}",
        std::process::id(),
        RUN.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let rom_path = dir.join("test.gb");
    std::fs::write(&rom_path, rom).unwrap();
    let (exe, env) = mgba();
    let mut child = Command::new(exe)
        .arg("test.gb")
        .envs(env)
        .current_dir(&dir)
        .stdin(Stdio::null())
        .stdout(std::fs::File::create(dir.join("log.txt")).unwrap())
        .stderr(std::fs::File::create(dir.join("err.txt")).unwrap())
        .spawn()
        .expect("mGBA starts");
    let start = Instant::now();
    let dump = loop {
        if let Some(d) = std::fs::read(dir.join("test.sav"))
            .ok()
            .and_then(|s| Dump::parse(&s))
        {
            break Some(d);
        }
        if start.elapsed() > Duration::from_secs(10) {
            break None;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let _ = child.kill();
    let _ = child.wait();
    let Some(dump) = dump else {
        let files: Vec<_> = std::fs::read_dir(&dir)
            .map(|d| d.flatten().map(|e| e.file_name()).collect())
            .unwrap_or_default();
        let log = std::fs::read_to_string(dir.join("err.txt")).unwrap_or_default();
        let status = child.try_wait();
        panic!(
            "the ROM did not save its dump within 60 seconds; files: {files:?}; status {status:?}; stderr: {log}"
        );
    };
    let _ = std::fs::remove_dir_all(&dir);
    dump
}

/// Hardware for the interpreter: the LCD's line counter `LY` advances on every read, and
/// everything else reads back what was written.
#[derive(Default)]
struct Hw {
    trace: Trace,
    ly: u8,
}

impl Io for Hw {
    fn read(&mut self, addr: u16) -> u8 {
        if addr == 0xFF44 {
            self.ly = (self.ly + 1) % 154;
            return self.ly;
        }
        self.trace.read(addr)
    }

    fn write(&mut self, addr: u16, value: u8) {
        self.trace.write(addr, value);
    }
}

/// Runs `main` in the interpreter and in mGBA and checks they agree. Returns the dump.
fn check(src: &str) -> Dump {
    let (module, rom) = compile(src);
    let mut interp = Interp::new(&module, Hw::default()).expect("fits in memory");
    let main = module.fn_named("main").unwrap();
    let result = interp.call(main, &[]);
    let dump = emulate(&rom.bytes);
    match result {
        Ok(v) => {
            assert!(!dump.trapped, "the ROM trapped, the interpreter did not");
            assert_eq!(dump.result, v.unwrap_or(0), "result of main");
        }
        Err(interp::Error::Trap(_)) => {
            assert!(dump.trapped, "the interpreter trapped, the ROM did not")
        }
        Err(e) => panic!("interpreter: {e:?}"),
    }
    for (i, g) in module.globals.iter().enumerate() {
        if g.addr.is_some() || g.readonly {
            continue;
        }
        let at = rom.globals[i];
        let emu: Vec<u8> = (0..g.size).map(|k| dump.byte(at + k)).collect();
        assert_eq!(
            interp.global(sprk::ir::GlobalId(i)),
            &emu[..],
            "global `{}`",
            g.name
        );
    }
    for (&addr, &value) in interp.io.trace.written() {
        assert_eq!(dump.byte(addr), value, "hardware byte at {addr:#06X}");
    }
    dump
}

#[test]
fn returns_a_value() {
    let dump = check("u16 main() { u16 a = 1200; u8 b = 34; return a + b; }");
    assert_eq!(dump.result, 1234);
}

const VALUES: [(&str, &[i64]); 4] = [
    ("u8", &[0, 1, 7, 128, 200, 255]),
    ("i8", &[-128, -7, -1, 0, 1, 3, 127]),
    ("u16", &[0, 1, 255, 256, 40000, 65535]),
    ("i16", &[-32768, -300, -1, 0, 2, 9, 32767]),
];

/// Every binary operator on edge values of `ty`, computed at run time: each result goes into a
/// global the check compares.
fn arithmetic(ty: &str, values: &[i64], half: usize) {
    let all = [
        ("add", "+"),
        ("sub", "-"),
        ("mul", "*"),
        ("div", "/"),
        ("rem", "%"),
        ("and", "&"),
        ("or", "|"),
        ("xor", "^"),
        ("shl", "<<"),
        ("shr", ">>"),
    ];
    let ops = &all[half * 5..half * 5 + 5];
    let mut src = String::new();
    let mut body = String::new();
    let mut n = 0;
    for &(name, op) in ops {
        let bty = if op == "<<" || op == ">>" { "u16" } else { ty };
        src += &format!("{ty} {name}({ty} a, {bty} b) {{ return a {op} b; }}\n");
        for &a in values {
            let bs: Vec<i64> = if bty == "u16" {
                vec![0, 1, 3, 7, 8, 9, 15, 16, 17, 255, 256, 65535]
            } else {
                values.to_vec()
            };
            for b in bs {
                body += &format!("out[{n}] = {name}(({ty})({a}), ({bty})({b}));\n");
                n += 1;
            }
        }
    }
    src += &format!("{ty} out[{n}];\nvoid main() {{\n{body}}}\n");
    check(&src);
}

#[test]
fn u8_arithmetic() {
    arithmetic(VALUES[0].0, VALUES[0].1, 0);
    arithmetic(VALUES[0].0, VALUES[0].1, 1);
}

#[test]
fn i8_arithmetic() {
    arithmetic(VALUES[1].0, VALUES[1].1, 0);
    arithmetic(VALUES[1].0, VALUES[1].1, 1);
}

#[test]
fn u16_arithmetic() {
    arithmetic(VALUES[2].0, VALUES[2].1, 0);
    arithmetic(VALUES[2].0, VALUES[2].1, 1);
}

#[test]
fn i16_arithmetic() {
    arithmetic(VALUES[3].0, VALUES[3].1, 0);
    arithmetic(VALUES[3].0, VALUES[3].1, 1);
}

#[test]
fn unary_and_mixed_arithmetic() {
    check(
        "i16 r[16]; u16 w[8]; bool t[8];
        i8 neg8(i8 a) { return -a; }
        i16 neg16(i16 a) { return -a; }
        u8 not8(u8 a) { return ~a; }
        u16 not16(u16 a) { return ~a; }
        i16 mixed(u8 a, i8 b) { return a * b - b; }
        u16 widen(u8 a) { return a + 1000; }
        bool flip(bool b) { return !b; }
        void main() {
            r[0] = neg8(-128); r[1] = neg8(5); r[2] = neg16(-32768); r[3] = neg16(300);
            r[4] = mixed(200, -128); r[5] = mixed(255, 127); r[6] = mixed(0, -1);
            w[0] = not16(0); w[1] = not16(0x1234); w[2] = (u16)not8(0x0F); w[3] = widen(255);
            t[0] = flip(true); t[1] = flip(false);
        }",
    );
}

#[test]
fn fixed_point() {
    check(
        "fix8_8 f[24]; fix4_4 g[12];
        fix8_8 q(i16 n, i16 d) { return (fix8_8)n / (fix8_8)d; }
        fix8_8 mul(fix8_8 a, fix8_8 b) { return a * b; }
        fix8_8 div(fix8_8 a, fix8_8 b) { return a / b; }
        fix4_4 mul4(fix4_4 a, fix4_4 b) { return a * b; }
        fix4_4 div4(fix4_4 a, fix4_4 b) { return a / b; }
        i16 whole(fix8_8 a) { return (i16)a; }
        void main() {
            fix8_8 half = q(1, 2); fix8_8 third = q(-1, 3); fix8_8 big = q(127, 1);
            f[0] = half; f[1] = third; f[2] = mul(half, third); f[3] = mul(big, big);
            f[4] = div(half, third); f[5] = div(big, q(1, 100)); f[6] = div(half, q(0, 1));
            f[7] = mul(third, third); f[8] = half + third; f[9] = half - big - big;
            f[10] = (fix8_8)whole(third); f[11] = (fix8_8)whole(q(-3, 2));
            f[12] = -third; f[13] = (fix8_8)(fix4_4)third;
            fix4_4 a = (fix4_4)3; fix4_4 b = (fix4_4)-2;
            g[0] = mul4(a, b); g[1] = div4(a, b); g[2] = div4(b, (fix4_4)0); g[3] = mul4(a, a);
            g[4] = (fix4_4)half; g[5] = div4((fix4_4)1, (fix4_4)3);
        }",
    );
}

#[test]
fn casts_and_comparisons() {
    let types = ["u8", "i8", "u16", "i16", "fix8_8", "fix4_4", "bool"];
    let mut src = String::new();
    let mut body = String::new();
    let mut n = 0;
    for from in types {
        for to in types {
            src += &format!("{to} c_{from}_{to}({from} a) {{ return ({to})a; }}\n");
        }
    }
    let inputs = |ty: &str| -> Vec<String> {
        match ty {
            "bool" => vec!["true".into(), "false".into()],
            "u8" => [0, 1, 127, 128, 255].map(|v| format!("(u8){v}")).to_vec(),
            "i8" => [-128, -1, 0, 1, 127].map(|v| format!("(i8)({v})")).to_vec(),
            "u16" => [0, 255, 256, 32768, 65535]
                .map(|v| format!("(u16){v}"))
                .to_vec(),
            "i16" => [-32768, -257, -1, 0, 300, 32767]
                .map(|v| format!("(i16)({v})"))
                .to_vec(),
            "fix8_8" => [-128, -1, 0, 3, 127]
                .map(|v| format!("(fix8_8)({v})"))
                .to_vec(),
            _ => [-8, -1, 0, 7].map(|v| format!("(fix4_4)({v})")).to_vec(),
        }
    };
    for from in types {
        for to in types {
            let conv = if to == "bool" { "(i16)(u8)" } else { "(i16)" };
            for input in inputs(from) {
                body += &format!("out[{n}] = {conv}c_{from}_{to}({input});\n");
                n += 1;
            }
        }
    }
    src += &format!("i16 out[{n}];\nvoid main() {{\n{body}}}\n");
    check(&src);
    let mut src = String::new();
    let mut body = String::new();
    let mut n = 0;
    for ty in ["u8", "i8", "u16", "i16", "fix8_8"] {
        for (name, op) in [
            ("eq", "=="),
            ("ne", "!="),
            ("lt", "<"),
            ("gt", ">"),
            ("le", "<="),
            ("ge", ">="),
        ] {
            src += &format!("bool {name}_{ty}({ty} a, {ty} b) {{ return a {op} b; }}\n");
            let vals = inputs(ty);
            for a in &vals {
                for b in &vals {
                    body += &format!("out[{n}] = {name}_{ty}({a}, {b});\n");
                    n += 1;
                }
            }
        }
    }
    src += &format!("bool out[{n}];\nvoid main() {{\n{body}}}\n");
    check(&src);
}
