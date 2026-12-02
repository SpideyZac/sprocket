//! Gives every virtual register a home: a CPU register (`B`, `C`, `D`, `E`, or the pairs `BC` and
//! `DE`) or bytes in its function's static frame.
//!
//! Registers that are never live at the same time share a home. A copy's source and destination
//! are merged first when they never conflict, so the copy disappears. The busiest registers,
//! counting uses in loops more, get CPU registers; the rest share frame bytes.
//!
//! The code generator keeps `A`, `H`, and `L` for itself. An instruction that may clobber the
//! other CPU registers (a call, a runtime routine, a block copy) must read its operands before
//! it does, and finds its address bases in memory; a register live across it lives in memory.
//! Parameters live in memory, where the caller writes them.

use crate::ir::*;
use crate::sm83::R8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Home {
    /// Offset in the frame's register area.
    Mem(u16),
    R8(R8),
    /// A register pair, as (low, high): `BC` is `(C, B)`.
    Pair(R8, R8),
}

pub struct Alloc {
    pub homes: Vec<Home>,
    /// Bytes of frame the memory homes take.
    pub size: u16,
}

/// Every register its own bytes, in order: for `-O0`.
pub fn naive(f: &Function) -> Alloc {
    let mut size = 0;
    let homes = f
        .vregs
        .iter()
        .map(|w| {
            size += w.bytes();
            Home::Mem(size - w.bytes())
        })
        .collect();
    Alloc { homes, size }
}

const BYTES: [R8; 4] = [R8::B, R8::C, R8::D, R8::E];
const PAIRS: [(R8, R8); 2] = [(R8::C, R8::B), (R8::E, R8::D)];

fn mask(h: Home) -> u8 {
    let bit = |r: R8| 1 << BYTES.iter().position(|&b| b == r).expect("allocatable");
    match h {
        Home::Mem(_) => 0,
        Home::R8(r) => bit(r),
        Home::Pair(lo, hi) => bit(lo) | bit(hi),
    }
}

/// Address bases of an instruction.
fn bases(inst: &Inst) -> Vec<VReg> {
    let mut out = Vec::new();
    match inst {
        Inst::AddrOf { addr, .. } | Inst::Load { addr, .. } | Inst::Store { addr, .. } => {
            out.extend(addr.reg())
        }
        Inst::MemCopy { dst, src, .. } => {
            out.extend(dst.reg());
            out.extend(src.reg());
        }
        Inst::MemSet { dst, .. } => out.extend(dst.reg()),
        Inst::Call { args, dst, .. } => {
            for a in args {
                if let Arg::Mem(a) = a {
                    out.extend(a.reg());
                }
            }
            if let Some(Dest::Mem(a)) = dst {
                out.extend(a.reg());
            }
        }
        _ => {}
    }
    out
}

/// Loop nesting depth of each block.
pub(crate) fn loop_depth(f: &Function) -> Vec<u32> {
    let n = f.blocks.len();
    let preds = f.preds();
    let mut depth = vec![0; n];
    let mut state = vec![0u8; n]; // 0 unvisited, 1 on the DFS stack, 2 done
    let mut stack = vec![(0usize, 0usize)];
    state[0] = 1;
    let mut back = Vec::new();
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
                1 => back.push((b, s)),
                _ => {}
            }
        } else {
            state[b] = 2;
            stack.pop();
        }
    }
    for (tail, head) in back {
        let mut body = vec![false; n];
        body[head] = true;
        let mut work = vec![tail];
        while let Some(b) = work.pop() {
            if !body[b] {
                body[b] = true;
                work.extend(&preds[b]);
            }
        }
        for (d, inside) in depth.iter_mut().zip(body) {
            *d += u32::from(inside);
        }
    }
    depth
}

/// Allocates homes, the registers used most in the heaviest blocks first (`weights`, from
/// [`crate::freq::weights`]). `clobbers` tells which instructions may change `B` to `E`.
pub fn allocate(f: &Function, weights: &[u64], clobbers: impl Fn(&Inst) -> bool) -> Alloc {
    let n = f.vregs.len();
    // `hard`: both values are needed at once. `soft`: a result and an operand of one
    // instruction, which may write its result before it finishes reading its operands. That is
    // harmless when both share one home exactly, but not when their homes partly overlap.
    let mut hard = vec![RegSet::new(n); n];
    let mut soft = vec![RegSet::new(n); n];
    let edge = |adj: &mut Vec<RegSet>, a: VReg, b: VReg| {
        if a != b {
            adj[a.0 as usize].insert(b);
            adj[b.0 as usize].insert(a);
        }
    };
    let mut memory = vec![false; n];
    let mut weight = vec![0u64; n];
    for (block, (out, &w)) in f.blocks.iter().zip(f.live_out().into_iter().zip(weights)) {
        let mut live = out;
        for r in block.term.uses() {
            weight[r.0 as usize] += w;
        }
        step_back_term(&block.term, &mut live);
        for inst in block.insts.iter().rev() {
            let def = inst.def();
            if clobbers(inst) {
                for r in live.iter().filter(|&r| Some(r) != def) {
                    memory[r.0 as usize] = true;
                }
                for r in bases(inst) {
                    memory[r.0 as usize] = true;
                }
            }
            if let Some(d) = def {
                weight[d.0 as usize] += w;
                let src = match inst {
                    Inst::Copy {
                        src: Operand::Reg(s),
                        ..
                    } => Some(*s),
                    _ => None,
                };
                for r in live.iter().filter(|&r| Some(r) != src) {
                    edge(&mut hard, d, r);
                }
                if src.is_none() {
                    for u in inst.uses() {
                        edge(&mut soft, d, u);
                    }
                }
            }
            for u in inst.uses() {
                weight[u.0 as usize] += w;
            }
            step_back(inst, &mut live);
        }
    }
    // The caller writes every parameter before the call, so they all conflict, and with
    // anything else live on entry.
    let mut entry: Vec<VReg> = f.live_in_entry().iter().collect();
    for p in &f.params {
        if let Param::Reg(r) = p {
            memory[r.0 as usize] = true;
            if !entry.contains(r) {
                entry.push(*r);
            }
        }
    }
    for (i, &a) in entry.iter().enumerate() {
        for &b in &entry[i + 1..] {
            edge(&mut hard, a, b);
        }
    }

    // Merge values into classes that share a home, each named by its first member: a copy's
    // source and destination, then a result and the operand it is computed from.
    let mut pairs = Vec::new();
    for inst in f.blocks.iter().flat_map(|b| &b.insts) {
        if let Inst::Copy {
            dst,
            src: Operand::Reg(s),
        } = inst
        {
            pairs.push((*dst, *s));
        }
    }
    for inst in f.blocks.iter().flat_map(|b| &b.insts) {
        match inst {
            Inst::Unary {
                dst,
                src: Operand::Reg(s),
                ..
            } => pairs.push((*dst, *s)),
            Inst::Binary { op, dst, a, b } if !clobbers(inst) => {
                if let Operand::Reg(a) = a {
                    pairs.push((*dst, *a));
                }
                if let (BinOp::Add | BinOp::And | BinOp::Or | BinOp::Xor, Operand::Reg(b)) = (op, b)
                {
                    pairs.push((*dst, *b));
                }
            }
            _ => {}
        }
    }
    let mut class: Vec<usize> = (0..n).collect();
    let mut members: Vec<Vec<usize>> = (0..n).map(|r| vec![r]).collect();
    let mut class_hard = hard;
    let mut class_soft = soft;
    for (x, y) in pairs {
        let (a, b) = (class[x.0 as usize], class[y.0 as usize]);
        if a == b
            || members[b]
                .iter()
                .any(|&m| class_hard[a].contains(VReg(m as u32)))
        {
            continue;
        }
        let (keep, gone) = (a.min(b), a.max(b));
        for m in std::mem::take(&mut members[gone]) {
            class[m] = keep;
            members[keep].push(m);
        }
        let moved = class_hard[gone].clone();
        class_hard[keep].union(&moved);
        let moved = class_soft[gone].clone();
        class_soft[keep].union(&moved);
        memory[keep] |= memory[gone];
        weight[keep] += weight[gone];
    }
    let roots: Vec<usize> = (0..n).filter(|&r| class[r] == r).collect();
    let neighbors = |root: usize| {
        let mut out: Vec<usize> = class_hard[root]
            .iter()
            .chain(class_soft[root].iter())
            .map(|r| class[r.0 as usize])
            .filter(|&c| c != root)
            .collect();
        out.sort_unstable();
        out.dedup();
        out
    };

    let mut home: Vec<Option<Home>> = vec![None; n];
    let mut order: Vec<usize> = roots.iter().copied().filter(|&r| !memory[r]).collect();
    order.sort_by_key(|&r| (std::cmp::Reverse(weight[r]), r));
    for &r in &order {
        let taken = neighbors(r)
            .into_iter()
            .filter_map(|c| home[c])
            .fold(0, |m, h| m | mask(h));
        let choice = match f.vregs[r] {
            Width::W8 => BYTES
                .iter()
                .map(|&b| Home::R8(b))
                .find(|&h| mask(h) & taken == 0),
            Width::W16 => PAIRS
                .iter()
                .map(|&(lo, hi)| Home::Pair(lo, hi))
                .find(|&h| mask(h) & taken == 0),
        };
        home[r] = choice;
    }
    let mut placed: Vec<(usize, u16, u16)> = Vec::new();
    let mut rest: Vec<usize> = roots.into_iter().filter(|&r| home[r].is_none()).collect();
    rest.sort_by_key(|&r| (std::cmp::Reverse(f.vregs[r].bytes()), r));
    let mut size = 0;
    for r in rest {
        let len = f.vregs[r].bytes();
        let near = neighbors(r);
        let mut at = 0;
        while let Some(&(_, _, e)) = placed
            .iter()
            .find(|&&(c, s, e)| near.contains(&c) && s < at + len && at < e)
        {
            at = e;
        }
        placed.push((r, at, at + len));
        size = size.max(at + len);
        home[r] = Some(Home::Mem(at));
    }
    let homes = (0..n)
        .map(|r| home[class[r]].expect("every class has a home"))
        .collect();
    Alloc { homes, size }
}
