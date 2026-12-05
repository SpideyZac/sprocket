//! Bank placement for ROMs past 32 KiB: which bank each function and each piece of read-only
//! data goes in.
//!
//! Bank 0 is always mapped at `0x0000`; one other bank at a time is mapped at `0x4000`. A call
//! into another bank goes through a trampoline in bank 0 that maps the callee's bank and maps the
//! caller's back on return, so a function in bank `n` always runs with bank `n` mapped, and a
//! function in bank 0 runs with whatever bank its caller had. Interrupts can come at any time, so
//! handlers and everything they run stay in bank 0 and switch nothing.
//!
//! Read-only data can go in a bank only if every read of it happens while that bank is mapped.
//! Pointers make that a question of where addresses flow: [`reads`] follows them through
//! registers, memory, arguments, and results, keeping a function in bank 0 apart by each bank it
//! can run with (its contexts), and records each context that reads, or compares the address of,
//! each piece of data. Data read in one bank's context goes in that bank; data read in several,
//! or in a handler, goes in bank 0.
//!
//! A call from banked code to a function in bank 0 that passes it addresses of read-only data
//! (a slice of a table, say) is a *data call*. It may map another bank for the time of the call,
//! through a trampoline like the ones between banks, so the data it passes can live in a bank
//! of its own: then one function can hand data from many banks to the same routine.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use crate::ir::{Addr, Arg, Base, Dest, Inst, Module, Operand, Param, RetVal, Term};

/// Bytes in a bank.
pub(crate) const BANK_SIZE: u32 = 0x4000;

/// The bank mapped at `0x4000` while code runs: a known one, or any (in interrupt handlers).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum Ctx {
    Bank(u16),
    Any,
}

/// A call instruction: its function, block, and place in the block.
pub(crate) type Site = (usize, usize, usize);

/// Each call `f` makes: where, and to what.
fn calls(m: &Module, f: usize) -> impl Iterator<Item = (Site, usize)> + '_ {
    m.fns[f]
        .blocks
        .iter()
        .enumerate()
        .flat_map(move |(b, block)| {
            block
                .insts
                .iter()
                .enumerate()
                .filter_map(move |(i, inst)| match inst {
                    Inst::Call { func, .. } => Some(((f, b, i), func.0)),
                    _ => None,
                })
        })
}

/// The context a call at `site` runs `g` in, from a caller running in `c`: `g`'s own bank, the
/// bank the call maps for its data, or the caller's.
fn callee_ctx(bank: &[u16], sites: &BTreeMap<Site, u16>, site: Site, g: usize, c: Ctx) -> Ctx {
    if bank[g] != 0 {
        return Ctx::Bank(bank[g]);
    }
    match sites.get(&site) {
        Some(&k) if bank[site.0] != 0 => Ctx::Bank(k),
        _ => c,
    }
}

/// Each function's contexts, given each function's bank and the banks data calls map. The
/// startup code maps bank 1 before it calls `main`; handlers run with any bank mapped. Functions
/// that never run have none.
pub(crate) fn contexts(
    m: &Module,
    main: usize,
    bank: &[u16],
    sites: &BTreeMap<Site, u16>,
) -> Vec<BTreeSet<Ctx>> {
    let mut ctx = vec![BTreeSet::new(); m.fns.len()];
    let mut work = Vec::new();
    let enter = |f: usize, c: Ctx, ctx: &mut Vec<BTreeSet<Ctx>>, work: &mut Vec<_>| {
        if ctx[f].insert(c) {
            work.push((f, c));
        }
    };
    let start = if bank[main] != 0 {
        Ctx::Bank(bank[main])
    } else {
        Ctx::Bank(1)
    };
    enter(main, start, &mut ctx, &mut work);
    for (f, func) in m.fns.iter().enumerate() {
        if func.interrupt.is_some() {
            enter(f, Ctx::Any, &mut ctx, &mut work);
        }
    }
    while let Some((f, c)) = work.pop() {
        for (site, g) in calls(m, f) {
            enter(g, callee_ctx(bank, sites, site, g, c), &mut ctx, &mut work);
        }
    }
    ctx
}

type Set = BTreeSet<u32>;

/// Where addresses can flow, per function and context.
struct Flow<'a> {
    m: &'a Module,
    bank: &'a [u16],
    sites: &'a BTreeMap<Site, u16>,
    /// Data calls seen, and the functions any call passes addresses of read-only data.
    data_calls: BTreeSet<Site>,
    data_targets: BTreeSet<usize>,
    insts: Vec<(usize, Ctx)>,
    inst_of: HashMap<(usize, Ctx), usize>,
    /// Per instance: the object number of its first slot; its return area follows its slots.
    first_slot: Vec<u32>,
    regs: Vec<Vec<Set>>,
    rets: Vec<Set>,
    /// Per object (globals first, then each instance's slots and return area): the addresses
    /// its bytes may hold.
    mem: Vec<Set>,
    reads: Vec<BTreeMap<Ctx, usize>>,
    changed: bool,
}

fn grow(to: &mut Set, from: &Set, changed: &mut bool) {
    for &x in from {
        *changed |= to.insert(x);
    }
}

impl Flow<'_> {
    fn objects(&self, i: usize, a: &Addr) -> Set {
        match a.base {
            Base::Global(g) => Set::from([g.0 as u32]),
            Base::Slot(s) => Set::from([self.first_slot[i] + s.0]),
            Base::Reg(r) => self.regs[i][r.0 as usize].clone(),
        }
    }

    fn value(&self, i: usize, o: &Operand) -> Set {
        match o {
            Operand::Reg(r) => self.regs[i][r.0 as usize].clone(),
            Operand::Imm(_) => Set::new(),
        }
    }

    /// Records that instance `i` reads (or compares the addresses of) `objs`.
    fn read(&mut self, i: usize, objs: &Set) {
        let (f, ctx) = self.insts[i];
        for &o in objs {
            let o = o as usize;
            if o < self.m.globals.len() && self.m.globals[o].readonly {
                self.reads[o].entry(ctx).or_insert(f);
            }
        }
    }

    /// What the bytes of `objs` may hold, together.
    fn contents(&self, objs: &Set) -> Set {
        objs.iter()
            .flat_map(|&o| self.mem[o as usize].iter().copied())
            .collect()
    }

    fn set_reg(&mut self, i: usize, r: crate::ir::VReg, v: &Set) {
        grow(&mut self.regs[i][r.0 as usize], v, &mut self.changed);
    }

    fn store(&mut self, objs: &Set, v: &Set) {
        for &o in objs {
            grow(&mut self.mem[o as usize], v, &mut self.changed);
        }
    }

    fn callee(&self, i: usize, g: usize, site: Site) -> usize {
        let c = callee_ctx(self.bank, self.sites, site, g, self.insts[i].1);
        self.inst_of[&(g, c)]
    }

    fn inst(&mut self, i: usize, site: Site, inst: &Inst) {
        match inst {
            Inst::Copy { dst, src }
            | Inst::Unary { dst, src, .. }
            | Inst::Conv { dst, src, .. } => {
                let v = self.value(i, src);
                self.set_reg(i, *dst, &v);
            }
            Inst::Binary { dst, a, b, .. } => {
                let mut v = self.value(i, a);
                v.extend(self.value(i, b));
                self.set_reg(i, *dst, &v);
            }
            Inst::Cmp { a, b, .. } => {
                let mut v = self.value(i, a);
                v.extend(self.value(i, b));
                self.read(i, &v);
            }
            Inst::AddrOf { dst, addr } => {
                let v = self.objects(i, addr);
                self.set_reg(i, *dst, &v);
            }
            Inst::Load { dst, addr, .. } => {
                let objs = self.objects(i, addr);
                self.read(i, &objs);
                let v = self.contents(&objs);
                self.set_reg(i, *dst, &v);
            }
            Inst::Store { addr, src, .. } => {
                let objs = self.objects(i, addr);
                let v = self.value(i, src);
                self.store(&objs, &v);
            }
            Inst::MemCopy { dst, src, .. } => {
                let from = self.objects(i, src);
                self.read(i, &from);
                let v = self.contents(&from);
                let to = self.objects(i, dst);
                self.store(&to, &v);
            }
            Inst::Call { func, args, dst } => {
                let j = self.callee(i, func.0, site);
                let f = self.insts[i].0;
                let passed: Set = args
                    .iter()
                    .flat_map(|a| match a {
                        Arg::Value(o) => self.value(i, o),
                        Arg::Mem(a) => self.contents(&self.objects(i, a)),
                    })
                    .collect();
                let globals = self.m.globals.len();
                if passed
                    .iter()
                    .any(|&o| (o as usize) < globals && self.m.globals[o as usize].readonly)
                {
                    self.data_targets.insert(func.0);
                    if self.bank[f] != 0 && self.bank[func.0] == 0 {
                        self.data_calls.insert(site);
                    }
                }
                let params = &self.m.fns[func.0].params;
                for (arg, param) in args.iter().zip(params) {
                    match (arg, param) {
                        (Arg::Value(o), Param::Reg(r)) => {
                            let v = self.value(i, o);
                            self.set_reg(j, *r, &v);
                        }
                        (Arg::Value(o), Param::Scalar(s, _)) => {
                            let v = self.value(i, o);
                            let slot = Set::from([self.first_slot[j] + s.0]);
                            self.store(&slot, &v);
                        }
                        (Arg::Mem(a), Param::Mem(s)) => {
                            let from = self.objects(i, a);
                            self.read(i, &from);
                            let v = self.contents(&from);
                            let slot = Set::from([self.first_slot[j] + s.0]);
                            self.store(&slot, &v);
                        }
                        _ => unreachable!("the IR verifier checks argument kinds"),
                    }
                }
                match dst {
                    Some(Dest::Reg(r)) => {
                        let v = self.rets[j].clone();
                        self.set_reg(i, *r, &v);
                    }
                    Some(Dest::Mem(a)) => {
                        let ret = self.first_slot[j] + self.m.fns[func.0].slots.len() as u32;
                        let v = self.mem[ret as usize].clone();
                        let to = self.objects(i, a);
                        self.store(&to, &v);
                    }
                    None => {}
                }
            }
            Inst::MemSet { .. }
            | Inst::Halt
            | Inst::SetIme(_)
            | Inst::OamDma(_)
            | Inst::Save
            | Inst::Pos(_) => {}
        }
    }

    fn term(&mut self, i: usize, term: &Term) {
        match term {
            Term::Return(Some(RetVal::Value(o))) => {
                let v = self.value(i, o);
                grow(&mut self.rets[i], &v, &mut self.changed);
            }
            Term::Return(Some(RetVal::Mem(a))) => {
                let from = self.objects(i, a);
                self.read(i, &from);
                let v = self.contents(&from);
                let f = self.insts[i].0;
                let ret = self.first_slot[i] + self.m.fns[f].slots.len() as u32;
                self.store(&Set::from([ret]), &v);
            }
            _ => {}
        }
    }
}

/// What reads read-only data.
pub(crate) struct Reads {
    /// Per global: each context that reads it (only read-only data counts), with a function
    /// that does.
    pub by: Vec<BTreeMap<Ctx, usize>>,
    /// The data calls: calls from banked code to bank 0 that pass addresses of read-only data.
    pub data_calls: BTreeSet<Site>,
    /// The functions any call passes addresses of read-only data.
    pub data_targets: BTreeSet<usize>,
}

/// What reads read-only data, given each function's bank and the banks data calls map.
pub(crate) fn reads(m: &Module, main: usize, bank: &[u16], sites: &BTreeMap<Site, u16>) -> Reads {
    let ctx = contexts(m, main, bank, sites);
    let mut insts = Vec::new();
    let mut inst_of = HashMap::new();
    let mut first_slot = Vec::new();
    let mut objects = m.globals.len() as u32;
    for (f, cs) in ctx.iter().enumerate() {
        for &c in cs {
            inst_of.insert((f, c), insts.len());
            insts.push((f, c));
            first_slot.push(objects);
            objects += m.fns[f].slots.len() as u32 + 1;
        }
    }
    let mut mem = vec![Set::new(); objects as usize];
    for (g, global) in m.globals.iter().enumerate() {
        if let Some(init) = &global.init {
            mem[g].extend(init.relocs.iter().map(|r| r.1.0 as u32));
        }
    }
    let mut flow = Flow {
        m,
        bank,
        sites,
        data_calls: BTreeSet::new(),
        data_targets: BTreeSet::new(),
        regs: insts
            .iter()
            .map(|&(f, _)| vec![Set::new(); m.fns[f].vregs.len()])
            .collect(),
        rets: vec![Set::new(); insts.len()],
        insts,
        inst_of,
        first_slot,
        mem,
        reads: vec![BTreeMap::new(); m.globals.len()],
        changed: true,
    };
    while flow.changed {
        flow.changed = false;
        for i in 0..flow.insts.len() {
            let f = flow.insts[i].0;
            for (b, block) in m.fns[f].blocks.iter().enumerate() {
                for (k, inst) in block.insts.iter().enumerate() {
                    flow.inst(i, (f, b, k), inst);
                }
                flow.term(i, &block.term);
            }
        }
    }
    Reads {
        by: flow.reads,
        data_calls: flow.data_calls,
        data_targets: flow.data_targets,
    }
}

/// What the packer needs to know.
pub(crate) struct Request<'a> {
    pub m: &'a Module,
    pub live: &'a [bool],
    pub main: usize,
    /// Per function: bytes of code, at most.
    pub code: &'a [u32],
    /// Per function: how often each block runs ([`crate::freq::weights`]), which weighs its
    /// calls.
    pub weights: &'a [Vec<u64>],
    /// Per global: bytes of read-only data in ROM, 0 for none.
    pub data: &'a [u32],
    /// Other data any bank can hold, read only at startup: the RAM images.
    pub floating: &'a [u32],
    /// Bytes bank 0 needs for the header, startup code, runtime routines, and interrupt entries.
    pub fixed: u32,
    /// Bytes per trampoline.
    pub stub: u32,
    /// For tests: each function in a bank of its own, from this bank up.
    pub spread: Option<u16>,
    /// The most banks the cartridge can have.
    pub max_banks: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Placement {
    pub fns: Vec<u16>,
    pub data: Vec<u16>,
    pub floating: Vec<u16>,
    /// The trampolines: each function and the bank it maps. A function code in another bank
    /// calls (or `main`, not in bank 0) maps its own; a function in bank 0 that data calls
    /// reach maps their data's.
    pub stubs: Vec<(usize, u16)>,
    /// The data calls that map a bank other than their caller's, and the bank.
    pub sites: BTreeMap<Site, u16>,
    /// Bytes used per bank, at most.
    pub used: Vec<u32>,
}

/// Functions placed together: one, and those only it calls. Or a data call, placed with the
/// data it passes.
struct Unit {
    fns: Vec<usize>,
    site: Option<Site>,
    bank: u16,
    /// Banks it has been moved out of, which it does not go back to.
    left: BTreeSet<u16>,
    /// It is in bank 0 because several functions call it, until bank 0 runs out of room.
    shared: bool,
    /// It reads data `bank(n)` put in bank `n`, so it goes there too.
    pin: Option<u16>,
}

/// A global as people know it: by name, or for a constant the build copied, by the name of the
/// constant it copies.
fn shown(m: &Module, g: usize) -> String {
    let global = &m.globals[g];
    if !global.name.starts_with('.') {
        return format!("`{}`", global.name);
    }
    m.globals
        .iter()
        .find(|o| o.readonly && !o.name.starts_with('.') && o.init == global.init)
        .map_or("constant data".into(), |o| {
            format!("a copy of `{}`", o.name)
        })
}

/// The unit holding function `f`, if any.
fn unit_of_fn(units: &[Unit], f: usize) -> Option<usize> {
    units.iter().position(|u| u.fns.contains(&f))
}

fn kib(n: u32) -> String {
    format!("{} KiB", n.div_ceil(1024))
}

/// Places functions and data in banks so each bank fits, read-only data is read only with its
/// bank mapped, and trampolines are few: functions called only from one function stay with it,
/// and units that call each other often share a bank when one has room.
pub(crate) fn place(r: &Request) -> Result<Placement, String> {
    let m = r.m;
    let n = m.fns.len();
    let name = |f: usize| &m.fns[f].name;
    // Handlers, and everything they run, stay in bank 0.
    let mut handler_of = vec![None; n];
    for (h, func) in m.fns.iter().enumerate() {
        if func.interrupt.is_some() {
            for (f, runs) in m.reach(h).into_iter().enumerate() {
                if runs {
                    handler_of[f].get_or_insert(h);
                }
            }
        }
    }
    let mut fixed: Vec<Option<u16>> = vec![None; n];
    for f in 0..n {
        let want = m.fns[f].bank;
        if let Some(b) = want
            && u32::from(b) >= r.max_banks
        {
            return Err(format!(
                "`{}` asks for bank {b}, but the cartridge has at most {} banks",
                name(f),
                r.max_banks
            ));
        }
        fixed[f] = match (handler_of[f], want) {
            (Some(h), Some(b)) if b != 0 => {
                return Err(format!(
                    "`{}` runs in interrupt handler `{}`, so it must be in bank 0, not bank {b}",
                    name(f),
                    name(h)
                ));
            }
            (Some(_), _) => Some(0),
            (None, want) if !r.live[f] => want.or(Some(0)),
            (None, want) => want,
        };
    }
    for (g, global) in m.globals.iter().enumerate() {
        if let Some(b) = global.bank
            && u32::from(b) >= r.max_banks
            && r.data[g] > 0
        {
            return Err(format!(
                "`{}` asks for bank {b}, but the cartridge has at most {} banks",
                global.name, r.max_banks
            ));
        }
    }
    for (f, &code) in r.code.iter().enumerate().take(n) {
        if code > BANK_SIZE {
            return Err(format!(
                "`{}` is {} bytes of code, more than a bank holds ({})",
                name(f),
                code,
                kib(BANK_SIZE)
            ));
        }
    }
    let too_big = |what: String, size: u32| {
        format!(
            "{what} is {size} bytes, more than a bank holds ({})",
            kib(BANK_SIZE)
        )
    };
    for (g, &size) in r.data.iter().enumerate() {
        if size > BANK_SIZE {
            return Err(too_big(shown(m, g), size));
        }
    }
    for &size in r.floating {
        if size > BANK_SIZE {
            return Err(too_big("the initial values of RAM".into(), size));
        }
    }
    let callers = m.callers();
    let free = |f: usize| fixed[f].is_none();
    // Units: a function and the functions only it calls, unless each function is to have a bank
    // of its own.
    let mut root: Vec<usize> = (0..n).collect();
    if r.spread.is_none() {
        let find = |root: &[usize], mut f: usize| {
            while root[f] != f {
                f = root[f];
            }
            f
        };
        for (g, callers) in callers.iter().enumerate() {
            let live: Vec<usize> = callers.iter().copied().filter(|&c| r.live[c]).collect();
            if let [f] = live[..]
                && free(f)
                && free(g)
            {
                let (a, b) = (find(&root, f), find(&root, g));
                if a != b {
                    root[b] = a;
                }
            }
        }
        for f in 0..n {
            root[f] = find(&root, f);
        }
    }
    let unit = |fns: Vec<usize>, site: Option<Site>, bank: u16, shared: bool| Unit {
        fns,
        site,
        bank,
        left: BTreeSet::new(),
        shared,
        pin: None,
    };
    let mut units: Vec<Unit> = Vec::new();
    let mut unit_of = vec![usize::MAX; n];
    for f in (0..n).filter(|&f| free(f)) {
        let rt = root[f];
        if unit_of[rt] == usize::MAX {
            unit_of[rt] = units.len();
            // A function several others call goes in bank 0, where it runs with its callers'
            // banks: no trampolines to it, and it can read their data through its parameters.
            let callers = callers[rt].iter().filter(|&&c| r.live[c]).count();
            units.push(unit(
                Vec::new(),
                None,
                0,
                r.spread.is_none() && callers >= 2,
            ));
        }
        unit_of[f] = unit_of[rt];
        units[unit_of[f]].fns.push(f);
    }
    // Each unit in a bank of its own but the shared ones in bank 0, for weighing them.
    let pseudo = |units: &mut Vec<Unit>| -> Vec<u16> {
        let saved: Vec<u16> = units.iter().map(|u| u.bank).collect();
        for (i, u) in units.iter_mut().enumerate() {
            u.bank = match u.shared {
                true => 0,
                false => (r.max_banks as usize + i).min(u16::MAX as usize - 1) as u16,
            };
        }
        saved
    };
    let assemble = |units: &[Unit]| -> (Vec<u16>, BTreeMap<Site, u16>) {
        let mut bank: Vec<u16> = fixed.iter().map(|b| b.unwrap_or(0)).collect();
        let mut sites = BTreeMap::new();
        for u in units {
            for &f in &u.fns {
                bank[f] = u.bank;
            }
            if let Some(s) = u.site {
                sites.insert(s, u.bank);
            }
        }
        (bank, sites)
    };
    // A function handed addresses of read-only data goes in bank 0 on its own, to read
    // whatever bank each call maps. Then the data calls get units of their own, placed with the
    // data they pass.
    if !units.is_empty() && r.spread.is_none() {
        let saved = pseudo(&mut units);
        let (bank, sites) = assemble(&units);
        let targets = reads(m, r.main, &bank, &sites).data_targets;
        for (u, b) in units.iter_mut().zip(saved) {
            u.bank = b;
        }
        for f in targets.into_iter().filter(|&f| free(f)) {
            let i = units
                .iter()
                .position(|u| u.fns.contains(&f))
                .expect("free functions have units");
            if units[i].fns.len() == 1 {
                units[i].shared = true;
            } else {
                units[i].fns.retain(|&g| g != f);
                units.push(unit(vec![f], None, 0, true));
            }
        }
    }
    if !units.is_empty() {
        let saved = pseudo(&mut units);
        let (bank, sites) = assemble(&units);
        let found = reads(m, r.main, &bank, &sites).data_calls;
        for (u, b) in units.iter_mut().zip(saved) {
            u.bank = b;
        }
        for site in found {
            units.push(unit(Vec::new(), Some(site), 0, false));
        }
    }
    // How much each unit weighs with the data only it reads, and which units read data placed
    // with `bank(n)`.
    let weights = |units: &mut Vec<Unit>| -> Vec<u32> {
        let saved = pseudo(units);
        let (bank, sites) = assemble(units);
        let reads = reads(m, r.main, &bank, &sites).by;
        let mut w: Vec<u32> = units
            .iter()
            .map(|u| u.fns.iter().map(|&f| r.code[f]).sum())
            .collect();
        for (g, rd) in reads.iter().enumerate() {
            if let (Some(Ctx::Bank(b)), 1) = (rd.keys().next(), rd.len())
                && m.globals[g].bank.is_none()
                && let Some(i) = units.iter().position(|u| u.bank == *b && *b != 0)
            {
                w[i] += r.data[g];
            }
        }
        for u in units.iter_mut() {
            u.pin = None;
        }
        for (g, rd) in reads.iter().enumerate() {
            let Some(k) = m.globals[g].bank.filter(|&k| k != 0 && r.data[g] > 0) else {
                continue;
            };
            for c in rd.keys() {
                if let Some(u) = units
                    .iter_mut()
                    .find(|u| Ctx::Bank(u.bank) == *c && u.bank != 0)
                {
                    u.pin.get_or_insert(k);
                }
            }
        }
        for (u, b) in units.iter_mut().zip(saved) {
            u.bank = b;
        }
        w
    };
    let mut weight = weights(&mut units);
    // A unit too big for a bank splits into its functions.
    if r.spread.is_none() {
        let mut i = 0;
        while i < units.len() {
            if weight[i] > BANK_SIZE && units[i].fns.len() > 1 && !units[i].shared {
                let fns = std::mem::take(&mut units[i].fns);
                units[i].fns.push(fns[0]);
                for &f in &fns[1..] {
                    units.push(unit(vec![f], None, 0, false));
                }
                weight = weights(&mut units);
            } else {
                i += 1;
            }
        }
    }
    let mut fill: BTreeMap<u16, u32> = BTreeMap::new();
    for (f, b) in fixed.iter().enumerate() {
        if let Some(b) = *b
            && b != 0
        {
            *fill.entry(b).or_default() += r.code[f];
        }
    }
    // The first bank with room, or else the first empty one.
    let first_fit = |fill: &BTreeMap<u16, u32>, w: u32, skip: &BTreeSet<u16>| -> u16 {
        (1..=u16::MAX)
            .find(|b| {
                let f = fill.get(b).copied().unwrap_or(0);
                !skip.contains(b) && (f + w <= BANK_SIZE || f == 0)
            })
            .expect("some bank is empty")
    };
    if let Some(first) = r.spread {
        for (i, u) in units.iter_mut().enumerate() {
            u.bank = first + i as u16;
        }
    } else {
        // Functions first, biggest first; then each data call with its caller when there is
        // room, so it maps nothing.
        let mut order: Vec<usize> = (0..units.len()).filter(|&i| !units[i].shared).collect();
        order.sort_by_key(|&i| {
            (
                units[i].site.is_some(),
                units[i].pin.is_none(),
                std::cmp::Reverse(weight[i]),
            )
        });
        // How often each pair of units calls between them.
        let mut traffic: BTreeMap<(usize, usize), u64> = BTreeMap::new();
        for f in (0..n).filter(|&f| r.live[f] && free(f)) {
            let u = unit_of_fn(&units, f);
            for ((_, b, _), g) in calls(m, f) {
                if let Some(v) = unit_of_fn(&units, g).filter(|&v| Some(v) != u)
                    && let Some(u) = u
                {
                    let w = r.weights[f][b].max(1);
                    let e = traffic.entry((u.min(v), u.max(v))).or_default();
                    *e = e.saturating_add(w);
                }
            }
        }
        for i in order {
            let home = units[i].site.map(|(f, _, _)| {
                fixed[f].unwrap_or_else(|| {
                    units
                        .iter()
                        .find(|u| u.fns.contains(&f))
                        .map_or(0, |u| u.bank)
                })
            });
            let b = match (units[i].pin, home) {
                (Some(k), _) => k,
                (None, Some(h))
                    if h != 0 && fill.get(&h).copied().unwrap_or(0) + weight[i] <= BANK_SIZE =>
                {
                    h
                }
                _ => {
                    // The bank with room whose units it calls, or is called by, most.
                    let mut with: BTreeMap<u16, u64> = BTreeMap::new();
                    for (&(u, v), &w) in &traffic {
                        let other = match (u == i, v == i) {
                            (true, _) => v,
                            (_, true) => u,
                            _ => continue,
                        };
                        let k = units[other].bank;
                        if k != 0 && !units[other].shared && units[other].site.is_none() {
                            *with.entry(k).or_default() += w;
                        }
                    }
                    with.into_iter()
                        .filter(|&(k, _)| {
                            fill.get(&k).copied().unwrap_or(0) + weight[i] <= BANK_SIZE
                        })
                        .max_by_key(|&(k, w)| (w, std::cmp::Reverse(k)))
                        .map_or_else(|| first_fit(&fill, weight[i], &BTreeSet::new()), |(k, _)| k)
                }
            };
            units[i].bank = b;
            *fill.entry(b).or_default() += weight[i];
        }
    }
    let mut data_bank0 = vec![false; m.globals.len()];
    for _ in 0..100_000 {
        let (bank, all_sites) = assemble(&units);
        let reads = reads(m, r.main, &bank, &all_sites).by;
        let mut data = vec![0u16; m.globals.len()];
        for (g, global) in m.globals.iter().enumerate() {
            if r.data[g] == 0 {
                continue;
            }
            let rd = &reads[g];
            data[g] = match global.bank {
                Some(b) => {
                    for (c, &f) in rd {
                        if b != 0 && *c != Ctx::Bank(b) {
                            let when = match c {
                                Ctx::Bank(k) => format!("while bank {k} is mapped"),
                                Ctx::Any => {
                                    "in an interrupt handler, while any bank can be mapped".into()
                                }
                            };
                            return Err(format!(
                                "`{}` is in bank {b}, but `{}` reads it {when}",
                                global.name,
                                name(f)
                            ));
                        }
                    }
                    b
                }
                None if data_bank0[g] => 0,
                None => match (rd.len(), rd.keys().next()) {
                    // Nothing reads it: put it anywhere with room, as with the RAM images.
                    (0, _) => u16::MAX,
                    (1, Some(Ctx::Bank(b))) => *b,
                    _ => 0,
                },
            };
        }
        // The data calls that map a bank: to a function in bank 0, from another bank.
        let sites: BTreeMap<Site, u16> = all_sites
            .into_iter()
            .filter(|&((f, b, i), k)| {
                let Inst::Call { func, .. } = &m.fns[f].blocks[b].insts[i] else {
                    unreachable!("a site is a call")
                };
                bank[func.0] == 0 && bank[f] != 0 && k != bank[f]
            })
            .collect();
        let mut stubs: BTreeSet<(usize, u16)> = (0..n)
            .filter(|&f| {
                r.live[f]
                    && bank[f] != 0
                    && (f == r.main || callers[f].iter().any(|&c| r.live[c] && bank[c] != bank[f]))
            })
            .map(|f| (f, bank[f]))
            .collect();
        for (&(f, b, i), &k) in &sites {
            if let Inst::Call { func, .. } = &m.fns[f].blocks[b].insts[i] {
                stubs.insert((func.0, k));
            }
        }
        let stubs: Vec<(usize, u16)> = stubs.into_iter().collect();
        let mut used: BTreeMap<u16, u32> = BTreeMap::new();
        *used.entry(0).or_default() += r.fixed + r.stub * stubs.len() as u32;
        for (f, &b) in bank.iter().enumerate() {
            *used.entry(b).or_default() += r.code[f];
        }
        for (g, &b) in data.iter().enumerate() {
            if b != u16::MAX {
                *used.entry(b).or_default() += r.data[g];
            }
        }
        let over = used
            .iter()
            .find(|&(_, &u)| u > BANK_SIZE)
            .map(|(&b, &u)| (b, u));
        let Some((b, u)) = over else {
            // Unread data and the RAM images go wherever there is room, biggest first, in a
            // bank other than 0 when one has room.
            let mut rest: Vec<(u32, bool, usize)> = (0..m.globals.len())
                .filter(|&g| data[g] == u16::MAX)
                .map(|g| (r.data[g], true, g))
                .chain(r.floating.iter().enumerate().map(|(i, &s)| (s, false, i)))
                .collect();
            rest.sort_by_key(|x| (std::cmp::Reverse(x.0), x.1, x.2));
            let mut floating = vec![0u16; r.floating.len()];
            for (size, is_data, i) in rest {
                let b = (1..=u16::MAX)
                    .find(|b| used.get(b).copied().unwrap_or(0) + size <= BANK_SIZE)
                    .expect("some bank is empty");
                *used.entry(b).or_default() += size;
                if is_data {
                    data[i] = b;
                } else {
                    floating[i] = b;
                }
            }
            let count = used.keys().max().copied().unwrap_or(0) as usize + 1;
            if count as u32 > r.max_banks {
                return Err(format!(
                    "the program needs {count} banks ({}), but the cartridge has at most {}",
                    kib(count as u32 * BANK_SIZE),
                    r.max_banks
                ));
            }
            let used = (0..count as u16)
                .map(|b| used.get(&b).copied().unwrap_or(0))
                .collect();
            return Ok(Placement {
                fns: bank,
                data,
                floating,
                stubs,
                sites,
                used,
            });
        };
        let code_of = |u: &Unit| u.fns.iter().map(|&f| r.code[f]).sum::<u32>();
        if b == 0
            && let Some(i) = (0..units.len())
                .filter(|&i| units[i].shared)
                .max_by_key(|&i| (code_of(&units[i]), std::cmp::Reverse(i)))
        {
            // The biggest shared unit makes room in bank 0.
            units[i].shared = false;
            units[i].bank = first_fit(&used, weight[i], &BTreeSet::new());
            continue;
        }
        if b == 0 {
            // Bank 0 is too full: its read-only data is read with several banks mapped, or in
            // handlers, or it holds the program's fixed parts.
            let mut parts: Vec<(u32, String)> = (0..m.globals.len())
                .filter(|&g| data[g] == 0 && r.data[g] > 0)
                .map(|g| (r.data[g], shown(m, g)))
                .chain(
                    (0..n)
                        .filter(|&f| bank[f] == 0 && r.code[f] > 0)
                        .map(|f| (r.code[f], format!("`{}`", name(f)))),
                )
                .collect();
            parts.sort_by_key(|p| std::cmp::Reverse(p.0));
            let list: Vec<String> = parts
                .iter()
                .take(5)
                .map(|(s, p)| format!("{p} ({s} bytes)"))
                .collect();
            return Err(format!(
                "bank 0 needs {u} bytes, but holds {BANK_SIZE}; the most in it: {}. Code sees \
                 bank 0 and one other bank at a time, so read-only data lands in bank 0 when \
                 the bank of the code reading it is full, when code in several banks reads it, \
                 or when an interrupt handler does; read big tables from separate functions",
                list.join(", ")
            ));
        }
        // Another bank is too full: move a unit out, split one, or send data to bank 0.
        let here: Vec<usize> = (0..units.len())
            .filter(|&i| units[i].bank == b && units[i].pin.is_none())
            .collect();
        if here.len() >= 2 {
            let i = *here
                .iter()
                .max_by_key(|&&i| (weight[i], std::cmp::Reverse(i)))
                .expect("two units");
            let mut skip = units[i].left.clone();
            skip.insert(b);
            let to = first_fit(&used, weight[i], &skip);
            units[i].left.insert(b);
            units[i].bank = to;
            continue;
        }
        if let [i] = here[..]
            && units[i].fns.len() > 1
        {
            let fns = std::mem::take(&mut units[i].fns);
            units[i].fns.push(fns[0]);
            for &f in &fns[1..] {
                units.push(unit(vec![f], None, b, false));
            }
            weight = weights(&mut units);
            continue;
        }
        let biggest = (0..m.globals.len())
            .filter(|&g| data[g] == b && m.globals[g].bank.is_none())
            .max_by_key(|&g| (r.data[g], std::cmp::Reverse(g)));
        match biggest {
            Some(g) => data_bank0[g] = true,
            None => {
                return Err(format!(
                    "bank {b} needs {u} bytes, but holds {BANK_SIZE}: the functions and data \
                     placed there with `bank({b})` do not fit"
                ));
            }
        }
    }
    unreachable!("each round moves something for good")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::load::load_mem;

    fn module(src: &str) -> Module {
        let (files, diags) = load_mem(&[("main.spk", src)]);
        assert!(diags.is_empty(), "{diags:?}");
        let (program, diags) = crate::sema::check(&files);
        assert!(diags.is_empty(), "{diags:?}");
        crate::build::build(&files, &program)
    }

    /// Who reads each read-only global, by its data (constants the build copied included),
    /// with every function in the bank its name ends with (`f3` in bank 3), others in bank 0.
    fn reads_of(src: &str) -> BTreeMap<Vec<u8>, BTreeSet<Ctx>> {
        let m = module(src);
        let bank: Vec<u16> = m
            .fns
            .iter()
            .map(|f| {
                f.name
                    .trim_start_matches(|c: char| !c.is_ascii_digit())
                    .parse()
                    .unwrap_or(0)
            })
            .collect();
        let main = m.fn_named("main").unwrap().0;
        let mut out: BTreeMap<Vec<u8>, BTreeSet<Ctx>> = BTreeMap::new();
        for (r, g) in reads(&m, main, &bank, &BTreeMap::new())
            .by
            .into_iter()
            .zip(&m.globals)
        {
            if g.readonly {
                let data = g.init.as_ref().unwrap().bytes.clone();
                out.entry(data).or_default().extend(r.into_keys());
            }
        }
        out
    }

    fn ctxs(r: &BTreeMap<Vec<u8>, BTreeSet<Ctx>>, data: &[u8]) -> Vec<Ctx> {
        r[data].iter().copied().collect()
    }

    #[test]
    fn reads_follow_slices_through_calls_and_memory() {
        let r = reads_of(
            "const u8 A[3] = {1, 2, 3};
             const u8 B[3] = {4, 5, 6};
             const u8 C[2] = {7, 8};
             struct S { u8 a; u8 b; }
             const S D = {1, 2};
             u8 sum(const u8 s[], u8 i) { return s[i] + s[0]; }
             u8 pass(const u8 s[], u8 i) { return sum(s, i); }
             u8 f2(u8 i) { return sum(A, i) + pass(C, i); }
             u8 f3(u8 i) { S s = D; return sum(B, i) + pass(A, i) + s.b; }
             void main() { f2(1); f3(1); }",
        );
        assert_eq!(ctxs(&r, &[1, 2, 3]), [Ctx::Bank(2), Ctx::Bank(3)]);
        assert_eq!(
            ctxs(&r, &[4, 5, 6]),
            [Ctx::Bank(3)],
            "`sum` runs with bank 3 mapped"
        );
        assert_eq!(ctxs(&r, &[7, 8]), [Ctx::Bank(2)], "through `pass` too");
        assert_eq!(ctxs(&r, &[1, 2]), [Ctx::Bank(3)]);
    }

    #[test]
    fn pointers_through_memory_and_results() {
        let r = reads_of(
            "const u8 T[4] = {1, 2, 3, 4};
             const u8 U[4] = {5, 6, 7, 8};
             struct Box { u8* p; }
             u8 g = 1;
             u8* keep = &g;
             Box b = {&g};
             u8* get5() { return keep; }
             u8 read6(const u8 s[], u8 i) { b.p = get5(); return s[i] + *b.p; }
             u8 f7(u8 i) { return read6(T, i); }
             void main() { f7(1); u8 c[4] = U; g = c[g]; }",
        );
        assert_eq!(
            ctxs(&r, &[1, 2, 3, 4]),
            [Ctx::Bank(6)],
            "`read6` has a bank of its own"
        );
        assert_eq!(
            ctxs(&r, &[5, 6, 7, 8]),
            [Ctx::Bank(1)],
            "main runs with bank 1 mapped"
        );
    }

    #[test]
    fn handlers_read_with_any_bank() {
        let r = reads_of(
            "const u8 A[2] = {1, 2};
             u8 x;
             interrupt(vblank) void v() { x = A[x]; }
             void main() {}",
        );
        assert_eq!(ctxs(&r, &[1, 2]), [Ctx::Any]);
    }

    fn request<'a>(
        m: &'a Module,
        live: &'a [bool],
        code: &'a [u32],
        data: &'a [u32],
    ) -> Request<'a> {
        Request {
            m,
            live,
            main: m.fn_named("main").unwrap().0,
            code,
            weights: Box::leak(
                m.fns
                    .iter()
                    .map(|f| crate::freq::weights(f, None))
                    .collect::<Vec<_>>()
                    .into_boxed_slice(),
            ),
            data,
            floating: &[],
            fixed: 1000,
            stub: 8,
            spread: None,
            max_banks: 512,
        }
    }

    #[test]
    fn units_that_call_often_share_a_bank() {
        let m = module(
            "u8 g;
             void x1() { g += 1; }
             void x2() { g += 2; }
             void x3() { g += 3; }
             void x4() { g += 4; }
             void main() { x1(); x2(); x3(); for (u8 i = 0; i < 9; i++) { x4(); } }",
        );
        let live = vec![true; m.fns.len()];
        let f = |n: &str| m.fn_named(n).unwrap().0;
        let mut code = vec![100; m.fns.len()];
        for x in ["x1", "x2", "x3", "x4"] {
            code[f(x)] = 6000;
        }
        let data = vec![0; m.globals.len()];
        let p = place(&request(&m, &live, &code, &data)).unwrap();
        let banks: Vec<u16> = ["x1", "x2", "x3", "x4"].map(|x| p.fns[f(x)]).to_vec();
        assert_eq!(banks, [1, 1, 2, 2], "biggest first, first fit");
        assert_eq!(p.fns[f("main")], 2, "with x4, which it calls in a loop");
    }

    #[test]
    fn packs_units_with_their_data() {
        let m = module(
            "const u8 BIG1[10] = {}; const u8 BIG2[10] = {}; const u8 SHARED[2] = {1, 2};
             u8 helper(u8 i) { return SHARED[i]; }
             u8 level1(u8 i) { return BIG1[i] + helper(0); }
             u8 level2(u8 i) { return BIG2[i] + helper(1); }
             u8 inner() { return 1; }
             u8 level3() { return inner(); }
             interrupt(vblank) void v() {}
             void main() { level1(1); level2(2); level3(); }",
        );
        let live = vec![true; m.fns.len()];
        let f = |n: &str| m.fn_named(n).unwrap().0;
        let g = |n: &str| m.global_named(n).unwrap().0;
        let mut code = vec![100; m.fns.len()];
        code[f("level1")] = 9000;
        code[f("level2")] = 9000;
        let mut data = vec![0; m.globals.len()];
        data[g("BIG1")] = 7000;
        data[g("BIG2")] = 7000;
        data[g("SHARED")] = 2;
        let p = place(&request(&m, &live, &code, &data)).unwrap();
        let (l1, l2) = (p.fns[f("level1")], p.fns[f("level2")]);
        assert!(l1 != 0 && l2 != 0 && l1 != l2);
        assert_eq!(p.data[g("BIG1")], l1);
        assert_eq!(p.data[g("BIG2")], l2);
        assert_eq!(p.fns[f("v")], 0, "handlers stay in bank 0");
        assert_eq!(
            p.fns[f("inner")],
            p.fns[f("level3")],
            "only level3 calls inner"
        );
        let h = p.fns[f("helper")];
        if h == 0 {
            assert_eq!(p.data[g("SHARED")], 0, "read with two banks mapped");
        } else {
            assert_eq!(p.data[g("SHARED")], h);
        }
        assert_eq!(h, 0, "two functions call helper");
        assert!(p.used.iter().all(|&u| u <= BANK_SIZE));
        for (g, callers) in m.callers().iter().enumerate() {
            let far =
                p.fns[g] != 0 && (g == f("main") || callers.iter().any(|&c| p.fns[c] != p.fns[g]));
            assert_eq!(p.stubs.contains(&(g, p.fns[g])), far, "{}", m.fns[g].name);
        }
    }

    #[test]
    fn placement_errors() {
        let m = module(
            "bank(3) const u8 T[2] = {1, 2};
             bank(2) u8 f(u8 i) { return T[i]; }
             void main() { f(1); }",
        );
        let live = vec![true; m.fns.len()];
        let code = vec![10; m.fns.len()];
        let data = vec![2; m.globals.len()];
        assert_eq!(
            place(&request(&m, &live, &code, &data)).unwrap_err(),
            "`T` is in bank 3, but `f` reads it while bank 2 is mapped"
        );
        let m = module("bank(2) void f() {} interrupt(vblank) void v() { f(); } void main() {}");
        let live = vec![true; m.fns.len()];
        let code = vec![10; m.fns.len()];
        assert_eq!(
            place(&request(&m, &live, &code, &[])).unwrap_err(),
            "`f` runs in interrupt handler `v`, so it must be in bank 0, not bank 2"
        );
        let m = module("const u8 T[2] = {1, 2}; void main() {}");
        let live = vec![true];
        let mut r = request(&m, &live, &[10], &[20000]);
        assert_eq!(
            place(&r).unwrap_err(),
            "`T` is 20000 bytes, more than a bank holds (16 KiB)"
        );
        r.data = &[100];
        r.fixed = 17000;
        assert!(
            place(&r)
                .unwrap_err()
                .starts_with("bank 0 needs 17008 bytes, but holds 16384")
        );
    }

    #[test]
    fn spread_gives_each_function_a_bank() {
        let m = module("u8 a() { return 1; } u8 b() { return a(); } void main() { b(); }");
        let live = vec![true; 3];
        let mut r = request(&m, &live, &[10, 10, 10], &[]);
        r.spread = Some(1);
        let p = place(&r).unwrap();
        let mut banks = p.fns.clone();
        banks.sort();
        assert_eq!(banks, [1, 2, 3]);
        let stubs: Vec<usize> = p.stubs.iter().map(|s| s.0).collect();
        assert_eq!(stubs, [0, 1, 2]);
    }
}
