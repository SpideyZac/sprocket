//! IR optimizations for `-O1`: constant propagation and folding (along feasible edges only),
//! algebraic simplification, branch folding, dead code elimination, and control-flow cleanup.
//! None of them changes what a program does: results, memory, and hardware accesses in order.
//! Folding evaluates with the interpreter's own functions, so it cannot disagree with it.
//!
//! An interrupt handler can change any global between two instructions, so no pass may keep a
//! loaded value across a loop's back edge or a `halt` in place of loading it again.

use crate::interp;
use crate::ir::*;

/// How hard to optimize, and for what.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum OptLevel {
    /// None: every register its own bytes in memory.
    #[default]
    O0,
    /// IR folding and dead code removal, register allocation, and peephole rewrites.
    O1,
    /// The full pipeline, for speed.
    O2,
    /// The full pipeline, preferring smaller code where size and speed conflict.
    Os,
    /// Smallest code, accepting slower code.
    Oz,
    /// Fastest code, spending ROM and RAM on it.
    Ocycles,
}

impl OptLevel {
    pub const ALL: [OptLevel; 6] = [
        OptLevel::O0,
        OptLevel::O1,
        OptLevel::O2,
        OptLevel::Os,
        OptLevel::Oz,
        OptLevel::Ocycles,
    ];

    /// The command-line flag, such as `-O2`.
    pub fn flag(self) -> &'static str {
        match self {
            OptLevel::O0 => "-O0",
            OptLevel::O1 => "-O1",
            OptLevel::O2 => "-O2",
            OptLevel::Os => "-Os",
            OptLevel::Oz => "-Oz",
            OptLevel::Ocycles => "-Ocycles",
        }
    }

    pub fn from_flag(flag: &str) -> Option<OptLevel> {
        OptLevel::ALL.into_iter().find(|l| l.flag() == flag)
    }
}

/// What the optimizer favors in one function.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Aim {
    Size,
    Speed,
}

impl OptLevel {
    /// Whether this level runs the whole pipeline: inlining, ranges, and loops.
    pub fn full(self) -> bool {
        !matches!(self, OptLevel::O0 | OptLevel::O1)
    }

    /// What to favor in a function with these hints: `optimize(...)` first, then `hot` or `cold`,
    /// then the level.
    pub fn aim(self, hints: FnHints) -> Aim {
        match (hints.goal, hints.heat) {
            (Some(Goal::Size), _) | (None, Heat::Cold) => Aim::Size,
            (Some(Goal::Speed), _) | (None, Heat::Hot) => Aim::Speed,
            (None, Heat::Normal) => match self {
                OptLevel::Os | OptLevel::Oz => Aim::Size,
                _ => Aim::Speed,
            },
        }
    }
}

/// What the optimizer did, and what it chose not to do and why, by function or global.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Report {
    pub notes: Vec<Note>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Note {
    /// The function or global the note is about.
    pub func: String,
    pub text: String,
}

impl Report {
    pub fn note(&mut self, func: &str, text: impl Into<String>) {
        self.notes.push(Note {
            func: func.to_string(),
            text: text.into(),
        });
    }
}

impl std::fmt::Display for Report {
    /// Notes grouped by function in order of appearance; repeats are counted.
    fn fmt(&self, out: &mut std::fmt::Formatter) -> std::fmt::Result {
        let mut funcs: Vec<&str> = Vec::new();
        for n in &self.notes {
            if !funcs.contains(&n.func.as_str()) {
                funcs.push(&n.func);
            }
        }
        for func in funcs {
            writeln!(out, "{func}:")?;
            let mut texts: Vec<(&str, usize)> = Vec::new();
            for n in self.notes.iter().filter(|n| n.func == func) {
                match texts.iter_mut().find(|(t, _)| *t == n.text) {
                    Some((_, count)) => *count += 1,
                    None => texts.push((&n.text, 1)),
                }
            }
            for (text, count) in texts {
                match count {
                    1 => writeln!(out, "  {text}")?,
                    n => writeln!(out, "  {text} ({n} times)")?,
                }
            }
        }
        Ok(())
    }
}

/// `--opt-bisect=N`: numbers every optimization step (a pass on one function, one inlined
/// call, the layout of one function's blocks, and so on) and lets only the first `N` run, so a
/// wrong or surprising result can be traced to a single step. Without a limit every step runs.
#[derive(Debug, Default)]
pub struct Bisect {
    limit: Option<u32>,
    seen: std::cell::Cell<u32>,
    log: std::cell::RefCell<Vec<String>>,
}

impl Bisect {
    pub fn new(limit: Option<u32>) -> Bisect {
        Bisect {
            limit,
            ..Bisect::default()
        }
    }

    /// Whether the next step, described by `step`, may run.
    pub fn allow(&self, step: impl FnOnce() -> String) -> bool {
        let n = self.seen.get() + 1;
        self.seen.set(n);
        let Some(limit) = self.limit else {
            return true;
        };
        let run = n <= limit;
        let verb = if run { "ran" } else { "skipped" };
        self.log
            .borrow_mut()
            .push(format!("{verb} step {n}: {}", step()));
        run
    }

    /// Each step and whether it ran, when there is a limit.
    pub fn log(&self) -> Vec<String> {
        self.log.borrow().clone()
    }
}

/// Optimizes the module for `level`, which must be above `-O0`.
pub fn optimize(m: &mut Module, level: OptLevel) -> Report {
    optimize_with(m, level, None, &Bisect::default())
}

/// Optimizes the module for `level`, guided by profile `counts` and limited by `bisect`.
pub fn optimize_with(
    m: &mut Module,
    level: OptLevel,
    counts: Option<&crate::freq::Counts>,
    bisect: &Bisect,
) -> Report {
    let mut report = Report::default();
    for f in &mut m.fns {
        f.vars.clear();
    }
    local(m, bisect);
    if level.full() {
        if let Some(c) = counts {
            for (f, text) in crate::freq::mark_heat(m, c) {
                report.note(&f, text);
            }
        }
        crate::inline::run(m, level, counts, bisect, &mut report);
        for f in &mut m.fns {
            if !bisect.allow(|| format!("multiplications by constants in `{}`", f.name)) {
                continue;
            }
            let n = expand_multiplies(f, level.aim(f.hints));
            if n > 0 {
                report.note(
                    &f.name,
                    format!("turned {n} multiplications by constants into shifts and adds"),
                );
            }
        }
        local(m, bisect);
        for f in &mut m.fns {
            if bisect.allow(|| format!("value ranges in `{}`", f.name))
                && crate::range::run(f, &mut report, false)
            {
                while fold(f) | simplify_cfg(f) | remove_dead(f) {}
            }
            if bisect.allow(|| format!("narrowing in `{}`", f.name))
                && crate::narrow::run(f, &mut report)
            {
                while fold(f) | simplify_cfg(f) | remove_dead(f) {}
            }
            if bisect.allow(|| format!("loops in `{}`", f.name))
                && crate::loops::run(f, level, &mut report)
            {
                local_one(f);
            }
            if bisect.allow(|| format!("value ranges after loops in `{}`", f.name))
                && crate::range::run(f, &mut report, true)
            {
                while fold(f) | simplify_cfg(f) | remove_dead(f) {}
            }
        }
    }
    report
}

/// Replaces loads of constant data at fixed addresses with the values. That data is in ROM and
/// never changes. Returns whether anything changed.
fn constant_loads(globals: &[Global], f: &mut Function) -> bool {
    let mut changed = false;
    for inst in f.blocks.iter_mut().flat_map(|b| &mut b.insts) {
        let Inst::Load {
            dst,
            addr:
                Addr {
                    base: Base::Global(g),
                    offset,
                },
            volatile: false,
        } = *inst
        else {
            continue;
        };
        let global = &globals[g.0];
        let Some(data) = global.init.as_ref().filter(|_| global.readonly) else {
            continue;
        };
        let n = f.vregs[dst.0 as usize].bytes();
        let end = offset.checked_add(n).filter(|&e| e <= global.size);
        let patched = data
            .relocs
            .iter()
            .any(|&(at, _, _)| at < offset.wrapping_add(n) && offset < at + 2);
        if let (Some(_), false) = (end, patched) {
            let at = usize::from(offset);
            let lo = u16::from(data.bytes[at]);
            let hi = if n == 2 {
                u16::from(data.bytes[at + 1])
            } else {
                0
            };
            *inst = Inst::Copy {
                dst,
                src: Operand::Imm(lo | hi << 8),
            };
            changed = true;
        }
    }
    changed
}

/// Multiplications by a constant as shifts and adds, when that is cheaper by the function's aim.
/// Returns how many changed.
fn expand_multiplies(f: &mut Function, aim: Aim) -> usize {
    let mut count = 0;
    for b in 0..f.blocks.len() {
        let insts = std::mem::take(&mut f.blocks[b].insts);
        let mut out = Vec::with_capacity(insts.len());
        for inst in insts {
            let Inst::Binary {
                op: BinOp::Mul,
                dst,
                a,
                b: rhs,
            } = inst
            else {
                out.push(inst);
                continue;
            };
            let (x, k) = match (a, rhs) {
                (Operand::Reg(_), Operand::Imm(k)) => (a, k),
                (Operand::Imm(k), Operand::Reg(_)) => (rhs, k),
                _ => {
                    out.push(inst);
                    continue;
                }
            };
            let w = f.vregs[dst.0 as usize];
            let seq = shifts_and_adds(f, dst, x, k & w.mask());
            let old: crate::cost::Cost = crate::cost::inst(f, &inst);
            let new: crate::cost::Cost = seq.iter().map(|i| crate::cost::inst(f, i)).sum();
            let better = match aim {
                Aim::Speed => new.cycles < old.cycles,
                Aim::Size => new.bytes <= old.bytes,
            };
            if better && !seq.is_empty() {
                out.extend(seq);
                count += 1;
            } else {
                // The temporaries the sequence made go unused.
                out.push(inst);
            }
        }
        f.blocks[b].insts = out;
    }
    count
}
/// `dst = x * k` as shifts and adds, Horner style from the top bit of `k` down; empty when `k`
/// has fewer than two bits set, which other rewrites handle.
fn shifts_and_adds(f: &mut Function, dst: VReg, x: Operand, k: u16) -> Vec<Inst> {
    if k.count_ones() < 2 {
        return Vec::new();
    }
    let w = f.vregs[dst.0 as usize];
    let mut temp = || {
        f.vregs.push(w);
        VReg(f.vregs.len() as u32 - 1)
    };
    let mut out = Vec::new();
    let mut cur = x;
    let mut shift = 0;
    let top = 15 - k.leading_zeros();
    for bit in (0..top).rev() {
        shift += 1;
        if k & (1 << bit) != 0 {
            let t = temp();
            out.push(Inst::Binary {
                op: BinOp::Shl,
                dst: t,
                a: cur,
                b: Operand::Imm(shift),
            });
            let sum = temp();
            out.push(Inst::Binary {
                op: BinOp::Add,
                dst: sum,
                a: Operand::Reg(t),
                b: x,
            });
            cur = Operand::Reg(sum);
            shift = 0;
        }
    }
    if shift > 0 {
        let t = temp();
        out.push(Inst::Binary {
            op: BinOp::Shl,
            dst: t,
            a: cur,
            b: Operand::Imm(shift),
        });
    }
    if let Some(Inst::Binary { dst: last, .. }) = out.last_mut() {
        *last = dst;
    }
    out
}

/// The `-O1` passes on one function, until nothing changes.
pub(crate) fn local_one(f: &mut Function) {
    while fold(f) | simplify_cfg(f) | remove_dead(f) {}
}

/// The `-O1` passes, on each function until nothing changes.
fn local(m: &mut Module, bisect: &Bisect) {
    for f in &mut m.fns {
        if !bisect.allow(|| format!("folding and dead code in `{}`", f.name)) {
            continue;
        }
        constant_loads(&m.globals, f);
        while fold(f) | simplify_cfg(f) | remove_dead(f) {}
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Val {
    /// Not yet written on any path seen so far.
    Undef,
    Const(u16),
    Any,
}

impl Val {
    fn meet(self, other: Val) -> Val {
        match (self, other) {
            (Val::Undef, v) | (v, Val::Undef) => v,
            (Val::Const(a), Val::Const(b)) if a == b => Val::Const(a),
            _ => Val::Any,
        }
    }
}

type State = Vec<Val>;

fn value(state: &State, o: Operand) -> Val {
    match o {
        Operand::Imm(v) => Val::Const(v),
        Operand::Reg(r) => state[r.0 as usize],
    }
}

/// What an instruction computes, when that is known without running it.
enum Simple {
    Const(u16),
    /// The same value as this operand.
    Same(Operand),
}

fn imm(o: Operand) -> Option<u16> {
    match o {
        Operand::Imm(v) => Some(v),
        Operand::Reg(_) => None,
    }
}

/// Folds an instruction whose known operands have been replaced by immediates.
fn simplify(f: &Function, inst: &Inst) -> Option<Simple> {
    let width = |r: VReg| f.vregs[r.0 as usize];
    match *inst {
        Inst::Copy { src, .. } => Some(match src {
            Operand::Imm(v) => Simple::Const(v),
            o => Simple::Same(o),
        }),
        Inst::Unary { op, dst, src } => {
            Some(Simple::Const(interp::unary(op, width(dst), imm(src)?)))
        }
        Inst::Conv { op, src, .. } => Some(Simple::Const(interp::conv(op, imm(src)?))),
        Inst::Cmp {
            op, width, a, b, ..
        } => {
            if let (Some(x), Some(y)) = (imm(a), imm(b)) {
                return Some(Simple::Const(interp::cmp(op, width, x, y)));
            }
            let always = match op {
                CmpOp::Eq | CmpOp::LeU | CmpOp::LeS if a == b => true,
                CmpOp::Ne | CmpOp::LtU | CmpOp::LtS if a == b => false,
                CmpOp::LtU if b == Operand::Imm(0) => false,
                CmpOp::LeU if a == Operand::Imm(0) => true,
                _ => return None,
            };
            Some(Simple::Const(u16::from(always)))
        }
        Inst::Binary { op, dst, a, b } => {
            let w = width(dst);
            let bw = match b {
                Operand::Reg(r) => width(r),
                Operand::Imm(_) => Width::W16,
            };
            if let (Some(x), Some(y)) = (imm(a), imm(b)) {
                return Some(Simple::Const(interp::binary(op, w, x, y, bw)));
            }
            let zero = Operand::Imm(0);
            let one = Operand::Imm(1);
            let ones = Operand::Imm(w.mask());
            use BinOp::*;
            Some(match op {
                Add | Sub | Or | Xor | Shl | ShrU | ShrS if b == zero => Simple::Same(a),
                Add | Or | Xor if a == zero => Simple::Same(b),
                Sub | Xor if a == b => Simple::Const(0),
                And | Or if a == b => Simple::Same(a),
                And if b == ones => Simple::Same(a),
                And if a == ones => Simple::Same(b),
                Or if b == ones || a == ones => Simple::Const(w.mask()),
                And | Mul if a == zero || b == zero => Simple::Const(0),
                Shl | ShrU | ShrS | RemU | RemS if a == zero => Simple::Const(0),
                Mul | DivU | DivS if b == one => Simple::Same(a),
                Mul if a == one => Simple::Same(b),
                RemU | RemS if b == one => Simple::Const(0),
                _ => return None,
            })
        }
        _ => None,
    }
}

/// Multiplying, dividing, or taking the remainder by a power of two, as a shift or mask.
fn strength(inst: &Inst) -> Option<Inst> {
    let Inst::Binary { op, dst, a, b } = *inst else {
        return None;
    };
    let log = |o: Operand| match o {
        Operand::Imm(v) if v.is_power_of_two() => Some(v.trailing_zeros() as u16),
        _ => None,
    };
    let (op, a, b) = match (op, log(a), log(b)) {
        (BinOp::Mul, _, Some(k)) => (BinOp::Shl, a, Operand::Imm(k)),
        (BinOp::Mul, Some(k), _) => (BinOp::Shl, b, Operand::Imm(k)),
        (BinOp::DivU, _, Some(k)) => (BinOp::ShrU, a, Operand::Imm(k)),
        (BinOp::RemU, _, Some(_)) => {
            let Operand::Imm(v) = b else { return None };
            (BinOp::And, a, Operand::Imm(v - 1))
        }
        _ => return None,
    };
    Some(Inst::Binary { op, dst, a, b })
}

/// The value an instruction gives its destination.
fn transfer(f: &Function, inst: &Inst, state: &mut State) {
    let Some(d) = inst.def() else { return };
    let mut resolved = inst.clone();
    let mut undef = false;
    for o in resolved.operands_mut() {
        match value(state, *o) {
            Val::Const(c) => *o = Operand::Imm(c),
            Val::Undef => undef = true,
            Val::Any => {}
        }
    }
    let v = match simplify(f, &resolved) {
        Some(Simple::Const(c)) => Val::Const(c),
        Some(Simple::Same(o)) => value(state, o),
        None if undef && !matches!(inst, Inst::Call { .. }) => Val::Undef,
        None => Val::Any,
    };
    state[d.0 as usize] = v;
}

/// The successors a terminator can reach, given what is known.
fn feasible(term: &Term, state: &State) -> Vec<BlockId> {
    match term {
        Term::Branch { cond, then, els } => match value(state, *cond) {
            Val::Const(0) => vec![*els],
            Val::Const(_) => vec![*then],
            Val::Undef => Vec::new(),
            Val::Any => vec![*then, *els],
        },
        Term::Switch {
            value: v,
            cases,
            default,
            ..
        } => match value(state, *v) {
            Val::Const(c) => vec![
                cases
                    .iter()
                    .find(|(k, _)| *k == c)
                    .map_or(*default, |x| x.1),
            ],
            Val::Undef => Vec::new(),
            Val::Any => term.succs(),
        },
        _ => term.succs(),
    }
}

/// Propagates constants and folds what they decide. Returns whether anything changed.
fn fold(f: &mut Function) -> bool {
    let n = f.blocks.len();
    let mut entry: State = vec![Val::Undef; f.vregs.len()];
    for p in &f.params {
        if let Param::Reg(r) = p {
            entry[r.0 as usize] = Val::Any;
        }
    }
    let mut ins: Vec<Option<State>> = vec![None; n];
    ins[0] = Some(entry);
    let mut work = vec![0usize];
    while let Some(b) = work.pop() {
        let mut state = ins[b].clone().expect("queued blocks have a state");
        for inst in &f.blocks[b].insts {
            transfer(f, inst, &mut state);
        }
        for s in feasible(&f.blocks[b].term, &state) {
            let s = s.0 as usize;
            let merged = match &ins[s] {
                None => state.clone(),
                Some(old) => old.iter().zip(&state).map(|(a, b)| a.meet(*b)).collect(),
            };
            if ins[s].as_ref() != Some(&merged) {
                ins[s] = Some(merged);
                if !work.contains(&s) {
                    work.push(s);
                }
            }
        }
    }
    let mut changed = false;
    for (b, input) in ins.into_iter().enumerate() {
        // Blocks never reached keep their code; `simplify_cfg` removes them.
        let Some(mut state) = input else { continue };
        let mut insts = std::mem::take(&mut f.blocks[b].insts);
        for inst in &mut insts {
            let before = inst.clone();
            for o in inst.operands_mut() {
                if let Val::Const(c) = value(&state, *o) {
                    *o = Operand::Imm(c);
                }
            }
            if let Some(d) = inst.def()
                && !matches!(inst, Inst::Call { .. } | Inst::Copy { .. })
                && let Some(s) = simplify(f, inst)
            {
                let src = match s {
                    Simple::Const(c) => Operand::Imm(c),
                    Simple::Same(o) => o,
                };
                *inst = Inst::Copy { dst: d, src };
            } else if let Some(cheaper) = strength(inst) {
                *inst = cheaper;
            }
            changed |= *inst != before;
            transfer(f, inst, &mut state);
        }
        f.blocks[b].insts = insts;
        let term = &mut f.blocks[b].term;
        if let Some(o) = term.operand_mut()
            && let Val::Const(c) = value(&state, *o)
            && *o != Operand::Imm(c)
        {
            *o = Operand::Imm(c);
            changed = true;
        }
        if matches!(term, Term::Branch { .. } | Term::Switch { .. }) {
            let reach = feasible(term, &state);
            if let [only] = reach[..] {
                *term = Term::Jump(only);
                changed = true;
            }
        }
    }
    changed
}

/// Threads jumps through empty blocks, merges straight-line blocks, and drops unreachable ones.
fn simplify_cfg(f: &mut Function) -> bool {
    let mut changed = false;
    for b in 0..f.blocks.len() {
        let term = &mut f.blocks[b].term;
        if let Term::Branch { then, els, .. } = *term
            && then == els
        {
            *term = Term::Jump(then);
            changed = true;
        }
    }
    let n = f.blocks.len();
    let forward: Vec<Option<BlockId>> = (0..n)
        .map(|b| {
            let mut t = BlockId(b as u32);
            let mut seen = vec![false; n];
            loop {
                seen[t.0 as usize] = true;
                let block = &f.blocks[t.0 as usize];
                match block.term {
                    // An endless loop of empty blocks stays as it is.
                    Term::Jump(next) if block.is_empty() && seen[next.0 as usize] => {
                        return None;
                    }
                    Term::Jump(next) if block.is_empty() => t = next,
                    _ => break,
                }
            }
            (t.0 as usize != b).then_some(t)
        })
        .collect();
    for b in 0..n {
        for t in f.blocks[b].term.succs_mut() {
            if let Some(to) = forward[t.0 as usize] {
                *t = to;
                changed = true;
            }
        }
        // A jump to an empty block that only returns or traps becomes that return or trap.
        if let Term::Jump(t) = f.blocks[b].term {
            let target = &f.blocks[t.0 as usize];
            if target.is_empty() && matches!(target.term, Term::Return(_) | Term::Trap(_)) {
                f.blocks[b].term = target.term.clone();
                changed = true;
            }
        }
    }
    let preds = f.preds();
    // A block whose only predecessor jumps to it joins that predecessor. `preds` goes stale as
    // blocks merge, so a merged block is left as an unreachable stub and checked by its term.
    for b in 0..n {
        let Term::Jump(s) = f.blocks[b].term else {
            continue;
        };
        let s = s.0 as usize;
        if s == b || s == 0 || preds[s] != [b] {
            continue;
        }
        let stub = Block {
            insts: Vec::new(),
            term: Term::Return(None),
        };
        let next = std::mem::replace(&mut f.blocks[s], stub);
        f.blocks[b].insts.extend(next.insts);
        f.blocks[b].term = next.term;
        changed = true;
    }
    changed | remove_unreachable(f)
}

/// Drops blocks the entry cannot reach, keeping the others in order.
fn remove_unreachable(f: &mut Function) -> bool {
    let n = f.blocks.len();
    let mut seen = vec![false; n];
    seen[0] = true;
    let mut work = vec![0usize];
    while let Some(b) = work.pop() {
        for s in f.blocks[b].term.succs() {
            let s = s.0 as usize;
            if !seen[s] {
                seen[s] = true;
                work.push(s);
            }
        }
    }
    if seen.iter().all(|&s| s) {
        return false;
    }
    let mut index = vec![0u32; n];
    let mut next = 0;
    for b in 0..n {
        index[b] = next;
        next += u32::from(seen[b]);
    }
    let blocks = std::mem::take(&mut f.blocks);
    f.blocks = blocks
        .into_iter()
        .zip(&seen)
        .filter(|(_, s)| **s)
        .map(|(mut block, _)| {
            for t in block.term.succs_mut() {
                *t = BlockId(index[t.0 as usize]);
            }
            block
        })
        .collect();
    true
}

/// Removes instructions whose only effect is a register nobody reads.
fn remove_dead(f: &mut Function) -> bool {
    let live_out = f.live_out();
    let mut changed = false;
    for (block, out) in f.blocks.iter_mut().zip(live_out) {
        let mut live = out;
        step_back_term(&block.term, &mut live);
        let mut keep = vec![true; block.insts.len()];
        for (i, inst) in block.insts.iter_mut().enumerate().rev() {
            if let Inst::Call { dst, .. } = inst
                && let Some(Dest::Reg(r)) = dst
                && !live.contains(*r)
            {
                *dst = None;
                changed = true;
            }
            let dead = match inst.def() {
                Some(d) => !inst.has_effect() && !live.contains(d),
                None => false,
            };
            let self_copy = matches!(inst, Inst::Copy { dst, src } if *src == Operand::Reg(*dst));
            if dead || self_copy {
                keep[i] = false;
                changed = true;
                continue;
            }
            step_back(inst, &mut live);
        }
        let mut k = keep.into_iter();
        block
            .insts
            .retain(|_| k.next().expect("one flag per instruction"));
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build::build;
    use crate::interp::{Interp, Trace};
    use crate::load::load_mem;

    fn compile(src: &str) -> Module {
        let (files, diags) = load_mem(&[("main.spk", src)]);
        assert!(diags.is_empty(), "{diags:?}");
        let (program, diags) = crate::sema::check(&files);
        assert!(diags.is_empty(), "{diags:?}");
        build(&files, &program)
    }

    /// Runs `main` with `args` before and after optimizing; returns the optimized module.
    fn same(src: &str, args: &[&[u16]]) -> Module {
        let m = compile(src);
        let mut o = m.clone();
        optimize(&mut o, OptLevel::O1);
        o.verify().unwrap();
        let main = m.fn_named("main").unwrap();
        for a in args {
            let before = Interp::new(&m, Trace::default()).unwrap().call(main, a);
            let after = Interp::new(&o, Trace::default()).unwrap().call(main, a);
            assert_eq!(before, after, "args {a:?}\n{m}\n{o}");
        }
        o
    }

    fn insts(m: &Module, f: &str) -> usize {
        let f = &m.fns[m.fn_named(f).unwrap().0];
        let code = |b: &Block| {
            b.insts
                .iter()
                .filter(|i| !matches!(i, Inst::Pos(_)))
                .count()
        };
        f.blocks.iter().map(code).sum()
    }

    #[test]
    fn identities_keep_division_by_zero() {
        let src = "u8 main(u8 x) { u8 z = 0; return z / x + z % x + (x - x) + (x ^ x); }";
        same(src, &[&[0], &[3]]);
        same(
            "i8 main(i8 x) { i8 z = 0; return z / x + z % x + (z >> x); }",
            &[&[0], &[-3i8 as u8 as u16]],
        );
        same(
            "u16 main(u16 x) { return x * 1 + x / 1 + x % 1 + (x & 0xFFFF) + (x | 0); }",
            &[&[0], &[700]],
        );
    }

    #[test]
    fn constants_fold_through_branches_and_loops() {
        let src = "u16 main() {
            u16 s = 0;
            u8 k = 3;
            if (k > 2) { s = 10; } else { s = 20; }
            for (u8 i = 0; i < k; i++) { s += 1; }
            return s * 2;
        }";
        let o = same(src, &[&[]]);
        let main = &o.fns[o.fn_named("main").unwrap().0];
        assert!(
            !main.blocks.iter().any(|b| matches!(
                b.term,
                Term::Branch {
                    cond: Operand::Imm(_),
                    ..
                }
            )),
            "{o}"
        );
    }

    #[test]
    fn dead_code_goes_but_effects_stay() {
        let src = "u8 g;
            u8 HW at(0xFF40);
            u8 f() { g += 1; return g; }
            u8 main(u8 x) {
                u8 unused = x * 7 + 3;
                f();
                u8 r = HW;
                return x;
            }";
        let o = same(src, &[&[5]]);
        let main = &o.fns[o.fn_named("main").unwrap().0];
        let text = main.to_string();
        assert!(!text.contains("Mul"), "{o}");
        assert!(text.contains("call"), "{o}");
        assert!(text.contains("volatile"), "{o}");
        assert!(insts(&o, "main") <= 3, "{o}");
    }

    #[test]
    fn powers_of_two_become_shifts_and_masks() {
        let src =
            "u16 main(u16 x, u8 y) { return x * 8 + x / 16 + x % 32 + (u16)(y * 4) + 2 * x; }";
        let o = same(src, &[&[0, 0], &[1234, 77], &[65535, 255]]);
        let text = o.to_string();
        for op in ["Mul", "DivU", "RemU"] {
            assert!(!text.contains(op), "{o}");
        }
    }

    #[test]
    fn multiplications_by_constants_become_shifts_and_adds() {
        let consts = [
            3u16, 5, 6, 7, 10, 12, 40, 100, 255, 320, 1000, 0xFFFF, 0x8001,
        ];
        let mut src = String::from("u16 main(u8 a, u16 b) { u16 s = 0;");
        for k in consts {
            src += &format!("s ^= (u16)(a * {}) + b * {k} + {k} * b;", k & 0xFF);
        }
        src += "return s; }";
        let m = compile(&src);
        for level in [OptLevel::O2, OptLevel::Os, OptLevel::Ocycles] {
            let mut o = m.clone();
            let report = optimize(&mut o, level).to_string();
            o.verify().unwrap();
            let main = m.fn_named("main").unwrap();
            for args in [[0, 0], [1, 1], [7, 300], [255, 65535], [128, 32768]] {
                let before = Interp::new(&m, Trace::default()).unwrap().call(main, &args);
                let after = Interp::new(&o, Trace::default()).unwrap().call(main, &args);
                assert_eq!(
                    before, after,
                    "{level:?} {args:?}
{o}"
                );
            }
            assert!(report.contains("multiplications by constants"), "{report}");
        }
    }

    #[test]
    fn loads_of_constant_data_fold() {
        let src = "const u8 t[4] = {9, 8, 7, 6};
            const u16 w[2] = {1000, 2000};
            u8 g;
            const u8* p[1] = {&g};
            u16 main() { return t[2] + w[1] + (u16)(p[0] == &g); }";
        let o = same(src, &[&[]]);
        assert!(!o.to_string().contains("load"), "{o}");
    }

    #[test]
    fn empty_loops_stay() {
        let o = same("void main() { while (true) {} }", &[]);
        assert!(
            matches!(o.fns[0].blocks.last().unwrap().term, Term::Jump(_)),
            "{o}"
        );
    }
}
