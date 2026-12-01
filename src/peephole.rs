//! Peephole rewrites over emitted code, for `-O1`. One forward pass tracks what `A` is known to
//! equal (a constant, another register, or a byte of RAM) and what address `HL` holds, and
//! drops loads and stores that change nothing, turns `ld hl, n + 1` into `inc hl`, and removes
//! jumps to the very next instruction. Knowledge resets at every label, call, and data, and
//! hardware addresses are never tracked, so no observable access is removed. No rewrite
//! changes the flags.

use crate::codegen::Item;
use crate::sm83::{Alu, Ind, Label, Op, R8, R16, Stk, Word};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fact {
    Imm(u8),
    Reg(R8),
    /// A byte of work RAM or high RAM.
    Mem(u16),
}

/// Whether `addr` is work RAM or high RAM, where reads and writes have no side effects.
fn plain_ram(addr: u16) -> bool {
    matches!(addr, 0xC000..=0xDFFF | 0xFF80..=0xFFFE)
}

/// The address `ldh` reaches with operand `n`.
fn high(n: u8) -> u16 {
    0xFF00 | u16::from(n)
}

#[derive(Default)]
struct State {
    /// Everything `A` is known to equal.
    a: Vec<Fact>,
    hl: Option<Word>,
}

impl State {
    fn forget_reg(&mut self, r: R8) {
        self.a.retain(|f| *f != Fact::Reg(r));
        if matches!(r, R8::H | R8::L) {
            self.hl = None;
        }
    }

    fn forget_pair(&mut self, p: R16) {
        let (hi, lo) = match p {
            R16::Bc => (R8::B, R8::C),
            R16::De => (R8::D, R8::E),
            R16::Hl => (R8::H, R8::L),
            R16::Sp => return,
        };
        self.forget_reg(hi);
        self.forget_reg(lo);
    }

    /// Memory changed to something other than `A`.
    fn forget_mem(&mut self) {
        self.a.retain(|f| !matches!(f, Fact::Mem(_)));
    }

    fn set_a(&mut self, f: Option<Fact>) {
        self.a.clear();
        self.a.extend(f);
    }

    /// `HL` moved by `by`; `H` and `L` hold new values.
    fn step_hl(&mut self, by: i16) {
        let hl = self.hl.map(|w| add(w, by));
        self.forget_pair(R16::Hl);
        self.hl = hl;
    }
}

fn add(w: Word, by: i16) -> Word {
    match w {
        Word::Abs(v) => Word::Abs(v.wrapping_add_signed(by)),
        Word::Label(l, off) => Word::Label(l, off.wrapping_add_signed(by)),
    }
}

/// The rewritten form of `op` given what is known, or `None` to drop it.
fn rewrite(op: Op, s: &State) -> Option<Op> {
    match op {
        Op::Ld16(R16::Hl, w) => match s.hl {
            Some(h) if h == w => None,
            Some(h) if add(h, 1) == w => Some(Op::Inc16(R16::Hl)),
            Some(h) if add(h, -1) == w => Some(Op::Dec16(R16::Hl)),
            _ => Some(op),
        },
        Op::LdI(R8::A, n) if s.a.contains(&Fact::Imm(n)) => None,
        Op::Ld(R8::A, r) if r == R8::A || s.a.contains(&Fact::Reg(r)) => None,
        Op::Ld(r, R8::A) if r != R8::HlInd && s.a.contains(&Fact::Reg(r)) => None,
        Op::Ld(d, r) if d == r && r != R8::HlInd => None,
        Op::LdAAbs(Word::Abs(m)) | Op::StAAbs(Word::Abs(m))
            if plain_ram(m) && s.a.contains(&Fact::Mem(m)) =>
        {
            None
        }
        Op::LdhA(n) | Op::SthA(n) if plain_ram(high(n)) && s.a.contains(&Fact::Mem(high(n))) => {
            None
        }
        _ => Some(op),
    }
}

/// Updates what is known after `op` runs.
fn effect(op: Op, s: &mut State) {
    use Op::*;
    match op {
        LdI(R8::A, n) => s.set_a(Some(Fact::Imm(n))),
        Ld(R8::A, r) if r != R8::HlInd => s.set_a(Some(Fact::Reg(r))),
        Ld(r, R8::A) if r != R8::HlInd => {
            s.forget_reg(r);
            s.a.push(Fact::Reg(r));
        }
        LdAAbs(Word::Abs(m)) if plain_ram(m) => s.set_a(Some(Fact::Mem(m))),
        StAAbs(Word::Abs(m)) if plain_ram(m) => {
            s.a.retain(|f| *f != Fact::Mem(m));
            s.a.push(Fact::Mem(m));
        }
        LdhA(n) if plain_ram(high(n)) => s.set_a(Some(Fact::Mem(high(n)))),
        SthA(n) if plain_ram(high(n)) => {
            s.a.retain(|f| *f != Fact::Mem(high(n)));
            s.a.push(Fact::Mem(high(n)));
        }
        // Stores of `A` leave every fact about `A` true.
        StAAbs(_) | SthA(_) | SthCA => {}
        StA(i) => match i {
            Ind::HlInc => s.step_hl(1),
            Ind::HlDec => s.step_hl(-1),
            Ind::Bc | Ind::De => {}
        },
        Ld(R8::HlInd, R8::A) => {}
        LdA(i) => {
            s.set_a(None);
            match i {
                Ind::HlInc => s.step_hl(1),
                Ind::HlDec => s.step_hl(-1),
                Ind::Bc | Ind::De => {}
            }
        }
        Ld(R8::HlInd, _) | LdI(R8::HlInd, _) | Inc(R8::HlInd) | Dec(R8::HlInd) => s.forget_mem(),
        Cb(_, R8::HlInd) | Res(_, R8::HlInd) | Set(_, R8::HlInd) => s.forget_mem(),
        Ld(r, _) | LdI(r, _) | Inc(r) | Dec(r) | Cb(_, r) | Res(_, r) | Set(_, r) => {
            if r == R8::A {
                s.set_a(None);
            } else {
                s.forget_reg(r);
            }
        }
        Arith(Alu::Xor | Alu::Sub, R8::A) => s.set_a(Some(Fact::Imm(0))),
        LdAAbs(_) | LdhA(_) | LdhAC | Arith(..) | ArithI(..) | Rlca | Rrca | Rla | Rra | Daa
        | Cpl => {
            if !matches!(op, Arith(Alu::Cp, _) | ArithI(Alu::Cp, _)) {
                s.set_a(None);
            }
        }
        Ld16(R16::Hl, w) => {
            s.forget_pair(R16::Hl);
            s.hl = Some(w);
        }
        Ld16(p, _) | Inc16(p) | Dec16(p) if p != R16::Hl => s.forget_pair(p),
        Inc16(_) => s.step_hl(1),
        Dec16(_) => s.step_hl(-1),
        AddHl(_) | LdHlSp(_) => s.forget_pair(R16::Hl),
        Pop(p) => match p {
            Stk::Af => s.set_a(None),
            Stk::Bc => s.forget_pair(R16::Bc),
            Stk::De => s.forget_pair(R16::De),
            Stk::Hl => s.forget_pair(R16::Hl),
        },
        Push(_) | StSp(_) => s.forget_mem(),
        Ld16(..) | LdSpHl | AddSp(_) | Scf | Ccf | Nop | Di | Ei | Bit(..) => {}
        // Control leaves, or comes back from code that may change anything.
        Call(..) | Rst(_) | Ret(_) | Reti | Jp(..) | JpHl | Jr(..) | Halt | Stop => {
            *s = State::default()
        }
    }
}

/// Whether `items[i..]` starts with label `l`, past other labels and source positions.
fn lands_on(items: &[Item], l: Label) -> bool {
    items
        .iter()
        .take_while(|it| matches!(it, Item::Label(_) | Item::Loc(_)))
        .any(|it| matches!(it, Item::Label(x) if *x == l))
}

pub(crate) fn run(items: Vec<Item>) -> Vec<Item> {
    let mut out = Vec::with_capacity(items.len());
    let mut s = State::default();
    for (i, item) in items.iter().enumerate() {
        match *item {
            Item::Op(op) => {
                if let Some(op) = rewrite(op, &s) {
                    out.push(Item::Op(op));
                    effect(op, &mut s);
                }
            }
            Item::Jump(cond, l) => {
                if !lands_on(&items[i + 1..], l) {
                    out.push(Item::Jump(cond, l));
                    if cond.is_none() {
                        s = State::default();
                    }
                }
            }
            Item::Label(l) => {
                out.push(Item::Label(l));
                s = State::default();
            }
            Item::Bytes(ref b) => {
                out.push(Item::Bytes(b.clone()));
                s = State::default();
            }
            Item::Word(w) => {
                out.push(Item::Word(w));
                s = State::default();
            }
            Item::Loc(p) => out.push(Item::Loc(p)),
            Item::Piece(p) => {
                out.push(Item::Piece(p));
                s = State::default();
            }
            Item::Site(site) => out.push(Item::Site(site)),
            Item::LdBank(r, l, high) => {
                out.push(Item::LdBank(r, l, high));
                if r == R8::A {
                    s.set_a(None);
                } else {
                    s.forget_reg(r);
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sm83::Cond;

    fn ops(items: Vec<Item>) -> Vec<String> {
        run(items)
            .into_iter()
            .map(|it| match it {
                Item::Op(op) => op.to_string(),
                Item::Label(l) => format!("L{}:", l.0),
                Item::Jump(_, l) => format!("jump L{}", l.0),
                _ => "data".into(),
            })
            .collect()
    }

    fn abs(v: u16) -> Word {
        Word::Abs(v)
    }

    #[test]
    fn source_positions_change_nothing() {
        let pos = || Item::Loc(crate::ir::SrcPos { file: 0, at: 5 });
        let out = run(vec![
            Item::Op(Op::StAAbs(abs(0xC000))),
            pos(),
            Item::Op(Op::LdAAbs(abs(0xC000))),
            Item::Jump(None, Label(7)),
            pos(),
            Item::Label(Label(7)),
        ]);
        assert_eq!(out.len(), 4, "the reload and the jump go");
        assert!(matches!(out[1], Item::Loc(_)) && matches!(out[2], Item::Loc(_)));
    }

    #[test]
    fn hardware_accesses_stay() {
        let items = vec![
            Item::Op(Op::LdAAbs(abs(0xFF44))),
            Item::Op(Op::LdAAbs(abs(0xFF44))),
            Item::Op(Op::StAAbs(abs(0xFF40))),
            Item::Op(Op::StAAbs(abs(0xFF40))),
            Item::Op(Op::StAAbs(abs(0x9800))),
            Item::Op(Op::LdAAbs(abs(0x9800))),
            Item::Op(Op::StAAbs(abs(0x2000))),
            Item::Op(Op::StAAbs(abs(0x2000))),
        ];
        assert_eq!(ops(items).len(), 8);
    }

    #[test]
    fn ram_reloads_go() {
        let items = vec![
            Item::Op(Op::StAAbs(abs(0xC000))),
            Item::Op(Op::LdAAbs(abs(0xC000))),
            Item::Op(Op::StAAbs(abs(0xC000))),
            Item::Op(Op::Ld(R8::B, R8::A)),
            Item::Op(Op::Ld(R8::A, R8::B)),
            Item::Op(Op::Arith(Alu::Cp, R8::B)),
            Item::Op(Op::LdAAbs(abs(0xC000))),
        ];
        assert_eq!(ops(items), ["ld [$C000], a", "ld b, a", "cp a, b"]);
    }

    #[test]
    fn knowledge_is_forgotten() {
        let items = vec![
            Item::Op(Op::LdAAbs(abs(0xC000))),
            Item::Op(Op::Ld(R8::HlInd, R8::B)),
            Item::Op(Op::LdAAbs(abs(0xC000))),
            Item::Op(Op::Ld(R8::B, R8::A)),
            Item::Op(Op::LdI(R8::B, 1)),
            Item::Op(Op::Ld(R8::A, R8::B)),
            Item::Label(Label(7)),
            Item::Op(Op::Ld(R8::A, R8::B)),
            Item::Op(Op::ArithI(Alu::Add, 1)),
            Item::Op(Op::Ld(R8::A, R8::B)),
            Item::Op(Op::Call(None, abs(0x200))),
            Item::Op(Op::Ld(R8::A, R8::B)),
        ];
        let n = items.len();
        assert_eq!(ops(items).len(), n);
    }

    #[test]
    fn hl_steps() {
        let items = vec![
            Item::Op(Op::Ld16(R16::Hl, abs(0xC000))),
            Item::Op(Op::Arith(Alu::Add, R8::HlInd)),
            Item::Op(Op::Ld16(R16::Hl, abs(0xC001))),
            Item::Op(Op::LdA(Ind::HlInc)),
            Item::Op(Op::Ld16(R16::Hl, abs(0xC002))),
            Item::Op(Op::Ld16(R16::Hl, abs(0xC001))),
            Item::Op(Op::Ld(R8::L, R8::A)),
            Item::Op(Op::Ld16(R16::Hl, abs(0xC002))),
        ];
        assert_eq!(
            ops(items),
            [
                "ld hl, $C000",
                "add a, [hl]",
                "inc hl",
                "ld a, [hl+]",
                "dec hl",
                "ld l, a",
                "ld hl, $C002"
            ]
        );
    }

    /// Regression: `ld l, a` made `A` equal `L`, and loading `HL` must end that.
    #[test]
    fn moving_hl_changes_l() {
        for change in [
            Op::Ld16(R16::Hl, abs(0xC000)),
            Op::Inc16(R16::Hl),
            Op::Dec16(R16::Hl),
            Op::StA(Ind::HlInc),
            Op::AddHl(R16::De),
            Op::Pop(Stk::Hl),
        ] {
            let items = vec![
                Item::Op(Op::Ld16(R16::Hl, abs(0xC100))),
                Item::Op(Op::Ld(R8::L, R8::A)),
                Item::Op(Op::Ld(R8::H, R8::A)),
                Item::Op(change),
                Item::Op(Op::Ld(R8::A, R8::L)),
                Item::Op(Op::Ld(R8::A, R8::H)),
            ];
            let out = ops(items);
            assert!(
                out.ends_with(&["ld a, l".into(), "ld a, h".into()]),
                "{change}: {out:?}"
            );
        }
    }
    #[test]
    fn jumps_to_the_next_instruction_go() {
        let items = vec![
            Item::Jump(Some(Cond::Z), Label(1)),
            Item::Label(Label(0)),
            Item::Label(Label(1)),
            Item::Jump(None, Label(0)),
            Item::Op(Op::Nop),
        ];
        assert_eq!(ops(items), ["L0:", "L1:", "jump L0", "nop"]);
    }
}
