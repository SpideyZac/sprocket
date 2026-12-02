//! Compiles programs to ROMs, runs them in mGBA and the built-in emulator, and checks that the machine ends up as the IR
//! interpreter says: same result, same globals, same hardware state.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use sprk::cartridge::Mbc;
use sprk::codegen::{self, Dump, OptLevel, Options};
use sprk::emu::{CLOCK_HZ, Gameboy};
use sprk::interp::{self, Interp, Io, Trace};
use sprk::ir::{Interrupt, Module};
use sprk::{build, load, sema};

fn compile(src: &str) -> Module {
    compile_with(src, &[])
}

/// Compiles `src` with other files, such as assets, beside it.
fn compile_with(src: &str, others: &[(&str, &[u8])]) -> Module {
    let mut files = vec![("main.spk", src.as_bytes())];
    files.extend_from_slice(others);
    let (files, diags) = load::load_mem_bytes(&files);
    assert!(diags.is_empty(), "load errors: {diags:#?}");
    let (program, diags) = sema::check(&files);
    let msgs: Vec<_> = diags.iter().map(|(_, d)| &d.message).collect();
    assert!(msgs.is_empty(), "sema errors: {msgs:#?}");
    let module = build::build(&files, &program);
    module.verify().unwrap_or_else(|e| panic!("{e}"));
    module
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

/// Runs a test ROM until it saves its dump, starting with `sav` in cartridge RAM if given.
fn emulate(rom: &[u8], sav: Option<&[u8]>) -> Dump {
    static RUN: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "sprk-emu-{}-{}",
        std::process::id(),
        RUN.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let rom_path = dir.join("test.gb");
    std::fs::write(&rom_path, rom).unwrap();
    if let Some(sav) = sav {
        std::fs::write(dir.join("test.sav"), sav).unwrap();
    }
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
        if addr == 0xFF00 {
            // The selected button groups, and nothing pressed.
            return 0xCF | self.trace.read(addr) & 0x30;
        }
        if let 0xFF10..=0xFF26 = addr {
            return self.trace.read(addr) | !sound_mask(addr);
        }
        self.trace.read(addr)
    }

    fn write(&mut self, addr: u16, value: u8) {
        self.trace.write(addr, value);
    }

    /// The lowest enabled interrupt is requested next.
    fn halt(&mut self) -> Option<Interrupt> {
        let enabled = self.trace.written().get(&0xFFFF).copied().unwrap_or(0);
        Interrupt::ALL
            .into_iter()
            .find(|&i| enabled & (1 << i as u8) != 0)
    }
}

/// The bits of a sound register that read back; the rest read as 1. `NR52`'s channel bits are
/// the hardware's.
fn sound_mask(addr: u16) -> u8 {
    const MASK: [u8; 0x17] = [
        0x7F, 0xC0, 0xFF, 0x00, 0x40, 0x00, 0xC0, 0xFF, 0x00, 0x40, 0x80, 0x00, 0x60, 0x00, 0x40,
        0x00, 0x00, 0xFF, 0xFF, 0x40, 0xFF, 0xFF, 0x80,
    ];
    MASK[usize::from(addr - 0xFF10)]
}

/// The bits of a hardware byte that read back what was last written. Other bits are fixed or
/// driven by the hardware, such as `STAT`'s mode bits.
fn readback_mask(addr: u16) -> u8 {
    match addr {
        0x8000..=0xBFFF | 0xFE00..=0xFE9F => 0xFF,
        0xFF40 | 0xFF42 | 0xFF43 | 0xFF45 | 0xFF47..=0xFF4B | 0xFFFF => 0xFF,
        0xFF41 => 0x78,
        // The hardware requests interrupts on its own schedule.
        0xFF0F => 0x00,
        // The select bits read back; the button lines are the hardware's.
        0xFF00 => 0x30,
        0xFF10..=0xFF26 => sound_mask(addr),
        // Wave RAM reads back while channel 3 is off.
        0xFF30..=0xFF3F => 0xFF,
        _ => panic!("no readback rule for {addr:#06X}; add one to `readback_mask`"),
    }
}

/// Runs a test ROM in the built-in emulator until it saves its dump, starting with `sav` in
/// cartridge RAM if given.
fn emulate_builtin(rom: &[u8], sav: Option<&[u8]>) -> Dump {
    let mut gb = Gameboy::new(rom.to_vec()).expect("a valid ROM");
    if let Some(sav) = sav {
        gb.bus.cart.load_ram(sav).expect("the save fits");
    }
    let limit = 120 * CLOCK_HZ;
    loop {
        gb.run_cycles(CLOCK_HZ / 60);
        if let Some(dump) = Dump::parse(gb.bus.cart.ram()) {
            return dump;
        }
        assert!(
            gb.bus.cycles < limit,
            "the ROM did not save its dump within 120 emulated seconds"
        );
    }
}

#[derive(Debug, Clone, Copy)]
enum Emulator {
    Mgba,
    Builtin,
}

type Run = ((OptLevel, Emulator), codegen::Rom, Dump);

/// How a test runs its ROMs.
#[derive(Debug, Clone, Default)]
struct Setup {
    /// Cartridge RAM to start with, as a battery would have kept it.
    sav: Option<Vec<u8>>,
    /// Bank the ROM with each function in a bank of its own, on this controller, from this bank
    /// up.
    spread: Option<(Mbc, u16)>,
    /// Profile counts to guide the optimizer.
    profile: Option<std::sync::Arc<sprk::freq::Counts>>,
    /// Run only this many optimization steps.
    bisect: Option<u32>,
}

/// Compiles at each optimization level and runs the ROM in the built-in emulator, and at `-O0`
/// and `-O2` in mGBA too.
fn run_everywhere(module: &Module) -> Vec<Run> {
    run_everywhere_with(module, &Setup::default())
}

fn run_everywhere_with(module: &Module, setup: &Setup) -> Vec<Run> {
    std::thread::scope(|s| {
        let jobs: Vec<_> = OptLevel::ALL
            .into_iter()
            .flat_map(|opt| {
                let mgba = matches!(opt, OptLevel::O0 | OptLevel::O2);
                mgba.then_some((opt, Emulator::Mgba))
                    .into_iter()
                    .chain([(opt, Emulator::Builtin)])
            })
            .map(|(opt, emu)| {
                s.spawn(move || {
                    let rom = codegen::compile(
                        module,
                        &Options {
                            test_dump: true,
                            opt,
                            spread: setup.spread.map(|s| s.1),
                            mbc: setup.spread.map(|s| s.0),
                            profile: setup.profile.clone(),
                            opt_bisect: setup.bisect,
                            ..Options::default()
                        },
                    )
                    .expect("compiles");
                    if let Some((mbc, first)) = setup.spread {
                        assert_eq!(rom.cart.mbc, mbc);
                        assert!(
                            rom.usage.banks.len() > usize::from(first),
                            "banked from {first}"
                        );
                        assert_eq!(rom.bytes.len(), rom.cart.banks as usize * 0x4000);
                    }
                    let sav = setup.sav.as_deref();
                    let dump = match emu {
                        Emulator::Mgba => emulate(&rom.bytes, sav),
                        Emulator::Builtin => emulate_builtin(&rom.bytes, sav),
                    };
                    ((opt, emu), rom, dump)
                })
            })
            .collect();
        jobs.into_iter()
            .map(|j| j.join().expect("emulates"))
            .collect()
    })
}

/// Runs `main` in the interpreter, and compiled at each optimization level in mGBA and the
/// built-in emulator, and checks they all agree. Returns the optimized ROM's dump.
fn check(src: &str) -> Dump {
    check_module(&compile(src))
}

fn check_module(module: &Module) -> Dump {
    check_module_with(module, &Setup::default())
}

fn check_module_with(module: &Module, setup: &Setup) -> Dump {
    let main = module.fn_named("main").unwrap();
    let runs = run_everywhere_with(module, setup);
    let layout = sprk::save::Layout::of(module);
    let loaded = layout.zip(setup.sav.as_ref()).and_then(|(l, s)| l.read(s));
    for (opt, rom, dump) in &runs {
        // The interpreter places globals where the ROM did, so stored addresses match.
        let mut interp =
            Interp::with_layout(module, Hw::default(), &rom.globals).expect("fits in memory");
        if let Some(data) = &loaded {
            interp.load_save(data);
        }
        let result = interp.call(main, &[]);
        if let Some(layout) = layout {
            assert_eq!(
                layout.read(&dump.save),
                interp.saved.clone().or(loaded.clone()),
                "{opt:?}: the save"
            );
        }
        match result {
            Ok(v) => {
                assert!(
                    !dump.trapped,
                    "{opt:?}: the ROM trapped, the interpreter did not"
                );
                assert_eq!(dump.result, v.unwrap_or(0), "{opt:?}: result of main");
            }
            Err(interp::Error::Trap(_)) => {
                assert!(
                    dump.trapped,
                    "{opt:?}: the interpreter trapped, the ROM did not"
                )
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
                "{opt:?}: global `{}`",
                g.name
            );
        }
        for (&addr, &value) in interp.io.trace.written() {
            let mask = readback_mask(addr);
            assert_eq!(
                dump.byte(addr) & mask,
                value & mask,
                "{opt:?}: hardware byte at {addr:#06X}"
            );
        }
    }
    runs.into_iter().last().expect("four runs").2
}

#[test]
fn saves_survive_power_off() {
    let module = compile(
        "sram u16 best = 7;
         sram u8 names[3] = {1, 2, 3};
         struct S { i8 a; u16 b; }
         sram S s;
         u8 plain = 4;
         u16 main() {
             u16 before = best;
             best = best + 5;
             names[1] = names[1] + 9;
             s.b = s.b + 300;
             save();
             best = best + 1;
             s.a = s.a - 1;
             save();
             best = 1000;
             return before;
         }",
    );
    let first = check_module(&module);
    assert_eq!(first.result, 7, "no save yet: the initial values");
    let mut sav = first.save.clone();
    sav.resize(0x8000, 0);
    let second = check_module_with(
        &module,
        &Setup {
            sav: Some(sav),
            ..Setup::default()
        },
    );
    assert_eq!(second.result, 13, "the second save's value");
    let mut sav = second.save.clone();
    sav.resize(0x8000, 0);
    // A copy with a broken byte is passed over for the other one.
    let newer = if sav[0x1006].wrapping_sub(sav[6]) as i8 > 0 {
        0x1000
    } else {
        0
    };
    sav[newer + 9] ^= 0x40;
    let third = check_module_with(
        &module,
        &Setup {
            sav: Some(sav),
            ..Setup::default()
        },
    );
    assert_eq!(
        third.result, 18,
        "the older copy, from the first save of the run before"
    );
    // Another layout's save is not read.
    let other = compile(
        "sram u16 best = 7; sram u8 names[4];
         u16 main() { return best; }",
    );
    let mut sav = second.save;
    sav.resize(0x8000, 0);
    assert_eq!(
        check_module_with(
            &other,
            &Setup {
                sav: Some(sav),
                ..Setup::default()
            }
        )
        .result,
        7
    );
}

/// Every kind of call and result crosses banks: bytes in `A`, words in `HL`, aggregates in
/// memory, slices of data in the caller's bank, with an interrupt handler and a save.
#[test]
fn calls_between_banks() {
    let src = "struct P { u8 x; u16 y; }
        const u8 TABLE[5] = {10, 20, 30, 40, 50};
        const P PS[2] = {{1, 1000}, {2, 2000}};
        sram u16 saved = 5;
        u8 g8; u16 g16; P gp;
        u8 ticks;
        u8 IE_REG at(0xFFFF);
        u8 IF_REG at(0xFF0F);
        u8 pick(const u8 s[], u8 i) { return s[i]; }
        u16 wide(u16 a) { return a * 3; }
        P make(u8 x) { P p = PS[x & 1]; p.x += x; return p; }
        u8 sum(const u8 s[]) { u8 t = 0; for (u8 i = 0; i < s.len; i++) { t += pick(s, i); } return t; }
        interrupt(vblank) void v() { ticks++; }
        u16 main() {
            IF_REG = 0;
            IE_REG = 1;
            enable_interrupts();
            halt();
            disable_interrupts();
            g8 = sum(TABLE) + pick(TABLE, 2);
            g16 = wide(1234);
            gp = make(3);
            saved += g16;
            save();
            return g16 + gp.y + (u16)g8 + (u16)ticks;
        }";
    let module = compile(src);
    // From bank 250 up, banks need nine bits: an 8 MiB MBC5 cartridge.
    for spread in [
        (Mbc::Mbc1, 1),
        (Mbc::Mbc3, 1),
        (Mbc::Mbc5, 1),
        (Mbc::Mbc5, 250),
    ] {
        let setup = Setup {
            spread: Some(spread),
            ..Setup::default()
        };
        let dump = check_module_with(&module, &setup);
        assert_eq!(dump.result, 3702 + 2000 + 180 + 1);
    }
}

/// `bank(n)` puts functions and data where it says.
#[test]
fn banks_asked_for_are_used() {
    let module = compile(
        "bank(3) const u8 T[4] = {1, 2, 3, 4};
         bank(3) u8 get(u8 i) { return T[i]; }
         bank(2) u8 twice(u8 i) { return get(i) * 2; }
         bank(0) u8 plain(u8 i) { return i + 1; }
         u8 main() { return twice(2) + plain(1); }",
    );
    let dump = check_module(&module);
    assert_eq!(dump.result, 8);
    for (_, rom, _) in run_everywhere(&module) {
        let f = |name: &str| module.fn_named(name).unwrap().0;
        let t = module.global_named("T").unwrap().0;
        assert_eq!(rom.global_banks[t], 3);
        for (name, bank) in [("twice", 2), ("plain", 0)] {
            let (r, _) = rom
                .debug
                .code
                .iter()
                .find(|(_, c)| *c == codegen::Code::Function(f(name)))
                .unwrap();
            assert_eq!(r.start >> 16, bank, "{name}");
        }
    }
}

/// A program bigger than 32 KiB: five tables in five banks, each summed by its own function
/// through one helper in bank 0 that reads each with its caller's bank mapped.
#[test]
fn programs_past_32_kib_bank() {
    let mut src = String::from(
        "u16 total(const u8 s[]) {
             u16 t = 0;
             for (u16 i = 0; i < s.len; i++) { t += (u16)s[i]; }
             return t;
         }\n",
    );
    let mut expect = 0u16;
    let mut calls = Vec::new();
    for t in 0..5u32 {
        let values: Vec<u8> = (0..9000u32)
            .map(|i| ((i * 7 + t * 13) % 251) as u8)
            .collect();
        expect = values
            .iter()
            .fold(expect, |s, &v| s.wrapping_add(u16::from(v)));
        let list: Vec<String> = values.iter().map(|v| v.to_string()).collect();
        src.push_str(&format!(
            "const u8 T{t}[9000] = {{{}}};\nu16 sum{t}() {{ return total(T{t}); }}\n",
            list.join(", ")
        ));
        calls.push(format!("sum{t}()"));
    }
    src.push_str(&format!("u16 main() {{ return {}; }}\n", calls.join(" + ")));
    let module = compile(&src);
    for ((opt, emu), rom, dump) in run_everywhere(&module) {
        assert!(rom.bytes.len() > 0x8000, "{opt:?}: banked");
        assert!(!dump.trapped, "{opt:?} {emu:?}");
        assert_eq!(dump.result, expect, "{opt:?} {emu:?}");
    }
}

#[test]
fn cartridge_ram_globals_work() {
    let dump = check(
        "u8 ram[16] at(0xA010);
         u16 main() { ram[3] = 42; ram[4] = ram[3] + 1; return ram[4]; }",
    );
    assert_eq!(dump.result, 43);
    assert_eq!(dump.save[0x14], 43);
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

/// Shifts by constants and multiplies, divides, and remainders by powers of two, which the
/// optimizer turns into inline shifts and masks. The operands come from a global, so nothing folds
/// at compile time.
fn constant_shifts(ty: &str, values: &[i64]) {
    let lits: Vec<String> = values.iter().map(|v| format!("({ty})({v})")).collect();
    let mut src = format!("{ty} g[{}] = {{{}}};\n", values.len(), lits.join(", "));
    let mut body = String::new();
    let mut n = 0;
    let mut out = |e: String| {
        body += &format!("out[{n}] = {e};\n");
        n += 1;
    };
    let unsigned = ty.starts_with('u');
    let powers: &[i64] = match ty {
        "u8" => &[1, 2, 16, 128],
        "i8" => &[1, 2, 64, -128],
        "u16" => &[1, 2, 256, 32768],
        _ => &[1, 4, 512, -32768],
    };
    for j in 0..values.len() {
        for k in [0, 1, 3, 7, 8, 9, 15, 16, 17, 300] {
            out(format!("g[{j}] << {k}"));
            out(format!("g[{j}] >> {k}"));
        }
        for &p in powers {
            out(format!("g[{j}] * ({ty})({p})"));
            out(format!("({ty})({p}) * g[{j}]"));
            if unsigned {
                out(format!("g[{j}] / ({ty})({p})"));
                out(format!("g[{j}] % ({ty})({p})"));
            }
        }
    }
    src += &format!("{ty} out[{n}];\nvoid main() {{\n{body}}}\n");
    check(&src);
}

#[test]
fn constant_shifts_and_powers_of_two() {
    for (ty, values) in VALUES {
        constant_shifts(ty, values);
    }
}

/// Loop and branch bodies too long for `jr`, so jumps must take the long form.
#[test]
fn long_jumps() {
    let body: String = (0..40)
        .map(|i| format!("g[{}] += i * {} + g[{}];\n", i % 8, i + 3, (i + 1) % 8))
        .collect();
    check(&format!(
        "u8 g[8];
         void main() {{
             for (u8 i = 0; i < 5; i++) {{
                 if (g[0] > 3) {{ {body} }} else {{ {body} }}
             }}
         }}"
    ));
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

const INTS: &str =
    "bits Ints: u8 { bool vblank; bool stat; bool timer; bool serial; bool joypad; u8 _ : 3; }
    Ints IE at(0xFFFF);
    Ints IF at(0xFF0F);";

#[test]
fn interrupts_at_halt() {
    let dump = check(&format!(
        "{INTS}
        u8 frames;
        u16 sum;
        u16 weight(u8 n) {{ return (u16)n * 300 / 7; }}
        interrupt(vblank) void on_vblank() {{ frames++; sum += weight(frames); }}
        interrupt(timer) void on_timer() {{ sum = 0xFFFF; }}
        u16 main() {{
            IF = {{}};
            IE = {{ .vblank = true }};
            enable_interrupts();
            while (frames < 5) {{ halt(); }}
            disable_interrupts();
            return sum + frames;
        }}"
    ));
    assert_eq!(dump.result, (1..=5).map(|n| n * 300 / 7).sum::<u16>() + 5);
}

/// A timer interrupt keeps landing in the middle of `main`'s multiplications and divisions while
/// its handler does its own: neither may see the other's registers or runtime scratch change.
#[test]
fn interrupts_preserve_registers_and_scratch() {
    let module = compile(&format!(
        "{INTS}
        u8 TIMA at(0xFF05);
        u8 TMA at(0xFF06);
        u8 TAC at(0xFF07);
        u16 hits;
        u8 bad;
        interrupt(timer) void on_timer() {{
            hits++;
            u16 v = hits * 13;
            if (v / 13 != hits || v % 13 != 0) {{ bad++; }}
        }}
        u16 main() {{
            TMA = 0;
            TIMA = 0;
            TAC = 7;
            IF = {{}};
            IE = {{ .timer = true }};
            enable_interrupts();
            u16 wrong = 0;
            for (u8 a = 1; a < 12; a++) {{
                for (u8 b = 1; b < 12; b++) {{
                    u16 p = (u16)a * b;
                    i16 n = -(i16)p;
                    u8 k = b & 7;
                    i16 d = (i16)1 << k;
                    i16 floor = n / d;
                    if (n % d != 0) {{ floor -= 1; }}
                    if (p / b != a || p % a != 0 || n >> k != floor) {{ wrong++; }}
                }}
            }}
            disable_interrupts();
            if (hits < 50) {{ return 0xFFFF; }}
            return wrong + bad;
        }}"
    ));
    let mut hits = HashMap::new();
    for ((opt, emu), rom, dump) in run_everywhere(&module) {
        assert!(!dump.trapped, "{opt:?} {emu:?}");
        assert_eq!(dump.result, 0, "{opt:?} {emu:?}");
        let at = rom.globals[module.global_named("hits").unwrap().0];
        let n = u16::from_le_bytes([dump.byte(at), dump.byte(at + 1)]);
        // The same code takes interrupts at the same moments in both emulators.
        assert_eq!(
            *hits.entry(opt).or_insert(n),
            n,
            "{opt:?} {emu:?}: interrupts"
        );
    }
}

/// `fast_ram` globals live in high RAM with their initial values, also when a handler uses them.
#[test]
fn fast_ram_globals() {
    let module = compile(&format!(
        "{INTS}
        fast_ram u8 frames;
        fast_ram u16 total = 1000;
        fast_ram u8 steps[4] = {{1, 20, 3, 40}};
        u8 plain = 5;
        interrupt(vblank) void on_vblank() {{ frames++; total += steps[frames & 3]; }}
        u16 main() {{
            for (u8 i = 0; i < 4; i++) {{ total += steps[i]; steps[i] += i; }}
            IF = {{}};
            IE = {{ .vblank = true }};
            enable_interrupts();
            while (frames < 3) {{ halt(); }}
            disable_interrupts();
            plain += frames;
            return total;
        }}"
    ));
    let dump = check_module(&module);
    assert_eq!(dump.result, 1000 + 64 + (21 + 5 + 43));
    for opt in OptLevel::ALL {
        let rom = codegen::compile(
            &module,
            &Options {
                opt,
                ..Options::default()
            },
        )
        .unwrap();
        let at = |name: &str| rom.globals[module.global_named(name).unwrap().0];
        assert_eq!(
            [at("frames"), at("total"), at("steps")],
            [0xFF9C, 0xFF9D, 0xFF9F]
        );
        // Only the full pipeline moves other globals to high RAM.
        if !opt.full() {
            assert!((0xC000..0xE000).contains(&at("plain")));
        }
    }
}

const OBJS: &str = "struct Obj { u8 y; u8 x; u8 tile; u8 flags; }
    Obj shadow[40];
    void fill_shadow(u8 seed) {
        for (u8 i = 0; i < 40; i++) {
            shadow[i] = {i + seed, i * 2, i + 1, i & 0xF0};
        }
    }";

#[test]
fn oam_dma() {
    // From `main` with interrupts off, then from a handler taken at `halt`.
    let dump = check(&format!(
        "{INTS}
        {OBJS}
        u8 pad;
        u8 frames;
        interrupt(vblank) void tick() {{ frames++; shadow[39].y = 39 + frames; oam_dma(&shadow); }}
        u8 main() {{
            fill_shadow(100);
            oam_dma(&shadow);
            IF = {{}};
            IE = {{ .vblank = true }};
            enable_interrupts();
            while (frames < 3) {{ halt(); }}
            disable_interrupts();
            return frames;
        }}"
    ));
    assert_eq!(dump.result, 3);
    assert_eq!(dump.byte(0xFE00 + 4 * 39), 39 + 3);
}

/// `oam_dma` from `main` while interrupts keep arriving: the CPU cannot run interrupt code during
/// the copy, so the copy must hold them off.
#[test]
fn oam_dma_with_interrupts_on() {
    let module = compile(&format!(
        "{INTS}
        {OBJS}
        u8 TMA at(0xFF06);
        u8 TAC at(0xFF07);
        u16 ticks;
        interrupt(timer) void tick() {{ ticks++; }}
        u16 main() {{
            TMA = 0;
            TAC = 5;
            IF = {{}};
            IE = {{ .timer = true }};
            enable_interrupts();
            for (u16 k = 0; k < 500; k++) {{
                fill_shadow((u8)k);
                oam_dma(&shadow);
            }}
            disable_interrupts();
            return ticks;
        }}"
    ));
    for ((opt, emu), _, dump) in run_everywhere(&module) {
        assert!(!dump.trapped, "{opt:?} {emu:?}");
        assert!(
            dump.result > 1000,
            "{opt:?} {emu:?}: {} interrupts",
            dump.result
        );
        for i in 0..40u16 {
            let at = 0xFE00 + 4 * i;
            let y = (i + 499) as u8;
            let want = [y, (i * 2) as u8, (i + 1) as u8, (i & 0xF0) as u8];
            let got: Vec<u8> = (0..4).map(|k| dump.byte(at + k)).collect();
            assert_eq!(got, want, "{opt:?} {emu:?}: object {i}");
        }
    }
}

#[test]
fn standard_library() {
    let dump = check(
        "import \"std/gb.spk\";
        import \"std/math.spk\";
        import \"std/collide.spk\";
        import \"std/text.spk\";
        import \"std/sprite.spk\";
        import \"std/input.spk\";
        u16 main() {
            lcd_off();
            font_load(128, Shade.Black);
            print(2, 3, \"Hi!\");
            u8 digits = print_u16(0, 5, 40960);
            print_u16(0, 6, 0);
            print_u16(0, 7, 65535);
            print_u16(0, 8, 1005);
            sprites_hide_all();
            sprite_put(1, -4, 140, 7, FLIP_X);
            sprite_move(2, 10, 20);
            sprites_flush();
            pad_update();
            rand_seed(99);
            u16 r = 0;
            for (u8 i = 0; i < 20; i++) { r += rand_below(10); }
            Rect a = {10, 10, 8, 8};
            Rect b = {17, 17, 4, 4};
            Rect c = {18, 10, 4, 4};
            u16 hits = (u16)overlaps(&a, &b) + (u16)overlaps(&a, &c) * 2 + (u16)contains(&a, 17, 10) * 4;
            return r * 16 + hits + (u16)(u8)sin(64) + (u16)(u8)cos(0) + digits + clamp_u8(9, 2, 5)
                + (u16)abs_i16(-300) + (u16)pad_held;
        }",
    );
    let map = |x: u16, y: u16| dump.byte(0x9800 + 32 * y + x);
    let tile = |c: u8| 128 + c - 32;
    assert_eq!(
        [map(2, 3), map(3, 3), map(4, 3)],
        [tile(b'H'), tile(b'i'), tile(b'!')]
    );
    let row = |y: u16, n: u16| -> Vec<u8> { (0..n).map(|x| map(x, y)).collect() };
    let tiles = |s: &[u8]| -> Vec<u8> { s.iter().map(|&c| tile(c)).collect() };
    assert_eq!(row(5, 5), tiles(b"40960"));
    assert_eq!(row(6, 2), [tile(b'0'), 0]);
    assert_eq!(row(7, 5), tiles(b"65535"));
    assert_eq!(
        row(8, 5),
        [tile(b'1'), tile(b'0'), tile(b'0'), tile(b'5'), 0]
    );
    assert_eq!(dump.byte(0xFE04), 156);
    assert_eq!(dump.byte(0xFE05), 4);
    assert_eq!(dump.byte(0xFE07), 0x20);
    // `H` is `##...##.` on every row but the last: shade 3 sets both bit planes.
    let h = 0x8000 + 16 * u16::from(tile(b'H'));
    assert_eq!([dump.byte(h), dump.byte(h + 1)], [0b1100_0110; 2]);
}

/// A hUGETracker song with noise instrument tables, played through `std/sound.spk` for 400 ticks.
#[test]
fn music() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tools/test-roms/song_v4.uge");
    let song = std::fs::read(&path).expect("run `bash scripts/install-tools.sh`");
    let module = compile_with(
        "import \"std/gb.spk\";
        import \"std/sound.spk\";
        const u8 SONG[] = song(\"song.uge\");
        void main() {
            sound_on();
            music_start(SONG);
            for (u16 i = 0; i < 400; i++) {
                music_tick(SONG);
            }
            music_stop();
            // With channel 3 off, wave RAM reads back.
            NR30 = 0;
        }",
        &[("song.uge", &song)],
    );
    check_module(&module);
}

#[test]
fn slices() {
    let dump = check(
        "u8 LCDC at(0xFF40);
        u8 LY at(0xFF44);
        u8 MAP[32][32] at(0x9800);
        u16 sum(const u8 v[]) {
            u16 s = 0;
            for (u16 i = 0; i < v.len; i++) { s += v[i]; }
            return s;
        }
        void fill(u8 d[], u8 x) { for (u16 i = 0; i < d.len; i++) { d[i] = x; } }
        void rows(u8 t[][2]) { t[1][0] = 9; fill(t[0], 5); }
        u8 last(const u8 v[]) { return v[v.len - 1]; }
        void put(io u8 row[], u8 x, u8 t) { row[x] = t; }
        u8 pick(bool c, const u8 a[], const u8 b[]) { return last(c ? a : b); }
        u8 g[5];
        u16 main() {
            u8 a[3] = {1, 2, 3};
            fill(g, 7);
            u8 m[2][2] = {};
            rows(m);
            while (LY != 144) {}
            LCDC = 0;
            put(MAP[2], 31, 0x42);
            return sum(a) + sum(g) * 2 + sum(\"AB\") + last(a) * 1000 + m[0][1] + m[1][0]
                + g.len + pick(true, \"xy\", a) + pick(false, \"xy\", a);
        }",
    );
    assert_eq!(
        dump.result,
        6 + 70 + 131 + 3000 + 5 + 9 + 5 + u16::from(b'y') + 3
    );
    assert_eq!(dump.byte(0x9800 + 2 * 32 + 31), 0x42);
    // Out of bounds through a slice traps.
    let dump =
        check("u8 get(const u8 v[], u8 i) { return v[i]; } u8 main() { return get(\"ABC\", 3); }");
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

#[test]
fn parameters_tables_and_fills() {
    check(
        "u8 g = 5; u8 h = 6; u16 wide = 0x1234;
        const u8* PTRS[2] = {&g, &h};
        u8* chosen = &h;
        u8 bump_param(u8 p) { u8* q = &p; *q += 10; return p; }
        u16 bump_wide(u16 p) { u16* q = &p; *q -= 1; return p; }
        void put(u8* p, bool c) { if (c) { *p = 9; } }
        struct Big { u8 a[20]; u16 b; }
        Big blank() { Big z = {}; z.b = 7; return z; }
        u16 main() {
            u8 x;
            put(&x, false);
            u8 y;
            put(&y, true);
            Big k = blank();
            k.a[19] = *PTRS[1];
            *PTRS[0] = 50;
            *chosen += 1;
            return (u16)bump_param(200) + bump_wide(wide) + x + y + k.a[19] + k.b + k.a[3] + g + h;
        }",
    );
}

/// Random well-typed programs, for comparing compiled code with the interpreter.
struct Gen {
    state: u64,
    /// Variables in scope: name and type.
    vars: Vec<(String, &'static str)>,
    /// Helper functions so far: name, parameter types, and return type.
    fns: Vec<(String, Vec<&'static str>, &'static str)>,
    depth: u32,
    /// Struct variables in scope.
    structs: Vec<String>,
    /// Boolean variables in scope.
    bools: Vec<String>,
    /// Variables nothing may assign, such as loop counters.
    fixed: Vec<String>,
    /// Names made so far.
    names: u32,
}

const TYPES: [&str; 6] = ["u8", "i8", "u16", "i16", "fix8_8", "fix4_4"];

impl Gen {
    fn next(&mut self) -> u64 {
        self.state ^= self.state << 13;
        self.state ^= self.state >> 7;
        self.state ^= self.state << 17;
        self.state
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn pick<T: Copy>(&mut self, items: &[T]) -> T {
        items[self.below(items.len())]
    }

    fn literal(&mut self, ty: &str) -> String {
        let (lo, hi): (i64, i64) = match ty {
            "u8" => (0, 255),
            "i8" => (-128, 127),
            "u16" => (0, 65535),
            "i16" => (-32768, 32767),
            "fix8_8" => (-128, 127),
            _ => (-8, 7),
        };
        let edges = [lo, hi, 0, 1, -1, lo + 1, hi - 1];
        let v = if self.below(2) == 0 {
            edges[self.below(edges.len())].clamp(lo, hi)
        } else {
            lo + (self.next() % (hi - lo + 1) as u64) as i64
        };
        format!("({ty})({v})")
    }

    /// An expression that sema cannot fold to a constant, so dividing by it is allowed.
    fn variable(&mut self, ty: &'static str) -> String {
        let vars: Vec<String> = self
            .vars
            .iter()
            .filter(|(_, t)| *t == ty)
            .map(|(n, _)| n.clone())
            .collect();
        if vars.is_empty() {
            let from = self.pick(&TYPES);
            let inner = self.variable_any(from);
            format!("({ty}){inner}")
        } else {
            vars[self.below(vars.len())].clone()
        }
    }

    fn variable_any(&mut self, ty: &'static str) -> String {
        let all: Vec<(String, &'static str)> = self.vars.clone();
        match all.iter().find(|(_, t)| *t == ty) {
            Some((n, _)) => n.clone(),
            None => {
                let (n, t) = all[self.below(all.len())].clone();
                if t == ty { n } else { format!("({ty}){n}") }
            }
        }
    }

    fn expr(&mut self, ty: &'static str) -> String {
        self.depth += 1;
        let leaf = self.depth > 3;
        let e = match if leaf { self.below(2) } else { self.below(9) } {
            0 => self.literal(ty),
            1 => self.variable(ty),
            2 | 3 => {
                let fix = ty.starts_with("fix");
                let ops: &[&str] = if fix {
                    &["+", "-", "*", "/"]
                } else {
                    &["+", "-", "*", "/", "%", "&", "|", "^", "<<", ">>"]
                };
                let op = self.pick(ops);
                let a = self.expr(ty);
                let b = match op {
                    "/" | "%" => self.variable(ty),
                    "<<" | ">>" => {
                        let t = self.pick(&["u8", "u16"]);
                        self.expr(t)
                    }
                    _ => self.expr(ty),
                };
                format!("({a} {op} {b})")
            }
            4 => {
                let signed = matches!(ty, "i8" | "i16" | "fix8_8" | "fix4_4");
                let a = self.expr(ty);
                if signed {
                    format!("(-{a})")
                } else {
                    format!("(~{a})")
                }
            }
            5 => {
                let from = self.pick(&TYPES);
                let a = self.expr(from);
                format!("(({ty}){a})")
            }
            6 => {
                let c = self.cond();
                let a = self.expr(ty);
                let b = self.expr(ty);
                format!("({c} ? {a} : {b})")
            }
            7 => {
                let candidates: Vec<usize> = (0..self.fns.len())
                    .filter(|&i| self.fns[i].2 == ty)
                    .collect();
                if candidates.is_empty() {
                    self.literal(ty)
                } else {
                    let i = candidates[self.below(candidates.len())];
                    let (name, params, _) = self.fns[i].clone();
                    let args: Vec<String> = params.iter().map(|t| self.expr(t)).collect();
                    format!("{name}({})", args.join(", "))
                }
            }
            _ => {
                let i = self.expr("u8");
                format!("arr_{ty}[{i} % 9]")
            }
        };
        self.depth -= 1;
        e
    }

    fn cond(&mut self) -> String {
        self.depth += 1;
        let c = match self.below(if self.depth > 3 { 1 } else { 5 }) {
            0 | 1 => {
                let ty = self.pick(&TYPES);
                let op = self.pick(&["==", "!=", "<", ">", "<=", ">="]);
                let a = self.expr(ty);
                let b = self.expr(ty);
                format!("({a} {op} {b})")
            }
            2 => {
                let op = self.pick(&["&&", "||"]);
                let a = self.cond();
                let b = self.cond();
                format!("({a} {op} {b})")
            }
            3 if !self.bools.is_empty() => {
                let i = self.below(self.bools.len());
                self.bools[i].clone()
            }
            _ => format!("(!{})", self.cond()),
        };
        self.depth -= 1;
        c
    }

    fn scope(&self) -> (usize, usize, usize) {
        (self.vars.len(), self.structs.len(), self.bools.len())
    }

    fn end_scope(&mut self, s: (usize, usize, usize)) {
        self.vars.truncate(s.0);
        self.structs.truncate(s.1);
        self.bools.truncate(s.2);
    }

    fn block(&mut self, n: usize, out: &mut String, indent: &str) {
        let s = self.scope();
        self.stmts(n, out, &format!("{indent}    "));
        self.end_scope(s);
    }

    fn fresh(&mut self, prefix: &str) -> String {
        self.names += 1;
        format!("{prefix}{}", self.names)
    }

    fn stmts(&mut self, n: usize, out: &mut String, indent: &str) {
        let nested = indent.len() >= 12;
        for _ in 0..n {
            match self.below(if nested { 9 } else { 14 }) {
                0 | 1 => {
                    let ty = self.pick(&TYPES);
                    let e = self.expr(ty);
                    let name = self.fresh("v");
                    *out += &format!("{indent}{ty} {name} = {e};\n");
                    self.vars.push((name, ty));
                }
                2 => {
                    let ty = self.pick(&TYPES);
                    let i = self.expr("u8");
                    let e = self.expr(ty);
                    *out += &format!("{indent}arr_{ty}[({i} + g_u8) % 10] = {e};\n");
                }
                3 => {
                    let ty = self.pick(&TYPES);
                    let e = self.expr(ty);
                    let op = self.pick(&["=", "+=", "-=", "^="]);
                    let op = if ty.starts_with("fix") && op == "^=" {
                        "="
                    } else {
                        op
                    };
                    *out += &format!("{indent}g_{ty} {op} {e};\n");
                }
                4 => {
                    let targets: Vec<(String, &'static str)> = self
                        .vars
                        .iter()
                        .filter(|(n, _)| !n.starts_with("g_") && !self.fixed.contains(n))
                        .cloned()
                        .collect();
                    if targets.is_empty() {
                        continue;
                    }
                    let (name, ty) = targets[self.below(targets.len())].clone();
                    let e = self.expr(ty);
                    let ops: &[&str] = if ty.starts_with("fix") {
                        &["=", "+=", "-="]
                    } else {
                        &["=", "+=", "-=", "^=", "|=", "&="]
                    };
                    let op = self.pick(ops);
                    *out += &format!("{indent}{name} {op} {e};\n");
                }
                5 => {
                    let c = self.cond();
                    *out += &format!("{indent}if ({c}) {{\n");
                    self.block(2, out, indent);
                    *out += &format!("{indent}}} else {{\n");
                    self.block(1, out, indent);
                    *out += &format!("{indent}}}\n");
                }
                6 => {
                    let e = self.expr("u8");
                    let name = self.fresh("s");
                    let init = match self.below(3) {
                        0 => format!("make({e})"),
                        1 => "g_s".to_string(),
                        _ => {
                            let b = self.expr("i16");
                            let c0 = self.expr("u16");
                            format!("{{{e}, {b}, {{{c0}, (u16)7}}}}")
                        }
                    };
                    *out += &format!("{indent}S {name} = {init};\n");
                    self.vars.push((format!("{name}.a"), "u8"));
                    self.vars.push((format!("{name}.b"), "i16"));
                    let i = self.below(2);
                    self.vars.push((format!("{name}.c[{i}]"), "u16"));
                    self.structs.push(name);
                }
                7 => {
                    let mut all = self.structs.clone();
                    all.push("g_s".into());
                    let s = all[self.below(all.len())].clone();
                    let k = self.expr("u8");
                    *out += &format!("{indent}touch(&{s}, {k});\n");
                }
                8 => {
                    let locals: Vec<String> = self
                        .vars
                        .iter()
                        .filter(|(n, t)| *t == "u8" && n.starts_with('v') && !n.contains('.'))
                        .map(|(n, _)| n.clone())
                        .collect();
                    let target = if locals.is_empty() || self.below(2) == 0 {
                        let i = self.expr("u8");
                        format!("arr_u8[{i} % 9]")
                    } else {
                        locals[self.below(locals.len())].clone()
                    };
                    let name = self.fresh("q");
                    *out += &format!("{indent}u8* {name} = &{target};\n");
                    self.vars.push((format!("*{name}"), "u8"));
                }
                9 => {
                    let c = self.cond();
                    let name = self.fresh("b");
                    *out += &format!("{indent}bool {name} = {c};\n");
                    self.bools.push(name);
                }
                10 => {
                    let k = 1 + self.below(4);
                    let s = self.scope();
                    let name = self.fresh("i");
                    *out += &format!("{indent}for (u8 {name} = 0; {name} < {k}; {name}++) {{\n");
                    self.vars.push((name.clone(), "u8"));
                    self.fixed.push(name);
                    self.block(2, out, indent);
                    self.end_scope(s);
                    *out += &format!("{indent}}}\n");
                }
                11 => {
                    let k = 1 + self.below(5);
                    let name = self.fresh("w");
                    let s = self.scope();
                    *out += &format!("{indent}u16 {name} = {k};\n");
                    *out += &format!("{indent}while ({name} != 0) {{\n");
                    let inner = format!("{indent}    ");
                    *out += &format!("{inner}{name}--;\n");
                    self.vars.push((name.clone(), "u16"));
                    self.fixed.push(name);
                    self.block(1, out, indent);
                    let c = self.cond();
                    let jump = self.pick(&["break", "continue"]);
                    *out += &format!("{inner}if ({c}) {{ {jump}; }}\n");
                    self.block(1, out, indent);
                    self.end_scope(s);
                    *out += &format!("{indent}}}\n");
                }
                12 => {
                    let e = self.expr("u8");
                    *out += &format!("{indent}switch ({e} % 4) {{\n");
                    for label in ["case 0, 1:", "case 2:", "default:"] {
                        *out += &format!("{indent}    {label} {{\n");
                        self.block(1, out, &format!("{indent}    "));
                        *out += &format!("{indent}    }}\n");
                    }
                    *out += &format!("{indent}}}\n");
                }
                _ => {
                    let ty = self.pick(&["u8", "i8", "u16", "i16"]);
                    let name = self.fresh("d");
                    let e = self.expr(ty);
                    *out += &format!("{indent}{ty} {name} = {e};\n");
                    *out += &format!("{indent}do {{\n");
                    self.vars.push((name.clone(), ty));
                    self.fixed.push(name.clone());
                    self.block(1, out, indent);
                    *out += &format!("{indent}    {name} >>= 1;\n");
                    let stop = if ty.starts_with('i') {
                        format!("{name} != 0 && {name} != -1")
                    } else {
                        format!("{name} != 0")
                    };
                    *out += &format!("{indent}}} while ({stop});\n");
                }
            }
        }
    }

    fn program(seed: u64) -> String {
        let mut g = Gen {
            state: seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1,
            vars: Vec::new(),
            fns: Vec::new(),
            depth: 0,
            structs: Vec::new(),
            bools: Vec::new(),
            fixed: Vec::new(),
            names: 0,
        };
        let mut src = String::from(
            "struct S { u8 a; i16 b; u16 c[2]; }
S g_s = {1, -2, {3, 4}};
void touch(S* p, u8 k) { p.a += k; p.c[k % 2] ^= (u16)p.b; p.b -= (i16)p.a; }
S make(u8 k) { S r = {k, (i16)k * -3, {(u16)k << 4, 9}}; return r; }
",
        );
        for ty in TYPES {
            src += &format!("{ty} g_{ty} = {}; {ty} arr_{ty}[9];\n", g.literal(ty));
        }
        let mut globals: Vec<(String, &'static str)> =
            TYPES.iter().map(|t| (format!("g_{t}"), *t)).collect();
        globals.extend([
            ("g_s.a".to_string(), "u8"),
            ("g_s.b".to_string(), "i16"),
            ("g_s.c[1]".to_string(), "u16"),
        ]);
        for f in 0..3 {
            let ret = g.pick(&TYPES);
            let params: Vec<&'static str> = (0..1 + g.below(3)).map(|_| g.pick(&TYPES)).collect();
            g.vars = globals.clone();
            g.structs.clear();
            g.bools.clear();
            g.fixed.clear();
            let mut body = String::new();
            let sig: Vec<String> = params
                .iter()
                .enumerate()
                .map(|(i, t)| {
                    g.vars.push((format!("p{i}"), t));
                    format!("{t} p{i}")
                })
                .collect();
            g.stmts(2, &mut body, "    ");
            let r = g.expr(ret);
            src += &format!(
                "{ret} f{f}({}) {{\n{body}    return {r};\n}}\n",
                sig.join(", ")
            );
            g.fns.push((format!("f{f}"), params, ret));
        }
        g.vars = globals;
        g.structs.clear();
        g.bools.clear();
        g.fixed.clear();
        let mut body = String::new();
        g.stmts(6, &mut body, "    ");
        let r = g.expr("u16");
        src += &format!("u16 main() {{\n{body}    return {r};\n}}\n");
        src
    }
}

/// The seeds a random test tries: as many as `var` says (`default` without it), from
/// `SPRK_FUZZ_START` (1 without it), so scheduled runs can try new programs each time.
fn seeds(var: &str, default: u64) -> std::ops::Range<u64> {
    let count = std::env::var(var).map_or(default, |s| s.parse().expect("a count"));
    let start = std::env::var("SPRK_FUZZ_START").map_or(1, |s| s.parse().expect("a seed"));
    start..start + count
}

#[test]
fn random_programs_match_interpreter() {
    for seed in seeds("SPRK_EMU_FUZZ", 40) {
        let src = Gen::program(seed);
        let result = std::panic::catch_unwind(|| check(&src));
        assert!(result.is_ok(), "seed {seed}:\n{src}");
    }
}

/// Random programs again with every function in a bank of its own, so every call between
/// functions goes through a trampoline, on each controller.
#[test]
fn random_programs_match_interpreter_banked() {
    let mbcs = [Mbc::Mbc1, Mbc::Mbc3, Mbc::Mbc5];
    for seed in seeds("SPRK_EMU_FUZZ", 15) {
        let src = Gen::program(seed);
        let setup = Setup {
            spread: Some((mbcs[seed as usize % 3], 1)),
            ..Setup::default()
        };
        let result = std::panic::catch_unwind(|| check_module_with(&compile(&src), &setup));
        assert!(result.is_ok(), "seed {seed}:\n{src}");
    }
}

/// Random programs again, guided by made-up profiles (some statements never run, some run
/// very often) and stopped after a random number of optimization steps: neither may change
/// what a program does.
#[test]
fn random_programs_match_interpreter_guided() {
    for seed in seeds("SPRK_EMU_FUZZ", 15) {
        let src = Gen::program(seed);
        let module = compile(&src);
        let mut state = seed.wrapping_mul(0x2545_F491_4F6C_DD1D) | 1;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let counts: sprk::freq::Counts = module
            .fns
            .iter()
            .flat_map(|f| f.blocks.iter().flat_map(|b| &b.insts))
            .filter_map(|i| match i {
                sprk::ir::Inst::Pos(p) => Some(*p),
                _ => None,
            })
            .map(|p| (p, [0, 1, 10, 1000][next() as usize % 4]))
            .collect();
        let setup = Setup {
            profile: Some(std::sync::Arc::new(counts)),
            bisect: (seed % 3 != 0).then(|| (next() % 120) as u32),
            ..Setup::default()
        };
        let result = std::panic::catch_unwind(|| check_module_with(&module, &setup));
        assert!(result.is_ok(), "seed {seed}:\n{src}");
    }
}

/// What `main` returned, the globals after, and the hardware log.
type Outcome = (
    Result<Option<u16>, interp::Error>,
    Vec<Vec<u8>>,
    Vec<interp::Access>,
);

/// Runs `main` in the interpreter.
fn interpret(module: &Module) -> Outcome {
    let mut interp = Interp::new(module, Hw::default()).expect("fits in memory");
    let result = interp.call(module.fn_named("main").unwrap(), &[]);
    let globals = (0..module.globals.len())
        .map(|g| interp.global(sprk::ir::GlobalId(g)).to_vec())
        .collect();
    (result, globals, interp.io.trace.log)
}

/// Optimized IR must behave like the original. No emulator, so it covers many more programs.
#[test]
fn random_programs_optimize_like_unoptimized() {
    for seed in seeds("SPRK_OPT_FUZZ", 1000) {
        let src = Gen::program(seed);
        let result = std::panic::catch_unwind(|| {
            let module = compile(&src);
            let before = interpret(&module);
            for level in &OptLevel::ALL[1..] {
                let mut optimized = module.clone();
                sprk::opt::optimize(&mut optimized, *level);
                optimized
                    .verify()
                    .unwrap_or_else(|e| panic!("{level:?}: {e}\n{optimized}"));
                let after = interpret(&optimized);
                assert_eq!(
                    before.0, after.0,
                    "{level:?}: result\n{module}\n{optimized}"
                );
                assert_eq!(
                    before.1, after.1,
                    "{level:?}: globals\n{module}\n{optimized}"
                );
                assert_eq!(
                    before.2, after.2,
                    "{level:?}: hardware\n{module}\n{optimized}"
                );
            }
        });
        assert!(result.is_ok(), "seed {seed}:\n{src}");
    }
}

/// Exhaustive switches whose every case returns, with nothing after them.
#[test]
fn switches_that_always_return() {
    check(
        "enum Dir { Up, Down, Left }
        u8 r[6];
        u8 turn(Dir d) {
            switch (d) {
                case Dir.Up: return 1;
                case Dir.Down, Dir.Left: return 2;
            }
        }
        u8 pick(bool b) {
            switch (b) {
                case true: return 3;
                case false: return 4;
            }
        }
        void main() {
            r[0] = turn(Dir.Up); r[1] = turn(Dir.Down); r[2] = turn(Dir.Left);
            r[3] = pick(true); r[4] = pick(false);
        }",
    );
}
