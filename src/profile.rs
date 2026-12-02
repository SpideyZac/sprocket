//! The cycle profiler: runs a program in the emulator and counts where its machine cycles go,
//! by instruction, then by function and source line, frame by frame, and per interrupt.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write;

use crate::codegen::{Code, Far};
use crate::debug::Info;
use crate::emu::{FRAME_CYCLES, Gameboy};
use crate::timing::{Flow, decode};

/// Machine cycles in a frame.
pub const FRAME: u64 = FRAME_CYCLES / 4;
/// Machine cycles of vertical blanking: 10 lines.
pub const VBLANK: u64 = FRAME * 10 / 154;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Runs {
    pub calls: u64,
    pub total: u64,
    pub most: u64,
}

/// A handler run in progress: its function, the stack pointer while it runs, and when it began.
struct Active {
    f: usize,
    sp: u16,
    start: u64,
}

#[derive(Default)]
pub struct Profile {
    /// Machine cycles spent on the instruction at each address, interrupt dispatch counted with
    /// the handler's entry.
    pub cycles: BTreeMap<Far, u64>,
    /// How many times the instruction at each address ran.
    pub runs: BTreeMap<Far, u64>,
    /// Machine cycles the CPU spent halted or stopped.
    pub idle: u64,
    /// Busy machine cycles of each finished frame.
    pub frames: Vec<u64>,
    busy: u64,
    /// Each interrupt handler's runs, from dispatch to `reti`.
    pub handlers: HashMap<usize, Runs>,
    active: Option<Active>,
}

impl Profile {
    /// Runs one instruction (or dispatch, or idle cycle), counting its cycles.
    pub fn step(&mut self, gb: &mut Gameboy, info: &Info) {
        let pc = gb.cpu.pc;
        let at = gb.far(pc);
        let waiting = gb.cpu.halted || gb.cpu.stopped;
        let before = gb.bus.cycles;
        let opcode = gb.bus.peek(pc);
        gb.step();
        let spent = (gb.bus.cycles - before) / 4;
        if waiting && gb.cpu.pc == pc {
            self.idle += spent;
            return;
        }
        self.busy += spent;
        let now = gb.cpu.pc;
        let dispatched = (0x40..0x68).contains(&now)
            && now.is_multiple_of(8)
            && !(0x40..0x68).contains(&pc)
            && gb.cpu.sp != 0
            && u16::from_le_bytes([gb.bus.peek(gb.cpu.sp), gb.bus.peek(gb.cpu.sp + 1)]) == pc;
        if dispatched {
            *self.cycles.entry(Far::from(now)).or_default() += spent;
            let entry = match decode(now, |a| gb.bus.peek(a)).flow {
                Flow::Jump { target, .. } => Some(Far::from(target)),
                _ => None,
            };
            if let Some(Code::Entry(f)) = entry.and_then(|e| info.map.code_at(e)).map(|c| c.1) {
                self.active = Some(Active {
                    f,
                    sp: gb.cpu.sp,
                    start: before,
                });
            }
            return;
        }
        *self.cycles.entry(at).or_default() += spent;
        *self.runs.entry(at).or_default() += 1;
        if opcode == 0xD9
            && let Some(a) = &self.active
            && gb.cpu.sp == a.sp.wrapping_add(2)
        {
            let took = (gb.bus.cycles - a.start) / 4;
            let r = self.handlers.entry(a.f).or_default();
            r.calls += 1;
            r.total += took;
            r.most = r.most.max(took);
            self.active = None;
        }
    }

    /// Runs one frame (or one frame's time with the LCD off).
    pub fn frame(&mut self, gb: &mut Gameboy, info: &Info) {
        gb.bus.ppu.frame_done = false;
        let end = gb.bus.cycles + FRAME_CYCLES;
        while !gb.bus.ppu.frame_done && gb.bus.cycles < end {
            self.step(gb, info);
        }
        self.frames.push(self.busy);
        self.busy = 0;
    }

    /// The share of the last frame the CPU was busy, in percent.
    pub fn last_busy(&self) -> Option<f64> {
        self.frames.last().map(|&b| 100.0 * b as f64 / FRAME as f64)
    }

    /// Where the cycles went: frames, functions, handlers, and the hottest lines.
    pub fn report(&self, info: &Info) -> String {
        let mut out = String::new();
        let busy: u64 = self.cycles.values().sum();
        let pct = |n: u64| {
            if busy == 0 {
                0.0
            } else {
                100.0 * n as f64 / busy as f64
            }
        };
        let frames = self.frames.len() as u64;
        let _ = writeln!(
            out,
            "{frames} frames; machine cycles, {FRAME} to a frame, {VBLANK} of them vertical blanking"
        );
        if let Some((worst, &most)) = self.frames.iter().enumerate().max_by_key(|f| f.1) {
            let avg = self.frames.iter().sum::<u64>() / frames.max(1);
            let share = |n: u64| 100.0 * n as f64 / FRAME as f64;
            let _ = writeln!(
                out,
                "busy {avg} cycles a frame on average ({:.1}%), at most {most} ({:.1}%, frame {})",
                share(avg),
                share(most),
                worst + 1
            );
        }
        let _ = writeln!(out, "halted {} cycles, busy {busy}", self.idle);
        let mut by_code: HashMap<String, (u64, Option<std::ops::Range<Far>>)> = HashMap::new();
        let mut by_line: HashMap<(usize, u32), u64> = HashMap::new();
        for (&pc, &n) in &self.cycles {
            if n == 0 {
                continue;
            }
            let (name, at) = match info.map.code_at(pc) {
                Some((r, Code::Function(f))) => (info.fns[f].name.clone(), Some(r)),
                Some((_, Code::Entry(f))) => (format!("{} (entry)", info.fns[f].name), None),
                Some((_, Code::Runtime)) => {
                    let i = info.map.symbols.partition_point(|s| s.0 <= pc);
                    let name = i
                        .checked_sub(1)
                        .map_or("runtime", |i| info.map.symbols[i].1.as_str());
                    (format!("{name} (runtime)"), None)
                }
                Some((_, Code::Shared)) => ("shared code".into(), None),
                Some((_, Code::Trampoline(_))) => ("calls between banks".into(), None),
                Some((_, Code::Startup)) => ("startup".into(), None),
                None if (0x40..0x68).contains(&pc) => ("interrupt dispatch".into(), None),
                None if (0x100..0x150).contains(&pc) => ("startup".into(), None),
                None if pc >= 0xFF80 => ("oam_dma routine".into(), None),
                None => ("elsewhere".into(), None),
            };
            by_code.entry(name).or_insert((0, at)).0 += n;
            if let Some(p) = info.pos_at(pc) {
                *by_line.entry(info.line_of(p)).or_default() += n;
            }
        }
        let mut code: Vec<_> = by_code.into_iter().collect();
        code.sort_by(|a, b| b.1.0.cmp(&a.1.0).then(a.0.cmp(&b.0)));
        let _ = writeln!(out, "\n{:<28} {:>12} {:>7}", "code", "cycles", "share");
        for (name, (n, at)) in &code {
            // Where the function starts: its first position is its header.
            let place = at
                .as_ref()
                .and_then(|r| info.map.lines.iter().find(|l| r.contains(&l.0)))
                .map(|l| info.describe(l.1))
                .unwrap_or_default();
            let _ = writeln!(out, "{name:<28} {n:>12} {:>6.1}%  {place}", pct(*n));
        }
        if !self.handlers.is_empty() {
            let _ = writeln!(
                out,
                "\n{:<28} {:>8} {:>8} {:>8}",
                "interrupt handler", "runs", "average", "most"
            );
            let mut hs: Vec<_> = self.handlers.iter().collect();
            hs.sort_by_key(|h| *h.0);
            for (&f, r) in hs {
                let _ = writeln!(
                    out,
                    "{:<28} {:>8} {:>8} {:>8}",
                    info.fns[f].name,
                    r.calls,
                    r.total / r.calls.max(1),
                    r.most
                );
            }
        }
        let mut lines: Vec<_> = by_line.into_iter().collect();
        lines.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        let _ = writeln!(out, "\nhottest lines");
        let lines: Vec<_> = lines
            .into_iter()
            .take(HOT_LINES)
            .map(|((file, line), n)| {
                let place = format!("{}:{}", info.files[file].path, line + 1);
                (place, file, line, n)
            })
            .collect();
        let width = lines.iter().map(|l| l.0.len()).max().unwrap_or(0);
        for (place, file, line, n) in lines {
            let f = &info.files[file];
            let start = f.lines.start(line).unwrap_or(0) as usize;
            let text = f.src[start..].lines().next().unwrap_or("").trim();
            let bar = "#".repeat((pct(n) / 5.0).round() as usize);
            let _ = writeln!(out, "{:>6.1}%  {place:<width$}  {bar:<20} {text}", pct(n));
        }
        out
    }
}

const HOT_LINES: usize = 15;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codegen::{self, OptLevel, Options};
    use crate::{build, load, sema};

    #[test]
    fn counts_functions_lines_and_handlers() {
        let src = "u8 g; u16 work; u8 IE_ at(0xFFFF);
interrupt(vblank) void tick() { g++; }
noinline void busy() {
    for (u8 i = 0; i < 200; i++) {
        work += (u16)i;
    }
}
void main() {
    IE_ = 1;
    enable_interrupts();
    while (g < 30) {
        busy();
        halt();
    }
}
";
        let (files, _) = load::load_mem(&[("main.spk", src)]);
        let (program, diags) = sema::check(&files);
        assert!(diags.is_empty(), "{diags:?}");
        let module = build::build(&files, &program);
        for (opt, spread) in [
            (OptLevel::O0, false),
            (OptLevel::O2, false),
            (OptLevel::O0, true),
        ] {
            let opts = Options {
                opt,
                spread: spread.then_some(1),
                ..Options::default()
            };
            let rom = codegen::compile(&module, &opts).unwrap();
            let info = Info::new(&files, &program, &module, &rom);
            let mut gb = Gameboy::new(rom.bytes.clone()).unwrap();
            // Turn the LCD on so frames have vblanks.
            gb.bus.write(0xFF40, 0x80);
            let mut p = Profile::default();
            for _ in 0..20 {
                p.frame(&mut gb, &info);
            }
            assert_eq!(p.frames.len(), 20);
            let tick = info.fn_named("tick").unwrap();
            let runs = p.handlers[&tick];
            assert!((18..=20).contains(&runs.calls), "{runs:?}");
            assert!(
                runs.most >= runs.total / runs.calls && runs.most < 200,
                "{runs:?}"
            );
            let report = p.report(&info);
            assert!(report.starts_with("20 frames;"), "{report}");
            let busy_line = report.lines().find(|l| l.starts_with("busy ")).unwrap();
            assert!(busy_line.contains("cycles a frame"), "{report}");
            let top = report.lines().nth(5).unwrap();
            assert!(
                top.starts_with("busy "),
                "{opt:?}: busy() should lead:\n{report}"
            );
            assert!(report.contains("main.spk:5"), "{report}");
            assert!(report.contains("\ntick "), "{report}");
            assert!(p.idle > 0);
        }
    }
}
