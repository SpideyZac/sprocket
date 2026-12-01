//! A static cost model for the IR: roughly how many bytes and machine cycles the code generator
//! spends on each instruction once register allocation has put its values in CPU registers.
//! Optimizations compare these estimates; they never decide what a program does.

use crate::ir::*;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Cost {
    pub bytes: u32,
    /// Machine cycles (one per 4 clock cycles).
    pub cycles: u32,
}

impl std::ops::Add for Cost {
    type Output = Cost;
    fn add(self, o: Cost) -> Cost {
        Cost {
            bytes: self.bytes + o.bytes,
            cycles: self.cycles + o.cycles,
        }
    }
}

impl std::ops::AddAssign for Cost {
    fn add_assign(&mut self, o: Cost) {
        *self = *self + o;
    }
}

impl std::iter::Sum for Cost {
    fn sum<I: Iterator<Item = Cost>>(iter: I) -> Cost {
        iter.fold(Cost::default(), |a, b| a + b)
    }
}

fn cost(bytes: u32, cycles: u32) -> Cost {
    Cost { bytes, cycles }
}

/// Loading a 32-bit runtime operand, calling the routine, and storing the result.
fn runtime(w: Width, cycles: u32) -> Cost {
    let n = w.bytes() as u32;
    cost(8 * n + 12, 8 * n + 12 + cycles)
}

fn width_of(f: &Function, o: Operand, default: Width) -> Width {
    match o {
        Operand::Reg(r) => f.vregs[r.0 as usize],
        Operand::Imm(_) => default,
    }
}

/// Setting `HL` to an address, plus one step per extra byte.
fn address(a: &Addr, bytes: u16) -> Cost {
    let base = match a.base {
        Base::Reg(_) => cost(2, 2),
        _ => cost(3, 3),
    };
    let steps = u32::from(bytes.saturating_sub(1));
    base + cost(steps, 2 * steps)
}

pub fn inst(f: &Function, inst: &Inst) -> Cost {
    let w = |r: VReg| f.vregs[r.0 as usize];
    match inst {
        Inst::Copy { dst, .. } | Inst::Conv { dst, .. } => {
            let n = w(*dst).bytes() as u32;
            cost(n, n)
        }
        Inst::Unary { dst, .. } => {
            let n = w(*dst).bytes() as u32;
            cost(4 * n, 4 * n)
        }
        Inst::Binary { op, dst, b, .. } => {
            let width = w(*dst);
            let n = width.bytes() as u32;
            match op {
                BinOp::Add | BinOp::Sub | BinOp::And | BinOp::Or | BinOp::Xor => cost(3 * n, 3 * n),
                BinOp::Shl | BinOp::ShrU | BinOp::ShrS => match b {
                    Operand::Imm(k) => {
                        let k = u32::from((*k).min(width.bits() as u16));
                        cost(2 * k * n + 2, 2 * k * n + 2)
                    }
                    Operand::Reg(_) => runtime(width, 100),
                },
                BinOp::Mul | BinOp::FixMul(_) => runtime(width, 400),
                _ => runtime(width, 900),
            }
        }
        Inst::Cmp { width, .. } => {
            let n = width.bytes() as u32;
            cost(3 * n + 4, 3 * n + 4)
        }
        Inst::AddrOf { dst, .. } => {
            let n = w(*dst).bytes() as u32;
            cost(3 + n, 3 + n)
        }
        Inst::Load { dst, addr, .. } => {
            let n = w(*dst).bytes();
            address(addr, n) + cost(u32::from(n), 2 * u32::from(n))
        }
        Inst::Store { width, addr, .. } => {
            let n = width.bytes();
            address(addr, n) + cost(u32::from(n), 2 * u32::from(n))
        }
        Inst::MemCopy { dst, src, len, .. } => {
            address(dst, 1) + address(src, 1) + cost(8, 12 + 10 * u32::from(*len))
        }
        Inst::MemSet { dst, len, .. } => address(dst, 1) + cost(8, 12 + 8 * u32::from(*len)),
        Inst::Call { args, dst, .. } => {
            let mut c = cost(3, 6);
            for a in args {
                c += match a {
                    Arg::Value(o) => {
                        let n = width_of(f, *o, Width::W8).bytes() as u32;
                        cost(4 * n, 5 * n)
                    }
                    Arg::Mem(a) => address(a, 1) + cost(9, 30),
                };
            }
            c + match dst {
                None => Cost::default(),
                Some(Dest::Reg(r)) => cost(w(*r).bytes() as u32, w(*r).bytes() as u32),
                Some(Dest::Mem(a)) => address(a, 1) + cost(11, 40),
            }
        }
        Inst::Halt => cost(2, 2),
        Inst::SetIme(_) => cost(1, 1),
        Inst::OamDma(_) => cost(12, 175),
        Inst::Save => cost(3, 6),
        Inst::Pos(_) => cost(0, 0),
    }
}

pub fn term(f: &Function, term: &Term) -> Cost {
    match term {
        Term::Jump(_) => cost(2, 3),
        Term::Branch { .. } => cost(4, 4),
        Term::Switch { width, cases, .. } => {
            let per = if *width == Width::W8 { 4 } else { 8 };
            cost(2 + per * cases.len() as u32, 2 + per * cases.len() as u32)
        }
        Term::Return(None) => cost(1, 4),
        Term::Return(Some(RetVal::Value(o))) => {
            let n = width_of(f, *o, Width::W8).bytes() as u32;
            cost(1 + n, 4 + n)
        }
        Term::Return(Some(RetVal::Mem(a))) => address(a, 1) + cost(10, 40),
        Term::Trap(_) => cost(3, 4),
    }
}

/// The whole function: every instruction once.
pub fn function(f: &Function) -> Cost {
    f.blocks
        .iter()
        .map(|b| b.insts.iter().map(|i| inst(f, i)).sum::<Cost>() + term(f, &b.term))
        .sum()
}

/// What a call costs beyond the callee's own code, so what inlining it saves: the call and
/// `ret`, writing value arguments to the callee's memory and reading them back there, and
/// fetching the result. Block arguments are copied either way.
pub fn call_overhead(caller: &Function, call: &Inst) -> Cost {
    let Inst::Call { args, dst, .. } = call else {
        return Cost::default();
    };
    let mut c = cost(4, 10);
    for a in args {
        if let Arg::Value(o) = a {
            let n = width_of(caller, *o, Width::W8).bytes() as u32;
            c += cost(5 * n, 7 * n);
        }
    }
    c + match dst {
        None => Cost::default(),
        Some(Dest::Reg(r)) => {
            let n = caller.vregs[r.0 as usize].bytes() as u32;
            cost(n, n)
        }
        Some(Dest::Mem(a)) => address(a, 1) + cost(11, 40),
    }
}
