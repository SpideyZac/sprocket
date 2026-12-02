//! Builds the mid-level IR from a checked program. Expects a program sema accepted without errors.
//!
//! Evaluation is left to right: operands, arguments, and an assignment's target before its value.

use std::collections::{HashMap, HashSet};

use crate::ast::{self, BinOp, Expr, ExprKind, StmtKind, UnaryOp};
use crate::ir::*;
use crate::load::SourceFile;
use crate::sema::{Builtin, Const, ExprInfo, Program, Res, Ty};

pub fn build(files: &[SourceFile], program: &Program) -> Module {
    let mut decls = Vec::new();
    let mut global_decls = Vec::new();
    for (file, source) in files.iter().enumerate() {
        for item in &source.module.items {
            match &item.kind {
                ast::ItemKind::Fn(f) => decls.push((file, f)),
                ast::ItemKind::Global(g) => global_decls.push(g),
                _ => {}
            }
        }
    }
    let mut b = Builder {
        program,
        globals: Vec::new(),
        rom: HashMap::new(),
    };
    for (g, decl) in program.globals.iter().zip(&global_decls) {
        debug_assert_eq!(g.name, decl.name.name);
        let init = g.init.as_ref().map(|c| {
            let mut data = Data::default();
            b.encode(&g.ty, c, &mut data);
            data
        });
        let size = b.size(&g.ty);
        b.globals.push(Global {
            name: g.name.clone(),
            size,
            init,
            addr: g.addr,
            readonly: g.is_const,
            dma_source: g.dma_source,
            fast: g.fast,
            sram: g.sram,
            bank: g.bank,
            file: g.file,
        });
    }
    let fns = decls
        .iter()
        .enumerate()
        .map(|(id, (file, decl))| FnBuilder::new(&mut b, *file, id, decl).run(decl))
        .collect();
    Module {
        globals: b.globals,
        fns,
    }
}

struct Builder<'a> {
    program: &'a Program,
    globals: Vec<Global>,
    /// Read-only data already added, so equal constants share one global.
    rom: HashMap<Data, GlobalId>,
}

impl Builder<'_> {
    fn width(&self, ty: &Ty) -> Width {
        match ty {
            Ty::U8 | Ty::I8 | Ty::Bool | Ty::Enum(_) => Width::W8,
            Ty::Fix(i, f) if i + f == 8 => Width::W8,
            Ty::Bits(id) if self.program.bits[*id].backing == Ty::U8 => Width::W8,
            _ => Width::W16,
        }
    }

    fn size(&self, ty: &Ty) -> u16 {
        match ty {
            Ty::U8 | Ty::I8 | Ty::Bool | Ty::Enum(_) => 1,
            Ty::Bits(_) => self.width(ty).bytes(),
            Ty::Fix(i, f) => u16::from(i + f) / 8,
            Ty::U16 | Ty::I16 | Ty::Ptr(..) => 2,
            Ty::Slice(..) => 4,
            Ty::Array(el, n) => self.size(el) * n,
            Ty::Struct(id) => self.program.structs[*id]
                .fields
                .iter()
                .map(|(_, t)| self.size(t))
                .sum(),
            Ty::Void | Ty::IntLit | Ty::Error => 0,
        }
    }

    fn field_offset(&self, id: usize, name: &str) -> (u16, Ty) {
        let mut offset = 0;
        for (n, ty) in &self.program.structs[id].fields {
            if n == name {
                return (offset, ty.clone());
            }
            offset += self.size(ty);
        }
        unreachable!("sema checked field `{name}`")
    }

    fn encode(&self, ty: &Ty, c: &Const, out: &mut Data) {
        match (ty, c) {
            (Ty::Array(el, _), Const::List(items)) => {
                for item in items {
                    self.encode(el, item, out);
                }
            }
            (Ty::Struct(id), Const::List(items)) => {
                for ((_, fty), item) in self.program.structs[*id].fields.iter().zip(items) {
                    self.encode(fty, item, out);
                }
            }
            (_, Const::Addr { global, offset }) => {
                out.relocs
                    .push((out.bytes.len() as u16, GlobalId(*global), *offset));
                out.bytes.extend([0, 0]);
            }
            (_, Const::Int(v)) => {
                let v = *v as u16;
                out.bytes.push(v as u8);
                if self.width(ty) == Width::W16 {
                    out.bytes.push((v >> 8) as u8);
                }
            }
            (_, Const::List(_)) => unreachable!("list constant for a scalar"),
        }
    }

    /// Read-only data, shared by every file that needs the same bytes; `file` is the first.
    fn rom_data(&mut self, data: Data, file: usize) -> GlobalId {
        if let Some(&g) = self.rom.get(&data) {
            return g;
        }
        let g = GlobalId(self.globals.len());
        self.globals.push(Global {
            name: format!(".rom{}", g.0),
            size: data.bytes.len() as u16,
            init: Some(data.clone()),
            addr: None,
            readonly: true,
            dma_source: false,
            fast: false,
            sram: false,
            bank: None,
            file,
        });
        self.rom.insert(data, g);
        g
    }
}

fn is_signed(ty: &Ty) -> bool {
    matches!(ty, Ty::I8 | Ty::I16 | Ty::Fix(..))
}

fn is_agg(ty: &Ty) -> bool {
    matches!(ty, Ty::Array(..) | Ty::Struct(_) | Ty::Slice(..))
}

fn frac(ty: &Ty) -> u8 {
    match ty {
        Ty::Fix(_, f) => *f,
        _ => 0,
    }
}

#[derive(Clone, Copy)]
enum Place {
    Reg(VReg),
    Mem(Addr, bool),
    /// Bits `pos..pos + len` of a value of the `bits` type `backing`.
    Field {
        whole: Whole,
        backing: usize,
        pos: u8,
        len: u8,
    },
}

#[derive(Clone, Copy)]
enum Whole {
    Reg(VReg),
    Mem(Addr, bool),
}

impl Whole {
    fn place(self) -> Place {
        match self {
            Whole::Reg(r) => Place::Reg(r),
            Whole::Mem(a, v) => Place::Mem(a, v),
        }
    }
}

fn unsigned(w: Width) -> Ty {
    match w {
        Width::W8 => Ty::U8,
        Width::W16 => Ty::U16,
    }
}

struct Loop {
    brk: BlockId,
    /// `None` for a `switch`, which `continue` passes through.
    cont: Option<BlockId>,
}

struct FnBuilder<'a, 'b> {
    b: &'a mut Builder<'b>,
    program: &'b Program,
    file: usize,
    id: usize,
    locals: Vec<Place>,
    next_local: usize,
    /// Locals whose address is taken, so they live in memory.
    in_memory: HashSet<usize>,
    loops: Vec<Loop>,
    vregs: Vec<Width>,
    slots: Vec<u16>,
    blocks: Vec<(Vec<Inst>, Option<Term>)>,
    cur: BlockId,
    vars: Vec<Var>,
    /// Where the innermost enclosing scope ends in the source.
    scope_end: Vec<u32>,
}

impl<'a, 'b> FnBuilder<'a, 'b> {
    fn new(b: &'a mut Builder<'b>, file: usize, id: usize, decl: &ast::FnDecl) -> Self {
        let program = b.program;
        let mut fb = FnBuilder {
            b,
            program,
            file,
            id,
            locals: Vec::new(),
            next_local: 0,
            in_memory: HashSet::new(),
            loops: Vec::new(),
            vregs: Vec::new(),
            slots: Vec::new(),
            blocks: vec![(Vec::new(), None)],
            cur: BlockId(0),
            vars: Vec::new(),
            scope_end: vec![decl.body.span.end as u32],
        };
        for stmt in &decl.body.stmts {
            fb.find_addr_taken_stmt(stmt);
        }
        fb
    }

    fn run(mut self, decl: &ast::FnDecl) -> Function {
        let info = &self.program.fns[self.id];
        debug_assert_eq!(info.name, decl.name.name);
        let mut params = Vec::new();
        for ty in &info.params {
            let i = self.next_local;
            params.push(match self.declare_local(i, decl.body.span.start) {
                Place::Reg(r) => Param::Reg(r),
                Place::Mem(
                    Addr {
                        base: Base::Slot(s),
                        ..
                    },
                    _,
                ) if is_agg(ty) => Param::Mem(s),
                Place::Mem(
                    Addr {
                        base: Base::Slot(s),
                        ..
                    },
                    _,
                ) => Param::Scalar(s, self.width(ty)),
                Place::Mem(..) | Place::Field { .. } => unreachable!("locals live in slots"),
            });
        }
        let ret = match &info.ret {
            Ty::Void => Ret::Void,
            t if is_agg(t) => Ret::Mem(self.b.size(t)),
            t => Ret::Value(self.width(t)),
        };
        for stmt in &decl.body.stmts {
            self.stmt(stmt);
        }
        if ret == Ret::Void {
            self.pos(decl.body.span.end.saturating_sub(1));
            self.terminate(Term::Return(None));
        }
        let blocks = self.reachable_blocks();
        Function {
            name: info.name.clone(),
            params,
            ret,
            vregs: self.vregs,
            slots: self.slots,
            blocks,
            interrupt: info.interrupt,
            hints: info.hints,
            budget: info.budget.clone(),
            bank: info.bank,
            file: self.file,
            vars: self.vars,
        }
    }

    /// Drops unreachable blocks and renumbers the rest.
    fn reachable_blocks(&mut self) -> Vec<Block> {
        let mut order = vec![BlockId(0)];
        let mut index = HashMap::from([(0u32, 0u32)]);
        let mut i = 0;
        while i < order.len() {
            let term = self.blocks[order[i].0 as usize]
                .1
                .as_ref()
                .expect("every reachable block is terminated");
            for t in term.succs() {
                if let std::collections::hash_map::Entry::Vacant(e) = index.entry(t.0) {
                    e.insert(order.len() as u32);
                    order.push(t);
                }
            }
            i += 1;
        }
        let remap = |b: BlockId| BlockId(index[&b.0]);
        order
            .iter()
            .map(|b| {
                let (insts, term) = std::mem::take(&mut self.blocks[b.0 as usize]);
                let term = match term.expect("checked above") {
                    Term::Jump(t) => Term::Jump(remap(t)),
                    Term::Branch { cond, then, els } => Term::Branch {
                        cond,
                        then: remap(then),
                        els: remap(els),
                    },
                    Term::Switch {
                        width,
                        value,
                        cases,
                        default,
                    } => Term::Switch {
                        width,
                        value,
                        cases: cases.into_iter().map(|(v, t)| (v, remap(t))).collect(),
                        default: remap(default),
                    },
                    t => t,
                };
                Block { insts, term }
            })
            .collect()
    }

    fn info(&self, e: &Expr) -> &'b ExprInfo {
        self.program.exprs[self.file][e.id.0 as usize]
            .as_ref()
            .expect("sema checked every evaluated expression")
    }

    /// The type of `e`'s value where it is used.
    fn final_ty(&self, e: &Expr) -> &'b Ty {
        let info = self.info(e);
        info.converted.as_ref().unwrap_or(&info.ty)
    }

    fn find_addr_taken_stmt(&mut self, stmt: &ast::Stmt) {
        let mut exprs = Vec::new();
        let mut stmts = vec![stmt];
        while let Some(s) = stmts.pop() {
            match &s.kind {
                StmtKind::Var(d) => exprs.extend(&d.init),
                StmtKind::Expr(e) => exprs.push(e),
                StmtKind::Assign { target, value, .. } => exprs.extend([target, value]),
                StmtKind::IncDec { target, .. } => exprs.push(target),
                StmtKind::If { cond, then, els } => {
                    exprs.push(cond);
                    stmts.push(then);
                    stmts.extend(els.as_deref());
                }
                StmtKind::While { cond, body } | StmtKind::DoWhile { body, cond } => {
                    exprs.push(cond);
                    stmts.push(body);
                }
                StmtKind::For {
                    init,
                    cond,
                    step,
                    body,
                } => {
                    stmts.extend(init.as_deref());
                    exprs.extend(cond);
                    stmts.extend(step.as_deref());
                    stmts.push(body);
                }
                StmtKind::Switch { scrutinee, cases } => {
                    exprs.push(scrutinee);
                    for case in cases {
                        stmts.extend(&case.body);
                    }
                }
                StmtKind::Return(v) => exprs.extend(v),
                StmtKind::Block(b) => stmts.extend(&b.stmts),
                StmtKind::Break | StmtKind::Continue | StmtKind::Error => {}
            }
        }
        while let Some(e) = exprs.pop() {
            match &e.kind {
                ExprKind::Unary(UnaryOp::AddrOf, x) => {
                    if let Some(i) = self.addr_root(x) {
                        self.in_memory.insert(i);
                    }
                    exprs.push(x);
                }
                ExprKind::Unary(_, x) | ExprKind::Cast(_, x) | ExprKind::Field(x, _) => {
                    exprs.push(x)
                }
                ExprKind::Binary(_, l, r) | ExprKind::Index(l, r) => exprs.extend([&**l, &**r]),
                ExprKind::Ternary(c, a, b) => exprs.extend([&**c, &**a, &**b]),
                ExprKind::Call(f, args) => {
                    exprs.push(f);
                    exprs.extend(args);
                }
                ExprKind::InitList(items) => exprs.extend(items),
                ExprKind::Designated(_, v) => exprs.push(v),
                _ => {}
            }
        }
    }

    /// The local a place expression is part of, unless it is reached through a pointer.
    fn addr_root(&self, e: &Expr) -> Option<usize> {
        match &e.kind {
            ExprKind::Name(_) => match self.program.exprs[self.file][e.id.0 as usize]
                .as_ref()?
                .res?
            {
                Res::Local(i) => Some(i),
                _ => None,
            },
            ExprKind::Field(base, _) | ExprKind::Index(base, _) => {
                let info = self.program.exprs[self.file][base.id.0 as usize].as_ref()?;
                if is_agg(&info.ty) {
                    self.addr_root(base)
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    /// Declares local `i`, in scope from `from` to the end of the enclosing scope.
    fn declare_local(&mut self, i: usize, from: usize) -> Place {
        debug_assert_eq!(i, self.locals.len());
        self.next_local += 1;
        let ty = &self.program.fns[self.id].locals[i].ty;
        let place = if is_agg(ty) || self.in_memory.contains(&i) {
            let size = self.b.size(ty);
            Place::Mem(self.slot(size), false)
        } else {
            Place::Reg(self.vreg(self.width(ty)))
        };
        let home = match place {
            Place::Reg(r) => VarHome::Reg(r),
            Place::Mem(
                Addr {
                    base: Base::Slot(s),
                    ..
                },
                _,
            ) => VarHome::Slot(s),
            Place::Mem(..) | Place::Field { .. } => unreachable!("locals live in slots"),
        };
        let end = *self.scope_end.last().expect("a function scope");
        self.vars.push(Var {
            local: i,
            home,
            scope: from as u32..end,
        });
        self.locals.push(place);
        place
    }

    fn width(&self, ty: &Ty) -> Width {
        self.b.width(ty)
    }

    fn vreg(&mut self, w: Width) -> VReg {
        self.vregs.push(w);
        VReg(self.vregs.len() as u32 - 1)
    }

    fn slot(&mut self, size: u16) -> Addr {
        self.slots.push(size);
        Addr {
            base: Base::Slot(SlotId(self.slots.len() as u32 - 1)),
            offset: 0,
        }
    }

    /// A register loaded from plain memory.
    fn load(&mut self, addr: Addr, width: Width) -> VReg {
        let dst = self.vreg(width);
        self.emit(Inst::Load {
            dst,
            addr,
            volatile: false,
        });
        dst
    }

    /// A slice argument: a temporary holding where the array `arg` starts and its length.
    fn slice_arg(&mut self, arg: &Expr) -> Addr {
        let info = self.info(arg);
        let Ty::Array(_, n) = info.ty else {
            unreachable!("only arrays become slices")
        };
        let array = match (&arg.kind, &info.value) {
            (_, Some(c)) => {
                let mut data = Data::default();
                self.b.encode(&info.ty, c, &mut data);
                Addr {
                    base: Base::Global(self.b.rom_data(data, self.file)),
                    offset: 0,
                }
            }
            (
                ExprKind::Name(_)
                | ExprKind::Field(..)
                | ExprKind::Index(..)
                | ExprKind::Unary(UnaryOp::Deref, _),
                None,
            ) => self.agg(arg).0,
            (ExprKind::Call(_, args), None) => {
                let tmp = self.slot(self.b.size(&info.ty));
                self.call(arg, args, Some(Dest::Mem(tmp)));
                tmp
            }
            (_, None) => {
                let ty = info.ty.clone();
                let tmp = self.slot(self.b.size(&ty));
                self.store(Place::Mem(tmp, false), &ty, arg);
                tmp
            }
        };
        let start = self.vreg(Width::W16);
        self.emit(Inst::AddrOf {
            dst: start,
            addr: array,
        });
        let slice = self.slot(4);
        for (offset, src) in [(0, Operand::Reg(start)), (2, Operand::Imm(n))] {
            self.emit(Inst::Store {
                width: Width::W16,
                addr: Addr { offset, ..slice },
                src,
                volatile: false,
            });
        }
        slice
    }

    fn emit(&mut self, inst: Inst) {
        debug_assert!(self.blocks[self.cur.0 as usize].1.is_none());
        self.blocks[self.cur.0 as usize].0.push(inst);
    }

    /// Marks where a statement starts, for debug information.
    fn pos(&mut self, at: usize) {
        let file = self.file as u32;
        self.emit(Inst::Pos(SrcPos {
            file,
            at: at as u32,
        }));
    }

    fn new_block(&mut self) -> BlockId {
        self.blocks.push((Vec::new(), None));
        BlockId(self.blocks.len() as u32 - 1)
    }

    /// Ends the current block. Code after it (say, after a `return`) goes in a fresh block,
    /// which is dropped if nothing jumps to it.
    fn terminate(&mut self, term: Term) {
        let block = &mut self.blocks[self.cur.0 as usize].1;
        if block.is_none() {
            *block = Some(term);
        }
        self.cur = self.new_block();
    }

    fn switch_to(&mut self, b: BlockId) {
        self.cur = b;
    }

    fn jump_to(&mut self, b: BlockId) {
        self.terminate(Term::Jump(b));
        self.switch_to(b);
    }

    fn stmt(&mut self, stmt: &ast::Stmt) {
        if !matches!(stmt.kind, StmtKind::Block(_) | StmtKind::While { .. }) {
            self.pos(stmt.span.start);
        }
        match &stmt.kind {
            StmtKind::Var(decl) => {
                let i = self.next_local;
                let local = &self.program.fns[self.id].locals[i];
                debug_assert_eq!(local.name, decl.name.name);
                let place = self.declare_local(i, stmt.span.start);
                if local.zeroed
                    && let Place::Mem(addr, _) = place
                {
                    let len = self.b.size(&local.ty);
                    self.emit(Inst::MemSet {
                        dst: addr,
                        byte: 0,
                        len,
                        volatile: false,
                    });
                }
                if let Some(init) = &decl.init {
                    self.store(place, &local.ty, init);
                }
            }
            StmtKind::Expr(e) => match (&e.kind, self.info(e).res) {
                (ExprKind::Call(_, args), Some(Res::Builtin(b))) => {
                    let inst = match b {
                        Builtin::Halt => Inst::Halt,
                        Builtin::EnableInterrupts => Inst::SetIme(true),
                        Builtin::DisableInterrupts => Inst::SetIme(false),
                        Builtin::Save => Inst::Save,
                        Builtin::OamDma => {
                            let Some(Const::Addr { global, .. }) = self.info(&args[0]).value else {
                                unreachable!("sema checked the source")
                            };
                            Inst::OamDma(GlobalId(global))
                        }
                    };
                    self.emit(inst);
                }
                (ExprKind::Call(_, args), _) => {
                    self.call(e, args, None);
                }
                _ => unreachable!("sema allows only calls as statements"),
            },
            StmtKind::Assign {
                target,
                op: None,
                value,
            } => {
                let place = self.place(target);
                let ty = &self.info(target).ty;
                self.store(place, ty, value);
            }
            StmtKind::Assign {
                target,
                op: Some(op),
                value,
            } => {
                let place = self.place(target);
                let ty = &self.info(target).ty;
                self.update(place, ty, |fb, old| {
                    let r = fb.operand(*op, value);
                    fb.arith(*op, ty, old, r)
                });
            }
            StmtKind::IncDec { target, inc } => {
                let place = self.place(target);
                let ty = &self.info(target).ty;
                let op = if *inc { BinOp::Add } else { BinOp::Sub };
                let one = Operand::Imm(1 << frac(ty));
                self.update(place, ty, |fb, old| fb.arith(op, ty, old, one));
            }
            StmtKind::If { cond, then, els } => {
                let c = self.value(cond);
                let then_b = self.new_block();
                let els_b = self.new_block();
                let end = self.new_block();
                self.terminate(Term::Branch {
                    cond: c,
                    then: then_b,
                    els: els_b,
                });
                self.switch_to(then_b);
                self.stmt(then);
                self.terminate(Term::Jump(end));
                self.switch_to(els_b);
                if let Some(els) = els {
                    self.stmt(els);
                }
                self.jump_to(end);
            }
            StmtKind::While { cond, body } => {
                let head = self.new_block();
                let body_b = self.new_block();
                let end = self.new_block();
                self.jump_to(head);
                self.pos(stmt.span.start);
                let c = self.value(cond);
                self.terminate(Term::Branch {
                    cond: c,
                    then: body_b,
                    els: end,
                });
                self.loop_body(body_b, body, end, head);
                self.jump_to(head);
                self.switch_to(end);
            }
            StmtKind::DoWhile { body, cond } => {
                let body_b = self.new_block();
                let cond_b = self.new_block();
                let end = self.new_block();
                self.jump_to(body_b);
                self.loop_body(body_b, body, end, cond_b);
                self.jump_to(cond_b);
                self.pos(cond.span.start);
                let c = self.value(cond);
                self.terminate(Term::Branch {
                    cond: c,
                    then: body_b,
                    els: end,
                });
                self.switch_to(end);
            }
            StmtKind::For {
                init,
                cond,
                step,
                body,
            } => {
                self.scope_end.push(stmt.span.end as u32);
                if let Some(init) = init {
                    self.stmt(init);
                }
                let head = self.new_block();
                let body_b = self.new_block();
                let step_b = self.new_block();
                let end = self.new_block();
                self.jump_to(head);
                self.pos(cond.as_ref().map_or(stmt.span.start, |c| c.span.start));
                match cond {
                    Some(cond) => {
                        let c = self.value(cond);
                        self.terminate(Term::Branch {
                            cond: c,
                            then: body_b,
                            els: end,
                        });
                    }
                    None => self.terminate(Term::Jump(body_b)),
                }
                self.loop_body(body_b, body, end, step_b);
                self.jump_to(step_b);
                if let Some(step) = step {
                    self.stmt(step);
                }
                self.jump_to(head);
                self.switch_to(end);
                self.scope_end.pop();
            }
            StmtKind::Switch { scrutinee, cases } => self.switch(scrutinee, cases),
            StmtKind::Break => {
                let target = self.loops.last().expect("sema checked").brk;
                self.terminate(Term::Jump(target));
            }
            StmtKind::Continue => {
                let target = self
                    .loops
                    .iter()
                    .rev()
                    .find_map(|l| l.cont)
                    .expect("sema checked");
                self.terminate(Term::Jump(target));
            }
            StmtKind::Return(value) => {
                let ret = match value {
                    None => None,
                    Some(e) if is_agg(self.final_ty(e)) => Some(RetVal::Mem(self.agg(e).0)),
                    Some(e) => Some(RetVal::Value(self.value(e))),
                };
                self.terminate(Term::Return(ret));
            }
            StmtKind::Block(block) => {
                self.scope_end.push(block.span.end as u32);
                for s in &block.stmts {
                    self.stmt(s);
                }
                self.scope_end.pop();
            }
            StmtKind::Error => unreachable!("sema reports broken statements"),
        }
    }

    fn loop_body(&mut self, body_b: BlockId, body: &ast::Stmt, brk: BlockId, cont: BlockId) {
        self.switch_to(body_b);
        self.loops.push(Loop {
            brk,
            cont: Some(cont),
        });
        self.stmt(body);
        self.loops.pop();
    }

    fn switch(&mut self, scrutinee: &Expr, cases: &[ast::Case]) {
        let ty = self.final_ty(scrutinee);
        let w = self.width(ty);
        let value = self.value(scrutinee);
        let end = self.new_block();
        let mut table = Vec::new();
        let mut default = end;
        let mut bodies = Vec::new();
        for case in cases {
            let b = self.new_block();
            if case.patterns.is_empty() {
                default = b;
            }
            for p in &case.patterns {
                match self.info(p).value {
                    Some(Const::Int(v)) => table.push(((v as u16) & w.mask(), b)),
                    _ => unreachable!("sema checked case values are constant"),
                }
            }
            bodies.push(b);
        }
        // Sema made `bool` and enum switches cover every value, so the default edge is never taken;
        // pointing it at a case keeps `end` unreachable when every case returns.
        if default == end
            && let Some(&first) = bodies.first()
            && matches!(ty, Ty::Bool | Ty::Enum(_))
        {
            default = first;
        }
        self.terminate(Term::Switch {
            width: w,
            value,
            cases: table,
            default,
        });
        self.loops.push(Loop {
            brk: end,
            cont: None,
        });
        for (case, b) in cases.iter().zip(bodies) {
            self.switch_to(b);
            for s in &case.body {
                self.stmt(s);
            }
            self.terminate(Term::Jump(end));
        }
        self.loops.pop();
        self.switch_to(end);
    }

    /// Initializes or assigns the place from `e`.
    fn store(&mut self, place: Place, ty: &Ty, e: &Expr) {
        let Place::Mem(addr, volatile) = place else {
            let v = self.value(e);
            self.write(place, ty, v);
            return;
        };
        if !is_agg(ty) {
            let v = self.value(e);
            self.write(place, ty, v);
            return;
        }
        let info = self.info(e);
        match (&e.kind, &info.value) {
            (_, Some(c)) if is_zero(c) => {
                let len = self.b.size(ty);
                self.emit(Inst::MemSet {
                    dst: addr,
                    byte: 0,
                    len,
                    volatile,
                });
            }
            (ExprKind::InitList(items), None) => {
                let elems: Vec<(u16, Ty)> = match ty {
                    Ty::Array(el, n) => {
                        let size = self.b.size(el);
                        (0..*n).map(|i| (i * size, (**el).clone())).collect()
                    }
                    Ty::Struct(id) => self.program.structs[*id]
                        .fields
                        .iter()
                        .map(|(name, _)| self.b.field_offset(*id, name))
                        .collect(),
                    _ => unreachable!("initializer list for a scalar"),
                };
                for (item, (offset, ety)) in items.iter().zip(elems) {
                    let at = Addr {
                        offset: addr.offset + offset,
                        ..addr
                    };
                    self.store(Place::Mem(at, volatile), &ety, item);
                }
            }
            (ExprKind::Call(_, args), None) if !volatile => {
                self.call(e, args, Some(Dest::Mem(addr)));
            }
            (ExprKind::Ternary(c, a, b), None) => {
                let cond = self.value(c);
                let a_b = self.new_block();
                let b_b = self.new_block();
                let end = self.new_block();
                self.terminate(Term::Branch {
                    cond,
                    then: a_b,
                    els: b_b,
                });
                self.switch_to(a_b);
                self.store(place, ty, a);
                self.terminate(Term::Jump(end));
                self.switch_to(b_b);
                self.store(place, ty, b);
                self.jump_to(end);
            }
            _ => {
                let (src, src_volatile) = self.agg(e);
                let size = self.b.size(ty);
                self.mem_copy(addr, src, size, volatile || src_volatile);
            }
        }
    }

    fn mem_copy(&mut self, dst: Addr, src: Addr, len: u16, volatile: bool) {
        self.emit(Inst::MemCopy {
            dst,
            src,
            len,
            volatile,
        });
    }

    fn read(&mut self, place: Place, ty: &Ty) -> Operand {
        let w = self.width(ty);
        match place {
            Place::Field {
                whole,
                backing,
                pos,
                len,
            } => {
                let backing = &Ty::Bits(backing);
                let v = self.read(whole.place(), backing);
                self.extract(v, backing, pos, len, w)
            }
            Place::Reg(r) => Operand::Reg(r),
            Place::Mem(addr, volatile) => {
                let dst = self.vreg(w);
                self.emit(Inst::Load {
                    dst,
                    addr,
                    volatile,
                });
                Operand::Reg(dst)
            }
        }
    }

    fn write(&mut self, place: Place, ty: &Ty, v: Operand) {
        match place {
            Place::Field {
                whole,
                backing,
                pos,
                len,
            } => {
                let backing = &Ty::Bits(backing);
                let old = self.read(whole.place(), backing);
                let new = self.insert(old, backing, pos, len, v, ty);
                self.write(whole.place(), backing, new);
            }
            Place::Reg(dst) => self.emit(Inst::Copy { dst, src: v }),
            Place::Mem(addr, volatile) => self.emit(Inst::Store {
                width: self.width(ty),
                addr,
                src: v,
                volatile,
            }),
        }
    }

    /// Reads the place, computes its new value with `f`, and writes it back. A bit field's
    /// whole value is read once and written once.
    fn update(&mut self, place: Place, ty: &Ty, f: impl FnOnce(&mut Self, Operand) -> Operand) {
        match place {
            Place::Field {
                whole,
                backing,
                pos,
                len,
            } => {
                let backing = &Ty::Bits(backing);
                let w = self.width(ty);
                let old_whole = self.read(whole.place(), backing);
                let old = self.extract(old_whole, backing, pos, len, w);
                let new = f(self, old);
                let new_whole = self.insert(old_whole, backing, pos, len, new, ty);
                self.write(whole.place(), backing, new_whole);
            }
            _ => {
                let old = self.read(place, ty);
                let new = f(self, old);
                self.write(place, ty, new);
            }
        }
    }

    /// Bits `pos..pos + len` of `whole`, as a value of width `w`.
    fn extract(&mut self, whole: Operand, backing: &Ty, pos: u8, len: u8, w: Width) -> Operand {
        use crate::ir::BinOp as I;
        let bw = self.width(backing);
        let shifted = if pos == 0 {
            whole
        } else {
            self.binary(I::ShrU, bw, whole, Operand::Imm(u16::from(pos)))
        };
        let mask = ((1u32 << len) - 1) as u16;
        let v = if u32::from(pos) + u32::from(len) == bw.bits() && pos > 0 {
            shifted
        } else {
            self.binary(I::And, bw, shifted, Operand::Imm(mask))
        };
        self.resize(v, backing, w)
    }

    /// `whole` with bits `pos..pos + len` replaced by the low bits of `v`, of type `ty`.
    fn insert(
        &mut self,
        whole: Operand,
        backing: &Ty,
        pos: u8,
        len: u8,
        v: Operand,
        ty: &Ty,
    ) -> Operand {
        use crate::ir::BinOp as I;
        let bw = self.width(backing);
        let mask = ((1u32 << len) - 1) as u16;
        let v = self.resize(v, &unsigned(self.width(ty)), bw);
        let v = self.binary(I::And, bw, v, Operand::Imm(mask));
        let v = if pos == 0 {
            v
        } else {
            self.binary(I::Shl, bw, v, Operand::Imm(u16::from(pos)))
        };
        let keep = !(mask << pos) & bw.mask();
        let kept = self.binary(I::And, bw, whole, Operand::Imm(keep));
        self.binary(I::Or, bw, kept, v)
    }

    /// The memory an aggregate-valued expression lives in, making a temporary if needed.
    fn agg(&mut self, e: &Expr) -> (Addr, bool) {
        match &e.kind {
            ExprKind::Name(_)
            | ExprKind::Field(..)
            | ExprKind::Index(..)
            | ExprKind::Unary(UnaryOp::Deref, _) => match self.place(e) {
                Place::Mem(addr, volatile) => (addr, volatile),
                Place::Reg(_) | Place::Field { .. } => unreachable!("aggregates live in memory"),
            },
            _ => {
                let ty = self.final_ty(e).clone();
                if let Some(c) = &self.info(e).value {
                    let mut data = Data::default();
                    self.b.encode(&ty, c, &mut data);
                    let g = self.b.rom_data(data, self.file);
                    let addr = Addr {
                        base: Base::Global(g),
                        offset: 0,
                    };
                    return (addr, false);
                }
                let size = self.b.size(&ty);
                let tmp = self.slot(size);
                match &e.kind {
                    ExprKind::Call(_, args) => self.call(e, args, Some(Dest::Mem(tmp))),
                    _ => self.store(Place::Mem(tmp, false), &ty, e),
                }
                (tmp, false)
            }
        }
    }

    fn place(&mut self, e: &Expr) -> Place {
        match &e.kind {
            ExprKind::Name(_) => match self.info(e).res.expect("sema resolved names") {
                Res::Local(i) => self.locals[i],
                Res::Global(g) => Place::Mem(
                    Addr {
                        base: Base::Global(GlobalId(g)),
                        offset: 0,
                    },
                    self.program.globals[g].addr.is_some(),
                ),
                Res::Fn(_) | Res::Builtin(_) => unreachable!("functions are not values"),
            },
            ExprKind::Field(base, field) if self.bits_of(base).is_some() => {
                self.bit_field(base, field)
            }
            ExprKind::Field(base, _) if matches!(self.info(base).ty, Ty::Slice(..)) => {
                let (slice, _) = self.agg(base);
                Place::Mem(
                    Addr {
                        offset: slice.offset + 2,
                        ..slice
                    },
                    false,
                )
            }
            ExprKind::Field(base, field) => {
                let (addr, volatile, id) = match &self.info(base).ty {
                    Ty::Ptr(inner, _) => {
                        let Ty::Struct(id) = **inner else {
                            unreachable!("sema checked")
                        };
                        let (addr, volatile) = self.pointee(base);
                        (addr, volatile, id)
                    }
                    Ty::Struct(id) => {
                        let id = *id;
                        let (addr, volatile) = self.agg(base);
                        (addr, volatile, id)
                    }
                    _ => unreachable!("sema checked"),
                };
                let (offset, _) = self.b.field_offset(id, &field.name);
                Place::Mem(
                    Addr {
                        offset: addr.offset + offset,
                        ..addr
                    },
                    volatile,
                )
            }
            ExprKind::Index(base, index) => {
                let (addr, volatile, el, n) = match &self.info(base).ty {
                    Ty::Ptr(inner, _) => {
                        let Ty::Array(el, n) = &**inner else {
                            unreachable!("sema checked")
                        };
                        let (addr, volatile) = self.pointee(base);
                        (addr, volatile, &**el, Operand::Imm(*n))
                    }
                    Ty::Array(el, n) => {
                        let (addr, volatile) = self.agg(base);
                        (addr, volatile, &**el, Operand::Imm(*n))
                    }
                    Ty::Slice(el, io, _) => {
                        let (slice, _) = self.agg(base);
                        let start = self.load(slice, Width::W16);
                        let len = self.load(
                            Addr {
                                offset: slice.offset + 2,
                                ..slice
                            },
                            Width::W16,
                        );
                        let addr = Addr {
                            base: Base::Reg(start),
                            offset: 0,
                        };
                        (addr, *io, &**el, Operand::Reg(len))
                    }
                    _ => unreachable!("sema checked"),
                };
                let size = self.b.size(el);
                if let (Some(Const::Int(k)), Operand::Imm(_)) = (&self.info(index).value, n) {
                    let at = Addr {
                        offset: addr.offset + *k as u16 * size,
                        ..addr
                    };
                    return Place::Mem(at, volatile);
                }
                let i = self.value(index);
                let i = self.resize(i, self.final_ty(index), Width::W16);
                let ok = self.cmp(CmpOp::LtU, Width::W16, i, n);
                let in_bounds = self.new_block();
                let trap = self.new_block();
                self.terminate(Term::Branch {
                    cond: ok,
                    then: in_bounds,
                    els: trap,
                });
                self.switch_to(trap);
                self.terminate(Term::Trap(Trap::Bounds));
                self.switch_to(in_bounds);
                let base = self.vreg(Width::W16);
                self.emit(Inst::AddrOf { dst: base, addr });
                let scaled = self.times(Width::W16, i, size, 4);
                let at = self.binary(
                    crate::ir::BinOp::Add,
                    Width::W16,
                    Operand::Reg(base),
                    scaled,
                );
                let Operand::Reg(at) = at else {
                    unreachable!("binary results are registers")
                };
                Place::Mem(
                    Addr {
                        base: Base::Reg(at),
                        offset: 0,
                    },
                    volatile,
                )
            }
            ExprKind::Unary(UnaryOp::Deref, p) => {
                let (addr, volatile) = self.pointee(p);
                Place::Mem(addr, volatile)
            }
            _ => {
                let (addr, volatile) = self.agg(e);
                Place::Mem(addr, volatile)
            }
        }
    }

    /// The `bits` type of a field access's base, through a pointer or not.
    fn bits_of(&self, base: &Expr) -> Option<usize> {
        match &self.info(base).ty {
            Ty::Bits(id) => Some(*id),
            Ty::Ptr(inner, _) => match **inner {
                Ty::Bits(id) => Some(id),
                _ => None,
            },
            _ => None,
        }
    }

    fn bit_field(&mut self, base: &Expr, field: &ast::Ident) -> Place {
        let id = self.bits_of(base).expect("checked by the caller");
        let whole = match (&self.info(base).ty, &base.kind) {
            (Ty::Ptr(..), _) => {
                let (addr, volatile) = self.pointee(base);
                Whole::Mem(addr, volatile)
            }
            (
                _,
                ExprKind::Name(_)
                | ExprKind::Field(..)
                | ExprKind::Index(..)
                | ExprKind::Unary(UnaryOp::Deref, _),
            ) => match self.place(base) {
                Place::Reg(r) => Whole::Reg(r),
                Place::Mem(addr, volatile) => Whole::Mem(addr, volatile),
                Place::Field { .. } => unreachable!("bit fields are not bits types"),
            },
            _ => {
                let v = self.value(base);
                let r = self.vreg(self.width(&Ty::Bits(id)));
                self.emit(Inst::Copy { dst: r, src: v });
                Whole::Reg(r)
            }
        };
        let f = self.program.bits[id]
            .fields
            .iter()
            .find(|f| f.name == field.name)
            .expect("sema checked the field");
        Place::Field {
            whole,
            backing: id,
            pos: f.pos,
            len: f.len,
        }
    }

    /// The address a pointer-valued expression holds, and whether it is `io`.
    fn pointee(&mut self, p: &Expr) -> (Addr, bool) {
        let Ty::Ptr(_, io) = self.final_ty(p) else {
            unreachable!("sema checked for a pointer")
        };
        match self.value(p) {
            Operand::Reg(r) => (
                Addr {
                    base: Base::Reg(r),
                    offset: 0,
                },
                *io,
            ),
            Operand::Imm(_) => unreachable!("pointers are never immediates"),
        }
    }

    /// `e`'s value, converted to the type it is used as.
    fn value(&mut self, e: &Expr) -> Operand {
        let info = self.info(e);
        let ty = self.final_ty(e);
        if let Some(c) = &info.value {
            return self.constant(c, ty);
        }
        let v = self.value_raw(e);
        match &info.converted {
            Some(to) => self.resize(v, &info.ty, self.width(to)),
            None => v,
        }
    }

    fn constant(&mut self, c: &Const, ty: &Ty) -> Operand {
        match c {
            Const::Int(v) => Operand::Imm(*v as u16 & self.width(ty).mask()),
            Const::Addr { global, offset } => {
                let dst = self.vreg(Width::W16);
                self.emit(Inst::AddrOf {
                    dst,
                    addr: Addr {
                        base: Base::Global(GlobalId(*global)),
                        offset: *offset,
                    },
                });
                Operand::Reg(dst)
            }
            Const::List(_) => unreachable!("aggregate constant used as a scalar"),
        }
    }

    /// Extends or truncates an integer of type `from` to width `to`.
    fn resize(&mut self, v: Operand, from: &Ty, to: Width) -> Operand {
        let op = match (self.width(from), to) {
            (a, b) if a == b => return v,
            (Width::W8, _) if is_signed(from) => Conv::Sext,
            (Width::W8, _) => Conv::Zext,
            _ => Conv::Trunc,
        };
        if let Operand::Imm(n) = v {
            return Operand::Imm(match op {
                Conv::Sext => n as u8 as i8 as u16,
                Conv::Zext => n,
                Conv::Trunc => n & 0xFF,
            });
        }
        let dst = self.vreg(to);
        self.emit(Inst::Conv { op, dst, src: v });
        Operand::Reg(dst)
    }

    fn binary(&mut self, op: crate::ir::BinOp, w: Width, a: Operand, b: Operand) -> Operand {
        let dst = self.vreg(w);
        self.emit(Inst::Binary { op, dst, a, b });
        Operand::Reg(dst)
    }

    /// `v * k` in width `w`. A `k` with at most `bits` set bits becomes a sum of shifts, far
    /// cheaper than the multiply routine.
    fn times(&mut self, w: Width, v: Operand, k: u16, bits: u32) -> Operand {
        let k = match w {
            Width::W8 => k & 0xFF,
            Width::W16 => k,
        };
        if k == 0 || k.count_ones() > bits || matches!(v, Operand::Imm(_)) {
            return self.binary(crate::ir::BinOp::Mul, w, v, Operand::Imm(k));
        }
        let mut sum: Option<Operand> = None;
        for bit in (0..16u16).filter(|b| k >> b & 1 != 0) {
            let part = if bit == 0 {
                v
            } else {
                self.binary(crate::ir::BinOp::Shl, w, v, Operand::Imm(bit))
            };
            sum = Some(match sum {
                None => part,
                Some(s) => self.binary(crate::ir::BinOp::Add, w, s, part),
            });
        }
        sum.expect("k is not 0")
    }

    fn cmp(&mut self, op: CmpOp, w: Width, a: Operand, b: Operand) -> Operand {
        let dst = self.vreg(Width::W8);
        self.emit(Inst::Cmp {
            op,
            width: w,
            dst,
            a,
            b,
        });
        Operand::Reg(dst)
    }

    /// `a op b` in type `ty`. For shifts, `b` is the amount in its own type.
    fn arith(&mut self, op: BinOp, ty: &Ty, a: Operand, b: Operand) -> Operand {
        use crate::ir::BinOp as I;
        let signed = is_signed(ty);
        let fix = matches!(ty, Ty::Fix(..));
        let op = match op {
            BinOp::Add => I::Add,
            BinOp::Sub => I::Sub,
            BinOp::Mul if fix => I::FixMul(frac(ty)),
            BinOp::Mul => match (a, b) {
                (v @ Operand::Reg(_), Operand::Imm(k)) | (Operand::Imm(k), v @ Operand::Reg(_)) => {
                    // Powers of two only, so even unoptimized code multiplies by them quickly;
                    // `opt` weighs longer sequences against the routine for each aim.
                    let w = self.width(ty);
                    let product = self.times(w, v, k, 1);
                    if product != v {
                        return product;
                    }
                    // Times 1: still a value of its own, as every operator's result is.
                    let dst = self.vreg(w);
                    self.emit(Inst::Copy { dst, src: v });
                    return Operand::Reg(dst);
                }
                _ => I::Mul,
            },
            BinOp::Div if fix => I::FixDiv(frac(ty)),
            BinOp::Div if signed => I::DivS,
            BinOp::Div => I::DivU,
            BinOp::Rem if signed => I::RemS,
            BinOp::Rem => I::RemU,
            BinOp::BitAnd => I::And,
            BinOp::BitOr => I::Or,
            BinOp::BitXor => I::Xor,
            BinOp::Shl => I::Shl,
            BinOp::Shr if signed => I::ShrS,
            BinOp::Shr => I::ShrU,
            _ => unreachable!("not an arithmetic operator"),
        };
        self.binary(op, self.width(ty), a, b)
    }

    fn value_raw(&mut self, e: &Expr) -> Operand {
        let ty = &self.info(e).ty;
        match &e.kind {
            ExprKind::Name(_)
            | ExprKind::Field(..)
            | ExprKind::Index(..)
            | ExprKind::Unary(UnaryOp::Deref, _) => {
                let place = self.place(e);
                self.read(place, ty)
            }
            ExprKind::Unary(UnaryOp::AddrOf, x) => {
                let dst = self.vreg(Width::W16);
                match self.place(x) {
                    Place::Mem(addr, _) => self.emit(Inst::AddrOf { dst, addr }),
                    Place::Reg(_) | Place::Field { .. } => {
                        unreachable!("address-taken locals live in memory")
                    }
                }
                Operand::Reg(dst)
            }
            ExprKind::Unary(op, x) => {
                let v = self.value(x);
                let dst = self.vreg(self.width(ty));
                match op {
                    UnaryOp::Neg => self.emit(Inst::Unary {
                        op: UnOp::Neg,
                        dst,
                        src: v,
                    }),
                    UnaryOp::BitNot => self.emit(Inst::Unary {
                        op: UnOp::Not,
                        dst,
                        src: v,
                    }),
                    UnaryOp::Not => self.emit(Inst::Binary {
                        op: crate::ir::BinOp::Xor,
                        dst,
                        a: v,
                        b: Operand::Imm(1),
                    }),
                    UnaryOp::AddrOf | UnaryOp::Deref => unreachable!("handled above"),
                }
                Operand::Reg(dst)
            }
            ExprKind::Binary(op @ (BinOp::And | BinOp::Or), l, r) => {
                let dst = self.vreg(Width::W8);
                let a = self.value(l);
                self.emit(Inst::Copy { dst, src: a });
                let rhs = self.new_block();
                let end = self.new_block();
                let (then, els) = if *op == BinOp::And {
                    (rhs, end)
                } else {
                    (end, rhs)
                };
                self.terminate(Term::Branch {
                    cond: Operand::Reg(dst),
                    then,
                    els,
                });
                self.switch_to(rhs);
                let b = self.value(r);
                self.emit(Inst::Copy { dst, src: b });
                self.jump_to(end);
                Operand::Reg(dst)
            }
            ExprKind::Binary(
                op @ (BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Gt | BinOp::Le | BinOp::Ge),
                l,
                r,
            ) => {
                let oty = self.final_ty(l);
                let a = self.value(l);
                let b = self.value(r);
                let s = is_signed(oty);
                let (op, a, b) = match op {
                    BinOp::Eq => (CmpOp::Eq, a, b),
                    BinOp::Ne => (CmpOp::Ne, a, b),
                    BinOp::Lt => (if s { CmpOp::LtS } else { CmpOp::LtU }, a, b),
                    BinOp::Le => (if s { CmpOp::LeS } else { CmpOp::LeU }, a, b),
                    BinOp::Gt => (if s { CmpOp::LtS } else { CmpOp::LtU }, b, a),
                    _ => (if s { CmpOp::LeS } else { CmpOp::LeU }, b, a),
                };
                self.cmp(op, self.width(oty), a, b)
            }
            ExprKind::Binary(op, l, r) => {
                let a = self.value(l);
                let b = self.operand(*op, r);
                self.arith(*op, ty, a, b)
            }
            ExprKind::Ternary(c, a, b) => {
                let dst = self.vreg(self.width(ty));
                let cond = self.value(c);
                let a_b = self.new_block();
                let b_b = self.new_block();
                let end = self.new_block();
                self.terminate(Term::Branch {
                    cond,
                    then: a_b,
                    els: b_b,
                });
                self.switch_to(a_b);
                let v = self.value(a);
                self.emit(Inst::Copy { dst, src: v });
                self.terminate(Term::Jump(end));
                self.switch_to(b_b);
                let v = self.value(b);
                self.emit(Inst::Copy { dst, src: v });
                self.jump_to(end);
                Operand::Reg(dst)
            }
            ExprKind::Call(_, args) => {
                let dst = self.vreg(self.width(ty));
                self.call(e, args, Some(Dest::Reg(dst)));
                Operand::Reg(dst)
            }
            ExprKind::Cast(_, x) => {
                let from = self.final_ty(x);
                let v = self.value(x);
                self.cast(v, from, ty)
            }
            ExprKind::Int(_)
            | ExprKind::Bool(_)
            | ExprKind::Str(_)
            | ExprKind::Designated(..)
            | ExprKind::Error => unreachable!("constant or aggregate used as a scalar"),
            ExprKind::InitList(items) => {
                let mut acc = Operand::Imm(0);
                for item in items {
                    let ExprKind::Designated(name, v) = &item.kind else {
                        unreachable!("sema checked bits initializers")
                    };
                    let Ty::Bits(id) = ty else {
                        unreachable!("only bits initializers are scalars")
                    };
                    let f = self.program.bits[*id]
                        .fields
                        .iter()
                        .find(|f| f.name == name.name)
                        .expect("sema checked the field");
                    let v = self.value(v);
                    acc = self.insert(acc, ty, f.pos, f.len, v, &f.ty);
                }
                acc
            }
        }
    }

    /// An explicit cast between scalar types. Fixed-point values shift by the difference in
    /// fraction bits (rounding down), then wrap.
    fn cast(&mut self, v: Operand, from: &Ty, to: &Ty) -> Operand {
        if *to == Ty::Bool {
            let w = self.width(from);
            return self.cmp(CmpOp::Ne, w, v, Operand::Imm(0));
        }
        let (ff, tf) = (frac(from), frac(to));
        let fw = self.width(from);
        let tw = self.width(to);
        if tf >= ff {
            let v = self.resize(v, from, tw);
            if tf == ff {
                return v;
            }
            self.binary(
                crate::ir::BinOp::Shl,
                tw,
                v,
                Operand::Imm(u16::from(tf - ff)),
            )
        } else {
            let shifted = self.binary(
                crate::ir::BinOp::ShrS,
                fw,
                v,
                Operand::Imm(u16::from(ff - tf)),
            );
            self.resize(shifted, from, tw)
        }
    }

    /// The right operand of `op`. A constant shift amount can exceed 16 bits; any amount past
    /// the width has the same effect.
    fn operand(&mut self, op: BinOp, r: &Expr) -> Operand {
        match (op, &self.info(r).value) {
            (BinOp::Shl | BinOp::Shr, Some(Const::Int(n))) => {
                Operand::Imm((*n).clamp(0, 0xFFFF) as u16)
            }
            _ => self.value(r),
        }
    }

    fn call(&mut self, call: &Expr, args: &[Expr], dst: Option<Dest>) {
        let Some(Res::Fn(id)) = self.info(call).res else {
            unreachable!("sema resolved the callee")
        };
        let params = &self.program.fns[id].params;
        let mut ops = Vec::new();
        for (i, (arg, ty)) in args.iter().zip(params).enumerate() {
            if matches!(ty, Ty::Slice(..)) && matches!(self.info(arg).ty, Ty::Array(..)) {
                ops.push(Arg::Mem(self.slice_arg(arg)));
            } else if is_agg(ty) {
                let (addr, _) = self.agg(arg);
                // A later argument could change this one's memory, so copy it now.
                let later_call = args[i + 1..].iter().any(has_call);
                let addr = if later_call {
                    let size = self.b.size(ty);
                    let tmp = self.slot(size);
                    self.mem_copy(tmp, addr, size, false);
                    tmp
                } else {
                    addr
                };
                ops.push(Arg::Mem(addr));
            } else {
                ops.push(Arg::Value(self.value(arg)));
            }
        }
        self.emit(Inst::Call {
            func: FnId(id),
            args: ops,
            dst,
        });
    }
}

fn has_call(e: &Expr) -> bool {
    match &e.kind {
        ExprKind::Call(..) => true,
        ExprKind::Unary(_, x) | ExprKind::Cast(_, x) | ExprKind::Field(x, _) => has_call(x),
        ExprKind::Binary(_, l, r) | ExprKind::Index(l, r) => has_call(l) || has_call(r),
        ExprKind::Ternary(c, a, b) => has_call(c) || has_call(a) || has_call(b),
        ExprKind::InitList(items) => items.iter().any(has_call),
        ExprKind::Designated(_, v) => has_call(v),
        _ => false,
    }
}

fn is_zero(c: &Const) -> bool {
    match c {
        Const::Int(v) => *v == 0,
        Const::List(items) => items.iter().all(is_zero),
        Const::Addr { .. } => false,
    }
}
