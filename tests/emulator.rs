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

fn tool(path: &str) -> PathBuf {
    let p = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tools/mgba")
        .join(path);
    assert!(
        p.exists(),
        "missing {}; run `bash scripts/install-tools.sh`",
        p.display()
    );
    p
}

/// A command that runs mGBA on `rom` with no window or sound device needed. Audio and video sync are off:
/// without a sound card, the Qt frontend stalls waiting for audio. On Linux, mGBA
/// only has an X11 frontend, so it runs under a virtual X server in its own process group.
fn mgba(rom: &str) -> Command {
    let mut c = mgba_exe();
    c.args(["-C", "audioSync=0", "-C", "videoSync=0", rom]);
    c
}

fn mgba_exe() -> Command {
    if cfg!(windows) {
        let mut c = Command::new(tool("mgba-sdl.exe"));
        c.env("SDL_VIDEODRIVER", "dummy")
            .env("SDL_AUDIODRIVER", "dummy");
        c
    } else if cfg!(target_os = "macos") {
        Command::new(tool("mGBA.app/Contents/MacOS/mGBA"))
    } else {
        let mut c = Command::new("xvfb-run");
        c.arg("-a").arg(tool("app/AppRun"));
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut c, 0);
        c
    }
}

/// Stops mGBA and, on Linux, its virtual X server.
fn stop(child: &mut std::process::Child) {
    if cfg!(target_os = "linux") {
        let group = format!("-{}", child.id());
        let _ = Command::new("kill").args(["-TERM", "--", &group]).status();
    } else {
        let _ = child.kill();
    }
    let _ = child.wait();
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
    let mut child = mgba("test.gb")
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
        if start.elapsed() > Duration::from_secs(60) {
            break None;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    stop(&mut child);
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

/// The bits of a hardware byte that read back what was last written. Other bits are fixed or
/// driven by the hardware, such as `STAT`'s mode bits.
fn readback_mask(addr: u16) -> u8 {
    match addr {
        0x8000..=0x9FFF | 0xFE00..=0xFE9F => 0xFF,
        0xFF40 | 0xFF42 | 0xFF43 | 0xFF45 | 0xFF47..=0xFF4B | 0xFFFF => 0xFF,
        0xFF41 => 0x78,
        0xFF0F => 0x1F,
        _ => panic!("no readback rule for {addr:#06X}; add one to `readback_mask`"),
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
        let mask = readback_mask(addr);
        assert_eq!(
            dump.byte(addr) & mask,
            value & mask,
            "hardware byte at {addr:#06X}"
        );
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

#[test]
fn control_flow() {
    check(
        "enum Dir { Up, Down, Left = 7 }
        u8 calls = 0;
        bool t() { calls++; return true; }
        u8 f(Dir d) { u8 r = 0; switch (d) { case Dir.Up: r = 1; case Dir.Down, Dir.Left: r = 2; } return r; }
        u8 g(u16 x) { switch (x) { case 1000: return 1; case 2: return 3; default: return 9; } }
        u16 main() {
            u16 sum = 0;
            for (u8 i = 1; i <= 10; i++) { sum += i; }
            u8 j = 0;
            while (true) { j++; if (j == 5) { break; } }
            u8 k = 0;
            do { k += 2; } while (k < 9);
            u8 odd = 0;
            for (u8 n = 0; n < 10; n++) { if (n % 2 == 0) { continue; } odd++; }
            bool x = false && t();
            bool y = false || t();
            u8 z = y ? 10 : 20;
            return sum * 1000 + j * 100 + k * 10 + odd + (u16)f(Dir.Left) + (u16)g(1000) + (u16)g(2)
                + (u16)g(5) + (u16)calls + z + (x ? 1 : 0);
        }",
    );
}

#[test]
fn aggregates_and_pointers() {
    check(
        "struct P { u8 x; i16 y; }
        struct S { u8 a; u8 b[3]; }
        P make(u8 x) { P p = {x, -5}; return p; }
        u8 bump(P p) { p.x += 1; return p.x; }
        P pick(bool c, P a, P b) { return c ? a : b; }
        void inc(u8* p) { *p += 1; }
        void set(S* s, u8 i) { s.b[i] = s.a; }
        u16 total(u8[3][4]* g) {
            u16 s = 0;
            for (u8 y = 0; y < 3; y++) { for (u8 x = 0; x < 4; x++) { s += g[y][x]; } }
            return s;
        }
        u8 grid[3][4] = {};
        P saved = {0, 0};
        u16 main() {
            P a = make(3);
            P b = a;
            b.x = 9;
            u8 r = bump(a);
            saved = pick(false, a, b);
            u8 x = 1; inc(&x); inc(&x);
            S s = {4, {0, 0, 0}};
            set(&s, 1);
            (&s.b)[2] = 7;
            for (u8 i = 0; i < 4; i++) { grid[1][i] = i * 10; grid[2][i] = s.b[i % 3]; }
            u8 msg[5] = \"hello\";
            return (u16)a.x * 1000 + (u16)b.x * 100 + r + x + total(&grid) + msg[1] + (u16)(i8)make(0).y;
        }",
    );
}

#[test]
fn globals_and_constants() {
    check(
        "u8 g = 3; u8* p = &g; const u8 T[4] = {10, 20, 30, 40}; u16 count; i16 neg = -300;
        const u16 BIG[3] = {1000, 2000, 65535};
        u8 words[2][3] = {{1, 2, 3}, {4, 5, 6}};
        void tick() { count++; }
        u16 main() {
            *p += 1; tick(); tick();
            u16 s = 0;
            for (u8 i = 0; i < 4; i++) { s += T[i]; }
            words[1][2] = g;
            return s + BIG[(u8)count] + (u16)neg + g;
        }",
    );
}

#[test]
fn traps() {
    let dump = check(
        "u8 a[3] = {1, 2, 3}; u8 idx(u8 i) { return a[i]; } u8 main() { u8 x = idx(2); a[0] = x; return idx(3); }",
    );
    assert!(dump.trapped);
    let dump = check("u8 main() { i8 i = -1; u8 a[3] = {1, 2, 3}; return a[i]; }");
    assert!(dump.trapped);
}

#[test]
fn hardware_registers() {
    check(
        "enum Mode { HBlank, VBlank, Search, Transfer }
        bits Lcdc: u8 {
            bool bg_on; bool obj_on; bool tall; bool bg_map;
            bool tiles; bool win_on; bool win_map; bool lcd_on;
        }
        bits Stat: u8 { readonly Mode mode : 2; readonly bool lyc; u8 ints : 4; u8 _ : 1; }
        enum Shade { White, Light, Dark, Black }
        bits Palette: u8 { Shade c0 : 2; Shade c1 : 2; Shade c2 : 2; Shade c3 : 2; }
        Lcdc LCDC at(0xFF40);
        Stat STAT at(0xFF41);
        u8 SCY at(0xFF42);
        u8 SCX at(0xFF43);
        u8 LY at(0xFF44);
        Palette BGP at(0xFF47);
        u8 MAP0[32][32] at(0x9800);
        u8 MAP1[32][32] at(0x9C00);
        struct Obj { u8 y; u8 x; u8 tile; u8 flags; }
        Obj OAM[40] at(0xFE00);
        void put(io u8[32][32]* map, u8 y, u8 x, u8 t) { map[y][x] = t; }
        void wait_vblank() { while (LY != 144) {} }
        u16 main() {
            wait_vblank();
            LCDC.lcd_on = false;
            BGP = { .c0 = Shade.Black, .c1 = Shade.Dark, .c2 = Shade.Light, .c3 = Shade.White };
            SCX = 4; SCY = 9;
            put(&MAP0, 1, 2, 7);
            put(&MAP1, 31, 31, 8);
            Obj o = {16, 8, 3, 0x20};
            OAM[0] = o;
            OAM[39].x = 168;
            STAT.ints = 9;
            LCDC = { .lcd_on = true, .bg_on = true, .tiles = true };
            BGP.c3 = Shade.Light;
            return (u16)(u8)BGP;
        }",
    );
}

/// Reads background map row `y` as text, matching each tile against `glyphs`.
fn screen_row(dump: &Dump, y: usize, glyphs: &[(char, [u8; 8])]) -> String {
    (0..32)
        .map(|x| {
            let tile = usize::from(dump.vram[0x1800 + y * 32 + x]);
            let data = &dump.vram[tile * 16..tile * 16 + 16];
            glyphs
                .iter()
                .find(|(_, rows)| {
                    (0..8).all(|r| data[r * 2] == rows[r] && data[r * 2 + 1] == rows[r])
                })
                .map_or('?', |(c, _)| *c)
        })
        .collect()
}

#[test]
fn hello_world() {
    let dump = check(include_str!("../examples/hello.spk"));
    let glyphs = [
        (' ', [0; 8]),
        ('H', [0x66, 0x66, 0x66, 0x7E, 0x66, 0x66, 0x66, 0x00]),
        ('E', [0x7E, 0x60, 0x60, 0x7C, 0x60, 0x60, 0x7E, 0x00]),
        ('L', [0x60, 0x60, 0x60, 0x60, 0x60, 0x60, 0x7E, 0x00]),
        ('O', [0x3C, 0x66, 0x66, 0x66, 0x66, 0x66, 0x3C, 0x00]),
        ('W', [0x63, 0x63, 0x63, 0x6B, 0x7F, 0x77, 0x63, 0x00]),
        ('R', [0x7C, 0x66, 0x66, 0x7C, 0x78, 0x6C, 0x66, 0x00]),
        ('D', [0x78, 0x6C, 0x66, 0x66, 0x66, 0x6C, 0x78, 0x00]),
        ('!', [0x18, 0x18, 0x18, 0x18, 0x18, 0x00, 0x18, 0x00]),
    ];
    assert_eq!(
        screen_row(&dump, 8, &glyphs),
        format!("{:<32}", "    HELLO WORLD!")
    );
    for y in (0..32).filter(|&y| y != 8) {
        assert_eq!(screen_row(&dump, y, &glyphs), " ".repeat(32), "row {y}");
    }
    assert_eq!(
        dump.high[0x40], 0x91,
        "LCDC: LCD and background on, tiles at 0x8000"
    );
    assert_eq!(dump.high[0x47], 0xE4, "BGP");
}
