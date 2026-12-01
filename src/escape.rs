//! Keeps pointers from outliving what they point to. Locals live in static frames that other
//! functions reuse once their function returns, so a pointer to a local must not be returned or
//! stored where it outlives the call.
//!
//! Every pointer value gets a level: it points only into globals, or possibly into a caller's
//! frame (it came from a parameter), or possibly into this function's own frame. A function may
//! return pointers up to the parameter level. Storing a pointer in a global or through any
//! pointer needs the global level, which keeps "memory reached through a pointer of level L
//! holds pointers of level at most L" true everywhere.

use crate::ast::{Expr, ExprKind, FnDecl, ItemKind, Stmt, StmtKind, UnaryOp};
use crate::diag::Diagnostic;
use crate::load::{FileDiagnostic, SourceFile};
use crate::sema::{ExprInfo, Program, Res, Ty};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Level {
    Global,
    Param,
    Local,
}

pub fn check(files: &[SourceFile], program: &Program) -> Vec<FileDiagnostic> {
    let mut diags = Vec::new();
    let decls = files.iter().enumerate().flat_map(|(file, f)| {
        f.module
            .items
            .iter()
            .filter_map(move |item| match &item.kind {
                ItemKind::Fn(decl) => Some((file, decl)),
                _ => None,
            })
    });
    for (id, (file, decl)) in decls.enumerate() {
        let info = &program.fns[id];
        let mut levels: Vec<Level> = info
            .locals
            .iter()
            .enumerate()
            .map(|(i, l)| {
                if i < info.params.len() && has_ptr(program, &l.ty) {
                    Level::Param
                } else {
                    Level::Global
                }
            })
            .collect();
        loop {
            let mut walk = Walk {
                program,
                file,
                params: info.params.len(),
                levels: levels.clone(),
                next_local: info.params.len(),
                diags: None,
            };
            walk.body(decl);
            if walk.levels == levels {
                break;
            }
            levels = walk.levels;
        }
        let mut found = Vec::new();
        let mut walk = Walk {
            program,
            file,
            params: info.params.len(),
            levels,
            next_local: info.params.len(),
            diags: Some(&mut found),
        };
        walk.body(decl);
        diags.extend(found.into_iter().map(|d| (file, d)));
    }
    diags
}

/// Whether values of `ty` hold a pointer.
fn has_ptr(program: &Program, ty: &Ty) -> bool {
    match ty {
        Ty::Ptr(..) | Ty::Slice(..) => true,
        Ty::Array(el, _) => has_ptr(program, el),
        Ty::Struct(id) => program.structs[*id]
            .fields
            .iter()
            .any(|(_, t)| has_ptr(program, t)),
        _ => false,
    }
}

/// Where an assignment writes.
enum Target {
    Local(usize),
    Global,
    /// Through a pointer.
    Pointer,
}

struct Walk<'a, 'd> {
    program: &'a Program,
    file: usize,
    params: usize,
    levels: Vec<Level>,
    next_local: usize,
    /// `None` while finding levels; errors are reported once they are final.
    diags: Option<&'d mut Vec<Diagnostic>>,
}

impl Walk<'_, '_> {
    /// What sema found for `e`. Sema evaluates every expression of a program that parsed; in
    /// one that did not, what it skipped is left alone here.
    fn info(&self, e: &Expr) -> Option<&ExprInfo> {
        self.program.exprs[self.file]
            .get(e.id.0 as usize)
            .and_then(Option::as_ref)
    }

    fn report(&mut self, msg: &str, help: &str, e: &Expr) {
        if let Some(diags) = &mut self.diags {
            diags.push(Diagnostic::error(msg, e.span.clone()).with_help(help));
        }
    }

    fn body(&mut self, decl: &FnDecl) {
        debug_assert_eq!(self.next_local, self.params);
        for s in &decl.body.stmts {
            self.stmt(s);
        }
    }

    fn stmt(&mut self, stmt: &Stmt) {
        match &stmt.kind {
            StmtKind::Var(decl) => {
                let i = self.next_local;
                self.next_local += 1;
                if let Some(init) = &decl.init {
                    let level = self.level(init);
                    self.raise(i, level);
                }
            }
            StmtKind::Assign {
                target,
                op: None,
                value,
            } => {
                if !self
                    .info(target)
                    .is_some_and(|i| has_ptr(self.program, &i.ty))
                {
                    return;
                }
                let level = self.level(value);
                match self.target(target) {
                    Target::Local(i) => self.raise(i, level),
                    Target::Global if level > Level::Global => {
                        self.store_error("in a global", level, value)
                    }
                    Target::Pointer if level > Level::Global => {
                        self.store_error("through a pointer", level, value)
                    }
                    _ => {}
                }
            }
            StmtKind::Return(Some(value)) => {
                if self.level(value) == Level::Local {
                    self.report(
                        "cannot return a pointer that may point to a local variable",
                        "a function's locals live in memory that other functions reuse once it returns",
                        value,
                    );
                }
            }
            StmtKind::If { then, els, .. } => {
                self.stmt(then);
                if let Some(els) = els {
                    self.stmt(els);
                }
            }
            StmtKind::While { body, .. } | StmtKind::DoWhile { body, .. } => self.stmt(body),
            StmtKind::For {
                init, step, body, ..
            } => {
                if let Some(init) = init {
                    self.stmt(init);
                }
                self.stmt(body);
                if let Some(step) = step {
                    self.stmt(step);
                }
            }
            StmtKind::Switch { cases, .. } => {
                for case in cases {
                    for s in &case.body {
                        self.stmt(s);
                    }
                }
            }
            StmtKind::Block(block) => {
                for s in &block.stmts {
                    self.stmt(s);
                }
            }
            StmtKind::Expr(_)
            | StmtKind::Assign { .. }
            | StmtKind::IncDec { .. }
            | StmtKind::Return(None)
            | StmtKind::Break
            | StmtKind::Continue
            | StmtKind::Error => {}
        }
    }

    fn store_error(&mut self, place: &str, level: Level, value: &Expr) {
        let (msg, help) = match level {
            Level::Local => (
                format!("cannot store a pointer that may point to a local variable {place}"),
                "a function's locals live in memory that other functions reuse once it returns",
            ),
            _ => (
                format!("cannot store a pointer that came from a parameter {place}"),
                "it may point to a caller's local variable; only pointers to globals can be stored in globals or through pointers",
            ),
        };
        self.report(&msg, help, value);
    }

    fn raise(&mut self, local: usize, level: Level) {
        if let Some(l) = self.levels.get_mut(local) {
            *l = (*l).max(level);
        }
    }

    fn target(&self, e: &Expr) -> Target {
        match &e.kind {
            ExprKind::Name(_) => match self.info(e).and_then(|i| i.res) {
                Some(Res::Local(i)) => Target::Local(i),
                _ => Target::Global,
            },
            ExprKind::Field(base, _) | ExprKind::Index(base, _) => {
                match self.info(base).map(|i| &i.ty) {
                    Some(Ty::Ptr(..) | Ty::Slice(..)) | None => Target::Pointer,
                    Some(_) => self.target(base),
                }
            }
            _ => Target::Pointer,
        }
    }

    /// How long the memory any pointer in `e`'s value points to is guaranteed to live.
    fn level(&self, e: &Expr) -> Level {
        let Some(info) = self.info(e) else {
            return Level::Global;
        };
        if info.value.is_some() || !has_ptr(self.program, &info.ty) {
            return Level::Global;
        }
        match &e.kind {
            ExprKind::Name(_) => match info.res {
                Some(Res::Local(i)) => self.levels.get(i).copied().unwrap_or(Level::Global),
                _ => Level::Global,
            },
            ExprKind::Unary(UnaryOp::AddrOf, x) => self.addr_level(x),
            ExprKind::Unary(_, x) | ExprKind::Field(x, _) => self.level(x),
            ExprKind::Index(base, _) => self.level(base),
            ExprKind::Ternary(_, a, b) => self.level(a).max(self.level(b)),
            ExprKind::Call(_, args) | ExprKind::InitList(args) => args
                .iter()
                .map(|a| self.arg_level(a))
                .max()
                .unwrap_or(Level::Global),
            _ => Level::Global,
        }
    }

    /// The level of an argument: an array passed as a slice is passed by its address.
    fn arg_level(&self, a: &Expr) -> Level {
        let Some(info) = self.info(a) else {
            return Level::Global;
        };
        match (&info.ty, &info.converted) {
            // Constant data lives in ROM for good.
            (Ty::Array(..), Some(Ty::Slice(..))) if info.value.is_some() => Level::Global,
            (Ty::Array(..), Some(Ty::Slice(..))) => self.addr_level(a),
            _ => self.level(a),
        }
    }

    /// The level of `&e`.
    fn addr_level(&self, e: &Expr) -> Level {
        match &e.kind {
            ExprKind::Name(_) => match self.info(e).and_then(|i| i.res) {
                Some(Res::Local(_)) => Level::Local,
                _ => Level::Global,
            },
            ExprKind::Field(base, _) | ExprKind::Index(base, _) => {
                match self.info(base).map(|i| &i.ty) {
                    Some(Ty::Ptr(..) | Ty::Slice(..)) => self.level(base),
                    Some(_) => self.addr_level(base),
                    None => Level::Global,
                }
            }
            ExprKind::Unary(UnaryOp::Deref, p) => self.level(p),
            _ => Level::Local,
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::load::load_mem;
    use crate::sema::check;

    /// Sema and this pass take what the parser recovered from broken source without panicking.
    #[test]
    fn broken_source_is_survived() {
        for src in [
            "u16 main( {
    u8 a = (u8)1;
    u8* p = &a;
    return a;
}",
            "u8 g; u8* p = &g; void f(u8* q { p = q; } void main() { u8 x; f(&x); }",
            "struct S { u8* p; } S s; void main() { u8 x = 1; s.p = &x) ; }",
        ] {
            let (files, diags) = load_mem(&[("main.spk", src)]);
            assert!(!diags.is_empty(), "{src}");
            let _ = check(&files);
        }
    }

    fn errors(src: &str) -> Vec<String> {
        let (files, diags) = load_mem(&[("main.spk", src)]);
        assert!(diags.is_empty(), "load errors: {diags:#?}");
        check(&files)
            .1
            .into_iter()
            .map(|(_, d)| d.message)
            .collect()
    }

    fn ok(src: &str) {
        assert_eq!(errors(src), Vec::<String>::new());
    }

    fn fails(src: &str, expected: &str) {
        let errs = errors(src);
        assert!(
            errs.iter().any(|e| e == expected),
            "expected {expected:?}, got {errs:?}"
        );
    }

    const RETURN: &str = "cannot return a pointer that may point to a local variable";

    #[test]
    fn returning_pointers() {
        fails("u8* f() { u8 x = 1; return &x; }", RETURN);
        fails("u8* f() { u8 a[2] = {}; u8* p = &a[1]; return p; }", RETURN);
        fails(
            "struct S { u8* p; } u8 g; S f() { u8 x = 1; S s = {&g}; s.p = &x; return s; }",
            RETURN,
        );
        fails(
            "u8* id(u8* p) { return p; } u8* f() { u8 x = 1; return id(&x); }",
            RETURN,
        );
        fails(
            "u8* f(bool c) { u8 x = 1; u8* p = &x; u8* q = p; return c ? q : q; }",
            RETURN,
        );
        fails(
            "u8* f(u8* a) { u8 x = 1; u8* p = a; for (u8 i = 0; i < 2; i++) { u8* q = p; p = &x; } return p; }",
            RETURN,
        );
        ok("u8 g; u8 h[3]; u8* f(bool c) { return c ? &g : &h[2]; }");
        ok("u8* id(u8* p) { return p; } struct S { u8 a; } u8* field(S* s) { return &s.a; }");
        ok("u8 g; u8* f() { u8* p = &g; u8* q = id(p); return q; } u8* id(u8* p) { return p; }");
        ok("u8** f(u8** pp) { return pp; } u8* g(u8** pp) { return *pp; }");
    }

    #[test]
    fn slices_are_pointers() {
        let local_global = "cannot store a pointer that may point to a local variable in a global";
        let param_global = "cannot store a pointer that came from a parameter in a global";
        let first = "u8* first(u8 v[]) { return &v[0]; } u8 G[2]; u8* gp = &G[0];";
        ok(&format!("{first} void g() {{ gp = first(G); }}"));
        fails(
            &format!("{first} void g() {{ u8 a[2] = {{}}; gp = first(a); }}"),
            local_global,
        );
        fails(
            "u8* gp = &G[0]; u8 G[2]; void f(u8 v[]) { gp = &v[1]; }",
            param_global,
        );
        fails(
            "u8* gp = &G; u8 G; void f(u8* ps[]) { gp = ps[0]; }",
            param_global,
        );
        fails(
            "u8 G; void f(u8* ps[]) { u8 x = 1; ps[0] = &x; }",
            "cannot store a pointer that may point to a local variable through a pointer",
        );
        ok("u8 G; void f(u8* ps[]) { ps[0] = &G; }");
        fails(
            "u8* f() { u8 a[2] = {}; return id(a); } u8* id(u8 v[]) { return &v[0]; }",
            RETURN,
        );
    }

    #[test]
    fn storing_pointers() {
        let local_global = "cannot store a pointer that may point to a local variable in a global";
        let param_global = "cannot store a pointer that came from a parameter in a global";
        let local_ptr =
            "cannot store a pointer that may point to a local variable through a pointer";
        let param_ptr = "cannot store a pointer that came from a parameter through a pointer";
        fails(
            "u8* keep = &spare; u8 spare; void f() { u8 x = 1; keep = &x; }",
            local_global,
        );
        fails(
            "u8* keep = &spare; u8 spare; void f(u8* p) { keep = p; }",
            param_global,
        );
        fails(
            "struct S { u8* p; } u8 g; S s = {&g}; void f() { u8 x = 1; S t = {&x}; s = t; }",
            local_global,
        );
        fails(
            "u8* ps[2] = {&g, &g}; u8 g; void f(u8 i) { u8 x = 1; ps[i] = &x; }",
            local_global,
        );
        fails("void f(u8** out) { u8 x = 1; *out = &x; }", local_ptr);
        fails("void f(u8** out, u8* p) { *out = p; }", param_ptr);
        fails(
            "struct S { u8* p; } void f(S* s, u8* p) { s.p = p; }",
            param_ptr,
        );
        ok("u8 g; void f(u8** out) { *out = &g; }");
        fails(
            "u8 g; u8* keep = &g; void f(u8** out) { keep = *out; }",
            param_global,
        );
        ok(
            "struct S { u8* p; } u8 g; void f() { u8 x = 1; S s = {&x}; s.p = &g; u8** pp = &s.p; }",
        );
        ok("u8 g; void f(u8* p) { u8* q = p; q = &g; u8 x = 1; u8* r = &x; *r = *q; }");
    }
}
