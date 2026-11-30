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
