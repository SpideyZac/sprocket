//! SM83 code generation and linking: turns the IR into a Game Boy ROM image.
//!
//! Every virtual register has a home from [`regalloc`]: a CPU register, or a byte or two in its
//! function's static frame, and frames overlap by call graph. Each IR instruction works through
//! `A` and `HL`, reading operands where they live and writing the result home. Multiplication,
//! division, and shifts by a run-time amount call runtime routines that work on 32-bit values
//! in high RAM, which covers 8- and 16-bit and fixed-point operands exactly.

use std::collections::HashMap;

use crate::cartridge::{Cart, Header, Mbc};
use crate::ir::{
    self, Addr, Arg, Base, BinOp, CmpOp, Conv, Dest, FnId, GlobalId, Inst, Operand, Param, Ret,
    RetVal, SrcPos, Term, UnOp, VReg, Width,
};
use crate::opt::Report;
use crate::regalloc::{self, Home};
use crate::sm83::{self, Alu, Cond, Ind, Label, Op, R8, R16, Rot, Stk, Word};
use crate::{bank, cost, link};

pub use crate::opt::OptLevel;

#[derive(Debug, Clone, Default)]
pub struct Options {
    /// Build for the emulator tests: a cartridge with battery RAM, and an exit that saves the
    /// machine's memory there (see [`Dump`]).
    pub test_dump: bool,
    pub opt: OptLevel,
    /// Keep an assembly listing of the ROM in [`Rom::listing`].
    pub listing: bool,
    /// The memory bank controller to use, instead of the smallest that fits.
    pub mbc: Option<Mbc>,
    /// Give the cartridge battery-backed RAM even without `sram` globals, for globals placed in
    /// cartridge RAM.
    pub battery: bool,
    pub header: Header,
    /// For tests: bank the ROM with each function in a bank of its own, from this bank up, the
    /// banks at different addresses where they fit, so no two bytes of the ROM share an address.
    pub spread: Option<u16>,
    /// Execution counts from a profiled run, guiding the optimizer above `-O1`.
    pub profile: Option<std::sync::Arc<crate::freq::Counts>>,
    /// `--opt-bisect=N`: run only the first `N` optimization steps.
    pub opt_bisect: Option<u32>,
    /// For `sprk superopt`'s search: leave the superoptimizer's rules out of the peephole pass.
    pub skip_rules: bool,
}

pub struct Rom {
    pub bytes: Vec<u8>,
    /// Where each IR global lives, and its ROM bank: 0 for bank 0, RAM, and hardware; 1 for the
    /// upper half of a ROM without banking.
    pub globals: Vec<u16>,
    pub global_banks: Vec<u16>,
    pub cart: Cart,
    /// What the optimizer did.
    pub report: Report,
    pub usage: Usage,
    pub debug: DebugMap,
    /// The code as assembly, with its source positions, when [`Options::listing`] asks.
    pub listing: Option<Vec<Listing>>,
    /// With [`Options::opt_bisect`]: each optimization step, and whether it ran.
    pub bisect: Vec<String>,
}

/// A line of an assembly listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Listing {
    Label(String),
    /// The next instructions are this statement's.
    Pos(SrcPos),
    Code {
        addr: Far,
        bytes: Vec<u8>,
        text: String,
    },
}

/// Where the source went in the ROM and RAM, for the debugger, the profiler, and the editor.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DebugMap {
    /// Where each statement's code starts, in address order. Positions can share an address.
    pub lines: Vec<(Far, SrcPos)>,
    /// The code, in address order: each function's and the rest.
    pub code: Vec<(std::ops::Range<Far>, Code)>,
    /// Per IR function: each register's address. Only at `-O0`: optimized code keeps registers
    /// in CPU registers and shares memory between them.
    pub vregs: Option<Vec<Vec<u16>>>,
    /// Per IR function: each slot's address.
    pub slots: Vec<Vec<u16>>,
    /// Named addresses: functions, runtime routines, and globals, in address order.
    pub symbols: Vec<(Far, String)>,
    /// Loop headers with the least and most times their back edges can be taken per entry, in
    /// address order.
    pub loops: Vec<(Far, u32, u32)>,
}

impl DebugMap {
    /// The code `pc` is in, and where that code is.
    pub fn code_at(&self, pc: Far) -> Option<(std::ops::Range<Far>, Code)> {
        let i = self.code.partition_point(|(r, _)| r.start <= pc);
        let (r, c) = self.code.get(i.checked_sub(1)?)?;
        r.contains(&pc).then(|| (r.clone(), *c))
    }

    /// The statement `pc` is in: the last one starting at or before it in the same code, or the
    /// first in that code when `pc` is before them all (a function's entry).
    pub fn pos_at(&self, pc: Far) -> Option<SrcPos> {
        let (range, _) = self.code_at(pc)?;
        let i = self.lines.partition_point(|(a, _)| *a <= pc);
        match i.checked_sub(1).map(|i| self.lines[i]) {
            Some((a, p)) if range.contains(&a) => Some(p),
            _ => self
                .lines
                .iter()
                .find(|(a, _)| range.contains(a))
                .map(|(_, p)| *p),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Code {
    /// The startup code.
    Startup,
    /// Where an interrupt enters: it saves registers and calls this function, the handler.
    Entry(usize),
    /// Multiplication, division, shifts, copies, and the trap and exit routines.
    Runtime,
    Function(usize),
    /// Sequences `-Oz` shares between functions.
    Shared,
    /// Where calls to this function from other banks go.
    Trampoline(usize),
}

/// Where the ROM and RAM go.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Usage {
    /// Bytes of ROM in use, from address 0: the header, code, and data.
    pub rom: u32,
    /// Bytes of ROM the cartridge has.
    pub rom_size: u32,
    /// A banked ROM's bytes in use in each bank, bank 0 counted from address 0; empty for a
    /// ROM without banking.
    pub banks: Vec<u32>,
    /// A banked ROM's bank for each function.
    pub fn_banks: Vec<u16>,
    /// Bytes of trampolines for calls between banks.
    pub trampolines: u32,
    /// The startup code with the interrupt entries, the runtime routines, and the sequences
    /// `-Oz` shares between functions.
    pub startup: u32,
    pub runtime: u32,
    pub shared: u32,
    /// Per function: bytes of code, 0 for functions left out because nothing calls them.
    pub code: Vec<u32>,
    /// Per global: bytes of ROM for read-only data and initial values.
    pub data: Vec<u32>,
    /// Per function: bytes of frame in work RAM and in high RAM.
    pub frames: Vec<(u32, u32)>,
    /// Work RAM for globals, for frames (overlapping where functions never run together), and
    /// at most for the stack.
    pub ram_globals: u32,
    pub ram_frames: u32,
    pub stack: u32,
    /// High RAM in use for variables, out of [`HRAM_FREE`].
    pub hram: u32,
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
/// The scratch bytes above, which an interrupt handler must leave as it found them.
const SCRATCH: u8 = ACC;
const SCRATCH_LEN: u16 = (SGN + 2 - ACC) as u16;
const EXIT: u8 = 0x90;
/// The ROM bank mapped while the program runs, two bytes: the exit, which uses the same bytes,
/// switches banks no more.
const BANK_NOW: u8 = EXIT;
/// High RAM for `oam_dma`: the routine that starts the copy and waits it out (the CPU can only
/// reach high RAM meanwhile), then a copy of whether interrupts are on, kept outside handlers.
const DMA_ROUTINE: u8 = 0x93;
const IME_SHADOW: u8 = 0x9B;
/// High RAM from here up to `IE` is free for variables.
const HRAM_VARS: u8 = 0x9C;
pub const HRAM_FREE: u16 = 0xFF - HRAM_VARS as u16;
/// The highest ROM bank: MBC5 has 512.
pub const MAX_BANK: u16 = 511;
/// Bytes of `sram` globals a save holds: each of its two copies takes half of 8 KiB of cartridge
/// RAM, less a header.
pub const SAVE_MAX: u16 = 0x1000 - crate::save::HEADER;
/// `ldh [$46], a; ld a, 40; .wait: dec a; jr nz, .wait; ret`: 160 machine cycles.
const DMA_CODE: [u8; 8] = [0xE0, 0x46, 0x3E, 0x28, 0x3D, 0x20, 0xFD, 0xC9];
/// Where the CPU jumps for each interrupt, in the order of [`ir::Interrupt::ALL`].
const VECTORS: u16 = 0x40;

/// A place in ROM as the CPU sees it with its bank mapped: `bank << 16 | addr`. Addresses below
/// `0x4000` and outside ROM have bank 0; a ROM without banking has bank 1 at `0x4000`.
pub type Far = u32;

pub fn far(bank: u16, addr: u16) -> Far {
    match addr {
        0x4000..0x8000 => u32::from(bank.max(1)) << 16 | u32::from(addr),
        _ => u32::from(addr),
    }
}

/// An address for people: `$4123`, or `$03:4123` in a ROM bank past the first two.
pub fn show_far(at: Far) -> String {
    match at >> 16 {
        0 | 1 => format!("${:04X}", at as u16),
        bank => format!("${bank:02X}:{:04X}", at as u16),
    }
}

/// Where a place in ROM is in the ROM file.
pub fn rom_offset(at: Far) -> usize {
    match at >> 16 {
        0 => at as usize,
        bank => bank as usize * 0x4000 + (at as usize & 0x3FFF),
    }
}

/// What a run of items is, for placing it in a bank.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Piece {
    /// The startup code and runtime routines, or the interrupt entries: bank 0.
    Fixed,
    Function(usize),
    /// A read-only global's data.
    Data(usize),
    /// The initial bytes of work RAM (0) or high RAM (1).
    Image(usize),
}

#[derive(Clone)]
pub(crate) enum Item {
    Label(Label),
    Op(Op),
    /// A jump to a label: `jr` when it reaches and the code is optimized, else `jp`.
    Jump(Option<Cond>, Label),
    Bytes(Vec<u8>),
    Word(Word),
    /// Where a statement's code starts, for debug information. Takes no space.
    Loc(SrcPos),
    /// The items up to the next piece are one piece. Takes no space.
    Piece(Piece),
    /// `ld r, n` with the low (or, when set, high) byte of the bank a label is in.
    LdBank(R8, Label, bool),
    /// The next `call` is this IR call, which may map a bank for its data. Takes no space.
    Site(bank::Site),
}

impl Item {
    pub(crate) fn size(&self, long: bool) -> usize {
        match self {
            Item::Label(_) | Item::Loc(_) | Item::Piece(_) | Item::Site(_) => 0,
            Item::LdBank(..) => 2,
            Item::Op(op) => op.size(),
            Item::Jump(..) if long => 3,
            Item::Jump(..) => 2,
            Item::Bytes(b) => b.len(),
            Item::Word(_) => 2,
        }
    }
}

fn word_add(w: Word, by: u16) -> Word {
    match w {
        Word::Abs(a) => Word::Abs(a.wrapping_add(by)),
        Word::Label(l, off) => Word::Label(l, off.wrapping_add(by)),
    }
}

#[derive(Clone, Copy)]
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
    save_load: Label,
    save_write: Label,
}

/// Where the `sram` globals and the save routines' state live.
#[derive(Clone, Copy)]
struct SavePlan {
    layout: crate::save::Layout,
    /// The `sram` globals, together in work RAM.
    block: u16,
    /// Two bytes: the copy to write next (0 or 1) and the sequence number to give it.
    state: u16,
}

#[derive(Default)]
struct Region {
    writes: u8,
    /// It writes the runtime routines' high RAM scratch.
    scratch: bool,
    calls: Vec<u32>,
}

struct Gen<'m> {
    m: &'m ir::Module,
    items: Vec<Item>,
    next_label: u32,
    fn_labels: Vec<Label>,
    /// Address of each global in RAM or hardware, or the label of its read-only data.
    global_at: Vec<Word>,
    /// Per function: each register's home, each slot's address, and the aggregate return area.
    homes: Vec<Vec<Loc>>,
    slot_at: Vec<Vec<u16>>,
    ret_at: Vec<u16>,
    rt: Runtime,
    /// The function being generated.
    cur: usize,
    /// Above `-O0`: comparisons feeding only a branch jump on their flags, jumps are relaxed, and
    /// the peephole pass runs.
    optimize: bool,
    /// The code each interrupt vector jumps to, if the interrupt has a handler.
    vectors: [Option<Label>; 5],
    /// A handler saves the runtime routines' high RAM scratch while it runs.
    saves_scratch: bool,
    /// Per function: it runs inside an interrupt handler, where interrupts are off.
    in_handler: Vec<bool>,
    /// The program uses `oam_dma`, so the DMA routine and the interrupt shadow exist.
    uses_dma: bool,
    save: Option<SavePlan>,
    /// The program has globals in cartridge RAM, so cartridge RAM stays on.
    cart_ram_at: bool,
    /// The ROM is banked: calls between banks go through trampolines and `bank_call`, which
    /// keeps the mapped bank in high RAM at `BANK_NOW`. `wide` banks need nine bits.
    banked: bool,
    wide: bool,
    bank_call: Option<Label>,
    /// Where the other routines start: the save routines and the trampoline routine.
    routines: Vec<Label>,
    /// The labels of the RAM images, and of the trampolines with the functions they reach and
    /// the banks they map.
    images: [Label; 2],
    stubs: Vec<(usize, u16, Label)>,
    /// The block and instruction of the current function being generated.
    site: (usize, usize),
    /// Subroutines `-Oz` made of repeated code.
    outlined: Vec<Label>,
    /// Headers of loops with known bounds, and the bounds.
    loop_heads: Vec<(Label, u32, u32)>,
    /// Per function: the order of its blocks.
    orders: Vec<Vec<usize>>,
    /// `-Oz` shares repeated code (unless `--opt-bisect` stopped it).
    outline: bool,
}

/// Where a register lives, with frame offsets resolved to addresses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Loc {
    Mem(u16),
    R8(R8),
    /// (low, high).
    Pair(R8, R8),
}

/// Where one byte of an operand is.
enum Byte {
    Imm(u8),
    Reg(R8),
    Mem(u16),
}

fn invert(c: Cond) -> Cond {
    match c {
        Cond::Z => Cond::Nz,
        Cond::Nz => Cond::Z,
        Cond::C => Cond::Nc,
        Cond::Nc => Cond::C,
    }
}

/// Whether the code for `inst` may change `B` to `E`; see [`regalloc`].
fn clobbers(inst: &Inst) -> bool {
    match inst {
        Inst::Call { .. } | Inst::MemCopy { .. } | Inst::MemSet { .. } | Inst::Save => true,
        Inst::Binary { op, b, .. } => match op {
            BinOp::Add | BinOp::Sub | BinOp::And | BinOp::Or | BinOp::Xor => false,
            BinOp::Shl | BinOp::ShrU | BinOp::ShrS => !matches!(b, Operand::Imm(_)),
            _ => true,
        },
        _ => false,
    }
}

/// The condition for `a op b` when it tests whether a byte the code just computed with the ALU
/// (`inc`, `dec`, `add`, `sub`, `and`, `or`, `xor`) is zero: the flags already say. Copies
/// between the two leave the flags alone.
fn zero_test(
    f: &ir::Function,
    before: &[Inst],
    op: CmpOp,
    w: Width,
    a: Operand,
    b: Operand,
) -> Option<Cond> {
    let cc = match op {
        CmpOp::Eq => Cond::Z,
        CmpOp::Ne => Cond::Nz,
        _ => return None,
    };
    let mut x = match (a, b) {
        (Operand::Reg(x), Operand::Imm(0)) | (Operand::Imm(0), Operand::Reg(x)) => x,
        _ => return None,
    };
    if w != Width::W8 {
        return None;
    }
    for inst in before.iter().rev() {
        match *inst {
            Inst::Copy {
                dst,
                src: Operand::Reg(s),
            } if dst == x && f.vregs[s.0 as usize] == Width::W8 => x = s,
            Inst::Pos(_) => {}
            Inst::Binary {
                op: BinOp::Add | BinOp::Sub | BinOp::And | BinOp::Or | BinOp::Xor,
                dst,
                ..
            } if dst == x => return Some(cc),
            _ => return None,
        }
    }
    None
}

/// How far past the end of its instruction a `jr` reaches, in bytes, less a margin for the
/// estimate.
const JR_REACH: u32 = 96;

/// An order for a function's blocks that lets each block fall through into its heaviest
/// successor where it can, starting from the entry; the lighter successors follow the chain
/// they branch from, within reach of a `jr`. Blocks of weight 0 (never run in the
/// profile, or leading only to a trap) are kept out of that path: each run of them goes at the
/// first gap after the branch to it (after a block that does not fall through), where the hot
/// code does not have to jump over it and a `jr` still reaches it.
fn block_order(f: &ir::Function, weights: &[u64]) -> Vec<usize> {
    let n = f.blocks.len();
    let cold = |b: usize| weights[b] == 0 && b != 0;
    let succs = |b: usize| -> Vec<usize> {
        f.blocks[b]
            .term
            .succs()
            .into_iter()
            .map(|s| s.0 as usize)
            .collect()
    };
    // About how many bytes the chain from `b` takes, following first successors.
    let reach = |b: usize, placed: &[bool]| -> u32 {
        let mut seen = placed.to_vec();
        let mut bytes = 0;
        let mut at = Some(b);
        while let Some(b) = at.filter(|&b| !seen[b]) {
            seen[b] = true;
            let block = &f.blocks[b];
            bytes += block
                .insts
                .iter()
                .map(|i| cost::inst(f, i).bytes)
                .sum::<u32>();
            bytes += cost::term(f, &block.term).bytes;
            at = succs(b).into_iter().find(|&s| !seen[s]);
        }
        bytes
    };
    let mut placed = vec![false; n];
    // Chains of blocks each falling into the next, hot ones first.
    let chain = |start: usize, placed: &mut Vec<bool>| -> Vec<usize> {
        let mut out = Vec::new();
        let mut next = Some(start);
        while let Some(b) = next {
            placed[b] = true;
            out.push(b);
            let open: Vec<usize> = succs(b)
                .into_iter()
                .filter(|&s| !placed[s] && cold(s) == cold(start))
                .collect();
            // The first of the heaviest, so ties keep the order the branches are written in.
            let heavy = open.iter().copied().rev().max_by_key(|&s| weights[s]);
            // Falling into a later successor puts the earlier ones after the chain that follows:
            // worth it only if a `jr` still reaches them there.
            next = match (heavy, open.first()) {
                (Some(h), Some(&first)) if h != first && reach(h, placed) > JR_REACH => Some(first),
                _ => heavy,
            };
        }
        out
    };
    // Each new chain starts at a successor of the last block placed that has one left, so a
    // block the heavier path skipped lands near its branch.
    let mut order = chain(0, &mut placed);
    loop {
        let next = order
            .iter()
            .rev()
            .find_map(|&b| succs(b).into_iter().find(|&s| !placed[s] && !cold(s)));
        match next.or_else(|| (0..n).find(|&b| !placed[b] && !cold(b))) {
            Some(b) => {
                let run = chain(b, &mut placed);
                order.extend(run);
            }
            None => break,
        }
    }
    let falls_into = |a: usize, b: Option<&usize>| match (&f.blocks[a].term, b) {
        (Term::Jump(t), Some(&b)) => t.0 as usize == b,
        (Term::Branch { then, els, .. }, Some(&b)) => then.0 as usize == b || els.0 as usize == b,
        _ => false,
    };
    for b in 0..n {
        if placed[b] {
            continue;
        }
        let run = chain(b, &mut placed);
        let from = (0..order.len())
            .find(|&k| succs(order[k]).contains(&b))
            .unwrap_or(order.len());
        let at = (from..order.len())
            .find(|&k| !falls_into(order[k], order.get(k + 1)))
            .map_or(order.len(), |k| k + 1);
        order.splice(at..at, run);
    }
    order
}

/// Which globals live functions use, and the data those refer to in turn. Every global in RAM
/// counts as used.
fn used_globals(m: &ir::Module, live: &[bool]) -> Vec<bool> {
    let mut used: Vec<bool> = m.globals.iter().map(|g| !g.readonly).collect();
    let mut mark = |a: &Addr| {
        if let Base::Global(g) = a.base {
            used[g.0] = true;
        }
    };
    for func in m.fns.iter().zip(live).filter(|(_, l)| **l).map(|(f, _)| f) {
        for block in &func.blocks {
            for inst in &block.insts {
                let mut inst = inst.clone();
                for a in inst.addrs_mut() {
                    mark(a);
                }
                if let Inst::OamDma(g) = inst {
                    mark(&Addr {
                        base: Base::Global(g),
                        offset: 0,
                    });
                }
            }
            if let Term::Return(Some(RetVal::Mem(a))) = &block.term {
                mark(a);
            }
        }
    }
    let mut work: Vec<usize> = (0..m.globals.len()).filter(|&g| used[g]).collect();
    while let Some(g) = work.pop() {
        for &(_, target, _) in m.globals[g].init.iter().flat_map(|d| &d.relocs) {
            if !used[target.0] {
                used[target.0] = true;
                work.push(target.0);
            }
        }
    }
    used
}

/// Which functions can run: `main`, the interrupt handlers, and what they call.
fn reachable(m: &ir::Module, main: FnId) -> Vec<bool> {
    let mut seen = m.reach(main.0);
    for (f, func) in m.fns.iter().enumerate() {
        if func.interrupt.is_some() {
            for (g, r) in m.reach(f).into_iter().enumerate() {
                seen[g] |= r;
            }
        }
    }
    seen
}

/// What goes in high RAM besides the `fast_ram` globals: these globals, and the register frames
/// of these functions.
struct Hram {
    globals: Vec<bool>,
    fns: Vec<bool>,
}

/// Chooses what to put in `free` bytes of high RAM, where `ldh` reaches a byte with one byte and
/// cycle less. Globals are weighed by their accesses at fixed addresses, and register frames by
/// their accesses and by the arguments callers write there, each access counted by the weight
/// of its block ([`crate::freq::weights`]). The densest go in first while they fit; frames
/// that never run together share bytes.
fn plan_hram(
    m: &ir::Module,
    allocs: &[regalloc::Alloc],
    weights: &[Vec<u64>],
    live: &[bool],
    free: u32,
    report: &mut Report,
) -> Hram {
    let mut gweight = vec![0u64; m.globals.len()];
    let mut fweight = vec![0u64; m.fns.len()];
    for (fi, f) in m.fns.iter().enumerate() {
        if !live[fi] {
            continue;
        }
        let in_memory = |r: VReg| matches!(allocs[fi].homes[r.0 as usize], Home::Mem(_));
        for (block, &w) in f.blocks.iter().zip(&weights[fi]) {
            for inst in &block.insts {
                match inst {
                    Inst::Load {
                        addr:
                            Addr {
                                base: Base::Global(g),
                                ..
                            },
                        ..
                    }
                    | Inst::Store {
                        addr:
                            Addr {
                                base: Base::Global(g),
                                ..
                            },
                        ..
                    } => gweight[g.0] += w,
                    Inst::Call { func, args, .. } => {
                        let callee = &m.fns[func.0];
                        for (arg, p) in args.iter().zip(&callee.params) {
                            if let (Arg::Value(_), Param::Reg(r)) = (arg, p)
                                && matches!(allocs[func.0].homes[r.0 as usize], Home::Mem(_))
                            {
                                fweight[func.0] += w;
                            }
                        }
                    }
                    _ => {}
                }
                let regs = inst.uses().into_iter().chain(inst.def());
                fweight[fi] += w * regs.filter(|&r| in_memory(r)).count() as u64;
            }
            fweight[fi] += w * block
                .term
                .uses()
                .into_iter()
                .filter(|&r| in_memory(r))
                .count() as u64;
        }
    }
    enum Pick {
        Global(usize),
        Frame(usize),
    }
    let mut picks: Vec<(u64, u32, Pick)> = Vec::new();
    for (g, global) in m.globals.iter().enumerate() {
        let plain = global.addr.is_none()
            && !global.readonly
            && !global.fast
            && !global.dma_source
            && !global.sram;
        if plain && gweight[g] > 0 {
            picks.push((gweight[g], u32::from(global.size), Pick::Global(g)));
        }
    }
    for (f, alloc) in allocs.iter().enumerate() {
        if live[f] && alloc.size > 0 && fweight[f] > 0 {
            picks.push((fweight[f], u32::from(alloc.size), Pick::Frame(f)));
        }
    }
    // Densest first: weight per byte, compared without division.
    picks.sort_by(|a, b| {
        (u128::from(b.0) * u128::from(a.1)).cmp(&(u128::from(a.0) * u128::from(b.1)))
    });
    let mut plan = Hram {
        globals: vec![false; m.globals.len()],
        fns: vec![false; m.fns.len()],
    };
    let mut globals_used = 0;
    let frames_used = |plan: &Hram| {
        let size = |f: usize| {
            if plan.fns[f] {
                u32::from(allocs[f].size)
            } else {
                0
            }
        };
        let offsets = m.frame_offsets(size);
        (0..m.fns.len())
            .map(|f| offsets[f] + size(f))
            .max()
            .unwrap_or(0)
    };
    for (_, size, pick) in picks {
        match pick {
            Pick::Global(g) => {
                if globals_used + size + frames_used(&plan) <= free {
                    plan.globals[g] = true;
                    globals_used += size;
                    report.note(
                        &m.globals[g].name,
                        format!("placed in high RAM ({size} bytes)"),
                    );
                }
            }
            Pick::Frame(f) => {
                plan.fns[f] = true;
                if globals_used + frames_used(&plan) <= free {
                    report.note(
                        &m.fns[f].name,
                        format!("placed its {size} bytes of registers in high RAM"),
                    );
                } else {
                    plan.fns[f] = false;
                }
            }
        }
    }
    plan
}

/// Compiles the program whose entry point is `main`.
pub fn compile(m: &ir::Module, opts: &Options) -> Result<Rom, String> {
    match compile_with(m, opts, false) {
        // Inlining can leave one function reading data from more banks than it can see at
        // once. Calls that hand functions addresses of read-only data then stay calls, which
        // can each map their data's bank.
        Err(Failed(_, true)) if opts.opt.full() => compile_with(m, opts, true).map_err(|e| e.0),
        result => result.map_err(|e| e.0),
    }
}

/// Why a compile failed, and whether it was in placing banks.
struct Failed(String, bool);

impl From<String> for Failed {
    fn from(e: String) -> Failed {
        Failed(e, false)
    }
}

impl From<&str> for Failed {
    fn from(e: &str) -> Failed {
        Failed(e.into(), false)
    }
}

/// Compiles, keeping calls that pass addresses of read-only data when `keep_data_calls` is
/// set.
fn compile_with(m: &ir::Module, opts: &Options, keep_data_calls: bool) -> Result<Rom, Failed> {
    let optimized;
    let mut report = Report::default();
    let bisect = crate::opt::Bisect::new(opts.opt_bisect);
    let counts = opts.profile.as_deref().filter(|_| opts.opt.full());
    let m = match opts.opt {
        OptLevel::O0 => m,
        level => {
            let mut o = m.clone();
            if keep_data_calls && let Some(main) = m.fn_named("main") {
                let targets =
                    bank::reads(m, main.0, &vec![0; m.fns.len()], &Default::default()).data_targets;
                for f in targets {
                    o.fns[f].hints.inline = ir::Inline::Never;
                    report.note(
                        &o.fns[f].name,
                        "kept its calls, which pass read-only data from banks of their own",
                    );
                }
            }
            let notes = crate::opt::optimize_with(&mut o, level, counts, &bisect);
            report.notes.extend(notes.notes);
            optimized = o;
            &optimized
        }
    };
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
        save_load: label(),
        save_write: label(),
    };
    let fn_labels: Vec<Label> = m.fns.iter().map(|_| label()).collect();
    let mut global_at: Vec<Word> = m
        .globals
        .iter()
        .map(|g| match (g.addr, g.readonly) {
            (Some(addr), _) => Word::Abs(addr),
            (None, true) => Word::Label(label(), 0),
            (None, false) => Word::Abs(0),
        })
        .collect();
    let live = match opts.opt {
        OptLevel::O0 => vec![true; m.fns.len()],
        _ => reachable(m, main),
    };
    // Read-only data that nothing left refers to stays out of the ROM.
    if opts.opt != OptLevel::O0 {
        let used = used_globals(m, &live);
        for (at, (g, used)) in global_at.iter_mut().zip(m.globals.iter().zip(used)) {
            if g.readonly && g.addr.is_none() && !used {
                *at = Word::Abs(0);
            }
        }
    }
    let weights: Vec<Vec<u64>> = m
        .fns
        .iter()
        .map(|f| crate::freq::weights(f, counts))
        .collect();
    let allocs: Vec<regalloc::Alloc> = m
        .fns
        .iter()
        .zip(&weights)
        .map(|(f, w)| match opts.opt {
            OptLevel::O0 => regalloc::naive(f),
            _ if !bisect.allow(|| format!("register allocation in `{}`", f.name)) => {
                regalloc::naive(f)
            }
            _ => regalloc::allocate(f, w, clobbers),
        })
        .collect();
    let fast: u32 = m
        .globals
        .iter()
        .filter(|g| g.fast)
        .map(|g| u32::from(g.size))
        .sum();
    let plan = if opts.opt.full() && bisect.allow(|| "high RAM placement".into()) {
        plan_hram(
            m,
            &allocs,
            &weights,
            &live,
            u32::from(HRAM_FREE).saturating_sub(fast),
            &mut report,
        )
    } else {
        Hram {
            globals: vec![false; m.globals.len()],
            fns: vec![false; m.fns.len()],
        }
    };
    // Work RAM globals, in address order. DMA sources come first, each at a multiple of 256, then
    // the `sram` globals together and the save state, then the rest.
    let mut ram = u32::from(WRAM);
    let mut image = Vec::new();
    let layout = crate::save::Layout::of(m);
    let mut save = None;
    for pass in 0..3 {
        if pass == 2
            && let Some(layout) = layout
        {
            let block = ram as u16 - layout.len;
            save = Some(SavePlan {
                layout,
                block,
                state: ram as u16,
            });
            image.push((None, ram, 2));
            ram += 2;
        }
        for (i, g) in m.globals.iter().enumerate() {
            let wanted = match pass {
                0 => g.dma_source,
                1 => g.sram,
                _ => !g.dma_source && !g.sram,
            };
            if g.addr.is_none() && !g.readonly && !g.fast && !plan.globals[i] && wanted {
                if pass == 0 {
                    ram = ram.next_multiple_of(256);
                }
                image.push((Some(GlobalId(i)), ram, g.size));
                global_at[i] = Word::Abs(ram as u16);
                ram += u32::from(g.size);
            }
        }
    }
    let globals_end = ram;
    let cart_ram_at = m.globals.iter().any(|g| {
        g.addr
            .is_some_and(|a| (0xA000..0xC000).contains(&a) && g.size > 0)
    });
    if let Some(s) = save {
        let copies = crate::save::COPIES.map(|c| c..c + crate::save::HEADER + s.layout.len);
        for g in m.globals.iter() {
            if let Some(a) = g.addr.filter(|a| (0xA000..0xC000).contains(a))
                && copies.iter().any(|c| a < c.end && a + g.size > c.start)
            {
                return Err(Failed::from(format!(
                    "`{}` at {a:#06X} overlaps the save in cartridge RAM, at {:#06X}-{:#06X} and \
                     {:#06X}-{:#06X}",
                    g.name,
                    copies[0].start,
                    copies[0].end - 1,
                    copies[1].start,
                    copies[1].end - 1
                )));
            }
        }
    }
    let hram_start = 0xFF00 | u32::from(HRAM_VARS);
    let mut hram = hram_start;
    let mut hram_image = Vec::new();
    // `fast_ram` globals first, then the ones placed for speed, then frames.
    for chosen in [true, false] {
        for (i, g) in m.globals.iter().enumerate() {
            if (chosen && g.fast) || (!chosen && plan.globals[i]) {
                hram_image.push((Some(GlobalId(i)), hram, g.size));
                global_at[i] = Word::Abs(hram as u16);
                hram += u32::from(g.size);
            }
        }
    }
    let hram_frames = hram;
    let hram_sizes: Vec<u32> = (0..m.fns.len())
        .map(|f| {
            if live[f] && plan.fns[f] {
                u32::from(allocs[f].size)
            } else {
                0
            }
        })
        .collect();
    let hram_offsets = m.frame_offsets(|f| hram_sizes[f]);
    let hram_end = (0..m.fns.len())
        .map(|f| hram_frames + hram_offsets[f] + hram_sizes[f])
        .max()
        .unwrap_or(hram_frames);
    if hram_end > 0xFFFF {
        return Err(Failed::from(format!(
            "the `fast_ram` globals need {} bytes of high RAM, but only {HRAM_FREE} are free",
            hram_end - hram_start
        )));
    }
    let mut homes = Vec::new();
    let mut slot_at = Vec::new();
    let mut ret_at = Vec::new();
    let sizes: Vec<u32> = m
        .fns
        .iter()
        .zip(&allocs)
        .zip(&live)
        .map(|((f, alloc), &live)| {
            let slots: u32 = f.slots.iter().map(|&s| u32::from(s)).sum();
            let ret = match f.ret {
                Ret::Mem(n) => u32::from(n),
                _ => 0,
            };
            if live {
                u32::from(alloc.size) + slots + ret
            } else {
                0
            }
        })
        .zip(&plan.fns)
        .zip(&allocs)
        .map(|((size, &high), alloc)| {
            if high {
                size - u32::from(alloc.size)
            } else {
                size
            }
        })
        .collect();
    let offsets = m.frame_offsets(|f| sizes[f]);
    let mut frames_end = globals_end;
    for (i, (((f, &off), alloc), &live)) in m
        .fns
        .iter()
        .zip(&offsets)
        .zip(&allocs)
        .zip(&live)
        .enumerate()
    {
        let wram = globals_end + off;
        let (base, mut at) = if plan.fns[i] {
            (hram_frames + hram_offsets[i], wram)
        } else {
            (wram, wram + u32::from(alloc.size))
        };
        homes.push(
            alloc
                .homes
                .iter()
                .map(|h| match *h {
                    Home::Mem(at) => Loc::Mem((base + u32::from(at)) as u16),
                    Home::R8(r) => Loc::R8(r),
                    Home::Pair(lo, hi) => Loc::Pair(lo, hi),
                })
                .collect(),
        );
        let mut take = |n: u32| {
            let a = at;
            at += n;
            a as u16
        };
        slot_at.push(f.slots.iter().map(|&s| take(u32::from(s))).collect());
        ret_at.push(match f.ret {
            Ret::Mem(n) => take(u32::from(n)),
            _ => 0,
        });
        if live {
            frames_end = frames_end.max(at);
        }
    }
    let mut in_handler = vec![false; m.fns.len()];
    for (f, func) in m.fns.iter().enumerate() {
        if func.interrupt.is_some() {
            for (g, r) in m.reach(f).into_iter().enumerate() {
                in_handler[g] |= r;
            }
        }
    }
    let uses_dma = m
        .fns
        .iter()
        .flat_map(|f| f.blocks.iter().flat_map(|b| &b.insts))
        .any(|i| matches!(i, Inst::OamDma(_)));
    let image_label = Label(next_label);
    let hram_label = Label(next_label + 1);
    let next_label = next_label + 2;
    let images = [
        (image_label, WRAM, globals_end - u32::from(WRAM)),
        (hram_label, hram_start as u16, hram_frames - hram_start),
    ];
    let placed = [image, hram_image];
    let save_at = frames_end;
    let optimize = opts.opt != OptLevel::O0;
    let orders: Vec<Vec<usize>> = m
        .fns
        .iter()
        .zip(&weights)
        .zip(&live)
        .map(|((f, w), &live)| {
            if live && optimize && bisect.allow(|| format!("block layout in `{}`", f.name)) {
                block_order(f, w)
            } else {
                (0..f.blocks.len()).collect()
            }
        })
        .collect();
    let peephole = optimize && bisect.allow(|| "peephole rewrites".into());
    let outline = opts.opt == OptLevel::Oz && bisect.allow(|| "sharing repeated code".into());
    // Generates the program. Banked code maps the bank of the RAM images before copying them,
    // and has the trampoline routine; `wide` banks need nine bits.
    let emit = |banked: bool, wide: bool| {
        let mut g = Gen {
            m,
            items: Vec::new(),
            next_label,
            fn_labels: fn_labels.clone(),
            global_at: global_at.clone(),
            homes: homes.clone(),
            slot_at: slot_at.clone(),
            ret_at: ret_at.clone(),
            rt,
            cur: 0,
            optimize,
            vectors: [None; 5],
            saves_scratch: false,
            in_handler: in_handler.clone(),
            uses_dma,
            save,
            cart_ram_at,
            banked,
            wide,
            bank_call: None,
            routines: Vec::new(),
            images: [image_label, hram_label],
            stubs: Vec::new(),
            site: (0, 0),
            outlined: Vec::new(),
            loop_heads: Vec::new(),
            orders: orders.clone(),
            outline,
        };
        g.items.push(Item::Piece(Piece::Fixed));
        g.startup(main, &images, opts);
        g.runtime(opts);
        for (f, &live) in live.iter().enumerate() {
            if live {
                g.items.push(Item::Piece(Piece::Function(f)));
                g.function(f);
            }
        }
        if peephole {
            g.items = crate::peephole::run(std::mem::take(&mut g.items));
            if !opts.skip_rules && crate::superopt::apply(&mut g.items, crate::rules::RULES) {
                g.items = crate::peephole::run(std::mem::take(&mut g.items));
            }
        }
        // Banked code shares sequences bank by bank, once the banks are known.
        if !banked && outline {
            let first = live.iter().position(|&l| l).map(|f| g.fn_labels[f]);
            let from = g
                .items
                .iter()
                .position(|i| matches!(i, Item::Label(l) if Some(*l) == first))
                .unwrap_or(g.items.len());
            let (subroutines, labels) = crate::outline::run(&mut g.items, from, &mut g.next_label);
            g.items.extend(subroutines);
            g.outlined = labels;
        }
        // Return addresses on the stack: one per call from the startup code down the deepest
        // call chain, plus one for a runtime routine (or a shared sequence) called at the
        // bottom. A handler can add its own chain on top at any point.
        g.items.push(Item::Piece(Piece::Fixed));
        let handler_stack = g.handlers(save_at as u16);
        for (i, global) in m.globals.iter().enumerate() {
            if let (None, true, Word::Label(l, _)) = (global.addr, global.readonly, g.global_at[i])
            {
                g.items.push(Item::Piece(Piece::Data(i)));
                g.items.push(Item::Label(l));
                g.data(global.init.as_ref().expect("read-only globals have data"));
            }
        }
        for (k, ((label, start, _), placed)) in images.iter().zip(&placed).enumerate() {
            g.items.push(Item::Piece(Piece::Image(k)));
            g.items.push(Item::Label(*label));
            let mut at = u32::from(*start);
            for &(id, addr, size) in placed {
                if addr > at {
                    g.items.push(Item::Bytes(vec![0; (addr - at) as usize]));
                }
                match id {
                    Some(id) => {
                        let global = &m.globals[id.0];
                        g.data(global.init.as_ref().expect("RAM globals start initialized"));
                    }
                    None => g.items.push(Item::Bytes(vec![0; usize::from(size)])),
                }
                at = addr + u32::from(size);
            }
        }
        (g, handler_stack)
    };
    let ram_check = |g: &Gen, stack: u32| {
        let save_end = if g.saves_scratch {
            save_at + u32::from(SCRATCH_LEN)
        } else {
            save_at
        };
        let ram_needed = save_end - u32::from(WRAM) + stack;
        if save_end + stack > WRAM_END {
            return Err(format!(
                "the program needs {ram_needed} bytes of RAM, but the Game Boy has {}",
                WRAM_END - u32::from(WRAM)
            ));
        }
        Ok(save_end)
    };
    let ram = if opts.test_dump {
        0x8000
    } else if save.is_some() || cart_ram_at || opts.battery {
        0x2000
    } else {
        0
    };
    let battery = opts.test_dump || save.is_some() || opts.battery;
    let asks_banks = m
        .fns
        .iter()
        .zip(&live)
        .any(|(f, &l)| l && f.bank.is_some_and(|b| b > 0))
        || m.globals
            .iter()
            .zip(&global_at)
            .any(|(g, w)| matches!(w, Word::Label(..)) && g.bank.is_some_and(|b| b > 0));
    let (mut g, handler_stack) = emit(false, false);
    let flat = if asks_banks || opts.spread.is_some() {
        None
    } else {
        let stack = 2 * (m.call_depth(main.0) + 1) + handler_stack;
        let save_end = ram_check(&g, stack)?;
        let names = g.names();
        let section = link::Section {
            bank: 0,
            base: CODE_START as u16,
            end: ROM_END as u16,
            items: std::mem::take(&mut g.items),
        };
        link::link(&[section], 2, optimize, &names, opts.listing)
            .ok()
            .map(|l| {
                let cart = Cart::choose(2, false, ram, battery, opts.mbc);
                (l, names, cart, stack, save_end, None)
            })
    };
    let (linked, names, cart, stack, save_end, banks) = match flat {
        Some((l, names, cart, stack, save_end, banks)) => (l, names, cart?, stack, save_end, banks),
        None => {
            let mut wide = false;
            loop {
                let (gb, handler_stack) = emit(true, wide);
                g = gb;
                let banked = g
                    .place(opts, handler_stack, ram, battery, &weights)
                    .map_err(|e| Failed(e, true))?;
                if banked.cart.banks > 256 && !wide {
                    wide = true;
                    continue;
                }
                let save_end = ram_check(&g, banked.stack)?;
                let names = g.names();
                let linked = link::link(
                    &banked.sections,
                    banked.cart.banks as usize,
                    optimize,
                    &names,
                    opts.listing,
                )?;
                break (
                    linked,
                    names,
                    banked.cart,
                    banked.stack,
                    save_end,
                    Some(banked.placement),
                );
            }
        }
    };
    let link::Linked {
        rom: mut bytes,
        labels,
        lines,
        listing,
        ends,
    } = linked;
    let addr_of = |l: Label| labels[&l.0].1;
    let far_of = |l: Label| {
        let (b, a) = labels[&l.0];
        far(b, a)
    };
    for (i, v) in g.vectors.iter().enumerate() {
        let mut jump = Vec::new();
        match v {
            Some(l) => Op::Jp(None, Word::Label(*l, 0)).encode(&addr_of, &mut jump),
            None => Op::Reti.encode(&addr_of, &mut jump),
        }
        let at = usize::from(VECTORS) + 8 * i;
        bytes[at..at + jump.len()].copy_from_slice(&jump);
    }
    cart.write_header(&mut bytes, &opts.header);
    let fn_banks = banks.as_ref().map(|p| p.fns.clone()).unwrap_or_default();
    let in_rom: Vec<bool> = m
        .globals
        .iter()
        .zip(&g.global_at)
        .map(|(global, at)| match global.addr {
            Some(_) => false,
            // Left out read-only data has no label.
            None if global.readonly => matches!(at, Word::Label(..)),
            None => true,
        })
        .collect();
    let mut usage = Usage {
        rom: match &banks {
            None => u32::from(ends[0]),
            Some(_) => ends
                .iter()
                .enumerate()
                .map(|(b, &e)| u32::from(e) - if b == 0 { 0 } else { 0x4000 })
                .sum(),
        },
        rom_size: cart.banks * bank::BANK_SIZE,
        banks: match &banks {
            None => Vec::new(),
            Some(_) => ends
                .iter()
                .enumerate()
                .map(|(b, &e)| u32::from(e) - if b == 0 { 0 } else { 0x4000 })
                .collect(),
        },
        fn_banks,
        code: vec![0; m.fns.len()],
        data: m
            .globals
            .iter()
            .zip(&in_rom)
            .map(|(global, &in_rom)| if in_rom { u32::from(global.size) } else { 0 })
            .collect(),
        frames: (0..m.fns.len())
            .map(|f| {
                if live[f] {
                    (sizes[f], hram_sizes[f])
                } else {
                    (0, 0)
                }
            })
            .collect(),
        ram_globals: globals_end - u32::from(WRAM),
        ram_frames: save_end - globals_end,
        stack,
        hram: hram_end - hram_start,
        ..Usage::default()
    };
    // Code runs from the startup to the runtime routines, each function, the shared sequences
    // of `-Oz`, the trampolines, and the interrupt entries. Read-only data and then the RAM
    // images follow the code in each bank.
    let mut starts: Vec<(Far, Code)> = vec![
        (CODE_START as Far, Code::Startup),
        (far_of(g.rt.memcpy), Code::Runtime),
    ];
    starts.extend(
        (0..m.fns.len())
            .filter(|&f| live[f])
            .map(|f| (far_of(g.fn_labels[f]), Code::Function(f))),
    );
    starts.extend(g.outlined.iter().map(|l| (far_of(*l), Code::Shared)));
    if let Some(p) = &banks {
        starts.extend(
            p.stubs
                .iter()
                .map(|&(f, l)| (far_of(l), Code::Trampoline(f))),
        );
    }
    for (v, int) in g.vectors.iter().zip(ir::Interrupt::ALL) {
        if let Some(l) = v {
            let f = m.fns.iter().position(|f| f.interrupt == Some(int));
            starts.push((far_of(*l), Code::Entry(f.expect("a vector has a handler"))));
        }
    }
    starts.sort_by_key(|s| s.0);
    let data_starts: Vec<Far> = g
        .global_at
        .iter()
        .filter_map(|w| match *w {
            Word::Label(l, _) => Some(far_of(l)),
            Word::Abs(_) => None,
        })
        .chain([far_of(image_label), far_of(hram_label)])
        .collect();
    let bank_of = |a: Far| a >> 16;
    let section_end = |a: Far| {
        let b = bank_of(a) as usize;
        let end = match &banks {
            None => u32::from(ends[0]),
            Some(_) => u32::from(ends[b]),
        };
        far(bank_of(a) as u16, end as u16).max(a)
    };
    let mut code = Vec::new();
    for (i, &(at, part)) in starts.iter().enumerate() {
        let next = starts
            .get(i + 1)
            .map(|s| s.0)
            .filter(|&n| bank_of(n) == bank_of(at));
        let data = data_starts
            .iter()
            .copied()
            .filter(|&d| d >= at && bank_of(d) == bank_of(at))
            .min();
        let end = [next, data, Some(section_end(at))]
            .into_iter()
            .flatten()
            .min()
            .expect("the section's end");
        let len = end - at;
        match part {
            Code::Startup | Code::Entry(_) => usage.startup += len,
            Code::Runtime => usage.runtime += len,
            Code::Function(f) => usage.code[f] = len,
            Code::Shared => usage.shared += len,
            Code::Trampoline(_) => usage.trampolines += len,
        }
        code.push((at..end, part));
    }
    let globals = g
        .global_at
        .iter()
        .map(|w| match *w {
            Word::Abs(a) => a,
            Word::Label(l, off) => addr_of(l).wrapping_add(off),
        })
        .collect();
    let global_banks = g
        .global_at
        .iter()
        .map(|w| match *w {
            Word::Abs(_) => 0,
            Word::Label(l, _) => (far_of(l) >> 16) as u16,
        })
        .collect();
    let vregs = (opts.opt == OptLevel::O0).then(|| {
        g.homes
            .iter()
            .map(|h| {
                h.iter()
                    .map(|l| match *l {
                        Loc::Mem(a) => a,
                        _ => unreachable!("-O0 keeps every register in memory"),
                    })
                    .collect()
            })
            .collect()
    });
    let mut symbols: Vec<(Far, String)> = names
        .iter()
        .filter(|(l, _)| labels.contains_key(l))
        .map(|(&l, n)| (far_of(Label(l)), n.clone()))
        .chain([(CODE_START as Far, "start".to_string())])
        .collect();
    for ((w, &at), global) in g.global_at.iter().zip(&globals).zip(&m.globals) {
        if matches!(w, Word::Abs(_)) && at != 0 {
            symbols.push((Far::from(at), global.name.clone()));
        }
    }
    symbols.sort();
    let mut loops: Vec<(Far, u32, u32)> = g
        .loop_heads
        .iter()
        .map(|(l, lo, hi)| (far_of(*l), *lo, *hi))
        .collect();
    loops.sort();
    loops.dedup_by_key(|l| l.0);
    Ok(Rom {
        bytes,
        globals,
        global_banks,
        cart,
        report,
        usage,
        debug: DebugMap {
            lines,
            code,
            vregs,
            slots: g.slot_at,
            symbols,
            loops,
        },
        listing,
        bisect: bisect.log(),
    })
}

/// A banked program laid out: its sections, its cartridge, and the stack it needs.
struct Banked {
    sections: Vec<link::Section>,
    cart: Cart,
    stack: u32,
    placement: BankMap,
}

/// Where a banked program's functions and data went.
struct BankMap {
    fns: Vec<u16>,
    /// Each trampoline: the function it reaches, and its label.
    stubs: Vec<(usize, Label)>,
}

/// Splits items at their piece markers.
fn pieces(items: Vec<Item>) -> Vec<(Piece, Vec<Item>)> {
    let mut out: Vec<(Piece, Vec<Item>)> = Vec::new();
    for item in items {
        match item {
            Item::Piece(p) => out.push((p, Vec::new())),
            item => out
                .last_mut()
                .expect("items start with a piece")
                .1
                .push(item),
        }
    }
    out
}

impl Gen<'_> {
    /// Names for labels, for the listing and the symbols.
    fn names(&self) -> HashMap<u32, String> {
        let m = self.m;
        let mut names: HashMap<u32, String> = HashMap::new();
        for (f, func) in m.fns.iter().enumerate() {
            names.insert(self.fn_labels[f].0, func.name.clone());
        }
        let rt = &self.rt;
        for (l, n) in [
            (rt.memcpy, "memcpy"),
            (rt.memset, "memset"),
            (rt.mul32, "mul32"),
            (rt.sdiv32, "sdiv32"),
            (rt.shl32, "shl32"),
            (rt.shr32, "shr32"),
            (rt.sar32, "sar32"),
            (rt.trap, "trap"),
            (rt.exit, "exit"),
        ] {
            names.insert(l.0, n.into());
        }
        if self.save.is_some() {
            names.insert(rt.save_load.0, "save_load".into());
            names.insert(rt.save_write.0, "save_write".into());
        }
        if let Some(l) = self.bank_call {
            names.insert(l.0, "bank_call".into());
        }
        for (i, l) in self.outlined.iter().enumerate() {
            names.insert(l.0, format!("shared_{i}"));
        }
        for (l, int) in self.vectors.iter().zip(ir::Interrupt::ALL) {
            if let Some(l) = l {
                names.insert(l.0, format!("{}_entry", int.name()));
            }
        }
        for (w, global) in self.global_at.iter().zip(&m.globals) {
            if let Word::Label(l, _) = w {
                names.insert(l.0, global.name.clone());
            }
        }
        names.insert(self.images[0].0, "ram_image".into());
        names.insert(self.images[1].0, "hram_image".into());
        for &(f, bank, l) in &self.stubs {
            names.insert(l.0, format!("{}_bank{bank}", m.fns[f].name));
        }
        names
    }
}

impl Gen<'_> {
    /// Places a banked program's code and data in banks: trampolines for calls between banks,
    /// `-Oz` sharing within each bank, and the sections to link.
    fn place(
        &mut self,
        opts: &Options,
        handler_stack: u32,
        ram: u32,
        battery: bool,
        weights: &[Vec<u64>],
    ) -> Result<Banked, String> {
        let m = self.m;
        if opts.mbc == Some(Mbc::None) {
            return Err(
                "the program does not fit in 32 KiB without banks, or asks for banks with \
                 `bank(n)`, but a cartridge without a controller holds 32 KiB of ROM"
                    .into(),
            );
        }
        let main = m.fn_named("main").expect("checked above").0;
        let pieces = pieces(std::mem::take(&mut self.items));
        let mut code = vec![0; m.fns.len()];
        let mut data = vec![0; m.globals.len()];
        let mut floating = vec![0; 2];
        let mut fixed = CODE_START as u32;
        let mut live = vec![false; m.fns.len()];
        for (piece, items) in &pieces {
            let s = link::size(items.clone(), self.optimize);
            match *piece {
                Piece::Fixed => fixed += s,
                Piece::Function(f) => {
                    code[f] = s;
                    live[f] = true;
                }
                Piece::Data(g) => data[g] = s,
                Piece::Image(k) => floating[k] = s,
            }
        }
        let p = bank::place(&bank::Request {
            m,
            live: &live,
            main,
            code: &code,
            weights,
            data: &data,
            floating: &floating,
            fixed,
            stub: if self.wide { 10 } else { 8 },
            spread: opts.spread,
            max_banks: opts.mbc.map_or(Mbc::Mbc5.max_banks(), Mbc::max_banks),
        })?;
        let cart = Cart::choose(p.used.len() as u32, true, ram, battery, opts.mbc)?;
        let bank_call = self
            .bank_call
            .expect("banked code has the trampoline routine");
        let stubs: Vec<(usize, u16, Label)> =
            p.stubs.iter().map(|&(f, b)| (f, b, self.label())).collect();
        let stub_of: HashMap<(usize, u16), Label> =
            stubs.iter().map(|&(f, b, l)| ((f, b), l)).collect();
        let fn_of: HashMap<u32, usize> =
            (0..m.fns.len()).map(|f| (self.fn_labels[f].0, f)).collect();
        // Calls and jumps to a function in another bank go to its trampoline, and data calls
        // that map a bank to the trampoline that maps it.
        let retarget = |items: &mut Vec<Item>, bank: u16| {
            let mut site = None;
            for item in items.iter_mut() {
                if let Item::Site(s) = item {
                    site = p.sites.get(s).copied();
                    continue;
                }
                if let Item::Op(Op::Call(_, Word::Label(l, _)) | Op::Jp(_, Word::Label(l, _)))
                | Item::Jump(_, l) = item
                    && let Some(&f) = fn_of.get(&l.0)
                {
                    let to = match site.take() {
                        Some(k) if p.fns[f] == 0 => Some(k),
                        _ if p.fns[f] != 0 && p.fns[f] != bank => Some(p.fns[f]),
                        _ => None,
                    };
                    if let Some(k) = to {
                        *l = stub_of[&(f, k)];
                    }
                }
            }
        };
        let banks = p.used.len();
        let mut code_items: Vec<Vec<Item>> = (0..banks).map(|_| Vec::new()).collect();
        let mut data_items: Vec<Vec<Item>> = (0..banks).map(|_| Vec::new()).collect();
        let mut entries = Vec::new();
        let mut prefix = None;
        for (piece, items) in pieces {
            match piece {
                // The startup code and the runtime routines, then the interrupt entries.
                Piece::Fixed if prefix.is_none() => {
                    code_items[0].extend(items);
                    prefix = Some(code_items[0].len());
                }
                Piece::Fixed => entries.extend(items),
                Piece::Function(f) => code_items[usize::from(p.fns[f])].extend(items),
                Piece::Data(g) => data_items[usize::from(p.data[g])].extend(items),
                Piece::Image(k) => data_items[usize::from(p.floating[k])].extend(items),
            }
        }
        for (b, items) in code_items.iter_mut().enumerate() {
            retarget(items, b as u16);
        }
        retarget(&mut entries, 0);
        if self.outline {
            for (b, items) in code_items.iter_mut().enumerate() {
                let from = if b == 0 { prefix.unwrap_or(0) } else { 0 };
                let (subroutines, labels) = crate::outline::run(items, from, &mut self.next_label);
                items.extend(subroutines);
                self.outlined.extend(labels);
            }
        }
        let mut stub_items = Vec::new();
        for &(f, bank, l) in &stubs {
            let [lo, hi] = bank.to_le_bytes();
            stub_items.extend([
                Item::Label(l),
                Item::Op(Op::Ld16(R16::Hl, Word::Label(self.fn_labels[f], 0))),
                Item::Op(Op::LdI(R8::A, lo)),
            ]);
            if self.wide {
                stub_items.push(Item::Op(Op::LdI(R8::C, hi)));
            }
            stub_items.push(Item::Op(Op::Jp(None, Word::Label(bank_call, 0))));
        }
        stub_items.extend(entries);
        let entries = stub_items;
        // For tests, banks can start where the one before ended, so no two bytes of the ROM
        // share an address.
        let disjoint = opts.spread.is_some() && p.used[1..].iter().sum::<u32>() <= bank::BANK_SIZE;
        let mut next = 0x4000u32;
        let mut sections = Vec::new();
        let mut entries = Some(entries);
        for (b, (mut items, data)) in code_items.into_iter().zip(data_items).enumerate() {
            if b == 0 {
                items.extend(entries.take().expect("bank 0 comes first"));
            }
            items.extend(data);
            let base = match b {
                0 => CODE_START as u16,
                _ if disjoint => {
                    let at = next;
                    next += p.used[b];
                    at as u16
                }
                _ => 0x4000,
            };
            sections.push(link::Section {
                bank: b as u16,
                base,
                end: if b == 0 { 0x4000 } else { 0x8000 },
                items,
            });
        }
        // A call through a trampoline also pushes the caller's bank and calls the function.
        let extra = if self.wide { 6 } else { 4 };
        let mapping: std::collections::HashSet<(usize, usize)> = p
            .sites
            .keys()
            .map(|&(f, b, i)| match &m.fns[f].blocks[b].insts[i] {
                Inst::Call { func, .. } => (f, func.0),
                _ => unreachable!("a site is a call"),
            })
            .collect();
        let far = |f: usize, g: usize| {
            (p.fns[g] != 0 && p.fns[g] != p.fns[f]) || mapping.contains(&(f, g))
        };
        let mut depth: Vec<Option<u32>> = vec![None; m.fns.len()];
        let mut stack = vec![main];
        while let Some(&f) = stack.last() {
            let callees: Vec<usize> = m.fns[f]
                .blocks
                .iter()
                .flat_map(|b| &b.insts)
                .filter_map(|i| match i {
                    Inst::Call { func, .. } => Some(func.0),
                    _ => None,
                })
                .collect();
            match callees.iter().find(|&&c| depth[c].is_none()) {
                Some(&c) => stack.push(c),
                None => {
                    let d = callees
                        .iter()
                        .map(|&c| 2 + if far(f, c) { extra } else { 0 } + depth[c].expect("done"))
                        .max()
                        .unwrap_or(0);
                    depth[f] = Some(d);
                    stack.pop();
                }
            }
        }
        let enter = 2 + if p.fns[main] != 0 { extra } else { 0 };
        let stack = enter + depth[main].expect("computed above") + 2 + handler_stack;
        let starts = stubs.iter().map(|&(f, _, l)| (f, l)).collect();
        self.stubs = stubs;
        Ok(Banked {
            sections,
            cart,
            stack,
            placement: BankMap {
                fns: p.fns,
                stubs: starts,
            },
        })
    }
}

impl Gen<'_> {
    fn label(&mut self) -> Label {
        self.next_label += 1;
        Label(self.next_label - 1)
    }

    /// Emits `op`, reaching addresses from `0xFF00` up with the shorter `ldh`.
    fn op(&mut self, op: Op) {
        let op = match op {
            Op::LdAAbs(Word::Abs(a)) if a >= 0xFF00 => Op::LdhA(a as u8),
            Op::StAAbs(Word::Abs(a)) if a >= 0xFF00 => Op::SthA(a as u8),
            op => op,
        };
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

    /// `images` are the initial bytes of RAM: where they are in ROM, where they go, and how many.
    fn startup(&mut self, main: FnId, images: &[(Label, u16, u32)], opts: &Options) {
        let stack_top = WRAM_END as u16;
        self.ops([Op::Di, Op::Ld16(R16::Sp, Word::Abs(stack_top))]);
        for &(image, to, len) in images {
            if len > 0 {
                if self.banked {
                    self.map_bank_of(image);
                }
                self.ops([
                    Op::Ld16(R16::Hl, Word::Label(image, 0)),
                    Op::Ld16(R16::De, Word::Abs(to)),
                    Op::Ld16(R16::Bc, Word::Abs(len as u16)),
                    Op::Call(None, Word::Label(self.rt.memcpy, 0)),
                ]);
            }
        }
        if self.banked {
            // `main` starts with bank 1 mapped, unless it is in a bank of its own.
            self.op(Op::LdI(R8::A, 1));
            self.switch(false);
            if self.wide {
                self.op(Op::Arith(Alu::Xor, R8::A));
                self.switch(true);
            }
        }
        if self.cart_ram_at {
            self.ops([Op::LdI(R8::A, 0x0A), Op::StAAbs(Word::Abs(0x0000))]);
        }
        if self.save.is_some() {
            self.op(Op::Call(None, Word::Label(self.rt.save_load, 0)));
        }
        let dma_code = self.label();
        if self.uses_dma {
            self.ops([
                Op::Ld16(R16::Hl, Word::Label(dma_code, 0)),
                Op::Ld16(R16::De, Word::Abs(0xFF00 | u16::from(DMA_ROUTINE))),
            ]);
            self.call_memcpy(DMA_CODE.len() as u16);
            self.ops([Op::Arith(Alu::Xor, R8::A), Op::SthA(IME_SHADOW)]);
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
        // Handlers stop once the program ends.
        self.op(Op::Di);
        if opts.test_dump {
            self.test_exit();
        }
        let halt = self.label();
        self.at(halt);
        self.op(Op::Jp(None, Word::Label(halt, 0)));
        if self.uses_dma {
            self.at(dma_code);
            self.items.push(Item::Bytes(DMA_CODE.to_vec()));
        }
    }

    /// Maps the bank `A` holds (its high bit, when `high`), noting it in `BANK_NOW`.
    fn switch(&mut self, high: bool) {
        if high {
            self.ops([Op::SthA(BANK_NOW + 1), Op::StAAbs(Word::Abs(0x3000))]);
        } else {
            self.ops([Op::SthA(BANK_NOW), Op::StAAbs(Word::Abs(0x2000))]);
        }
    }

    /// Maps the bank label `l` is in.
    fn map_bank_of(&mut self, l: Label) {
        self.items.push(Item::LdBank(R8::A, l, false));
        self.switch(false);
        if self.wide {
            self.items.push(Item::LdBank(R8::A, l, true));
            self.switch(true);
        }
    }

    /// The trampoline routine: a trampoline sets `HL` to a function and `A` (and `C`, when
    /// wide) to its bank, and jumps here. It maps that bank, calls the function, and maps the
    /// caller's bank back, keeping the result in `A` or `HL`.
    fn bank_call(&mut self) {
        let l = self.label();
        let go = self.label();
        self.bank_call = Some(l);
        self.routines.extend([l, go]);
        self.at(l);
        self.ops([Op::Ld(R8::B, R8::A), Op::LdhA(BANK_NOW), Op::Push(Stk::Af)]);
        if self.wide {
            self.ops([
                Op::LdhA(BANK_NOW + 1),
                Op::Push(Stk::Af),
                Op::Ld(R8::A, R8::C),
            ]);
            self.switch(true);
        }
        self.op(Op::Ld(R8::A, R8::B));
        self.switch(false);
        self.ops([
            Op::Call(None, Word::Label(go, 0)),
            Op::Ld(R8::B, R8::A),
            Op::Pop(Stk::Af),
        ]);
        if self.wide {
            self.switch(true);
            self.op(Op::Pop(Stk::Af));
        }
        self.switch(false);
        self.ops([Op::Ld(R8::A, R8::B), Op::Ret(None)]);
        self.at(go);
        self.op(Op::JpHl);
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
        bank(self, 3);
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
        bank(self, 1);
        copy(self, 0xC000, 0xA000, 0x2000);
        bank(self, 2);
        copy(self, 0x8000, 0xA000, 0x2000);
        bank(self, 3);
        for (i, b) in DUMP_MARKER.iter().enumerate() {
            self.ops([Op::LdI(R8::A, *b), Op::StAAbs(Word::Abs(0xA300 + i as u16))]);
        }
    }

    /// Generates the code each interrupt vector jumps to: it saves the registers the handler can
    /// change, and the runtime routines' scratch if the handler can change that, calls the
    /// handler, restores them, and returns with interrupts back on. `save_at` is free RAM for
    /// the scratch. Returns the most stack a handler needs on top of whatever it interrupts.
    fn handlers(&mut self, save_at: u16) -> u32 {
        let m = self.m;
        let regions = self.regions();
        let mut stack = 0;
        for (f, func) in m.fns.iter().enumerate() {
            let Some(int) = func.interrupt else { continue };
            let mut writes = 0;
            let mut scratch = false;
            let mut seen = vec![self.fn_labels[f].0];
            let mut work = seen.clone();
            while let Some(l) = work.pop() {
                let r = &regions[&l];
                writes |= r.writes;
                scratch |= r.scratch;
                for &c in &r.calls {
                    if !seen.contains(&c) {
                        seen.push(c);
                        work.push(c);
                    }
                }
            }
            if scratch {
                // The copy uses every register.
                writes = sm83::AF | sm83::BC | sm83::DE | sm83::HL;
                self.saves_scratch = true;
            }
            let pairs: Vec<Stk> = [
                (sm83::AF, Stk::Af),
                (sm83::BC, Stk::Bc),
                (sm83::DE, Stk::De),
                (sm83::HL, Stk::Hl),
            ]
            .into_iter()
            .filter(|(bit, _)| writes & bit != 0)
            .map(|(_, p)| p)
            .collect();
            let entry = self.label();
            self.vectors[int as usize] = Some(entry);
            self.at(entry);
            for &p in &pairs {
                self.op(Op::Push(p));
            }
            let hram = 0xFF00 | u16::from(SCRATCH);
            if scratch {
                self.ops([
                    Op::Ld16(R16::Hl, Word::Abs(hram)),
                    Op::Ld16(R16::De, Word::Abs(save_at)),
                ]);
                self.call_memcpy(SCRATCH_LEN);
            }
            self.op(Op::Call(None, Word::Label(self.fn_labels[f], 0)));
            if scratch {
                self.ops([
                    Op::Ld16(R16::Hl, Word::Abs(save_at)),
                    Op::Ld16(R16::De, Word::Abs(hram)),
                ]);
                self.call_memcpy(SCRATCH_LEN);
            }
            for &p in pairs.iter().rev() {
                self.op(Op::Pop(p));
            }
            self.op(Op::Reti);
            // The interrupted code's address, the saved pairs, and the handler's own calls.
            let need = 2 + 2 * pairs.len() as u32 + 2 * (m.call_depth(f) + 1);
            stack = stack.max(need);
        }
        stack
    }

    /// For each function and runtime routine, by entry label: what its own code changes and
    /// what it calls.
    fn regions(&self) -> HashMap<u32, Region> {
        let rt = &self.rt;
        let starts: Vec<u32> = [
            rt.memcpy, rt.memset, rt.mul32, rt.sdiv32, rt.shl32, rt.shr32, rt.sar32,
        ]
        .iter()
        .chain(&self.fn_labels)
        .chain(&self.outlined)
        .chain(&self.routines)
        .map(|l| l.0)
        .collect();
        let mut regions: HashMap<u32, Region> = HashMap::new();
        let mut cur = None;
        for item in &self.items {
            match item {
                Item::Label(l) if starts.contains(&l.0) => {
                    cur = Some(l.0);
                    regions.entry(l.0).or_default();
                }
                Item::Op(op) => {
                    let Some(r) = cur.and_then(|c| regions.get_mut(&c)) else {
                        continue;
                    };
                    r.writes |= op.writes();
                    match *op {
                        Op::SthA(a) if (SCRATCH..SCRATCH + SCRATCH_LEN as u8).contains(&a) => {
                            r.scratch = true
                        }
                        Op::Call(_, Word::Label(l, _)) => r.calls.push(l.0),
                        _ => {}
                    }
                }
                _ => {}
            }
        }
        regions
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

        // mul32: ACC = ACC * OPND, keeping the low 32 bits. One round per bit of OPND, stopping
        // once no set bits are left, so small multipliers are quick.
        self.at(rt.mul32);
        self.op(Op::Arith(Alu::Xor, R8::A));
        for i in 0..4 {
            self.op(Op::SthA(REM + i));
        }
        let lp = self.label();
        let skip = self.label();
        let done = self.label();
        self.at(lp);
        self.ops([Op::LdhA(OPND), Op::Ld(R8::B, R8::A)]);
        for i in 1..4 {
            self.ops([
                Op::LdhA(OPND + i),
                Op::Arith(Alu::Or, R8::B),
                Op::Ld(R8::B, R8::A),
            ]);
        }
        self.op(jp(Some(Cond::Z), done));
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
        self.op(jp(None, lp));
        self.at(done);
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
        if let Some(save) = self.save {
            self.save_routines(save);
        }
        if self.banked {
            self.bank_call();
        }
    }

    /// The routines that read the save at startup and write it for `save`; see [`crate::save`].
    /// Cartridge RAM is on only while they run, unless the program has globals there.
    fn save_routines(&mut self, s: SavePlan) {
        use crate::save::{COPIES, HEADER, MAGIC};
        let jp = |cc, l: Label| Op::Jp(cc, Word::Label(l, 0));
        let [hash_lo, hash_hi] = s.layout.hash.to_le_bytes();
        let len = s.layout.len;
        let ram_on = [Op::LdI(R8::A, 0x0A), Op::StAAbs(Word::Abs(0x0000))];
        let ram_off = [Op::Arith(Alu::Xor, R8::A), Op::StAAbs(Word::Abs(0x0000))];

        // sum: D and E = the two checksum sums of BC (at least 1) bytes from HL.
        let sum = self.label();
        let check = self.label();
        self.routines
            .extend([sum, check, self.rt.save_load, self.rt.save_write]);
        self.at(sum);
        self.op(Op::Ld16(R16::De, Word::Abs(0)));
        let l = self.label();
        self.at(l);
        self.ops([
            Op::LdA(Ind::HlInc),
            Op::Arith(Alu::Add, R8::D),
            Op::Ld(R8::D, R8::A),
            Op::Arith(Alu::Add, R8::E),
            Op::Ld(R8::E, R8::A),
            Op::Dec16(R16::Bc),
            Op::Ld(R8::A, R8::B),
            Op::Arith(Alu::Or, R8::C),
            jp(Some(Cond::Nz), l),
            Op::Ret(None),
        ]);

        // check: whether the copy at HL is valid (Z), and its sequence number in A.
        self.at(check);
        self.ops([
            Op::Push(Stk::Hl),
            Op::Ld16(R16::De, Word::Abs(4)),
            Op::AddHl(R16::De),
            Op::Ld16(R16::Bc, Word::Abs(len + HEADER - 4)),
            Op::Call(None, Word::Label(sum, 0)),
            Op::Pop(Stk::Hl),
        ]);
        for expect in [
            Op::ArithI(Alu::Cp, MAGIC[0]),
            Op::ArithI(Alu::Cp, MAGIC[1]),
            Op::Arith(Alu::Cp, R8::D),
            Op::Arith(Alu::Cp, R8::E),
            Op::ArithI(Alu::Cp, hash_lo),
            Op::ArithI(Alu::Cp, hash_hi),
        ] {
            self.ops([Op::LdA(Ind::HlInc), expect, Op::Ret(Some(Cond::Nz))]);
        }
        self.ops([Op::LdA(Ind::HlInc), Op::Ret(None)]);

        // load: takes the newer valid copy, and sets the state so the next save writes the
        // other one with the next sequence number.
        let use_a = self.label();
        let use_b = self.label();
        let take = self.label();
        let none = self.label();
        let b_bad = self.label();
        self.at(self.rt.save_load);
        if !self.cart_ram_at {
            self.ops(ram_on);
        }
        self.ops([
            Op::Ld16(R16::Hl, Word::Abs(COPIES[0])),
            Op::Call(None, Word::Label(check, 0)),
            Op::Push(Stk::Af),
            Op::Ld16(R16::Hl, Word::Abs(COPIES[1])),
            Op::Call(None, Word::Label(check, 0)),
            jp(Some(Cond::Nz), b_bad),
            Op::Ld(R8::B, R8::A),
            Op::Pop(Stk::Af),
            jp(Some(Cond::Nz), use_b),
            // Both are valid: B is newer when its number is ahead by less than half the range.
            Op::Ld(R8::C, R8::A),
            Op::Ld(R8::A, R8::B),
            Op::Arith(Alu::Sub, R8::C),
            Op::Bit(7, R8::A),
            jp(Some(Cond::Z), use_b),
            Op::Ld(R8::A, R8::C),
            jp(None, use_a),
        ]);
        self.at(b_bad);
        self.ops([Op::Pop(Stk::Af), jp(Some(Cond::Nz), none)]);
        // A is the one, with its number in A.
        self.at(use_a);
        self.ops([
            Op::Ld(R8::B, R8::A),
            Op::LdI(R8::C, 1),
            Op::Ld16(R16::Hl, Word::Abs(COPIES[0] + HEADER)),
            jp(None, take),
        ]);
        // B is the one, with its number in B.
        self.at(use_b);
        self.ops([
            Op::LdI(R8::C, 0),
            Op::Ld16(R16::Hl, Word::Abs(COPIES[1] + HEADER)),
        ]);
        self.at(take);
        self.ops([
            Op::Ld(R8::A, R8::C),
            Op::StAAbs(Word::Abs(s.state)),
            Op::Ld(R8::A, R8::B),
            Op::Inc(R8::A),
            Op::StAAbs(Word::Abs(s.state + 1)),
        ]);
        if len > 0 {
            self.op(Op::Ld16(R16::De, Word::Abs(s.block)));
            self.call_memcpy(len);
        }
        self.at(none);
        if !self.cart_ram_at {
            self.ops(ram_off);
        }
        self.op(Op::Ret(None));

        // write: fills the copy the state names, its marker last, then moves the state on.
        let base_b = self.label();
        self.at(self.rt.save_write);
        if !self.cart_ram_at {
            self.ops(ram_on);
        }
        self.ops([
            Op::LdAAbs(Word::Abs(s.state)),
            Op::Ld16(R16::Hl, Word::Abs(COPIES[0])),
            Op::Arith(Alu::Or, R8::A),
            jp(Some(Cond::Z), base_b),
            Op::Ld16(R16::Hl, Word::Abs(COPIES[1])),
        ]);
        self.at(base_b);
        self.ops([
            Op::Push(Stk::Hl),
            Op::Arith(Alu::Xor, R8::A),
            Op::StA(Ind::HlInc),
            Op::StA(Ind::HlInc),
            Op::Inc16(R16::Hl),
            Op::Inc16(R16::Hl),
            Op::LdI(R8::A, hash_lo),
            Op::StA(Ind::HlInc),
            Op::LdI(R8::A, hash_hi),
            Op::StA(Ind::HlInc),
            Op::LdAAbs(Word::Abs(s.state + 1)),
            Op::StA(Ind::HlInc),
            Op::Arith(Alu::Xor, R8::A),
            Op::StA(Ind::HlInc),
        ]);
        if len > 0 {
            self.ops([
                Op::Ld(R8::D, R8::H),
                Op::Ld(R8::E, R8::L),
                Op::Ld16(R16::Hl, Word::Abs(s.block)),
            ]);
            self.call_memcpy(len);
        }
        self.ops([
            Op::Pop(Stk::Hl),
            Op::Push(Stk::Hl),
            Op::Ld16(R16::De, Word::Abs(4)),
            Op::AddHl(R16::De),
            Op::Ld16(R16::Bc, Word::Abs(len + HEADER - 4)),
            Op::Call(None, Word::Label(sum, 0)),
            Op::Pop(Stk::Hl),
            Op::Inc16(R16::Hl),
            Op::Inc16(R16::Hl),
            Op::Ld(R8::A, R8::D),
            Op::StA(Ind::HlInc),
            Op::Ld(R8::A, R8::E),
            Op::StA(Ind::HlDec),
            Op::Dec16(R16::Hl),
            Op::LdI(R8::A, MAGIC[1]),
            Op::StA(Ind::HlDec),
            Op::LdI(R8::A, MAGIC[0]),
            Op::StA(Ind::HlInc),
            Op::Ld16(R16::Hl, Word::Abs(s.state)),
            Op::LdA(Ind::HlInc),
            Op::ArithI(Alu::Xor, 1),
            Op::Dec16(R16::Hl),
            Op::StA(Ind::HlInc),
            Op::Inc(R8::HlInd),
        ]);
        if !self.cart_ram_at {
            self.ops(ram_off);
        }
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

    fn loc(&self, r: VReg) -> Loc {
        self.homes[self.cur][r.0 as usize]
    }

    fn width(&self, r: VReg) -> Width {
        self.m.fns[self.cur].vregs[r.0 as usize]
    }

    /// Where byte `i` of an operand is.
    fn byte(&self, o: Operand, i: u16) -> Byte {
        match o {
            Operand::Imm(v) => Byte::Imm((v >> (8 * i)) as u8),
            Operand::Reg(r) => match self.loc(r) {
                Loc::Mem(at) => Byte::Mem(at + i),
                Loc::R8(r) => Byte::Reg(r),
                Loc::Pair(lo, hi) => Byte::Reg(if i == 0 { lo } else { hi }),
            },
        }
    }

    /// `A` = byte `i` of an operand.
    fn ld_a(&mut self, o: Operand, i: u16) {
        match self.byte(o, i) {
            Byte::Imm(v) => self.op(Op::LdI(R8::A, v)),
            Byte::Reg(r) => self.op(Op::Ld(R8::A, r)),
            Byte::Mem(at) => self.op(Op::LdAAbs(Word::Abs(at))),
        }
    }

    /// Byte `i` of `r` = `A`.
    fn st_a(&mut self, r: VReg, i: u16) {
        match self.byte(Operand::Reg(r), i) {
            Byte::Reg(d) => self.op(Op::Ld(d, R8::A)),
            Byte::Mem(at) => self.op(Op::StAAbs(Word::Abs(at))),
            Byte::Imm(_) => unreachable!("registers are not immediates"),
        }
    }

    /// `A` = `A` op byte `i` of an operand. Uses `HL` for an operand in memory.
    fn alu(&mut self, op: Alu, o: Operand, i: u16) {
        match self.byte(o, i) {
            Byte::Imm(v) => self.op(Op::ArithI(op, v)),
            Byte::Reg(r) => self.op(Op::Arith(op, r)),
            Byte::Mem(at) => self.ops([Op::Ld16(R16::Hl, Word::Abs(at)), Op::Arith(op, R8::HlInd)]),
        }
    }

    /// Byte `i` of `dst` = byte `j` of `src`.
    fn mov(&mut self, dst: VReg, i: u16, src: Operand, j: u16) {
        let from = self.byte(src, j);
        match (self.byte(Operand::Reg(dst), i), from) {
            (Byte::Reg(d), Byte::Reg(s)) if d == s => {}
            (Byte::Reg(d), Byte::Reg(s)) => self.op(Op::Ld(d, s)),
            (Byte::Reg(d), Byte::Imm(v)) => self.op(Op::LdI(d, v)),
            (Byte::Mem(d), Byte::Mem(s)) if d == s => {}
            _ => {
                self.ld_a(src, j);
                self.st_a(dst, i);
            }
        }
    }

    /// `HL` = a 16-bit operand.
    fn load_hl(&mut self, o: Operand) {
        match (o, self.byte(o, 0), self.byte(o, 1)) {
            (Operand::Imm(v), ..) => self.op(Op::Ld16(R16::Hl, Word::Abs(v))),
            (_, Byte::Reg(lo), Byte::Reg(hi)) => self.ops([Op::Ld(R8::L, lo), Op::Ld(R8::H, hi)]),
            (_, Byte::Mem(at), _) => self.ops([
                Op::Ld16(R16::Hl, Word::Abs(at)),
                Op::LdA(Ind::HlInc),
                Op::Ld(R8::H, R8::HlInd),
                Op::Ld(R8::L, R8::A),
            ]),
            _ => unreachable!("16-bit registers live in a pair or in memory"),
        }
    }

    fn store_hl(&mut self, r: VReg) {
        match (self.byte(Operand::Reg(r), 0), self.byte(Operand::Reg(r), 1)) {
            (Byte::Reg(lo), Byte::Reg(hi)) => self.ops([Op::Ld(lo, R8::L), Op::Ld(hi, R8::H)]),
            _ => self.ops([
                Op::Ld(R8::A, R8::L),
                Op::StAAbs(self.abs(r, 0)),
                Op::Ld(R8::A, R8::H),
                Op::StAAbs(self.abs(r, 1)),
            ]),
        }
    }

    fn abs(&self, r: VReg, i: u16) -> Word {
        match self.byte(Operand::Reg(r), i) {
            Byte::Mem(at) => Word::Abs(at),
            _ => unreachable!("only for registers in memory"),
        }
    }

    /// The address as a constant, if it does not depend on a register.
    fn const_addr(&self, a: &Addr) -> Option<Word> {
        match a.base {
            Base::Global(g) => Some(match self.global_at[g.0] {
                Word::Abs(v) => Word::Abs(v.wrapping_add(a.offset)),
                Word::Label(l, off) => Word::Label(l, off.wrapping_add(a.offset)),
            }),
            Base::Slot(s) => Some(Word::Abs(
                self.slot_at[self.cur][s.0 as usize].wrapping_add(a.offset),
            )),
            Base::Reg(_) => None,
        }
    }

    /// Whether a load or store of `value` at `addr` is cheaper through `A` with absolute
    /// addresses than through `HL`: the address is fixed, and either it is high RAM (`ldh`), or
    /// the value is one byte, or it lives in memory and would pass through `A` anyway.
    fn through_a(&self, addr: &Addr, value: Operand) -> bool {
        let Some(at) = self.const_addr(addr) else {
            return false;
        };
        let high = matches!(at, Word::Abs(a) if a >= 0xFF00);
        let in_memory = matches!(value, Operand::Reg(r) if matches!(self.loc(r), Loc::Mem(_)));
        let byte = match value {
            Operand::Reg(r) => self.width(r) == Width::W8,
            Operand::Imm(_) => false,
        };
        high || in_memory || byte
    }

    /// `HL` = the address. Uses `A` and `HL` only.
    fn addr_hl(&mut self, a: &Addr) {
        if let Some(w) = self.const_addr(a) {
            self.op(Op::Ld16(R16::Hl, w));
            return;
        }
        let Base::Reg(r) = a.base else {
            unreachable!("other bases are constant")
        };
        self.load_hl(Operand::Reg(r));
        match a.offset {
            0 => {}
            k @ 1..=3 => {
                for _ in 0..k {
                    self.op(Op::Inc16(R16::Hl));
                }
            }
            k => self.ops([
                Op::Ld(R8::A, R8::L),
                Op::ArithI(Alu::Add, k as u8),
                Op::Ld(R8::L, R8::A),
                Op::Ld(R8::A, R8::H),
                Op::ArithI(Alu::Adc, (k >> 8) as u8),
                Op::Ld(R8::H, R8::A),
            ]),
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
        for i in 0..w.bytes() {
            self.ld_a(o, i);
            self.op(Op::SthA(at + i as u8));
        }
        if signed {
            self.ops([Op::Rla, Op::Arith(Alu::Sbc, R8::A)]);
        } else {
            self.op(Op::Arith(Alu::Xor, R8::A));
        }
        for i in w.bytes() as u8..4 {
            self.op(Op::SthA(at + i));
        }
    }

    /// Stores the low bytes of the 32-bit value at `at` into `dst`.
    fn store32(&mut self, at: u8, dst: VReg) {
        for i in 0..self.width(dst).bytes() {
            self.op(Op::LdhA(at + i as u8));
            self.st_a(dst, i);
        }
    }

    /// `DE` = a shift amount, zero-extended.
    fn amount_de(&mut self, o: Operand) {
        match o {
            Operand::Imm(v) => self.op(Op::Ld16(R16::De, Word::Abs(v))),
            Operand::Reg(r) if self.width(r) == Width::W8 => {
                self.ld_a(o, 0);
                self.ops([Op::Ld(R8::E, R8::A), Op::LdI(R8::D, 0)]);
            }
            Operand::Reg(_) => match (self.byte(o, 0), self.byte(o, 1)) {
                (Byte::Reg(R8::E), Byte::Reg(R8::D)) => {}
                (Byte::Reg(lo), Byte::Reg(hi)) => self.ops([Op::Ld(R8::E, lo), Op::Ld(R8::D, hi)]),
                _ => {
                    self.ld_a(o, 0);
                    self.op(Op::Ld(R8::E, R8::A));
                    self.ld_a(o, 1);
                    self.op(Op::Ld(R8::D, R8::A));
                }
            },
        }
    }

    fn call_rt(&mut self, l: Label) {
        self.op(Op::Call(None, Word::Label(l, 0)));
    }

    fn jump(&mut self, cc: Option<Cond>, l: Label) {
        self.items.push(Item::Jump(cc, l));
    }

    fn function(&mut self, f: usize) {
        self.cur = f;
        let func = &self.m.fns[f];
        let live_out = if self.optimize {
            func.live_out()
        } else {
            Vec::new()
        };
        let block_labels: Vec<Label> = func.blocks.iter().map(|_| self.label()).collect();
        for (h, lo, hi) in crate::loops::bounds(func) {
            self.loop_heads.push((block_labels[h], lo, hi));
        }
        let entry = self.fn_labels[f];
        self.at(entry);
        let order = std::mem::take(&mut self.orders[f]);
        for (pos, &i) in order.iter().enumerate() {
            let block = &func.blocks[i];
            self.at(block_labels[i]);
            let mut insts = &block.insts[..];
            let mut flags = None;
            // A comparison only the branch reads sets the flags the branch jumps on.
            if let (
                Some(Inst::Cmp {
                    op,
                    width,
                    dst,
                    a,
                    b,
                }),
                Term::Branch {
                    cond: Operand::Reg(c),
                    ..
                },
            ) = (insts.last(), &block.term)
                && self.optimize
                && c == dst
                && !live_out[i].contains(*dst)
            {
                let last = insts.len() - 1;
                for (k, inst) in insts[..last].iter().enumerate() {
                    self.site = (i, k);
                    self.inst(inst);
                }
                flags = Some(match zero_test(func, &insts[..last], *op, *width, *a, *b) {
                    Some(cc) => cc,
                    None => self.cmp_flags(*op, *width, *a, *b),
                });
                insts = &[];
            }
            for (k, inst) in insts.iter().enumerate() {
                self.site = (i, k);
                self.inst(inst);
            }
            let next = order.get(pos + 1).map(|&b| block_labels[b]);
            self.term(&block.term, &block_labels, next, flags);
        }
    }

    fn inst(&mut self, inst: &Inst) {
        match inst {
            Inst::Pos(p) => self.items.push(Item::Loc(*p)),
            Inst::Copy { dst, src } => match (self.loc(*dst), src) {
                (Loc::Pair(R8::C, R8::B), Operand::Imm(v)) => {
                    self.op(Op::Ld16(R16::Bc, Word::Abs(*v)))
                }
                (Loc::Pair(R8::E, R8::D), Operand::Imm(v)) => {
                    self.op(Op::Ld16(R16::De, Word::Abs(*v)))
                }
                _ => {
                    for i in 0..self.width(*dst).bytes() {
                        self.mov(*dst, i, *src, i);
                    }
                }
            },
            Inst::Unary { op, dst, src } => {
                let w = self.width(*dst);
                for i in 0..w.bytes() {
                    self.ld_a(*src, i);
                    self.op(Op::Cpl);
                    match (op, w, i) {
                        (UnOp::Not, ..) => {}
                        (UnOp::Neg, Width::W8, _) => self.op(Op::Inc(R8::A)),
                        (UnOp::Neg, Width::W16, 0) => self.op(Op::ArithI(Alu::Add, 1)),
                        (UnOp::Neg, Width::W16, _) => self.op(Op::ArithI(Alu::Adc, 0)),
                    }
                    self.st_a(*dst, i);
                }
            }
            Inst::Binary { op, dst, a, b } => self.binary(*op, *dst, *a, *b),
            Inst::Cmp {
                op,
                width,
                dst,
                a,
                b,
            } => {
                let cc = self.cmp_flags(*op, *width, *a, *b);
                match cc {
                    Cond::Z | Cond::Nz => {
                        let skip = if cc == Cond::Z { Cond::Nz } else { Cond::Z };
                        let done = self.label();
                        self.op(Op::LdI(R8::A, 0));
                        self.jump(Some(skip), done);
                        self.op(Op::Inc(R8::A));
                        self.at(done);
                    }
                    Cond::C => self.ops([Op::Arith(Alu::Sbc, R8::A), Op::ArithI(Alu::And, 1)]),
                    Cond::Nc => {
                        self.ops([Op::Ccf, Op::Arith(Alu::Sbc, R8::A), Op::ArithI(Alu::And, 1)])
                    }
                }
                self.st_a(*dst, 0);
            }
            Inst::Conv { op, dst, src } => match op {
                Conv::Trunc => self.mov(*dst, 0, *src, 0),
                Conv::Zext => {
                    self.mov(*dst, 0, *src, 0);
                    self.mov(*dst, 1, Operand::Imm(0), 0);
                }
                Conv::Sext => {
                    self.ld_a(*src, 0);
                    self.st_a(*dst, 0);
                    self.ops([Op::Rla, Op::Arith(Alu::Sbc, R8::A)]);
                    self.st_a(*dst, 1);
                }
            },
            Inst::AddrOf { dst, addr } => match (self.loc(*dst), self.const_addr(addr)) {
                (Loc::Pair(R8::C, R8::B), Some(w)) => self.op(Op::Ld16(R16::Bc, w)),
                (Loc::Pair(R8::E, R8::D), Some(w)) => self.op(Op::Ld16(R16::De, w)),
                _ => {
                    self.addr_hl(addr);
                    self.store_hl(*dst);
                }
            },
            Inst::Load { dst, addr, .. } if self.through_a(addr, Operand::Reg(*dst)) => {
                let Some(at) = self.const_addr(addr) else {
                    unreachable!("checked by `through_a`")
                };
                for i in 0..self.width(*dst).bytes() {
                    self.op(Op::LdAAbs(word_add(at, i)));
                    self.st_a(*dst, i);
                }
            }
            Inst::Store {
                width, addr, src, ..
            } if self.through_a(addr, *src) => {
                let Some(at) = self.const_addr(addr) else {
                    unreachable!("checked by `through_a`")
                };
                for i in 0..width.bytes() {
                    self.ld_a(*src, i);
                    self.op(Op::StAAbs(word_add(at, i)));
                }
            }
            Inst::Load { dst, addr, .. } => {
                self.addr_hl(addr);
                let w = self.width(*dst);
                for i in 0..w.bytes() {
                    if i > 0 {
                        self.op(Op::Inc16(R16::Hl));
                    }
                    match self.byte(Operand::Reg(*dst), i) {
                        Byte::Reg(r) => self.op(Op::Ld(r, R8::HlInd)),
                        _ => {
                            self.op(Op::Ld(R8::A, R8::HlInd));
                            self.st_a(*dst, i);
                        }
                    }
                }
            }
            Inst::Store {
                width, addr, src, ..
            } => {
                self.addr_hl(addr);
                for i in 0..width.bytes() {
                    if i > 0 {
                        self.op(Op::Inc16(R16::Hl));
                    }
                    match self.byte(*src, i) {
                        Byte::Imm(v) => self.op(Op::LdI(R8::HlInd, v)),
                        Byte::Reg(r) => self.op(Op::Ld(R8::HlInd, r)),
                        Byte::Mem(at) => {
                            self.ops([Op::LdAAbs(Word::Abs(at)), Op::Ld(R8::HlInd, R8::A)])
                        }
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
            // With interrupts off and one already requested, the CPU runs the byte after `halt`
            // twice; a `nop` there makes that harmless.
            Inst::Halt => self.ops([Op::Halt, Op::Nop]),
            Inst::Save => self.op(Op::Call(None, Word::Label(self.rt.save_write, 0))),
            Inst::SetIme(on) => {
                if self.uses_dma {
                    self.ops([Op::LdI(R8::A, u8::from(*on)), Op::SthA(IME_SHADOW)]);
                }
                self.op(if *on { Op::Ei } else { Op::Di });
            }
            Inst::OamDma(g) => {
                let Word::Abs(at) = self.global_at[g.0] else {
                    unreachable!("DMA sources are in work RAM")
                };
                let routine = Word::Abs(0xFF00 | u16::from(DMA_ROUTINE));
                if self.in_handler[self.cur] {
                    self.ops([Op::LdI(R8::A, (at >> 8) as u8), Op::Call(None, routine)]);
                } else {
                    // An interrupt during the copy would run code the CPU cannot reach.
                    let done = self.label();
                    self.ops([
                        Op::Di,
                        Op::LdI(R8::A, (at >> 8) as u8),
                        Op::Call(None, routine),
                        Op::LdhA(IME_SHADOW),
                        Op::Arith(Alu::Or, R8::A),
                    ]);
                    self.jump(Some(Cond::Z), done);
                    self.op(Op::Ei);
                    self.at(done);
                }
            }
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
        if let (BinOp::Add | BinOp::Sub, Operand::Reg(r), Operand::Imm(1)) = (op, a, b)
            && self.loc(r) == self.loc(dst)
            && self.step(op == BinOp::Add, dst)
        {
            return;
        }
        if let Some((lo, hi)) = alu {
            for i in 0..w.bytes() {
                self.ld_a(a, i);
                self.alu(if i == 0 { lo } else { hi }, b, i);
                self.st_a(dst, i);
            }
            return;
        }
        if let (BinOp::Shl | BinOp::ShrU | BinOp::ShrS, Operand::Imm(k)) = (op, b) {
            self.shift_by(op, w, dst, a, k);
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
                self.load32(OPND, b, w, true);
                self.op(Op::Ld16(R16::De, Word::Abs(u16::from(frac))));
                self.call_rt(rt.shl32);
                self.call_rt(rt.sdiv32);
                self.store32(ACC, dst);
            }
            _ => unreachable!("handled above"),
        }
    }

    /// Shifts by a constant, inline.
    fn shift_by(&mut self, op: BinOp, w: Width, dst: VReg, a: Operand, k: u16) {
        let bits = w.bits() as u16;
        let k = match op {
            BinOp::ShrS => k.min(bits - 1),
            _ if k >= bits => {
                self.inst(&Inst::Copy {
                    dst,
                    src: Operand::Imm(0),
                });
                return;
            }
            _ => k,
        };
        match w {
            Width::W8 => {
                let rot = match op {
                    BinOp::Shl => Rot::Sla,
                    BinOp::ShrU => Rot::Srl,
                    _ => Rot::Sra,
                };
                self.ld_a(a, 0);
                for _ in 0..k {
                    self.op(Op::Cb(rot, R8::A));
                }
                self.st_a(dst, 0);
            }
            Width::W16 => {
                self.load_hl(a);
                let mut k = k;
                if k >= 8 {
                    // Move a whole byte, then shift what is left of it.
                    k -= 8;
                    match op {
                        BinOp::Shl => self.ops([Op::Ld(R8::H, R8::L), Op::LdI(R8::L, 0)]),
                        BinOp::ShrU => self.ops([Op::Ld(R8::L, R8::H), Op::LdI(R8::H, 0)]),
                        _ => self.ops([
                            Op::Ld(R8::L, R8::H),
                            Op::Ld(R8::A, R8::H),
                            Op::Rla,
                            Op::Arith(Alu::Sbc, R8::A),
                            Op::Ld(R8::H, R8::A),
                        ]),
                    }
                    for _ in 0..k {
                        match op {
                            BinOp::Shl => self.op(Op::Cb(Rot::Sla, R8::H)),
                            BinOp::ShrU => self.op(Op::Cb(Rot::Srl, R8::L)),
                            _ => self.op(Op::Cb(Rot::Sra, R8::L)),
                        }
                    }
                } else {
                    for _ in 0..k {
                        match op {
                            BinOp::Shl => self.op(Op::AddHl(R16::Hl)),
                            BinOp::ShrU => {
                                self.ops([Op::Cb(Rot::Srl, R8::H), Op::Cb(Rot::Rr, R8::L)])
                            }
                            _ => self.ops([Op::Cb(Rot::Sra, R8::H), Op::Cb(Rot::Rr, R8::L)]),
                        }
                    }
                }
                self.store_hl(dst);
            }
        }
    }

    /// Adds or subtracts 1 in place with `inc` or `dec`, if `r`'s home allows it.
    fn step(&mut self, up: bool, r: VReg) -> bool {
        let pair = |p| if up { Op::Inc16(p) } else { Op::Dec16(p) };
        let byte = |r| if up { Op::Inc(r) } else { Op::Dec(r) };
        match (self.width(r), self.loc(r)) {
            (Width::W8, Loc::R8(x)) => self.op(byte(x)),
            (Width::W8, Loc::Mem(at)) => {
                self.ops([Op::Ld16(R16::Hl, Word::Abs(at)), byte(R8::HlInd)]);
            }
            (Width::W16, Loc::Pair(R8::C, R8::B)) => self.op(pair(R16::Bc)),
            (Width::W16, Loc::Pair(R8::E, R8::D)) => self.op(pair(R16::De)),
            _ => return false,
        }
        true
    }

    /// Compares and returns the flag condition that holds when the comparison does.
    fn cmp_flags(&mut self, op: CmpOp, w: Width, a: Operand, b: Operand) -> Cond {
        // `a <= b` is `!(b < a)`.
        let (x, y) = if matches!(op, CmpOp::LeU | CmpOp::LeS) {
            (b, a)
        } else {
            (a, b)
        };
        match (op, w) {
            (CmpOp::Eq | CmpOp::Ne, _) => {
                let done = self.label();
                for i in 0..w.bytes() {
                    if i > 0 {
                        self.jump(Some(Cond::Nz), done);
                    }
                    self.ld_a(x, i);
                    self.alu(Alu::Cp, y, i);
                }
                self.at(done);
            }
            (CmpOp::LtU | CmpOp::LeU, _) => self.sub_flags(x, y, w),
            (CmpOp::LtS | CmpOp::LeS, Width::W8) => {
                if let Operand::Imm(v) = y {
                    self.ld_a(x, 0);
                    self.ops([
                        Op::ArithI(Alu::Xor, 0x80),
                        Op::ArithI(Alu::Cp, v as u8 ^ 0x80),
                    ]);
                } else {
                    self.ld_a(y, 0);
                    self.ops([Op::ArithI(Alu::Xor, 0x80), Op::Ld(R8::L, R8::A)]);
                    self.ld_a(x, 0);
                    self.ops([Op::ArithI(Alu::Xor, 0x80), Op::Arith(Alu::Cp, R8::L)]);
                }
            }
            (CmpOp::LtS | CmpOp::LeS, Width::W16) => {
                // With equal signs, the unsigned comparison decides; otherwise `x` is less
                // when it is negative.
                let same = self.label();
                let done = self.label();
                self.ld_a(x, 1);
                self.alu(Alu::Xor, y, 1);
                self.op(Op::Rla);
                self.jump(Some(Cond::Nc), same);
                self.ld_a(x, 1);
                self.op(Op::Rla);
                self.jump(None, done);
                self.at(same);
                self.sub_flags(x, y, w);
                self.at(done);
            }
        }
        match op {
            CmpOp::Eq => Cond::Z,
            CmpOp::Ne => Cond::Nz,
            CmpOp::LtU | CmpOp::LtS => Cond::C,
            CmpOp::LeU | CmpOp::LeS => Cond::Nc,
        }
    }

    /// Carry = `x < y`, unsigned.
    fn sub_flags(&mut self, x: Operand, y: Operand, w: Width) {
        for i in 0..w.bytes() {
            self.ld_a(x, i);
            let op = match (w, i) {
                (Width::W8, _) => Alu::Cp,
                (_, 0) => Alu::Sub,
                _ => Alu::Sbc,
            };
            self.alu(op, y, i);
        }
    }

    fn call(&mut self, func: FnId, args: &[Arg], dst: Option<&Dest>) {
        let callee = &self.m.fns[func.0];
        // Values first: block copies clobber the registers they might be in.
        for (arg, param) in args.iter().zip(&callee.params) {
            let (o, w, to) = match (arg, param) {
                (Arg::Value(o), Param::Reg(r)) => {
                    let Loc::Mem(at) = self.homes[func.0][r.0 as usize] else {
                        unreachable!("parameters live in memory")
                    };
                    (*o, callee.vregs[r.0 as usize], at)
                }
                (Arg::Value(o), Param::Scalar(s, w)) => {
                    (*o, *w, self.slot_at[func.0][s.0 as usize])
                }
                (Arg::Mem(_), Param::Mem(_)) => continue,
                _ => unreachable!("the IR verifier checks argument kinds"),
            };
            for i in 0..w.bytes() {
                self.ld_a(o, i);
                self.op(Op::StAAbs(Word::Abs(to + i)));
            }
        }
        for (arg, param) in args.iter().zip(&callee.params) {
            if let (Arg::Mem(a), Param::Mem(s)) = (arg, param) {
                let to = self.slot_at[func.0][s.0 as usize];
                let len = callee.slots[s.0 as usize];
                self.op(Op::Ld16(R16::De, Word::Abs(to)));
                self.addr_hl(a);
                self.call_memcpy(len);
            }
        }
        if self.banked {
            self.items
                .push(Item::Site((self.cur, self.site.0, self.site.1)));
        }
        self.op(Op::Call(None, Word::Label(self.fn_labels[func.0], 0)));
        match dst {
            None => {}
            Some(Dest::Reg(r)) => match self.width(*r) {
                Width::W8 => self.st_a(*r, 0),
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

    /// `flags` is set when the block's comparison left the branch condition in the flags.
    fn term(&mut self, term: &Term, labels: &[Label], next: Option<Label>, flags: Option<Cond>) {
        let label = |b: &ir::BlockId| labels[b.0 as usize];
        match term {
            Term::Jump(b) => {
                if Some(label(b)) != next {
                    self.jump(None, label(b));
                }
            }
            Term::Branch { cond, then, els } => {
                let cc = flags.unwrap_or_else(|| {
                    self.ld_a(*cond, 0);
                    self.op(Op::Arith(Alu::Or, R8::A));
                    Cond::Nz
                });
                if Some(label(then)) == next {
                    self.jump(Some(invert(cc)), label(els));
                } else {
                    self.jump(Some(cc), label(then));
                    if Some(label(els)) != next {
                        self.jump(None, label(els));
                    }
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
                        self.ld_a(*value, 0);
                        for (v, b) in cases {
                            self.op(Op::ArithI(Alu::Cp, *v as u8));
                            self.jump(Some(Cond::Z), label(b));
                        }
                    }
                    Width::W16 => {
                        self.load_hl(*value);
                        for (v, b) in cases {
                            let skip = self.label();
                            self.ops([Op::Ld(R8::A, R8::L), Op::ArithI(Alu::Cp, *v as u8)]);
                            self.jump(Some(Cond::Nz), skip);
                            self.ops([Op::Ld(R8::A, R8::H), Op::ArithI(Alu::Cp, (*v >> 8) as u8)]);
                            self.jump(Some(Cond::Z), label(b));
                            self.at(skip);
                        }
                    }
                }
                if Some(label(default)) != next {
                    self.jump(None, label(default));
                }
            }
            Term::Return(None) => self.op(Op::Ret(None)),
            Term::Return(Some(RetVal::Value(o))) => {
                match self.m.fns[self.cur].ret {
                    Ret::Value(Width::W8) => self.ld_a(*o, 0),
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
            Term::Trap(_) => self.jump(None, self.rt.trap),
        }
    }
}

impl Usage {
    /// A readable summary: totals, then each module, function, and global. `files` names the
    /// module's source files.
    pub fn table(&self, m: &ir::Module, files: &[String]) -> String {
        use std::fmt::Write;
        let code: u32 = self.code.iter().sum();
        let data: u32 = self.data.iter().sum();
        let side_by_side: u32 = self.frames.iter().map(|(w, h)| w + h).sum();
        let mut out = String::new();
        let _ = writeln!(
            out,
            "ROM       {:>5} of {} bytes: {CODE_START} header, {} startup, {} runtime, {code} code, {} shared, {data} data",
            self.rom, self.rom_size, self.startup, self.runtime, self.shared
        );
        if !self.banks.is_empty() {
            let banks: Vec<String> = self
                .banks
                .iter()
                .enumerate()
                .map(|(b, used)| format!("{b}: {used}"))
                .collect();
            let _ = writeln!(
                out,
                "Banks     {} of 16384 bytes each ({} in trampolines)",
                banks.join(", "),
                self.trampolines
            );
        }
        let ram = self.ram_globals + self.ram_frames + self.stack;
        let _ = writeln!(
            out,
            "RAM       {ram:>5} of {} bytes: {} globals, {} frames ({side_by_side} if none overlapped), {} stack",
            WRAM_END - u32::from(WRAM),
            self.ram_globals,
            self.ram_frames,
            self.stack
        );
        let _ = writeln!(
            out,
            "High RAM  {:>5} of {HRAM_FREE} bytes for variables",
            self.hram
        );
        let mut modules: Vec<(u32, u32, u32)> = vec![(0, 0, 0); files.len()];
        for (f, func) in m.fns.iter().enumerate() {
            modules[func.file].0 += self.code[f];
        }
        for (g, global) in m.globals.iter().enumerate() {
            modules[global.file].1 += self.data[g];
            if global.addr.is_none() && !global.readonly {
                modules[global.file].2 += u32::from(global.size);
            }
        }
        let _ = writeln!(
            out,
            "\n{:<24} {:>6} {:>6} {:>8}",
            "Module", "Code", "Data", "Globals"
        );
        for (name, (c, d, r)) in files.iter().zip(&modules) {
            if c + d + r > 0 {
                let _ = writeln!(out, "{name:<24} {c:>6} {d:>6} {r:>8}");
            }
        }
        let mut fns: Vec<usize> = (0..m.fns.len()).filter(|&f| self.code[f] > 0).collect();
        fns.sort_by_key(|&f| (std::cmp::Reverse(self.code[f]), f));
        let banked = !self.fn_banks.is_empty();
        let _ = writeln!(
            out,
            "\n{:<24} {:<20} {:>6} {:>6}{}",
            "Function",
            "Module",
            "Code",
            "Frame",
            if banked { "   Bank" } else { "" }
        );
        for f in fns {
            let (w, h) = self.frames[f];
            let frame = if h > 0 {
                format!("{w}+{h}h")
            } else {
                w.to_string()
            };
            let bank = match banked {
                true => format!(" {:>6}", self.fn_banks[f]),
                false => String::new(),
            };
            let _ = writeln!(
                out,
                "{:<24} {:<20} {:>6} {frame:>6}{bank}",
                m.fns[f].name, files[m.fns[f].file], self.code[f]
            );
        }
        let mut globals: Vec<usize> = (0..m.globals.len())
            .filter(|&g| {
                let global = &m.globals[g];
                let ram = global.addr.is_none() && !global.readonly;
                !global.name.starts_with('.') && (ram || self.data[g] > 0)
            })
            .collect();
        globals.sort_by_key(|&g| (std::cmp::Reverse(m.globals[g].size), g));
        if !globals.is_empty() {
            let _ = writeln!(
                out,
                "\n{:<24} {:<20} {:>6} {:>6}",
                "Global", "Module", "RAM", "ROM"
            );
            for g in globals {
                let global = &m.globals[g];
                let ram = if global.readonly { 0 } else { global.size };
                let _ = writeln!(
                    out,
                    "{:<24} {:<20} {ram:>6} {:>6}",
                    global.name, files[global.file], self.data[g]
                );
            }
        }
        out
    }
}

/// Written last by the test exit, so a reader knows the dump is complete.
pub const DUMP_MARKER: [u8; 4] = *b"SPRK";

/// The machine state a test ROM saves to battery RAM when it exits, in banks 1 to 3, after the
/// program's own save in bank 0.
pub struct Dump {
    /// Cartridge RAM bank 0, which holds the program's save.
    pub save: Vec<u8>,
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
        let b3 = bank(3)?;
        if b3[0x300..0x304] != DUMP_MARKER {
            return None;
        }
        Some(Dump {
            save: bank(0)?.to_vec(),
            wram: bank(1)?.to_vec(),
            vram: bank(2)?.to_vec(),
            high: b3[..0x100].to_vec(),
            oam: b3[0x200..0x2A0].to_vec(),
            result: u16::from_le_bytes([b3[0x100], b3[0x101]]),
            trapped: b3[0x102] == 1,
        })
    }

    /// The byte at a WRAM, VRAM, cartridge RAM (bank 0), OAM, or high address.
    pub fn byte(&self, addr: u16) -> u8 {
        let a = usize::from(addr);
        match addr {
            0x8000..=0x9FFF => self.vram[a - 0x8000],
            0xA000..=0xBFFF => self.save[a - 0xA000],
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
    fn usage_adds_up_and_unused_data_stays_out() {
        let src = "const u8 USED[3] = {1, 2, 3};
            const u8 UNUSED[50] = {};
            u8 counter;
            u8 twice(u8 v) { return v * 2; }
            void main() { counter = twice(USED[counter % 3]); }";
        let (files, _) = load_mem(&[("main.spk", src)]);
        let (program, _) = crate::sema::check(&files);
        let module = crate::build::build(&files, &program);
        for opt in OptLevel::ALL {
            let rom = compile(
                &module,
                &Options {
                    opt,
                    ..Options::default()
                },
            )
            .unwrap();
            let u = &rom.usage;
            let code: u32 = u.code.iter().sum();
            let data: u32 = u.data.iter().sum();
            assert_eq!(
                u.rom,
                CODE_START as u32 + u.startup + u.runtime + code + u.shared + data,
                "{opt:?}"
            );
            let unused = u.data[module.global_named("UNUSED").unwrap().0];
            assert_eq!(unused, if opt == OptLevel::O0 { 50 } else { 0 }, "{opt:?}");
            let table = u.table(&module, &["main.spk".to_string()]);
            assert!(table.contains("main.spk"), "{table}");
            assert!(table.lines().any(|l| l.starts_with("counter ")), "{table}");
        }
    }

    #[test]
    fn oz_shares_repeated_code() {
        let src = "u8 a; u8 b; u16 w;
            void one() { a += b; w += a; b ^= 3; }
            void two() { a += b; w += a; b ^= 5; }
            void three() { a += b; w += a; b ^= 7; }
            void main() { one(); two(); three(); }";
        let (files, _) = load_mem(&[("main.spk", src)]);
        let (program, _) = crate::sema::check(&files);
        let module = crate::build::build(&files, &program);
        let size = |opt| {
            let rom = compile(
                &module,
                &Options {
                    opt,
                    ..Options::default()
                },
            )
            .unwrap();
            (rom.usage.rom, rom.usage.shared)
        };
        let (os, none) = size(OptLevel::Os);
        let (oz, shared) = size(OptLevel::Oz);
        assert_eq!(none, 0);
        assert!(shared > 0 && oz < os, "{oz} {os}");
    }

    #[test]
    fn busy_globals_and_frames_go_to_high_ram() {
        let src = "u8 big[200];
            u16 ticks;
            u8 rarely;
            u8 spin(u8 n) { u8 s = 0; for (u8 i = 0; i < n; i++) { s += big[i] ^ s; } return s; }
            void main() {
                rarely = 1;
                for (u8 k = 0; k < 100; k++) { ticks += spin(k); }
            }";
        let (files, _) = load_mem(&[("main.spk", src)]);
        let (program, _) = crate::sema::check(&files);
        let module = crate::build::build(&files, &program);
        let at = |rom: &Rom, name: &str| rom.globals[module.global_named(name).unwrap().0];
        for opt in OptLevel::ALL {
            let rom = compile(
                &module,
                &Options {
                    opt,
                    ..Options::default()
                },
            )
            .unwrap();
            let high = at(&rom, "ticks") >= 0xFF9C;
            assert_eq!(high, opt.full(), "{opt:?}");
            assert!(at(&rom, "big") < 0xE000, "{opt:?}");
            if opt.full() {
                let report = rom.report.to_string();
                assert!(
                    report.contains(
                        "ticks:
  placed in high RAM (2 bytes)"
                    ),
                    "{report}"
                );
            }
        }
    }

    #[test]
    fn counted_loops_end_in_dec_and_jr_nz() {
        // A global could change in a handler, so the loop reads it each time; a local cannot.
        let src =
            "u8 n = 5; u8 g; void main() { u8 m = n; for (u8 i = 0; i < m; i++) { g += 3; } }";
        let (files, _) = load_mem(&[("main.spk", src)]);
        let (program, _) = crate::sema::check(&files);
        let module = crate::build::build(&files, &program);
        let rom = compile(
            &module,
            &Options {
                opt: OptLevel::O2,
                ..Options::default()
            },
        )
        .unwrap();
        let code = &rom.bytes[CODE_START..];
        // `dec b`, `dec c`, `dec d`, `dec e`, or `dec (hl)`, then `jr nz`.
        let found = code
            .windows(2)
            .any(|w| matches!(w[0], 0x05 | 0x0D | 0x15 | 0x1D | 0x35) && w[1] == 0x20);
        assert!(found);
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
        let big = "const u8 T[12000] = {}; const u8 U[12000] = {}; const u8 V[12000] = {};
                   u8 t(u8 i) { return T[i]; } u8 u(u8 i) { return U[i]; }
                   u8 v(u8 i) { return V[i]; } u8 main() { return t(1) + u(1) + v(1); }";
        let rom = compile_src(big).unwrap();
        assert_eq!(
            (rom.cart.mbc, rom.bytes.len()),
            (Mbc::Mbc1, 0x10000),
            "past 32 KiB: banks"
        );
        assert_eq!(rom.usage.banks.len(), 4);
        let (files, _) = load_mem(&[("main.spk", big)]);
        let (program, _) = crate::sema::check(&files);
        let module = crate::build::build(&files, &program);
        let none = Options {
            mbc: Some(Mbc::None),
            ..Options::default()
        };
        assert_eq!(
            compile(&module, &none).err().unwrap(),
            "the program does not fit in 32 KiB without banks, or asks for banks with `bank(n)`, \
             but a cartridge without a controller holds 32 KiB of ROM"
        );
        let mbc1 = Options {
            mbc: Some(Mbc::Mbc1),
            ..Options::default()
        };
        assert_eq!(compile(&module, &mbc1).unwrap().cart.mbc, Mbc::Mbc1);
        assert_eq!(
            error("const u8 T[33000] = {}; u8 main() { u8 i = 1; return T[i]; }"),
            "`T` is 33000 bytes, more than a bank holds (16 KiB)"
        );
        // Code can only read data in bank 0 and its own bank.
        assert!(
            error(
                "const u8 T[12000] = {}; const u8 U[12000] = {}; const u8 V[12000] = {};
                 u8 main() { u8 i = 1; return T[i] + U[i] + V[i]; }"
            )
            .starts_with("bank 0 needs ")
        );
        assert_eq!(
            error("sram u8 s[10]; u8 r[4] at(0xA010); void main() { r[0] = 1; save(); }"),
            "`r` at 0xA010 overlaps the save in cartridge RAM, at 0xA000-0xA011 and \
             0xB000-0xB011"
        );
        assert!(compile_src("sram u8 s[10]; u8 r[4] at(0xA012); void main() { save(); }").is_ok());
        // The save routines follow the runtime routines a handler may call.
        assert!(
            compile_src(
                "sram u8 s; i8 g; interrupt(vblank) void v() { g = g / 3 + (g >> s); }
                 void main() { s = (u8)g; save(); }"
            )
            .is_ok()
        );
    }

    /// rgbfix rewrites the logo and both checksums; a valid header comes back unchanged.
    #[test]
    fn header_matches_rgbfix() {
        for test_dump in [false, true] {
            let (files, _) = load_mem(&[("main.spk", "u8 g = 1; void main() { g++; }")]);
            let (program, _) = crate::sema::check(&files);
            let module = crate::build::build(&files, &program);
            let rom = compile(
                &module,
                &Options {
                    test_dump,
                    ..Default::default()
                },
            )
            .unwrap();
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
