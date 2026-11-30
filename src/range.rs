//! Value-range analysis for `-O2` and above: the values each virtual register can hold at each
//! block's entry, learned from constants, arithmetic, and the comparisons that branches test.
//!
//! A range is a run of consecutive values that may wrap around the top of its width, so `-1..=8`
//! in an `i8` is one range, as is `0..=8` in a `u8`; comparisons read it as unsigned or signed
//! numbers as they need. Loops converge by widening a bound that keeps moving to the next
//! landmark (zero, the signed limits, the type's limits), then narrowing back through the loop's
//! own tests.
//!
//! The results decide comparisons (an array index proven in bounds loses its check), turn signed
//! comparisons of values that cannot be negative into cheaper unsigned ones, compare 16-bit values
//! that fit in a byte as bytes, and drop branch arms no value can reach. Ranges describe
//! registers only, never memory, so an interrupt handler cannot invalidate them.

use crate::interp;
use crate::ir::*;
use crate::opt::Report;

/// The values `lo`, `lo + 1`, ..., `hi`, counting up and wrapping past the width's top. All
/// values when `hi + 1 == lo`; [`Range::full`] writes that as `0..=mask`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Range {
    pub lo: u16,
    pub hi: u16,
}

fn size(w: Width) -> i64 {
    i64::from(w.mask()) + 1
}

fn sign(w: Width) -> u16 {
    (w.mask() >> 1) + 1
}

impl Range {
    pub fn full(w: Width) -> Range {
        Range {
            lo: 0,
            hi: w.mask(),
        }
    }

    pub fn exact(v: u16) -> Range {
        Range { lo: v, hi: v }
    }

    /// How many values.
    fn span(self, w: Width) -> i64 {
        i64::from(self.hi.wrapping_sub(self.lo) & w.mask()) + 1
    }

    fn is_full(self, w: Width) -> bool {
        self.span(w) == size(w)
    }

    fn constant(self) -> Option<u16> {
        (self.lo == self.hi).then_some(self.lo)
    }

    /// The values `lo..=hi` of a computation in `i64`, reduced to the width.
    fn from_wide(lo: i64, hi: i64, w: Width) -> Range {
        if hi - lo + 1 >= size(w) {
            return Range::full(w);
        }
        Range {
            lo: lo.rem_euclid(size(w)) as u16,
            hi: hi.rem_euclid(size(w)) as u16,
        }
    }

    /// The smallest and largest value read as unsigned.
    pub fn unsigned(self) -> (i64, i64) {
        if self.lo <= self.hi {
            (i64::from(self.lo), i64::from(self.hi))
        } else {
            (0, i64::from(u16::MAX))
        }
    }

    /// `unsigned` within the width.
    fn unsigned_in(self, w: Width) -> (i64, i64) {
        let (lo, hi) = self.unsigned();
        (lo, hi.min(i64::from(w.mask())))
    }

    /// The smallest and largest value read as signed.
    fn signed(self, w: Width) -> (i64, i64) {
        let s = sign(w);
        let (a, b) = (self.lo ^ s, self.hi ^ s);
        if a <= b {
            (i64::from(a) - i64::from(s), i64::from(b) - i64::from(s))
        } else {
            (-i64::from(s), i64::from(s) - 1)
        }
    }

    /// Whether every value is non-negative when read as signed.
    fn non_negative(self, w: Width) -> bool {
        self.unsigned_in(w).1 < i64::from(sign(w))
    }

    /// Distance from `lo` to `v`, counting up.
    fn offset(self, v: u16, w: Width) -> i64 {
        i64::from(v.wrapping_sub(self.lo) & w.mask())
    }

    #[cfg(test)]
    fn contains(self, v: u16, w: Width) -> bool {
        self.offset(v, w) < self.span(w)
    }

    fn covers(self, o: Range, w: Width) -> bool {
        self.is_full(w) || {
            let start = self.offset(o.lo, w);
            start + o.span(w) <= self.span(w)
        }
    }

    /// The shortest range holding both.
    fn join(self, o: Range, w: Width) -> Range {
        if self.covers(o, w) {
            return self;
        }
        if o.covers(self, w) {
            return o;
        }
        [
            Range {
                lo: self.lo,
                hi: o.hi,
            },
            Range {
                lo: o.lo,
                hi: self.hi,
            },
        ]
        .into_iter()
        .filter(|r| r.covers(self, w) && r.covers(o, w))
        .min_by_key(|r| r.span(w))
        .unwrap_or(Range::full(w))
    }

    /// A range holding every value in both, or `None` if none is.
    fn meet(self, o: Range, w: Width) -> Option<Range> {
        if self.is_full(w) {
            return Some(o);
        }
        // Count from `self.lo`, where `self` does not wrap; `o` may come in two pieces.
        let len = self.span(w);
        let start = self.offset(o.lo, w);
        let end = start + o.span(w) - 1;
        let pieces = [(start, end.min(size(w) - 1)), (0, end - size(w))];
        let (lo, hi) = pieces
            .into_iter()
            .map(|(a, b)| (a, b.min(len - 1)))
            .filter(|(a, b)| a <= b)
            .fold(None, |acc: Option<(i64, i64)>, (a, b)| match acc {
                None => Some((a, b)),
                Some((x, y)) => Some((x.min(a), y.max(b))),
            })?;
        Some(Range::from_wide(
            i64::from(self.lo) + lo,
            i64::from(self.lo) + hi,
            w,
        ))
    }
}

/// The smallest all-ones mask covering `v`.
fn ones(v: i64) -> i64 {
    let mut m = 0;
    while m < v {
        m = m * 2 + 1;
    }
    m
}

/// What `a op b` can be, given what `a` and `b` can be. `bw` is `b`'s width.
pub fn binary(op: BinOp, w: Width, a: Range, b: Range, bw: Width) -> Range {
    if let (Some(x), Some(y)) = (a.constant(), b.constant()) {
        return Range::exact(interp::binary(op, w, x, y, bw));
    }
    let (alo, ahi) = a.unsigned_in(w);
    let (blo, bhi) = b.unsigned_in(bw);
    let bits = i64::from(w.bits());
    let range = |lo: i64, hi: i64| Range::from_wide(lo, hi, w);
    match op {
        BinOp::Add if a.span(w) + b.span(w) - 1 < size(w) => range(
            i64::from(a.lo) + i64::from(b.lo),
            i64::from(a.lo) + i64::from(b.lo) + a.span(w) + b.span(w) - 2,
        ),
        BinOp::Sub if a.span(w) + b.span(w) - 1 < size(w) => range(
            i64::from(a.lo) - i64::from(b.hi),
            i64::from(a.lo) - i64::from(b.hi) + a.span(w) + b.span(w) - 2,
        ),
        BinOp::Mul => range(alo * blo, ahi * bhi),
        BinOp::And => range(0, ahi.min(bhi)),
        BinOp::Or => range(alo.max(blo), ones(ahi | bhi)),
        BinOp::Xor => range(0, ones(ahi | bhi)),
        BinOp::Shl => match b.constant() {
            Some(k) if i64::from(k) >= bits => Range::exact(0),
            Some(k) => {
                let start = i64::from(a.lo) << k;
                range(start, start + ((a.span(w) - 1) << k))
            }
            None => Range::full(w),
        },
        BinOp::ShrU => {
            let shift = |x: i64, k: i64| if k >= bits { 0 } else { x >> k };
            range(shift(alo, bhi), shift(ahi, blo))
        }
        BinOp::ShrS => {
            let (slo, shi) = a.signed(w);
            let ks = [blo.min(bits - 1), bhi.min(bits - 1)];
            let all = [slo >> ks[0], slo >> ks[1], shi >> ks[0], shi >> ks[1]];
            range(
                *all.iter().min().expect("four"),
                *all.iter().max().expect("four"),
            )
        }
        BinOp::DivU if blo > 0 => range(alo / bhi, ahi / blo),
        BinOp::RemU if blo > 0 => range(0, ahi.min(bhi - 1)),
        // `x % 0` is `x`.
        BinOp::RemU => range(0, ahi),
        BinOp::DivS | BinOp::RemS if a.non_negative(w) && b.non_negative(w) => {
            let unsigned = if op == BinOp::DivS {
                BinOp::DivU
            } else {
                BinOp::RemU
            };
            binary(unsigned, w, a, b, bw)
        }
        _ => Range::full(w),
    }
}

pub fn unary(op: UnOp, w: Width, a: Range) -> Range {
    let m = w.mask();
    match op {
        UnOp::Not => Range {
            lo: !a.hi & m,
            hi: !a.lo & m,
        },
        UnOp::Neg => Range {
            lo: a.hi.wrapping_neg() & m,
            hi: a.lo.wrapping_neg() & m,
        },
    }
}

pub fn conv(op: Conv, a: Range) -> Range {
    match op {
        Conv::Zext => {
            let (lo, hi) = a.unsigned_in(Width::W8);
            Range::from_wide(lo, hi, Width::W16)
        }
        Conv::Sext => {
            let (lo, hi) = a.signed(Width::W8);
            Range::from_wide(lo, hi, Width::W16)
        }
        Conv::Trunc if a.span(Width::W16) <= 0x100 => Range {
            lo: a.lo & 0xFF,
            hi: a.hi & 0xFF,
        },
        Conv::Trunc => Range::full(Width::W8),
    }
}

/// The comparison as an unsigned one, when neither side can be negative.
fn as_unsigned(op: CmpOp, w: Width, a: Range, b: Range) -> Option<CmpOp> {
    match op {
        CmpOp::LtS | CmpOp::LeS if a.non_negative(w) && b.non_negative(w) => {
            Some(if op == CmpOp::LtS {
                CmpOp::LtU
            } else {
                CmpOp::LeU
            })
        }
        CmpOp::LtS | CmpOp::LeS => None,
        _ => Some(op),
    }
}

/// Each side's smallest and largest value in the order the comparison uses.
fn views(op: CmpOp, w: Width, a: Range, b: Range) -> ((i64, i64), (i64, i64)) {
    match op {
        CmpOp::LtS | CmpOp::LeS => (a.signed(w), b.signed(w)),
        _ => (a.unsigned_in(w), b.unsigned_in(w)),
    }
}

/// Whether the comparison always holds (`Some(true)`), never does, or depends.
pub fn decide(op: CmpOp, w: Width, a: Range, b: Range) -> Option<bool> {
    let ((alo, ahi), (blo, bhi)) = views(op, w, a, b);
    match op {
        CmpOp::Eq | CmpOp::Ne => {
            let eq = match (a.constant(), b.constant()) {
                (Some(x), Some(y)) => x == y,
                _ if a.meet(b, w).is_none() => false,
                _ => return None,
            };
            Some(eq == (op == CmpOp::Eq))
        }
        CmpOp::LtU | CmpOp::LtS if ahi < blo => Some(true),
        CmpOp::LtU | CmpOp::LtS if alo >= bhi => Some(false),
        CmpOp::LeU | CmpOp::LeS if ahi <= blo => Some(true),
        CmpOp::LeU | CmpOp::LeS if alo > bhi => Some(false),
        _ => None,
    }
}

/// What `a` and `b` can be when `a op b` is `holds`, or `None` if it cannot be.
pub fn refine(op: CmpOp, w: Width, a: Range, b: Range, holds: bool) -> Option<(Range, Range)> {
    if matches!(op, CmpOp::Eq | CmpOp::Ne) {
        if holds == (op == CmpOp::Eq) {
            let both = a.meet(b, w)?;
            return Some((both, both));
        }
        let without = |r: Range, v: Option<u16>| match v {
            Some(v) if r.constant() == Some(v) => None,
            Some(v) if r.lo == v => Some(Range {
                lo: v.wrapping_add(1) & w.mask(),
                ..r
            }),
            Some(v) if r.hi == v => Some(Range {
                hi: v.wrapping_sub(1) & w.mask(),
                ..r
            }),
            _ => Some(r),
        };
        return Some((without(a, b.constant())?, without(b, a.constant())?));
    }
    let strict = matches!(op, CmpOp::LtU | CmpOp::LtS);
    let ((alo, ahi), (blo, bhi)) = views(op, w, a, b);
    // `!(a < b)` is `b <= a`, and `!(a <= b)` is `b < a`.
    let (strict, swap) = if holds {
        (strict, false)
    } else {
        (!strict, true)
    };
    let ((xlo, xhi), (ylo, yhi)) = if swap {
        ((blo, bhi), (alo, ahi))
    } else {
        ((alo, ahi), (blo, bhi))
    };
    let gap = i64::from(strict);
    if xlo + gap > yhi {
        return None;
    }
    let x = (xlo, xhi.min(yhi - gap));
    let y = (ylo.max(xlo + gap), yhi);
    let (na, nb) = if swap { (y, x) } else { (x, y) };
    let back = |(lo, hi): (i64, i64), r: Range| r.meet(Range::from_wide(lo, hi, w), w);
    Some((back(na, a)?, back(nb, b)?))
}

/// Each register's range, or `None` when no path seen so far has written it.
pub(crate) type State = Vec<Option<Range>>;

pub(crate) fn get(f: &Function, state: &State, o: Operand, w: Width) -> Range {
    match o {
        Operand::Imm(v) => Range::exact(v & w.mask()),
        Operand::Reg(r) => state[r.0 as usize].unwrap_or(Range::full(f.vregs[r.0 as usize])),
    }
}

fn width_of(f: &Function, o: Operand, default: Width) -> Width {
    match o {
        Operand::Reg(r) => f.vregs[r.0 as usize],
        Operand::Imm(_) => default,
    }
}

/// The range an instruction gives its destination.
pub(crate) fn transfer(f: &Function, inst: &Inst, state: &mut State) {
    let Some(d) = inst.def() else { return };
    let w = f.vregs[d.0 as usize];
    let r = match *inst {
        Inst::Copy { src, .. } => get(f, state, src, w),
        Inst::Unary { op, src, .. } => unary(op, w, get(f, state, src, w)),
        Inst::Binary { op, a, b, .. } => {
            let bw = width_of(f, b, Width::W16);
            let bw = if matches!(op, BinOp::Shl | BinOp::ShrU | BinOp::ShrS) {
                bw
            } else {
                w
            };
            binary(op, w, get(f, state, a, w), get(f, state, b, bw), bw)
        }
        Inst::Cmp {
            op, width, a, b, ..
        } => match decide(op, width, get(f, state, a, width), get(f, state, b, width)) {
            Some(v) => Range::exact(u16::from(v)),
            None => Range { lo: 0, hi: 1 },
        },
        Inst::Conv { op, src, .. } => {
            let from = if op == Conv::Trunc {
                Width::W16
            } else {
                Width::W8
            };
            conv(op, get(f, state, src, from))
        }
        _ => Range::full(w),
    };
    state[d.0 as usize] = Some(r);
}

/// The comparison a branch tests, when it is computed in the branch's own block and its
/// operands are not written between it and the branch.
fn tested(block: &Block) -> Option<(usize, CmpOp, Width, Operand, Operand)> {
    let Term::Branch {
        cond: Operand::Reg(c),
        ..
    } = block.term
    else {
        return None;
    };
    let at = block.insts.iter().rposition(|i| i.def() == Some(c))?;
    let Inst::Cmp {
        op, width, a, b, ..
    } = block.insts[at]
    else {
        return None;
    };
    let written = |o: Operand| match o {
        Operand::Reg(r) => block.insts[at + 1..].iter().any(|i| i.def() == Some(r)),
        Operand::Imm(_) => false,
    };
    (!written(a) && !written(b)).then_some((at, op, width, a, b))
}

/// The register `x` copies or converts, if `x` was last written before `insts[at]` from one
/// that keeps its value to the end of the block.
fn source(block: &Block, at: usize, x: VReg) -> Option<(VReg, Option<Conv>)> {
    let def = block.insts[..at].iter().rposition(|i| i.def() == Some(x))?;
    let (y, conv) = match block.insts[def] {
        Inst::Copy {
            src: Operand::Reg(y),
            ..
        } => (y, None),
        Inst::Conv {
            op,
            src: Operand::Reg(y),
            ..
        } => (y, Some(op)),
        _ => return None,
    };
    let kept = !block.insts[def + 1..].iter().any(|i| i.def() == Some(y));
    kept.then_some((y, conv))
}

/// What `y` can be, given that `x` made from it by `conv` lies in `rx`.
fn back_through(f: &Function, y: VReg, how: Option<Conv>, rx: Range, ry: Range) -> Option<Range> {
    let w = f.vregs[y.0 as usize];
    match how {
        None => ry.meet(rx, w),
        // Truncating undoes both extensions.
        Some(Conv::Zext | Conv::Sext) => ry.meet(conv(Conv::Trunc, rx), w),
        Some(Conv::Trunc) if ry.unsigned().1 <= 0xFF => ry.meet(rx, w),
        Some(Conv::Trunc) => Some(ry),
    }
}

/// The state on each edge out of a block whose instructions left `state`; `None` for an edge
/// no value can take.
fn edges(f: &Function, block: &Block, state: &State) -> Vec<(BlockId, Option<State>)> {
    match &block.term {
        Term::Branch { then, els, cond } => {
            let mut out = Vec::new();
            let c = get(f, state, *cond, Width::W8);
            for (target, holds) in [(*then, true), (*els, false)] {
                let possible = if holds { c.hi > 0 } else { c.lo == 0 };
                let mut s = state.clone();
                let mut ok = possible;
                if let (true, Some((at, op, w, a, b))) = (ok, tested(block)) {
                    match refine(op, w, get(f, state, a, w), get(f, state, b, w), holds) {
                        Some((ra, rb)) => {
                            for (o, r) in [(a, ra), (b, rb)] {
                                let Operand::Reg(x) = o else { continue };
                                s[x.0 as usize] = Some(r);
                                if let Some((y, conv)) = source(block, at, x) {
                                    let ry = get(f, state, Operand::Reg(y), f.vregs[y.0 as usize]);
                                    match back_through(f, y, conv, r, ry) {
                                        Some(r) => s[y.0 as usize] = Some(r),
                                        None => ok = false,
                                    }
                                }
                            }
                        }
                        None => ok = false,
                    }
                }
                out.push((target, ok.then_some(s)));
            }
            out
        }
        Term::Switch {
            width,
            value,
            cases,
            default,
        } => {
            let v = get(f, state, *value, *width);
            let mut out: Vec<(BlockId, Option<State>)> = cases
                .iter()
                .map(|&(k, target)| {
                    let ok = v.lo <= k && k <= v.hi;
                    let mut s = state.clone();
                    if let Operand::Reg(x) = value {
                        s[x.0 as usize] = Some(Range::exact(k));
                    }
                    (target, ok.then_some(s))
                })
                .collect();
            let covered = usize::from(v.hi - v.lo) < cases.len()
                && (v.lo..=v.hi).all(|x| cases.iter().any(|c| c.0 == x));
            out.push((*default, (!covered).then(|| state.clone())));
            out
        }
        term => term
            .succs()
            .into_iter()
            .map(|t| (t, Some(state.clone())))
            .collect(),
    }
}

pub(crate) fn join(f: &Function, a: &State, b: &State) -> State {
    a.iter()
        .zip(b)
        .enumerate()
        .map(|(i, (x, y))| match (x, y) {
            (Some(x), Some(y)) => Some(x.join(*y, f.vregs[i])),
            (Some(r), None) | (None, Some(r)) => Some(*r),
            (None, None) => None,
        })
        .collect()
}

/// Moves each end of `old` that `new` went past on to the next landmark: zero and the signed
/// minimum below, the signed and unsigned maximum above.
fn widen_range(w: Width, old: Range, new: Range) -> Range {
    let m = w.mask();
    let s = sign(w);
    let down = |v: u16| i64::from(old.lo.wrapping_sub(v) & m);
    let up = |v: u16| i64::from(v.wrapping_sub(old.hi) & m);
    let mut r = new;
    if new.lo != old.lo {
        let need = down(new.lo);
        match [0, s]
            .into_iter()
            .filter(|&l| down(l) >= need)
            .min_by_key(|&l| down(l))
        {
            Some(l) => r.lo = l,
            None => return Range::full(w),
        }
    }
    if new.hi != old.hi {
        let need = up(new.hi);
        match [m, s - 1]
            .into_iter()
            .filter(|&l| up(l) >= need)
            .min_by_key(|&l| up(l))
        {
            Some(l) => r.hi = l,
            None => return Range::full(w),
        }
    }
    if old.span(w) + down(r.lo) + up(r.hi) >= size(w) {
        return Range::full(w);
    }
    r
}

fn widen(f: &Function, old: &State, new: &State) -> State {
    old.iter()
        .zip(new)
        .enumerate()
        .map(|(i, (o, n))| match (o, n) {
            (Some(o), Some(n)) => Some(widen_range(f.vregs[i], *o, *n)),
            (_, n) => *n,
        })
        .collect()
}

/// The blocks a back edge jumps to, found by a depth-first walk from the entry. Every loop has
/// one, so widening there alone ends the analysis.
fn loop_headers(f: &Function) -> Vec<bool> {
    let n = f.blocks.len();
    let mut header = vec![false; n];
    let mut state = vec![0u8; n]; // 0 unvisited, 1 on the stack, 2 done
    let mut stack = vec![(0usize, 0usize)];
    state[0] = 1;
    while let Some(&mut (b, ref mut next)) = stack.last_mut() {
        let succs = f.blocks[b].term.succs();
        if let Some(s) = succs.get(*next) {
            *next += 1;
            let s = s.0 as usize;
            match state[s] {
                0 => {
                    state[s] = 1;
                    stack.push((s, 0));
                }
                1 => header[s] = true,
                _ => {}
            }
        } else {
            state[b] = 2;
            stack.pop();
        }
    }
    header
}

/// Each block's entry state; `None` for blocks no path reaches.
pub(crate) fn analyze(f: &Function) -> Vec<Option<State>> {
    let n = f.blocks.len();
    let mut entry: State = vec![None; f.vregs.len()];
    for p in &f.params {
        if let Param::Reg(r) = p {
            entry[r.0 as usize] = Some(Range::full(f.vregs[r.0 as usize]));
        }
    }
    let mut ins: Vec<Option<State>> = vec![None; n];
    ins[0] = Some(entry.clone());
    let mut visits = vec![0u32; n];
    let header = loop_headers(f);
    let mut work = vec![0usize];
    while let Some(b) = work.pop() {
        let mut state = ins[b].clone().expect("queued blocks have a state");
        for inst in &f.blocks[b].insts {
            transfer(f, inst, &mut state);
        }
        for (s, out) in edges(f, &f.blocks[b], &state) {
            let Some(out) = out else { continue };
            let s = s.0 as usize;
            let merged = match &ins[s] {
                None => out,
                Some(old) => {
                    let j = join(f, old, &out);
                    if header[s] && visits[s] >= 3 {
                        widen(f, old, &j)
                    } else {
                        j
                    }
                }
            };
            if ins[s].as_ref() != Some(&merged) {
                ins[s] = Some(merged);
                visits[s] += 1;
                if !work.contains(&s) {
                    work.push(s);
                }
            }
        }
    }
    // Narrowing: recompute each entry from its predecessors' current states, keeping each pass's
    // result only where it is tighter.
    for _ in 0..3 {
        let mut fresh: Vec<Option<State>> = vec![None; n];
        fresh[0] = Some(entry.clone());
        for (block, input) in f.blocks.iter().zip(&ins) {
            let Some(mut state) = input.clone() else {
                continue;
            };
            for inst in &block.insts {
                transfer(f, inst, &mut state);
            }
            for (s, out) in edges(f, block, &state) {
                let Some(out) = out else { continue };
                let s = s.0 as usize;
                fresh[s] = Some(match &fresh[s] {
                    None => out,
                    Some(old) => join(f, old, &out),
                });
            }
        }
        let mut changed = false;
        for (old, new) in ins.iter_mut().zip(fresh) {
            if let (Some(o), Some(n)) = (old.as_mut(), new) {
                for (i, (x, y)) in o.iter_mut().zip(n).enumerate() {
                    if let (Some(x), Some(y)) = (x.as_mut(), y)
                        && let Some(m) = x.meet(y, f.vregs[i])
                        && m != *x
                    {
                        *x = m;
                        changed = true;
                    }
                }
            }
        }
        if !changed {
            break;
        }
    }
    ins
}

/// Uses the ranges to simplify comparisons and branches. With `bytes_too`, 16-bit comparisons of
/// values that fit in a byte become 8-bit ones of their low bytes; later analyses cannot see
/// through those, so that comes last. Returns whether anything changed.
pub fn run(f: &mut Function, report: &mut Report, bytes_too: bool) -> bool {
    let ins = analyze(f);
    let mut changed = false;
    let mut checks = 0;
    let mut decided = 0;
    let mut unsigned = 0;
    let mut bytes = 0;
    for (b, entry) in ins.into_iter().enumerate() {
        let Some(mut state) = entry else { continue };
        let mut insts = std::mem::take(&mut f.blocks[b].insts);
        let mut out = Vec::with_capacity(insts.len());
        for mut inst in insts.drain(..) {
            if let Inst::Cmp {
                op,
                width,
                dst,
                a,
                b: rhs,
            } = &mut inst
            {
                let (ra, rb) = (get(f, &state, *a, *width), get(f, &state, *rhs, *width));
                if let Some(v) = decide(*op, *width, ra, rb) {
                    let dst = *dst;
                    if is_bounds_check(f, b, dst) {
                        checks += 1;
                    } else {
                        decided += 1;
                    }
                    inst = Inst::Copy {
                        dst,
                        src: Operand::Imm(u16::from(v)),
                    };
                    changed = true;
                } else {
                    if let Some(u) = as_unsigned(*op, *width, ra, rb)
                        && u != *op
                    {
                        *op = u;
                        unsigned += 1;
                        changed = true;
                    }
                    if bytes_too
                        && *width == Width::W16
                        && ra.unsigned().1 <= 0xFF
                        && rb.unsigned().1 <= 0xFF
                    {
                        for o in [a, rhs] {
                            if let Operand::Reg(r) = *o {
                                let t = VReg(f.vregs.len() as u32);
                                f.vregs.push(Width::W8);
                                out.push(Inst::Conv {
                                    op: Conv::Trunc,
                                    dst: t,
                                    src: Operand::Reg(r),
                                });
                                let range = conv(Conv::Trunc, get(f, &state, *o, Width::W16));
                                state.resize(f.vregs.len(), None);
                                state[t.0 as usize] = Some(range);
                                *o = Operand::Reg(t);
                            }
                        }
                        // Both sides are below 0x100, so the comparison is already unsigned.
                        *width = Width::W8;
                        bytes += 1;
                        changed = true;
                    }
                }
            }
            transfer(f, &inst, &mut state);
            out.push(inst);
        }
        f.blocks[b].insts = out;
        let block = &f.blocks[b];
        let reach: Vec<BlockId> = edges(f, block, &state)
            .into_iter()
            .filter(|(_, s)| s.is_some())
            .map(|(t, _)| t)
            .collect();
        let default_dead = match &block.term {
            Term::Switch { default, cases, .. } => {
                !cases.is_empty() && edges(f, block, &state).last() == Some(&(*default, None))
            }
            _ => false,
        };
        if matches!(block.term, Term::Branch { .. } | Term::Switch { .. })
            && let Some(&only) = reach.first()
            && reach.iter().all(|&t| t == only)
        {
            f.blocks[b].term = Term::Jump(only);
            changed = true;
        } else if default_dead && let Term::Switch { cases, default, .. } = &mut f.blocks[b].term {
            // No value reaches the default, so the last case's target can stand in for it.
            let last = cases.last().expect("checked above").1;
            *default = last;
            cases.retain(|c| c.1 != last);
            changed = true;
        }
    }
    let name = f.name.clone();
    if checks > 0 {
        report.note(
            &name,
            format!("removed {checks} array bounds checks: indexes proven in range"),
        );
    }
    if decided > 0 {
        report.note(
            &name,
            format!("decided {decided} comparisons from value ranges"),
        );
    }
    if unsigned > 0 {
        report.note(
            &name,
            format!("made {unsigned} signed comparisons unsigned: neither side can be negative"),
        );
    }
    if bytes > 0 {
        report.note(
            &name,
            format!("compared {bytes} 16-bit values as bytes: both fit in 8 bits"),
        );
    }
    changed
}

/// Whether register `c`, written in block `b`, decides a branch to a bounds-check trap.
fn is_bounds_check(f: &Function, b: usize, c: VReg) -> bool {
    let Term::Branch {
        cond: Operand::Reg(x),
        els,
        ..
    } = f.blocks[b].term
    else {
        return false;
    };
    let target = &f.blocks[els.0 as usize];
    x == c && target.is_empty() && target.term == Term::Trap(Trap::Bounds)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::interp::{Interp, Trace};
    use crate::opt::{OptLevel, optimize};

    /// 8-bit ranges with a spread of shapes: constants, small runs, both halves, wrapping
    /// around zero or the signed limits, everything.
    fn ranges() -> Vec<Range> {
        let mut out = Vec::new();
        for lo in [0u16, 1, 3, 7, 64, 126, 127, 128, 200, 254, 255] {
            for len in [0u16, 1, 2, 5, 60, 130, 255] {
                out.push(Range {
                    lo,
                    hi: (lo + len) & 0xFF,
                });
            }
        }
        out
    }

    fn values(r: Range) -> impl Iterator<Item = u16> {
        (0..r.span(Width::W8) as u16).map(move |t| (r.lo + t) & 0xFF)
    }

    fn within(r: Range, v: u16) -> bool {
        r.contains(v, Width::W8)
    }

    #[test]
    fn arithmetic_ranges_hold_every_result() {
        use BinOp::*;
        let w = Width::W8;
        let ops = [
            Add, Sub, Mul, DivU, DivS, RemU, RemS, And, Or, Xor, Shl, ShrU, ShrS,
        ];
        let rs = ranges();
        for op in ops {
            for &a in &rs {
                for &b in &rs {
                    let r = binary(op, w, a, b, w);
                    assert!(r.lo <= 0xFF && r.hi <= 0xFF);
                    for x in values(a).step_by(3) {
                        for y in values(b).step_by(5) {
                            let v = interp::binary(op, w, x, y, w);
                            assert!(
                                within(r, v),
                                "{op:?} {a:?} {b:?}: {x} {y} -> {v} not in {r:?}"
                            );
                        }
                    }
                }
            }
        }
        for &a in &rs {
            for op in [UnOp::Neg, UnOp::Not] {
                let r = unary(op, w, a);
                for x in values(a) {
                    assert!(within(r, interp::unary(op, w, x)), "{op:?} {a:?} {x}");
                }
            }
            for op in [Conv::Zext, Conv::Sext] {
                let r = conv(op, a);
                for x in values(a) {
                    assert!(within(r, interp::conv(op, x)), "{op:?} {a:?} {x}");
                }
            }
            let wide = Range {
                lo: a.lo * 200,
                hi: a.hi * 200 + 99,
            };
            let r = conv(Conv::Trunc, wide);
            let n = wide.span(Width::W16) as u16;
            for t in (0..n).step_by(7) {
                let x = wide.lo.wrapping_add(t);
                assert!(within(r, interp::conv(Conv::Trunc, x)), "{wide:?} {x}");
            }
        }
    }

    #[test]
    fn joins_meets_and_widening_keep_their_values() {
        let w = Width::W8;
        let rs = ranges();
        for &a in &rs {
            for &b in &rs {
                let j = a.join(b, w);
                let m = a.meet(b, w);
                for x in values(a).chain(values(b)) {
                    assert!(within(j, x), "{a:?} {b:?} join {j:?}: {x}");
                }
                for x in values(a).filter(|&x| within(b, x)) {
                    let m = m.unwrap_or_else(|| panic!("{a:?} {b:?} meet is empty: {x}"));
                    assert!(within(m, x), "{a:?} {b:?} meet {m:?}: {x}");
                }
                if a.covers(b, w) || b.covers(a, w) {
                    continue;
                }
                let grown = a.join(b, w);
                let wide = widen_range(w, a, grown);
                for x in values(grown) {
                    assert!(within(wide, x), "{a:?} widened by {b:?} to {wide:?}: {x}");
                }
            }
        }
    }

    #[test]
    fn comparisons_decide_and_refine_soundly() {
        use CmpOp::*;
        let w = Width::W8;
        let rs = ranges();
        for op in [Eq, Ne, LtU, LeU, LtS, LeS] {
            for &a in &rs {
                for &b in &rs {
                    let decided = decide(op, w, a, b);
                    let refined = [true, false].map(|h| refine(op, w, a, b, h));
                    for x in values(a).step_by(3) {
                        for y in values(b).step_by(5) {
                            let holds = interp::cmp(op, w, x, y) == 1;
                            if let Some(d) = decided {
                                assert_eq!(d, holds, "{op:?} {a:?} {b:?}: {x} {y}");
                            }
                            let r = refined[usize::from(!holds)];
                            let (ra, rb) = r.unwrap_or_else(|| {
                                panic!("{op:?} {a:?} {b:?} {holds}: {x} {y} said impossible")
                            });
                            assert!(
                                within(ra, x) && within(rb, y),
                                "{op:?} {a:?} {b:?} {holds}: {x} {y}"
                            );
                        }
                    }
                }
            }
        }
    }

    fn compile(src: &str) -> Module {
        let (files, diags) = crate::load::load_mem(&[("main.spk", src)]);
        assert!(diags.is_empty(), "{diags:?}");
        let (program, diags) = crate::sema::check(&files);
        assert!(diags.is_empty(), "{diags:?}");
        crate::build::build(&files, &program)
    }

    fn same(src: &str, args: &[&[u16]]) -> (Module, String) {
        let m = compile(src);
        let mut o = m.clone();
        let report = optimize(&mut o, OptLevel::O2).to_string();
        o.verify().unwrap_or_else(|e| panic!("{e}\n{o}"));
        let main = m.fn_named("main").unwrap();
        for a in args {
            let mut before = Interp::new(&m, Trace::default()).unwrap();
            let mut after = Interp::new(&o, Trace::default()).unwrap();
            assert_eq!(before.call(main, a), after.call(main, a), "{a:?}\n{m}\n{o}");
        }
        (o, report)
    }

    fn traps(m: &Module) -> usize {
        m.fns
            .iter()
            .flat_map(|f| &f.blocks)
            .filter(|b| matches!(b.term, Term::Trap(_)))
            .count()
    }

    #[test]
    fn indexes_in_range_lose_their_checks() {
        let src = "u8 t[9];
            u16 w[300];
            u8 main(u8 x, u16 k) {
                u8 s = 0;
                for (u8 i = 0; i < 9; i++) { t[i] = i * x; }
                for (i8 j = 8; j >= 0; j--) { s += t[j]; }
                for (i8 k = 0; k < 5; k++) { s ^= t[k]; }
                for (u16 n = 0; n < 300; n++) { w[n] = n; }
                s += t[x & 7] + t[x % 9] + t[x >> 5];
                if (x < 9) { s += t[x]; }
                return s + t[x];
            }";
        let (o, report) = same(src, &[&[0, 0], &[8, 3], &[9, 0], &[200, 0]]);
        // Only the last index can be out of bounds.
        assert_eq!(traps(&o), 1, "{o}");
        assert!(report.contains("removed 8 array bounds checks"), "{report}");
        assert!(report.contains("signed comparisons unsigned"), "{report}");
    }

    #[test]
    fn impossible_branches_go() {
        let src = "u8 main(u8 x) {
                u8 r = 0;
                if (x < 10) {
                    if (x > 20) { r = 1; }
                    u16 y = (u16)x * 3;
                    if (y >= 30) { r = 2; }
                    switch (x & 3) { case 0: r += 4; case 1, 2, 3: r += 5; default: r = 99; }
                }
                return r;
            }";
        let (o, _) = same(src, &[&[0], &[3], &[9], &[10], &[255]]);
        let text = o.to_string();
        assert!(!text.contains("99"), "{o}");
        assert!(!text.contains("= 1\n") && !text.contains("= 2\n"), "{o}");
    }
}
