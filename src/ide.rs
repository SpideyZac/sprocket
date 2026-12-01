//! Answers for editors about one program: diagnostics, where names are declared and used, hovers
//! with types and costs, completions, inlay hints, and renames. `sprk lsp` serves them.
//!
//! Positions are byte offsets into a file's source; the server converts them.

use std::path::Path;

use crate::ast::{self, ExprKind, ItemKind};
use crate::codegen::{self, OptLevel, Options, Rom, far, rom_offset};
use crate::debug::Lines;
use crate::diag::Diagnostic;
use crate::ir::Module;
use crate::lexer::{self, Span, TokenKind};
use crate::load::SourceFile;
use crate::sema::{self, Program, Sym, Ty};
use crate::timing::{Cost, Max, Timing, decode};

pub struct Analysis {
    pub files: Vec<SourceFile>,
    pub lines: Vec<Lines>,
    /// Errors and warnings, with the file each is in.
    pub diags: Vec<(usize, Diagnostic)>,
    /// What sema found, if the files parse.
    program: Option<Program>,
    /// The IR and ROM, if the program has no errors and a `main`.
    module: Option<Module>,
    rom: Option<Rom>,
}

/// What a completion offers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Keyword,
    Type,
    Function,
    Variable,
    Field,
    Variant,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Completion {
    pub label: String,
    pub kind: Kind,
    pub detail: String,
}

const TYPES: [&str; 7] = ["u8", "i8", "u16", "i16", "bool", "fix8_8", "fix9_7"];
const BUILTINS: [&str; 10] = [
    "halt",
    "enable_interrupts",
    "disable_interrupts",
    "oam_dma",
    "save",
    "tiles",
    "tileset",
    "tilemap",
    "song",
    "animation",
];

impl Analysis {
    /// Loads `root` and what it imports through `read`, checks it, and compiles it at `opt` if
    /// it can.
    pub fn new(
        root: &Path,
        mut read: impl FnMut(&Path) -> std::io::Result<Vec<u8>>,
        opt: OptLevel,
    ) -> std::io::Result<Analysis> {
        let (files, mut diags) = crate::load::load(root, &mut read)?;
        let lines = files.iter().map(|f| Lines::new(&f.src)).collect();
        let mut a = Analysis {
            files,
            lines,
            diags: Vec::new(),
            program: None,
            module: None,
            rom: None,
        };
        if !diags.is_empty() {
            a.diags = diags;
            return Ok(a);
        }
        let (program, d) = sema::check(&a.files);
        diags = d;
        let has_main = program.fns.iter().any(|f| f.name == "main" && f.file == 0);
        if diags.iter().all(|(_, d)| d.warning) && has_main {
            let module = crate::build::build(&a.files, &program);
            let mut opts = Options {
                opt,
                ..Options::default()
            };
            let compiled = crate::manifest::beside(root, &mut read)
                .map(|m| m.apply(root, &mut opts))
                .and_then(|()| codegen::compile(&module, &opts));
            match compiled {
                Ok(rom) => {
                    diags.extend(crate::budget::check(&module, &a.files, &rom));
                    a.rom = Some(rom);
                }
                Err(msg) => diags.push((0, Diagnostic::error(msg, 0..0))),
            }
            a.module = Some(module);
        }
        a.program = Some(program);
        a.diags = diags;
        Ok(a)
    }

    /// Whether the files parsed, so sema could check them.
    pub fn parsed(&self) -> bool {
        self.program.is_some()
    }

    pub fn file_named(&self, path: &Path) -> Option<usize> {
        let want = std::fs::canonicalize(path).ok();
        self.files.iter().position(|f| {
            f.path == path || (want.is_some() && std::fs::canonicalize(&f.path).ok() == want)
        })
    }

    /// The symbol named at byte `at` of `file`.
    pub fn symbol_at(&self, file: usize, at: usize) -> Option<Sym> {
        let index = &self.program.as_ref()?.index;
        index
            .refs
            .iter()
            .filter(|r| r.0 == file && r.1.start <= at && at <= r.1.end)
            .min_by_key(|r| r.1.len())
            .map(|r| r.2)
    }

    /// Where the symbol at `at` is declared.
    pub fn definition(&self, file: usize, at: usize) -> Option<(usize, Span)> {
        let sym = self.symbol_at(file, at)?;
        self.program.as_ref()?.index.defs.get(&sym).cloned()
    }

    /// Every place the symbol at `at` is named, its declaration included.
    pub fn references(&self, file: usize, at: usize) -> Vec<(usize, Span)> {
        let (Some(sym), Some(p)) = (self.symbol_at(file, at), &self.program) else {
            return Vec::new();
        };
        p.index
            .refs
            .iter()
            .filter(|r| r.2 == sym)
            .map(|r| (r.0, r.1.clone()))
            .collect()
    }

    /// The edits that rename the symbol at `at` to `to`.
    pub fn rename(&self, file: usize, at: usize, to: &str) -> Result<Vec<(usize, Span)>, String> {
        let (tokens, errors) = lexer::lex(to);
        let ok = errors.is_empty()
            && tokens.len() == 1
            && tokens[0].kind == TokenKind::Ident
            && !ast::is_builtin_type(to);
        if !ok {
            return Err(format!("`{to}` is not a name"));
        }
        let sym = self.symbol_at(file, at).ok_or("nothing to rename here")?;
        if let Sym::File(_) = sym {
            return Err("rename the file itself instead".into());
        }
        let places = self.references(file, at);
        if places.iter().any(|(f, _)| self.files[*f].std) {
            return Err("the standard library declares this, so it keeps its name".into());
        }
        Ok(places)
    }

    fn program(&self) -> Option<&Program> {
        self.program.as_ref()
    }

    /// A type as the source writes it.
    pub fn type_name(&self, ty: &Ty) -> String {
        let Some(p) = self.program() else {
            return "?".into();
        };
        match ty {
            Ty::U8 => "u8".into(),
            Ty::I8 => "i8".into(),
            Ty::U16 => "u16".into(),
            Ty::I16 => "i16".into(),
            Ty::Bool => "bool".into(),
            Ty::Fix(i, f) => format!("fix{i}_{f}"),
            Ty::Void => "void".into(),
            Ty::Ptr(t, io) => format!("{}{}*", if *io { "io " } else { "" }, self.type_name(t)),
            Ty::Array(t, n) => format!("{}[{n}]", self.type_name(t)),
            Ty::Slice(t, io, c) => {
                let c = if *c { "const " } else { "" };
                let io = if *io { "io " } else { "" };
                format!("{c}{io}{}[]", self.type_name(t))
            }
            Ty::Struct(i) => p.structs[*i].name.clone(),
            Ty::Enum(i) => p.enums[*i].name.clone(),
            Ty::Bits(i) => p.bits[*i].name.clone(),
            Ty::IntLit => "integer".into(),
            Ty::Error => "?".into(),
        }
    }

    fn signature(&self, f: usize) -> String {
        let p = self.program().expect("asked with a program");
        let info = &p.fns[f];
        let params: Vec<String> = info
            .params
            .iter()
            .zip(&info.locals)
            .map(|(t, l)| format!("{} {}", self.type_name(t), l.name))
            .collect();
        format!(
            "{} {}({})",
            self.type_name(&info.ret),
            info.name,
            params.join(", ")
        )
    }

    /// What function `f` costs in the ROM, if the program compiled.
    pub fn costs(&self, f: usize) -> Option<String> {
        let rom = self.rom.as_ref()?;
        let bytes = rom.usage.code[f];
        if bytes == 0 {
            return Some("not in the ROM: inlined everywhere or never called".into());
        }
        let p = self.program()?;
        let mut t = Timing::new(rom);
        let (cost, what) = match p.fns[f].interrupt {
            Some(_) => (t.handler(f)?, "cycles to handle its interrupt"),
            None => (t.function(f)?, "cycles a call"),
        };
        let cycles = match cost {
            Cost { min: None, .. } => "never returns".to_string(),
            Cost {
                min: Some(lo),
                max: Max::Cycles(hi),
            } if lo == hi => format!("{lo} {what}"),
            Cost {
                min: Some(lo),
                max: Max::Cycles(hi),
            } => format!("{lo} to {hi} {what}"),
            Cost { min: Some(lo), .. } => format!("{lo} or more {what}"),
        };
        Some(format!("{bytes} bytes, {cycles}"))
    }

    /// The bytes and cycles of the code line `line` (from 0) of `file` compiled to, once through,
    /// calls aside.
    pub fn line_costs(&self, file: usize, line: u32) -> Option<(u32, u32, u32)> {
        let rom = self.rom.as_ref()?;
        let map = &rom.debug;
        let mut bytes = 0;
        let (mut lo, mut hi) = (0, 0);
        for (i, &(a, p)) in map.lines.iter().enumerate() {
            if p.file as usize != file || self.lines[file].line(p.at) != line {
                continue;
            }
            let (region, _) = map.code_at(a)?;
            let end = map.lines[i + 1..]
                .iter()
                .map(|l| l.0)
                .find(|&b| b > a)
                .unwrap_or(region.end)
                .min(region.end);
            let mut at = a;
            let bank = (at >> 16) as u16;
            while at < end {
                let byte = |x| {
                    rom.bytes
                        .get(rom_offset(far(bank, x)))
                        .copied()
                        .unwrap_or(0xFF)
                };
                let inst = decode(at as u16, byte);
                bytes += u32::from(inst.len);
                lo += inst.cycles.min(inst.taken);
                hi += inst.cycles.max(inst.taken);
                at += u32::from(inst.len);
            }
        }
        (bytes > 0).then_some((bytes, lo, hi))
    }

    /// Markdown about whatever is at `at`: a name's type or declaration (and a function's costs),
    /// or what the line compiles to.
    pub fn hover(&self, file: usize, at: usize) -> Option<String> {
        let p = self.program()?;
        let Some(sym) = self.symbol_at(file, at) else {
            let line = self.lines[file].line(at as u32);
            let (bytes, lo, hi) = self.line_costs(file, line)?;
            let cycles = if lo == hi {
                format!("{lo}")
            } else {
                format!("{lo} to {hi}")
            };
            return Some(format!(
                "line {}: {bytes} bytes, {cycles} cycles each time through (calls aside)",
                line + 1
            ));
        };
        let code = |s: String| format!("```sprocket\n{s}\n```");
        Some(match sym {
            Sym::Local(f, i) => {
                let l = &p.fns[f].locals[i];
                let what = if i < p.fns[f].params.len() {
                    "parameter"
                } else {
                    "local"
                };
                format!(
                    "{}\n\n{what} of `{}`",
                    code(format!("{} {}", self.type_name(&l.ty), l.name)),
                    p.fns[f].name
                )
            }
            Sym::Global(g) => {
                let info = &p.globals[g];
                let c = if info.is_const { "const " } else { "" };
                let mut s = code(format!("{c}{} {}", self.type_name(&info.ty), info.name));
                if let Some(rom) = &self.rom
                    && rom.globals[g] != 0
                {
                    s.push_str(&format!("\n\nat `${:04X}`", rom.globals[g]));
                }
                s
            }
            Sym::Fn(f) => {
                let mut s = code(self.signature(f));
                if let Some(c) = self.costs(f) {
                    s.push_str(&format!("\n\n{c}"));
                }
                s
            }
            Sym::Struct(i) => {
                let fields: Vec<String> = p.structs[i]
                    .fields
                    .iter()
                    .map(|(n, t)| format!("    {} {n};", self.type_name(t)))
                    .collect();
                code(format!(
                    "struct {} {{\n{}\n}}",
                    p.structs[i].name,
                    fields.join("\n")
                ))
            }
            Sym::Enum(i) => {
                let vs: Vec<String> = p.enums[i]
                    .variants
                    .iter()
                    .map(|(n, v)| format!("{n} = {v}"))
                    .collect();
                code(format!("enum {} {{ {} }}", p.enums[i].name, vs.join(", ")))
            }
            Sym::Bits(i) => {
                let b = &p.bits[i];
                let fields: Vec<String> = b
                    .fields
                    .iter()
                    .map(|f| {
                        format!(
                            "    {} {} : {}; // bit {}",
                            self.type_name(&f.ty),
                            f.name,
                            f.len,
                            f.pos
                        )
                    })
                    .collect();
                code(format!(
                    "bits {}: {} {{\n{}\n}}",
                    b.name,
                    self.type_name(&b.backing),
                    fields.join("\n")
                ))
            }
            Sym::Field(s, i) => {
                let (n, t) = &p.structs[s].fields[i];
                code(format!("{} {}.{n}", self.type_name(t), p.structs[s].name))
            }
            Sym::Variant(e, i) => {
                let (n, v) = &p.enums[e].variants[i];
                code(format!("{}.{n} = {v}", p.enums[e].name))
            }
            Sym::BitField(b, i) => {
                let f = &p.bits[b].fields[i];
                let last = f.pos + f.len - 1;
                format!(
                    "{}\n\nbits {}..{last}",
                    code(format!(
                        "{} {}.{}",
                        self.type_name(&f.ty),
                        p.bits[b].name,
                        f.name
                    )),
                    f.pos
                )
            }
            Sym::File(f) => format!("`{}`", self.files[f].path.display()),
        })
    }

    /// Completions at `at` in `file`, whose current text is `src` (perhaps newer than what was
    /// analyzed, as while typing).
    pub fn complete(&self, file: usize, src: &str, at: usize) -> Vec<Completion> {
        let at = at.min(src.len());
        let start = src[..at]
            .rfind(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .map_or(0, |i| i + 1);
        if src[..start].ends_with('.') {
            return self.members(file, src, start - 1);
        }
        // Scopes come from the analyzed text, which may be older than `src`.
        let at = self.old_offset(file, src, at);
        let mut out = Vec::new();
        let add = |out: &mut Vec<Completion>, label: &str, kind: Kind, detail: String| {
            if !out.iter().any(|c: &Completion| c.label == label) {
                out.push(Completion {
                    label: label.into(),
                    kind,
                    detail,
                });
            }
        };
        if let Some(p) = self.program() {
            // Locals in scope, innermost first.
            if let Some(f) = self.fn_at(file, at) {
                if let Some(m) = &self.module {
                    for v in m.fns[f].vars.iter().rev() {
                        if v.scope.start as usize <= at && at <= v.scope.end as usize {
                            let l = &p.fns[f].locals[v.local];
                            add(&mut out, &l.name, Kind::Variable, self.type_name(&l.ty));
                        }
                    }
                } else {
                    for l in &p.fns[f].locals {
                        add(&mut out, &l.name, Kind::Variable, self.type_name(&l.ty));
                    }
                }
            }
            let visible = |def_file: usize, public: bool| {
                def_file == file || (public && self.files[file].imports.contains(&Some(def_file)))
            };
            for (f, info) in p.fns.iter().enumerate() {
                if info.interrupt.is_none() && visible(info.file, self.public(Sym::Fn(f))) {
                    add(&mut out, &info.name, Kind::Function, self.signature(f));
                }
            }
            for (g, info) in p.globals.iter().enumerate() {
                if visible(info.file, self.public(Sym::Global(g))) {
                    add(
                        &mut out,
                        &info.name,
                        Kind::Variable,
                        self.type_name(&info.ty),
                    );
                }
            }
            for (i, s) in p.structs.iter().enumerate() {
                if visible(s.file, self.public(Sym::Struct(i))) {
                    add(&mut out, &s.name, Kind::Type, "struct".into());
                }
            }
            for (i, e) in p.enums.iter().enumerate() {
                if visible(e.file, self.public(Sym::Enum(i))) {
                    add(&mut out, &e.name, Kind::Type, "enum".into());
                }
            }
            for (i, b) in p.bits.iter().enumerate() {
                let def_file = p.index.defs.get(&Sym::Bits(i)).map_or(usize::MAX, |d| d.0);
                if visible(def_file, self.public(Sym::Bits(i))) {
                    add(&mut out, &b.name, Kind::Type, "bits".into());
                }
            }
        }
        for t in TYPES {
            add(&mut out, t, Kind::Type, "built-in type".into());
        }
        for b in BUILTINS {
            add(&mut out, b, Kind::Function, "built-in".into());
        }
        for (k, kind) in lexer::KEYWORDS {
            if !matches!(kind, TokenKind::KwUnion | TokenKind::KwAsm) {
                add(&mut out, k, Kind::Keyword, String::new());
            }
        }
        out
    }

    /// Where `at` in `src`, a newer text of `file`, was in the analyzed text: past the edit, it
    /// shifts with it; inside it, it is where the edit starts.
    fn old_offset(&self, file: usize, src: &str, at: usize) -> usize {
        let old = &self.files[file].src;
        let (a, b) = (old.as_bytes(), src.as_bytes());
        let prefix = a.iter().zip(b).take_while(|(x, y)| x == y).count();
        let room = a.len().min(b.len()) - prefix;
        let suffix = a
            .iter()
            .rev()
            .zip(b.iter().rev())
            .take(room)
            .take_while(|(x, y)| x == y)
            .count();
        if at <= prefix {
            at
        } else if at >= b.len() - suffix {
            at + a.len() - b.len()
        } else {
            prefix
        }
    }

    /// Whether the item `sym` names is `public`.
    fn public(&self, sym: Sym) -> bool {
        let Some((file, span)) = self.program().and_then(|p| p.index.defs.get(&sym)) else {
            return false;
        };
        self.files[*file]
            .module
            .items
            .iter()
            .any(|i| i.public && i.span.start <= span.start && span.end <= i.span.end)
    }

    /// The function whose body holds `at`.
    fn fn_at(&self, file: usize, at: usize) -> Option<usize> {
        let p = self.program()?;
        let decl = self.files[file]
            .module
            .items
            .iter()
            .find_map(|i| match &i.kind {
                ItemKind::Fn(f) if i.span.start <= at && at <= i.span.end => Some(f),
                _ => None,
            })?;
        p.fns
            .iter()
            .position(|f| f.file == file && f.name == decl.name.name)
    }

    /// Fields, variants, or `len` after the `.` at `dot` in `src`. The chain of names, fields,
    /// and indexes before the dot is read from the text, so it works while the file does not
    /// parse.
    fn members(&self, file: usize, src: &str, dot: usize) -> Vec<Completion> {
        let Some(p) = self.program() else {
            return Vec::new();
        };
        let Some(chain) = chain_before(src, dot) else {
            return Vec::new();
        };
        let (first, rest) = chain.split_first().expect("a chain has a name");
        let Link::Name(name) = first else {
            return Vec::new();
        };
        let mut ty = match self.lookup(file, name, self.old_offset(file, src, dot)) {
            Some(t) => t,
            None => {
                // An enum's name: its variants.
                let Some(id) = p.enums.iter().position(|e| &e.name == name) else {
                    return Vec::new();
                };
                if !rest.is_empty() {
                    return Vec::new();
                }
                return p.enums[id]
                    .variants
                    .iter()
                    .map(|(n, v)| Completion {
                        label: n.clone(),
                        kind: Kind::Variant,
                        detail: format!("= {v}"),
                    })
                    .collect();
            }
        };
        for link in rest {
            if let Ty::Ptr(t, _) = ty {
                ty = *t;
            }
            ty = match (link, ty) {
                (Link::Index, Ty::Array(el, _) | Ty::Slice(el, _, _)) => *el,
                (Link::Name(n), Ty::Struct(i)) => {
                    match p.structs[i].fields.iter().find(|f| &f.0 == n) {
                        Some((_, t)) => t.clone(),
                        None => return Vec::new(),
                    }
                }
                (Link::Name(n), Ty::Bits(i)) => {
                    match p.bits[i].fields.iter().find(|f| &f.name == n) {
                        Some(f) => f.ty.clone(),
                        None => return Vec::new(),
                    }
                }
                _ => return Vec::new(),
            };
        }
        if let Ty::Ptr(t, _) = ty {
            ty = *t;
        }
        let field = |label: &str, ty: &Ty| Completion {
            label: label.into(),
            kind: Kind::Field,
            detail: self.type_name(ty),
        };
        match &ty {
            Ty::Struct(i) => p.structs[*i]
                .fields
                .iter()
                .map(|(n, t)| field(n, t))
                .collect(),
            Ty::Bits(i) => p.bits[*i]
                .fields
                .iter()
                .filter(|f| f.name != "_")
                .map(|f| field(&f.name, &f.ty))
                .collect(),
            Ty::Array(..) | Ty::Slice(..) => vec![field("len", &Ty::U16)],
            _ => Vec::new(),
        }
    }

    /// The type of variable `name` as seen at `at` in `file`: a local in scope, or a global.
    fn lookup(&self, file: usize, name: &str, at: usize) -> Option<Ty> {
        let p = self.program()?;
        if let Some(f) = self.fn_at(file, at) {
            let locals = &p.fns[f].locals;
            let found = match &self.module {
                Some(m) => m.fns[f]
                    .vars
                    .iter()
                    .rev()
                    .find(|v| {
                        locals[v.local].name == name
                            && v.scope.start as usize <= at
                            && at <= v.scope.end as usize
                    })
                    .map(|v| v.local),
                None => locals.iter().rposition(|l| l.name == name),
            };
            if let Some(i) = found {
                return Some(locals[i].ty.clone());
            }
        }
        p.globals
            .iter()
            .filter(|g| g.name == name)
            .min_by_key(|g| g.file != file)
            .map(|g| g.ty.clone())
    }

    /// Hints to show inline in `file`: parameter names before arguments, and each function's
    /// costs before its body. Each is a byte offset and a label.
    pub fn inlay_hints(&self, file: usize) -> Vec<(usize, String)> {
        let Some(p) = self.program() else {
            return Vec::new();
        };
        let mut out = Vec::new();
        ast::walk_exprs(&self.files[file].module, &mut |e| {
            let ExprKind::Call(callee, args) = &e.kind else {
                return;
            };
            let Some(Sym::Fn(f)) = self.symbol_at(file, callee.span.start) else {
                return;
            };
            for (arg, local) in args.iter().zip(&p.fns[f].locals) {
                let same = matches!(&arg.kind, ExprKind::Name(n) if *n == local.name);
                if !same {
                    out.push((arg.span.start, format!("{}:", local.name)));
                }
            }
        });
        for item in &self.files[file].module.items {
            let ItemKind::Fn(decl) = &item.kind else {
                continue;
            };
            let Some(f) = p
                .fns
                .iter()
                .position(|f| f.file == file && f.name == decl.name.name)
            else {
                continue;
            };
            if let Some(c) = self.costs(f) {
                out.push((decl.body.span.start, c));
            }
        }
        out.sort();
        out
    }
}

/// A step of a chain like `a.b[i].c`.
#[derive(Debug, PartialEq)]
enum Link {
    Name(String),
    Index,
}

/// The chain of names and indexes that ends at `end` in `src`, first first.
fn chain_before(src: &str, end: usize) -> Option<Vec<Link>> {
    let b = src.as_bytes();
    let mut at = end;
    let mut out = Vec::new();
    let skip_space = |mut at: usize| {
        while at > 0 && b[at - 1].is_ascii_whitespace() {
            at -= 1;
        }
        at
    };
    loop {
        at = skip_space(at);
        if at > 0 && b[at - 1] == b']' {
            let mut depth = 0;
            loop {
                at = at.checked_sub(1)?;
                match b[at] {
                    b']' => depth += 1,
                    b'[' => {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    _ => {}
                }
            }
            out.push(Link::Index);
            continue;
        }
        let stop = at;
        while at > 0 && (b[at - 1].is_ascii_alphanumeric() || b[at - 1] == b'_') {
            at -= 1;
        }
        if at == stop {
            return None;
        }
        out.push(Link::Name(src[at..stop].to_string()));
        let before = skip_space(at);
        if before > 0 && b[before - 1] == b'.' {
            at = before - 1;
            continue;
        }
        break;
    }
    out.reverse();
    matches!(out.first(), Some(Link::Name(_))).then_some(out)
}
#[cfg(test)]
mod tests {
    use super::*;

    const MAIN: &str = "import \"lib.spk\";
enum Dir { Up, Down }
u8 g;
u8 add(u8 a, u8 b) {
    u8 s = a + b;
    return s;
}
void main() {
    P p = {1, 2};
    g = add(p.x, twice(p.y));
    Dir d = Dir.Up;
}
";
    const LIB: &str = "public struct P { u8 x; u8 y; }\npublic u8 twice(u8 v) { return v * 2; }\n";

    fn analysis(main: &str) -> Analysis {
        let dir = std::env::temp_dir().join(format!("sprk-ide-{}", std::process::id()));
        let main = main.to_string();
        Analysis::new(
            &dir.join("main.spk"),
            |p| {
                if p.ends_with("main.spk") {
                    Ok(main.clone().into_bytes())
                } else if p.ends_with("lib.spk") {
                    Ok(LIB.as_bytes().to_vec())
                } else {
                    Err(std::io::ErrorKind::NotFound.into())
                }
            },
            OptLevel::O0,
        )
        .unwrap()
    }

    fn at(src: &str, needle: &str, nth: usize) -> usize {
        src.match_indices(needle).nth(nth).unwrap().0
    }

    #[test]
    fn definitions_and_references() {
        let a = analysis(MAIN);
        assert!(a.diags.is_empty(), "{:?}", a.diags);
        let lib = a
            .files
            .iter()
            .position(|f| f.path.ends_with("lib.spk"))
            .unwrap();
        let (f, span) = a.definition(0, at(MAIN, "twice", 0)).unwrap();
        assert_eq!((f, &LIB[span]), (lib, "twice"));
        let (f, span) = a.definition(0, at(MAIN, "s;", 0)).unwrap();
        assert_eq!((f, span.start), (0, at(MAIN, "s =", 0)));
        let refs = a.references(0, at(MAIN, "add", 1));
        assert_eq!(refs.len(), 2);
        let field = a.references(0, at(MAIN, "p.x", 0) + 2);
        assert_eq!(field.iter().filter(|r| r.0 == lib).count(), 1);
        assert_eq!(a.definition(0, 3).unwrap().0, lib);
    }

    #[test]
    fn hovers_show_types_and_costs() {
        let a = analysis(MAIN);
        let h = a.hover(0, at(MAIN, "add(p", 0)).unwrap();
        assert!(h.contains("u8 add(u8 a, u8 b)"), "{h}");
        assert!(h.contains(" bytes, "), "{h}");
        assert!(h.contains("cycles a call"), "{h}");
        let h = a.hover(0, at(MAIN, "a + b", 0)).unwrap();
        assert!(
            h.contains("u8 a") && h.contains("parameter of `add`"),
            "{h}"
        );
        let h = a.hover(0, at(MAIN, "Up;", 0)).unwrap();
        assert!(h.contains("Dir.Up = 0"), "{h}");
        let h = a.hover(0, at(MAIN, "{1, 2}", 0)).unwrap();
        assert!(h.starts_with("line 9: "), "{h}");
        assert!(h.contains("cycles each time through"), "{h}");
    }

    #[test]
    fn completions_offer_scope_members_and_variants() {
        let a = analysis(MAIN);
        let labels = |c: Vec<Completion>| c.into_iter().map(|c| c.label).collect::<Vec<_>>();
        // While typing `p.` the file does not parse, so the analysis is of the text before.
        let typing = MAIN.replace("Dir d = Dir.Up;", "Dir d = Dir.Up; p.");
        let dot = typing.find("p.\n").unwrap() + 2;
        assert_eq!(labels(a.complete(0, &typing, dot)), ["x", "y"]);
        let variants = at(MAIN, "Up;", 0);
        assert_eq!(labels(a.complete(0, MAIN, variants)), ["Up", "Down"]);
        let inside = at(MAIN, "Dir d", 0);
        let all = labels(a.complete(0, MAIN, inside));
        for want in ["p", "add", "twice", "g", "P", "Dir", "u8", "while"] {
            assert!(all.iter().any(|l| l == want), "missing {want}: {all:?}");
        }
        assert!(
            !all.iter().any(|l| l == "s"),
            "`s` is out of scope: {all:?}"
        );
    }

    #[test]
    fn chains_read_backwards() {
        let src = "x = a.b [i + c[2]] . c.";
        let chain = chain_before(src, src.len() - 1).unwrap();
        let name = |s: &str| Link::Name(s.into());
        assert_eq!(chain, [name("a"), name("b"), Link::Index, name("c")]);
        assert_eq!(chain_before("f(x).", 4), None);
        assert_eq!(chain_before(".", 0), None);
    }

    #[test]
    fn inlay_hints_and_renames() {
        let a = analysis(MAIN);
        let hints = a.inlay_hints(0);
        assert!(
            hints.contains(&(at(MAIN, "p.x", 0), "a:".into())),
            "{hints:?}"
        );
        assert!(
            hints.contains(&(at(MAIN, "p.y", 0), "v:".into())),
            "{hints:?}"
        );
        assert!(
            hints.iter().any(|h| h.1.contains("cycles a call")),
            "{hints:?}"
        );
        let edits = a.rename(0, at(MAIN, "g =", 0), "score").unwrap();
        assert_eq!(edits.len(), 2);
        assert!(a.rename(0, at(MAIN, "g =", 0), "u8").is_err());
        assert!(a.rename(0, at(MAIN, "g =", 0), "two words").is_err());
        assert!(a.rename(0, 3, "x").is_err());
    }

    #[test]
    fn broken_files_still_report() {
        let a = analysis("void main( {");
        assert!(!a.diags.is_empty());
        assert!(a.hover(0, 0).is_none());
        assert!(
            a.complete(0, "void main( {", 3)
                .iter()
                .any(|c| c.label == "u8")
        );
    }
}
