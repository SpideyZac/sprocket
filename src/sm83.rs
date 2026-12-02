//! The SM83 instruction set and its machine-code encoding.

use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum R8 {
    B,
    C,
    D,
    E,
    H,
    L,
    /// `[hl]`.
    HlInd,
    A,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum R16 {
    Bc,
    De,
    Hl,
    Sp,
}

/// Register pairs for `push` and `pop`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Stk {
    Bc,
    De,
    Hl,
    Af,
}

/// Indirect operands of `ld a, [..]` and `ld [..], a`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Ind {
    Bc,
    De,
    HlInc,
    HlDec,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Cond {
    Nz,
    Z,
    Nc,
    C,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Alu {
    Add,
    Adc,
    Sub,
    Sbc,
    And,
    Xor,
    Or,
    Cp,
}

/// `0xCB`-prefixed rotates and shifts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Rot {
    Rlc,
    Rrc,
    Rl,
    Rr,
    Sla,
    Sra,
    Swap,
    Srl,
}

/// A code label, resolved to an address when the program is linked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Label(pub u32);

/// A 16-bit operand: a number, or a label plus an offset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Word {
    Abs(u16),
    Label(Label, u16),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Op {
    Nop,
    Stop,
    Halt,
    Di,
    Ei,
    /// `ld dst, src`; not both `[hl]`.
    Ld(R8, R8),
    LdI(R8, u8),
    /// `ld a, [ind]`.
    LdA(Ind),
    /// `ld [ind], a`.
    StA(Ind),
    /// `ld a, [nn]`.
    LdAAbs(Word),
    /// `ld [nn], a`.
    StAAbs(Word),
    /// `ldh a, [$ff00 + n]`.
    LdhA(u8),
    /// `ldh [$ff00 + n], a`.
    SthA(u8),
    /// `ldh a, [c]`.
    LdhAC,
    /// `ldh [c], a`.
    SthCA,
    Ld16(R16, Word),
    LdSpHl,
    /// `ld [nn], sp`.
    StSp(Word),
    /// `ld hl, sp + e`.
    LdHlSp(i8),
    AddSp(i8),
    Push(Stk),
    Pop(Stk),
    Arith(Alu, R8),
    ArithI(Alu, u8),
    Inc(R8),
    Dec(R8),
    Inc16(R16),
    Dec16(R16),
    AddHl(R16),
    Rlca,
    Rrca,
    Rla,
    Rra,
    Daa,
    Cpl,
    Scf,
    Ccf,
    Cb(Rot, R8),
    Bit(u8, R8),
    Res(u8, R8),
    Set(u8, R8),
    Jp(Option<Cond>, Word),
    JpHl,
    /// A relative jump by this many bytes past the end of the instruction.
    Jr(Option<Cond>, i8),
    Call(Option<Cond>, Word),
    Ret(Option<Cond>),
    Reti,
    Rst(u8),
}

fn r8(r: R8) -> u8 {
    r as u8
}

fn r16(r: R16) -> u8 {
    r as u8
}

fn cc(c: Cond) -> u8 {
    c as u8
}

/// Register pairs as bits of a mask, for [`Op::writes`].
pub const AF: u8 = 1;
pub const BC: u8 = 2;
pub const DE: u8 = 4;
pub const HL: u8 = 8;

fn pair_of(r: R8) -> u8 {
    match r {
        R8::B | R8::C => BC,
        R8::D | R8::E => DE,
        R8::H | R8::L => HL,
        R8::A => AF,
        R8::HlInd => 0,
    }
}

impl Op {
    /// The address operand, if the instruction has one.
    pub fn word(&self) -> Option<Word> {
        match *self {
            Op::LdAAbs(w) | Op::StAAbs(w) | Op::Ld16(_, w) | Op::StSp(w) => Some(w),
            Op::Jp(_, w) | Op::Call(_, w) => Some(w),
            _ => None,
        }
    }

    /// The instruction with its address operand replaced.
    pub fn with_word(self, w: Word) -> Op {
        match self {
            Op::LdAAbs(_) => Op::LdAAbs(w),
            Op::StAAbs(_) => Op::StAAbs(w),
            Op::Ld16(r, _) => Op::Ld16(r, w),
            Op::StSp(_) => Op::StSp(w),
            Op::Jp(c, _) => Op::Jp(c, w),
            Op::Call(c, _) => Op::Call(c, w),
            op => op,
        }
    }

    /// The register pairs this instruction changes, flags counting as `AF`. `SP` and the code
    /// a call or jump goes to are not included.
    pub fn writes(&self) -> u8 {
        use Op::*;
        match *self {
            Nop | Stop | Halt | Di | Ei | StAAbs(_) | SthA(_) | SthCA | LdSpHl | StSp(_)
            | Push(_) | Jp(..) | JpHl | Jr(..) | Call(..) | Ret(_) | Reti | Rst(_) => 0,
            Ld(d, _) | LdI(d, _) | Res(_, d) | Set(_, d) => pair_of(d),
            LdA(Ind::HlInc | Ind::HlDec) => AF | HL,
            LdA(_) | LdAAbs(_) | LdhA(_) | LdhAC => AF,
            StA(Ind::HlInc | Ind::HlDec) => HL,
            StA(_) => 0,
            Ld16(r, _) | Inc16(r) | Dec16(r) => match r {
                R16::Bc => BC,
                R16::De => DE,
                R16::Hl => HL,
                R16::Sp => 0,
            },
            Pop(p) => match p {
                Stk::Bc => BC,
                Stk::De => DE,
                Stk::Hl => HL,
                Stk::Af => AF,
            },
            LdHlSp(_) | AddHl(_) => HL | AF,
            AddSp(_) | Arith(..) | ArithI(..) | Rlca | Rrca | Rla | Rra | Daa | Cpl | Scf | Ccf
            | Bit(..) => AF,
            Inc(r) | Dec(r) | Cb(_, r) => pair_of(r) | AF,
        }
    }

    /// Size in bytes.
    pub fn size(&self) -> usize {
        use Op::*;
        match self {
            Nop | Halt | Di | Ei | Ld(..) | LdA(_) | StA(_) | LdhAC | SthCA | LdSpHl | Push(_)
            | Pop(_) | Arith(..) | Inc(_) | Dec(_) | Inc16(_) | Dec16(_) | AddHl(_) | Rlca
            | Rrca | Rla | Rra | Daa | Cpl | Scf | Ccf | JpHl | Ret(_) | Reti | Rst(_) => 1,
            Stop | LdI(..) | LdhA(_) | SthA(_) | LdHlSp(_) | AddSp(_) | ArithI(..) | Cb(..)
            | Bit(..) | Res(..) | Set(..) | Jr(..) => 2,
            LdAAbs(_) | StAAbs(_) | Ld16(..) | StSp(_) | Jp(..) | Call(..) => 3,
        }
    }

    /// Appends the machine code. `resolve` gives each label's address.
    pub fn encode(&self, resolve: &impl Fn(Label) -> u16, out: &mut Vec<u8>) {
        use Op::*;
        let word = |w: &Word| match *w {
            Word::Abs(v) => v,
            Word::Label(l, off) => resolve(l).wrapping_add(off),
        };
        let start = out.len();
        match self {
            Nop => out.push(0x00),
            Stop => out.extend([0x10, 0x00]),
            Halt => out.push(0x76),
            Di => out.push(0xF3),
            Ei => out.push(0xFB),
            Ld(d, s) => {
                assert!(
                    !(*d == R8::HlInd && *s == R8::HlInd),
                    "`ld [hl], [hl]` is `halt`"
                );
                out.push(0x40 | r8(*d) << 3 | r8(*s));
            }
            LdI(r, n) => out.extend([0x06 | r8(*r) << 3, *n]),
            LdA(i) => out.push([0x0A, 0x1A, 0x2A, 0x3A][*i as usize]),
            StA(i) => out.push([0x02, 0x12, 0x22, 0x32][*i as usize]),
            LdAAbs(w) => {
                out.push(0xFA);
                out.extend(word(w).to_le_bytes());
            }
            StAAbs(w) => {
                out.push(0xEA);
                out.extend(word(w).to_le_bytes());
            }
            LdhA(n) => out.extend([0xF0, *n]),
            SthA(n) => out.extend([0xE0, *n]),
            LdhAC => out.push(0xF2),
            SthCA => out.push(0xE2),
            Ld16(r, w) => {
                out.push(0x01 | r16(*r) << 4);
                out.extend(word(w).to_le_bytes());
            }
            LdSpHl => out.push(0xF9),
            StSp(w) => {
                out.push(0x08);
                out.extend(word(w).to_le_bytes());
            }
            LdHlSp(e) => out.extend([0xF8, *e as u8]),
            AddSp(e) => out.extend([0xE8, *e as u8]),
            Push(r) => out.push(0xC5 | (*r as u8) << 4),
            Pop(r) => out.push(0xC1 | (*r as u8) << 4),
            Arith(op, r) => out.push(0x80 | (*op as u8) << 3 | r8(*r)),
            ArithI(op, n) => out.extend([0xC6 | (*op as u8) << 3, *n]),
            Inc(r) => out.push(0x04 | r8(*r) << 3),
            Dec(r) => out.push(0x05 | r8(*r) << 3),
            Inc16(r) => out.push(0x03 | r16(*r) << 4),
            Dec16(r) => out.push(0x0B | r16(*r) << 4),
            AddHl(r) => out.push(0x09 | r16(*r) << 4),
            Rlca => out.push(0x07),
            Rrca => out.push(0x0F),
            Rla => out.push(0x17),
            Rra => out.push(0x1F),
            Daa => out.push(0x27),
            Cpl => out.push(0x2F),
            Scf => out.push(0x37),
            Ccf => out.push(0x3F),
            Cb(op, r) => out.extend([0xCB, (*op as u8) << 3 | r8(*r)]),
            Bit(b, r) => out.extend([0xCB, 0x40 | (b & 7) << 3 | r8(*r)]),
            Res(b, r) => out.extend([0xCB, 0x80 | (b & 7) << 3 | r8(*r)]),
            Set(b, r) => out.extend([0xCB, 0xC0 | (b & 7) << 3 | r8(*r)]),
            Jp(None, w) => {
                out.push(0xC3);
                out.extend(word(w).to_le_bytes());
            }
            Jp(Some(c), w) => {
                out.push(0xC2 | cc(*c) << 3);
                out.extend(word(w).to_le_bytes());
            }
            JpHl => out.push(0xE9),
            Jr(None, e) => out.extend([0x18, *e as u8]),
            Jr(Some(c), e) => out.extend([0x20 | cc(*c) << 3, *e as u8]),
            Call(None, w) => {
                out.push(0xCD);
                out.extend(word(w).to_le_bytes());
            }
            Call(Some(c), w) => {
                out.push(0xC4 | cc(*c) << 3);
                out.extend(word(w).to_le_bytes());
            }
            Ret(None) => out.push(0xC9),
            Ret(Some(c)) => out.push(0xC0 | cc(*c) << 3),
            Reti => out.push(0xD9),
            Rst(n) => {
                assert!(n % 8 == 0 && *n <= 0x38, "rst {n:#x} has no encoding");
                out.push(0xC7 | n);
            }
        }
        debug_assert_eq!(out.len() - start, self.size(), "{self}");
    }
}

const R8S: [R8; 8] = [R8::B, R8::C, R8::D, R8::E, R8::H, R8::L, R8::HlInd, R8::A];
const R16S: [R16; 4] = [R16::Bc, R16::De, R16::Hl, R16::Sp];
const STKS: [Stk; 4] = [Stk::Bc, Stk::De, Stk::Hl, Stk::Af];
const INDS: [Ind; 4] = [Ind::Bc, Ind::De, Ind::HlInc, Ind::HlDec];
const CONDS: [Cond; 4] = [Cond::Nz, Cond::Z, Cond::Nc, Cond::C];
const ALUS: [Alu; 8] = [
    Alu::Add,
    Alu::Adc,
    Alu::Sub,
    Alu::Sbc,
    Alu::And,
    Alu::Xor,
    Alu::Or,
    Alu::Cp,
];
const ROTS: [Rot; 8] = [
    Rot::Rlc,
    Rot::Rrc,
    Rot::Rl,
    Rot::Rr,
    Rot::Sla,
    Rot::Sra,
    Rot::Swap,
    Rot::Srl,
];

/// The instruction machine code `b` starts with, if it is one: [`Op::encode`] backwards, with
/// addresses as numbers.
pub fn decode(b: &[u8]) -> Option<Op> {
    use Op::*;
    let op = *b.first()?;
    let r = |i: u8| R8S[usize::from(i & 7)];
    let pair = |i: u8| R16S[usize::from(i >> 4 & 3)];
    let cond = |i: u8| CONDS[usize::from(i >> 3 & 3)];
    let n = || b.get(1).copied();
    let w = || Some(Word::Abs(u16::from_le_bytes([*b.get(1)?, *b.get(2)?])));
    Some(match op {
        0x00 => Nop,
        0x10 => Stop,
        0x76 => Halt,
        0xF3 => Di,
        0xFB => Ei,
        0x40..=0x7F => Ld(r(op >> 3), r(op)),
        0x80..=0xBF => Arith(ALUS[usize::from(op >> 3 & 7)], r(op)),
        0x0A | 0x1A | 0x2A | 0x3A => LdA(INDS[usize::from(op >> 4)]),
        0x02 | 0x12 | 0x22 | 0x32 => StA(INDS[usize::from(op >> 4)]),
        0xFA => LdAAbs(w()?),
        0xEA => StAAbs(w()?),
        0xF0 => LdhA(n()?),
        0xE0 => SthA(n()?),
        0xF2 => LdhAC,
        0xE2 => SthCA,
        0xF9 => LdSpHl,
        0x08 => StSp(w()?),
        0xF8 => LdHlSp(n()? as i8),
        0xE8 => AddSp(n()? as i8),
        0x07 => Rlca,
        0x0F => Rrca,
        0x17 => Rla,
        0x1F => Rra,
        0x27 => Daa,
        0x2F => Cpl,
        0x37 => Scf,
        0x3F => Ccf,
        0xC3 => Jp(None, w()?),
        0xE9 => JpHl,
        0x18 => Jr(None, n()? as i8),
        0xCD => Call(None, w()?),
        0xC9 => Ret(None),
        0xD9 => Reti,
        0xCB => {
            let c = n()?;
            match c >> 6 {
                0 => Cb(ROTS[usize::from(c >> 3 & 7)], r(c)),
                1 => Bit(c >> 3 & 7, r(c)),
                2 => Res(c >> 3 & 7, r(c)),
                _ => Set(c >> 3 & 7, r(c)),
            }
        }
        _ if op & 0xC7 == 0x06 => LdI(r(op >> 3), n()?),
        _ if op & 0xC7 == 0x04 => Inc(r(op >> 3)),
        _ if op & 0xC7 == 0x05 => Dec(r(op >> 3)),
        _ if op & 0xC7 == 0xC6 => ArithI(ALUS[usize::from(op >> 3 & 7)], n()?),
        _ if op & 0xC7 == 0xC7 => Rst(op & 0x38),
        _ if op & 0xCF == 0x01 => Ld16(pair(op), w()?),
        _ if op & 0xCF == 0x03 => Inc16(pair(op)),
        _ if op & 0xCF == 0x0B => Dec16(pair(op)),
        _ if op & 0xCF == 0x09 => AddHl(pair(op)),
        _ if op & 0xCF == 0xC5 => Push(STKS[usize::from(op >> 4 & 3)]),
        _ if op & 0xCF == 0xC1 => Pop(STKS[usize::from(op >> 4 & 3)]),
        _ if op & 0xE7 == 0xC2 => Jp(Some(cond(op)), w()?),
        _ if op & 0xE7 == 0x20 => Jr(Some(cond(op)), n()? as i8),
        _ if op & 0xE7 == 0xC4 => Call(Some(cond(op)), w()?),
        _ if op & 0xE7 == 0xC0 => Ret(Some(cond(op))),
        _ => return None,
    })
}

impl fmt::Display for R8 {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let s = ["b", "c", "d", "e", "h", "l", "[hl]", "a"][*self as usize];
        f.write_str(s)
    }
}

impl fmt::Display for R16 {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(["bc", "de", "hl", "sp"][*self as usize])
    }
}

impl fmt::Display for Word {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Word::Abs(v) => write!(f, "${v:04X}"),
            Word::Label(l, 0) => write!(f, "L{}", l.0),
            Word::Label(l, off) => write!(f, "L{}+{off}", l.0),
        }
    }
}

fn cond(c: &Option<Cond>) -> String {
    match c {
        None => String::new(),
        Some(c) => format!("{}, ", ["nz", "z", "nc", "c"][*c as usize]),
    }
}

/// rgbasm syntax. Relative jumps are written against `@`, the instruction's own address.
impl fmt::Display for Op {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        use Op::*;
        let ind = |i: &Ind| ["[bc]", "[de]", "[hl+]", "[hl-]"][*i as usize];
        let alu = |a: &Alu| ["add", "adc", "sub", "sbc", "and", "xor", "or", "cp"][*a as usize];
        match self {
            Nop => write!(f, "nop"),
            Stop => write!(f, "stop"),
            Halt => write!(f, "halt"),
            Di => write!(f, "di"),
            Ei => write!(f, "ei"),
            Ld(d, s) => write!(f, "ld {d}, {s}"),
            LdI(r, n) => write!(f, "ld {r}, ${n:02X}"),
            LdA(i) => write!(f, "ld a, {}", ind(i)),
            StA(i) => write!(f, "ld {}, a", ind(i)),
            LdAAbs(w) => write!(f, "ld a, [{w}]"),
            StAAbs(w) => write!(f, "ld [{w}], a"),
            LdhA(n) => write!(f, "ldh a, [$FF{n:02X}]"),
            SthA(n) => write!(f, "ldh [$FF{n:02X}], a"),
            LdhAC => write!(f, "ldh a, [c]"),
            SthCA => write!(f, "ldh [c], a"),
            Ld16(r, w) => write!(f, "ld {r}, {w}"),
            LdSpHl => write!(f, "ld sp, hl"),
            StSp(w) => write!(f, "ld [{w}], sp"),
            LdHlSp(e) => write!(f, "ld hl, sp{e:+}"),
            AddSp(e) => write!(f, "add sp, {e}"),
            Push(r) => write!(f, "push {}", ["bc", "de", "hl", "af"][*r as usize]),
            Pop(r) => write!(f, "pop {}", ["bc", "de", "hl", "af"][*r as usize]),
            Arith(op, r) => write!(f, "{} a, {r}", alu(op)),
            ArithI(op, n) => write!(f, "{} a, ${n:02X}", alu(op)),
            Inc(r) => write!(f, "inc {r}"),
            Dec(r) => write!(f, "dec {r}"),
            Inc16(r) => write!(f, "inc {r}"),
            Dec16(r) => write!(f, "dec {r}"),
            AddHl(r) => write!(f, "add hl, {r}"),
            Rlca => write!(f, "rlca"),
            Rrca => write!(f, "rrca"),
            Rla => write!(f, "rla"),
            Rra => write!(f, "rra"),
            Daa => write!(f, "daa"),
            Cpl => write!(f, "cpl"),
            Scf => write!(f, "scf"),
            Ccf => write!(f, "ccf"),
            Cb(op, r) => {
                let name = ["rlc", "rrc", "rl", "rr", "sla", "sra", "swap", "srl"][*op as usize];
                write!(f, "{name} {r}")
            }
            Bit(b, r) => write!(f, "bit {b}, {r}"),
            Res(b, r) => write!(f, "res {b}, {r}"),
            Set(b, r) => write!(f, "set {b}, {r}"),
            Jp(c, w) => write!(f, "jp {}{w}", cond(c)),
            JpHl => write!(f, "jp hl"),
            Jr(c, e) => write!(f, "jr {}@ + 2 + ({e})", cond(c)),
            Call(c, w) => write!(f, "call {}{w}", cond(c)),
            Ret(None) => write!(f, "ret"),
            Ret(Some(c)) => write!(f, "ret {}", ["nz", "z", "nc", "c"][*c as usize]),
            Reti => write!(f, "reti"),
            Rst(n) => write!(f, "rst ${n:02X}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_reverses_encode() {
        let mut count = 0;
        for first in 0..=255u8 {
            for second in [0x00u8, 0x5A, 0xCB, 0xFF] {
                let bytes = [first, second, 0x34];
                let Some(op) = decode(&bytes) else {
                    continue;
                };
                let mut out = Vec::new();
                op.encode(&|_| 0, &mut out);
                // `stop` ignores its second byte.
                let len = if op == Op::Stop { 1 } else { out.len() };
                assert_eq!(out[..len], bytes[..len], "{op}");
                count += 1;
            }
        }
        // 11 opcodes have no instruction.
        assert_eq!(count, (256 - 11) * 4);
        for second in 0..=255u8 {
            let op = decode(&[0xCB, second]).expect("every 0xCB opcode is one");
            let mut out = Vec::new();
            op.encode(&|_| 0, &mut out);
            assert_eq!(out, [0xCB, second], "{op}");
        }
        assert_eq!(decode(&[0x3E]), None, "missing operand");
        assert_eq!(decode(&[]), None);
    }

    const R8S: [R8; 8] = [R8::B, R8::C, R8::D, R8::E, R8::H, R8::L, R8::HlInd, R8::A];
    const R16S: [R16; 4] = [R16::Bc, R16::De, R16::Hl, R16::Sp];
    const CONDS: [Option<Cond>; 5] = [
        None,
        Some(Cond::Nz),
        Some(Cond::Z),
        Some(Cond::Nc),
        Some(Cond::C),
    ];

    /// Every instruction form, with sample operands.
    fn all_ops() -> Vec<Op> {
        use Op::*;
        let mut ops = vec![
            Nop,
            Stop,
            Halt,
            Di,
            Ei,
            LdhAC,
            SthCA,
            LdSpHl,
            Rlca,
            Rrca,
            Rla,
            Rra,
            Daa,
            Cpl,
            Scf,
            Ccf,
            JpHl,
            Reti,
            LdhA(0x44),
            SthA(0x80),
            LdAAbs(Word::Abs(0xC123)),
            StAAbs(Word::Abs(0xFF40)),
            StSp(Word::Abs(0xD000)),
            LdHlSp(-3),
            LdHlSp(5),
            AddSp(-128),
            AddSp(127),
        ];
        for d in R8S {
            for s in R8S {
                if !(d == R8::HlInd && s == R8::HlInd) {
                    ops.push(Ld(d, s));
                }
            }
            ops.extend([LdI(d, 0x5A), Inc(d), Dec(d)]);
            for alu in [
                Alu::Add,
                Alu::Adc,
                Alu::Sub,
                Alu::Sbc,
                Alu::And,
                Alu::Xor,
                Alu::Or,
                Alu::Cp,
            ] {
                ops.push(Arith(alu, d));
            }
            for rot in [
                Rot::Rlc,
                Rot::Rrc,
                Rot::Rl,
                Rot::Rr,
                Rot::Sla,
                Rot::Sra,
                Rot::Swap,
                Rot::Srl,
            ] {
                ops.push(Cb(rot, d));
            }
            for b in [0, 3, 7] {
                ops.extend([Bit(b, d), Res(b, d), Set(b, d)]);
            }
        }
        for alu in [
            Alu::Add,
            Alu::Adc,
            Alu::Sub,
            Alu::Sbc,
            Alu::And,
            Alu::Xor,
            Alu::Or,
            Alu::Cp,
        ] {
            ops.push(ArithI(alu, 0xA7));
        }
        for i in [Ind::Bc, Ind::De, Ind::HlInc, Ind::HlDec] {
            ops.extend([LdA(i), StA(i)]);
        }
        for r in R16S {
            ops.extend([Ld16(r, Word::Abs(0x1234)), Inc16(r), Dec16(r), AddHl(r)]);
        }
        for r in [Stk::Bc, Stk::De, Stk::Hl, Stk::Af] {
            ops.extend([Push(r), Pop(r)]);
        }
        for c in CONDS {
            ops.extend([
                Jp(c, Word::Abs(0x4321)),
                Call(c, Word::Abs(0x0150)),
                Ret(c),
                Jr(c, -5),
                Jr(c, 100),
            ]);
        }
        for n in (0..=0x38).step_by(8) {
            ops.push(Rst(n));
        }
        ops
    }

    #[test]
    fn writes() {
        use Op::*;
        let cases = [
            (Ld(R8::HlInd, R8::A), 0),
            (Ld(R8::C, R8::HlInd), BC),
            (LdA(Ind::HlInc), AF | HL),
            (StA(Ind::De), 0),
            (Inc(R8::HlInd), AF),
            (Inc16(R16::De), DE),
            (Set(3, R8::E), DE),
            (Cb(Rot::Swap, R8::H), HL | AF),
            (Bit(0, R8::B), AF),
            (Pop(Stk::Af), AF),
            (Push(Stk::Bc), 0),
            (Ld16(R16::Sp, Word::Abs(0)), 0),
            (ArithI(Alu::Cp, 1), AF),
            (Call(None, Word::Abs(0)), 0),
        ];
        for (op, want) in cases {
            assert_eq!(op.writes(), want, "{op:?}");
        }
    }

    /// Assembles every instruction form with rgbasm and compares the bytes.
    #[test]
    fn encoding_matches_rgbasm() {
        let tools = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tools/rgbds");
        let exe = |name: &str| {
            let p = tools.join(if cfg!(windows) {
                format!("{name}.exe")
            } else {
                name.to_string()
            });
            assert!(
                p.exists(),
                "missing {}; run `bash scripts/install-tools.sh`",
                p.display()
            );
            p
        };
        let dir = std::env::temp_dir().join(format!("sprk-sm83-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let ops = all_ops();
        let mut asm = String::from("SECTION \"t\", ROM0[$0]\n");
        let mut expected = Vec::new();
        for op in &ops {
            asm += &format!("    {op}\n");
            op.encode(&|_| unreachable!("no labels"), &mut expected);
        }
        std::fs::write(dir.join("t.asm"), asm).unwrap();
        let run = |cmd: &mut std::process::Command| {
            let out = cmd.output().unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        run(std::process::Command::new(exe("rgbasm"))
            .arg("-o")
            .arg(dir.join("t.o"))
            .arg(dir.join("t.asm")));
        run(std::process::Command::new(exe("rgblink"))
            .arg("-x")
            .arg("-o")
            .arg(dir.join("t.bin"))
            .arg(dir.join("t.o")));
        let actual = std::fs::read(dir.join("t.bin")).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        let mut at = 0;
        for op in &ops {
            let n = op.size();
            assert_eq!(actual.get(at..at + n), Some(&expected[at..at + n]), "{op}");
            at += n;
        }
    }
}
