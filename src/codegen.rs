//! SM83 code generation and linking: turns the IR into a Game Boy ROM image.
//!
//! Every virtual register has a fixed byte or two in its function's static frame, and frames
//! overlap by call graph. Each IR instruction loads its operands into CPU registers, computes,
//! and stores the result, so no register value lives across instructions. Multiplication,
//! division, and shifts by a run-time amount call runtime routines that work on 32-bit values
//! in high RAM, which covers 8- and 16-bit and fixed-point operands exactly.

use std::collections::HashMap;

use crate::ir::{
    self, Addr, Arg, Base, BinOp, CmpOp, Conv, Dest, FnId, GlobalId, Inst, Operand, Param, Ret,
    RetVal, Term, UnOp, VReg, Width,
};
use crate::sm83::{Alu, Cond, Ind, Label, Op, R8, R16, Rot, Word};

#[derive(Debug, Clone, Default)]
pub struct Options {
    /// Build for the emulator tests: a cartridge with battery RAM, and an exit that saves the
    /// machine's memory there (see [`Dump`]).
    pub test_dump: bool,
}

pub struct Rom {
    pub bytes: Vec<u8>,
    /// Where each IR global lives.
    pub globals: Vec<u16>,
}

const WRAM: u16 = 0xC000;
const WRAM_END: u32 = 0xE000;
const ROM_END: usize = 0x8000;
const CODE_START: usize = 0x150;

/// High RAM scratch for the runtime routines: two 32-bit operands, a 32-bit remainder, a loop
/// counter, and two sign flags. `EXIT` holds the exit status while the test exit runs.
const ACC: u8 = 0x80;
const OPND: u8 = 0x84;
const REM: u8 = 0x88;
const CNT: u8 = 0x8C;
const SGN: u8 = 0x8D;
const EXIT: u8 = 0x90;

/// The DMG boot ROM checks these bytes at 0x104.
const LOGO: [u8; 48] = [
    0xCE, 0xED, 0x66, 0x66, 0xCC, 0x0D, 0x00, 0x0B, 0x03, 0x73, 0x00, 0x83, 0x00, 0x0C, 0x00, 0x0D,
    0x00, 0x08, 0x11, 0x1F, 0x88, 0x89, 0x00, 0x0E, 0xDC, 0xCC, 0x6E, 0xE6, 0xDD, 0xDD, 0xD9, 0x99,
    0xBB, 0xBB, 0x67, 0x63, 0x6E, 0x0E, 0xEC, 0xCC, 0xDD, 0xDC, 0x99, 0x9F, 0xBB, 0xB9, 0x33, 0x3E,
];

enum Item {
    Label(Label),
    Op(Op),
    Bytes(Vec<u8>),
    Word(Word),
}

impl Item {
    fn size(&self) -> usize {
        match self {
            Item::Label(_) => 0,
            Item::Op(op) => op.size(),
            Item::Bytes(b) => b.len(),
            Item::Word(_) => 2,
        }
    }
}

struct Runtime {
    memcpy: Label,
    memset: Label,
    mul32: Label,
    sdiv32: Label,
    shl32: Label,
    shr32: Label,
    sar32: Label,
    trap: Label,
    exit: Label,
}

struct Gen<'m> {
    m: &'m ir::Module,
    items: Vec<Item>,
    next_label: u32,
    fn_labels: Vec<Label>,
    /// Address of each global in RAM or hardware, or the label of its read-only data.
    global_at: Vec<Word>,
    /// Per function: each register's address, each slot's address, and the aggregate return area.
    reg_at: Vec<Vec<u16>>,
    slot_at: Vec<Vec<u16>>,
    ret_at: Vec<u16>,
    rt: Runtime,
    /// The function being generated.
    cur: usize,
}

/// Compiles the program whose entry point is `main`.
pub fn compile(m: &ir::Module, opts: &Options) -> Result<Rom, String> {
    let main = m
        .fn_named("main")
        .ok_or("the program has no `main` function")?;
    let mf = &m.fns[main.0];
    if !mf.params.is_empty() {
        return Err("`main` cannot take parameters".into());
    }
    if matches!(mf.ret, Ret::Mem(_)) {
        return Err("`main` must return `void` or a scalar".into());
    }
    let mut next_label = 0;
    let mut label = || {
        next_label += 1;
        Label(next_label - 1)
    };
    let rt = Runtime {
        memcpy: label(),
        memset: label(),
        mul32: label(),
        sdiv32: label(),
        shl32: label(),
        shr32: label(),
        sar32: label(),
        trap: label(),
        exit: label(),
    };
    let fn_labels: Vec<Label> = m.fns.iter().map(|_| label()).collect();
    let mut global_at = Vec::new();
    let mut ram = u32::from(WRAM);
    let mut image = Vec::new();
    for g in &m.globals {
        global_at.push(match (g.addr, g.readonly) {
            (Some(addr), _) => Word::Abs(addr),
            (None, true) => Word::Label(label(), 0),
            (None, false) => {
                image.push(GlobalId(global_at.len()));
                let at = ram;
                ram += u32::from(g.size);
                Word::Abs(at as u16)
            }
        });
    }
    let globals_end = ram;
    let mut reg_at = Vec::new();
    let mut slot_at = Vec::new();
    let mut ret_at = Vec::new();
    let mut sizes = Vec::new();
    for f in &m.fns {
        let regs: u32 = f.vregs.iter().map(|w| u32::from(w.bytes())).sum();
        let slots: u32 = f.slots.iter().map(|&s| u32::from(s)).sum();
        let ret = match f.ret {
            Ret::Mem(n) => u32::from(n),
            _ => 0,
        };
        sizes.push(regs + slots + ret);
    }
    let offsets = m.frame_offsets(|f| sizes[f]);
    let mut frames_end = globals_end;
    for (f, &off) in m.fns.iter().zip(&offsets) {
        let mut at = globals_end + off;
        let mut take = |n: u32| {
            let a = at;
            at += n;
            a as u16
        };
        reg_at.push(f.vregs.iter().map(|w| take(u32::from(w.bytes()))).collect());
        slot_at.push(f.slots.iter().map(|&s| take(u32::from(s))).collect());
        ret_at.push(match f.ret {
            Ret::Mem(n) => take(u32::from(n)),
            _ => 0,
        });
        frames_end = frames_end.max(at);
    }
    // Return addresses on the stack: one per call from the startup code down the deepest call
    // chain, plus one for a runtime routine called at the bottom.
    let stack = 2 * (m.call_depth(main.0) + 1);
    let ram_needed = frames_end - u32::from(WRAM) + stack;
    if frames_end + stack > WRAM_END {
        return Err(format!(
            "the program needs {ram_needed} bytes of RAM, but the Game Boy has {}",
            WRAM_END - u32::from(WRAM)
        ));
    }
    let mut g = Gen {
        m,
        items: Vec::new(),
        next_label,
        fn_labels,
        global_at,
        reg_at,
        slot_at,
        ret_at,
        rt,
        cur: 0,
    };
    let image_label = g.label();
    g.startup(main, image_label, globals_end - u32::from(WRAM), opts);
    g.runtime(opts);
    for f in 0..m.fns.len() {
        g.function(f);
    }
    for (i, global) in m.globals.iter().enumerate() {
        if let (None, true, Word::Label(l, _)) = (global.addr, global.readonly, g.global_at[i]) {
            g.items.push(Item::Label(l));
            g.data(global.init.as_ref().expect("read-only globals have data"));
        }
    }
    g.items.push(Item::Label(image_label));
    for id in image {
        g.data(
            m.globals[id.0]
                .init
                .as_ref()
                .expect("RAM globals start initialized"),
        );
    }
    let bytes = g.link(opts)?;
    let globals = g
        .global_at
        .iter()
        .map(|w| match *w {
            Word::Abs(a) => a,
            Word::Label(l, off) => g.resolved(l, &bytes).wrapping_add(off),
        })
        .collect();
    Ok(Rom { bytes, globals })
}

impl Gen<'_> {
    fn label(&mut self) -> Label {
        self.next_label += 1;
        Label(self.next_label - 1)
    }

    fn op(&mut self, op: Op) {
        self.items.push(Item::Op(op));
    }

    fn ops(&mut self, ops: impl IntoIterator<Item = Op>) {
        for op in ops {
            self.op(op);
        }
    }

    fn at(&mut self, l: Label) {
        self.items.push(Item::Label(l));
    }

    fn data(&mut self, data: &ir::Data) {
        let mut at = 0usize;
        let mut relocs = data.relocs.clone();
        relocs.sort_by_key(|r| r.0);
        for (offset, target, addend) in relocs {
            let offset = usize::from(offset);
            self.items
                .push(Item::Bytes(data.bytes[at..offset].to_vec()));
            let w = match self.global_at[target.0] {
                Word::Abs(a) => Word::Abs(a.wrapping_add(addend)),
                Word::Label(l, off) => Word::Label(l, off.wrapping_add(addend)),
            };
            self.items.push(Item::Word(w));
            at = offset + 2;
        }
        self.items.push(Item::Bytes(data.bytes[at..].to_vec()));
    }

    /// Lays out the items from `CODE_START`, then builds the whole ROM.
    fn link(&self, opts: &Options) -> Result<Vec<u8>, String> {
        let addrs = self.label_addrs();
        let resolve = |l: Label| addrs[&l.0];
        let mut code = Vec::new();
        for item in &self.items {
            match item {
                Item::Label(_) => {}
                Item::Op(op) => op.encode(&resolve, &mut code),
                Item::Bytes(b) => code.extend(b),
                Item::Word(w) => {
                    let v = match *w {
                        Word::Abs(a) => a,
                        Word::Label(l, off) => resolve(l).wrapping_add(off),
                    };
                    code.extend(v.to_le_bytes());
                }
            }
        }
        if CODE_START + code.len() > ROM_END {
            return Err(format!(
                "the program needs {} bytes of ROM, but only {} fit without bank switching",
                CODE_START + code.len(),
                ROM_END
            ));
        }
        let mut rom = vec![0u8; ROM_END];
        rom[CODE_START..CODE_START + code.len()].copy_from_slice(&code);
        let start = (CODE_START as u16).to_le_bytes();
        rom[0x100..0x104].copy_from_slice(&[0x00, 0xC3, start[0], start[1]]);
        rom[0x104..0x134].copy_from_slice(&LOGO);
        rom[0x134..0x13C].copy_from_slice(b"SPROCKET");
        // MBC1 with 32 KiB of battery RAM for the tests; otherwise a plain 32 KiB ROM.
        if opts.test_dump {
            rom[0x147] = 0x03;
            rom[0x149] = 0x03;
        }
        rom[0x14A] = 0x01;
        let mut check = 0u8;
        for &b in &rom[0x134..0x14D] {
            check = check.wrapping_sub(b).wrapping_sub(1);
        }
        rom[0x14D] = check;
        let sum = rom.iter().fold(0u16, |s, &b| s.wrapping_add(u16::from(b)));
        rom[0x14E..0x150].copy_from_slice(&sum.to_be_bytes());
        Ok(rom)
    }

    fn label_addrs(&self) -> HashMap<u32, u16> {
        let mut addrs = HashMap::new();
        let mut at = CODE_START;
        for item in &self.items {
            if let Item::Label(l) = item {
                addrs.insert(l.0, at as u16);
            }
            at += item.size();
        }
        addrs
    }

    fn resolved(&self, l: Label, _rom: &[u8]) -> u16 {
        self.label_addrs()[&l.0]
    }

    fn startup(&mut self, main: FnId, image: Label, image_len: u32, opts: &Options) {
        let stack_top = WRAM_END as u16;
        self.ops([Op::Di, Op::Ld16(R16::Sp, Word::Abs(stack_top))]);
        if image_len > 0 {
            self.ops([
                Op::Ld16(R16::Hl, Word::Label(image, 0)),
                Op::Ld16(R16::De, Word::Abs(WRAM)),
                Op::Ld16(R16::Bc, Word::Abs(image_len as u16)),
                Op::Call(None, Word::Label(self.rt.memcpy, 0)),
            ]);
        }
        self.op(Op::Call(None, Word::Label(self.fn_labels[main.0], 0)));
        match self.m.fns[main.0].ret {
            Ret::Value(Width::W8) => self.ops([Op::Ld(R8::L, R8::A), Op::LdI(R8::H, 0)]),
            Ret::Value(Width::W16) => {}
            _ => self.op(Op::Ld16(R16::Hl, Word::Abs(0))),
        }
        let exit = self.rt.exit;
        let trap = self.rt.trap;
        self.ops([Op::LdI(R8::B, 0), Op::Jp(None, Word::Label(exit, 0))]);
        self.at(trap);
        self.ops([
            Op::Ld16(R16::Hl, Word::Abs(0)),
            Op::LdI(R8::B, 1),
            Op::Jp(None, Word::Label(exit, 0)),
        ]);
        self.at(exit);
        if opts.test_dump {
            self.test_exit();
        }
        let halt = self.label();
        self.at(halt);
        self.op(Op::Jp(None, Word::Label(halt, 0)));
    }

    /// Saves the result (`HL`), the status (`B`), and memory to battery RAM, for [`Dump`].
    fn test_exit(&mut self) {
        let memcpy = Word::Label(self.rt.memcpy, 0);
        let copy = |g: &mut Self, from: u16, to: u16, len: u16| {
            g.ops([
                Op::Ld16(R16::Hl, Word::Abs(from)),
                Op::Ld16(R16::De, Word::Abs(to)),
                Op::Ld16(R16::Bc, Word::Abs(len)),
                Op::Call(None, memcpy),
            ]);
        };
        let bank = |g: &mut Self, n: u8| g.ops([Op::LdI(R8::A, n), Op::StAAbs(Word::Abs(0x4000))]);
        self.ops([
            Op::Ld(R8::A, R8::L),
            Op::SthA(EXIT),
            Op::Ld(R8::A, R8::H),
            Op::SthA(EXIT + 1),
            Op::Ld(R8::A, R8::B),
            Op::SthA(EXIT + 2),
            Op::LdI(R8::A, 0x0A),
            Op::StAAbs(Word::Abs(0x0000)),
            Op::LdI(R8::A, 0x01),
            Op::StAAbs(Word::Abs(0x6000)),
        ]);
        bank(self, 2);
        copy(self, 0xFF00, 0xA000, 0x100);
        for i in 0..3 {
            self.ops([
                Op::LdhA(EXIT + i),
                Op::StAAbs(Word::Abs(0xA100 + u16::from(i))),
            ]);
        }
        let off = self.label();
        let wait = self.label();
        self.ops([
            Op::LdhA(0x40),
            Op::Bit(7, R8::A),
            Op::Jp(Some(Cond::Z), Word::Label(off, 0)),
        ]);
        self.at(wait);
        self.ops([
            Op::LdhA(0x44),
            Op::ArithI(Alu::Cp, 144),
            Op::Jp(Some(Cond::Nz), Word::Label(wait, 0)),
            Op::Arith(Alu::Xor, R8::A),
            Op::SthA(0x40),
        ]);
        self.at(off);
        copy(self, 0xFE00, 0xA200, 0xA0);
        bank(self, 0);
        copy(self, 0xC000, 0xA000, 0x2000);
        bank(self, 1);
        copy(self, 0x8000, 0xA000, 0x2000);
        bank(self, 3);
        for (i, b) in DUMP_MARKER.iter().enumerate() {
            self.ops([Op::LdI(R8::A, *b), Op::StAAbs(Word::Abs(0xA000 + i as u16))]);
        }
    }

    fn runtime(&mut self, _opts: &Options) {
        let rt = Runtime { ..self.rt };
        let jp = |cc, l: Label| Op::Jp(cc, Word::Label(l, 0));

        // memcpy: copies BC (at least 1) bytes from HL to DE, lowest address first.
        self.at(rt.memcpy);
        let l = self.label();
        self.at(l);
        self.ops([
            Op::LdA(Ind::HlInc),
            Op::StA(Ind::De),
            Op::Inc16(R16::De),
            Op::Dec16(R16::Bc),
            Op::Ld(R8::A, R8::B),
            Op::Arith(Alu::Or, R8::C),
            jp(Some(Cond::Nz), l),
            Op::Ret(None),
        ]);

        // memset: fills BC (at least 1) bytes at HL with E.
        self.at(rt.memset);
        let l = self.label();
        self.at(l);
        self.ops([
            Op::Ld(R8::A, R8::E),
            Op::StA(Ind::HlInc),
            Op::Dec16(R16::Bc),
            Op::Ld(R8::A, R8::B),
            Op::Arith(Alu::Or, R8::C),
            jp(Some(Cond::Nz), l),
            Op::Ret(None),
        ]);

        // mul32: ACC = ACC * OPND, keeping the low 32 bits.
        self.at(rt.mul32);
        self.op(Op::Arith(Alu::Xor, R8::A));
        for i in 0..4 {
            self.op(Op::SthA(REM + i));
        }
        self.ops([Op::LdI(R8::A, 32), Op::SthA(CNT)]);
        let lp = self.label();
        let skip = self.label();
        self.at(lp);
        self.shift_right(OPND, Rot::Srl);
        self.op(jp(Some(Cond::Nc), skip));
        for i in 0..4 {
            self.ops([
                Op::LdhA(REM + i),
                Op::Ld(R8::B, R8::A),
                Op::LdhA(ACC + i),
                Op::Arith(if i == 0 { Alu::Add } else { Alu::Adc }, R8::B),
                Op::SthA(REM + i),
            ]);
        }
        self.at(skip);
        self.shift_left(ACC);
        self.ops([
            Op::LdhA(CNT),
            Op::Dec(R8::A),
            Op::SthA(CNT),
            jp(Some(Cond::Nz), lp),
        ]);
        for i in 0..4 {
            self.ops([Op::LdhA(REM + i), Op::SthA(ACC + i)]);
        }
        self.op(Op::Ret(None));

        // shl32 / shr32: ACC shifted by DE bits; 32 or more gives 0.
        for (label, left) in [(rt.shl32, true), (rt.shr32, false)] {
            self.at(label);
            let zero = self.label();
            let lp = self.label();
            self.ops([
                Op::Ld(R8::A, R8::D),
                Op::Arith(Alu::Or, R8::A),
                jp(Some(Cond::Nz), zero),
                Op::Ld(R8::A, R8::E),
                Op::ArithI(Alu::Cp, 32),
                jp(Some(Cond::Nc), zero),
                Op::Arith(Alu::Or, R8::A),
                Op::Ret(Some(Cond::Z)),
            ]);
            self.at(lp);
            if left {
                self.shift_left(ACC);
            } else {
                self.shift_right(ACC, Rot::Srl);
            }
            self.ops([Op::Dec(R8::E), jp(Some(Cond::Nz), lp), Op::Ret(None)]);
            self.at(zero);
            self.op(Op::Arith(Alu::Xor, R8::A));
            for i in 0..4 {
                self.op(Op::SthA(ACC + i));
            }
            self.op(Op::Ret(None));
        }

        // sar32: ACC shifted right arithmetically by DE bits; 31 or more fills with the sign.
        self.at(rt.sar32);
        let clamp = self.label();
        let ok = self.label();
        let lp = self.label();
        self.ops([
            Op::Ld(R8::A, R8::D),
            Op::Arith(Alu::Or, R8::A),
            jp(Some(Cond::Nz), clamp),
            Op::Ld(R8::A, R8::E),
            Op::ArithI(Alu::Cp, 32),
            jp(Some(Cond::C), ok),
        ]);
        self.at(clamp);
        self.op(Op::LdI(R8::E, 31));
        self.at(ok);
        self.ops([
            Op::Ld(R8::A, R8::E),
            Op::Arith(Alu::Or, R8::A),
            Op::Ret(Some(Cond::Z)),
        ]);
        self.at(lp);
        self.shift_right(ACC, Rot::Sra);
        self.ops([Op::Dec(R8::E), jp(Some(Cond::Nz), lp), Op::Ret(None)]);

        // sdiv32: signed ACC / OPND, truncating. Quotient in ACC, remainder (with the
        // dividend's sign) in REM. Dividing by zero gives all ones and the dividend.
        self.at(rt.sdiv32);
        let nonzero = self.label();
        self.ops([Op::LdhA(OPND), Op::Ld(R8::B, R8::A)]);
        for i in 1..4 {
            self.ops([
                Op::LdhA(OPND + i),
                Op::Arith(Alu::Or, R8::B),
                Op::Ld(R8::B, R8::A),
            ]);
        }
        self.op(jp(Some(Cond::Nz), nonzero));
        for i in 0..4 {
            self.ops([Op::LdhA(ACC + i), Op::SthA(REM + i)]);
        }
        self.op(Op::LdI(R8::A, 0xFF));
        for i in 0..4 {
            self.op(Op::SthA(ACC + i));
        }
        self.op(Op::Ret(None));
        self.at(nonzero);
        let acc_pos = self.label();
        let opnd_pos = self.label();
        self.ops([
            Op::LdhA(ACC + 3),
            Op::ArithI(Alu::And, 0x80),
            Op::SthA(SGN),
            Op::Ld(R8::B, R8::A),
            Op::LdhA(OPND + 3),
            Op::ArithI(Alu::And, 0x80),
            Op::Arith(Alu::Xor, R8::B),
            Op::SthA(SGN + 1),
            Op::Ld(R8::A, R8::B),
            Op::Arith(Alu::Or, R8::A),
            jp(Some(Cond::Z), acc_pos),
        ]);
        self.negate(ACC);
        self.at(acc_pos);
        self.ops([
            Op::LdhA(OPND + 3),
            Op::Bit(7, R8::A),
            jp(Some(Cond::Z), opnd_pos),
        ]);
        self.negate(OPND);
        self.at(opnd_pos);
        self.op(Op::Arith(Alu::Xor, R8::A));
        for i in 0..4 {
            self.op(Op::SthA(REM + i));
        }
        self.ops([Op::LdI(R8::A, 32), Op::SthA(CNT)]);
        let lp = self.label();
        let no = self.label();
        self.at(lp);
        self.shift_left(ACC);
        for i in 0..4 {
            self.ops([Op::LdhA(REM + i), Op::Cb(Rot::Rl, R8::A), Op::SthA(REM + i)]);
        }
        let parts = [R8::B, R8::C, R8::D, R8::E];
        for (i, r) in parts.iter().enumerate() {
            let i = i as u8;
            self.ops([
                Op::LdhA(OPND + i),
                Op::Ld(*r, R8::A),
                Op::LdhA(REM + i),
                Op::Arith(if i == 0 { Alu::Sub } else { Alu::Sbc }, *r),
                Op::Ld(*r, R8::A),
            ]);
        }
        self.op(jp(Some(Cond::C), no));
        for (i, r) in parts.iter().enumerate() {
            self.ops([Op::Ld(R8::A, *r), Op::SthA(REM + i as u8)]);
        }
        self.ops([Op::LdhA(ACC), Op::ArithI(Alu::Or, 1), Op::SthA(ACC)]);
        self.at(no);
        self.ops([
            Op::LdhA(CNT),
            Op::Dec(R8::A),
            Op::SthA(CNT),
            jp(Some(Cond::Nz), lp),
        ]);
        let q_pos = self.label();
        let r_pos = self.label();
        self.ops([
            Op::LdhA(SGN + 1),
            Op::Arith(Alu::Or, R8::A),
            jp(Some(Cond::Z), q_pos),
        ]);
        self.negate(ACC);
        self.at(q_pos);
        self.ops([
            Op::LdhA(SGN),
            Op::Arith(Alu::Or, R8::A),
            jp(Some(Cond::Z), r_pos),
        ]);
        self.negate(REM);
        self.at(r_pos);
        self.op(Op::Ret(None));
    }

    /// Shifts the 32-bit value at `at` left by one; the top bit goes to the carry flag.
    fn shift_left(&mut self, at: u8) {
        for i in 0..4 {
            let rot = if i == 0 { Rot::Sla } else { Rot::Rl };
            self.ops([Op::LdhA(at + i), Op::Cb(rot, R8::A), Op::SthA(at + i)]);
        }
    }

    /// Shifts the 32-bit value at `at` right by one with `top` (`srl` or `sra`); the low bit
    /// goes to the carry flag.
    fn shift_right(&mut self, at: u8, top: Rot) {
        for i in (0..4).rev() {
            let rot = if i == 3 { top } else { Rot::Rr };
            self.ops([Op::LdhA(at + i), Op::Cb(rot, R8::A), Op::SthA(at + i)]);
        }
    }

    /// Negates the 32-bit value at `at`.
    fn negate(&mut self, at: u8) {
        for i in 0..4 {
            self.ops([
                Op::LdhA(at + i),
                Op::Cpl,
                Op::ArithI(if i == 0 { Alu::Add } else { Alu::Adc }, u8::from(i == 0)),
                Op::SthA(at + i),
            ]);
        }
    }

    fn reg(&self, r: VReg) -> u16 {
        self.reg_at[self.cur][r.0 as usize]
    }

    fn width(&self, r: VReg) -> Width {
        self.m.fns[self.cur].vregs[r.0 as usize]
    }

    /// `A` = the operand's low byte.
    fn load_a(&mut self, o: Operand) {
        match o {
            Operand::Imm(v) => self.op(Op::LdI(R8::A, v as u8)),
            Operand::Reg(r) => self.op(Op::LdAAbs(Word::Abs(self.reg(r)))),
        }
    }

    /// `A` = the operand's high byte.
    fn load_a_hi(&mut self, o: Operand) {
        match o {
            Operand::Imm(v) => self.op(Op::LdI(R8::A, (v >> 8) as u8)),
            Operand::Reg(r) => self.op(Op::LdAAbs(Word::Abs(self.reg(r) + 1))),
        }
    }

    /// `HL` = a 16-bit operand.
    fn load_hl(&mut self, o: Operand) {
        match o {
            Operand::Imm(v) => self.op(Op::Ld16(R16::Hl, Word::Abs(v))),
            Operand::Reg(r) => {
                let at = self.reg(r);
                self.ops([
                    Op::LdAAbs(Word::Abs(at)),
                    Op::Ld(R8::L, R8::A),
                    Op::LdAAbs(Word::Abs(at + 1)),
                    Op::Ld(R8::H, R8::A),
                ]);
            }
        }
    }

    /// `DE` = a 16-bit operand.
    fn load_de(&mut self, o: Operand) {
        match o {
            Operand::Imm(v) => self.op(Op::Ld16(R16::De, Word::Abs(v))),
            Operand::Reg(r) => {
                let at = self.reg(r);
                self.ops([
                    Op::LdAAbs(Word::Abs(at)),
                    Op::Ld(R8::E, R8::A),
                    Op::LdAAbs(Word::Abs(at + 1)),
                    Op::Ld(R8::D, R8::A),
                ]);
            }
        }
    }

    fn store_a(&mut self, r: VReg) {
        self.op(Op::StAAbs(Word::Abs(self.reg(r))));
    }

    fn store_hl(&mut self, r: VReg) {
        let at = self.reg(r);
        self.ops([
            Op::Ld(R8::A, R8::L),
            Op::StAAbs(Word::Abs(at)),
            Op::Ld(R8::A, R8::H),
            Op::StAAbs(Word::Abs(at + 1)),
        ]);
    }

    /// `HL` = the address. Uses `A`, `BC`, and `HL` only.
    fn addr_hl(&mut self, a: &Addr) {
        match a.base {
            Base::Global(g) => {
                let w = match self.global_at[g.0] {
                    Word::Abs(v) => Word::Abs(v.wrapping_add(a.offset)),
                    Word::Label(l, off) => Word::Label(l, off.wrapping_add(a.offset)),
                };
                self.op(Op::Ld16(R16::Hl, w));
            }
            Base::Slot(s) => {
                let at = self.slot_at[self.cur][s.0 as usize].wrapping_add(a.offset);
                self.op(Op::Ld16(R16::Hl, Word::Abs(at)));
            }
            Base::Reg(r) => {
                self.load_hl(Operand::Reg(r));
                if a.offset != 0 {
                    self.ops([Op::Ld16(R16::Bc, Word::Abs(a.offset)), Op::AddHl(R16::Bc)]);
                }
            }
        }
    }

    /// Copies `len` bytes: `HL` = source and `DE` = destination are set by the caller.
    fn call_memcpy(&mut self, len: u16) {
        self.ops([
            Op::Ld16(R16::Bc, Word::Abs(len)),
            Op::Call(None, Word::Label(self.rt.memcpy, 0)),
        ]);
    }

    /// Loads a 32-bit runtime operand at `at` from `o`, of width `w`, extending it.
    fn load32(&mut self, at: u8, o: Operand, w: Width, signed: bool) {
        self.load_a(o);
        self.op(Op::SthA(at));
        let mut top = at;
        if w == Width::W16 {
            self.load_a_hi(o);
            self.op(Op::SthA(at + 1));
            top = at + 1;
        }
        if signed {
            self.ops([Op::Rla, Op::Arith(Alu::Sbc, R8::A)]);
        } else {
            self.op(Op::Arith(Alu::Xor, R8::A));
        }
        for i in top + 1..at + 4 {
            self.op(Op::SthA(i));
        }
    }

    /// Stores the low bytes of the 32-bit value at `at` into `dst`.
    fn store32(&mut self, at: u8, dst: VReg) {
        let to = self.reg(dst);
        self.ops([Op::LdhA(at), Op::StAAbs(Word::Abs(to))]);
        if self.width(dst) == Width::W16 {
            self.ops([Op::LdhA(at + 1), Op::StAAbs(Word::Abs(to + 1))]);
        }
    }

    /// `DE` = a shift amount, zero-extended.
    fn amount_de(&mut self, o: Operand) {
        match o {
            Operand::Reg(r) if self.width(r) == Width::W8 => {
                self.load_a(o);
                self.ops([Op::Ld(R8::E, R8::A), Op::LdI(R8::D, 0)]);
            }
            _ => self.load_de(o),
        }
    }

    fn call_rt(&mut self, l: Label) {
        self.op(Op::Call(None, Word::Label(l, 0)));
    }

    fn function(&mut self, f: usize) {
        self.cur = f;
        let func = &self.m.fns[f];
        let block_labels: Vec<Label> = func.blocks.iter().map(|_| self.label()).collect();
        let entry = self.fn_labels[f];
        self.at(entry);
        for (i, block) in func.blocks.iter().enumerate() {
            self.at(block_labels[i]);
            for inst in &block.insts {
                self.inst(inst);
            }
            let next = block_labels.get(i + 1).copied();
            self.term(&block.term, &block_labels, next);
        }
    }

    fn inst(&mut self, inst: &Inst) {
        match inst {
            Inst::Copy { dst, src } => match self.width(*dst) {
                Width::W8 => {
                    self.load_a(*src);
                    self.store_a(*dst);
                }
                Width::W16 => {
                    self.load_hl(*src);
                    self.store_hl(*dst);
                }
            },
            Inst::Unary { op, dst, src } => match self.width(*dst) {
                Width::W8 => {
                    self.load_a(*src);
                    self.op(Op::Cpl);
                    if *op == UnOp::Neg {
                        self.op(Op::Inc(R8::A));
                    }
                    self.store_a(*dst);
                }
                Width::W16 => {
                    self.load_hl(*src);
                    self.ops([
                        Op::Ld(R8::A, R8::L),
                        Op::Cpl,
                        Op::Ld(R8::L, R8::A),
                        Op::Ld(R8::A, R8::H),
                        Op::Cpl,
                        Op::Ld(R8::H, R8::A),
                    ]);
                    if *op == UnOp::Neg {
                        self.op(Op::Inc16(R16::Hl));
                    }
                    self.store_hl(*dst);
                }
            },
            Inst::Binary { op, dst, a, b } => self.binary(*op, *dst, *a, *b),
            Inst::Cmp {
                op,
                width,
                dst,
                a,
                b,
            } => self.cmp(*op, *width, *dst, *a, *b),
            Inst::Conv { op, dst, src } => {
                self.load_a(*src);
                let at = self.reg(*dst);
                match op {
                    Conv::Trunc => self.store_a(*dst),
                    Conv::Zext => self.ops([
                        Op::StAAbs(Word::Abs(at)),
                        Op::Arith(Alu::Xor, R8::A),
                        Op::StAAbs(Word::Abs(at + 1)),
                    ]),
                    Conv::Sext => self.ops([
                        Op::StAAbs(Word::Abs(at)),
                        Op::Rla,
                        Op::Arith(Alu::Sbc, R8::A),
                        Op::StAAbs(Word::Abs(at + 1)),
                    ]),
                }
            }
            Inst::AddrOf { dst, addr } => {
                self.addr_hl(addr);
                self.store_hl(*dst);
            }
            Inst::Load { dst, addr, .. } => {
                self.addr_hl(addr);
                let at = self.reg(*dst);
                match self.width(*dst) {
                    Width::W8 => self.ops([Op::Ld(R8::A, R8::HlInd), Op::StAAbs(Word::Abs(at))]),
                    Width::W16 => self.ops([
                        Op::LdA(Ind::HlInc),
                        Op::StAAbs(Word::Abs(at)),
                        Op::Ld(R8::A, R8::HlInd),
                        Op::StAAbs(Word::Abs(at + 1)),
                    ]),
                }
            }
            Inst::Store {
                width, addr, src, ..
            } => {
                self.addr_hl(addr);
                self.load_a(*src);
                match width {
                    Width::W8 => self.op(Op::Ld(R8::HlInd, R8::A)),
                    Width::W16 => {
                        self.op(Op::StA(Ind::HlInc));
                        self.load_a_hi(*src);
                        self.op(Op::Ld(R8::HlInd, R8::A));
                    }
                }
            }
            Inst::MemCopy { dst, src, len, .. } => {
                self.addr_hl(dst);
                self.ops([Op::Ld(R8::D, R8::H), Op::Ld(R8::E, R8::L)]);
                self.addr_hl(src);
                self.call_memcpy(*len);
            }
            Inst::MemSet { dst, byte, len, .. } => {
                self.addr_hl(dst);
                self.ops([
                    Op::Ld16(R16::Bc, Word::Abs(*len)),
                    Op::LdI(R8::E, *byte),
                    Op::Call(None, Word::Label(self.rt.memset, 0)),
                ]);
            }
            Inst::Call { func, args, dst } => self.call(*func, args, dst.as_ref()),
        }
    }

    fn binary(&mut self, op: BinOp, dst: VReg, a: Operand, b: Operand) {
        let w = self.width(dst);
        let alu = match op {
            BinOp::Add => Some((Alu::Add, Alu::Adc)),
            BinOp::Sub => Some((Alu::Sub, Alu::Sbc)),
            BinOp::And => Some((Alu::And, Alu::And)),
            BinOp::Or => Some((Alu::Or, Alu::Or)),
            BinOp::Xor => Some((Alu::Xor, Alu::Xor)),
            _ => None,
        };
        if let Some((lo, hi)) = alu {
            match w {
                Width::W8 => {
                    self.load_a(b);
                    self.op(Op::Ld(R8::B, R8::A));
                    self.load_a(a);
                    self.op(Op::Arith(lo, R8::B));
                    self.store_a(dst);
                }
                Width::W16 => {
                    self.load_de(b);
                    self.load_hl(a);
                    self.ops([
                        Op::Ld(R8::A, R8::L),
                        Op::Arith(lo, R8::E),
                        Op::Ld(R8::L, R8::A),
                        Op::Ld(R8::A, R8::H),
                        Op::Arith(hi, R8::D),
                        Op::Ld(R8::H, R8::A),
                    ]);
                    self.store_hl(dst);
                }
            }
            return;
        }
        let rt = Runtime { ..self.rt };
        match op {
            BinOp::Mul => {
                self.load32(ACC, a, w, false);
                self.load32(OPND, b, w, false);
                self.call_rt(rt.mul32);
                self.store32(ACC, dst);
            }
            BinOp::DivU | BinOp::RemU | BinOp::DivS | BinOp::RemS => {
                let signed = matches!(op, BinOp::DivS | BinOp::RemS);
                self.load32(ACC, a, w, signed);
                self.load32(OPND, b, w, signed);
                self.call_rt(rt.sdiv32);
                let from = if matches!(op, BinOp::DivU | BinOp::DivS) {
                    ACC
                } else {
                    REM
                };
                self.store32(from, dst);
            }
            BinOp::Shl | BinOp::ShrU | BinOp::ShrS => {
                self.load32(ACC, a, w, op == BinOp::ShrS);
                self.amount_de(b);
                let l = match op {
                    BinOp::Shl => rt.shl32,
                    BinOp::ShrU => rt.shr32,
                    _ => rt.sar32,
                };
                self.call_rt(l);
                self.store32(ACC, dst);
            }
            BinOp::FixMul(frac) => {
                self.load32(ACC, a, w, true);
                self.load32(OPND, b, w, true);
                self.call_rt(rt.mul32);
                self.op(Op::Ld16(R16::De, Word::Abs(u16::from(frac))));
                self.call_rt(rt.sar32);
                self.store32(ACC, dst);
            }
            BinOp::FixDiv(frac) => {
                self.load32(ACC, a, w, true);
                self.op(Op::Ld16(R16::De, Word::Abs(u16::from(frac))));
                self.call_rt(rt.shl32);
                self.load32(OPND, b, w, true);
                self.call_rt(rt.sdiv32);
                self.store32(ACC, dst);
            }
            _ => unreachable!("handled above"),
        }
    }

    /// Sets `dst` to 1 or 0 from the flags: Z set (`Some(true)`), Z clear (`Some(false)`), or
    /// carry set (`None`).
    fn cmp(&mut self, op: CmpOp, w: Width, dst: VReg, a: Operand, b: Operand) {
        let signed = matches!(op, CmpOp::LtS | CmpOp::LeS);
        // `a <= b` is `!(b < a)`.
        let (x, y) = if matches!(op, CmpOp::LeU | CmpOp::LeS) {
            (b, a)
        } else {
            (a, b)
        };
        let flip = |g: &mut Self| {
            if signed {
                g.op(Op::ArithI(Alu::Xor, 0x80));
            }
        };
        match w {
            Width::W8 => {
                self.load_a(y);
                flip(self);
                self.op(Op::Ld(R8::B, R8::A));
                self.load_a(x);
                flip(self);
                self.op(Op::Arith(Alu::Cp, R8::B));
            }
            Width::W16 => {
                self.load_de(y);
                self.load_hl(x);
                if matches!(op, CmpOp::Eq | CmpOp::Ne) {
                    self.ops([
                        Op::Ld(R8::A, R8::L),
                        Op::Arith(Alu::Xor, R8::E),
                        Op::Ld(R8::B, R8::A),
                        Op::Ld(R8::A, R8::H),
                        Op::Arith(Alu::Xor, R8::D),
                        Op::Arith(Alu::Or, R8::B),
                    ]);
                } else {
                    if signed {
                        self.ops([
                            Op::Ld(R8::A, R8::H),
                            Op::ArithI(Alu::Xor, 0x80),
                            Op::Ld(R8::H, R8::A),
                            Op::Ld(R8::A, R8::D),
                            Op::ArithI(Alu::Xor, 0x80),
                            Op::Ld(R8::D, R8::A),
                        ]);
                    }
                    self.ops([
                        Op::Ld(R8::A, R8::L),
                        Op::Arith(Alu::Sub, R8::E),
                        Op::Ld(R8::A, R8::H),
                        Op::Arith(Alu::Sbc, R8::D),
                    ]);
                }
            }
        }
        match op {
            CmpOp::Eq | CmpOp::Ne => {
                let skip_if = if op == CmpOp::Eq { Cond::Nz } else { Cond::Z };
                self.ops([Op::LdI(R8::A, 0), Op::Jr(Some(skip_if), 1), Op::Inc(R8::A)]);
            }
            CmpOp::LtU | CmpOp::LtS => {
                self.ops([Op::Arith(Alu::Sbc, R8::A), Op::ArithI(Alu::And, 1)]);
            }
            CmpOp::LeU | CmpOp::LeS => {
                self.ops([Op::Ccf, Op::Arith(Alu::Sbc, R8::A), Op::ArithI(Alu::And, 1)]);
            }
        }
        self.store_a(dst);
    }

    fn call(&mut self, func: FnId, args: &[Arg], dst: Option<&Dest>) {
        let callee = &self.m.fns[func.0];
        for (arg, param) in args.iter().zip(&callee.params) {
            match (arg, param) {
                (Arg::Value(o), Param::Reg(r)) => {
                    let to = self.reg_at[func.0][r.0 as usize];
                    let w = callee.vregs[r.0 as usize];
                    self.store_operand(*o, w, to);
                }
                (Arg::Value(o), Param::Scalar(s, w)) => {
                    let to = self.slot_at[func.0][s.0 as usize];
                    self.store_operand(*o, *w, to);
                }
                (Arg::Mem(a), Param::Mem(s)) => {
                    let to = self.slot_at[func.0][s.0 as usize];
                    let len = callee.slots[s.0 as usize];
                    self.op(Op::Ld16(R16::De, Word::Abs(to)));
                    self.addr_hl(a);
                    self.call_memcpy(len);
                }
                _ => unreachable!("the IR verifier checks argument kinds"),
            }
        }
        self.op(Op::Call(None, Word::Label(self.fn_labels[func.0], 0)));
        match dst {
            None => {}
            Some(Dest::Reg(r)) => match self.width(*r) {
                Width::W8 => self.store_a(*r),
                Width::W16 => self.store_hl(*r),
            },
            Some(Dest::Mem(a)) => {
                let Ret::Mem(len) = callee.ret else {
                    unreachable!("the IR verifier checks result kinds")
                };
                let from = self.ret_at[func.0];
                self.addr_hl(a);
                self.ops([
                    Op::Ld(R8::D, R8::H),
                    Op::Ld(R8::E, R8::L),
                    Op::Ld16(R16::Hl, Word::Abs(from)),
                ]);
                self.call_memcpy(len);
            }
        }
    }

    /// Stores an operand of width `w` at a fixed address.
    fn store_operand(&mut self, o: Operand, w: Width, to: u16) {
        self.load_a(o);
        self.op(Op::StAAbs(Word::Abs(to)));
        if w == Width::W16 {
            self.load_a_hi(o);
            self.op(Op::StAAbs(Word::Abs(to + 1)));
        }
    }

    fn term(&mut self, term: &Term, labels: &[Label], next: Option<Label>) {
        let to = |b: ir::BlockId| Word::Label(labels[b.0 as usize], 0);
        match term {
            Term::Jump(b) => {
                if Some(labels[b.0 as usize]) != next {
                    self.op(Op::Jp(None, to(*b)));
                }
            }
            Term::Branch { cond, then, els } => {
                self.load_a(*cond);
                self.ops([Op::Arith(Alu::Or, R8::A), Op::Jp(Some(Cond::Nz), to(*then))]);
                if Some(labels[els.0 as usize]) != next {
                    self.op(Op::Jp(None, to(*els)));
                }
            }
            Term::Switch {
                width,
                value,
                cases,
                default,
            } => {
                match width {
                    Width::W8 => {
                        self.load_a(*value);
                        for (v, b) in cases {
                            self.ops([
                                Op::ArithI(Alu::Cp, *v as u8),
                                Op::Jp(Some(Cond::Z), to(*b)),
                            ]);
                        }
                    }
                    Width::W16 => {
                        self.load_hl(*value);
                        for (v, b) in cases {
                            let skip = self.label();
                            self.ops([
                                Op::Ld(R8::A, R8::L),
                                Op::ArithI(Alu::Cp, *v as u8),
                                Op::Jp(Some(Cond::Nz), Word::Label(skip, 0)),
                                Op::Ld(R8::A, R8::H),
                                Op::ArithI(Alu::Cp, (*v >> 8) as u8),
                                Op::Jp(Some(Cond::Z), to(*b)),
                            ]);
                            self.at(skip);
                        }
                    }
                }
                self.op(Op::Jp(None, to(*default)));
            }
            Term::Return(None) => self.op(Op::Ret(None)),
            Term::Return(Some(RetVal::Value(o))) => {
                match self.m.fns[self.cur].ret {
                    Ret::Value(Width::W8) => self.load_a(*o),
                    _ => self.load_hl(*o),
                }
                self.op(Op::Ret(None));
            }
            Term::Return(Some(RetVal::Mem(a))) => {
                let Ret::Mem(len) = self.m.fns[self.cur].ret else {
                    unreachable!("the IR verifier checks returns")
                };
                let to = self.ret_at[self.cur];
                self.addr_hl(a);
                self.op(Op::Ld16(R16::De, Word::Abs(to)));
                self.call_memcpy(len);
                self.op(Op::Ret(None));
            }
            Term::Trap(_) => self.op(Op::Jp(None, Word::Label(self.rt.trap, 0))),
        }
    }
}

/// Written last by the test exit, so a reader knows the dump is complete.
pub const DUMP_MARKER: [u8; 4] = *b"SPRK";

/// The machine state a test ROM saves to battery RAM when it exits.
pub struct Dump {
    pub wram: Vec<u8>,
    pub vram: Vec<u8>,
    /// `0xFF00..=0xFFFF`: IO registers, high RAM, and IE, read before the LCD is turned off.
    pub high: Vec<u8>,
    pub oam: Vec<u8>,
    /// What `main` returned, or 0.
    pub result: u16,
    /// Whether the program trapped.
    pub trapped: bool,
}

impl Dump {
    /// Reads a battery RAM image, if the dump in it is complete.
    pub fn parse(sav: &[u8]) -> Option<Dump> {
        let bank = |n: usize| sav.get(n * 0x2000..(n + 1) * 0x2000);
        let marker = bank(3)?;
        if marker[..4] != DUMP_MARKER {
            return None;
        }
        let b2 = bank(2)?;
        Some(Dump {
            wram: bank(0)?.to_vec(),
            vram: bank(1)?.to_vec(),
            high: b2[..0x100].to_vec(),
            oam: b2[0x200..0x2A0].to_vec(),
            result: u16::from_le_bytes([b2[0x100], b2[0x101]]),
            trapped: b2[0x102] == 1,
        })
    }

    /// The byte at a WRAM, VRAM, OAM, or high address.
    pub fn byte(&self, addr: u16) -> u8 {
        let a = usize::from(addr);
        match addr {
            0x8000..=0x9FFF => self.vram[a - 0x8000],
            0xC000..=0xDFFF => self.wram[a - 0xC000],
            0xFE00..=0xFE9F => self.oam[a - 0xFE00],
            0xFF00..=0xFFFF => self.high[a - 0xFF00],
            _ => panic!("{addr:#06X} is not in the dump"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::load::load_mem;

    fn compile_src(src: &str) -> Result<Rom, String> {
        let (files, diags) = load_mem(&[("main.spk", src)]);
        assert!(diags.is_empty());
        let (program, diags) = crate::sema::check(&files);
        assert!(diags.is_empty(), "{diags:?}");
        compile(&crate::build::build(&files, &program), &Options::default())
    }

    fn error(src: &str) -> String {
        compile_src(src).err().expect("an error")
    }

    #[test]
    fn program_errors() {
        assert_eq!(error("void f() {}"), "the program has no `main` function");
        assert_eq!(error("void main(u8 a) {}"), "`main` cannot take parameters");
        assert_eq!(
            error("struct S { u8 a; } S main() { S s = {1}; return s; }"),
            "`main` must return `void` or a scalar"
        );
        assert!(
            error("u8 big[8000]; void f() { u8 more[200] = {}; } void main() { f(); }")
                .starts_with("the program needs 82")
        );
        assert!(compile_src("u8 big[8000]; void main() { u8 more[150] = {}; }").is_ok());
        assert!(
            error(
                "const u8 T[20000] = {}; const u8 U[20000] = {}; u8 main() { return T[1] + U[2]; }"
            )
            .starts_with("the program needs 40")
        );
    }

    /// rgbfix rewrites the logo and both checksums; a valid header comes back unchanged.
    #[test]
    fn header_matches_rgbfix() {
        for test_dump in [false, true] {
            let (files, _) = load_mem(&[("main.spk", "u8 g = 1; void main() { g++; }")]);
            let (program, _) = crate::sema::check(&files);
            let module = crate::build::build(&files, &program);
            let rom = compile(&module, &Options { test_dump }).unwrap();
            let tools = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tools/rgbds");
            let exe = tools.join(if cfg!(windows) {
                "rgbfix.exe"
            } else {
                "rgbfix"
            });
            assert!(
                exe.exists(),
                "missing {}; run `bash scripts/install-tools.sh`",
                exe.display()
            );
            let path = std::env::temp_dir()
                .join(format!("sprk-header-{}-{test_dump}.gb", std::process::id()));
            std::fs::write(&path, &rom.bytes).unwrap();
            let out = std::process::Command::new(exe)
                .arg("-v")
                .arg(&path)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            let fixed = std::fs::read(&path).unwrap();
            std::fs::remove_file(&path).unwrap();
            assert!(fixed == rom.bytes, "rgbfix changed the header");
        }
    }
}
