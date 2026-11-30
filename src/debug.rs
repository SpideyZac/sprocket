//! Debug information: what the debugger, the profiler, and the editor need to map a ROM back to
//! its source. Addresses map to functions and statements; names map to variables, read from
//! memory and shown as Sprocket values.

use std::ops::Range;

use crate::codegen::{Code, Rom};
use crate::ir::{Module, SrcPos, VarHome};
use crate::lexer::{self, TokenKind as T};
use crate::load::SourceFile;
use crate::sema::{BitsInfo, Program, Ty};

/// Where each line of a source file starts.
#[derive(Debug, Clone)]
pub struct Lines {
    starts: Vec<u32>,
}

impl Lines {
    pub fn new(src: &str) -> Lines {
        let mut starts = vec![0];
        starts.extend(src.match_indices('\n').map(|(i, _)| i as u32 + 1));
        Lines { starts }
    }

    /// The line (from 0) holding byte `at`.
    pub fn line(&self, at: u32) -> u32 {
        (self.starts.partition_point(|&s| s <= at) - 1) as u32
    }

    /// Where line `line` (from 0) starts, or `None` past the end.
    pub fn start(&self, line: u32) -> Option<u32> {
        self.starts.get(line as usize).copied()
    }

    pub fn count(&self) -> u32 {
        self.starts.len() as u32
    }
}

pub struct File {
    pub path: String,
    pub src: String,
    pub lines: Lines,
}

pub struct Function {
    pub name: String,
    pub file: usize,
    /// Where its code is, if it is in the ROM.
    pub code: Option<Range<u16>>,
    /// Its parameters and locals, when the build kept them in known places (`-O0`).
    pub vars: Vec<Var>,
}

pub struct Var {
    pub name: String,
    pub ty: Ty,
    pub addr: u16,
    /// The source range where the name is in scope.
    pub scope: Range<u32>,
}

pub struct Global {
    pub name: String,
    pub file: usize,
    pub ty: Ty,
    /// `None` when the build left it out.
    pub addr: Option<u16>,
}

struct Struct {
    name: String,
    fields: Vec<(String, Ty)>,
}

struct Enum {
    name: String,
    variants: Vec<(String, i64)>,
}

pub struct Info {
    pub files: Vec<File>,
    pub fns: Vec<Function>,
    pub globals: Vec<Global>,
    /// Where each statement's code starts, in address order.
    pub lines: Vec<(u16, SrcPos)>,
    pub code: Vec<(Range<u16>, Code)>,
    structs: Vec<Struct>,
    enums: Vec<Enum>,
    bits: Vec<BitsInfo>,
}

/// A value the debugger shows: in memory at an address, or computed.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    At(Ty, u16),
    Int(Ty, i64),
}

impl Info {
    /// `module` is the IR before optimization, as `build` made it.
    pub fn new(files: &[SourceFile], program: &Program, module: &Module, rom: &Rom) -> Info {
        let fns = module
            .fns
            .iter()
            .enumerate()
            .map(|(i, f)| {
                let code = rom.debug.code.iter().find_map(|(r, c)| {
                    (*c == Code::Function(i) && !r.is_empty()).then(|| r.clone())
                });
                let vars = match &rom.debug.vregs {
                    Some(vregs) if code.is_some() => f
                        .vars
                        .iter()
                        .map(|v| {
                            let local = &program.fns[i].locals[v.local];
                            Var {
                                name: local.name.clone(),
                                ty: local.ty.clone(),
                                addr: match v.home {
                                    VarHome::Reg(r) => vregs[i][r.0 as usize],
                                    VarHome::Slot(s) => rom.debug.slots[i][s.0 as usize],
                                },
                                scope: v.scope.clone(),
                            }
                        })
                        .collect(),
                    _ => Vec::new(),
                };
                Function {
                    name: f.name.clone(),
                    file: f.file,
                    code,
                    vars,
                }
            })
            .collect();
        let globals = program
            .globals
            .iter()
            .zip(&rom.globals)
            .map(|(g, &addr)| Global {
                name: g.name.clone(),
                file: g.file,
                ty: g.ty.clone(),
                addr: (addr != 0).then_some(addr),
            })
            .collect();
        Info {
            files: files
                .iter()
                .map(|f| File {
                    path: f.path.display().to_string().replace('\\', "/"),
                    lines: Lines::new(&f.src),
                    src: f.src.clone(),
                })
                .collect(),
            fns,
            globals,
            lines: rom.debug.lines.clone(),
            code: rom.debug.code.clone(),
            structs: program
                .structs
                .iter()
                .map(|s| Struct {
                    name: s.name.clone(),
                    fields: s.fields.clone(),
                })
                .collect(),
            enums: program
                .enums
                .iter()
                .map(|e| Enum {
                    name: e.name.clone(),
                    variants: e.variants.clone(),
                })
                .collect(),
            bits: program.bits.clone(),
        }
    }

    /// What code `pc` is in.
    pub fn code_at(&self, pc: u16) -> Option<Code> {
        let i = self.code.partition_point(|(r, _)| r.start <= pc);
        let (r, c) = self.code.get(i.checked_sub(1)?)?;
        r.contains(&pc).then_some(*c)
    }

    /// The function `pc` is in.
    pub fn fn_at(&self, pc: u16) -> Option<usize> {
        match self.code_at(pc)? {
            Code::Function(f) => Some(f),
            _ => None,
        }
    }

    /// The statement `pc` is in: the last one starting at or before it in its function, or the
    /// function's header before the first.
    pub fn pos_at(&self, pc: u16) -> Option<SrcPos> {
        let f = self.fn_at(pc)?;
        let range = self.fns[f].code.clone()?;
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

    /// The file and line (from 0) of a position.
    pub fn line_of(&self, p: SrcPos) -> (usize, u32) {
        let file = p.file as usize;
        (file, self.files[file].lines.line(p.at))
    }

    /// `path:line` (line from 1) of a position, for people.
    pub fn describe(&self, p: SrcPos) -> String {
        let (file, line) = self.line_of(p);
        format!("{}:{}", self.files[file].path, line + 1)
    }

    /// Where the code of the first line at or after `line` (from 0) in `file` that has any starts:
    /// that line, and the start of each of its statements' code.
    pub fn line_addrs(&self, file: usize, line: u32) -> Option<(u32, Vec<u16>)> {
        let lines = &self.files.get(file)?.lines;
        let mut best: Option<(u32, Vec<u16>)> = None;
        for &(a, p) in &self.lines {
            if p.file as usize != file || self.fn_at(a).is_none() {
                continue;
            }
            let l = lines.line(p.at);
            if l < line {
                continue;
            }
            match &mut best {
                Some((bl, addrs)) if *bl == l => {
                    if !addrs.contains(&a) {
                        addrs.push(a);
                    }
                }
                Some((bl, _)) if *bl < l => {}
                _ => best = Some((l, vec![a])),
            }
        }
        best
    }

    /// A function by name, preferring one in `file`.
    pub fn fn_named(&self, name: &str) -> Option<usize> {
        let mut found = self.fns.iter().enumerate().filter(|(_, f)| f.name == name);
        found.next().map(|(i, _)| i)
    }

    /// The variables of function `f` in scope at `p`, innermost last.
    pub fn vars_at(&self, f: usize, p: SrcPos) -> Vec<&Var> {
        let func = &self.fns[f];
        if p.file as usize != func.file {
            return Vec::new();
        }
        func.vars
            .iter()
            .filter(|v| v.scope.start <= p.at && p.at < v.scope.end)
            .collect()
    }

    pub fn size(&self, ty: &Ty) -> u16 {
        match ty {
            Ty::U8 | Ty::I8 | Ty::Bool | Ty::Enum(_) => 1,
            Ty::Bits(b) => self.size(&self.bits[*b].backing),
            Ty::Fix(i, f) => u16::from(i + f) / 8,
            Ty::U16 | Ty::I16 | Ty::Ptr(..) => 2,
            Ty::Slice(..) => 4,
            Ty::Array(el, n) => self.size(el) * n,
            Ty::Struct(id) => self.structs[*id]
                .fields
                .iter()
                .map(|(_, t)| self.size(t))
                .sum(),
            Ty::Void | Ty::IntLit | Ty::Error => 0,
        }
    }

    /// The name of a type, as the source writes it.
    pub fn type_name(&self, ty: &Ty) -> String {
        match ty {
            Ty::U8 => "u8".into(),
            Ty::I8 => "i8".into(),
            Ty::U16 => "u16".into(),
            Ty::I16 => "i16".into(),
            Ty::Bool => "bool".into(),
            Ty::Fix(i, f) => format!("fix{i}_{f}"),
            Ty::Void => "void".into(),
            Ty::Ptr(t, io) => {
                let io = if *io { "io " } else { "" };
                format!("{io}{}*", self.type_name(t))
            }
            Ty::Array(t, n) => format!("{}[{n}]", self.type_name(t)),
            Ty::Slice(t, _, _) => format!("{}[]", self.type_name(t)),
            Ty::Struct(id) => self.structs[*id].name.clone(),
            Ty::Enum(id) => self.enums[*id].name.clone(),
            Ty::Bits(id) => self.bits[*id].name.clone(),
            Ty::IntLit => "integer".into(),
            Ty::Error => "?".into(),
        }
    }

    /// The fields or elements of a value in memory, for showing it as a tree: their names, types,
    /// and addresses. Empty for a scalar.
    pub fn children(&self, ty: &Ty, addr: u16, mem: &dyn Fn(u16) -> u8) -> Vec<(String, Value)> {
        let word = |a: u16| u16::from_le_bytes([mem(a), mem(a.wrapping_add(1))]);
        match ty {
            Ty::Struct(id) => {
                let mut at = addr;
                self.structs[*id]
                    .fields
                    .iter()
                    .map(|(n, t)| {
                        let v = (n.clone(), Value::At(t.clone(), at));
                        at = at.wrapping_add(self.size(t));
                        v
                    })
                    .collect()
            }
            Ty::Array(el, n) => {
                let size = self.size(el);
                (0..*n)
                    .map(|i| {
                        let at = addr.wrapping_add(i.wrapping_mul(size));
                        (format!("[{i}]"), Value::At((**el).clone(), at))
                    })
                    .collect()
            }
            Ty::Slice(el, _, _) => {
                let (start, len) = (word(addr), word(addr.wrapping_add(2)));
                let size = self.size(el);
                (0..len.min(MAX_ELEMENTS))
                    .map(|i| {
                        let at = start.wrapping_add(i.wrapping_mul(size));
                        (format!("[{i}]"), Value::At((**el).clone(), at))
                    })
                    .collect()
            }
            Ty::Bits(id) => {
                let raw = self.read_int(ty, addr, mem) as u16;
                self.bits[*id]
                    .fields
                    .iter()
                    .filter(|f| f.name != "_")
                    .map(|f| {
                        let v = (raw >> f.pos) & ((1u16 << f.len) - 1);
                        (f.name.clone(), Value::Int(f.ty.clone(), i64::from(v)))
                    })
                    .collect()
            }
            _ => Vec::new(),
        }
    }

    fn read_int(&self, ty: &Ty, addr: u16, mem: &dyn Fn(u16) -> u8) -> i64 {
        let lo = mem(addr);
        if self.size(ty) == 1 {
            return match ty {
                Ty::I8 | Ty::Fix(..) => i64::from(lo as i8),
                _ => i64::from(lo),
            };
        }
        let v = u16::from_le_bytes([lo, mem(addr.wrapping_add(1))]);
        match ty {
            Ty::I16 | Ty::Fix(..) => i64::from(v as i16),
            _ => i64::from(v),
        }
    }

    /// Shows a value as Sprocket would write it.
    pub fn show(&self, v: &Value, mem: &dyn Fn(u16) -> u8) -> String {
        self.show_depth(v, mem, 0)
    }

    fn show_depth(&self, v: &Value, mem: &dyn Fn(u16) -> u8, depth: usize) -> String {
        let (ty, n) = match v {
            Value::Int(ty, n) => (ty, *n),
            Value::At(ty, addr) => match ty {
                Ty::Struct(_) | Ty::Array(..) | Ty::Slice(..) | Ty::Bits(_) => {
                    if depth > 3 {
                        return "{...}".into();
                    }
                    let items = self.children(ty, *addr, mem);
                    let named = matches!(ty, Ty::Struct(_) | Ty::Bits(_));
                    let mut parts: Vec<String> = items
                        .iter()
                        .take(usize::from(MAX_ELEMENTS))
                        .map(|(n, v)| {
                            let s = self.show_depth(v, mem, depth + 1);
                            if named { format!("{n}: {s}") } else { s }
                        })
                        .collect();
                    let total = match ty {
                        Ty::Array(_, n) => usize::from(*n),
                        Ty::Slice(..) => usize::from(u16::from_le_bytes([
                            mem(addr.wrapping_add(2)),
                            mem(addr.wrapping_add(3)),
                        ])),
                        _ => items.len(),
                    };
                    if total > parts.len() {
                        parts.push(format!("... {} more", total - parts.len()));
                    }
                    return if named {
                        format!("{{{}}}", parts.join(", "))
                    } else {
                        format!("[{}]", parts.join(", "))
                    };
                }
                _ => (ty, self.read_int(ty, *addr, mem)),
            },
        };
        match ty {
            Ty::Bool => match n {
                0 => "false".into(),
                1 => "true".into(),
                n => format!("true ({n:#04x})"),
            },
            Ty::Fix(_, f) => {
                let v = n as f64 / f64::from(1u32 << f);
                format!("{v}")
            }
            Ty::Enum(id) => {
                let e = &self.enums[*id];
                match e.variants.iter().find(|(_, v)| *v == n) {
                    Some((name, _)) => format!("{}.{name}", e.name),
                    None => format!("{}({n})", e.name),
                }
            }
            Ty::Ptr(..) => format!("{:#06x}", n as u16),
            _ => n.to_string(),
        }
    }

    /// Evaluates a watch expression: a name, then any mix of `.field`, `[index]`, and `.len`;
    /// `*p` dereferences. Names are looked up in `scope`'s variables first (innermost wins),
    /// then globals, preferring `file`'s.
    pub fn eval(
        &self,
        expr: &str,
        scope: &[&Var],
        file: Option<usize>,
        mem: &dyn Fn(u16) -> u8,
    ) -> Result<Value, String> {
        let (tokens, errors) = lexer::lex(expr);
        if !errors.is_empty() {
            return Err(format!("cannot read `{expr}`"));
        }
        let toks: Vec<(T, &str)> = tokens
            .iter()
            .filter(|t| !t.kind.is_trivia())
            .map(|t| (t.kind, &expr[t.span.clone()]))
            .collect();
        let mut p = Eval {
            info: self,
            toks: &toks,
            at: 0,
            scope,
            file,
            mem,
        };
        let v = p.expr()?;
        match toks.get(p.at) {
            None => Ok(v),
            Some((_, text)) => Err(format!("unexpected `{text}`")),
        }
    }
}

/// Elements shown of an array or slice.
const MAX_ELEMENTS: u16 = 64;

struct Eval<'a> {
    info: &'a Info,
    toks: &'a [(T, &'a str)],
    at: usize,
    scope: &'a [&'a Var],
    file: Option<usize>,
    mem: &'a dyn Fn(u16) -> u8,
}

impl<'a> Eval<'a> {
    fn peek(&self) -> Option<T> {
        self.toks.get(self.at).map(|t| t.0)
    }

    fn next(&mut self) -> Option<(T, &'a str)> {
        let t = self.toks.get(self.at).copied();
        self.at += 1;
        t
    }

    fn word(&self, a: u16) -> u16 {
        u16::from_le_bytes([(self.mem)(a), (self.mem)(a.wrapping_add(1))])
    }

    /// Integer arithmetic over places: `ps[i + 1]`, `x * 2`.
    fn expr(&mut self) -> Result<Value, String> {
        self.binary(0)
    }

    fn binary(&mut self, min: u8) -> Result<Value, String> {
        let mut v = self.unary()?;
        while let Some(op) = self.peek() {
            let prec = match op {
                T::Pipe => 1,
                T::Caret => 2,
                T::Amp => 3,
                T::Shl | T::Shr => 4,
                T::Plus | T::Minus => 5,
                T::Star | T::Slash | T::Percent => 6,
                _ => break,
            };
            if prec < min {
                break;
            }
            self.at += 1;
            let a = self.int(&v)?;
            let rhs = self.binary(prec + 1)?;
            let b = self.int(&rhs)?;
            let n = match op {
                T::Pipe => a | b,
                T::Caret => a ^ b,
                T::Amp => a & b,
                T::Shl => a.checked_shl(b.clamp(0, 63) as u32).unwrap_or(0),
                T::Shr => a >> b.clamp(0, 63),
                T::Plus => a.wrapping_add(b),
                T::Minus => a.wrapping_sub(b),
                T::Star => a.wrapping_mul(b),
                T::Slash => a.checked_div(b).ok_or("division by zero")?,
                _ => a.checked_rem(b).ok_or("division by zero")?,
            };
            v = Value::Int(Ty::IntLit, n);
        }
        Ok(v)
    }

    /// An integer operand's value.
    fn int(&self, v: &Value) -> Result<i64, String> {
        match v {
            Value::Int(_, n) => Ok(*n),
            Value::At(t, a) if self.info.size(t) <= 2 && !matches!(t, Ty::Struct(_)) => {
                if matches!(t, Ty::Array(..)) {
                    return Err("arithmetic needs numbers".into());
                }
                Ok(self.info.read_int(t, *a, self.mem))
            }
            Value::At(..) => Err("arithmetic needs numbers".into()),
        }
    }

    fn unary(&mut self) -> Result<Value, String> {
        if self.peek() == Some(T::Minus) {
            self.at += 1;
            let v = self.unary()?;
            return Ok(Value::Int(Ty::IntLit, -self.int(&v)?));
        }
        if self.peek() == Some(T::Star) {
            self.at += 1;
            let v = self.unary()?;
            return match self.deref(v)? {
                (Ty::Ptr(t, _), a) => Ok(Value::At(*t, a)),
                _ => Err("only pointers can be dereferenced".into()),
            };
        }
        let mut v = self.primary()?;
        loop {
            match self.peek() {
                Some(T::Dot) => {
                    self.at += 1;
                    let Some((T::Ident, name)) = self.next() else {
                        return Err("expected a field name after `.`".into());
                    };
                    v = self.field(v, name)?;
                }
                Some(T::LBracket) => {
                    self.at += 1;
                    let i = self.expr()?;
                    if self.next().map(|t| t.0) != Some(T::RBracket) {
                        return Err("expected `]`".into());
                    }
                    v = self.index(v, i)?;
                }
                _ => return Ok(v),
            }
        }
    }

    fn primary(&mut self) -> Result<Value, String> {
        match self.next() {
            Some((T::Int, text)) => crate::lower::parse_int(text)
                .map(|n| Value::Int(Ty::IntLit, n as i64))
                .ok_or_else(|| format!("`{text}` is too large")),
            Some((T::LParen, _)) => {
                let v = self.expr()?;
                match self.next() {
                    Some((T::RParen, _)) => Ok(v),
                    _ => Err("expected `)`".into()),
                }
            }
            Some((T::Ident, name)) => {
                if let Some(v) = self.scope.iter().rev().find(|v| v.name == name) {
                    return Ok(Value::At(v.ty.clone(), v.addr));
                }
                let mut globals = self.info.globals.iter().filter(|g| g.name == name);
                let first = globals.next();
                let g = first
                    .into_iter()
                    .chain(globals)
                    .min_by_key(|g| Some(g.file) != self.file)
                    .ok_or_else(|| format!("no variable `{name}` here"))?;
                match g.addr {
                    Some(a) => Ok(Value::At(g.ty.clone(), a)),
                    None => Err(format!("`{name}` was optimized out")),
                }
            }
            Some((_, text)) => Err(format!("unexpected `{text}`")),
            None => Err("expected a name".into()),
        }
    }

    /// Follows pointers down to a value in memory.
    fn deref(&self, v: Value) -> Result<(Ty, u16), String> {
        match v {
            Value::At(Ty::Ptr(t, io), a) => Ok((Ty::Ptr(t, io), self.word(a))),
            Value::At(t, a) => Ok((t, a)),
            Value::Int(..) => Err("a number has no fields or elements".into()),
        }
    }

    /// `v` itself, or what it points to.
    fn through(&self, v: Value) -> Result<(Ty, u16), String> {
        match self.deref(v)? {
            (Ty::Ptr(t, _), a) => Ok((*t, a)),
            other => Ok(other),
        }
    }

    fn field(&self, v: Value, name: &str) -> Result<Value, String> {
        let (ty, addr) = self.through(v)?;
        if name == "len" {
            match &ty {
                Ty::Array(_, n) => return Ok(Value::Int(Ty::U16, i64::from(*n))),
                Ty::Slice(..) => {
                    return Ok(Value::Int(
                        Ty::U16,
                        i64::from(self.word(addr.wrapping_add(2))),
                    ));
                }
                _ => {}
            }
        }
        let fields = self.info.children(&ty, addr, self.mem);
        if !matches!(ty, Ty::Struct(_) | Ty::Bits(_)) {
            return Err(format!("`{}` has no fields", self.info.type_name(&ty)));
        }
        fields
            .into_iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v)
            .ok_or_else(|| format!("`{}` has no field `{name}`", self.info.type_name(&ty)))
    }

    fn index(&self, v: Value, i: Value) -> Result<Value, String> {
        let i = match i {
            Value::Int(_, n) => n,
            Value::At(ref t, a) if matches!(t, Ty::U8 | Ty::U16 | Ty::I8 | Ty::I16) => {
                self.info.read_int(t, a, self.mem)
            }
            Value::At(..) => return Err("an index must be an integer".into()),
        };
        let (ty, addr) = self.through(v)?;
        let (el, len, start) = match &ty {
            Ty::Array(el, n) => ((**el).clone(), i64::from(*n), addr),
            Ty::Slice(el, _, _) => (
                (**el).clone(),
                i64::from(self.word(addr.wrapping_add(2))),
                self.word(addr),
            ),
            _ => return Err(format!("`{}` cannot be indexed", self.info.type_name(&ty))),
        };
        if !(0..len).contains(&i) {
            return Err(format!("index {i} is out of bounds (length {len})"));
        }
        let at = start.wrapping_add((i as u16).wrapping_mul(self.info.size(&el)));
        Ok(Value::At(el, at))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codegen::{self, OptLevel, Options};
    use crate::emu::Gameboy;
    use crate::{build, load, sema};

    const SRC: &str = "struct P { u8 x; i8 y; }
enum Dir { Up, Down }
u16 total = 0;
P ps[2] = {{1, -2}, {3, 4}};
u16 add(u16 a, u8 b) {
    u16 s = a + b;
    return s;
}
void main() {
    Dir d = Dir.Down;
    fix8_8 f = (fix8_8)3 / 2;

    for (u8 i = 0; i < 3; i++) {
        total = add(total, i);
    }
    u8 grid[2][2] = {{1, 2}, {3, 4}};
    total = total + (u16)grid[1][0];
}
";

    fn info(opt: OptLevel) -> (Info, Gameboy) {
        let (files, diags) = load::load_mem(&[("main.spk", SRC)]);
        assert!(diags.is_empty(), "{diags:?}");
        let (program, diags) = sema::check(&files);
        assert!(diags.is_empty(), "{diags:?}");
        let module = build::build(&files, &program);
        let opts = Options {
            opt,
            ..Options::default()
        };
        let rom = codegen::compile(&module, &opts).unwrap();
        let info = Info::new(&files, &program, &module, &rom);
        (info, Gameboy::new(rom.bytes).unwrap())
    }

    fn run_to(gb: &mut Gameboy, addrs: &[u16]) {
        for _ in 0..1_000_000 {
            gb.step();
            if addrs.contains(&gb.cpu.pc) {
                return;
            }
        }
        panic!("never reached {addrs:x?}");
    }

    #[test]
    fn breaks_on_lines_and_reads_variables() {
        let (info, mut gb) = info(OptLevel::O0);
        // Line 7 (from 1) is `return s;`.
        let (line, addrs) = info.line_addrs(0, 6).unwrap();
        assert_eq!(line, 6);
        for i in 0..3u16 {
            run_to(&mut gb, &addrs);
            let pc = gb.cpu.pc;
            let f = info.fn_at(pc).unwrap();
            assert_eq!(info.fns[f].name, "add");
            let pos = info.pos_at(pc).unwrap();
            assert_eq!(info.describe(pos), "main.spk:7");
            let scope = info.vars_at(f, pos);
            let mem = |a| gb.bus.peek(a);
            let show = |e: &str| info.show(&info.eval(e, &scope, Some(0), &mem).unwrap(), &mem);
            assert_eq!(show("b"), i.to_string());
            assert_eq!(show("s"), (i * (i + 1) / 2).to_string());
            assert_eq!(show("ps"), "[{x: 1, y: -2}, {x: 3, y: 4}]");
            assert_eq!(show("ps[1].y"), "4");
            assert_eq!(show("ps.len"), "2");
            assert_eq!(show("ps[b / 2].x"), show("ps[(b + 0) >> 1].x"));
            assert_eq!(show("-b * 2 + 1"), (1 - 2 * i as i64).to_string());
            assert!(info.eval("ps[2]", &scope, Some(0), &mem).is_err());
            assert!(info.eval("d", &scope, Some(0), &mem).is_err());
        }
        // Line 12 is blank: the breakpoint moves to the loop on line 13.
        let (line, addrs) = info.line_addrs(0, 11).unwrap();
        assert_eq!(line, 12);
        assert!(!addrs.is_empty());
        let (_, addrs) = info.line_addrs(0, 16).unwrap();
        run_to(&mut gb, &addrs);
        let pc = gb.cpu.pc;
        let f = info.fn_at(pc).unwrap();
        let scope = info.vars_at(f, info.pos_at(pc).unwrap());
        let names: Vec<&str> = scope.iter().map(|v| v.name.as_str()).collect();
        assert_eq!(names, ["d", "f", "grid"]);
        let mem = |a| gb.bus.peek(a);
        let show = |e: &str| info.show(&info.eval(e, &scope, Some(0), &mem).unwrap(), &mem);
        assert_eq!(show("d"), "Dir.Down");
        assert_eq!(show("f"), "1.5");
        assert_eq!(show("grid"), "[[1, 2], [3, 4]]");
        assert_eq!(show("total"), "3");
    }

    #[test]
    fn optimized_code_still_maps_lines_and_globals() {
        for opt in [OptLevel::O1, OptLevel::O2, OptLevel::Oz] {
            let (info, mut gb) = info(opt);
            let main = info.fn_named("main").unwrap();
            assert!(info.fns[main].vars.is_empty());
            let (_, addrs) = info.line_addrs(0, 16).unwrap();
            run_to(&mut gb, &addrs);
            assert_eq!(info.fn_at(gb.cpu.pc), Some(main), "{opt:?}");
            let mem = |a| gb.bus.peek(a);
            let v = info.eval("total", &[], Some(0), &mem).unwrap();
            assert_eq!(info.show(&v, &mem), "3", "{opt:?}");
        }
    }

    #[test]
    fn lines_index() {
        let l = Lines::new("a\nbc\r\n\nd");
        assert_eq!(
            (l.line(0), l.line(2), l.line(5), l.line(6), l.line(7)),
            (0, 1, 1, 2, 3)
        );
        assert_eq!((l.start(3), l.start(4), l.count()), (Some(7), None, 4));
    }
}
