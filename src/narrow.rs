//! Narrowing for `-O2` and above: a 16-bit register whose every value fits in a byte becomes an
//! 8-bit one, so its arithmetic, copies, and comparisons take one byte instead of two.
//!
//! Value ranges prove each write of the register is at most 255. Its writes then compute the low
//! byte only: adding, subtracting, multiplying, the bitwise operations, and shifting left give
//! the same low byte from the operands' low bytes alone, and the high byte is zero by the range.
//! Shifting right and dividing need operands that fit in a byte too, and as those cannot be
//! negative, their signed forms become unsigned ones. Reads that need 16 bits get the value
//! zero-extended first; a register is narrowed only when that costs no more extensions than it
//! has writes.

use crate::ir::*;
use crate::opt::Report;
use crate::range::{self, Range};

/// Whether `inst`, which writes a 16-bit register, can compute its low byte alone with the
/// operand ranges in `state`.
fn narrowable(f: &Function, inst: &Inst, state: &range::State) -> bool {
    let byte = |o: Operand| range::get(f, state, o, Width::W16).unsigned().1 <= 0xFF;
    match *inst {
        Inst::Copy { .. } | Inst::Conv { .. } => true,
        Inst::Binary { op, a, b, .. } => match op {
            BinOp::Add
            | BinOp::Sub
            | BinOp::Mul
            | BinOp::And
            | BinOp::Or
            | BinOp::Xor
            | BinOp::Shl => true,
            BinOp::ShrU | BinOp::ShrS => byte(a),
            BinOp::DivU | BinOp::RemU | BinOp::DivS | BinOp::RemS => byte(a) && byte(b),
            BinOp::FixMul(_) | BinOp::FixDiv(_) => false,
        },
        _ => false,
    }
}

fn is_shift(inst: &Inst) -> bool {
    matches!(
        inst,
        Inst::Binary {
            op: BinOp::Shl | BinOp::ShrU | BinOp::ShrS,
            ..
        }
    )
}

/// Whether `o` reads as 8 bits without an extension once `set` is narrowed.
fn fits(f: &Function, o: Operand, set: &[bool]) -> bool {
    match o {
        Operand::Imm(v) => v <= 0xFF,
        Operand::Reg(r) => set[r.0 as usize] || f.vregs[r.0 as usize] == Width::W8,
    }
}

/// How many extensions a read of a narrowed register in `inst` costs: 0 when the instruction
/// can take the byte as it is.
fn extensions(f: &Function, inst: &Inst, set: &[bool]) -> u32 {
    let narrowed = |r: VReg| set[r.0 as usize];
    if inst.def().is_some_and(narrowed) {
        return 0;
    }
    match inst {
        Inst::Conv {
            op: Conv::Trunc, ..
        }
        | Inst::Copy { .. } => 0,
        Inst::Cmp {
            width: Width::W16,
            a,
            b,
            ..
        } if fits(f, *a, set) && fits(f, *b, set) => 0,
        _ => {
            let shift = is_shift(inst);
            let mut n = 0;
            let mut copy = inst.clone();
            for (i, o) in copy.operands_mut().into_iter().enumerate() {
                if let Operand::Reg(r) = o
                    && narrowed(*r)
                    && !(shift && i == 1)
                {
                    n += 1;
                }
            }
            for a in copy.addrs_mut() {
                if let Base::Reg(r) = a.base
                    && narrowed(r)
                {
                    n += 1;
                }
            }
            n
        }
    }
}

/// Narrows what it can; returns whether anything changed.
pub fn run(f: &mut Function, report: &mut Report) -> bool {
    let n = f.vregs.len();
    let mut set: Vec<bool> = f.vregs.iter().map(|w| *w == Width::W16).collect();
    for p in &f.params {
        if let Param::Reg(r) = p {
            set[r.0 as usize] = false;
        }
    }
    for r in f.live_in_entry().iter() {
        set[r.0 as usize] = false;
    }
    let mut writes = vec![0u32; n];
    for (block, entry) in f.blocks.iter().zip(range::analyze(f)) {
        let Some(mut state) = entry else {
            for d in block.insts.iter().filter_map(Inst::def) {
                set[d.0 as usize] = false;
            }
            continue;
        };
        for inst in &block.insts {
            let def = inst.def();
            if let Some(d) = def
                && set[d.0 as usize]
                && !narrowable(f, inst, &state)
            {
                set[d.0 as usize] = false;
            }
            range::transfer(f, inst, &mut state);
            if let Some(d) = def {
                writes[d.0 as usize] += 1;
                let fits = state[d.0 as usize].is_some_and(|r: Range| r.unsigned().1 <= 0xFF);
                if !fits {
                    set[d.0 as usize] = false;
                }
            }
        }
    }
    // Drop registers whose reads would need more extensions than they have writes, until the
    // choice settles: dropping one can make another's reads cost more.
    loop {
        let mut cost = vec![0u32; n];
        for block in &f.blocks {
            for inst in &block.insts {
                let mut seen = Vec::new();
                for u in inst.uses() {
                    if set[u.0 as usize] && !seen.contains(&u) {
                        seen.push(u);
                    }
                }
                if !seen.is_empty() {
                    let k = extensions(f, inst, &set);
                    for u in seen {
                        cost[u.0 as usize] += k;
                    }
                }
            }
            for u in block.term.uses() {
                if set[u.0 as usize] && !matches!(block.term, Term::Switch { .. }) {
                    cost[u.0 as usize] += 1;
                }
            }
        }
        let mut dropped = false;
        for r in 0..n {
            if set[r] && cost[r] > writes[r] {
                set[r] = false;
                dropped = true;
            }
        }
        if !dropped {
            break;
        }
    }
    let count = set.iter().filter(|&&s| s).count();
    if count == 0 {
        return false;
    }
    for b in 0..f.blocks.len() {
        let insts = std::mem::take(&mut f.blocks[b].insts);
        let mut out = Vec::with_capacity(insts.len());
        for inst in insts {
            let inst = rewrite(f, inst, &set, &mut out);
            out.push(inst);
        }
        let mut term = f.blocks[b].term.clone();
        match &mut term {
            Term::Switch {
                width,
                value: Operand::Reg(r),
                cases,
                ..
            } if set[r.0 as usize] => {
                *width = Width::W8;
                cases.retain(|c| c.0 <= 0xFF);
            }
            Term::Return(Some(RetVal::Value(o))) => *o = extend(f, *o, &set, &mut out),
            Term::Return(Some(RetVal::Mem(a))) => base(f, a, &set, &mut out),
            _ => {}
        }
        f.blocks[b].insts = out;
        f.blocks[b].term = term;
    }
    for (w, s) in f.vregs.iter_mut().zip(&set) {
        if *s {
            *w = Width::W8;
        }
    }
    report.note(
        &f.name,
        format!("narrowed {count} 16-bit values to 8 bits: they never pass 255"),
    );
    true
}

/// A new register of width `w`.
fn temp(f: &mut Function, w: Width) -> VReg {
    f.vregs.push(w);
    VReg(f.vregs.len() as u32 - 1)
}

/// `o` as 8 bits, for an operand of a narrowed write. Its value fits in a byte there.
fn shrink(f: &mut Function, o: Operand, set: &[bool], out: &mut Vec<Inst>) -> Operand {
    match o {
        Operand::Imm(v) => Operand::Imm(v & 0xFF),
        Operand::Reg(r) if set[r.0 as usize] || f.vregs[r.0 as usize] == Width::W8 => o,
        Operand::Reg(r) => {
            let t = temp(f, Width::W8);
            out.push(Inst::Conv {
                op: Conv::Trunc,
                dst: t,
                src: Operand::Reg(r),
            });
            Operand::Reg(t)
        }
    }
}

/// `o` as 16 bits, for a read that needs them.
fn extend(f: &mut Function, o: Operand, set: &[bool], out: &mut Vec<Inst>) -> Operand {
    match o {
        Operand::Reg(r) if set[r.0 as usize] => {
            let t = temp(f, Width::W16);
            out.push(Inst::Conv {
                op: Conv::Zext,
                dst: t,
                src: o,
            });
            Operand::Reg(t)
        }
        _ => o,
    }
}

fn base(f: &mut Function, a: &mut Addr, set: &[bool], out: &mut Vec<Inst>) {
    if let Base::Reg(r) = a.base
        && set[r.0 as usize]
        && let Operand::Reg(t) = extend(f, Operand::Reg(r), set, out)
    {
        a.base = Base::Reg(t);
    }
}

fn unsigned(op: BinOp) -> BinOp {
    match op {
        BinOp::ShrS => BinOp::ShrU,
        BinOp::DivS => BinOp::DivU,
        BinOp::RemS => BinOp::RemU,
        op => op,
    }
}

/// `inst` with narrowed registers in place; extensions and truncations it needs go to `out`.
fn rewrite(f: &mut Function, inst: Inst, set: &[bool], out: &mut Vec<Inst>) -> Inst {
    let narrowed = |r: VReg| set[r.0 as usize];
    if let Some(d) = inst.def()
        && narrowed(d)
    {
        return match inst {
            Inst::Copy { dst, src } => Inst::Copy {
                dst,
                src: shrink(f, src, set, out),
            },
            Inst::Conv { dst, src, .. } => Inst::Copy { dst, src },
            Inst::Binary { op, dst, a, b } => {
                let a = shrink(f, a, set, out);
                let b = if is_shift(&inst) {
                    b
                } else {
                    shrink(f, b, set, out)
                };
                Inst::Binary {
                    op: unsigned(op),
                    dst,
                    a,
                    b,
                }
            }
            _ => unreachable!("only narrowable writes are narrowed"),
        };
    }
    match inst {
        Inst::Conv {
            op: Conv::Trunc,
            dst,
            src: src @ Operand::Reg(r),
        } if narrowed(r) => Inst::Copy { dst, src },
        Inst::Copy {
            dst,
            src: src @ Operand::Reg(r),
        } if narrowed(r) => Inst::Conv {
            op: Conv::Zext,
            dst,
            src,
        },
        Inst::Cmp {
            op,
            width: Width::W16,
            dst,
            a,
            b,
        } if fits(f, a, set)
            && fits(f, b, set)
            && (a.reg().is_some_and(narrowed) || b.reg().is_some_and(narrowed)) =>
        {
            // Both sides are below 0x100, so a signed comparison reads them as unsigned.
            let op = match op {
                CmpOp::LtS => CmpOp::LtU,
                CmpOp::LeS => CmpOp::LeU,
                op => op,
            };
            let a = shrink(f, a, set, out);
            let b = shrink(f, b, set, out);
            Inst::Cmp {
                op,
                width: Width::W8,
                dst,
                a,
                b,
            }
        }
        mut inst => {
            let shift = is_shift(&inst);
            let mut ops: Vec<Operand> = inst.operands_mut().into_iter().map(|o| *o).collect();
            for (i, o) in ops.iter_mut().enumerate() {
                if !(shift && i == 1) {
                    *o = extend(f, *o, set, out);
                }
            }
            for (slot, o) in inst.operands_mut().into_iter().zip(ops) {
                *slot = o;
            }
            let mut addrs: Vec<Addr> = inst.addrs_mut().into_iter().map(|a| *a).collect();
            for a in &mut addrs {
                base(f, a, set, out);
            }
            for (slot, a) in inst.addrs_mut().into_iter().zip(addrs) {
                *slot = a;
            }
            inst
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::interp::{Interp, Trace};
    use crate::ir::*;
    use crate::opt::{OptLevel, optimize};

    fn same(src: &str, args: &[&[u16]]) -> (Module, String) {
        let (files, diags) = crate::load::load_mem(&[("main.spk", src)]);
        assert!(diags.is_empty(), "{diags:?}");
        let (program, diags) = crate::sema::check(&files);
        assert!(diags.is_empty(), "{diags:?}");
        let m = crate::build::build(&files, &program);
        let mut o = m.clone();
        let report = optimize(&mut o, OptLevel::O2).to_string();
        o.verify().unwrap_or_else(|e| panic!("{e}\n{o}"));
        let main = m.fn_named("main").unwrap();
        for a in args {
            let mut before = Interp::new(&m, Trace::default()).unwrap();
            let mut after = Interp::new(&o, Trace::default()).unwrap();
            assert_eq!(before.call(main, a), after.call(main, a), "{a:?}\n{m}\n{o}");
            for g in 0..m.globals.len() {
                assert_eq!(before.global(GlobalId(g)), after.global(GlobalId(g)), "{o}");
            }
        }
        (o, report)
    }

    #[test]
    fn small_sixteen_bit_values_become_bytes() {
        let src = "u16 out[40];
            i16 signed[4];
            u16 main(u8 x) {
                u16 total = 0;
                for (u16 i = 0; i < 40; i++) {
                    u16 v = (i * 5 + x) & 0xFF;
                    out[i] = v >> 1;
                    total += v / 3 + v % 7;
                }
                for (i16 k = 3; k >= 0; k--) { signed[k] = k * 9 - 1; }
                u16 m = x;
                if (m > 100) { m = 100; }
                switch (m) { case 7: total += 1; case 300: total += 2; default: total += m; }
                return total + (m << 2);
            }";
        let (o, report) = same(src, &[&[0], &[7], &[99], &[255]]);
        assert!(report.contains("narrowed"), "{report}");
        let text = o.to_string();
        assert!(
            !text.contains("LtU.16") && !text.contains("switch.16"),
            "{o}"
        );
    }
}
