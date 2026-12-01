//! The source-level debugger: runs a program in the emulator under control, with breakpoints on
//! lines and functions, stepping by statement (into, over, and out of calls), a call stack in
//! Sprocket terms, and variables. `sprk debug` and `sprk dap` drive it.

use crate::codegen::{Code, Far, far, show_far};
use crate::debug::{Info, Value, Var};
use crate::emu::Gameboy;
use crate::ir::SrcPos;
use crate::timing::{Flow, decode};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Breakpoint {
    pub id: u32,
    /// The file and line (from 0) it stops on: the asked-for line, or the next one with code.
    pub file: usize,
    pub line: u32,
    addrs: Vec<Far>,
}

/// One call on the shadow stack: where it went, the stack pointer just after, which points at
/// its return address, and the bank mapped when it was made, which the return address is in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Call {
    target: Far,
    sp: u16,
    bank: u16,
}

/// A frame of the call stack as the source sees it.
#[derive(Debug, Clone, PartialEq)]
pub struct Frame {
    /// The function, or `None` for an interrupt's entry.
    pub function: Option<usize>,
    pub name: String,
    pub pc: Far,
    pub pos: Option<SrcPos>,
}

/// Why execution stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stop {
    Breakpoint(u32),
    Step,
    Pause,
    /// `main` returned and the CPU idles.
    Exited,
    /// An array index was out of bounds.
    Trapped,
    /// The CPU executed an opcode it does not have.
    Locked,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Paused,
    Running,
    /// Until a new statement starts: deeper too (into), or only this deep or shallower (over).
    Step {
        depth: usize,
        line: Option<(usize, u32)>,
        into: bool,
    },
    /// Until the stack is shallower than `depth`.
    Out {
        depth: usize,
    },
}

pub struct Debugger {
    pub gb: Gameboy,
    pub info: Info,
    breakpoints: Vec<Breakpoint>,
    next_id: u32,
    calls: Vec<Call>,
    mode: Mode,
    /// Statement starts in functions, in address order.
    starts: Vec<Far>,
    trap: Option<std::ops::Range<Far>>,
    /// Where the program jumped to the trap from, once it has.
    trapped_at: Option<Far>,
    /// The two instructions run last, the latest first.
    recent: [Far; 2],
}

impl Debugger {
    pub fn new(gb: Gameboy, info: Info) -> Debugger {
        let mut starts: Vec<Far> = info
            .map
            .lines
            .iter()
            .map(|l| l.0)
            .filter(|&a| info.fn_at(a).is_some())
            .collect();
        starts.dedup();
        let syms = &info.map.symbols;
        let trap = syms.iter().position(|s| s.1 == "trap").map(|i| {
            let end = syms[i + 1..]
                .iter()
                .map(|s| s.0)
                .find(|&a| a > syms[i].0)
                .unwrap_or(Far::MAX);
            syms[i].0..end
        });
        Debugger {
            gb,
            info,
            breakpoints: Vec::new(),
            next_id: 1,
            calls: Vec::new(),
            mode: Mode::Paused,
            starts,
            trap,
            trapped_at: None,
            recent: [0; 2],
        }
    }

    pub fn breakpoints(&self) -> &[Breakpoint] {
        &self.breakpoints
    }

    /// A breakpoint on line `line` (from 0) of `file`, or the first line after it with code.
    pub fn break_line(&mut self, file: usize, line: u32) -> Option<&Breakpoint> {
        let (line, addrs) = self.info.line_addrs(file, line)?;
        Some(self.add(file, line, addrs))
    }

    /// A breakpoint where function `name` starts.
    pub fn break_fn(&mut self, name: &str) -> Option<&Breakpoint> {
        let f = self.info.fn_named(name)?;
        let range = self.info.fns[f].code.clone()?;
        let (addr, pos) = *self.info.map.lines.iter().find(|l| range.contains(&l.0))?;
        let (file, line) = self.info.line_of(pos);
        Some(self.add(file, line, vec![addr]))
    }

    fn add(&mut self, file: usize, line: u32, addrs: Vec<Far>) -> &Breakpoint {
        self.breakpoints.push(Breakpoint {
            id: self.next_id,
            file,
            line,
            addrs,
        });
        self.next_id += 1;
        self.breakpoints.last().expect("just added")
    }

    pub fn delete(&mut self, id: u32) -> bool {
        let before = self.breakpoints.len();
        self.breakpoints.retain(|b| b.id != id);
        self.breakpoints.len() != before
    }

    /// Deletes every breakpoint in `file`.
    pub fn clear_file(&mut self, file: usize) {
        self.breakpoints.retain(|b| b.file != file);
    }

    pub fn clear_all(&mut self) {
        self.breakpoints.clear();
    }

    pub fn running(&self) -> bool {
        self.mode != Mode::Paused
    }

    pub fn cont(&mut self) {
        self.mode = Mode::Running;
    }

    pub fn pause(&mut self) {
        self.mode = Mode::Paused;
    }

    /// Steps to the next statement, into calls (`into`) or over them.
    pub fn step(&mut self, into: bool) {
        self.mode = Mode::Step {
            depth: self.depth(),
            line: self.current_line(),
            into,
        };
    }

    /// Runs until the current function returns.
    pub fn step_out(&mut self) {
        match self.depth() {
            0 => self.mode = Mode::Running,
            depth => self.mode = Mode::Out { depth },
        }
    }

    /// How many source functions deep the program is.
    fn depth(&self) -> usize {
        self.calls
            .iter()
            .filter(|c| self.is_frame(c.target))
            .count()
    }

    /// Whether a call to `target` makes a frame people see: a function or an interrupt entry.
    fn is_frame(&self, target: Far) -> bool {
        matches!(
            self.info.map.code_at(target),
            Some((r, Code::Function(_))) if r.start == target
        ) || (0x40..0x68).contains(&target)
    }

    fn current_line(&self) -> Option<(usize, u32)> {
        let p = self.info.pos_at(self.pc())?;
        Some(self.info.line_of(p))
    }

    /// Where the CPU is, in the bank mapped now.
    fn pc(&self) -> Far {
        self.gb.far(self.gb.cpu.pc)
    }

    /// Runs one instruction, keeping the shadow stack.
    fn step_instruction(&mut self) {
        let pc = self.gb.cpu.pc;
        let sp = self.gb.cpu.sp;
        let bank = self.gb.bus.cart.high_bank() as u16;
        let inst = decode(pc, |a| self.gb.bus.peek(a));
        self.gb.step();
        let (now, nsp) = (self.gb.cpu.pc, self.gb.cpu.sp);
        let called = matches!(inst.flow, Flow::Call { target, .. } if target == now)
            && nsp == sp.wrapping_sub(2);
        let dispatched =
            (0x40..0x68).contains(&now) && now % 8 == 0 && nsp == sp.wrapping_sub(2) && !called;
        if called || dispatched {
            self.calls.push(Call {
                target: self.pc(),
                sp: nsp,
                bank,
            });
        }
        // A trampoline calls into its routine, which maps the function's bank and jumps there:
        // that call is the function's.
        if inst.flow == Flow::Indirect
            && let Some(last) = self.calls.last_mut()
            && last.sp == nsp
        {
            last.target = crate::codegen::far(self.gb.bus.cart.high_bank() as u16, now);
        }
        while self.calls.last().is_some_and(|c| nsp > c.sp) {
            self.calls.pop();
        }
    }

    /// Runs the current command for up to `cycles` machine cycles. Returns why it stopped, or
    /// `None` if it is still going (or was not going).
    pub fn run(&mut self, cycles: u64) -> Option<Stop> {
        if self.mode == Mode::Paused {
            return None;
        }
        let end = self.gb.bus.cycles + cycles * 4;
        // The instruction at a breakpoint we are leaving runs first.
        let mut first = true;
        while self.gb.bus.cycles < end {
            if self.gb.cpu.locked {
                return self.stop(Stop::Locked);
            }
            if self.gb.idle() {
                return self.stop(Stop::Exited);
            }
            if !first && let Some(b) = self.hit() {
                return self.stop(Stop::Breakpoint(b));
            }
            first = false;
            let from = self.pc();
            self.step_instruction();
            let pc = self.pc();
            self.recent = [from, self.recent[0]];
            if self.trap.as_ref().is_some_and(|r| r.start == pc) {
                // A failed check may jump to a block that only jumps to the trap.
                let lone = |a: Far| {
                    let i = decode(a as u16, |x| self.gb.peek_far(far((a >> 16) as u16, x)));
                    matches!(i.flow, Flow::Jump { target, cond: false } if Far::from(target) == pc)
                        && self.info.pos_at(a) != self.info.pos_at(self.recent[1])
                };
                let site = if lone(from) { self.recent[1] } else { from };
                self.trapped_at = Some(site);
                return self.stop(Stop::Trapped);
            }
            match self.mode {
                Mode::Step { depth, line, into } => {
                    let now = self.depth();
                    let at_start = self.starts.binary_search(&pc).is_ok();
                    let new_line = self.current_line() != line;
                    if at_start && (now < depth || (new_line && (into || now <= depth))) {
                        return self.stop(Stop::Step);
                    }
                }
                Mode::Out { depth } if self.depth() < depth => return self.stop(Stop::Step),
                _ => {}
            }
        }
        None
    }

    fn hit(&self) -> Option<u32> {
        let pc = self.pc();
        self.breakpoints
            .iter()
            .find(|b| b.addrs.contains(&pc))
            .map(|b| b.id)
    }

    fn stop(&mut self, why: Stop) -> Option<Stop> {
        self.mode = Mode::Paused;
        Some(why)
    }

    /// Runs the current command to its end, or until `cycles` pass (then it pauses).
    pub fn finish(&mut self, cycles: u64) -> Stop {
        match self.run(cycles) {
            Some(stop) => stop,
            None => {
                self.mode = Mode::Paused;
                Stop::Pause
            }
        }
    }

    /// The call stack, innermost first.
    pub fn frames(&self) -> Vec<Frame> {
        let mut out = Vec::new();
        let mut pc = self.trapped_at.unwrap_or(self.pc());
        let word =
            |a: u16| u16::from_le_bytes([self.gb.bus.peek(a), self.gb.bus.peek(a.wrapping_add(1))]);
        for call in self.calls.iter().rev() {
            if self.is_frame(call.target) {
                out.push(self.frame(pc));
            }
            // The caller is at the call, just before the return address.
            pc = far(call.bank, word(call.sp).wrapping_sub(1));
        }
        // The startup code that called `main` is no frame of the program's.
        if !matches!(self.info.map.code_at(pc), Some((_, Code::Startup)) | None) {
            out.push(self.frame(pc));
        }
        out
    }

    fn frame(&self, pc: Far) -> Frame {
        let pos = self.info.pos_at(pc);
        match self.info.map.code_at(pc) {
            Some((_, Code::Function(f))) => Frame {
                function: Some(f),
                name: self.info.fns[f].name.clone(),
                pc,
                pos,
            },
            Some((_, Code::Entry(f))) => Frame {
                function: None,
                name: format!("interrupt entry of {}", self.info.fns[f].name),
                pc,
                pos: None,
            },
            _ => Frame {
                function: None,
                name: self.place_name(pc),
                pc,
                pos: None,
            },
        }
    }

    fn place_name(&self, pc: Far) -> String {
        if (0x40..0x68).contains(&pc) {
            return "interrupt".into();
        }
        let syms = &self.info.map.symbols;
        let i = syms.partition_point(|s| s.0 <= pc);
        match i.checked_sub(1) {
            Some(i) => format!("{}+{}", syms[i].1, pc - syms[i].0),
            None => show_far(pc),
        }
    }

    /// The variables in scope in `frame`.
    pub fn vars(&self, frame: &Frame) -> Vec<&Var> {
        match (frame.function, frame.pos) {
            (Some(f), Some(p)) => self.info.vars_at(f, p),
            _ => Vec::new(),
        }
    }

    /// Evaluates a watch expression in `frame`, or globally without one.
    pub fn eval(&self, expr: &str, frame: Option<&Frame>) -> Result<Value, String> {
        let vars = frame.map(|f| self.vars(f)).unwrap_or_default();
        let file = frame.and_then(|f| f.pos).map(|p| p.file as usize);
        self.info.eval(expr, &vars, file, &|a| self.gb.peek_far(a))
    }

    /// Shows a value as source would write it.
    pub fn show(&self, v: &Value) -> String {
        self.info.show(v, &|a| self.gb.peek_far(a))
    }

    /// The fields or elements of a value, if it has any.
    pub fn children(&self, v: &Value) -> Vec<(String, Value)> {
        match v {
            Value::At(ty, addr) => self.info.children(ty, *addr, &|a| self.gb.peek_far(a)),
            Value::Int(..) => Vec::new(),
        }
    }

    /// Where the program is, for people: `path:line` or a code address.
    pub fn location(&self) -> String {
        let pc = self.trapped_at.unwrap_or(self.pc());
        match self.info.pos_at(pc) {
            Some(p) => {
                let f = self.info.fn_at(pc).map(|f| self.info.fns[f].name.as_str());
                format!("{} in {}", self.info.describe(p), f.unwrap_or("?"))
            }
            None => self.place_name(pc),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codegen::{self, OptLevel, Options};
    use crate::{build, load, sema};

    const SRC: &str = "u8 g;
u8 add(u8 a, u8 b) {
    u8 s = a + b;
    return s;
}
void twice() {
    g = add(g, 1);
    g = add(g, 2);
}
void main() {
    twice();
    twice();
    u8 t[2] = {1, 2};
    g = t[g];
}
";

    /// With `spread`, each function is in a bank of its own and calls go through trampolines.
    fn debugger(opt: OptLevel, spread: bool) -> Debugger {
        let (files, _) = load::load_mem(&[("main.spk", SRC)]);
        let (program, diags) = sema::check(&files);
        assert!(diags.is_empty(), "{diags:?}");
        let module = build::build(&files, &program);
        let opts = Options {
            opt,
            spread: spread.then_some(1),
            ..Options::default()
        };
        let rom = codegen::compile(&module, &opts).unwrap();
        let info = Info::new(&files, &program, &module, &rom);
        Debugger::new(Gameboy::new(rom.bytes).unwrap(), info)
    }

    fn line(d: &Debugger) -> u32 {
        d.current_line().map_or(0, |l| l.1 + 1)
    }

    #[test]
    fn breakpoints_stack_and_variables() {
        for spread in [false, true] {
            breakpoints_stack_and_variables_in(spread);
        }
    }

    fn breakpoints_stack_and_variables_in(spread: bool) {
        let mut d = debugger(OptLevel::O0, spread);
        let b = d.break_line(0, 3).unwrap().clone();
        assert_eq!(b.line, 3);
        d.cont();
        assert_eq!(d.finish(1_000_000), Stop::Breakpoint(b.id));
        assert_eq!(line(&d), 4);
        let frames = d.frames();
        let names: Vec<&str> = frames.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["add", "twice", "main"]);
        assert_eq!(d.info.describe(frames[1].pos.unwrap()), "main.spk:7");
        let show = |d: &Debugger, e: &str, f: usize| {
            let frames = d.frames();
            d.show(&d.eval(e, Some(&frames[f])).unwrap())
        };
        assert_eq!(show(&d, "s", 0), "1");
        assert_eq!(show(&d, "a + b", 0), "1");
        assert!(d.eval("s", Some(&frames[1])).is_err());
        d.cont();
        assert_eq!(d.finish(1_000_000), Stop::Breakpoint(b.id));
        assert_eq!(show(&d, "s", 0), "3");
        assert!(d.delete(b.id));
        assert!(!d.delete(b.id));
        d.cont();
        assert_eq!(d.finish(1_000_000), Stop::Trapped);
        assert_eq!(d.show(&d.eval("g", None).unwrap()), "6");
    }

    #[test]
    fn stepping_into_over_and_out() {
        for spread in [false, true] {
            stepping_into_over_and_out_in(spread);
        }
    }

    fn stepping_into_over_and_out_in(spread: bool) {
        let mut d = debugger(OptLevel::O0, spread);
        d.break_fn("twice").unwrap();
        d.cont();
        assert!(matches!(d.finish(1_000_000), Stop::Breakpoint(_)));
        assert_eq!(line(&d), 7);
        d.step(true);
        assert_eq!(d.finish(1_000_000), Stop::Step);
        assert_eq!((line(&d), d.frames()[0].name.as_str()), (3, "add"));
        d.step(true);
        d.finish(1_000_000);
        assert_eq!(line(&d), 4);
        d.step_out();
        assert_eq!(d.finish(1_000_000), Stop::Step);
        assert_eq!(d.frames()[0].name, "twice");
        d.step(false);
        d.finish(1_000_000);
        assert_eq!(line(&d), 8);
        d.step(false);
        d.finish(1_000_000);
        assert_eq!((line(&d), d.frames()[0].name.as_str()), (9, "twice"));
        d.step(false);
        d.finish(1_000_000);
        assert_eq!((line(&d), d.frames()[0].name.as_str()), (12, "main"));
    }

    #[test]
    fn traps_and_optimized_code() {
        let mut d = debugger(OptLevel::O2, true);
        d.break_line(0, 13).unwrap();
        d.cont();
        assert!(matches!(d.finish(1_000_000), Stop::Breakpoint(_)));
        // Locals are gone at -O2, but globals and lines remain.
        assert!(d.eval("t", d.frames().first()).is_err());
        assert_eq!(d.show(&d.eval("g", None).unwrap()), "6");
        d.cont();
        assert_eq!(d.finish(1_000_000), Stop::Trapped);
        let mut d = debugger(OptLevel::O0, false);
        d.cont();
        assert_eq!(d.finish(1_000_000), Stop::Trapped);
        assert_eq!(d.location(), "main.spk:14 in main");
        assert_eq!(d.frames()[0].name, "main");
    }
}
