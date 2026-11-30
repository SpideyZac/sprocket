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

/// What the optimizer did, and what it chose not to do and why, by function.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Report {
    pub notes: Vec<Note>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Note {
    /// The function the note is about.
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

/// Optimizes the module for `level`, which must be above `-O0`.
pub fn optimize(m: &mut Module, level: OptLevel) -> Report {
    let mut report = Report::default();
    local(m);
    if level.full() {
        crate::inline::run(m, level, &mut report);
        local(m);
        for f in &mut m.fns {
            if crate::range::run(f, &mut report, false) {
                while fold(f) | simplify_cfg(f) | remove_dead(f) {}
            }
            if crate::narrow::run(f, &mut report) {
                while fold(f) | simplify_cfg(f) | remove_dead(f) {}
            }
            if crate::loops::run(f, level, &mut report) {
                local_one(f);
            }
            if crate::range::run(f, &mut report, true) {
                while fold(f) | simplify_cfg(f) | remove_dead(f) {}
            }
        }
    }
    report
}

/// The `-O1` passes on one function, until nothing changes.
pub(crate) fn local_one(f: &mut Function) {
    while fold(f) | simplify_cfg(f) | remove_dead(f) {}
}

/// The `-O1` passes, on each function until nothing changes.
fn local(m: &mut Module) {
    for f in &mut m.fns {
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
                    Term::Jump(next) if block.insts.is_empty() && seen[next.0 as usize] => {
                        return None;
                    }
                    Term::Jump(next) if block.insts.is_empty() => t = next,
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
            if target.insts.is_empty() && matches!(target.term, Term::Return(_) | Term::Trap(_)) {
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
        f.blocks.iter().map(|b| b.insts.len()).sum()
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
    fn empty_loops_stay() {
        let o = same("void main() { while (true) {} }", &[]);
        assert!(
            matches!(o.fns[0].blocks.last().unwrap().term, Term::Jump(_)),
            "{o}"
        );
    }
}
