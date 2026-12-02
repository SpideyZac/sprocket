//! Mid-level IR: per-function control-flow graphs of three-address instructions over 8- and
//! 16-bit virtual registers. Virtual registers are not SSA; a local may be assigned many times.

use std::fmt;

pub use crate::ast::{FnHints, Goal, Heat, Inline, Interrupt};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Width {
    W8,
    W16,
}

impl Width {
    pub fn bytes(self) -> u16 {
        match self {
            Width::W8 => 1,
            Width::W16 => 2,
        }
    }

    pub fn bits(self) -> u32 {
        u32::from(self.bytes()) * 8
    }

    pub fn mask(self) -> u16 {
        match self {
            Width::W8 => 0xFF,
            Width::W16 => 0xFFFF,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct VReg(pub u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct BlockId(pub u32);

/// A memory slot in a function's static frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SlotId(pub u32);

/// The first `Program::globals.len()` globals are sema's, in order; the rest are read-only
/// constant data the builder added.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct GlobalId(pub usize);

/// Same numbering as sema's functions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FnId(pub usize);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operand {
    Reg(VReg),
    /// Its width comes from where it is used.
    Imm(u16),
}

impl Operand {
    pub fn reg(self) -> Option<VReg> {
        match self {
            Operand::Reg(r) => Some(r),
            Operand::Imm(_) => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Base {
    Global(GlobalId),
    Slot(SlotId),
    /// A 16-bit register holding an address.
    Reg(VReg),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Addr {
    pub base: Base,
    pub offset: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnOp {
    Neg,
    Not,
}

/// Results wrap to the destination width. Division by zero gives all ones for the quotient
/// and the dividend for the remainder; signed division truncates toward zero.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    DivU,
    DivS,
    RemU,
    RemS,
    And,
    Or,
    Xor,
    /// Shift amounts are unsigned and may have either width (an immediate is taken whole); at or
    /// past the width the result is 0, or all sign bits for `ShrS`.
    Shl,
    ShrU,
    ShrS,
    /// Signed fixed-point multiply with this many fraction bits: `(a * b) >> frac`, rounding down.
    FixMul(u8),
    /// Signed fixed-point divide: `(a << frac) / b`, truncating toward zero.
    FixDiv(u8),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CmpOp {
    Eq,
    Ne,
    LtU,
    LtS,
    LeU,
    LeS,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Conv {
    /// 8 to 16 bits.
    Zext,
    Sext,
    /// 16 to 8 bits.
    Trunc,
}

/// A byte offset in a source file, for debug information.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SrcPos {
    pub file: u32,
    pub at: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Arg {
    Value(Operand),
    /// An aggregate passed by value: the callee gets a copy of the bytes here.
    Mem(Addr),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Dest {
    Reg(VReg),
    Mem(Addr),
}

/// Accesses marked `volatile` touch hardware: each one happens exactly once, in order.
/// Multi-byte volatile accesses go one byte at a time from the lowest address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Inst {
    Copy {
        dst: VReg,
        src: Operand,
    },
    Unary {
        op: UnOp,
        dst: VReg,
        src: Operand,
    },
    Binary {
        op: BinOp,
        dst: VReg,
        a: Operand,
        b: Operand,
    },
    /// `dst` is 8 bits and gets 0 or 1.
    Cmp {
        op: CmpOp,
        width: Width,
        dst: VReg,
        a: Operand,
        b: Operand,
    },
    Conv {
        op: Conv,
        dst: VReg,
        src: Operand,
    },
    AddrOf {
        dst: VReg,
        addr: Addr,
    },
    Load {
        dst: VReg,
        addr: Addr,
        volatile: bool,
    },
    Store {
        width: Width,
        addr: Addr,
        src: Operand,
        volatile: bool,
    },
    /// `dst` and `src` are either the same bytes or do not overlap.
    MemCopy {
        dst: Addr,
        src: Addr,
        len: u16,
        volatile: bool,
    },
    MemSet {
        dst: Addr,
        byte: u8,
        len: u16,
        volatile: bool,
    },
    Call {
        func: FnId,
        args: Vec<Arg>,
        dst: Option<Dest>,
    },
    /// Sleeps until an interrupt is requested; then runs its handler if interrupts are on.
    Halt,
    /// Turns interrupts on or off.
    SetIme(bool),
    /// Copies 160 bytes from the start of a global to OAM.
    OamDma(GlobalId),
    /// Writes the `sram` globals to the save in cartridge RAM.
    Save,
    /// A statement starts here, at this place in the source. Only for debug information: it does
    /// nothing, and passes look through it.
    Pos(SrcPos),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trap {
    /// An array index out of bounds.
    Bounds,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RetVal {
    Value(Operand),
    /// An aggregate returned by value, copied out of here.
    Mem(Addr),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Term {
    Jump(BlockId),
    /// Branches on an 8-bit condition being nonzero.
    Branch {
        cond: Operand,
        then: BlockId,
        els: BlockId,
    },
    Switch {
        width: Width,
        value: Operand,
        cases: Vec<(u16, BlockId)>,
        default: BlockId,
    },
    Return(Option<RetVal>),
    Trap(Trap),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Block {
    pub insts: Vec<Inst>,
    pub term: Term,
}

impl Block {
    /// Whether it does nothing before its terminator (source positions aside).
    pub fn is_empty(&self) -> bool {
        self.insts.iter().all(|i| matches!(i, Inst::Pos(_)))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Param {
    Reg(VReg),
    /// A scalar parameter kept in memory, because its address is taken.
    Scalar(SlotId, Width),
    /// An aggregate; its slot's size is the aggregate's.
    Mem(SlotId),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ret {
    Void,
    Value(Width),
    /// An aggregate of this many bytes.
    Mem(u16),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Function {
    pub name: String,
    pub params: Vec<Param>,
    pub ret: Ret,
    pub vregs: Vec<Width>,
    /// Sizes in bytes. The frame is static: no recursion, so each slot has one fixed address.
    pub slots: Vec<u16>,
    /// The entry block is the first.
    pub blocks: Vec<Block>,
    /// The interrupt this function handles. Handlers run with interrupts off.
    pub interrupt: Option<Interrupt>,
    pub hints: FnHints,
    /// The source file it comes from.
    pub file: usize,
    /// Its `cycles` and `bytes` budgets, checked against the compiled code.
    pub budget: crate::ast::Budget,
    /// The ROM bank `bank(n)` asks for.
    pub bank: Option<u16>,
    /// Where its source variables live, for the debugger. Only kept unoptimized: the optimizer
    /// clears it.
    pub vars: Vec<Var>,
}

/// A parameter or local of the source function: its index in sema's locals, its home, and
/// the source range where it is in scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Var {
    pub local: usize,
    pub home: VarHome,
    pub scope: std::ops::Range<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VarHome {
    Reg(VReg),
    Slot(SlotId),
}

/// Renumbering for copying code between functions: registers, slots, and blocks.
pub struct Renumber<'a> {
    pub reg: &'a dyn Fn(VReg) -> VReg,
    pub slot: &'a dyn Fn(SlotId) -> SlotId,
    pub block: &'a dyn Fn(BlockId) -> BlockId,
}

impl Renumber<'_> {
    fn operand(&self, o: &mut Operand) {
        if let Operand::Reg(r) = o {
            *r = (self.reg)(*r);
        }
    }

    fn addr(&self, a: &mut Addr) {
        match &mut a.base {
            Base::Reg(r) => *r = (self.reg)(*r),
            Base::Slot(s) => *s = (self.slot)(*s),
            Base::Global(_) => {}
        }
    }

    pub fn inst(&self, inst: &mut Inst) {
        match inst {
            Inst::Copy { dst, src }
            | Inst::Unary { dst, src, .. }
            | Inst::Conv { dst, src, .. } => {
                *dst = (self.reg)(*dst);
                self.operand(src);
            }
            Inst::Binary { dst, a, b, .. } | Inst::Cmp { dst, a, b, .. } => {
                *dst = (self.reg)(*dst);
                self.operand(a);
                self.operand(b);
            }
            Inst::AddrOf { dst, addr } | Inst::Load { dst, addr, .. } => {
                *dst = (self.reg)(*dst);
                self.addr(addr);
            }
            Inst::Store { addr, src, .. } => {
                self.addr(addr);
                self.operand(src);
            }
            Inst::MemCopy { dst, src, .. } => {
                self.addr(dst);
                self.addr(src);
            }
            Inst::MemSet { dst, .. } => self.addr(dst),
            Inst::Call { args, dst, .. } => {
                for a in args {
                    match a {
                        Arg::Value(o) => self.operand(o),
                        Arg::Mem(a) => self.addr(a),
                    }
                }
                match dst {
                    Some(Dest::Reg(r)) => *r = (self.reg)(*r),
                    Some(Dest::Mem(a)) => self.addr(a),
                    None => {}
                }
            }
            Inst::Halt | Inst::SetIme(_) | Inst::OamDma(_) | Inst::Save | Inst::Pos(_) => {}
        }
    }

    pub fn term(&self, term: &mut Term) {
        for b in term.succs_mut() {
            *b = (self.block)(*b);
        }
        match term {
            Term::Branch { cond: o, .. }
            | Term::Switch { value: o, .. }
            | Term::Return(Some(RetVal::Value(o))) => self.operand(o),
            Term::Return(Some(RetVal::Mem(a))) => self.addr(a),
            Term::Jump(_) | Term::Return(None) | Term::Trap(_) => {}
        }
    }
}

impl Addr {
    pub fn reg(&self) -> Option<VReg> {
        match self.base {
            Base::Reg(r) => Some(r),
            _ => None,
        }
    }
}

fn operand_reg(o: &Operand) -> Option<VReg> {
    match o {
        Operand::Reg(r) => Some(*r),
        Operand::Imm(_) => None,
    }
}

impl Inst {
    /// The register this instruction writes.
    pub fn def(&self) -> Option<VReg> {
        match self {
            Inst::Copy { dst, .. }
            | Inst::Unary { dst, .. }
            | Inst::Binary { dst, .. }
            | Inst::Cmp { dst, .. }
            | Inst::Conv { dst, .. }
            | Inst::AddrOf { dst, .. }
            | Inst::Load { dst, .. } => Some(*dst),
            Inst::Call {
                dst: Some(Dest::Reg(r)),
                ..
            } => Some(*r),
            _ => None,
        }
    }

    /// The registers this instruction reads, including address bases.
    pub fn uses(&self) -> Vec<VReg> {
        let mut out = Vec::new();
        let addr = |a: &Addr, out: &mut Vec<VReg>| out.extend(a.reg());
        match self {
            Inst::Copy { src, .. } | Inst::Unary { src, .. } | Inst::Conv { src, .. } => {
                out.extend(operand_reg(src));
            }
            Inst::Binary { a, b, .. } | Inst::Cmp { a, b, .. } => {
                out.extend(operand_reg(a));
                out.extend(operand_reg(b));
            }
            Inst::AddrOf { addr: a, .. } | Inst::Load { addr: a, .. } => addr(a, &mut out),
            Inst::Store { addr: a, src, .. } => {
                addr(a, &mut out);
                out.extend(operand_reg(src));
            }
            Inst::MemCopy { dst, src, .. } => {
                addr(dst, &mut out);
                addr(src, &mut out);
            }
            Inst::MemSet { dst, .. } => addr(dst, &mut out),
            Inst::Halt | Inst::SetIme(_) | Inst::OamDma(_) | Inst::Save | Inst::Pos(_) => {}
            Inst::Call { args, dst, .. } => {
                for arg in args {
                    match arg {
                        Arg::Value(o) => out.extend(operand_reg(o)),
                        Arg::Mem(a) => addr(a, &mut out),
                    }
                }
                if let Some(Dest::Mem(a)) = dst {
                    addr(a, &mut out);
                }
            }
        }
        out
    }

    /// Every value operand (not address bases).
    pub fn operands_mut(&mut self) -> Vec<&mut Operand> {
        match self {
            Inst::Copy { src, .. } | Inst::Unary { src, .. } | Inst::Conv { src, .. } => {
                vec![src]
            }
            Inst::Binary { a, b, .. } | Inst::Cmp { a, b, .. } => vec![a, b],
            Inst::Store { src, .. } => vec![src],
            Inst::Call { args, .. } => args
                .iter_mut()
                .filter_map(|a| match a {
                    Arg::Value(o) => Some(o),
                    Arg::Mem(_) => None,
                })
                .collect(),
            Inst::AddrOf { .. }
            | Inst::Load { .. }
            | Inst::MemCopy { .. }
            | Inst::MemSet { .. }
            | Inst::Halt
            | Inst::SetIme(_)
            | Inst::OamDma(_)
            | Inst::Save
            | Inst::Pos(_) => Vec::new(),
        }
    }

    /// Every address the instruction uses.
    pub fn addrs_mut(&mut self) -> Vec<&mut Addr> {
        match self {
            Inst::AddrOf { addr, .. } | Inst::Load { addr, .. } | Inst::Store { addr, .. } => {
                vec![addr]
            }
            Inst::MemCopy { dst, src, .. } => vec![dst, src],
            Inst::MemSet { dst, .. } => vec![dst],
            Inst::Call { args, dst, .. } => {
                let mut out: Vec<&mut Addr> = args
                    .iter_mut()
                    .filter_map(|a| match a {
                        Arg::Mem(a) => Some(a),
                        Arg::Value(_) => None,
                    })
                    .collect();
                if let Some(Dest::Mem(a)) = dst {
                    out.push(a);
                }
                out
            }
            _ => Vec::new(),
        }
    }

    /// Whether removing this instruction could change anything besides its register result.
    pub fn has_effect(&self) -> bool {
        match self {
            Inst::Load { volatile, .. } => *volatile,
            Inst::Store { .. }
            | Inst::MemCopy { .. }
            | Inst::MemSet { .. }
            | Inst::Call { .. }
            | Inst::Halt
            | Inst::SetIme(_)
            | Inst::OamDma(_)
            | Inst::Save => true,
            _ => false,
        }
    }
}

impl Term {
    pub fn succs(&self) -> Vec<BlockId> {
        match self {
            Term::Jump(b) => vec![*b],
            Term::Branch { then, els, .. } => vec![*then, *els],
            Term::Switch { cases, default, .. } => {
                cases.iter().map(|(_, b)| *b).chain([*default]).collect()
            }
            Term::Return(_) | Term::Trap(_) => Vec::new(),
        }
    }

    pub fn succs_mut(&mut self) -> Vec<&mut BlockId> {
        match self {
            Term::Jump(b) => vec![b],
            Term::Branch { then, els, .. } => vec![then, els],
            Term::Switch { cases, default, .. } => {
                cases.iter_mut().map(|(_, b)| b).chain([default]).collect()
            }
            Term::Return(_) | Term::Trap(_) => Vec::new(),
        }
    }

    /// The registers this terminator reads, including address bases.
    pub fn uses(&self) -> Vec<VReg> {
        match self {
            Term::Branch { cond: o, .. }
            | Term::Switch { value: o, .. }
            | Term::Return(Some(RetVal::Value(o))) => operand_reg(o).into_iter().collect(),
            Term::Return(Some(RetVal::Mem(a))) => a.reg().into_iter().collect(),
            _ => Vec::new(),
        }
    }

    pub fn operand_mut(&mut self) -> Option<&mut Operand> {
        match self {
            Term::Branch { cond: o, .. }
            | Term::Switch { value: o, .. }
            | Term::Return(Some(RetVal::Value(o))) => Some(o),
            _ => None,
        }
    }
}

/// A set of virtual registers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegSet(Vec<u64>);

impl RegSet {
    pub fn new(n: usize) -> RegSet {
        RegSet(vec![0; n.div_ceil(64)])
    }

    pub fn contains(&self, r: VReg) -> bool {
        self.0[r.0 as usize / 64] >> (r.0 % 64) & 1 != 0
    }

    pub fn insert(&mut self, r: VReg) {
        self.0[r.0 as usize / 64] |= 1 << (r.0 % 64);
    }

    pub fn remove(&mut self, r: VReg) {
        self.0[r.0 as usize / 64] &= !(1 << (r.0 % 64));
    }

    /// Adds every member of `other`; returns whether anything was new.
    pub fn union(&mut self, other: &RegSet) -> bool {
        let mut changed = false;
        for (a, b) in self.0.iter_mut().zip(&other.0) {
            changed |= *b & !*a != 0;
            *a |= b;
        }
        changed
    }

    pub fn iter(&self) -> impl Iterator<Item = VReg> + '_ {
        self.0.iter().enumerate().flat_map(|(i, &word)| {
            (0..64)
                .filter(move |b| word >> b & 1 != 0)
                .map(move |b| VReg((i * 64 + b) as u32))
        })
    }
}

impl Function {
    /// For each block, the blocks that jump to it.
    pub fn preds(&self) -> Vec<Vec<usize>> {
        let mut preds = vec![Vec::new(); self.blocks.len()];
        for (i, b) in self.blocks.iter().enumerate() {
            for s in b.term.succs() {
                if !preds[s.0 as usize].contains(&i) {
                    preds[s.0 as usize].push(i);
                }
            }
        }
        preds
    }

    /// For each block, the registers live on exit: read later before being written.
    pub fn live_out(&self) -> Vec<RegSet> {
        let n = self.vregs.len();
        let mut live_in = vec![RegSet::new(n); self.blocks.len()];
        let mut live_out = vec![RegSet::new(n); self.blocks.len()];
        let mut changed = true;
        while changed {
            changed = false;
            for (i, b) in self.blocks.iter().enumerate().rev() {
                let mut out = RegSet::new(n);
                for s in b.term.succs() {
                    out.union(&live_in[s.0 as usize]);
                }
                let mut live = out.clone();
                step_back_term(&b.term, &mut live);
                for inst in b.insts.iter().rev() {
                    step_back(inst, &mut live);
                }
                live_out[i] = out;
                changed |= live_in[i].union(&live);
            }
        }
        live_out
    }

    /// The registers live on entry to the function.
    pub fn live_in_entry(&self) -> RegSet {
        let mut live = self.live_out().swap_remove(0);
        let entry = &self.blocks[0];
        step_back_term(&entry.term, &mut live);
        for inst in entry.insts.iter().rev() {
            step_back(inst, &mut live);
        }
        live
    }
}

/// Turns the registers live after `term` into those live before it.
pub fn step_back_term(term: &Term, live: &mut RegSet) {
    for r in term.uses() {
        live.insert(r);
    }
}

/// Turns the registers live after `inst` into those live before it.
pub fn step_back(inst: &Inst, live: &mut RegSet) {
    if let Some(d) = inst.def() {
        live.remove(d);
    }
    for r in inst.uses() {
        live.insert(r);
    }
}

/// Initial bytes, plus addresses to patch in once globals are placed.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub struct Data {
    pub bytes: Vec<u8>,
    /// Byte offset of a little-endian 16-bit address, and the global and offset it points at.
    pub relocs: Vec<(u16, GlobalId, u16)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Global {
    pub name: String,
    pub size: u16,
    /// `None` for globals placed at a hardware address.
    pub init: Option<Data>,
    /// The hardware address from `at`. Accesses to these globals are volatile.
    pub addr: Option<u16>,
    pub readonly: bool,
    /// `oam_dma` copies from it, so it starts at a multiple of 256.
    pub dma_source: bool,
    /// `fast_ram`: it lives in high RAM.
    pub fast: bool,
    /// `sram`: it lives in work RAM, starts from the save if there is one, and `save` writes it.
    pub sram: bool,
    /// The ROM bank `bank(n)` asks for, for read-only data.
    pub bank: Option<u16>,
    /// The source file it comes from.
    pub file: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Module {
    pub globals: Vec<Global>,
    pub fns: Vec<Function>,
}

impl Module {
    pub fn fn_named(&self, name: &str) -> Option<FnId> {
        self.fns.iter().position(|f| f.name == name).map(FnId)
    }

    /// The program with `f` as its entry point in place of `main`, to run a test.
    pub fn with_entry(&self, f: FnId) -> Module {
        let mut m = self.clone();
        if let Some(main) = m.fn_named("main") {
            m.fns[main.0].name = "main (replaced by a test)".into();
        }
        m.fns[f.0].name = "main".into();
        m
    }

    pub fn global_named(&self, name: &str) -> Option<GlobalId> {
        self.globals
            .iter()
            .position(|g| g.name == name)
            .map(GlobalId)
    }

    /// For each function, the functions that call it.
    pub fn callers(&self) -> Vec<Vec<usize>> {
        let mut callers = vec![Vec::new(); self.fns.len()];
        for (i, f) in self.fns.iter().enumerate() {
            for block in &f.blocks {
                for inst in &block.insts {
                    if let Inst::Call { func, .. } = inst
                        && !callers[func.0].contains(&i)
                    {
                        callers[func.0].push(i);
                    }
                }
            }
        }
        callers
    }

    /// Each function's frame offset, given each frame's size. Two frames overlap unless a call
    /// path joins their functions, so they can never be active at once. Calls must not recurse.
    pub fn frame_offsets(&self, size: impl Fn(usize) -> u32) -> Vec<u32> {
        let n = self.fns.len();
        let callers = self.callers();
        let mut offsets: Vec<Option<u32>> = vec![None; n];
        for root in 0..n {
            let mut stack = vec![root];
            while let Some(&f) = stack.last() {
                assert!(stack.len() <= n, "calls must not recurse");
                if offsets[f].is_some() {
                    stack.pop();
                    continue;
                }
                match callers[f].iter().find(|&&c| offsets[c].is_none()) {
                    Some(&c) => stack.push(c),
                    None => {
                        let base = callers[f]
                            .iter()
                            .map(|&c| offsets[c].expect("placed above") + size(c))
                            .max()
                            .unwrap_or(0);
                        offsets[f] = Some(base);
                        stack.pop();
                    }
                }
            }
        }
        let mut offsets: Vec<u32> = offsets
            .into_iter()
            .map(|o| o.expect("every function placed"))
            .collect();
        // A handler can interrupt any other code, so what handlers run goes above everything
        // else. Handlers never interrupt each other, so their frames may share bytes.
        let mut in_handler = vec![false; n];
        for (f, func) in self.fns.iter().enumerate() {
            if func.interrupt.is_some() {
                for (g, r) in self.reach(f).into_iter().enumerate() {
                    in_handler[g] |= r;
                }
            }
        }
        let base = (0..n)
            .filter(|&f| !in_handler[f])
            .map(|f| offsets[f] + size(f))
            .max()
            .unwrap_or(0);
        for f in (0..n).filter(|&f| in_handler[f]) {
            offsets[f] += base;
        }
        offsets
    }

    /// Which functions run when `f` is called, `f` included.
    pub fn reach(&self, f: usize) -> Vec<bool> {
        let mut seen = vec![false; self.fns.len()];
        seen[f] = true;
        let mut work = vec![f];
        while let Some(g) = work.pop() {
            for inst in self.fns[g].blocks.iter().flat_map(|b| &b.insts) {
                if let Inst::Call { func, .. } = inst
                    && !seen[func.0]
                {
                    seen[func.0] = true;
                    work.push(func.0);
                }
            }
        }
        seen
    }

    /// The longest chain of calls starting at `f`, counting `f`.
    pub fn call_depth(&self, f: usize) -> u32 {
        let mut depth: Vec<Option<u32>> = vec![None; self.fns.len()];
        let mut stack = vec![f];
        while let Some(&g) = stack.last() {
            assert!(stack.len() <= self.fns.len(), "calls must not recurse");
            let callees: Vec<usize> = self.fns[g]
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
                    depth[g] = Some(
                        1 + callees
                            .iter()
                            .map(|&c| depth[c].expect("done"))
                            .max()
                            .unwrap_or(0),
                    );
                    stack.pop();
                }
            }
        }
        depth[f].expect("computed above")
    }

    /// Checks that every operand has the width its instruction needs and every target exists.
    pub fn verify(&self) -> Result<(), String> {
        for f in &self.fns {
            Verifier { m: self, f }
                .run()
                .map_err(|e| format!("in `{}`: {e}", f.name))?;
        }
        Ok(())
    }
}

struct Verifier<'a> {
    m: &'a Module,
    f: &'a Function,
}

impl Verifier<'_> {
    fn reg(&self, r: VReg) -> Result<Width, String> {
        self.f
            .vregs
            .get(r.0 as usize)
            .copied()
            .ok_or_else(|| format!("no register v{}", r.0))
    }

    fn want(&self, r: VReg, w: Width) -> Result<(), String> {
        let got = self.reg(r)?;
        if got == w {
            Ok(())
        } else {
            Err(format!("v{} is {got:?}, expected {w:?}", r.0))
        }
    }

    fn op(&self, o: Operand, w: Width) -> Result<(), String> {
        match o {
            Operand::Reg(r) => self.want(r, w),
            Operand::Imm(v) if v & !w.mask() == 0 => Ok(()),
            Operand::Imm(v) => Err(format!("{v} does not fit {w:?}")),
        }
    }

    fn addr(&self, a: &Addr) -> Result<(), String> {
        match a.base {
            Base::Global(g) if g.0 < self.m.globals.len() => Ok(()),
            Base::Global(g) => Err(format!("no global {}", g.0)),
            Base::Slot(s) if (s.0 as usize) < self.f.slots.len() => Ok(()),
            Base::Slot(s) => Err(format!("no slot {}", s.0)),
            Base::Reg(r) => self.want(r, Width::W16),
        }
    }

    fn block(&self, b: BlockId) -> Result<(), String> {
        if (b.0 as usize) < self.f.blocks.len() {
            Ok(())
        } else {
            Err(format!("no block b{}", b.0))
        }
    }

    fn run(&self) -> Result<(), String> {
        for p in &self.f.params {
            match *p {
                Param::Reg(r) => {
                    self.reg(r)?;
                }
                Param::Scalar(s, _) | Param::Mem(s) => {
                    self.addr(&Addr {
                        base: Base::Slot(s),
                        offset: 0,
                    })?;
                }
            }
        }
        for block in &self.f.blocks {
            for inst in &block.insts {
                self.inst(inst)?;
            }
            self.term(&block.term)?;
        }
        let params: Vec<VReg> = self
            .f
            .params
            .iter()
            .filter_map(|p| match p {
                Param::Reg(r) => Some(*r),
                _ => None,
            })
            .collect();
        if let Some(r) = self.f.live_in_entry().iter().find(|r| !params.contains(r)) {
            return Err(format!("v{} may be read before it is written", r.0));
        }
        Ok(())
    }

    fn inst(&self, inst: &Inst) -> Result<(), String> {
        match inst {
            Inst::Pos(_) => Ok(()),
            Inst::Copy { dst, src } | Inst::Unary { dst, src, .. } => {
                self.op(*src, self.reg(*dst)?)
            }
            Inst::Binary { op, dst, a, b } => {
                let w = self.reg(*dst)?;
                self.op(*a, w)?;
                match (op, b) {
                    (BinOp::Shl | BinOp::ShrU | BinOp::ShrS, Operand::Reg(r)) => {
                        self.reg(*r).map(|_| ())
                    }
                    (BinOp::Shl | BinOp::ShrU | BinOp::ShrS, Operand::Imm(_)) => Ok(()),
                    _ => self.op(*b, w),
                }
            }
            Inst::Cmp {
                width, dst, a, b, ..
            } => {
                self.want(*dst, Width::W8)?;
                self.op(*a, *width)?;
                self.op(*b, *width)
            }
            Inst::Conv { op, dst, src } => {
                let (from, to) = match op {
                    Conv::Zext | Conv::Sext => (Width::W8, Width::W16),
                    Conv::Trunc => (Width::W16, Width::W8),
                };
                self.want(*dst, to)?;
                self.op(*src, from)
            }
            Inst::AddrOf { dst, addr } => {
                self.want(*dst, Width::W16)?;
                self.addr(addr)
            }
            Inst::Load { dst, addr, .. } => {
                self.reg(*dst)?;
                self.addr(addr)
            }
            Inst::Store {
                width, addr, src, ..
            } => {
                self.op(*src, *width)?;
                self.addr(addr)
            }
            Inst::MemCopy { dst, src, .. } => {
                self.addr(dst)?;
                self.addr(src)
            }
            Inst::MemSet { dst, .. } => self.addr(dst),
            Inst::Halt | Inst::SetIme(_) => Ok(()),
            Inst::Save if self.m.globals.iter().any(|g| g.sram) => Ok(()),
            Inst::Save => Err("save without `sram` globals".into()),
            Inst::OamDma(g) => match self.m.globals.get(g.0) {
                Some(global) if global.dma_source => Ok(()),
                _ => Err(format!("oam_dma from g{}, which is not a DMA source", g.0)),
            },
            Inst::Call { func, args, dst } => {
                let callee = self
                    .m
                    .fns
                    .get(func.0)
                    .ok_or_else(|| format!("no function {}", func.0))?;
                if args.len() != callee.params.len() {
                    return Err(format!("wrong argument count for `{}`", callee.name));
                }
                for (arg, param) in args.iter().zip(&callee.params) {
                    match (arg, param) {
                        (Arg::Value(o), Param::Reg(r)) => {
                            self.op(*o, callee.vregs[r.0 as usize])?
                        }
                        (Arg::Value(o), Param::Scalar(_, w)) => self.op(*o, *w)?,
                        (Arg::Mem(a), Param::Mem(_)) => self.addr(a)?,
                        _ => return Err(format!("argument kind mismatch for `{}`", callee.name)),
                    }
                }
                match (dst, callee.ret) {
                    (None, _) => Ok(()),
                    (Some(Dest::Reg(r)), Ret::Value(w)) => self.want(*r, w),
                    (Some(Dest::Mem(a)), Ret::Mem(_)) => self.addr(a),
                    _ => Err(format!("result kind mismatch for `{}`", callee.name)),
                }
            }
        }
    }

    fn term(&self, term: &Term) -> Result<(), String> {
        match term {
            Term::Jump(b) => self.block(*b),
            Term::Branch { cond, then, els } => {
                self.op(*cond, Width::W8)?;
                self.block(*then)?;
                self.block(*els)
            }
            Term::Switch {
                width,
                value,
                cases,
                default,
            } => {
                self.op(*value, *width)?;
                for (v, b) in cases {
                    self.op(Operand::Imm(*v), *width)?;
                    self.block(*b)?;
                }
                self.block(*default)
            }
            Term::Return(v) => match (v, self.f.ret) {
                (None, Ret::Void) => Ok(()),
                (Some(RetVal::Value(o)), Ret::Value(w)) => self.op(*o, w),
                (Some(RetVal::Mem(a)), Ret::Mem(_)) => self.addr(a),
                _ => Err("return does not match the function's result".into()),
            },
            Term::Trap(_) => Ok(()),
        }
    }
}

impl fmt::Display for Width {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{}", self.bits())
    }
}

impl fmt::Display for Operand {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Operand::Reg(r) => write!(f, "v{}", r.0),
            Operand::Imm(v) => write!(f, "{v}"),
        }
    }
}

impl fmt::Display for Addr {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self.base {
            Base::Global(g) => write!(f, "[g{}", g.0)?,
            Base::Slot(s) => write!(f, "[s{}", s.0)?,
            Base::Reg(r) => write!(f, "[v{}", r.0)?,
        }
        if self.offset != 0 {
            write!(f, "+{}", self.offset)?;
        }
        write!(f, "]")
    }
}

fn vol(volatile: bool) -> &'static str {
    if volatile { " volatile" } else { "" }
}

impl fmt::Display for Inst {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Inst::Copy { dst, src } => write!(f, "v{} = {src}", dst.0),
            Inst::Unary { op, dst, src } => write!(f, "v{} = {op:?} {src}", dst.0),
            Inst::Binary { op, dst, a, b } => write!(f, "v{} = {op:?} {a}, {b}", dst.0),
            Inst::Cmp {
                op,
                width,
                dst,
                a,
                b,
            } => write!(f, "v{} = {op:?}.{width} {a}, {b}", dst.0),
            Inst::Conv { op, dst, src } => write!(f, "v{} = {op:?} {src}", dst.0),
            Inst::AddrOf { dst, addr } => write!(f, "v{} = &{addr}", dst.0),
            Inst::Load {
                dst,
                addr,
                volatile,
            } => {
                write!(f, "v{} = load{} {addr}", dst.0, vol(*volatile))
            }
            Inst::Store {
                width,
                addr,
                src,
                volatile,
            } => write!(f, "store.{width}{} {addr}, {src}", vol(*volatile)),
            Inst::MemCopy {
                dst,
                src,
                len,
                volatile,
            } => write!(f, "copy{} {dst}, {src}, {len}", vol(*volatile)),
            Inst::MemSet {
                dst,
                byte,
                len,
                volatile,
            } => write!(f, "fill{} {dst}, {byte}, {len}", vol(*volatile)),
            Inst::Call { func, args, dst } => {
                match dst {
                    Some(Dest::Reg(r)) => write!(f, "v{} = ", r.0)?,
                    Some(Dest::Mem(a)) => write!(f, "{a} = ")?,
                    None => {}
                }
                write!(f, "call f{}(", func.0)?;
                for (i, arg) in args.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    match arg {
                        Arg::Value(o) => write!(f, "{o}")?,
                        Arg::Mem(a) => write!(f, "{a}")?,
                    }
                }
                write!(f, ")")
            }
            Inst::Halt => write!(f, "halt"),
            Inst::Save => write!(f, "save"),
            Inst::SetIme(on) => write!(f, "{}", if *on { "ei" } else { "di" }),
            Inst::OamDma(g) => write!(f, "oam_dma g{}", g.0),
            Inst::Pos(p) => write!(f, "pos {}:{}", p.file, p.at),
        }
    }
}

impl fmt::Display for Term {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Term::Jump(b) => write!(f, "jump b{}", b.0),
            Term::Branch { cond, then, els } => write!(f, "branch {cond}, b{}, b{}", then.0, els.0),
            Term::Switch {
                width,
                value,
                cases,
                default,
            } => {
                write!(f, "switch.{width} {value}")?;
                for (v, b) in cases {
                    write!(f, ", {v}: b{}", b.0)?;
                }
                write!(f, ", default: b{}", default.0)
            }
            Term::Return(None) => write!(f, "return"),
            Term::Return(Some(RetVal::Value(o))) => write!(f, "return {o}"),
            Term::Return(Some(RetVal::Mem(a))) => write!(f, "return {a}"),
            Term::Trap(t) => write!(f, "trap {t:?}"),
        }
    }
}

impl fmt::Display for Function {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        if let Some(i) = self.interrupt {
            write!(f, "interrupt({}) ", i.name())?;
        }
        write!(f, "fn {}(", self.name)?;
        for (i, p) in self.params.iter().enumerate() {
            if i > 0 {
                write!(f, ", ")?;
            }
            match p {
                Param::Reg(r) => write!(f, "v{}", r.0)?,
                Param::Scalar(s, w) => write!(f, "[s{}].{w}", s.0)?,
                Param::Mem(s) => write!(f, "[s{}]", s.0)?,
            }
        }
        write!(f, ")")?;
        match self.ret {
            Ret::Void => {}
            Ret::Value(w) => write!(f, " -> {w}")?,
            Ret::Mem(n) => write!(f, " -> [{n}]")?,
        }
        writeln!(f, " {{")?;
        for (i, w) in self.vregs.iter().enumerate() {
            write!(f, "{}v{i}:{w}", if i == 0 { "  regs " } else { " " })?;
        }
        if !self.vregs.is_empty() {
            writeln!(f)?;
        }
        for (i, block) in self.blocks.iter().enumerate() {
            writeln!(f, "b{i}:")?;
            for inst in &block.insts {
                writeln!(f, "  {inst}")?;
            }
            writeln!(f, "  {}", block.term)?;
        }
        writeln!(f, "}}")
    }
}

impl fmt::Display for Module {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        for (i, g) in self.globals.iter().enumerate() {
            write!(f, "g{i} {}: {} bytes", g.name, g.size)?;
            if let Some(addr) = g.addr {
                write!(f, " at {addr:#06X}")?;
            }
            if g.readonly {
                write!(f, " readonly")?;
            }
            writeln!(f)?;
        }
        for func in &self.fns {
            write!(f, "{func}")?;
        }
        Ok(())
    }
}
