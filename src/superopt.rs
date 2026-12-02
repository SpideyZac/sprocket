//! The superoptimizer: an offline search for the shortest and fastest instruction sequences
//! that do what short runs of register instructions do, and the peephole rules it found.
//!
//! [`mine`] collects the runs compiled programs use most, with what is dead after each run (the
//! registers and flags written before they are read again). [`search`] tries every sequence of
//! up to two register instructions that is smaller and no slower, or faster and no bigger, on
//! test inputs, and proves the best that pass on every input that can matter: all values of the
//! registers and flags either sequence reads, or that are live and either one writes. It then
//! drops what the rule needs dead to as little as still proves. `sprk superopt` runs both and
//! prints the rule table, which lives in `rules.rs`; [`apply`] rewrites code with it, where the
//! code after a match shows that what the rule needs dead is.
//!
//! Instructions are modeled exactly ([`exec`]), and the model is checked against the
//! emulator's CPU. Only registers and flags are involved: memory, the stack, and control flow
//! never are, so a rewrite cannot change what the program reads or writes outside the CPU.

use std::collections::HashMap;

use crate::codegen::{Item, Listing};
use crate::sm83::{Alu, Op, R8, R16, Rot};

/// Registers `B C D E H L`, the flags, and `A`: indexed like [`R8`], with the flags where
/// `[hl]` would be.
pub type Regs = [u8; 8];

const F: usize = 6;
const A: usize = 7;

/// A set of registers and flags: bit `i` for register `i` (not 6), bits 8 to 11 for flags `Z`,
/// `N`, `H`, and `C`.
pub type Units = u16;

pub const ZF: Units = 1 << 8;
pub const NF: Units = 1 << 9;
pub const HF: Units = 1 << 10;
pub const CF: Units = 1 << 11;
const FLAGS: Units = ZF | NF | HF | CF;
const REGS: Units = 0xBF;
pub const ALL: Units = REGS | FLAGS;

/// A rewrite: `find`, when what `dead` holds is dead after it, does what `with` does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rule {
    pub find: &'static [Op],
    pub with: &'static [Op],
    pub dead: Units,
}

fn unit(r: R8) -> Units {
    debug_assert!(r != R8::HlInd);
    1 << (r as u16)
}

fn pair(p: R16) -> Option<(usize, usize)> {
    match p {
        R16::Bc => Some((0, 1)),
        R16::De => Some((2, 3)),
        R16::Hl => Some((4, 5)),
        R16::Sp => None,
    }
}

fn pair_units(p: R16) -> Units {
    pair(p).map_or(0, |(h, l)| 1 << h | 1 << l)
}

/// Whether [`exec`] models `op`: it reads and writes only registers and flags.
pub fn supported(op: &Op) -> bool {
    use Op::*;
    match *op {
        Ld(d, s) => d != R8::HlInd && s != R8::HlInd,
        LdI(r, _)
        | Arith(_, r)
        | Inc(r)
        | Dec(r)
        | Cb(_, r)
        | Bit(_, r)
        | Res(_, r)
        | Set(_, r) => r != R8::HlInd,
        ArithI(..) | Rlca | Rrca | Rla | Rra | Daa | Cpl | Scf | Ccf => true,
        Inc16(p) | Dec16(p) | AddHl(p) => p != R16::Sp,
        _ => false,
    }
}

fn flag(s: &Regs, f: Units) -> bool {
    s[F] & flag_bit(f) != 0
}

fn flag_bit(f: Units) -> u8 {
    match f {
        ZF => 0x80,
        NF => 0x40,
        HF => 0x20,
        _ => 0x10,
    }
}

/// Sets the flags given; `None` leaves one as it is.
fn set_flags(s: &mut Regs, z: Option<bool>, n: Option<bool>, h: Option<bool>, c: Option<bool>) {
    for (f, v) in [(ZF, z), (NF, n), (HF, h), (CF, c)] {
        if let Some(v) = v {
            if v {
                s[F] |= flag_bit(f);
            } else {
                s[F] &= !flag_bit(f);
            }
        }
    }
}

fn alu(s: &mut Regs, op: Alu, v: u8) {
    let a = s[A];
    let cy = u8::from(flag(s, CF));
    let (r, h, c, n) = match op {
        Alu::Add => {
            let r = u16::from(a) + u16::from(v);
            (r as u8, (a & 0xF) + (v & 0xF) > 0xF, r > 0xFF, false)
        }
        Alu::Adc => {
            let r = u16::from(a) + u16::from(v) + u16::from(cy);
            (r as u8, (a & 0xF) + (v & 0xF) + cy > 0xF, r > 0xFF, false)
        }
        Alu::Sub | Alu::Cp => (a.wrapping_sub(v), (a & 0xF) < (v & 0xF), a < v, true),
        Alu::Sbc => (
            a.wrapping_sub(v).wrapping_sub(cy),
            (a & 0xF) < (v & 0xF) + cy,
            u16::from(a) < u16::from(v) + u16::from(cy),
            true,
        ),
        Alu::And => (a & v, true, false, false),
        Alu::Xor => (a ^ v, false, false, false),
        Alu::Or => (a | v, false, false, false),
    };
    set_flags(s, Some(r == 0), Some(n), Some(h), Some(c));
    if op != Alu::Cp {
        s[A] = r;
    }
}

/// A rotate or shift of `v`: the result and the carry out.
fn rotate(rot: Rot, v: u8, cy: bool) -> (u8, bool) {
    let cy = u8::from(cy);
    match rot {
        Rot::Rlc => (v.rotate_left(1), v & 0x80 != 0),
        Rot::Rrc => (v.rotate_right(1), v & 1 != 0),
        Rot::Rl => (v << 1 | cy, v & 0x80 != 0),
        Rot::Rr => (v >> 1 | cy << 7, v & 1 != 0),
        Rot::Sla => (v << 1, v & 0x80 != 0),
        Rot::Sra => (v >> 1 | (v & 0x80), v & 1 != 0),
        Rot::Swap => (v.rotate_left(4), false),
        Rot::Srl => (v >> 1, v & 1 != 0),
    }
}

/// Runs `op`, which must be [`supported`].
pub fn exec(op: &Op, s: &mut Regs) {
    use Op::*;
    match *op {
        Ld(d, r) => s[d as usize] = s[r as usize],
        LdI(d, n) => s[d as usize] = n,
        Arith(op, r) => alu(s, op, s[r as usize]),
        ArithI(op, n) => alu(s, op, n),
        Inc(r) => {
            let v = s[r as usize];
            s[r as usize] = v.wrapping_add(1);
            set_flags(s, Some(v == 0xFF), Some(false), Some(v & 0xF == 0xF), None);
        }
        Dec(r) => {
            let v = s[r as usize];
            s[r as usize] = v.wrapping_sub(1);
            set_flags(s, Some(v == 1), Some(true), Some(v & 0xF == 0), None);
        }
        Inc16(p) | Dec16(p) => {
            let (h, l) = pair(p).expect("supported");
            let v = u16::from_be_bytes([s[h], s[l]]);
            let v = if matches!(op, Inc16(_)) {
                v.wrapping_add(1)
            } else {
                v.wrapping_sub(1)
            };
            [s[h], s[l]] = v.to_be_bytes();
        }
        AddHl(p) => {
            let (h, l) = pair(p).expect("supported");
            let hl = u16::from_be_bytes([s[4], s[5]]);
            let v = u16::from_be_bytes([s[h], s[l]]);
            let (r, c) = hl.overflowing_add(v);
            let half = (hl & 0xFFF) + (v & 0xFFF) > 0xFFF;
            [s[4], s[5]] = r.to_be_bytes();
            set_flags(s, None, Some(false), Some(half), Some(c));
        }
        Rlca | Rrca | Rla | Rra => {
            let rot = match op {
                Rlca => Rot::Rlc,
                Rrca => Rot::Rrc,
                Rla => Rot::Rl,
                _ => Rot::Rr,
            };
            let (r, c) = rotate(rot, s[A], flag(s, CF));
            s[A] = r;
            set_flags(s, Some(false), Some(false), Some(false), Some(c));
        }
        Cb(rot, r) => {
            let (v, c) = rotate(rot, s[r as usize], flag(s, CF));
            s[r as usize] = v;
            set_flags(s, Some(v == 0), Some(false), Some(false), Some(c));
        }
        Bit(b, r) => {
            let z = s[r as usize] & 1 << b == 0;
            set_flags(s, Some(z), Some(false), Some(true), None);
        }
        Res(b, r) => s[r as usize] &= !(1 << b),
        Set(b, r) => s[r as usize] |= 1 << b,
        Daa => {
            let mut a = s[A];
            let mut c = flag(s, CF);
            if !flag(s, NF) {
                if c || a > 0x99 {
                    a = a.wrapping_add(0x60);
                    c = true;
                }
                if flag(s, HF) || a & 0x0F > 0x09 {
                    a = a.wrapping_add(0x06);
                }
            } else {
                if c {
                    a = a.wrapping_sub(0x60);
                }
                if flag(s, HF) {
                    a = a.wrapping_sub(0x06);
                }
            }
            s[A] = a;
            set_flags(s, Some(a == 0), None, Some(false), Some(c));
        }
        Cpl => {
            s[A] = !s[A];
            set_flags(s, None, Some(true), Some(true), None);
        }
        Scf => set_flags(s, None, Some(false), Some(false), Some(true)),
        Ccf => {
            let c = flag(s, CF);
            set_flags(s, None, Some(false), Some(false), Some(!c));
        }
        _ => unreachable!("`{op}` is not modeled"),
    }
}

/// The registers and flags `op` reads and writes, or `None` when it may read anything: it
/// leaves the code, or is not known here.
pub fn effects(op: &Op) -> Option<(Units, Units)> {
    use Op::*;
    let a = unit(R8::A);
    let hl = pair_units(R16::Hl);
    let flags_of = |op: Alu| match op {
        Alu::Adc | Alu::Sbc => CF,
        _ => 0,
    };
    let reg = |r: R8| if r == R8::HlInd { hl } else { unit(r) };
    Some(match *op {
        Nop | Di | Ei | StSp(_) => (0, 0),
        Ld(R8::HlInd, r) => (hl | reg(r), 0),
        Ld(d, s) => (reg(s), unit(d)),
        LdI(R8::HlInd, _) => (hl, 0),
        LdI(d, _) => (0, unit(d)),
        Arith(Alu::Cp, r) => (a | reg(r), FLAGS),
        Arith(op, r) => (a | reg(r) | flags_of(op), a | FLAGS),
        ArithI(Alu::Cp, _) => (a, FLAGS),
        ArithI(op, _) => (a | flags_of(op), a | FLAGS),
        Inc(R8::HlInd) | Dec(R8::HlInd) => (hl, ZF | NF | HF),
        Inc(r) | Dec(r) => (unit(r), unit(r) | ZF | NF | HF),
        Inc16(p) | Dec16(p) => (pair_units(p), pair_units(p)),
        AddHl(p) => (hl | pair_units(p), hl | NF | HF | CF),
        Rlca | Rrca => (a, a | FLAGS),
        Rla | Rra => (a | CF, a | FLAGS),
        Cb(rot, r) => {
            let cy = if matches!(rot, Rot::Rl | Rot::Rr) {
                CF
            } else {
                0
            };
            let w = if r == R8::HlInd { 0 } else { unit(r) };
            (reg(r) | cy, w | FLAGS)
        }
        Bit(_, r) => (reg(r), ZF | NF | HF),
        Res(_, R8::HlInd) | Set(_, R8::HlInd) => (hl, 0),
        Res(_, r) | Set(_, r) => (unit(r), unit(r)),
        Daa => (a | NF | HF | CF, a | ZF | HF | CF),
        Cpl => (a, a | NF | HF),
        Scf | Ccf => (CF, NF | HF | CF),
        LdA(i) | StA(i) => {
            use crate::sm83::Ind;
            let (r, steps) = match i {
                Ind::Bc => (pair_units(R16::Bc), false),
                Ind::De => (pair_units(R16::De), false),
                Ind::HlInc | Ind::HlDec => (hl, true),
            };
            let stepped = if steps { hl } else { 0 };
            match op {
                LdA(_) => (r, a | stepped),
                _ => (r | a, stepped),
            }
        }
        LdAAbs(_) | LdhA(_) => (0, a),
        StAAbs(_) | SthA(_) => (a, 0),
        LdhAC => (unit(R8::C), a),
        SthCA => (unit(R8::C) | a, 0),
        Ld16(p, _) => (0, pair_units(p)),
        LdSpHl => (hl, 0),
        LdHlSp(_) => (0, hl | FLAGS),
        AddSp(_) => (0, FLAGS),
        _ => return None,
    })
}

/// What is dead given what the instructions after read and write, and `end`, what is dead
/// after them all; `None` for one stops the scan with everything still undecided counted live.
pub fn dead_after(next: impl IntoIterator<Item = Option<(Units, Units)>>, end: Units) -> Units {
    let mut dead = 0;
    let mut decided = 0;
    for e in next {
        let Some((reads, writes)) = e else {
            return dead;
        };
        decided |= reads & !decided;
        dead |= writes & !decided;
        decided |= writes;
        if decided == ALL {
            return dead;
        }
    }
    dead | end & !decided
}

/// Size in bytes and machine cycles.
pub fn cost(ops: &[Op]) -> (u32, u32) {
    ops.iter().fold((0, 0), |(b, c), op| {
        let mut bytes = Vec::new();
        op.encode(&|_| 0, &mut bytes);
        let t = crate::timing::decode(0, |a| bytes.get(usize::from(a)).copied().unwrap_or(0));
        (b + bytes.len() as u32, c + t.cycles)
    })
}

/// Every register and flag `ops` read or write.
fn touched(ops: &[Op]) -> (Units, Units) {
    ops.iter().fold((0, 0), |(r, w), op| {
        let (or, ow) = effects(op).expect("supported ops have effects");
        (r | or, w | ow)
    })
}

/// Whether `a` and `b` leave the same values in everything live (not in `dead`), from `s`.
fn agree(a: &[Op], b: &[Op], dead: Units, s: Regs) -> bool {
    let (mut x, mut y) = (s, s);
    for op in a {
        exec(op, &mut x);
    }
    for op in b {
        exec(op, &mut y);
    }
    same(&x, &y, !dead)
}

fn same(x: &Regs, y: &Regs, live: Units) -> bool {
    (0..8)
        .filter(|&i| i != F)
        .all(|i| live & 1 << i == 0 || x[i] == y[i])
        && [ZF, NF, HF, CF]
            .iter()
            .all(|&f| live & f == 0 || flag(x, f) == flag(y, f))
}

/// The most input bits a proof enumerates.
const PROOF_BITS: u32 = 20;

/// Whether `a` and `b` agree on every input that can matter, or `None` when too many inputs
/// matter to try them all.
pub fn prove(a: &[Op], b: &[Op], dead: Units) -> Option<bool> {
    let (ra, wa) = touched(a);
    let (rb, wb) = touched(b);
    let inputs = ra | rb | ((wa | wb) & !dead);
    let regs: Vec<usize> = (0..8).filter(|&i| i != F && inputs & 1 << i != 0).collect();
    let flags: Vec<Units> = [ZF, NF, HF, CF]
        .into_iter()
        .filter(|f| inputs & f != 0)
        .collect();
    let bits = 8 * regs.len() as u32 + flags.len() as u32;
    if bits > PROOF_BITS {
        return None;
    }
    for v in 0..1u32 << bits {
        let mut s: Regs = [0x5A; 8];
        s[F] = 0;
        for (k, &r) in regs.iter().enumerate() {
            s[r] = (v >> (8 * k)) as u8;
        }
        for (k, &f) in flags.iter().enumerate() {
            if v >> (8 * regs.len() + k) & 1 != 0 {
                s[F] |= flag_bit(f);
            }
        }
        if !agree(a, b, dead, s) {
            return Some(false);
        }
    }
    Some(true)
}

/// States to try candidates on before proving them.
fn samples() -> Vec<Regs> {
    let mut out = Vec::new();
    let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
    for i in 0..96 {
        let mut s = [0u8; 8];
        for r in s.iter_mut() {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            *r = match i % 6 {
                0 => [0, 1, 0x0F, 0x10, 0x7F, 0x80, 0xFE, 0xFF][(x % 8) as usize],
                _ => x as u8,
            };
        }
        s[F] &= 0xF0;
        out.push(s);
    }
    out
}

/// The instructions a search may use for `find`: on its registers and `A`, with its numbers
/// and 0, 1, and 255.
fn alphabet(find: &[Op]) -> Vec<Op> {
    use Op::*;
    let (r, w) = touched(find);
    let mut regs: Vec<R8> = [R8::B, R8::C, R8::D, R8::E, R8::H, R8::L, R8::A]
        .into_iter()
        .filter(|&x| (r | w) & unit(x) != 0 || x == R8::A)
        .collect();
    regs.dedup();
    let mut nums = vec![0u8, 1, 0xFF];
    for op in find {
        if let LdI(_, n) | ArithI(_, n) = *op {
            nums.push(n);
            nums.push(n.wrapping_add(1));
            nums.push(n.wrapping_sub(1));
        }
    }
    nums.sort_unstable();
    nums.dedup();
    let alus = [
        Alu::Add,
        Alu::Adc,
        Alu::Sub,
        Alu::Sbc,
        Alu::And,
        Alu::Xor,
        Alu::Or,
        Alu::Cp,
    ];
    let rots = [
        Rot::Rlc,
        Rot::Rrc,
        Rot::Rl,
        Rot::Rr,
        Rot::Sla,
        Rot::Sra,
        Rot::Swap,
        Rot::Srl,
    ];
    let mut out = vec![Rlca, Rrca, Rla, Rra, Daa, Cpl, Scf, Ccf];
    for &d in &regs {
        for &s in &regs {
            if d != s {
                out.push(Ld(d, s));
            }
        }
        for &n in &nums {
            out.push(LdI(d, n));
        }
        for alu in alus {
            out.push(Arith(alu, d));
        }
        out.push(Inc(d));
        out.push(Dec(d));
        for rot in rots {
            out.push(Cb(rot, d));
        }
        for b in 0..8 {
            out.extend([Bit(b, d), Res(b, d), Set(b, d)]);
        }
    }
    for alu in alus {
        for &n in &nums {
            out.push(ArithI(alu, n));
        }
    }
    for p in [R16::Bc, R16::De, R16::Hl] {
        let (h, l) = pair(p).expect("not SP");
        let has = |i: usize| regs.iter().any(|&x| x as usize == i);
        if has(h) && has(l) {
            out.extend([Inc16(p), Dec16(p)]);
            if has(4) && has(5) {
                out.push(AddHl(p));
            }
        }
    }
    out
}

/// Whether cost `c` beats `t`: no bigger and no slower, and one of them less.
fn better(c: (u32, u32), t: (u32, u32)) -> bool {
    c.0 <= t.0 && c.1 <= t.1 && c != t
}

/// The best sequence of up to two instructions that does what `find` does when `dead` is dead
/// after it, proven, with the least of `dead` the proof needs; `None` if no sequence beats it.
pub fn search(find: &[Op], dead: Units) -> Option<(Vec<Op>, Units)> {
    if !find.iter().all(supported) {
        return None;
    }
    let target = cost(find);
    let samples = samples();
    let wanted: Vec<Regs> = samples
        .iter()
        .map(|&s| {
            let mut s = s;
            for op in find {
                exec(op, &mut s);
            }
            s
        })
        .collect();
    let passes = |cand: &[Op]| {
        samples.iter().zip(&wanted).all(|(&s, w)| {
            let mut s = s;
            for op in cand {
                exec(op, &mut s);
            }
            same(&s, w, !dead)
        })
    };
    let ops = alphabet(find);
    let costs: Vec<(u32, u32)> = ops.iter().map(|op| cost(&[*op])).collect();
    let mut cands: Vec<((u32, u32), Vec<Op>)> = vec![((0, 0), vec![])];
    for (i, op) in ops.iter().enumerate() {
        cands.push((costs[i], vec![*op]));
    }
    for (i, a) in ops.iter().enumerate() {
        for (j, b) in ops.iter().enumerate() {
            let c = (costs[i].0 + costs[j].0, costs[i].1 + costs[j].1);
            if better(c, target) {
                cands.push((c, vec![*a, *b]));
            }
        }
    }
    cands.retain(|(c, _)| better(*c, target));
    cands.sort_by_key(|(c, seq)| (*c, seq.len()));
    let found = cands
        .into_iter()
        .find(|(_, seq)| passes(seq) && prove(find, seq, dead) == Some(true))?
        .1;
    let mut need = dead;
    for bit in (0..12).map(|b| 1 << b).filter(|b| dead & b != 0) {
        if prove(find, &found, need & !bit) == Some(true) {
            need &= !bit;
        }
    }
    Some((found, need))
}

/// The runs of register instructions in a listing, each with what is dead after it, and how
/// often each appears: runs of `min..=max` instructions inside straight code.
pub fn mine(listing: &[Listing], min: usize, max: usize, out: &mut HashMap<(Vec<Op>, Units), u32>) {
    let mut code: Vec<Option<Op>> = Vec::new();
    let flush = |code: &mut Vec<Option<Op>>, out: &mut HashMap<(Vec<Op>, Units), u32>| {
        for start in 0..code.len() {
            for len in min..=max {
                let Some(window) = code.get(start..start + len) else {
                    break;
                };
                let Some(ops) = window
                    .iter()
                    .map(|o| o.filter(supported))
                    .collect::<Option<Vec<Op>>>()
                else {
                    break;
                };
                let rest = code[start + len..]
                    .iter()
                    .map(|o| o.as_ref().and_then(effects));
                *out.entry((ops, dead_after(rest, 0))).or_default() += 1;
            }
        }
        code.clear();
    };
    for line in listing {
        match line {
            Listing::Label(_) => flush(&mut code, out),
            Listing::Pos(_) => {}
            Listing::Code { bytes, .. } => code.push(crate::sm83::decode(bytes)),
        }
    }
    flush(&mut code, out);
}

/// A rule as Rust source, for `rules.rs`.
pub fn rule_source(find: &[Op], with: &[Op], dead: Units) -> String {
    let ops = |ops: &[Op]| {
        let parts: Vec<String> = ops.iter().map(op_source).collect();
        format!("&[{}]", parts.join(", "))
    };
    format!(
        "    Rule {{\n        find: {},\n        with: {},\n        dead: {dead:#05X},\n    }},\n",
        ops(find),
        ops(with)
    )
}

fn op_source(op: &Op) -> String {
    use Op::*;
    match *op {
        Ld(d, s) => format!("Op::Ld(R8::{d:?}, R8::{s:?})"),
        LdI(d, n) => format!("Op::LdI(R8::{d:?}, {n:#04X})"),
        Arith(a, r) => format!("Op::Arith(Alu::{a:?}, R8::{r:?})"),
        ArithI(a, n) => format!("Op::ArithI(Alu::{a:?}, {n:#04X})"),
        Inc(r) => format!("Op::Inc(R8::{r:?})"),
        Dec(r) => format!("Op::Dec(R8::{r:?})"),
        Inc16(p) => format!("Op::Inc16(R16::{p:?})"),
        Dec16(p) => format!("Op::Dec16(R16::{p:?})"),
        AddHl(p) => format!("Op::AddHl(R16::{p:?})"),
        Cb(rot, r) => format!("Op::Cb(Rot::{rot:?}, R8::{r:?})"),
        Bit(b, r) => format!("Op::Bit({b}, R8::{r:?})"),
        Res(b, r) => format!("Op::Res({b}, R8::{r:?})"),
        Set(b, r) => format!("Op::Set({b}, R8::{r:?})"),
        other => format!("Op::{other:?}"),
    }
}

/// Searches every run seen at least twice in `windows`, shortest first, and returns the rules
/// that do better on their run than the rules before them already do, ordered for [`apply`]:
/// longer runs first, then each run's best rewrite first. `progress` hears of each search.
pub fn rules(
    windows: &HashMap<(Vec<Op>, Units), u32>,
    mut progress: impl FnMut(usize, usize),
) -> Vec<(Vec<Op>, Vec<Op>, Units)> {
    let mut todo: Vec<(&(Vec<Op>, Units), &u32)> =
        windows.iter().filter(|(_, n)| **n >= 2).collect();
    todo.sort_by_key(|((ops, dead), n)| {
        (ops.len(), std::cmp::Reverse(**n), format!("{ops:?}"), *dead)
    });
    let mut found: Vec<(Vec<Op>, Vec<Op>, Units)> = Vec::new();
    for (i, ((find, dead), _)) in todo.iter().enumerate() {
        progress(i, todo.len());
        let Some((with, need)) = search(find, *dead) else {
            continue;
        };
        let already = rewrite(find, *dead, &found);
        if better(cost(&with), cost(&already)) {
            found.push((find.clone(), with, need));
            order(&mut found);
        }
    }
    found
}

/// Orders rules for [`apply`]: longer runs first, then each run's best rewrite first.
fn order(rules: &mut [(Vec<Op>, Vec<Op>, Units)]) {
    rules.sort_by_key(|(find, with, dead)| {
        (
            std::cmp::Reverse(find.len()),
            format!("{find:?}"),
            cost(with),
            *dead,
        )
    });
}

/// `ops` after `rules`, with `dead` dead after them.
fn rewrite(ops: &[Op], dead: Units, rules: &[(Vec<Op>, Vec<Op>, Units)]) -> Vec<Op> {
    let mut ops = ops.to_vec();
    let mut i = 0;
    while i < ops.len() {
        let hit = rules.iter().find(|(find, _, need)| {
            ops[i..].starts_with(find)
                && dead_after(ops[i + find.len()..].iter().map(effects), dead) & need == *need
        });
        match hit {
            Some((find, with, _)) => {
                ops.splice(i..i + find.len(), with.iter().copied());
                i = i.saturating_sub(2);
            }
            None => i += 1,
        }
    }
    ops
}

/// The source of `rules.rs` for `rules`.
pub fn table_source(rules: &[(Vec<Op>, Vec<Op>, Units)]) -> String {
    let body: String = rules
        .iter()
        .map(|(find, with, dead)| rule_source(find, with, *dead))
        .collect();
    let uses: Vec<&str> = ["Alu", "Op", "R8", "R16", "Rot"]
        .into_iter()
        .filter(|t| body.contains(&format!("{t}::")))
        .collect();
    let import = match uses.len() {
        0 => String::new(),
        1 => format!("use crate::sm83::{};\n", uses[0]),
        _ => format!("use crate::sm83::{{{}}};\n", uses.join(", ")),
    };
    format!(
        "//! Peephole rules the superoptimizer found and proved. Generated by\n\
         //! `sprk superopt bench examples > src/rules.rs`; do not edit.\n\n\
         {import}use crate::superopt::Rule;\n\n\
         #[rustfmt::skip]\n\
         pub(crate) const RULES: &[Rule] = &[\n{body}];\n"
    )
}

/// What instruction `items[i]` reads and writes, as far as liveness goes: source positions
/// and labels change nothing; anything else that is not a known instruction may read anything.
fn item_effects(item: &Item) -> Option<(Units, Units)> {
    match item {
        Item::Op(op) => effects(op),
        Item::Loc(_) | Item::Site(_) | Item::Label(_) => Some((0, 0)),
        _ => None,
    }
}

/// Rewrites `items` with `rules` wherever one matches and what it needs dead is. Returns
/// whether anything changed.
pub(crate) fn apply(items: &mut Vec<Item>, rules: &[Rule]) -> bool {
    let mut changed = false;
    let mut i = 0;
    while i < items.len() {
        let hit = rules.iter().find(|r| {
            items.len() >= i + r.find.len()
                && r.find
                    .iter()
                    .zip(&items[i..])
                    .all(|(op, item)| matches!(item, Item::Op(x) if x == op))
                && dead_after(items[i + r.find.len()..].iter().map(item_effects), 0) & r.dead
                    == r.dead
        });
        match hit {
            Some(r) => {
                items.splice(i..i + r.find.len(), r.with.iter().map(|&op| Item::Op(op)));
                changed = true;
                // A rewrite can complete a match that starts a little earlier.
                i = i.saturating_sub(2);
            }
            None => i += 1,
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::emu::Gameboy;

    /// Every instruction the model knows, with a few numbers.
    fn all_ops() -> Vec<Op> {
        let mut out = alphabet(&[
            Op::Ld(R8::B, R8::C),
            Op::Ld(R8::D, R8::E),
            Op::Ld(R8::H, R8::L),
            Op::LdI(R8::A, 0x0F),
            Op::LdI(R8::A, 0x99),
        ]);
        out.retain(supported);
        out
    }

    /// The model agrees with the emulator's CPU on every instruction it knows.
    #[test]
    fn the_model_is_the_cpu() {
        let mut gb = Gameboy::new(vec![0; 0x8000]).unwrap();
        let samples = samples();
        for op in all_ops() {
            let mut bytes = Vec::new();
            op.encode(&|_| 0, &mut bytes);
            for (k, &b) in bytes.iter().enumerate() {
                gb.bus.write(0xC000 + k as u16, b);
            }
            for s in &samples {
                let c = &mut gb.cpu;
                (c.b, c.c, c.d, c.e, c.h, c.l, c.f, c.a) =
                    (s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]);
                c.pc = 0xC000;
                gb.step();
                let c = &gb.cpu;
                let got = [c.b, c.c, c.d, c.e, c.h, c.l, c.f, c.a];
                let mut want = *s;
                exec(&op, &mut want);
                assert_eq!(got, want, "{op} from {s:02X?}");
                assert_eq!(gb.cpu.pc, 0xC000 + bytes.len() as u16);
                // What it writes covers every change, and what it reads decides them.
                let (_, w) = effects(&op).unwrap();
                for i in (0..8).filter(|&i| i != F) {
                    assert!(
                        w & 1 << i != 0 || got[i] == s[i],
                        "{op} changes register {i}"
                    );
                }
                for f in [ZF, NF, HF, CF] {
                    assert!(
                        w & f != 0 || flag(&got, f) == flag(s, f),
                        "{op} changes {f:#x}"
                    );
                }
            }
        }
    }

    /// Changing anything an instruction does not read changes nothing it writes.
    #[test]
    fn reads_cover_every_input() {
        let samples = samples();
        for op in all_ops() {
            let (r, w) = effects(&op).unwrap();
            for s in &samples {
                let mut base = *s;
                exec(&op, &mut base);
                for bit in 0..12 {
                    let u: Units = 1 << bit;
                    if u & ALL == 0 || r & u != 0 {
                        continue;
                    }
                    let mut t = *s;
                    if bit < 8 {
                        t[bit] ^= 0xA5;
                    } else {
                        t[F] ^= flag_bit(u);
                    }
                    exec(&op, &mut t);
                    assert!(same(&base, &t, w), "{op} reads unit {bit}");
                }
            }
        }
    }

    #[test]
    fn deadness_comes_from_later_writes() {
        let a = unit(R8::A);
        let b = unit(R8::B);
        // `ld a, b` reads B and writes A; `add a, c` then writes the flags.
        let next = [
            effects(&Op::Ld(R8::A, R8::B)),
            effects(&Op::ArithI(Alu::Add, 1)),
        ];
        assert_eq!(dead_after(next, 0), a | FLAGS);
        assert_eq!(dead_after([effects(&Op::Ld(R8::B, R8::A))], 0), b);
        assert_eq!(dead_after([None, effects(&Op::Ld(R8::A, R8::B))], 0), 0);
        assert_eq!(
            dead_after([effects(&Op::ArithI(Alu::Adc, 1))], 0),
            ZF | NF | HF
        );
        // At the end, what is dead after everything; a stop keeps it live.
        assert_eq!(dead_after([effects(&Op::Ld(R8::B, R8::A))], ALL), ALL & !a);
        assert_eq!(dead_after([None], ALL), 0);
    }

    #[test]
    fn searches_find_and_prove() {
        // `ld a, 0` is `sub a` (or `xor a`) when the flags are dead.
        let (with, dead) = search(&[Op::LdI(R8::A, 0)], FLAGS).unwrap();
        assert_eq!(with, [Op::Arith(Alu::Sub, R8::A)]);
        assert_eq!(dead, FLAGS);
        // With only `Z` and `C` dead, `xor a` would leave `N` wrong, and nothing else fits.
        assert_eq!(search(&[Op::LdI(R8::A, 0)], ZF | CF), None);
        assert_eq!(search(&[Op::LdI(R8::A, 0)], 0), None);
        // Copying back and forth leaves the copy.
        let (with, dead) = search(&[Op::Ld(R8::A, R8::B), Op::Ld(R8::B, R8::A)], 0).unwrap();
        assert_eq!((with, dead), (vec![Op::Ld(R8::A, R8::B)], 0));
        // A result nobody reads goes.
        let (with, _) = search(&[Op::Inc(R8::B)], unit(R8::B) | ZF | NF | HF).unwrap();
        assert!(with.is_empty());
        assert_eq!(
            prove(&[Op::Inc(R8::A)], &[Op::ArithI(Alu::Add, 1)], 0),
            Some(false)
        );
        assert_eq!(
            prove(&[Op::Inc(R8::A)], &[Op::ArithI(Alu::Add, 1)], FLAGS),
            Some(true)
        );
    }

    /// Every rule in the table holds on every input that can matter, and is an improvement.
    #[test]
    fn every_rule_is_proven() {
        for r in crate::rules::RULES {
            assert!(r.find.iter().chain(r.with).all(supported), "{r:?}");
            assert_eq!(prove(r.find, r.with, r.dead), Some(true), "{r:?}");
            assert!(better(cost(r.with), cost(r.find)), "{r:?}");
        }
    }

    #[test]
    fn rules_apply_only_where_their_dead_is() {
        let rule = Rule {
            find: &[Op::LdI(R8::A, 0)],
            with: &[Op::Arith(Alu::Xor, R8::A)],
            dead: FLAGS,
        };
        let mut items = vec![
            Item::Op(Op::LdI(R8::A, 0)),
            Item::Op(Op::Ld(R8::B, R8::A)),
            Item::Op(Op::ArithI(Alu::Cp, 3)),
            Item::Op(Op::LdI(R8::A, 0)),
            Item::Jump(Some(crate::sm83::Cond::Z), crate::sm83::Label(1)),
        ];
        assert!(apply(&mut items, std::slice::from_ref(&rule)));
        assert!(matches!(items[0], Item::Op(Op::Arith(Alu::Xor, R8::A))));
        assert!(
            matches!(items[3], Item::Op(Op::LdI(R8::A, 0))),
            "the jump reads the flags"
        );
        assert!(!apply(&mut items, &[rule]));
    }
}
