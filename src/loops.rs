//! Loop optimizations for `-O2` and above.
//!
//! - **Unrolling.** A loop whose counter runs a known, small number of times is peeled that many
//!   times: copies of the loop run in a row ahead of it. Peeling never changes what runs, only
//!   where; the counter is a constant in each copy, so folding then settles every test and the
//!   original loop, which no path reaches any more, goes away.
//! - **Hoisting.** A computation that gives the same value every time around (its operands are
//!   not written in the loop) moves before the loop. Only computations without effects move, and
//!   only from blocks every iteration runs, and only when the loop entry does not need the old
//!   value of the register. Loads never move: an interrupt handler can change memory.
//! - **Counting down.** A counter that only counts (`for (i = a; i < n; i++)` with `i` read
//!   nowhere else) becomes one counting the iterations left down to zero.
//! - **Rotation.** The test at the top of a loop is copied to the bottom, where the last block
//!   jumps back: each iteration then takes one branch instead of a jump and a branch. Together
//!   with counting down, the bottom becomes `dec` and `jr nz`.

use crate::cost;
use crate::ir::*;
use crate::opt::{Aim, OptLevel, Report};
use crate::range;

/// A natural loop: blocks that reach a back edge to the header without passing it.
struct Loop {
    header: usize,
    body: Vec<bool>,
    /// Blocks in the loop that jump back to the header.
    latches: Vec<usize>,
}

impl Loop {
    fn blocks(&self) -> impl Iterator<Item = usize> + '_ {
        self.body
            .iter()
            .enumerate()
            .filter(|(_, b)| **b)
            .map(|(i, _)| i)
    }

    fn insts<'a>(&'a self, f: &'a Function) -> impl Iterator<Item = &'a Inst> + 'a {
        self.blocks().flat_map(|b| &f.blocks[b].insts)
    }

    fn writes(&self, f: &Function, r: VReg) -> usize {
        self.insts(f).filter(|i| i.def() == Some(r)).count()
    }

    fn invariant(&self, f: &Function, o: Operand) -> bool {
        match o {
            Operand::Imm(_) => true,
            Operand::Reg(r) => self.writes(f, r) == 0,
        }
    }
}

/// Blocks in reverse postorder from the entry; unreachable ones are left out.
fn reverse_postorder(f: &Function) -> Vec<usize> {
    let n = f.blocks.len();
    let mut seen = vec![false; n];
    let mut order = Vec::with_capacity(n);
    let mut stack = vec![(0usize, 0usize)];
    seen[0] = true;
    while let Some(&mut (b, ref mut next)) = stack.last_mut() {
        let succs = f.blocks[b].term.succs();
        if let Some(s) = succs.get(*next) {
            *next += 1;
            let s = s.0 as usize;
            if !seen[s] {
                seen[s] = true;
                stack.push((s, 0));
            }
        } else {
            order.push(b);
            stack.pop();
        }
    }
    order.reverse();
    order
}

/// Each block's immediate dominator; the entry's is itself, and unreachable blocks have none.
fn dominators(f: &Function) -> Vec<Option<usize>> {
    let order = reverse_postorder(f);
    let mut index = vec![usize::MAX; f.blocks.len()];
    for (i, &b) in order.iter().enumerate() {
        index[b] = i;
    }
    let preds = f.preds();
    let mut idom: Vec<Option<usize>> = vec![None; f.blocks.len()];
    idom[0] = Some(0);
    let mut changed = true;
    while changed {
        changed = false;
        for &b in &order[1..] {
            let mut new: Option<usize> = None;
            for &p in &preds[b] {
                if idom[p].is_none() {
                    continue;
                }
                new = Some(match new {
                    None => p,
                    Some(mut x) => {
                        let mut y = p;
                        while x != y {
                            while index[x] > index[y] {
                                x = idom[x].expect("processed");
                            }
                            while index[y] > index[x] {
                                y = idom[y].expect("processed");
                            }
                        }
                        x
                    }
                });
            }
            if new.is_some() && idom[b] != new {
                idom[b] = new;
                changed = true;
            }
        }
    }
    idom
}

fn dominates(idom: &[Option<usize>], a: usize, mut b: usize) -> bool {
    loop {
        if a == b {
            return true;
        }
        match idom[b] {
            Some(d) if d != b => b = d,
            _ => return false,
        }
    }
}

/// The natural loops, innermost (smallest) first.
fn find_loops(f: &Function) -> Vec<Loop> {
    let idom = dominators(f);
    let preds = f.preds();
    let mut loops: Vec<Loop> = Vec::new();
    for (t, block) in f.blocks.iter().enumerate() {
        if idom[t].is_none() {
            continue;
        }
        for h in block.term.succs() {
            let h = h.0 as usize;
            if !dominates(&idom, h, t) {
                continue;
            }
            let lp = match loops.iter_mut().position(|l| l.header == h) {
                Some(i) => &mut loops[i],
                None => {
                    loops.push(Loop {
                        header: h,
                        body: vec![false; f.blocks.len()],
                        latches: Vec::new(),
                    });
                    loops.last_mut().expect("just pushed")
                }
            };
            if !lp.latches.contains(&t) {
                lp.latches.push(t);
            }
            lp.body[h] = true;
            let mut work = vec![t];
            while let Some(b) = work.pop() {
                if !lp.body[b] {
                    lp.body[b] = true;
                    work.extend(preds[b].iter().filter(|&&p| idom[p].is_some()));
                }
            }
        }
    }
    loops.sort_by_key(|l| l.body.iter().filter(|&&b| b).count());
    loops
}

/// The block that alone jumps into the loop from outside, made if needed. The header is not the
/// entry block, which callers skip.
fn preheader(f: &mut Function, lp: &mut Loop) -> usize {
    let preds = f.preds();
    let outside: Vec<usize> = preds[lp.header]
        .iter()
        .copied()
        .filter(|&p| !lp.body[p])
        .collect();
    if let [p] = outside[..]
        && f.blocks[p].term == Term::Jump(BlockId(lp.header as u32))
    {
        return p;
    }
    let pre = f.blocks.len();
    f.blocks.push(Block {
        insts: Vec::new(),
        term: Term::Jump(BlockId(lp.header as u32)),
    });
    lp.body.push(false);
    for p in outside {
        for t in f.blocks[p].term.succs_mut() {
            if t.0 as usize == lp.header {
                *t = BlockId(pre as u32);
            }
        }
    }
    pre
}

/// The loop's counter test at the header: the comparison's position, the comparison, and which
/// way it must go to stay in the loop.
struct Test {
    at: usize,
    op: CmpOp,
    width: Width,
    a: Operand,
    b: Operand,
    stay: bool,
}

fn header_test(f: &Function, lp: &Loop) -> Option<Test> {
    let block = &f.blocks[lp.header];
    let Term::Branch {
        cond: Operand::Reg(c),
        then,
        els,
    } = block.term
    else {
        return None;
    };
    let stay = match (lp.body[then.0 as usize], lp.body[els.0 as usize]) {
        (true, false) => true,
        (false, true) => false,
        _ => return None,
    };
    let at = block.insts.iter().rposition(|i| i.def() == Some(c))?;
    let Inst::Cmp {
        op, width, a, b, ..
    } = block.insts[at]
    else {
        return None;
    };
    let later = |o: Operand| {
        o.reg()
            .is_some_and(|r| block.insts[at + 1..].iter().any(|i| i.def() == Some(r)))
    };
    if later(a) || later(b) {
        return None;
    }
    Some(Test {
        at,
        op,
        width,
        a,
        b,
        stay,
    })
}

/// How a counter steps once per iteration: the instructions that do it and the step.
struct Step {
    /// `(block, index)` of the add.
    add: (usize, usize),
    /// `(block, index)` of a copy of the sum back into the counter, if the add wrote a temporary.
    copy: Option<(usize, usize)>,
    by: u16,
}

fn counter_step(f: &Function, lp: &Loop, i: VReg) -> Option<Step> {
    let mut writes = Vec::new();
    for b in lp.blocks() {
        for (k, inst) in f.blocks[b].insts.iter().enumerate() {
            if inst.def() == Some(i) {
                writes.push((b, k));
            }
        }
    }
    let [(b, k)] = writes[..] else { return None };
    let w = f.vregs[i.0 as usize];
    let step = |inst: &Inst, of: VReg| match *inst {
        Inst::Binary {
            op: BinOp::Add,
            a: Operand::Reg(x),
            b: Operand::Imm(by),
            ..
        } if x == of => Some(by & w.mask()),
        Inst::Binary {
            op: BinOp::Sub,
            a: Operand::Reg(x),
            b: Operand::Imm(by),
            ..
        } if x == of => Some(by.wrapping_neg() & w.mask()),
        _ => None,
    };
    let inst = &f.blocks[b].insts[k];
    if let Some(by) = step(inst, i) {
        return Some(Step {
            add: (b, k),
            copy: None,
            by,
        });
    }
    let Inst::Copy {
        src: Operand::Reg(t),
        ..
    } = *inst
    else {
        return None;
    };
    let before = &f.blocks[b].insts[..k];
    let at = before.iter().rposition(|x| x.def() == Some(t))?;
    let by = step(&before[at], i)?;
    // `i` must not change between the add and the copy, and `t` must be written only there.
    let between = &before[at + 1..];
    if between.iter().any(|x| x.def() == Some(i)) || lp.writes(f, t) != 1 {
        return None;
    }
    Some(Step {
        add: (b, at),
        copy: Some((b, k)),
        by,
    })
}

/// The state at the end of block `b`, from the range analysis's entry state.
fn exit_state(f: &Function, ins: &[Option<range::State>], b: usize) -> Option<range::State> {
    let mut state = ins.get(b)?.clone()?;
    for inst in &f.blocks[b].insts {
        range::transfer(f, inst, &mut state);
    }
    Some(state)
}

fn constant(f: &Function, state: &range::State, o: Operand, w: Width) -> Option<u16> {
    let r = range::get(f, state, o, w);
    (r.lo == r.hi).then_some(r.lo)
}

/// How many times the loop body runs from its counter's start, if that is known and at most
/// `limit`.
fn trip_count(f: &Function, lp: &Loop, pre: usize, limit: u32) -> Option<u32> {
    let test = header_test(f, lp)?;
    let i = test.a.reg()?;
    if !lp.invariant(f, test.b) {
        return None;
    }
    let step = counter_step(f, lp, i)?;
    if step.add.0 == lp.header && step.add.1 < test.at {
        return None;
    }
    let ins = range::analyze(f);
    let state = exit_state(f, &ins, pre)?;
    let mut v = constant(f, &state, test.a, test.width)?;
    let n = constant(f, &state, test.b, test.width)?;
    let mut count = 0;
    while (crate::interp::cmp(test.op, test.width, v, n) == 1) == test.stay {
        count += 1;
        if count > limit {
            return None;
        }
        v = v.wrapping_add(step.by) & test.width.mask();
    }
    Some(count)
}

/// Bytes of the loop's code.
fn size(f: &Function, lp: &Loop) -> u32 {
    lp.blocks()
        .map(|b| {
            let block = &f.blocks[b];
            block
                .insts
                .iter()
                .map(|i| cost::inst(f, i).bytes)
                .sum::<u32>()
                + cost::term(f, &block.term).bytes
        })
        .sum()
}

/// Runs the body `times` times ahead of the loop, entered from `pre`.
fn peel(f: &mut Function, lp: &Loop, pre: usize, times: u32) {
    let blocks: Vec<usize> = lp.blocks().collect();
    let mut entry = BlockId(lp.header as u32);
    // Copies are made last first, each jumping back into the one after it.
    for _ in 0..times {
        let base = f.blocks.len() as u32;
        let index = |b: usize| blocks.iter().position(|&x| x == b);
        let next = entry;
        for &b in &blocks {
            let mut block = f.blocks[b].clone();
            for t in block.term.succs_mut() {
                let target = t.0 as usize;
                if target == lp.header {
                    *t = next;
                } else if let Some(k) = index(target) {
                    *t = BlockId(base + k as u32);
                }
            }
            f.blocks.push(block);
        }
        entry = BlockId(base + index(lp.header).expect("the header is in the loop") as u32);
    }
    for t in f.blocks[pre].term.succs_mut() {
        if t.0 as usize == lp.header {
            *t = entry;
        }
    }
}

/// Moves invariant computations into the preheader. Returns how many moved.
fn hoist(f: &mut Function, lp: &Loop, pre: usize) -> usize {
    let idom = dominators(f);
    let mut live = f.live_out()[lp.header].clone();
    let header = &f.blocks[lp.header];
    step_back_term(&header.term, &mut live);
    for inst in header.insts.iter().rev() {
        step_back(inst, &mut live);
    }
    let always: Vec<usize> = lp
        .blocks()
        .filter(|&b| lp.latches.iter().all(|&l| dominates(&idom, b, l)))
        .collect();
    let mut moved = 0;
    loop {
        let mut found = None;
        'search: for &b in &always {
            for (k, inst) in f.blocks[b].insts.iter().enumerate() {
                let Some(d) = inst.def() else { continue };
                let worth = matches!(
                    inst,
                    Inst::Unary { .. } | Inst::Binary { .. } | Inst::Cmp { .. } | Inst::Conv { .. }
                );
                let mut probe = inst.clone();
                let operands: Vec<Operand> = probe.operands_mut().into_iter().map(|o| *o).collect();
                if worth
                    && operands.iter().any(|o| o.reg().is_some())
                    && operands.iter().all(|&o| lp.invariant(f, o))
                    && lp.writes(f, d) == 1
                    && !live.contains(d)
                {
                    found = Some((b, k));
                    break 'search;
                }
            }
        }
        let Some((b, k)) = found else { break };
        let inst = f.blocks[b].insts.remove(k);
        f.blocks[pre].insts.push(inst);
        moved += 1;
    }
    moved
}

/// Turns the counter into one counting the iterations left down to zero, if it only counts.
fn count_down(f: &mut Function, lp: &Loop, pre: usize) -> bool {
    let Some(test) = header_test(f, lp) else {
        return false;
    };
    // Staying while `i < n` or `i != n`.
    let stays = matches!((test.op, test.stay), (CmpOp::LtU, true) | (CmpOp::Ne, true))
        || (test.op == CmpOp::Eq && !test.stay);
    let Some(i) = test.a.reg() else { return false };
    if !stays || !lp.invariant(f, test.b) {
        return false;
    }
    let Some(step) = counter_step(f, lp, i) else {
        return false;
    };
    if step.by != 1 {
        return false;
    }
    // `i` is read only by its step and the test, and nowhere after the loop.
    let mut reads = 0;
    for b in lp.blocks() {
        for inst in &f.blocks[b].insts {
            reads += inst.uses().iter().filter(|&&r| r == i).count();
        }
        reads += f.blocks[b].term.uses().iter().filter(|&&r| r == i).count();
    }
    if reads != 2 {
        return false;
    }
    // The test must see each value before the step changes it.
    if step.add.0 == lp.header && step.add.1 < test.at {
        return false;
    }
    // A temporary the step writes is read only by the copy back.
    let temp = step.copy.map(|(b, k)| match f.blocks[b].insts[k] {
        Inst::Copy {
            src: Operand::Reg(t),
            ..
        } => t,
        _ => unreachable!("the step's copy reads its sum"),
    });
    if let Some(t) = temp {
        let reads: usize = lp
            .blocks()
            .map(|b| {
                let block = &f.blocks[b];
                block
                    .insts
                    .iter()
                    .map(|x| x.uses().iter().filter(|&&r| r == t).count())
                    .sum::<usize>()
                    + block.term.uses().iter().filter(|&&r| r == t).count()
            })
            .sum();
        if reads != 1 {
            return false;
        }
    }
    let live_out = f.live_out();
    for b in lp.blocks() {
        for s in f.blocks[b].term.succs() {
            if !lp.body[s.0 as usize] {
                let live = live_in(f, s.0 as usize, &live_out);
                if live.contains(i) || temp.is_some_and(|t| live.contains(t)) {
                    return false;
                }
            }
        }
    }
    // `i < n` counts `n - i` iterations only when `i` starts no higher than `n`.
    if test.op == CmpOp::LtU {
        let ins = range::analyze(f);
        let Some(state) = exit_state(f, &ins, pre) else {
            return false;
        };
        let start = range::get(f, &state, test.a, test.width).unsigned();
        let end = range::get(f, &state, test.b, test.width).unsigned();
        if start.1 > end.0 {
            return false;
        }
    }
    let w = test.width;
    f.vregs.push(w);
    let c = VReg(f.vregs.len() as u32 - 1);
    f.blocks[pre].insts.push(Inst::Binary {
        op: BinOp::Sub,
        dst: c,
        a: test.b,
        b: test.a,
    });
    let Inst::Cmp { dst, .. } = f.blocks[lp.header].insts[test.at] else {
        unreachable!("the test is a comparison")
    };
    f.blocks[lp.header].insts[test.at] = Inst::Cmp {
        op: if test.stay { CmpOp::Ne } else { CmpOp::Eq },
        width: w,
        dst,
        a: Operand::Reg(c),
        b: Operand::Imm(0),
    };
    let (b, k) = step.add;
    f.blocks[b].insts[k] = Inst::Binary {
        op: BinOp::Sub,
        dst: c,
        a: Operand::Reg(c),
        b: Operand::Imm(1),
    };
    if let Some((b, k)) = step.copy {
        f.blocks[b].insts.remove(k);
    }
    true
}

fn live_in(f: &Function, b: usize, live_out: &[RegSet]) -> RegSet {
    let mut live = live_out[b].clone();
    step_back_term(&f.blocks[b].term, &mut live);
    for inst in f.blocks[b].insts.iter().rev() {
        step_back(inst, &mut live);
    }
    live
}

/// Copies the header's test to the end of the one latch, so it branches back by itself.
fn rotate(f: &mut Function, lp: &Loop, limit: u32) -> bool {
    let [latch] = lp.latches[..] else {
        return false;
    };
    let header = &f.blocks[lp.header];
    if latch == lp.header
        || f.blocks[latch].term != Term::Jump(BlockId(lp.header as u32))
        || !matches!(header.term, Term::Branch { .. })
    {
        return false;
    }
    let bytes: u32 = header.insts.iter().map(|i| cost::inst(f, i).bytes).sum();
    if bytes > limit {
        return false;
    }
    let header = header.clone();
    let latch = &mut f.blocks[latch];
    latch.insts.extend(header.insts);
    latch.term = header.term;
    true
}

pub fn run(f: &mut Function, level: OptLevel, report: &mut Report) -> bool {
    let aim = level.aim(f.hints);
    let hot = f.hints.heat == Heat::Hot;
    let mut changed = false;
    // Unroll first: each loop peeled away changes the shape of the rest, so start over after one.
    if aim == Aim::Speed {
        let (budget, most) = match level {
            OptLevel::Ocycles => (640, 32),
            _ => (160, 16),
        };
        let budget = if hot { budget * 2 } else { budget };
        // Loops are found afresh each time: a new preheader or a peeled loop changes the rest.
        let mut tried: Vec<usize> = Vec::new();
        let mut unrolled = 0;
        while let Some(mut lp) = find_loops(f)
            .into_iter()
            .find(|l| l.header != 0 && !tried.contains(&l.header))
        {
            tried.push(lp.header);
            let pre = preheader(f, &mut lp);
            let Some(times) = trip_count(f, &lp, pre, most) else {
                continue;
            };
            if times == 0 || times * size(f, &lp) > budget || unrolled == 16 {
                continue;
            }
            peel(f, &lp, pre, times);
            report.note(&f.name, format!("unrolled a loop of {times} iterations"));
            changed = true;
            unrolled += 1;
            crate::opt::local_one(f);
            // Folding renumbers blocks.
            tried.clear();
        }
    }
    let mut hoisted = 0;
    let mut counted = 0;
    let mut rotated = 0;
    let rotate_limit = match (aim, level) {
        // A short test copied down lets the bottom branch on flags already set: often smaller.
        (Aim::Size, _) => Some(8),
        (_, OptLevel::Ocycles) => Some(24),
        _ => Some(12),
    };
    // Inner loops first. Blocks are only added, so headers keep their numbers.
    let mut done: Vec<usize> = Vec::new();
    while let Some(mut lp) = find_loops(f)
        .into_iter()
        .find(|l| l.header != 0 && !done.contains(&l.header))
    {
        done.push(lp.header);
        let pre = preheader(f, &mut lp);
        hoisted += hoist(f, &lp, pre);
        if count_down(f, &lp, pre) {
            counted += 1;
        }
        if let Some(limit) = rotate_limit
            && rotate(f, &lp, limit)
        {
            rotated += 1;
        }
    }
    if hoisted > 0 {
        report.note(
            &f.name,
            format!("moved {hoisted} loop-invariant computations out of loops"),
        );
    }
    if counted > 0 {
        report.note(
            &f.name,
            format!("made {counted} loop counters count down to zero"),
        );
    }
    if rotated > 0 {
        report.note(
            &f.name,
            format!("moved the test of {rotated} loops to their bottom"),
        );
    }
    changed | (hoisted + counted + rotated > 0)
}

/// Bounds on how often loops go around: each loop header with the least and most times its back
/// edges can be taken per entry into the loop, where a counter proves them. The least is 0
/// unless the counter's test is the only way out (but for traps). A loop qualifies when, every
/// iteration, a counter steps by a constant once and an exit test compares it with something
/// the loop never changes, and the values it starts from and compares with are known closely
/// enough to try them all.
pub fn bounds(f: &Function) -> Vec<(usize, u32, u32)> {
    let loops = find_loops(f);
    let idom = dominators(f);
    let preds = f.preds();
    let ins = range::analyze(f);
    let mut out = Vec::new();
    for lp in &loops {
        // Blocks that run exactly once per iteration: they decide every latch, and no loop
        // inside this one holds them.
        let once = |b: usize| {
            lp.latches.iter().all(|&l| dominates(&idom, b, l))
                && !loops.iter().any(|inner| {
                    inner.header != lp.header && inner.body[b] && inner.blocks().all(|x| lp.body[x])
                })
        };
        let outside: Vec<usize> = preds[lp.header]
            .iter()
            .copied()
            .filter(|&p| !lp.body[p])
            .collect();
        let mut entry: Option<range::State> = None;
        for &p in &outside {
            let Some(s) = exit_state(f, &ins, p) else {
                continue;
            };
            entry = Some(match entry {
                Some(e) => range::join(f, &e, &s),
                None => s,
            });
        }
        let Some(entry) = entry else { continue };
        // The blocks other than these the loop can leave from.
        let exits_from = |b: usize| {
            lp.blocks().filter(move |&x| x != b).any(|x| {
                f.blocks[x].term.succs().iter().any(|s| {
                    let t = &f.blocks[s.0 as usize];
                    !lp.body[s.0 as usize] && !(t.is_empty() && matches!(t.term, Term::Trap(_)))
                })
            })
        };
        let mut best: Option<(u32, u32)> = None;
        for b in lp.blocks().filter(|&b| once(b)) {
            let Some((lo, hi)) = exit_bound(f, lp, b, &entry, &once) else {
                continue;
            };
            let lo = if exits_from(b) { 0 } else { lo };
            best = Some(match best {
                Some((l, h)) => (l.max(lo), h.min(hi)),
                None => (lo, hi),
            });
        }
        if let Some((lo, hi)) = best {
            out.push((lp.header, lo.min(hi), hi));
        }
    }
    out
}

/// The least and most back edges taken before block `b`'s exit test leaves the loop.
fn exit_bound(
    f: &Function,
    lp: &Loop,
    b: usize,
    entry: &range::State,
    once: &dyn Fn(usize) -> bool,
) -> Option<(u32, u32)> {
    let block = &f.blocks[b];
    let Term::Branch {
        cond: Operand::Reg(c),
        then,
        els,
    } = block.term
    else {
        return None;
    };
    let stay = match (lp.body[then.0 as usize], lp.body[els.0 as usize]) {
        (true, false) => true,
        (false, true) => false,
        _ => return None,
    };
    let at = block.insts.iter().rposition(|i| i.def() == Some(c))?;
    let Inst::Cmp {
        op, width, a, b: o, ..
    } = block.insts[at]
    else {
        return None;
    };
    // The counter, or a widened copy of it made just for the test (as a bounds check makes).
    let counter = |o: Operand| -> Option<(VReg, Option<Conv>)> {
        let r = o.reg()?;
        if lp.writes(f, r) != 1 {
            return None;
        }
        if counter_step(f, lp, r).is_some() {
            return Some((r, None));
        }
        let Some(d) = block.insts[..at].iter().rposition(|x| x.def() == Some(r)) else {
            return Some((r, None));
        };
        let (i, conv) = match block.insts[d] {
            Inst::Conv {
                op: op @ (Conv::Zext | Conv::Sext),
                src: Operand::Reg(i),
                ..
            } => (i, Some(op)),
            Inst::Copy {
                src: Operand::Reg(i),
                ..
            } => (i, None),
            _ => return Some((r, None)),
        };
        let kept = !block.insts[d + 1..at].iter().any(|x| x.def() == Some(i));
        (kept && lp.writes(f, i) == 1).then_some((i, conv))
    };
    let ((i, conv), other, counter_left) = match (a, o) {
        (a, other) if lp.invariant(f, other) && counter(a).is_some() => (counter(a)?, other, true),
        (other, b) if lp.invariant(f, other) && counter(b).is_some() => (counter(b)?, other, false),
        _ => return None,
    };
    let seen = |v: u16| match conv {
        Some(Conv::Sext) => v as u8 as i8 as i16 as u16,
        _ => v,
    };
    let step = counter_step(f, lp, i)?;
    if !once(step.add.0) || step.by == 0 {
        return None;
    }
    let iw = f.vregs[i.0 as usize];
    let mask = iw.mask();
    let values = |r: range::Range, w: Width| {
        let n = u32::from(r.hi.wrapping_sub(r.lo) & w.mask()) + 1;
        (n <= 256).then(move || (0..n).map(move |k| r.lo.wrapping_add(k as u16) & w.mask()))
    };
    let starts = values(range::get(f, entry, Operand::Reg(i), iw), iw)?;
    let others: Vec<u16> = values(range::get(f, entry, other, width), width)?.collect();
    let (mut least, mut worst) = (u32::MAX, 0);
    // Trying every pair costs time; past this many steps the loop counts as unbounded.
    let mut budget = 1u32 << 22;
    for s in starts {
        for &n in &others {
            // The test sees the start value, or the value after one step, first: whichever way
            // the iteration is ordered, the larger count bounds it.
            for first in [s, s.wrapping_add(step.by) & mask] {
                let mut v = first;
                let mut k = 0u32;
                loop {
                    let (x, y) = if counter_left {
                        (seen(v), n)
                    } else {
                        (n, seen(v))
                    };
                    if (crate::interp::cmp(op, width, x, y) == 1) != stay {
                        break;
                    }
                    k += 1;
                    budget = budget.checked_sub(1)?;
                    if k > u32::from(mask) + 1 {
                        return None;
                    }
                    v = v.wrapping_add(step.by) & mask;
                }
                worst = worst.max(k);
                least = least.min(k);
            }
        }
    }
    Some((least, worst))
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::interp::{Interp, Trace};
    use crate::opt::optimize;

    fn same(src: &str, level: OptLevel, args: &[&[u16]]) -> (Module, String) {
        let (files, diags) = crate::load::load_mem(&[("main.spk", src)]);
        assert!(diags.is_empty(), "{diags:?}");
        let (program, diags) = crate::sema::check(&files);
        assert!(diags.is_empty(), "{diags:?}");
        let m = crate::build::build(&files, &program);
        let mut o = m.clone();
        let report = optimize(&mut o, level).to_string();
        o.verify().unwrap_or_else(|e| panic!("{e}\n{o}"));
        let main = m.fn_named("main").unwrap();
        for a in args {
            let mut before = Interp::new(&m, Trace::default()).unwrap();
            let mut after = Interp::new(&o, Trace::default()).unwrap();
            assert_eq!(before.call(main, a), after.call(main, a), "{a:?}\n{m}\n{o}");
            for g in 0..m.globals.len() {
                assert_eq!(
                    before.global(GlobalId(g)),
                    after.global(GlobalId(g)),
                    "{a:?}\n{o}"
                );
            }
        }
        (o, report)
    }

    /// The bounds of `main`'s loops, unoptimized and at `level`.
    fn main_bounds(src: &str, level: OptLevel) -> (Vec<u32>, Vec<u32>) {
        let (o, _) = same(src, level, &[]);
        let (files, _) = crate::load::load_mem(&[("main.spk", src)]);
        let (program, _) = crate::sema::check(&files);
        let m = crate::build::build(&files, &program);
        let get = |m: &Module| {
            let f = &m.fns[m.fn_named("main").unwrap().0];
            let mut b: Vec<u32> = bounds(f).into_iter().map(|b| b.2).collect();
            b.sort();
            b
        };
        (get(&m), get(&o))
    }

    #[test]
    fn counted_loops_have_bounds() {
        let counted = "u8 g; noinline void tick() { g++; }
            void main() { for (u8 i = 0; i < 100; i++) { tick(); } }";
        for level in [OptLevel::O1, OptLevel::O2, OptLevel::Oz] {
            let (plain, opt) = main_bounds(counted, level);
            assert_eq!(plain, [100], "{level:?}");
            assert!(matches!(opt[..], [99 | 100]), "{level:?}: {opt:?}");
        }
        let wide = "u16 g; void main() { for (u16 i = 3; i <= 1000; i += 2) { g += i; } }";
        assert_eq!(main_bounds(wide, OptLevel::O1).0, [499]);
        let by_param = "u8 g; noinline void tick() { g++; }
            void run(u8 n) { for (u8 i = 0; i < n; i++) { tick(); } }
            void main() { u8 k = g; run(k); }";
        let (files, _) = crate::load::load_mem(&[("main.spk", by_param)]);
        let (program, _) = crate::sema::check(&files);
        let m = crate::build::build(&files, &program);
        let run = &m.fns[m.fn_named("run").unwrap().0];
        assert_eq!(bounds(run).iter().map(|b| b.2).collect::<Vec<_>>(), [255]);
        let down = "u8 g; void main() { u8 i = 10; while (i != 0) { g++; i--; } }";
        assert_eq!(main_bounds(down, OptLevel::O1).0, [10]);
        // The bounds check on `digits[count]` bounds a loop that otherwise runs on `n`.
        let checked = "u8 g; void main() { u16 n = (u16)g; u8 digits[5] = {}; u8 count = 0;
            do { digits[count] = (u8)(n % 10); n /= 10; count++; } while (n != 0); g = digits[0]; }";
        assert_eq!(main_bounds(checked, OptLevel::O1).0, [5]);
        let nested = "u8 g; void main() {
                for (u8 i = 0; i < 4; i++) { for (u8 j = i; j < 6; j++) { g++; } }
            }";
        assert_eq!(main_bounds(nested, OptLevel::O1).0, [4, 6]);
    }

    #[test]
    fn uncounted_loops_have_none() {
        for src in [
            "u8 g; void main() { u8 x = g; while (x != 0) { x = x / 2; } }",
            "u8 g; void main() { while (true) { g++; } }",
            "u8 g; void main() { u8 i = 0; while (i != 7) { i += 2; } }",
            "u8 g; void main() { for (u8 i = 0; i < g; i++) { g--; } }",
        ] {
            assert_eq!(main_bounds(src, OptLevel::O1).0, Vec::<u32>::new(), "{src}");
        }
    }

    fn loops_in(m: &Module, f: &str) -> usize {
        find_loops(&m.fns[m.fn_named(f).unwrap().0]).len()
    }

    #[test]
    fn short_counted_loops_unroll() {
        let src = "u8 t[4];
            u16 main(u8 x) {
                u16 s = 0;
                for (u8 i = 0; i < 4; i++) { t[i] = i + x; }
                for (u8 j = 10; j != 4; j -= 2) { s += t[j & 3]; }
                return s;
            }";
        let (o, report) = same(src, OptLevel::O2, &[&[0], &[250]]);
        assert_eq!(loops_in(&o, "main"), 0, "{o}");
        assert!(
            report.contains("unrolled a loop of 4 iterations"),
            "{report}"
        );
        assert!(
            report.contains("unrolled a loop of 3 iterations"),
            "{report}"
        );
        assert!(!o.to_string().contains("trap"), "{o}");
        let (o, _) = same(src, OptLevel::Os, &[&[0], &[250]]);
        assert_eq!(loops_in(&o, "main"), 2, "{o}");
    }

    #[test]
    fn invariant_work_leaves_loops() {
        let src = "u16 g;
            u16 main(u16 x, u8 n) {
                for (u8 i = 0; i < n; i++) {
                    g += x * 7 + (x >> 3);
                    if (i == 3) { g ^= x / 5; }
                }
                return g;
            }";
        let (o, report) = same(src, OptLevel::O2, &[&[300, 0], &[300, 1], &[9, 6]]);
        assert!(report.contains("loop-invariant computations"), "{report}");
        let f = &o.fns[o.fn_named("main").unwrap().0];
        for lp in find_loops(f) {
            for inst in lp.insts(f) {
                assert!(!matches!(inst, Inst::Binary { op: BinOp::Mul, .. }), "{o}");
            }
        }
    }

    #[test]
    fn counters_count_down_and_tests_move_down() {
        let src = "u8 g;
            u8 hits;
            void main(u8 n, u8 start) {
                for (u8 i = 0; i < n; i++) { g += 3; }
                for (u8 j = start; j < 5; j++) { hits++; }
                for (u8 k = start; k != 7; k++) { g ^= 1; }
                u16 w = 0;
                while (w < (u16)n * 3) { w += 2; hits ^= (u8)w; }
                u8 m = 0;
                do { m++; if (m == 2) { continue; } g += m; } while (m < n);
            }";
        let (_, report) = same(
            src,
            OptLevel::O2,
            &[&[0, 0], &[1, 4], &[5, 200], &[255, 6], &[3, 7], &[200, 8]],
        );
        assert!(
            report.contains("made 2 loop counters count down"),
            "{report}"
        );
        assert!(report.contains("moved the test of"), "{report}");
        for level in [OptLevel::Os, OptLevel::Oz, OptLevel::Ocycles] {
            same(src, level, &[&[0, 0], &[1, 4], &[5, 200], &[255, 6]]);
        }
    }

    /// An inner loop's new preheader is part of the outer loop, which then unrolls around it.
    #[test]
    fn outer_loops_unroll_around_inner_ones() {
        let src = "u8 g;
            void main(u8 x) {
                for (u8 r = 0; r < 3; r++) {
                    u8 c = 0;
                    if (x > 7) { c = 1; }
                    while (c < x) { c += 2; g++; }
                    g ^= r;
                }
            }";
        same(src, OptLevel::O2, &[&[0], &[1], &[8], &[30]]);
        let (o, report) = same(src, OptLevel::Ocycles, &[&[0], &[1], &[8], &[30]]);
        assert!(
            report.contains("unrolled a loop of 3 iterations"),
            "{report}"
        );
        assert_eq!(loops_in(&o, "main"), 3, "{o}");
    }

    #[test]
    fn loops_at_the_entry_and_nested_loops() {
        let src = "u8 grid[3][4];
            u8 main(u8 x) {
                while (true) {
                    x += 7;
                    if (x > 100) { break; }
                }
                for (u8 r = 0; r < 3; r++) {
                    for (u8 c = 0; c < 4; c++) { grid[r][c] = r * 4 + c + x; }
                }
                u8 s = 0;
                for (u8 r = 0; r < 3; r++) { for (u8 c = 0; c < x; c++) { s += grid[r][c & 3]; } }
                return s;
            }";
        for level in &OptLevel::ALL[2..] {
            same(src, *level, &[&[0], &[99], &[200]]);
        }
    }
}
