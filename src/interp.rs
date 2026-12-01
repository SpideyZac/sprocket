//! Reference interpreter for the IR. Compiled ROMs must behave the same: same results, and the
//! same sequence of hardware accesses.

use std::collections::HashMap;

use crate::ir::*;

/// Hardware: every volatile access to a hardware address comes here, one byte at a time.
pub trait Io {
    fn read(&mut self, addr: u16) -> u8;
    fn write(&mut self, addr: u16, value: u8);
    /// `halt`: waits for an interrupt request and returns which one woke the CPU. The
    /// interpreter runs interrupt handlers only here, so programs it checks must take interrupts
    /// only while halted.
    fn halt(&mut self) -> Option<Interrupt> {
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    Read(u16, u8),
    Write(u16, u8),
}

/// Hardware that reads back what was last written (0 before that) and logs every access.
#[derive(Debug, Default)]
pub struct Trace {
    pub log: Vec<Access>,
    values: HashMap<u16, u8>,
}

impl Trace {
    /// The last value written to each hardware address.
    pub fn written(&self) -> &HashMap<u16, u8> {
        &self.values
    }
}

impl Io for Trace {
    fn read(&mut self, addr: u16) -> u8 {
        let v = self.values.get(&addr).copied().unwrap_or(0);
        self.log.push(Access::Read(addr, v));
        v
    }

    fn write(&mut self, addr: u16, value: u8) {
        self.values.insert(addr, value);
        self.log.push(Access::Write(addr, value));
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    Trap(Trap),
    /// The step limit ran out, probably in an endless loop.
    OutOfFuel,
    /// Globals and frames do not fit in work RAM.
    OutOfMemory,
    /// The layout given puts two globals in the same bytes.
    Overlap,
}

/// Where ROM data and RAM data start, and where each ends.
const ROM: (u16, u16) = (0x0150, 0x8000);
const RAM: (u16, u16) = (0xC000, 0xE000);

/// Whether `addr` is hardware memory rather than ROM, work RAM, or high RAM.
fn is_hw(addr: u16) -> bool {
    matches!(addr, 0x8000..=0xBFFF | 0xFE00..=0xFF7F | 0xFFFF)
}

enum Value {
    Scalar(u16),
    Bytes(Vec<u8>),
}

pub struct Interp<'m, I: Io> {
    module: &'m Module,
    pub io: I,
    mem: Vec<u8>,
    globals: Vec<u16>,
    /// Per function, the address of each slot.
    frames: Vec<Vec<u16>>,
    pub fuel: u64,
    /// The interrupt master enable.
    ime: bool,
    handlers: HashMap<Interrupt, FnId>,
    /// The `sram` globals' bytes, in order, as the last `save` wrote them.
    pub saved: Option<Vec<u8>>,
}

impl<'m, I: Io> Interp<'m, I> {
    /// Places globals and frames and writes initial values.
    pub fn new(module: &'m Module, io: I) -> Result<Self, Error> {
        Self::place(module, io, None)
    }

    /// Like [`Interp::new`], with each global at the address a compiled program gave it, so
    /// addresses stored in memory compare equal. The layout is the compiler's choice; nothing a
    /// program does depends on it.
    pub fn with_layout(module: &'m Module, io: I, globals: &[u16]) -> Result<Self, Error> {
        Self::place(module, io, Some(globals))
    }

    fn place(module: &'m Module, io: I, layout: Option<&[u16]>) -> Result<Self, Error> {
        let mut rom = ROM.0;
        let mut ram = RAM.0;
        let mut alloc = |size: u16, readonly: bool| -> Result<u16, Error> {
            let (cursor, end) = if readonly {
                (&mut rom, ROM.1)
            } else {
                (&mut ram, RAM.1)
            };
            let at = *cursor;
            *cursor = at
                .checked_add(size)
                .filter(|&next| next <= end)
                .ok_or(Error::OutOfMemory)?;
            Ok(at)
        };
        let mut globals = Vec::new();
        for g in &module.globals {
            globals.push(match g.addr {
                Some(addr) => addr,
                None => alloc(g.size, g.readonly)?,
            });
        }
        if let Some(layout) = layout {
            globals = layout.to_vec();
            let mut taken: Vec<(u16, u16)> = module
                .globals
                .iter()
                .zip(&globals)
                // Address 0 is for read-only data the program left out.
                .filter(|(g, at)| g.addr.is_none() && g.size > 0 && **at != 0)
                .map(|(g, &at)| (at, g.size))
                .collect();
            taken.sort();
            if taken
                .windows(2)
                .any(|w| u32::from(w[0].0) + u32::from(w[0].1) > u32::from(w[1].0))
            {
                return Err(Error::Overlap);
            }
            ram = module
                .globals
                .iter()
                .zip(&globals)
                .filter(|&(_, &at)| (RAM.0..RAM.1).contains(&at))
                .map(|(g, &at)| at + g.size)
                .max()
                .unwrap_or(RAM.0);
        }
        let frames_at = u32::from(ram);
        let mut frames = Vec::new();
        for (f, base) in module
            .fns
            .iter()
            .zip(module.frame_offsets(|f| module.fns[f].slots.iter().map(|&s| u32::from(s)).sum()))
        {
            let mut at = frames_at + base;
            let mut slots = Vec::new();
            for &size in &f.slots {
                if at + u32::from(size) > u32::from(RAM.1) {
                    return Err(Error::OutOfMemory);
                }
                slots.push(at as u16);
                at += u32::from(size);
            }
            frames.push(slots);
        }
        let mut mem = vec![0; 0x10000];
        for (g, &at) in module.globals.iter().zip(&globals) {
            let Some(data) = &g.init else { continue };
            let at = usize::from(at);
            mem[at..at + data.bytes.len()].copy_from_slice(&data.bytes);
            for &(offset, target, addend) in &data.relocs {
                let value = globals[target.0].wrapping_add(addend);
                let p = at + usize::from(offset);
                mem[p..p + 2].copy_from_slice(&value.to_le_bytes());
            }
        }
        Ok(Interp {
            module,
            io,
            mem,
            globals,
            frames,
            fuel: 10_000_000,
            ime: false,
            handlers: module
                .fns
                .iter()
                .enumerate()
                .filter_map(|(i, f)| Some((f.interrupt?, FnId(i))))
                .collect(),
            saved: None,
        })
    }

    /// The `sram` globals' bytes, in order.
    pub fn sram(&self) -> Vec<u8> {
        let module = self.module;
        (0..module.globals.len())
            .filter(|&g| module.globals[g].sram)
            .flat_map(|g| self.global(GlobalId(g)).to_vec())
            .collect()
    }

    /// Starts the `sram` globals from a save, as a program does when it finds one.
    pub fn load_save(&mut self, bytes: &[u8]) {
        let mut at = 0;
        for g in 0..self.module.globals.len() {
            if self.module.globals[g].sram {
                let size = usize::from(self.module.globals[g].size);
                self.put_bytes(self.globals[g], &bytes[at..at + size]);
                at += size;
            }
        }
    }

    /// Calls a function with scalar arguments and returns its scalar result, if any.
    pub fn call(&mut self, f: FnId, args: &[u16]) -> Result<Option<u16>, Error> {
        let args = args.iter().map(|&v| Value::Scalar(v)).collect();
        Ok(match self.run(f, args)? {
            Some(Value::Scalar(v)) => Some(v),
            _ => None,
        })
    }

    /// The current bytes of a global.
    pub fn global(&self, g: GlobalId) -> &[u8] {
        let at = usize::from(self.globals[g.0]);
        &self.mem[at..at + usize::from(self.module.globals[g.0].size)]
    }

    fn addr(&self, f: FnId, regs: &[u16], a: &Addr) -> u16 {
        let base = match a.base {
            Base::Global(g) => self.globals[g.0],
            Base::Slot(s) => self.frames[f.0][s.0 as usize],
            Base::Reg(r) => regs[r.0 as usize],
        };
        base.wrapping_add(a.offset)
    }

    fn read(&mut self, addr: u16, volatile: bool) -> u8 {
        if volatile && is_hw(addr) {
            self.io.read(addr)
        } else {
            self.mem[usize::from(addr)]
        }
    }

    fn write(&mut self, addr: u16, value: u8, volatile: bool) {
        if volatile && is_hw(addr) {
            self.io.write(addr, value);
        } else {
            self.mem[usize::from(addr)] = value;
        }
    }

    fn bytes(&mut self, addr: u16, len: u16) -> Vec<u8> {
        (0..len)
            .map(|i| self.read(addr.wrapping_add(i), false))
            .collect()
    }

    fn put_bytes(&mut self, addr: u16, bytes: &[u8]) {
        for (i, &b) in bytes.iter().enumerate() {
            self.write(addr.wrapping_add(i as u16), b, false);
        }
    }

    fn run(&mut self, fid: FnId, args: Vec<Value>) -> Result<Option<Value>, Error> {
        let f = &self.module.fns[fid.0];
        let mut regs = vec![0u16; f.vregs.len()];
        for (param, arg) in f.params.iter().zip(args) {
            match (param, arg) {
                (Param::Reg(r), Value::Scalar(v)) => {
                    regs[r.0 as usize] = v & f.vregs[r.0 as usize].mask();
                }
                (Param::Scalar(s, w), Value::Scalar(v)) => {
                    let at = self.frames[fid.0][s.0 as usize];
                    let bytes = v.to_le_bytes();
                    self.put_bytes(at, &bytes[..usize::from(w.bytes())]);
                }
                (Param::Mem(s), Value::Bytes(b)) => {
                    let at = self.frames[fid.0][s.0 as usize];
                    self.put_bytes(at, &b);
                }
                _ => panic!("argument kind does not match parameter of `{}`", f.name),
            }
        }
        let width = |r: VReg| f.vregs[r.0 as usize];
        let mut block = &f.blocks[0];
        loop {
            for inst in &block.insts {
                if let Inst::Pos(_) = inst {
                    continue;
                }
                self.fuel = self.fuel.checked_sub(1).ok_or(Error::OutOfFuel)?;
                let val = |regs: &[u16], o: Operand| match o {
                    Operand::Reg(r) => regs[r.0 as usize],
                    Operand::Imm(v) => v,
                };
                match inst {
                    Inst::Copy { dst, src } => regs[dst.0 as usize] = val(&regs, *src),
                    Inst::Unary { op, dst, src } => {
                        regs[dst.0 as usize] = unary(*op, width(*dst), val(&regs, *src));
                    }
                    Inst::Binary { op, dst, a, b } => {
                        let w = width(*dst);
                        let bw = match b {
                            Operand::Reg(r) => width(*r),
                            Operand::Imm(_) => Width::W16,
                        };
                        regs[dst.0 as usize] = binary(*op, w, val(&regs, *a), val(&regs, *b), bw);
                    }
                    Inst::Cmp {
                        op,
                        width: w,
                        dst,
                        a,
                        b,
                    } => {
                        regs[dst.0 as usize] = cmp(*op, *w, val(&regs, *a), val(&regs, *b));
                    }
                    Inst::Conv { op, dst, src } => {
                        regs[dst.0 as usize] = conv(*op, val(&regs, *src));
                    }
                    Inst::AddrOf { dst, addr } => {
                        regs[dst.0 as usize] = self.addr(fid, &regs, addr);
                    }
                    Inst::Load {
                        dst,
                        addr,
                        volatile,
                    } => {
                        let at = self.addr(fid, &regs, addr);
                        let lo = u16::from(self.read(at, *volatile));
                        regs[dst.0 as usize] = match width(*dst) {
                            Width::W8 => lo,
                            Width::W16 => {
                                lo | u16::from(self.read(at.wrapping_add(1), *volatile)) << 8
                            }
                        };
                    }
                    Inst::Store {
                        width: w,
                        addr,
                        src,
                        volatile,
                    } => {
                        let at = self.addr(fid, &regs, addr);
                        let v = val(&regs, *src);
                        self.write(at, v as u8, *volatile);
                        if *w == Width::W16 {
                            self.write(at.wrapping_add(1), (v >> 8) as u8, *volatile);
                        }
                    }
                    Inst::MemCopy {
                        dst,
                        src,
                        len,
                        volatile,
                    } => {
                        let (d, s) = (self.addr(fid, &regs, dst), self.addr(fid, &regs, src));
                        for i in 0..*len {
                            let b = self.read(s.wrapping_add(i), *volatile);
                            self.write(d.wrapping_add(i), b, *volatile);
                        }
                    }
                    Inst::MemSet {
                        dst,
                        byte,
                        len,
                        volatile,
                    } => {
                        let d = self.addr(fid, &regs, dst);
                        for i in 0..*len {
                            self.write(d.wrapping_add(i), *byte, *volatile);
                        }
                    }
                    Inst::Call { func, args, dst } => {
                        let callee = &self.module.fns[func.0];
                        let mut values = Vec::new();
                        for (arg, param) in args.iter().zip(&callee.params) {
                            values.push(match (arg, param) {
                                (Arg::Value(o), _) => Value::Scalar(val(&regs, *o)),
                                (Arg::Mem(a), Param::Mem(s)) => {
                                    let at = self.addr(fid, &regs, a);
                                    let len = callee.slots[s.0 as usize];
                                    Value::Bytes(self.bytes(at, len))
                                }
                                (Arg::Mem(_), _) => panic!("aggregate argument for a scalar"),
                            });
                        }
                        let result = self.run(*func, values)?;
                        match (dst, result) {
                            (Some(Dest::Reg(r)), Some(Value::Scalar(v))) => regs[r.0 as usize] = v,
                            (Some(Dest::Mem(a)), Some(Value::Bytes(b))) => {
                                let at = self.addr(fid, &regs, a);
                                self.put_bytes(at, &b);
                            }
                            (None, _) => {}
                            _ => panic!("call result does not match its destination"),
                        }
                    }
                    Inst::SetIme(on) => self.ime = *on,
                    Inst::Save => self.saved = Some(self.sram()),
                    Inst::OamDma(g) => {
                        let from = self.globals[g.0];
                        for i in 0..160 {
                            let b = self.read(from + i, false);
                            self.write(0xFE00 + i, b, true);
                        }
                    }
                    Inst::Halt => {
                        if let Some(i) = self.io.halt()
                            && self.ime
                            && let Some(&h) = self.handlers.get(&i)
                        {
                            self.ime = false;
                            self.run(h, Vec::new())?;
                            self.ime = true;
                        }
                    }
                    Inst::Pos(_) => unreachable!("skipped above"),
                }
            }
            self.fuel = self.fuel.checked_sub(1).ok_or(Error::OutOfFuel)?;
            let val = |o: Operand| match o {
                Operand::Reg(r) => regs[r.0 as usize],
                Operand::Imm(v) => v,
            };
            let next = match &block.term {
                Term::Jump(b) => *b,
                Term::Branch { cond, then, els } => {
                    if val(*cond) != 0 {
                        *then
                    } else {
                        *els
                    }
                }
                Term::Switch {
                    value,
                    cases,
                    default,
                    ..
                } => {
                    let v = val(*value);
                    cases
                        .iter()
                        .find(|(c, _)| *c == v)
                        .map_or(*default, |(_, b)| *b)
                }
                Term::Return(None) => return Ok(None),
                Term::Return(Some(RetVal::Value(o))) => return Ok(Some(Value::Scalar(val(*o)))),
                Term::Return(Some(RetVal::Mem(a))) => {
                    let Ret::Mem(len) = f.ret else {
                        panic!("aggregate return from `{}`", f.name)
                    };
                    let at = self.addr(fid, &regs, a);
                    return Ok(Some(Value::Bytes(self.bytes(at, len))));
                }
                Term::Trap(t) => return Err(Error::Trap(*t)),
            };
            block = &f.blocks[next.0 as usize];
        }
    }
}

/// Sign-extends a value of width `w`.
fn sx(v: u16, w: Width) -> i32 {
    match w {
        Width::W8 => i32::from(v as u8 as i8),
        Width::W16 => i32::from(v as i16),
    }
}

pub fn unary(op: UnOp, w: Width, v: u16) -> u16 {
    let r = match op {
        UnOp::Neg => v.wrapping_neg(),
        UnOp::Not => !v,
    };
    r & w.mask()
}

/// 1 if the comparison holds, else 0.
pub fn cmp(op: CmpOp, w: Width, a: u16, b: u16) -> u16 {
    let (sa, sb) = (sx(a, w), sx(b, w));
    u16::from(match op {
        CmpOp::Eq => a == b,
        CmpOp::Ne => a != b,
        CmpOp::LtU => a < b,
        CmpOp::LeU => a <= b,
        CmpOp::LtS => sa < sb,
        CmpOp::LeS => sa <= sb,
    })
}

pub fn conv(op: Conv, v: u16) -> u16 {
    match op {
        Conv::Zext | Conv::Trunc => v & 0xFF,
        Conv::Sext => v as u8 as i8 as u16,
    }
}

/// `bw` is the width of `b`, which matters only for shift amounts; an immediate `b` is
/// [`Width::W16`].
pub fn binary(op: BinOp, w: Width, a: u16, b: u16, bw: Width) -> u16 {
    let (sa, sb) = (sx(a, w), sx(b, w));
    let bits = w.bits();
    let amount = u32::from(b & bw.mask());
    let r: i64 = match op {
        BinOp::Add => i64::from(a) + i64::from(b),
        BinOp::Sub => i64::from(a) - i64::from(b),
        BinOp::Mul => i64::from(a) * i64::from(b),
        BinOp::DivU if b == 0 => -1,
        BinOp::DivU => i64::from(a / b),
        BinOp::RemU if b == 0 => i64::from(a),
        BinOp::RemU => i64::from(a % b),
        BinOp::DivS if sb == 0 => -1,
        BinOp::DivS => i64::from(sa) / i64::from(sb),
        BinOp::RemS if sb == 0 => i64::from(a),
        BinOp::RemS => i64::from(sa) % i64::from(sb),
        BinOp::And => i64::from(a & b),
        BinOp::Or => i64::from(a | b),
        BinOp::Xor => i64::from(a ^ b),
        BinOp::Shl if amount >= bits => 0,
        BinOp::Shl => i64::from(a) << amount,
        BinOp::ShrU if amount >= bits => 0,
        BinOp::ShrU => i64::from(a) >> amount,
        BinOp::ShrS => i64::from(sa) >> amount.min(bits - 1),
        BinOp::FixMul(f) => (i64::from(sa) * i64::from(sb)) >> f,
        BinOp::FixDiv(_) if sb == 0 => -1,
        BinOp::FixDiv(f) => (i64::from(sa) << f) / i64::from(sb),
    };
    r as u16 & w.mask()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build::build;
    use crate::load::load_mem;
    use crate::sema::check;

    fn compile(src: &str) -> Module {
        let (files, diags) = load_mem(&[("main.spk", src)]);
        assert!(diags.is_empty(), "load errors: {diags:#?}");
        let (program, diags) = check(&files);
        let msgs: Vec<_> = diags.iter().map(|(_, d)| &d.message).collect();
        assert!(msgs.is_empty(), "sema errors: {msgs:#?}");
        let module = build(&files, &program);
        if let Err(e) = module.verify() {
            panic!("{e}\n{module}");
        }
        module
    }

    fn run_with<I: Io>(src: &str, f: &str, args: &[u16], io: I) -> (Result<Option<u16>, Error>, I) {
        let module = compile(src);
        let mut interp = Interp::new(&module, io).expect("fits in memory");
        let id = module.fn_named(f).expect("function exists");
        let result = interp.call(id, args);
        (result, interp.io)
    }

    fn run(src: &str, args: &[u16]) -> Result<Option<u16>, Error> {
        run_with(src, "main", args, Trace::default()).0
    }

    /// Runs `main` and returns its result.
    fn ret(src: &str, args: &[u16]) -> u16 {
        run(src, args).expect("runs").expect("returns a value")
    }

    fn trace(src: &str) -> Vec<Access> {
        let (result, io) = run_with(src, "main", &[], Trace::default());
        result.expect("runs");
        io.log
    }

    #[test]
    fn arithmetic_wraps_in_its_type() {
        assert_eq!(
            ret("u8 main() { u8 a = 200; u8 b = 100; return a + b; }", &[]),
            44
        );
        assert_eq!(
            ret(
                "u16 main() { u8 a = 200; u8 b = 100; u16 c = a + b; return c; }",
                &[]
            ),
            300
        );
        let mixed = "i16 main(i8 a, u8 b) { return a + b; }";
        assert_eq!(ret(mixed, &[(-5i8) as u8 as u16, 10]), 5);
        assert_eq!(ret("i8 main(i8 a) { return -a; }", &[0x80]), 0x80);
        assert_eq!(ret("u8 main(u8 a) { return ~a; }", &[0x0F]), 0xF0);
        assert_eq!(
            ret("u16 main(u16 a, u16 b) { return a * b; }", &[300, 300]),
            24464
        );
    }

    #[test]
    fn division_is_defined_everywhere() {
        let div = "i16 main(i16 a, i16 b) { return a / b; }";
        let rem = "i16 main(i16 a, i16 b) { return a % b; }";
        let neg = |v: i16| v as u16;
        assert_eq!(ret(div, &[neg(-7), 2]), neg(-3));
        assert_eq!(ret(rem, &[neg(-7), 2]), neg(-1));
        assert_eq!(ret(div, &[neg(i16::MIN), neg(-1)]), neg(i16::MIN));
        assert_eq!(ret(rem, &[neg(i16::MIN), neg(-1)]), 0);
        assert_eq!(ret(div, &[5, 0]), neg(-1));
        assert_eq!(ret(rem, &[5, 0]), 5);
        assert_eq!(ret("u8 main(u8 a, u8 b) { return a / b; }", &[7, 0]), 255);
        assert_eq!(ret("u8 main(u8 a, u8 b) { return a % b; }", &[7, 0]), 7);
    }

    #[test]
    fn shifts_past_the_width() {
        let shl = "u8 main(u8 a, u8 n) { return a << n; }";
        assert_eq!(ret(shl, &[0x81, 1]), 2);
        assert_eq!(ret(shl, &[1, 9]), 0);
        let sar = "i8 main(i8 a, u16 n) { return a >> n; }";
        assert_eq!(ret(sar, &[0x80, 3]), 0xF0);
        assert_eq!(ret(sar, &[0x80, 300]), 0xFF);
        assert_eq!(
            ret("u8 main(u8 a, i8 n) { return a >> n; }", &[0x80, 0xFF]),
            0
        );
        assert_eq!(ret("u16 main(u16 a) { a <<= 20; return a; }", &[1]), 0);
        assert_eq!(ret("u8 main(u8 a) { return a << 256; }", &[1]), 0);
        assert_eq!(ret("i8 main(i8 a) { return a >> 0x100; }", &[0x80]), 0xFF);
        assert_eq!(
            ret("u16 main(u8 n) { u16 x = 1 << n; return x; }", &[12]),
            4096
        );
    }

    #[test]
    fn fixed_point() {
        let src = "i16 main() {
            fix8_8 a = 3; fix8_8 b = 2;
            fix8_8 c = a / b;
            fix8_8 d = c * c;
            return (i16)(d * 4);
        }";
        assert_eq!(ret(src, &[]), 9);
        let floor = "i16 main() { fix8_8 n = -3; n = n / 2; return (i16)n; }";
        assert_eq!(ret(floor, &[]) as i16, -2);
        let inc = "i16 main() { fix8_8 x = 1; x++; x++; return (i16)(x * 10); }";
        assert_eq!(ret(inc, &[]), 30);
        let conv = "i16 main(u8 v) { fix8_8 x = (fix8_8)v; return (i16)x; }";
        assert_eq!(ret(conv, &[200]) as i16, -56);
        assert_eq!(
            ret(
                "i16 main(i16 v) { fix4_4 x = (fix4_4)v; fix8_8 y = (fix8_8)x; return (i16)y; }",
                &[5]
            ),
            5
        );
    }

    #[test]
    fn casts() {
        assert_eq!(ret("u8 main(i16 v) { return (u8)v; }", &[0xFFFF]), 255);
        assert_eq!(ret("i16 main(i8 v) { return (i16)v; }", &[0xFF]), 0xFFFF);
        assert_eq!(ret("u16 main(u8 v) { return (u16)v; }", &[0xFF]), 0xFF);
        assert_eq!(ret("bool main(u16 v) { return (bool)v; }", &[256]), 1);
        assert_eq!(ret("u8 main(bool b) { return (u8)b + 1; }", &[1]), 2);
        let e = "enum E { A = 3, B } u8 main() { E e = E.B; return (u8)e; }";
        assert_eq!(ret(e, &[]), 4);
    }

    /// Sema folds constant expressions; the IR must compute the same values at run time.
    #[test]
    fn folding_matches_run_time() {
        let ops = ["+", "-", "*", "/", "%", "&", "|", "^", "<<", ">>"];
        let types: [(&str, &[i64]); 4] = [
            ("u8", &[0, 1, 7, 128, 200, 255]),
            ("i8", &[-128, -7, -1, 0, 1, 3, 127]),
            ("u16", &[0, 1, 255, 256, 40000, 65535]),
            ("i16", &[-32768, -300, -1, 0, 2, 9, 32767]),
        ];
        for (ty, values) in types {
            for op in ops {
                let mut src = String::new();
                let mut cases = Vec::new();
                for &a in values {
                    for &b in values {
                        let shift = op == "<<" || op == ">>";
                        if (matches!(op, "/" | "%") && b == 0) || (shift && b < 0) {
                            continue;
                        }
                        let i = cases.len();
                        let bty = if shift { "u16" } else { ty };
                        src += &format!(
                            "const {ty} A{i} = {a}; const {bty} B{i} = {b};
                             {ty} k{i}() {{ return A{i} {op} B{i}; }}
                             {ty} r{i}({ty} a, {bty} b) {{ return a {op} b; }}\n"
                        );
                        cases.push((a, b));
                    }
                }
                let module = compile(&src);
                let mut interp = Interp::new(&module, Trace::default()).unwrap();
                for (i, (a, b)) in cases.into_iter().enumerate() {
                    let k = module.fn_named(&format!("k{i}")).unwrap();
                    let r = module.fn_named(&format!("r{i}")).unwrap();
                    let folded = interp.call(k, &[]).unwrap();
                    let computed = interp.call(r, &[a as u16, b as u16]).unwrap();
                    assert_eq!(folded, computed, "{ty}: {a} {op} {b}");
                }
            }
        }
    }

    #[test]
    fn loops_and_jumps() {
        let src = "u16 main() {
            u16 sum = 0;
            for (u8 i = 1; i <= 10; i++) { sum += i; }
            u8 j = 0;
            while (true) { j++; if (j == 5) { break; } }
            u8 k = 0;
            do { k += 2; } while (k < 9);
            u8 odd = 0;
            for (u8 n = 0; n < 10; n++) { if (n % 2 == 0) { continue; } odd++; }
            return sum * 1000 + j * 100 + k * 10 + odd;
        }";
        assert_eq!(ret(src, &[]), 55_000u32 as u16 + 500 + 100 + 5);
    }

    #[test]
    fn switch_has_no_fallthrough() {
        let src = "enum Dir { Up, Down, Left = 7 }
            u8 f(Dir d) {
                u8 r = 0;
                switch (d) {
                    case Dir.Up: r = 1;
                    case Dir.Down, Dir.Left: r = 2;
                }
                return r;
            }
            u8 g(u16 x) {
                switch (x) { case 1000: return 1; default: return 9; }
            }
            u16 main() { return (u16)f(Dir.Up) * 1000 + (u16)f(Dir.Left) * 100 + (u16)g(1000) * 10 + (u16)g(3); }";
        assert_eq!(ret(src, &[]), 1219);
    }

    #[test]
    fn short_circuit_and_ternary() {
        let src = "u8 calls = 0;
            bool t() { calls++; return true; }
            u8 main(bool a) {
                bool x = a && t();
                bool y = a || t();
                u8 z = a ? 10 : 20;
                return calls * 100 + z + (x ? 1 : 0) + (y ? 2 : 0);
            }";
        assert_eq!(ret(src, &[0]), 122);
        assert_eq!(ret(src, &[1]), 113);
    }

    #[test]
    fn evaluation_is_left_to_right() {
        let src = "u8 log[8] = {}; u8 n = 0;
            u8 note(u8 v) { log[n] = v; n++; return v; }
            u8 sub(u8 a, u8 b) { return a - b; }
            u8 main() {
                u8 r = sub(note(9), note(4)) + note(1);
                u8 a[3] = {};
                a[note(2)] = note(7);
                return r * 1 + log[0] * 0 + (log[1] == 4 ? 100 : 0) + (log[3] == 2 ? 50 : 0);
            }";
        assert_eq!(ret(src, &[]), 156);
    }

    #[test]
    fn arrays_are_bounds_checked() {
        let src = "u8 main(u8 i) { u8 a[3] = {1, 2, 3}; return a[i]; }";
        assert_eq!(ret(src, &[2]), 3);
        assert_eq!(run(src, &[3]), Err(Error::Trap(Trap::Bounds)));
        let signed = "u8 main(i8 i) { u8 a[3] = {1, 2, 3}; return a[i]; }";
        assert_eq!(run(signed, &[0xFF]), Err(Error::Trap(Trap::Bounds)));
        let grid = "u16 main(u8 y, u8 x) {
            u16 g[3][4] = {};
            for (u8 i = 0; i < 3; i++) { for (u8 j = 0; j < 4; j++) { g[i][j] = (u16)i * 10 + j; } }
            return g[y][x];
        }";
        assert_eq!(ret(grid, &[2, 3]), 23);
    }

    #[test]
    fn aggregates_are_values() {
        let src = "struct P { u8 x; i16 y; }
            P make(u8 x) { P p = {x, -5}; return p; }
            u8 bump(P p) { p.x += 1; return p.x; }
            u8 main() {
                P a = make(3);
                P b = a;
                b.x = 9;
                u8 r = bump(a);
                return a.x * 100 + b.x * 10 + r - (u8)(i8)make(0).y;
            }";
        assert_eq!(ret(src, &[]), (300u16 + 90 + 4 + 5) as u8 as u16);
        let arr = "u8 main() { u8 a[2] = {1, 2}; u8 b[2] = a; b[0] = 5; return a[0] * 10 + b[0]; }";
        assert_eq!(ret(arr, &[]), 15);
        assert_eq!(
            ret("u8 main() { u8 m[5] = \"hello\"; return m[1]; }", &[]),
            b'e' as u16
        );
    }

    #[test]
    fn pointers() {
        let src = "struct S { u8 a; u8 b[3]; }
            void inc(u8* p) { *p += 1; }
            void set(S* s, u8 i) { s.b[i] = s.a; }
            u16 main() {
                u8 x = 1; inc(&x); inc(&x);
                S s = {4, {0, 0, 0}};
                set(&s, 1);
                (&s.b)[2] = 7;
                u8* q = &s.a;
                bool same = q == &s.a;
                return x * 100 + s.b[1] * 10 + s.b[2] + (same ? 0 : 50);
            }";
        assert_eq!(ret(src, &[]), 347);
        let zeroed = "void put(u8* p, bool c) { if (c) { *p = 5; } } u8 main(bool c) { u8 x; put(&x, c); return x; }";
        assert_eq!(ret(zeroed, &[0]), 0);
        assert_eq!(ret(zeroed, &[1]), 5);
    }

    #[test]
    fn globals() {
        let src = "u8 g = 3; u8* p = &g; const u8 T[4] = {10, 20, 30, 40}; u16 count;
            void tick() { count++; }
            u8 main(u8 i) { *p += 1; tick(); tick(); return g + T[i] + (u8)count; }";
        assert_eq!(ret(src, &[3]), 4 + 40 + 2);
    }

    /// Run-time indexes scale by element sizes with shifts and adds, or a multiply past four set
    /// bits; constant indexes use offsets computed at compile time. Both must agree.
    #[test]
    fn run_time_indexes_reach_constant_index_elements() {
        for size in [3u16, 5, 6, 7, 10, 12, 15, 23, 31] {
            let src = format!(
                "u8 a[9][{size}];
                u8 main(u8 i) {{
                    a[i][{last}] = 7;
                    a[i + 1][0] = 9;
                    return a[3][{last}] * 10 + a[4][0];
                }}",
                last = size - 1
            );
            assert_eq!(ret(&src, &[3]), 79, "element size {size}");
        }
    }

    #[test]
    fn halt_runs_the_requested_handler_when_interrupts_are_on() {
        /// Requests these interrupts at successive `halt`s, then none.
        struct Requests(Vec<Interrupt>);
        impl Io for Requests {
            fn read(&mut self, _: u16) -> u8 {
                0
            }
            fn write(&mut self, _: u16, _: u8) {}
            fn halt(&mut self) -> Option<Interrupt> {
                (!self.0.is_empty()).then(|| self.0.remove(0))
            }
        }
        let module = compile(
            "u8 log;
            interrupt(vblank) void v() { log = log * 4 + 1; }
            interrupt(timer) void t() { log = log * 4 + 2; }
            u8 main() {
                halt();
                enable_interrupts();
                halt(); halt(); halt();
                disable_interrupts();
                halt();
                return log;
            }",
        );
        use Interrupt::*;
        let io = Requests(vec![VBlank, Timer, Stat, VBlank, Timer]);
        let mut interp = Interp::new(&module, io).unwrap();
        let main = module.fn_named("main").unwrap();
        // The first and last are ignored with interrupts off; `stat` has no handler.
        assert_eq!(interp.call(main, &[]), Ok(Some(2 * 4 + 1)));
    }

    #[test]
    fn hardware_accesses_are_traced_in_order() {
        use Access::*;
        let src = "u8 LCDC at(0xFF40);
            struct Obj { u8 y; u8 x; u8 tile; u8 flags; }
            Obj OAM[40] at(0xFE00);
            void main() {
                LCDC = 0x91;
                LCDC |= 2;
                OAM[1].x = 8;
                Obj o = {1, 2, 3, 4};
                OAM[0] = o;
            }";
        assert_eq!(
            trace(src),
            [
                Write(0xFF40, 0x91),
                Read(0xFF40, 0x91),
                Write(0xFF40, 0x93),
                Write(0xFE05, 8),
                Write(0xFE00, 1),
                Write(0xFE01, 2),
                Write(0xFE02, 3),
                Write(0xFE03, 4),
            ]
        );
        let unused = "u8 IF at(0xFF0F); void main() { u8 a = IF; u8 b = IF; IF = 0; IF = 0; }";
        assert_eq!(
            trace(unused),
            [
                Read(0xFF0F, 0),
                Read(0xFF0F, 0),
                Write(0xFF0F, 0),
                Write(0xFF0F, 0)
            ]
        );
    }

    #[test]
    fn waits_on_a_register() {
        struct Lcd {
            ly: u8,
        }
        impl Io for Lcd {
            fn read(&mut self, addr: u16) -> u8 {
                assert_eq!(addr, 0xFF44);
                self.ly = (self.ly + 1) % 154;
                self.ly
            }
            fn write(&mut self, _: u16, _: u8) {}
        }
        let src = "u8 LY at(0xFF44);
            u16 main() { u16 polls = 0; while (LY != 144) { polls++; } return polls; }";
        let (result, lcd) = run_with(src, "main", &[], Lcd { ly: 0 });
        assert_eq!(result, Ok(Some(143)));
        assert_eq!(lcd.ly, 144);
    }

    #[test]
    fn endless_loops_run_out_of_fuel() {
        assert_eq!(
            run("void main() { while (true) {} }", &[]),
            Err(Error::OutOfFuel)
        );
    }

    const HW: &str = "enum Mode { HBlank, VBlank, Search, Transfer }
        bits Lcdc: u8 {
            bool bg_on; bool obj_on; bool tall; bool bg_map;
            bool tiles; bool win_on; bool win_map; bool lcd_on;
        }
        bits Stat: u8 { readonly Mode mode : 2; readonly bool lyc; u8 ints : 4; u8 _ : 1; }
        Lcdc LCDC at(0xFF40);
        Stat STAT at(0xFF41);
        ";

    #[test]
    fn registers_are_typed() {
        use Access::*;
        let src = format!(
            "{HW} void main() {{
                LCDC = {{ .lcd_on = true, .bg_on = true }};
                LCDC.obj_on = true;
                if (STAT.mode == Mode.HBlank) {{ STAT.ints = 9; }}
                STAT.ints++;
            }}"
        );
        assert_eq!(
            trace(&src),
            [
                Write(0xFF40, 0x81),
                Read(0xFF40, 0x81),
                Write(0xFF40, 0x83),
                Read(0xFF41, 0),
                Read(0xFF41, 0),
                Write(0xFF41, 9 << 3),
                Read(0xFF41, 9 << 3),
                Write(0xFF41, 10 << 3),
            ]
        );
    }

    #[test]
    fn bit_fields_in_variables() {
        let src = "enum Pal { White, Light, Dark, Black }
            bits Bgp: u8 { Pal c0 : 2; Pal c1 : 2; Pal c2 : 2; Pal c3 : 2; }
            bits Wide: u16 { u16 lo : 12; u8 hi : 4; }
            u16 main(u8 h) {
                Bgp p = { .c1 = Pal.Light, .c3 = Pal.Black };
                p.c2 = Pal.Dark;
                Wide w = { .lo = 4095, .hi = h };
                w.hi += 1;
                w.lo++;
                Bgp* q = &p;
                q.c0 = q.c3;
                return (u16)(u8)p * 256 + (u16)w.hi * 16 + w.lo;
            }";
        assert_eq!(ret(src, &[15]), 0b11_10_01_11 * 256);
        assert_eq!(ret(src, &[3]), 0b11_10_01_11 * 256 + 4 * 16);
    }

    #[test]
    fn bit_field_folding_matches_run_time() {
        let src = format!(
            "{HW} const Lcdc C = {{ .tiles = true, .win_map = true }};
            Lcdc v = {{ .tiles = true, .win_map = true }};
            u16 folded() {{ return (u16)(u8)C * 4 + (u16)C.tiles * 2 + (u16)C.win_on; }}
            u16 computed() {{ return (u16)(u8)v * 4 + (u16)v.tiles * 2 + (u16)v.win_on; }}"
        );
        let module = compile(&src);
        let mut interp = Interp::new(&module, Trace::default()).unwrap();
        let folded = interp
            .call(module.fn_named("folded").unwrap(), &[])
            .unwrap();
        let computed = interp
            .call(module.fn_named("computed").unwrap(), &[])
            .unwrap();
        assert_eq!(folded, Some(0x50 * 4 + 2));
        assert_eq!(folded, computed);
    }

    #[test]
    fn aggregate_ternaries() {
        let src = "struct S { u8 a; u8 b; }
            S pick(bool c, S x, S y) { return c ? x : y; }
            u8 sum(S s) { return s.a + s.b; }
            u16 main(bool c) {
                S x = {1, 2}; S y = {3, 4};
                S z = c ? x : y;
                u8 p[2] = {5, 6}; u8 q[2] = {7, 8}; S n = {9, 9};
                u8 w[2] = c ? p : q;
                z = !c ? z : n;
                return (u16)z.a * 1000 + (u16)pick(!c, x, y).b * 100 + (u16)sum(c ? y : x) * 10 + w[0];
            }";
        assert_eq!(ret(src, &[1]), 9000 + 400 + 70 + 5);
        assert_eq!(ret(src, &[0]), 3000 + 200 + 30 + 7);
    }

    #[test]
    fn io_pointers_reach_hardware() {
        use Access::*;
        let src = "u8 MAP0[32][32] at(0x9800);
            u8 MAP1[32][32] at(0x9C00);
            u8 LCDC at(0xFF40);
            u8 ram[2];
            void put(io u8[32][32]* map, u8 y, u8 x, u8 t) { map[y][x] = t; }
            void bump(io u8* p) { *p += 1; }
            void main() {
                put(&MAP0, 1, 2, 7);
                put(&MAP1, 0, 31, 8);
                bump(&LCDC);
                bump(&ram[1]);
                bump(&ram[1]);
                LCDC = ram[1];
            }";
        assert_eq!(
            trace(src),
            [
                Write(0x9800 + 32 + 2, 7),
                Write(0x9C00 + 31, 8),
                Read(0xFF40, 0),
                Write(0xFF40, 1),
                Write(0xFF40, 2),
            ]
        );
    }

    #[test]
    fn pointers_to_arrays() {
        let src = "void row(u8[4]* r, u8 v) { for (u8 i = 0; i < 4; i++) { r[i] = v + i; } }
            u16 total(u8[3][4]* g) {
                u16 s = 0;
                for (u8 y = 0; y < 3; y++) { for (u8 x = 0; x < 4; x++) { s += g[y][x]; } }
                return s;
            }
            u16 main(u8 i) {
                u8 grid[3][4] = {};
                row(&grid[0], 1); row(&grid[2], 10);
                u8[4]* r = &grid[1];
                r[i] = 100;
                return total(&grid);
            }";
        assert_eq!(ret(src, &[3]), 1 + 2 + 3 + 4 + 10 + 11 + 12 + 13 + 100);
        assert_eq!(run(src, &[4]), Err(Error::Trap(Trap::Bounds)));
    }

    #[test]
    fn frames_overlap_only_when_never_active_together() {
        let src = "u8 leaf() { u8 a[2] = {1, 2}; return a[1]; }
            u8 left() { u8 b[3] = {}; return b[0] + leaf(); }
            u8 right() { u8 c[4] = {}; return c[0]; }
            u8 main() { u8 d[5] = {}; return d[0] + left() + right(); }";
        let module = compile(src);
        let interp = Interp::new(&module, Trace::default()).unwrap();
        let at = |name: &str| interp.frames[module.fn_named(name).unwrap().0][0];
        assert_eq!(at("left"), at("main") + 5);
        assert_eq!(at("right"), at("left"));
        assert_eq!(at("leaf"), at("left") + 3);
        drop(interp);
        assert_eq!(ret(src, &[]), 2);
    }

    /// Checks `k{i}()`, folded by sema, against `r{i}(a, b)`, computed at run time, for each case.
    fn same_folded(src: &str, cases: &[(i64, i64)]) {
        let module = compile(src);
        let mut interp = Interp::new(&module, Trace::default()).unwrap();
        for (i, &(a, b)) in cases.iter().enumerate() {
            let k = module.fn_named(&format!("k{i}")).unwrap();
            let r = module.fn_named(&format!("r{i}")).unwrap();
            let folded = interp.call(k, &[]).unwrap();
            let computed = interp.call(r, &[a as u16, b as u16]).unwrap();
            assert_eq!(folded, computed, "case {i} ({a}, {b}) in:\n{src}");
        }
    }

    const SCALARS: [(&str, &[i64]); 7] = [
        ("u8", &[0, 1, 127, 128, 255]),
        ("i8", &[-128, -1, 0, 1, 127]),
        ("u16", &[0, 1, 255, 256, 32768, 65535]),
        ("i16", &[-32768, -257, -1, 0, 1, 300, 32767]),
        ("fix8_8", &[-128, -3, -1, 0, 1, 3, 127]),
        ("fix4_4", &[-8, -3, -1, 0, 1, 7]),
        ("bool", &[0, 1]),
    ];

    /// A constant of `ty` with value `v`. Fixed-point constants are whole numbers.
    fn lit(ty: &str, v: i64) -> String {
        match ty {
            "bool" => (v != 0).to_string(),
            _ => format!("({ty})({v})"),
        }
    }

    /// `v` in `ty`'s representation, as passed to a function.
    fn raw(ty: &str, v: i64) -> i64 {
        match ty {
            "fix8_8" => v << 8,
            "fix4_4" => v << 4,
            _ => v,
        }
    }

    #[test]
    fn casts_and_comparisons_fold_like_run_time() {
        for (from, values) in SCALARS {
            for (to, _) in SCALARS {
                let mut src = String::new();
                let cases: Vec<(i64, i64)> = values.iter().map(|&v| (raw(from, v), 0)).collect();
                for (i, &v) in values.iter().enumerate() {
                    src += &format!(
                        "const {from} A{i} = {}; {to} k{i}() {{ return ({to})A{i}; }}
                         {to} r{i}({from} a, u8 b) {{ return ({to})a; }}\n",
                        lit(from, v)
                    );
                }
                same_folded(&src, &cases);
            }
            if from == "bool" {
                continue;
            }
            for op in ["==", "!=", "<", ">", "<=", ">="] {
                let mut src = String::new();
                let mut cases = Vec::new();
                for &a in values {
                    for &b in values {
                        let i = cases.len();
                        src += &format!(
                            "const {from} A{i} = {}; const {from} B{i} = {};
                             bool k{i}() {{ return A{i} {op} B{i}; }}
                             bool r{i}({from} a, {from} b) {{ return a {op} b; }}\n",
                            lit(from, a),
                            lit(from, b)
                        );
                        cases.push((raw(from, a), raw(from, b)));
                    }
                }
                same_folded(&src, &cases);
            }
        }
    }

    #[test]
    fn unary_and_mixed_arithmetic_fold_like_run_time() {
        for (ty, values, ops) in [
            ("i8", &[-128i64, -1, 0, 5, 127][..], &["-"][..]),
            ("i16", &[-32768, -1, 0, 5, 32767], &["-"]),
            ("u8", &[0, 1, 255], &["~"]),
            ("u16", &[0, 1, 65535], &["~"]),
            ("fix8_8", &[-128, -1, 0, 3, 127], &["-"]),
            ("bool", &[0, 1], &["!"]),
        ] {
            for op in ops {
                let mut src = String::new();
                let cases: Vec<(i64, i64)> = values.iter().map(|&v| (raw(ty, v), 0)).collect();
                for (i, &v) in values.iter().enumerate() {
                    src += &format!(
                        "const {ty} A{i} = {}; {ty} k{i}() {{ return {op}A{i}; }}
                         {ty} r{i}({ty} a, u8 b) {{ return {op}a; }}\n",
                        lit(ty, v)
                    );
                }
                same_folded(&src, &cases);
            }
        }
        let mut src = String::new();
        let mut cases = Vec::new();
        for &a in &[0i64, 1, 200, 255] {
            for &b in &[-128i64, -1, 0, 100, 127] {
                let i = cases.len();
                src += &format!(
                    "const u8 A{i} = {a}; const i8 B{i} = {b};
                     i16 k{i}() {{ return A{i} * B{i} - B{i}; }}
                     i16 r{i}(u8 a, i8 b) {{ return a * b - b; }}
                     u16 k{i}w() {{ return A{i} + 1000; }}\n"
                );
                cases.push((a, b));
            }
        }
        same_folded(&src, &cases);
        let mut src = String::new();
        let mut cases = Vec::new();
        for &a in &[-128i64, -3, -1, 0, 1, 127] {
            for &b in &[-128i64, -2, -1, 1, 100, 127] {
                let i = cases.len();
                for (j, op) in ["+", "-"].iter().enumerate() {
                    src += &format!(
                        "const fix8_8 A{i}x{j} = {}; const fix8_8 B{i}x{j} = {};
                         fix8_8 k{i}x{j}() {{ return A{i}x{j} {op} B{i}x{j}; }}\n",
                        lit("fix8_8", a),
                        lit("fix8_8", b)
                    );
                }
                src += &format!(
                    "fix8_8 k{i}() {{ return k{i}x0() - k{i}x1(); }}
                     fix8_8 r{i}(fix8_8 a, fix8_8 b) {{ return (a + b) - (a - b); }}\n"
                );
                cases.push((raw("fix8_8", a), raw("fix8_8", b)));
            }
        }
        same_folded(&src, &cases);
    }
}
