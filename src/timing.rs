//! Static timing: how many machine cycles (4 clock ticks each) code takes, read from the ROM's
//! bytes. A function's cost runs from its first instruction to its `ret`, callees included; a
//! handler's from the interrupt dispatch to its `reti`. Loops need bounds, which the build records
//! for loops it can count; anything else (an uncounted loop, `halt`) leaves no upper bound.

use std::collections::HashMap;
use std::ops::Range;

use crate::codegen::{Code, DebugMap, Far, Rom, far, rom_offset};

/// What an instruction does to the flow of control.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flow {
    Next,
    /// `jp`/`jr`, conditional or not.
    Jump {
        target: u16,
        cond: bool,
    },
    Call {
        target: u16,
        cond: bool,
    },
    /// `ret`, `reti`, or a conditional `ret`.
    Ret {
        cond: bool,
    },
    /// `jp hl`.
    Indirect,
    /// `halt` or `stop`: waits for something outside the program.
    Wait,
    /// An opcode the CPU does not have; it locks up.
    Illegal,
}

/// One decoded instruction: its length, its cycles when a condition fails (or when there is
/// none) and when it holds, and its flow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Inst {
    pub len: u16,
    pub cycles: u32,
    pub taken: u32,
    pub flow: Flow,
}

/// Decodes the instruction at `at`.
pub fn decode(at: u16, byte: impl Fn(u16) -> u8) -> Inst {
    let op = byte(at);
    let d8 = || byte(at.wrapping_add(1));
    let d16 = || u16::from_le_bytes([byte(at.wrapping_add(1)), byte(at.wrapping_add(2))]);
    let plain = |len, cycles| Inst {
        len,
        cycles,
        taken: cycles,
        flow: Flow::Next,
    };
    match op {
        0xCB => {
            let cb = d8();
            let cycles = match (cb & 7 == 6, (0x40..0x80).contains(&cb)) {
                (false, _) => 2,
                (true, true) => 3,
                (true, false) => 4,
            };
            plain(2, cycles)
        }
        0x18 | 0x20 | 0x28 | 0x30 | 0x38 => {
            let target = at.wrapping_add(2).wrapping_add(d8() as i8 as u16);
            let cond = op != 0x18;
            Inst {
                len: 2,
                cycles: if cond { 2 } else { 3 },
                taken: 3,
                flow: Flow::Jump { target, cond },
            }
        }
        0xC3 | 0xC2 | 0xCA | 0xD2 | 0xDA => {
            let cond = op != 0xC3;
            Inst {
                len: 3,
                cycles: if cond { 3 } else { 4 },
                taken: 4,
                flow: Flow::Jump {
                    target: d16(),
                    cond,
                },
            }
        }
        0xCD | 0xC4 | 0xCC | 0xD4 | 0xDC => {
            let cond = op != 0xCD;
            Inst {
                len: 3,
                cycles: if cond { 3 } else { 6 },
                taken: 6,
                flow: Flow::Call {
                    target: d16(),
                    cond,
                },
            }
        }
        0xC7 | 0xCF | 0xD7 | 0xDF | 0xE7 | 0xEF | 0xF7 | 0xFF => Inst {
            len: 1,
            cycles: 4,
            taken: 4,
            flow: Flow::Call {
                target: u16::from(op & 0x38),
                cond: false,
            },
        },
        0xC9 | 0xD9 => Inst {
            len: 1,
            cycles: 4,
            taken: 4,
            flow: Flow::Ret { cond: false },
        },
        0xC0 | 0xC8 | 0xD0 | 0xD8 => Inst {
            len: 1,
            cycles: 2,
            taken: 5,
            flow: Flow::Ret { cond: true },
        },
        0xE9 => Inst {
            len: 1,
            cycles: 1,
            taken: 1,
            flow: Flow::Indirect,
        },
        0x76 | 0x10 => Inst {
            len: if op == 0x10 { 2 } else { 1 },
            cycles: 1,
            taken: 1,
            flow: Flow::Wait,
        },
        0xD3 | 0xDB | 0xDD | 0xE3 | 0xE4 | 0xEB | 0xEC | 0xED | 0xF4 | 0xFC | 0xFD => Inst {
            len: 1,
            cycles: 1,
            taken: 1,
            flow: Flow::Illegal,
        },
        // `ld r, r'` and the ALU on registers; `[hl]` costs a memory access.
        0x40..=0xBF => plain(
            1,
            if op & 7 == 6 || (0x70..0x78).contains(&op) {
                2
            } else {
                1
            },
        ),
        0x01 | 0x11 | 0x21 | 0x31 => plain(3, 3),
        0x08 => plain(3, 5),
        0xEA | 0xFA => plain(3, 4),
        0x02 | 0x12 | 0x22 | 0x32 | 0x0A | 0x1A | 0x2A | 0x3A => plain(1, 2),
        0x03 | 0x13 | 0x23 | 0x33 | 0x0B | 0x1B | 0x2B | 0x3B => plain(1, 2),
        0x09 | 0x19 | 0x29 | 0x39 => plain(1, 2),
        0x34 | 0x35 => plain(1, 3),
        0x36 => plain(2, 3),
        0x06 | 0x0E | 0x16 | 0x1E | 0x26 | 0x2E | 0x3E => plain(2, 2),
        0xC6 | 0xCE | 0xD6 | 0xDE | 0xE6 | 0xEE | 0xF6 | 0xFE => plain(2, 2),
        0xE0 | 0xF0 => plain(2, 3),
        0xE2 | 0xF2 => plain(1, 2),
        0xE8 => plain(2, 4),
        0xF8 => plain(2, 3),
        0xF9 => plain(1, 2),
        0xC1 | 0xD1 | 0xE1 | 0xF1 => plain(1, 3),
        0xC5 | 0xD5 | 0xE5 | 0xF5 => plain(1, 4),
        // `inc`/`dec` of a register, rotates of `a`, `daa`, `cpl`, `scf`, `ccf`, `nop`, `di`, `ei`.
        _ => plain(1, 1),
    }
}

/// The most cycles code can take, or why there is no telling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Max {
    Cycles(u32),
    Unbounded(Why),
}

/// Why code has no upper bound, and where.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Why {
    /// A loop with no known bound starts here.
    Loop(Far),
    /// `halt` or `stop` waits here.
    Wait(Far),
    /// Control goes somewhere the analysis cannot follow from here.
    Unknown(Far),
    /// A copy or fill here runs for a length the analysis cannot see.
    Length(Far),
}

impl Max {
    fn plus(self, o: Max) -> Max {
        match (self, o) {
            (Max::Cycles(a), Max::Cycles(b)) => Max::Cycles(a.saturating_add(b)),
            (Max::Unbounded(w), _) | (_, Max::Unbounded(w)) => Max::Unbounded(w),
        }
    }

    fn most(self, o: Max) -> Max {
        match (self, o) {
            (Max::Cycles(a), Max::Cycles(b)) => Max::Cycles(a.max(b)),
            (Max::Unbounded(w), _) | (_, Max::Unbounded(w)) => Max::Unbounded(w),
        }
    }

    fn times(self, k: u32) -> Max {
        match self {
            Max::Cycles(a) => Max::Cycles(a.saturating_mul(k)),
            u => u,
        }
    }
}

/// The fewest and most cycles from entering code to returning. `min` is `None` when it never
/// returns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cost {
    pub min: Option<u32>,
    pub max: Max,
}

#[derive(Debug, Clone, Copy)]
struct Edge {
    from: usize,
    to: usize,
    min: u32,
    max: Max,
}

/// Interrupt dispatch: two idle cycles, pushing `PC`, and the jump to the vector.
pub const DISPATCH: u32 = 5;
/// The `oam_dma` routine in high RAM: start the copy, wait 40 rounds, return.
const DMA_ROUTINE: (Far, u32) = (0xFF93, 168);

/// Timing questions about one ROM.
pub struct Timing<'a> {
    rom: &'a [u8],
    debug: &'a DebugMap,
    memo: HashMap<Far, Cost>,
    busy: Vec<Far>,
}

/// `target` as code at `from` reaches it: in the same bank, or bank 0.
fn reach(from: Far, target: u16) -> Far {
    far((from >> 16) as u16, target)
}

/// The address `len` bytes after `at`.
fn after(at: Far, len: u16) -> Far {
    reach(at, (at as u16).wrapping_add(len))
}

impl<'a> Timing<'a> {
    pub fn new(rom: &'a Rom) -> Timing<'a> {
        Timing {
            rom: &rom.bytes,
            debug: &rom.debug,
            memo: HashMap::new(),
            busy: Vec::new(),
        }
    }

    fn byte(&self, a: Far) -> u8 {
        self.rom.get(rom_offset(a)).copied().unwrap_or(0xFF)
    }

    fn decode_at(&self, at: Far) -> Inst {
        decode(at as u16, |x| self.byte(reach(at, x)))
    }

    fn region_of(&self, start: Far) -> Option<(Range<Far>, Code)> {
        self.debug
            .code
            .iter()
            .find(|(r, _)| r.start == start && !r.is_empty())
            .cloned()
    }

    fn symbol(&self, at: Far) -> Option<&str> {
        let i = self.debug.symbols.partition_point(|(a, _)| *a < at);
        self.debug.symbols[i..]
            .iter()
            .take_while(|(a, _)| *a == at)
            .map(|(_, n)| n.as_str())
            .find(|n| RUNTIME.iter().any(|(r, _)| r == n))
    }

    /// One call of function `f`, from its first instruction to its return. `None` if it is not
    /// in the ROM.
    pub fn function(&mut self, f: usize) -> Option<Cost> {
        let (range, _) = self
            .debug
            .code
            .iter()
            .find(|(r, c)| *c == Code::Function(f) && !r.is_empty())?
            .clone();
        Some(self.code(range.start))
    }

    /// Interrupt handler `f` once: from the dispatch to the `reti`, saving and restoring
    /// registers included. `None` if `f` handles no interrupt.
    pub fn handler(&mut self, f: usize) -> Option<Cost> {
        let (range, _) = self
            .debug
            .code
            .iter()
            .find(|(_, c)| *c == Code::Entry(f))?
            .clone();
        let c = self.code(range.start);
        Some(Cost {
            min: c.min.map(|m| m + DISPATCH),
            max: c.max.plus(Max::Cycles(DISPATCH)),
        })
    }

    /// The code that starts at `start`: a function, an interrupt entry, or a shared sequence.
    fn code(&mut self, start: Far) -> Cost {
        if let Some(c) = self.memo.get(&start) {
            return *c;
        }
        if self.busy.contains(&start) {
            return Cost {
                min: Some(0),
                max: Max::Unbounded(Why::Unknown(start)),
            };
        }
        self.busy.push(start);
        let cost = match self.region_of(start) {
            Some((range, _)) => self.analyze(start, range, None),
            None => Cost {
                min: Some(0),
                max: Max::Unbounded(Why::Unknown(start)),
            },
        };
        self.busy.pop();
        self.memo.insert(start, cost);
        cost
    }

    /// What a call to `target` from `at` costs, the call itself aside. `None` for a call that
    /// never returns.
    fn call(&mut self, target: Far, at: Far, bc: Option<u16>) -> Option<(u32, Max)> {
        if target == DMA_ROUTINE.0 {
            return Some((DMA_ROUTINE.1, Max::Cycles(DMA_ROUTINE.1)));
        }
        if let Some((_, Code::Trampoline(f))) = self.region_of(target) {
            return self.far_call(target, f);
        }
        if let Some(name) = self.symbol(target) {
            let (_, cost) = RUNTIME
                .iter()
                .find(|(n, _)| *n == name)
                .expect("a runtime name");
            return match *cost {
                Routine::Never => None,
                Routine::Loop(lo, hi) => {
                    let end = self
                        .debug
                        .symbols
                        .iter()
                        .map(|s| s.0)
                        .find(|&a| a > target)
                        .unwrap_or(Far::MAX);
                    let c = match self.memo.get(&target) {
                        Some(c) => *c,
                        None => {
                            let c = self.analyze(target, target..end, Some((lo, hi)));
                            self.memo.insert(target, c);
                            c
                        }
                    };
                    c.min.map(|m| (m, c.max))
                }
                Routine::PerByte(per, extra) => match bc {
                    Some(n) => {
                        let n = if n == 0 { 0x10000 } else { u32::from(n) };
                        Some((per * n + extra, Max::Cycles(per * n + extra)))
                    }
                    None => Some((per + extra, Max::Unbounded(Why::Length(at)))),
                },
            };
        }
        let c = self.code(target);
        c.min.map(|m| (m, c.max))
    }

    /// A call through the trampoline at `stub` to function `f`: the trampoline and its routine,
    /// which maps `f`'s bank, calls it (through a `jp hl`), and maps the caller's bank back.
    fn far_call(&mut self, stub: Far, f: usize) -> Option<(u32, Max)> {
        let callee = self.function(f)?;
        let mut at = stub;
        let mut cycles = 0;
        for _ in 0..64 {
            let i = self.decode_at(at);
            match i.flow {
                Flow::Next => {
                    cycles += i.cycles;
                    at = after(at, i.len);
                }
                Flow::Jump {
                    target,
                    cond: false,
                } => {
                    cycles += i.taken;
                    at = reach(at, target);
                }
                Flow::Call {
                    target,
                    cond: false,
                } if self.decode_at(reach(at, target)).flow == Flow::Indirect => {
                    cycles += i.taken + self.decode_at(reach(at, target)).cycles;
                    at = after(at, i.len);
                }
                Flow::Ret { cond: false } => {
                    cycles += i.taken;
                    return callee
                        .min
                        .map(|m| (m + cycles, Max::Cycles(cycles).plus(callee.max)));
                }
                _ => break,
            }
        }
        Some((0, Max::Unbounded(Why::Unknown(stub))))
    }

    /// The value `BC` surely holds before instruction `i`: one `ld bc` earlier in the same
    /// straight run of code (or in a shared sequence it calls), with nothing after writing `B`
    /// or `C`.
    fn known_bc(
        &self,
        insts: &[(Far, Inst)],
        i: usize,
        targets: &std::collections::HashSet<Far>,
    ) -> Option<u16> {
        let mut at = insts[i].0;
        for &(p, inst) in insts[..i].iter().rev() {
            if after(p, inst.len) != at || targets.contains(&at) {
                return None;
            }
            match inst.flow {
                Flow::Next => match self.bc_write(p) {
                    BcWrite::Set(n) => return Some(n),
                    BcWrite::Other => return None,
                    BcWrite::None => {}
                },
                Flow::Call {
                    target,
                    cond: false,
                } if matches!(self.region_of(reach(p, target)), Some((_, Code::Shared))) => {
                    // A shared sequence is straight code up to its `ret`.
                    let mut last = BcWrite::None;
                    let mut a = reach(p, target);
                    loop {
                        let x = self.decode_at(a);
                        match x.flow {
                            Flow::Next => {}
                            Flow::Ret { cond: false } => break,
                            _ => return None,
                        }
                        match self.bc_write(a) {
                            BcWrite::None => {}
                            w => last = w,
                        }
                        a = after(a, x.len);
                    }
                    match last {
                        BcWrite::Set(n) => return Some(n),
                        BcWrite::Other => return None,
                        BcWrite::None => {}
                    }
                }
                _ => return None,
            }
            at = p;
        }
        None
    }

    /// What the instruction at `p` does to `BC`.
    fn bc_write(&self, p: Far) -> BcWrite {
        let cb = self.byte(after(p, 1));
        match self.byte(p) {
            0x01 => BcWrite::Set(u16::from_le_bytes([cb, self.byte(after(p, 2))])),
            0x03 | 0x0B | 0x04..=0x06 | 0x0C..=0x0E | 0x40..=0x4F | 0xC1 => BcWrite::Other,
            0xCB if cb & 7 < 2 && !(0x40..0x80).contains(&cb) => BcWrite::Other,
            _ => BcWrite::None,
        }
    }

    /// The code from `entry` within `range`. `rounds` bounds every loop in it, the least and the
    /// most times it goes back; otherwise the build's loop bounds apply.
    fn analyze(&mut self, entry: Far, range: Range<Far>, rounds: Option<(u32, u32)>) -> Cost {
        // The instructions reachable from the entry, in address order.
        let mut insts: Vec<(Far, Inst)> = Vec::new();
        let mut work = vec![entry];
        let mut seen = std::collections::HashSet::new();
        while let Some(a) = work.pop() {
            if !range.contains(&a) || !seen.insert(a) {
                continue;
            }
            let inst = self.decode_at(a);
            insts.push((a, inst));
            let next = after(a, inst.len);
            match inst.flow {
                Flow::Next | Flow::Call { .. } | Flow::Wait => work.push(next),
                Flow::Jump { target, cond } => {
                    work.push(reach(a, target));
                    if cond {
                        work.push(next);
                    }
                }
                Flow::Ret { cond: true } => work.push(next),
                Flow::Ret { cond: false } | Flow::Indirect | Flow::Illegal => {}
            }
        }
        insts.sort_by_key(|i| i.0);
        let index: HashMap<Far, usize> = insts.iter().enumerate().map(|(i, x)| (x.0, i)).collect();
        let exit = insts.len();
        let targets: std::collections::HashSet<Far> = insts
            .iter()
            .filter_map(|&(a, i)| match i.flow {
                Flow::Jump { target, .. } => Some(reach(a, target)),
                _ => None,
            })
            .collect();
        let trap = self
            .debug
            .symbols
            .iter()
            .find(|(_, n)| n == "trap")
            .map(|(a, _)| *a);
        let mut edges = Vec::new();
        let mut unbounded_at: Vec<(usize, Why)> = Vec::new();
        for (i, &(a, inst)) in insts.iter().enumerate() {
            let next = after(a, inst.len);
            let mut to = |target: Far, min: u32, max: Max, edges: &mut Vec<Edge>| {
                match index.get(&target) {
                    Some(&t) if range.contains(&target) => edges.push(Edge {
                        from: i,
                        to: t,
                        min,
                        max,
                    }),
                    // A trap stops the program: no way on from there.
                    _ if Some(target) == trap => {}
                    _ => unbounded_at.push((i, Why::Unknown(a))),
                }
            };
            match inst.flow {
                Flow::Next => to(next, inst.cycles, Max::Cycles(inst.cycles), &mut edges),
                Flow::Wait => to(next, inst.cycles, Max::Unbounded(Why::Wait(a)), &mut edges),
                Flow::Jump { target, cond } => {
                    to(
                        reach(a, target),
                        inst.taken,
                        Max::Cycles(inst.taken),
                        &mut edges,
                    );
                    if cond {
                        to(next, inst.cycles, Max::Cycles(inst.cycles), &mut edges);
                    }
                }
                Flow::Call { target, cond } => {
                    let bc = self.known_bc(&insts, i, &targets);
                    if let Some((lo, hi)) = self.call(reach(a, target), a, bc) {
                        let hi = Max::Cycles(inst.taken).plus(hi);
                        to(next, inst.taken + lo, hi, &mut edges);
                    }
                    if cond {
                        to(next, inst.cycles, Max::Cycles(inst.cycles), &mut edges);
                    }
                }
                Flow::Ret { cond } => {
                    edges.push(Edge {
                        from: i,
                        to: exit,
                        min: inst.taken,
                        max: Max::Cycles(inst.taken),
                    });
                    if cond {
                        to(next, inst.cycles, Max::Cycles(inst.cycles), &mut edges);
                    }
                }
                Flow::Indirect | Flow::Illegal => unbounded_at.push((i, Why::Unknown(a))),
            }
        }
        let loops: HashMap<usize, (u32, u32)> = match rounds {
            Some(r) => (0..insts.len()).map(|i| (i, r)).collect(),
            None => self
                .debug
                .loops
                .iter()
                .filter_map(|(a, lo, hi)| index.get(a).map(|&i| (i, (*lo, *hi))))
                .collect(),
        };
        let Some(&start) = index.get(&entry) else {
            return Cost {
                min: None,
                max: Max::Cycles(0),
            };
        };
        paths(exit + 1, start, exit, edges, &loops, &unbounded_at, |i| {
            insts[i].0
        })
    }
}

enum BcWrite {
    None,
    Set(u16),
    Other,
}

/// The runtime routines' costs from the call's end through their `ret`, as `codegen` writes
/// them; `tests::counted_loops_and_runtime_calls_stay_within_bounds` checks them in the emulator.
#[derive(Debug, Clone, Copy)]
enum Routine {
    /// Its one loop goes back at least and at most this many times.
    Loop(u32, u32),
    /// Cycles per byte of `BC`, plus the rest.
    PerByte(u32, u32),
    /// It never returns.
    Never,
}

const RUNTIME: [(&str, Routine); 9] = [
    ("memcpy", Routine::PerByte(14, 3)),
    ("memset", Routine::PerByte(11, 3)),
    // One round per bit of the multiplier up to its highest set one: 0 to 32.
    ("mul32", Routine::Loop(0, 32)),
    ("sdiv32", Routine::Loop(31, 31)),
    // One round per bit shifted, 1 to 31; shifting by 0 or by 32 or more skips the loop.
    ("shl32", Routine::Loop(0, 30)),
    ("shr32", Routine::Loop(0, 30)),
    ("sar32", Routine::Loop(0, 30)),
    ("trap", Routine::Never),
    ("exit", Routine::Never),
];

/// The fewest and most cycles from `start` to `exit` over a graph of `n` nodes. `loops` gives the
/// least and most times each loop header's back edges are taken; `stuck` marks nodes past which the analysis cannot see.
fn paths(
    n: usize,
    start: usize,
    exit: usize,
    mut edges: Vec<Edge>,
    loops: &HashMap<usize, (u32, u32)>,
    stuck: &[(usize, Why)],
    addr: impl Fn(usize) -> Far,
) -> Cost {
    let succs = |edges: &[Edge]| {
        let mut s = vec![Vec::new(); n];
        for (k, e) in edges.iter().enumerate() {
            s[e.from].push(k);
        }
        s
    };
    // Dominators over the reachable nodes, in reverse postorder.
    let order = {
        let s = succs(&edges);
        let mut seen = vec![false; n];
        let mut post = Vec::new();
        let mut stack = vec![(start, 0)];
        seen[start] = true;
        while let Some((v, k)) = stack.pop() {
            if let Some(&e) = s[v].get(k) {
                stack.push((v, k + 1));
                let t = edges[e].to;
                if !seen[t] {
                    seen[t] = true;
                    stack.push((t, 0));
                }
            } else {
                post.push(v);
            }
        }
        post.reverse();
        post
    };
    let mut rank = vec![usize::MAX; n];
    for (i, &v) in order.iter().enumerate() {
        rank[v] = i;
    }
    let mut preds = vec![Vec::new(); n];
    for e in &edges {
        if rank[e.from] != usize::MAX {
            preds[e.to].push(e.from);
        }
    }
    let mut idom = vec![usize::MAX; n];
    idom[start] = start;
    let mut changed = true;
    while changed {
        changed = false;
        for &v in order.iter().skip(1) {
            let mut new = usize::MAX;
            for &p in &preds[v] {
                if idom[p] == usize::MAX {
                    continue;
                }
                new = if new == usize::MAX {
                    p
                } else {
                    let (mut a, mut b) = (p, new);
                    while a != b {
                        while rank[a] > rank[b] {
                            a = idom[a];
                        }
                        while rank[b] > rank[a] {
                            b = idom[b];
                        }
                    }
                    a
                };
            }
            if new != idom[v] {
                idom[v] = new;
                changed = true;
            }
        }
    }
    let dominates = |a: usize, mut b: usize| loop {
        if a == b {
            return true;
        }
        if idom[b] == b || idom[b] == usize::MAX {
            return false;
        }
        b = idom[b];
    };
    // Natural loops, innermost first.
    let mut bodies: Vec<(usize, Vec<bool>)> = Vec::new();
    for e in &edges {
        if rank[e.from] == usize::MAX || !dominates(e.to, e.from) {
            continue;
        }
        let h = e.to;
        let i = match bodies.iter().position(|b| b.0 == h) {
            Some(i) => i,
            None => {
                let mut body = vec![false; n];
                body[h] = true;
                bodies.push((h, body));
                bodies.len() - 1
            }
        };
        let mut work = vec![e.from];
        while let Some(v) = work.pop() {
            if !bodies[i].1[v] {
                bodies[i].1[v] = true;
                work.extend(preds[v].iter().copied());
            }
        }
    }
    bodies.sort_by_key(|b| b.1.iter().filter(|&&x| x).count());
    let mut rep: Vec<usize> = (0..n).collect();
    for (h, body) in &bodies {
        let h = *h;
        let inside: Vec<bool> = (0..n).map(|v| body[v] && rep[v] == v).collect();
        // Longest and shortest from the header within the loop, back edges left out.
        let (dmin, dmax) = dag_paths(n, h, &edges, |e| {
            inside[e.from] && inside[e.to] && e.to != h
        });
        let mut iter_max: Option<Max> = None;
        let mut iter_min: Option<u32> = None;
        let mut exits = Vec::new();
        for e in &edges {
            if !inside[e.from] {
                continue;
            }
            let (Some(lo), Some(hi)) = (dmin[e.from], dmax[e.from]) else {
                continue;
            };
            if e.to == h {
                let round = hi.plus(e.max);
                iter_max = Some(iter_max.map_or(round, |m| m.most(round)));
                iter_min = Some(iter_min.map_or(lo + e.min, |m| m.min(lo + e.min)));
            } else if !inside[e.to] {
                exits.push((e.to, lo + e.min, hi.plus(e.max)));
            }
        }
        let (least, rounds) = match (loops.get(&h), iter_max) {
            (_, None) => (0, Max::Cycles(0)),
            (Some(&(lo, hi)), Some(m)) => (iter_min.unwrap_or(0) * lo, m.times(hi)),
            (None, Some(_)) => (0, Max::Unbounded(Why::Loop(addr(h)))),
        };
        edges.retain(|e| !inside[e.from] && !(inside[e.to] && e.to != h));
        edges.extend(exits.into_iter().map(|(to, min, max)| Edge {
            from: h,
            to,
            min: least + min,
            max: rounds.plus(max),
        }));
        for v in 0..n {
            if inside[v] {
                rep[v] = h;
            }
        }
    }
    for &(v, why) in stuck {
        // Reaching a node the analysis cannot see past leaves no upper bound.
        let v = rep[v];
        edges.push(Edge {
            from: v,
            to: v,
            min: 0,
            max: Max::Unbounded(why),
        });
    }
    let (dmin, dmax) = dag_paths(n, start, &edges, |e| e.from != e.to);
    let mut max = dmax[exit].unwrap_or(Max::Cycles(0));
    for &(v, why) in stuck {
        if dmax[rep[v]].is_some() {
            max = max.most(Max::Unbounded(why));
        }
    }
    Cost {
        min: dmin[exit],
        max,
    }
}

/// Shortest and longest paths from `start` over the edges `keep` allows, which must form a
/// DAG from there.
fn dag_paths(
    n: usize,
    start: usize,
    edges: &[Edge],
    keep: impl Fn(&Edge) -> bool,
) -> (Vec<Option<u32>>, Vec<Option<Max>>) {
    let mut out = vec![Vec::new(); n];
    for (k, e) in edges.iter().enumerate() {
        if keep(e) {
            out[e.from].push(k);
        }
    }
    let mut post = Vec::new();
    let mut seen = vec![false; n];
    let mut stack = vec![(start, 0)];
    seen[start] = true;
    while let Some((v, k)) = stack.pop() {
        if let Some(&e) = out[v].get(k) {
            stack.push((v, k + 1));
            let t = edges[e].to;
            if !seen[t] {
                seen[t] = true;
                stack.push((t, 0));
            }
        } else {
            post.push(v);
        }
    }
    let mut dmin: Vec<Option<u32>> = vec![None; n];
    let mut dmax: Vec<Option<Max>> = vec![None; n];
    dmin[start] = Some(0);
    dmax[start] = Some(Max::Cycles(0));
    for &v in post.iter().rev() {
        let (Some(lo), Some(hi)) = (dmin[v], dmax[v]) else {
            continue;
        };
        for &k in &out[v] {
            let e = &edges[k];
            let (l, h) = (lo + e.min, hi.plus(e.max));
            dmin[e.to] = Some(dmin[e.to].map_or(l, |x| x.min(l)));
            dmax[e.to] = Some(dmax[e.to].map_or(h, |x| x.most(h)));
        }
    }
    (dmin, dmax)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::emu::Gameboy;

    /// Runs one instruction at 0x0150 with the flags set to `f`, and returns how many machine
    /// cycles it took and where it went.
    fn run(code: &[u8], f: u8) -> (u32, u16) {
        let mut rom = vec![0; 0x8000];
        rom[0x150..0x150 + code.len()].copy_from_slice(code);
        let mut gb = Gameboy::new(rom).unwrap();
        gb.cpu.pc = 0x150;
        gb.cpu.f = f;
        gb.cpu.sp = 0xDFF0;
        gb.cpu.h = 0xC0;
        gb.cpu.l = 0x00;
        let before = gb.bus.cycles;
        gb.step();
        ((gb.bus.cycles - before) as u32 / 4, gb.cpu.pc)
    }

    fn compile(src: &str, opt: crate::codegen::OptLevel) -> crate::codegen::Rom {
        compile_banked(src, opt, false)
    }

    /// With `spread`, each function in a bank of its own.
    fn compile_banked(
        src: &str,
        opt: crate::codegen::OptLevel,
        spread: bool,
    ) -> crate::codegen::Rom {
        let (files, diags) = crate::load::load_mem(&[("main.spk", src)]);
        assert!(diags.is_empty(), "{diags:?}");
        let (program, diags) = crate::sema::check(&files);
        assert!(diags.is_empty(), "{diags:?}");
        let module = crate::build::build(&files, &program);
        let opts = crate::codegen::Options {
            opt,
            spread: spread.then_some(1),
            ..Default::default()
        };
        crate::codegen::compile(&module, &opts).unwrap()
    }

    /// The cycles of every call to the function at `entry` while the program runs to its end.
    fn measure(rom: &crate::codegen::Rom, entry: Far) -> Vec<u32> {
        let mut gb = Gameboy::new(rom.bytes.clone()).unwrap();
        let mut calls = Vec::new();
        for _ in 0..2_000_000 {
            if gb.idle() {
                return calls;
            }
            gb.step();
            if gb.far(gb.cpu.pc) == entry {
                let sp = gb.cpu.sp;
                let back = u16::from_le_bytes([gb.bus.peek(sp), gb.bus.peek(sp + 1)]);
                let start = gb.bus.cycles;
                while !(gb.cpu.pc == back && gb.cpu.sp == sp + 2) {
                    gb.step();
                }
                calls.push(((gb.bus.cycles - start) / 4) as u32);
            }
        }
        panic!("the program did not finish");
    }

    fn check(src: &str, name: &str) -> Vec<(Cost, Vec<u32>)> {
        check_banked(src, name, false)
    }

    fn check_banked(src: &str, name: &str, spread: bool) -> Vec<(Cost, Vec<u32>)> {
        let mut out = Vec::new();
        for opt in crate::codegen::OptLevel::ALL {
            let rom = compile_banked(src, opt, spread);
            let Some(&(at, _)) = rom.debug.symbols.iter().find(|s| s.1 == name) else {
                continue;
            };
            let f = rom
                .debug
                .code
                .iter()
                .find_map(|(r, c)| match c {
                    Code::Function(f) if r.start == at => Some(*f),
                    _ => None,
                })
                .unwrap();
            let cost = Timing::new(&rom).function(f).unwrap();
            let seen = measure(&rom, at);
            assert!(!seen.is_empty(), "{opt:?}: `{name}` never ran");
            for &c in &seen {
                assert!(
                    cost.min.is_some_and(|m| m <= c),
                    "{opt:?}: {c} under {cost:?}"
                );
                if let Max::Cycles(m) = cost.max {
                    assert!(c <= m, "{opt:?}: {c} over {cost:?}");
                }
            }
            out.push((cost, seen));
        }
        out
    }

    #[test]
    fn straight_code_is_exact() {
        let src = "u8 g; u8 a[40]; u8 b[40];
            noinline u8 f(u8 x) { g = x + 3; b = a; a = {}; return g ^ 5; }
            void main() { for (u8 i = 0; i < 3; i++) { g = f(i); } }";
        for (cost, seen) in check(src, "f") {
            assert_eq!(cost.min, Some(seen[0]));
            assert_eq!(cost.max, Max::Cycles(seen[0]));
        }
    }

    #[test]
    fn counted_loops_and_runtime_calls_stay_within_bounds() {
        let src = "u16 g; i16 h; u8 t[16];
            noinline void f(u8 n, u16 m, i16 d) {
                for (u8 i = 0; i < n; i++) {
                    if (i < 16) { t[i] = i * 3; }
                    g += m * (u16)i;
                }
                h = d / (i16)(n + 1);
                g = g << (n & 7);
                h = h >> n;
                u8 copy[16] = t;
                g += (u16)copy[n & 15];
            }
            void main() {
                f(0, 0, 0);
                f(1, 7, -9);
                f(9, 0xFFFF, -32768);
                f(40, 300, 1000);
            }";
        for (cost, seen) in check(src, "f") {
            assert!(matches!(cost.max, Max::Cycles(_)), "{cost:?}");
            assert!(seen.len() == 4);
        }
    }

    #[test]
    fn uncounted_loops_and_waits_have_no_bound() {
        let src = "u8 g; noinline void f(u8 x) { while (x != 0) { x = x / 2; g++; } }
            void main() { f(200); f(0); }";
        for (cost, _) in check(src, "f") {
            assert!(matches!(cost.max, Max::Unbounded(Why::Loop(_))), "{cost:?}");
        }
        let src = "u8 g; noinline void f() { halt(); g++; }
            interrupt(vblank) void tick() { g++; }
            void main() { IE_REG = 1; enable_interrupts(); f(); }
            u8 IE_REG at(0xFFFF);";
        let rom = compile(src, crate::codegen::OptLevel::O0);
        let mut t = Timing::new(&rom);
        let f = (0..4)
            .find(|&f| {
                t.function(f).is_some()
                    && rom.debug.code.iter().any(|(r, c)| {
                        *c == Code::Function(f)
                            && rom
                                .debug
                                .symbols
                                .iter()
                                .any(|s| s.0 == r.start && s.1 == "f")
                    })
            })
            .unwrap();
        assert!(matches!(
            t.function(f).unwrap().max,
            Max::Unbounded(Why::Wait(_))
        ));
        let tick = (0..4).find(|&f| t.handler(f).is_some()).unwrap();
        let inner = t.function(tick).unwrap();
        let outer = t.handler(tick).unwrap();
        assert!(outer.min.unwrap() > inner.min.unwrap() + DISPATCH);
    }

    /// Calls through trampolines, to functions in other banks and to bank 0 with a bank mapped
    /// for their data, cost what the emulator says.
    #[test]
    fn calls_between_banks_stay_within_bounds() {
        let src = "const u8 T[8] = {1, 2, 3, 4, 5, 6, 7, 8};
            u8 g;
            noinline u8 add(u8 a, u8 b) { return a + b; }
            noinline u8 sum(const u8 s[]) {
                u8 t = 0;
                for (u8 i = 0; i < 8; i++) { t = add(t, s[i]); }
                return t;
            }
            noinline void f(u8 x) { g = sum(T) + add(x, 1); }
            void main() { f(1); f(2); }";
        for (cost, seen) in check_banked(src, "f", true) {
            assert!(matches!(cost.max, Max::Cycles(_)), "{cost:?}");
            assert_eq!(seen.len(), 2);
        }
        // Straight code through a trampoline is exact.
        let src = "u8 g;
            noinline u8 add(u8 a, u8 b) { return a + b; }
            noinline void h() { g = add(1, 2); }
            void main() { h(); }";
        for (cost, seen) in check_banked(src, "h", true) {
            assert_eq!(cost.min, Some(seen[0]));
            assert_eq!(cost.max, Max::Cycles(seen[0]));
        }
    }

    #[test]
    fn endless_functions_never_return() {
        let src = "u8 g; noinline void f() { while (true) { g++; } } void main() { f(); }";
        let rom = compile(src, crate::codegen::OptLevel::O1);
        let mut t = Timing::new(&rom);
        let costs: Vec<Cost> = (0..2).filter_map(|f| t.function(f)).collect();
        assert!(costs.iter().all(|c| c.min.is_none()), "{costs:?}");
    }

    #[test]
    fn decode_matches_the_emulator() {
        for op in 0..=255u8 {
            for cb in 0..=if op == 0xCB { 255 } else { 0 } {
                let code = [op, if op == 0xCB { cb } else { 0x10 }, 0x02];
                let inst = decode(0x150, |a| *code.get(usize::from(a - 0x150)).unwrap_or(&0));
                if matches!(inst.flow, Flow::Wait | Flow::Illegal) {
                    continue;
                }
                // Flags all clear, then all set: every condition goes both ways.
                for f in [0x00, 0xF0] {
                    let (cycles, pc) = run(&code, f);
                    let went = pc != 0x150 + inst.len;
                    let expect = if went { inst.taken } else { inst.cycles };
                    assert_eq!(cycles, expect, "opcode {op:02X} {cb:02X} flags {f:02X}");
                    match inst.flow {
                        Flow::Jump { target, .. } | Flow::Call { target, .. } if went => {
                            assert_eq!(pc, target, "opcode {op:02X}");
                        }
                        Flow::Next => assert!(!went, "opcode {op:02X}"),
                        _ => {}
                    }
                }
            }
        }
    }
}
