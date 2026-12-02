//! Semantic analysis: name resolution, type checking, constant evaluation, and switch exhaustiveness.

use std::collections::HashMap;

use crate::ast::*;
use crate::diag::Diagnostic;
use crate::lexer::Span;
use crate::load::{FileDiagnostic, SourceFile};

/// Checks a loaded program. The `Program` is complete only if there are no diagnostics.
pub fn check(files: &[SourceFile]) -> (Program, Vec<FileDiagnostic>) {
    let mut cx = Checker::new(files);
    cx.run();
    let program = cx.program();
    if cx.diags.is_empty() {
        cx.diags = crate::escape::check(files, &program);
    }
    cx.diags.sort_by_key(|(file, d)| (*file, d.span.start));
    (program, cx.diags)
}

/// What sema learned, for the stages after it. Item ids index these vectors.
#[derive(Debug)]
pub struct Program {
    pub structs: Vec<StructInfo>,
    pub enums: Vec<EnumInfo>,
    pub bits: Vec<BitsInfo>,
    pub globals: Vec<GlobalInfo>,
    pub fns: Vec<FnInfo>,
    /// Per file, indexed by `ExprId`. `None` for expressions sema never evaluated, such as the
    /// enum name in `Dir.Up`.
    pub exprs: Vec<Vec<Option<ExprInfo>>>,
    /// Every name in the source and what it names, for editors.
    pub index: Index,
}

/// A named thing in the program. Ids index [`Program`]'s vectors; a local is its function's
/// and its index there, a member its type's and its index there.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Sym {
    Struct(usize),
    Enum(usize),
    Bits(usize),
    Global(usize),
    Fn(usize),
    Local(usize, usize),
    Field(usize, usize),
    Variant(usize, usize),
    BitField(usize, usize),
    /// A source file, named by an `import`.
    File(usize),
}

#[derive(Debug, Default)]
pub struct Index {
    /// Each name in the source, declarations included: its file, its span, and what it names,
    /// in file and source order.
    pub refs: Vec<(usize, Span, Sym)>,
    /// Where each symbol is declared.
    pub defs: HashMap<Sym, (usize, Span)>,
}

#[derive(Debug)]
pub struct StructInfo {
    pub name: String,
    pub file: usize,
    pub fields: Vec<(String, Ty)>,
}

#[derive(Debug)]
pub struct EnumInfo {
    pub name: String,
    pub file: usize,
    pub variants: Vec<(String, i64)>,
}

#[derive(Debug, Clone)]
pub struct BitsInfo {
    pub name: String,
    /// `u8` or `u16`.
    pub backing: Ty,
    /// From bit 0 up, padding included.
    pub fields: Vec<BitFieldInfo>,
}

#[derive(Debug, Clone)]
pub struct BitFieldInfo {
    /// `_` for padding.
    pub name: String,
    pub ty: Ty,
    pub pos: u8,
    pub len: u8,
    pub access: FieldAccess,
}

#[derive(Debug)]
pub struct GlobalInfo {
    pub name: String,
    pub file: usize,
    pub ty: Ty,
    pub is_const: bool,
    /// The initial value; globals without an initializer start zeroed.
    pub init: Option<Const>,
    /// The fixed hardware address from `at(addr)`. Every access to such a global is observable.
    pub addr: Option<u16>,
    /// `oam_dma` copies from it, so it must start at a multiple of 256.
    pub dma_source: bool,
    /// `fast_ram`: it must live in high RAM.
    pub fast: bool,
    /// `sram`: battery-backed save data.
    pub sram: bool,
    /// The ROM bank from `bank(n)`.
    pub bank: Option<u16>,
}

#[derive(Debug)]
pub struct FnInfo {
    pub name: String,
    pub file: usize,
    pub params: Vec<Ty>,
    pub ret: Ty,
    /// Parameters first, then each local declaration in source order.
    pub locals: Vec<LocalInfo>,
    /// The interrupt this function handles.
    pub interrupt: Option<Interrupt>,
    pub hints: FnHints,
    /// Its `cycles` and `bytes` budgets.
    pub budget: Budget,
    /// The ROM bank from `bank(n)`.
    pub bank: Option<u16>,
    /// A `test` function, which `sprk test` runs in place of `main`.
    pub test: bool,
}

#[derive(Debug, Clone)]
pub struct LocalInfo {
    pub name: String,
    pub ty: Ty,
    /// Its address is taken before it is assigned, so it starts zeroed at its declaration.
    pub zeroed: bool,
}

#[derive(Debug, Clone)]
pub struct ExprInfo {
    /// The expression's own type. Untyped literals have `Ty::IntLit`.
    pub ty: Ty,
    /// The type its value implicitly converts to where it is used, if different from `ty`.
    pub converted: Option<Ty>,
    /// The compile-time value, in the representation of `converted` if set, else of `ty`.
    pub value: Option<Const>,
    /// What a name refers to, or the function a call calls.
    pub res: Option<Res>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Res {
    /// Index into the enclosing function's `FnInfo::locals`.
    Local(usize),
    Global(usize),
    Fn(usize),
    Builtin(Builtin),
}

/// Functions built into the language, for what only special instructions can do. They return
/// nothing. A program's own function with the same name hides one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Builtin {
    /// Sleeps until an interrupt is requested, and runs its handler if interrupts are on.
    Halt,
    EnableInterrupts,
    DisableInterrupts,
    /// `oam_dma(&shadow)`: copies 160 bytes from a global to OAM with the DMA unit.
    OamDma,
    /// Writes the `sram` globals to battery-backed cartridge RAM.
    Save,
}

impl Builtin {
    fn from_name(name: &str) -> Option<Builtin> {
        Some(match name {
            "halt" => Builtin::Halt,
            "enable_interrupts" => Builtin::EnableInterrupts,
            "disable_interrupts" => Builtin::DisableInterrupts,
            "oam_dma" => Builtin::OamDma,
            "save" => Builtin::Save,
            _ => return None,
        })
    }

    fn name(self) -> &'static str {
        match self {
            Builtin::Halt => "halt",
            Builtin::EnableInterrupts => "enable_interrupts",
            Builtin::DisableInterrupts => "disable_interrupts",
            Builtin::OamDma => "oam_dma",
            Builtin::Save => "save",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Ty {
    U8,
    I8,
    U16,
    I16,
    Bool,
    /// Signed fixed point: integer bits (including sign) and fraction bits.
    Fix(u8, u8),
    Void,
    /// `true` for `io T*`: what it points to is hardware, so every access through it is observable.
    Ptr(Box<Ty>, bool),
    Array(Box<Ty>, u16),
    /// A slice parameter, `T name[]`: where an array of `T` starts and how long it is, as an
    /// aggregate of two `u16`s. `true`s: `io` (hardware memory) and `const` (read-only).
    Slice(Box<Ty>, bool, bool),
    Struct(usize),
    /// Enums are stored as `u8`.
    Enum(usize),
    /// Stored as its backing `u8` or `u16`.
    Bits(usize),
    /// An untyped integer constant; takes the type its context needs.
    IntLit,
    Error,
}

impl Ty {
    fn is_int(&self) -> bool {
        matches!(self, Ty::U8 | Ty::I8 | Ty::U16 | Ty::I16)
    }

    fn is_numeric(&self) -> bool {
        self.is_int() || matches!(self, Ty::Fix(..))
    }

    fn int_or_lit(&self) -> bool {
        self.is_int() || *self == Ty::IntLit
    }

    /// Value range; fixed-point values are in raw units.
    fn range(&self) -> Option<(i64, i64)> {
        Some(match *self {
            Ty::U8 | Ty::Enum(_) => (0, 255),
            Ty::I8 => (-128, 127),
            Ty::U16 => (0, 65535),
            Ty::I16 => (-32768, 32767),
            Ty::Bool => (0, 1),
            Ty::Fix(i, f) => {
                let half = 1i64 << (i + f - 1);
                (-half, half - 1)
            }
            _ => return None,
        })
    }

    fn bits(&self) -> u32 {
        match self {
            Ty::U8 | Ty::I8 => 8,
            Ty::Fix(i, f) => u32::from(i + f),
            _ => 16,
        }
    }

    /// Two's complement wraparound into this type's range.
    fn wrap(&self, v: i64) -> i64 {
        match self {
            Ty::U8 => v as u8 as i64,
            Ty::I8 => v as i8 as i64,
            Ty::U16 => v as u16 as i64,
            Ty::I16 => v as i16 as i64,
            Ty::Bool => (v != 0) as i64,
            Ty::Fix(..) if self.bits() == 8 => v as i8 as i64,
            Ty::Fix(..) => v as i16 as i64,
            _ => v,
        }
    }
}

/// Address ranges `at` can place globals in. WRAM and HRAM are left to the compiler.
/// The highest ROM bank a cartridge can have.
const MAX_BANK: u16 = crate::codegen::MAX_BANK;

const HW_REGIONS: [(i64, i64, &str); 5] = [
    (0x8000, 0x9FFF, "VRAM"),
    (0xA000, 0xBFFF, "cartridge RAM"),
    (0xFE00, 0xFE9F, "OAM"),
    (0xFF00, 0xFF7F, "the IO registers"),
    (0xFFFF, 0xFFFF, "IE"),
];

/// Lossless implicit conversions.
fn widens(from: &Ty, to: &Ty) -> bool {
    from == to
        || matches!((from, to), (Ty::U8, Ty::U16 | Ty::I16) | (Ty::I8, Ty::I16))
        || matches!((from, to), (Ty::Ptr(a, false), Ty::Ptr(b, true)) if a == b)
}

fn common(a: &Ty, b: &Ty) -> Option<Ty> {
    if widens(a, b) {
        Some(b.clone())
    } else if widens(b, a) {
        Some(a.clone())
    } else if matches!((a, b), (Ty::U8, Ty::I8) | (Ty::I8, Ty::U8)) {
        Some(Ty::I16)
    } else {
        None
    }
}

/// Converts an untyped literal into `ty`'s representation, if it fits.
fn lit_to(v: i64, ty: &Ty) -> Option<i64> {
    let raw = match ty {
        Ty::Fix(_, f) => v.checked_mul(1 << f)?,
        t if t.is_int() => v,
        _ => return None,
    };
    let (lo, hi) = ty.range()?;
    (lo..=hi).contains(&raw).then_some(raw)
}

/// Arithmetic happens in the expected type when the operands widen to it.
fn contextual(ty: &Ty, expected: Option<&Ty>) -> Ty {
    match expected {
        Some(e) if widens(ty, e) => e.clone(),
        _ => ty.clone(),
    }
}

/// A compile-time value. Fixed-point values are raw; aggregates list elements or fields in order.
#[derive(Debug, Clone, PartialEq)]
pub enum Const {
    Int(i64),
    List(Vec<Const>),
    /// The address of a global plus a byte offset into it.
    Addr {
        global: usize,
        offset: u16,
    },
}

impl Const {
    fn int(&self) -> Option<i64> {
        match self {
            Const::Int(v) => Some(*v),
            Const::List(_) | Const::Addr { .. } => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Place {
    Temp,
    Mut,
    Const,
}

/// How a place expression is used.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Use {
    Read,
    Write,
    /// Compound assignment, `++`, and `--`.
    ReadWrite,
}

#[derive(Debug, Clone)]
struct Val {
    ty: Ty,
    /// Known at compile time.
    value: Option<Const>,
    place: Place,
    span: Span,
    res: Option<Res>,
    /// The expression this came from, if any.
    id: Option<ExprId>,
    /// The place is hardware memory: in an `at` global or reached through an `io` pointer.
    io: bool,
    /// For a field of a `bits` value: the bits type and the field's index.
    bits_field: Option<(usize, usize)>,
}

impl Val {
    fn at(ty: Ty, value: Option<Const>, place: Place, span: Span) -> Val {
        Val {
            ty,
            value,
            place,
            span,
            res: None,
            id: None,
            io: false,
            bits_field: None,
        }
    }

    fn temp(ty: Ty, value: Option<Const>, span: Span) -> Val {
        Val::at(ty, value, Place::Temp, span)
    }

    fn error(span: Span) -> Val {
        Val::temp(Ty::Error, None, span)
    }

    fn int(&self) -> Option<i64> {
        self.value.as_ref().and_then(Const::int)
    }
}

/// Item resolution is lazy so items can refer to each other in any order.
enum Slot<T> {
    Todo,
    Busy,
    Done(T),
}

#[derive(Clone)]
struct Global {
    ty: Ty,
    is_const: bool,
    value: Option<Const>,
    addr: Option<u16>,
}

#[derive(Clone)]
struct Sig {
    params: Vec<Ty>,
    ret: Ty,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Def {
    Struct(usize),
    Enum(usize),
    Bits(usize),
    Global(usize),
    Fn(usize),
}

fn def_sym(d: Def) -> Sym {
    match d {
        Def::Struct(i) => Sym::Struct(i),
        Def::Enum(i) => Sym::Enum(i),
        Def::Bits(i) => Sym::Bits(i),
        Def::Global(i) => Sym::Global(i),
        Def::Fn(i) => Sym::Fn(i),
    }
}

/// What a top-level name means inside one file.
#[derive(Clone, Copy)]
enum Name {
    Own(Def),
    Imported(Def),
    /// Imported from more than one file; an error only if used.
    Ambiguous,
}

/// Definite-assignment state at one point in a function body.
#[derive(Clone, Default)]
struct Flow {
    live: bool,
    /// Indexed like `Checker::locals`: whether that local is assigned on every path here.
    assigned: Vec<bool>,
}

impl Flow {
    fn start() -> Flow {
        Flow {
            live: true,
            assigned: Vec::new(),
        }
    }

    fn join(self, other: Flow) -> Flow {
        match (self.live, other.live) {
            (false, _) => other,
            (_, false) => self,
            _ => Flow {
                live: true,
                assigned: self
                    .assigned
                    .iter()
                    .zip(&other.assigned)
                    .map(|(a, b)| *a && *b)
                    .collect(),
            },
        }
    }
}

struct Local {
    name: String,
    ty: Ty,
    is_const: bool,
    value: Option<Const>,
    zeroed: bool,
}

struct Checker<'a> {
    files: &'a [SourceFile],
    /// The file being checked; diagnostics and name lookups use it.
    file: usize,
    /// Per file.
    names: Vec<HashMap<&'a str, Name>>,
    /// Declaring file and whether the item is `public`.
    defs: HashMap<Def, (usize, bool)>,
    struct_decls: Vec<&'a StructDecl>,
    structs: Vec<Slot<Vec<(String, Ty)>>>,
    enum_decls: Vec<&'a EnumDecl>,
    enums: Vec<Slot<Vec<i64>>>,
    bits_decls: Vec<&'a BitsDecl>,
    bits: Vec<Slot<BitsInfo>>,
    /// Values of the variants defined so far in each enum being resolved.
    enum_partial: HashMap<usize, Vec<i64>>,
    global_decls: Vec<&'a VarDecl>,
    globals: Vec<Slot<Global>>,
    fn_decls: Vec<&'a FnDecl>,
    fns: Vec<Slot<Sig>>,
    locals: Vec<Local>,
    scopes: Vec<HashMap<String, usize>>,
    ret: Ty,
    flow: Flow,
    /// Joined flow at the `break`s of each enclosing loop or switch, innermost last.
    breaks: Vec<Flow>,
    continues: Vec<Flow>,
    exprs: Vec<Vec<Option<ExprInfo>>>,
    fn_locals: Vec<Vec<LocalInfo>>,
    current_fn: usize,
    /// Checking a function's body, so `current_fn` is the function whose calls these are.
    in_body: bool,
    /// Per function: each call it makes, with the call's span.
    calls: Vec<Vec<(usize, Span)>>,
    /// Per function: each built-in function it calls, with the call's span.
    builtin_calls: Vec<Vec<(Builtin, Span)>>,
    /// Per function: the interrupt it handles.
    handles: Vec<Option<Interrupt>>,
    /// Globals `oam_dma` copies from.
    dma_sources: std::collections::HashSet<usize>,
    /// Per function: its optimization attributes.
    fn_hints: Vec<FnHints>,
    fn_budgets: Vec<Budget>,
    /// Per global: where it says `fast_ram`, if it does.
    fast_globals: Vec<Option<Span>>,
    /// Per global: where it says `sram`, if it does.
    sram_globals: Vec<Option<Span>>,
    /// Per function and per global: the ROM bank from `bank(n)`.
    fn_banks: Vec<Option<u16>>,
    fn_tests: Vec<bool>,
    global_banks: Vec<Option<u16>>,
    /// Converted assets by file and call position, so each converts once.
    assets: HashMap<(usize, usize), Val>,
    diags: Vec<FileDiagnostic>,
    index: Index,
}

impl<'a> Checker<'a> {
    fn new(files: &'a [SourceFile]) -> Self {
        let mut cx = Checker {
            files,
            file: 0,
            names: vec![HashMap::new(); files.len()],
            defs: HashMap::new(),
            struct_decls: Vec::new(),
            structs: Vec::new(),
            enum_decls: Vec::new(),
            enums: Vec::new(),
            bits_decls: Vec::new(),
            bits: Vec::new(),
            enum_partial: HashMap::new(),
            global_decls: Vec::new(),
            globals: Vec::new(),
            fn_decls: Vec::new(),
            fns: Vec::new(),
            locals: Vec::new(),
            scopes: Vec::new(),
            ret: Ty::Void,
            flow: Flow::start(),
            breaks: Vec::new(),
            continues: Vec::new(),
            exprs: files
                .iter()
                .map(|f| vec![None; f.module.expr_count as usize])
                .collect(),
            fn_locals: Vec::new(),
            current_fn: 0,
            in_body: false,
            calls: Vec::new(),
            builtin_calls: Vec::new(),
            handles: Vec::new(),
            dma_sources: Default::default(),
            fn_hints: Vec::new(),
            fn_budgets: Vec::new(),
            fast_globals: Vec::new(),
            sram_globals: Vec::new(),
            fn_banks: Vec::new(),
            fn_tests: Vec::new(),
            global_banks: Vec::new(),
            assets: HashMap::new(),
            diags: Vec::new(),
            index: Index::default(),
        };
        for (file, source) in files.iter().enumerate() {
            cx.file = file;
            cx.declare_items(&source.module);
        }
        for file in 0..files.len() {
            cx.import_names(file);
        }
        cx
    }

    fn declare_items(&mut self, module: &'a Module) {
        let cx = self;
        let mut imports = cx.files[cx.file].imports.iter();
        for item in &module.items {
            cx.attrs(item);
            let (name, def) = match &item.kind {
                ItemKind::Import(_) => {
                    if let Some(&Some(to)) = imports.next() {
                        cx.index.defs.entry(Sym::File(to)).or_insert((to, 0..0));
                        cx.note(item.span.clone(), Sym::File(to));
                    }
                    continue;
                }
                ItemKind::Struct(s) => {
                    cx.struct_decls.push(s);
                    cx.structs.push(Slot::Todo);
                    (&s.name, Def::Struct(cx.structs.len() - 1))
                }
                ItemKind::Bits(b) => {
                    cx.bits_decls.push(b);
                    cx.bits.push(Slot::Todo);
                    (&b.name, Def::Bits(cx.bits.len() - 1))
                }
                ItemKind::Enum(e) => {
                    cx.enum_decls.push(e);
                    cx.enums.push(Slot::Todo);
                    (&e.name, Def::Enum(cx.enums.len() - 1))
                }
                ItemKind::Global(g) => {
                    cx.global_decls.push(g);
                    cx.globals.push(Slot::Todo);
                    (&g.name, Def::Global(cx.globals.len() - 1))
                }
                ItemKind::Fn(f) => {
                    cx.fn_decls.push(f);
                    cx.fns.push(Slot::Todo);
                    (&f.name, Def::Fn(cx.fns.len() - 1))
                }
            };
            cx.defs.insert(def, (cx.file, item.public));
            if name.name.is_empty() {
                continue;
            }
            cx.declared(name.span.clone(), def_sym(def));
            match (&item.kind, def) {
                (ItemKind::Struct(s), Def::Struct(id)) => {
                    for (i, f) in s.fields.iter().enumerate() {
                        cx.declared(f.name.span.clone(), Sym::Field(id, i));
                    }
                }
                (ItemKind::Enum(e), Def::Enum(id)) => {
                    for (i, v) in e.variants.iter().enumerate() {
                        cx.declared(v.name.span.clone(), Sym::Variant(id, i));
                    }
                }
                (ItemKind::Bits(b), Def::Bits(id)) => {
                    for (i, f) in b.fields.iter().enumerate() {
                        if f.name.name != "_" {
                            cx.declared(f.name.span.clone(), Sym::BitField(id, i));
                        }
                    }
                }
                _ => {}
            }
            let names = &mut cx.names[cx.file];
            if is_builtin_type(&name.name) {
                let msg = format!("`{}` is a built-in type name", name.name);
                cx.error(msg, name.span.clone());
            } else if names.contains_key(name.name.as_str()) {
                let msg = format!("`{}` is already defined", name.name);
                cx.error(msg, name.span.clone());
            } else {
                names.insert(&name.name, Name::Own(def));
            }
        }
    }

    /// Checks that the `fast_ram` globals fit in high RAM together.
    fn check_fast_ram(&mut self) {
        let mut used = 0u32;
        for id in 0..self.globals.len() {
            let Some(span) = self.fast_globals[id].clone() else {
                continue;
            };
            let ty = self.global(id).ty;
            used += self.size_of(&ty, &mut Vec::new());
            if used > u32::from(crate::codegen::HRAM_FREE) {
                self.in_file_of(Def::Global(id), |cx| {
                    let msg = format!(
                        "the `fast_ram` globals need {used} bytes, but high RAM has {} free",
                        crate::codegen::HRAM_FREE
                    );
                    cx.error(msg, span);
                });
                return;
            }
        }
    }

    /// Checks that the `sram` globals can be saved: every bit pattern must be a value (a save
    /// is only as sound as its checksum), and together they must fit in a save.
    fn check_sram(&mut self) {
        let mut used = 0u32;
        for id in 0..self.globals.len() {
            let Some(span) = self.sram_globals[id].clone() else {
                continue;
            };
            let ty = self.global(id).ty;
            if ty != Ty::Error && !self.any_bits_valid(&ty, &mut Vec::new()) {
                let msg = format!("`{}` cannot be `sram`", self.show(&ty));
                let help = "a save is read back after the power was off, so only integer and \
                            fixed-point data (and arrays, structs, and `bits` of them) can be saved";
                let at = self.global_decls[id].ty.span.clone();
                self.in_file_of(Def::Global(id), |cx| cx.error_help(msg, at, help));
            }
            used += self.size_of(&ty, &mut Vec::new());
            if used > u32::from(crate::codegen::SAVE_MAX) {
                self.in_file_of(Def::Global(id), |cx| {
                    let msg = format!(
                        "the `sram` globals need {used} bytes, but a save holds {}",
                        crate::codegen::SAVE_MAX
                    );
                    cx.error(msg, span);
                });
                return;
            }
        }
    }

    /// Checks an item's optimization attributes and records what they say.
    fn attrs(&mut self, item: &Item) {
        let mut hints = FnHints::default();
        let mut budget = Budget::default();
        let mut fast = None;
        let mut sram = None;
        let mut bank = None;
        let mut test = false;
        let mut seen: Vec<&'static str> = Vec::new();
        for attr in &item.attrs {
            let word = attr.kind.keyword();
            let span = attr.span.clone();
            if seen.contains(&word) {
                self.error(format!("`{word}` is repeated"), span);
                continue;
            }
            seen.push(word);
            let conflict = match attr.kind {
                AttrKind::Inline => seen.contains(&"noinline").then_some("noinline"),
                AttrKind::Noinline => seen.contains(&"inline").then_some("inline"),
                AttrKind::Hot => seen.contains(&"cold").then_some("cold"),
                AttrKind::Cold => seen.contains(&"hot").then_some("hot"),
                _ => None,
            };
            if let Some(other) = conflict {
                self.error(format!("`{word}` conflicts with `{other}`"), span);
                continue;
            }
            match (&attr.kind, &item.kind) {
                (AttrKind::FastRam, ItemKind::Global(g)) => {
                    if g.is_const {
                        self.error_help(
                            "a `const` global lives in ROM, so it cannot be `fast_ram`",
                            span,
                            "remove `const` or `fast_ram`",
                        );
                    } else if g.at.is_some() {
                        self.error("a global placed with `at` cannot also be `fast_ram`", span);
                    } else {
                        fast = Some(span);
                    }
                }
                (AttrKind::FastRam, _) => {
                    self.error("only global variables can be `fast_ram`", span);
                }
                (AttrKind::Sram, ItemKind::Global(g)) => {
                    if g.is_const {
                        self.error(
                            "a `const` global lives in ROM, so it cannot be `sram`",
                            span,
                        );
                    } else if g.at.is_some() {
                        self.error("a global placed with `at` cannot also be `sram`", span);
                    } else if seen.contains(&"fast_ram") {
                        self.error("`sram` conflicts with `fast_ram`", span);
                    } else {
                        sram = Some(span);
                    }
                }
                (AttrKind::Sram, _) => self.error("only global variables can be `sram`", span),
                (AttrKind::Bank(n), kind) => {
                    let Some(n) = n
                        .and_then(|n| u16::try_from(n).ok())
                        .filter(|&n| n <= MAX_BANK)
                    else {
                        self.error_help(
                            format!("`bank` needs a number from 0 to {MAX_BANK}"),
                            span,
                            "write, say, `bank(2)`",
                        );
                        continue;
                    };
                    match kind {
                        ItemKind::Fn(f) if f.interrupt.is_some() && n != 0 => self.error_help(
                            "an interrupt handler lives in bank 0",
                            span,
                            "the interrupt can come while any bank is mapped",
                        ),
                        ItemKind::Fn(_) => bank = Some(n),
                        ItemKind::Global(g) if g.is_const => bank = Some(n),
                        _ => self.error(
                            "only functions and `const` globals can be placed in a bank",
                            span,
                        ),
                    }
                }
                (_, ItemKind::Fn(f)) => match &attr.kind {
                    AttrKind::Test if f.interrupt.is_some() => {
                        self.error("an interrupt handler cannot be a test", span)
                    }
                    AttrKind::Test if f.name.name == "main" => {
                        self.error("`main` cannot be a test", span)
                    }
                    AttrKind::Test => test = true,
                    AttrKind::Inline if f.interrupt.is_some() => self.error(
                        "an interrupt handler is never called, so it cannot be `inline`",
                        span,
                    ),
                    AttrKind::Inline => hints.inline = Inline::Always,
                    AttrKind::Noinline => hints.inline = Inline::Never,
                    AttrKind::Hot => hints.heat = Heat::Hot,
                    AttrKind::Cold => hints.heat = Heat::Cold,
                    AttrKind::Optimize(goal) => match goal.name.as_str() {
                        "size" => hints.goal = Some(Goal::Size),
                        "speed" => hints.goal = Some(Goal::Speed),
                        "" => {}
                        other => self.error_help(
                            format!("unknown optimization goal `{other}`"),
                            goal.span.clone(),
                            "write `optimize(size)` or `optimize(speed)`",
                        ),
                    },
                    AttrKind::Budget(kind, limit) => {
                        let Some(n) = limit.and_then(|n| u32::try_from(n).ok()).filter(|&n| n > 0)
                        else {
                            self.error_help(
                                format!("`{word}` needs a number from 1 to {}", u32::MAX),
                                span,
                                format!("write, say, `{word}(1000)`"),
                            );
                            continue;
                        };
                        match kind {
                            BudgetKind::Cycles => budget.cycles = Some((n, span)),
                            BudgetKind::Bytes => budget.bytes = Some((n, span)),
                        }
                    }
                    AttrKind::FastRam | AttrKind::Sram | AttrKind::Bank(_) => {
                        unreachable!("handled above")
                    }
                },
                _ => self.error(format!("only functions can be `{word}`"), span),
            }
        }
        match item.kind {
            ItemKind::Fn(_) => {
                self.fn_hints.push(hints);
                self.fn_budgets.push(budget);
                self.fn_banks.push(bank);
                self.fn_tests.push(test);
            }
            ItemKind::Global(_) => {
                self.fast_globals.push(fast);
                self.sram_globals.push(sram);
                self.global_banks.push(bank);
            }
            _ => {}
        }
    }

    /// Brings the `public` items of `file`'s imports into its namespace. Its own items win.
    fn import_names(&mut self, file: usize) {
        for &from in self.files[file].imports.iter().flatten() {
            let exported: Vec<(&'a str, Def)> = self.names[from]
                .iter()
                .filter_map(|(&name, n)| match n {
                    Name::Own(def) if self.is_public(*def) => Some((name, *def)),
                    _ => None,
                })
                .collect();
            for (name, def) in exported {
                let names = &mut self.names[file];
                match names.get(name) {
                    None => {
                        names.insert(name, Name::Imported(def));
                    }
                    Some(Name::Imported(other)) if *other != def => {
                        names.insert(name, Name::Ambiguous);
                    }
                    Some(_) => {}
                }
            }
        }
    }

    fn is_public(&self, def: Def) -> bool {
        self.defs[&def].1
    }

    fn file_of(&self, def: Def) -> usize {
        self.defs[&def].0
    }

    fn run(&mut self) {
        for i in 0..self.structs.len() {
            self.struct_fields(i);
        }
        for i in 0..self.enums.len() {
            self.enum_values(i);
        }
        for i in 0..self.bits.len() {
            self.bits_layout(i);
        }
        for i in 0..self.globals.len() {
            self.global(i);
        }
        for i in 0..self.fns.len() {
            self.sig(i);
        }
        self.check_struct_cycles();
        self.fn_locals = vec![Vec::new(); self.fns.len()];
        self.calls = vec![Vec::new(); self.fns.len()];
        self.builtin_calls = vec![Vec::new(); self.fns.len()];
        self.handles = vec![None; self.fns.len()];
        for i in 0..self.fn_decls.len() {
            self.handler(i);
            self.test_sig(i);
        }
        for i in 0..self.fn_decls.len() {
            self.check_fn(i);
        }
        self.check_fast_ram();
        self.check_sram();
        let mut state = vec![0; self.fns.len()];
        for i in 0..self.fns.len() {
            self.find_recursion(i, &mut state, &mut Vec::new());
        }
        self.check_handler_calls();
    }

    /// Checks an `interrupt(name)` function's declaration and records which interrupt it handles.
    fn handler(&mut self, id: usize) {
        let decl = self.fn_decls[id];
        let Some(name) = &decl.interrupt else { return };
        self.in_file_of(Def::Fn(id), |cx| {
            if name.name.is_empty() {
                return;
            }
            let Some(kind) = Interrupt::from_name(&name.name) else {
                let msg = format!("unknown interrupt `{}`", name.name);
                let help = "the interrupts are `vblank`, `stat`, `timer`, `serial`, and `joypad`";
                cx.error_help(msg, name.span.clone(), help);
                return;
            };
            if let Some(other) = cx.handles.iter().position(|&h| h == Some(kind)) {
                let msg = format!(
                    "`{}` already has a handler, `{}`",
                    kind.name(),
                    cx.fn_decls[other].name.name
                );
                cx.error(msg, name.span.clone());
                return;
            }
            let sig = cx.sig(id);
            if !sig.params.is_empty() {
                cx.error(
                    "an interrupt handler cannot take parameters",
                    decl.name.span.clone(),
                );
            }
            if !matches!(sig.ret, Ty::Void | Ty::Error) {
                cx.error(
                    "an interrupt handler must return `void`",
                    decl.ret.span.clone(),
                );
            }
            if decl.name.name == "main" {
                cx.error(
                    "`main` cannot be an interrupt handler",
                    decl.name.span.clone(),
                );
            }
            cx.handles[id] = Some(kind);
        });
    }

    /// Checks a `test` function's declaration: it runs in place of `main`, and passes when it
    /// returns `true` or returns nothing.
    fn test_sig(&mut self, id: usize) {
        if !self.fn_tests[id] {
            return;
        }
        let decl = self.fn_decls[id];
        self.in_file_of(Def::Fn(id), |cx| {
            let sig = cx.sig(id);
            if !sig.params.is_empty() {
                cx.error("a test cannot take parameters", decl.name.span.clone());
            }
            if !matches!(sig.ret, Ty::Void | Ty::Bool | Ty::Error) {
                cx.error_help(
                    "a test must return `void` or `bool`",
                    decl.ret.span.clone(),
                    "a test passes when it returns `true` or nothing, and fails when it returns \
                     `false` or traps",
                );
            }
        });
    }

    /// Functions keep their locals at fixed addresses, so a function a handler runs must never
    /// be running outside it, and handlers cannot let other interrupts in while they run.
    fn check_handler_calls(&mut self) {
        // Tests run in place of `main`, so what they run counts as running outside handlers.
        let mut main = match self.peek_root_main() {
            Some(m) => self.reach(m),
            None => vec![false; self.fns.len()],
        };
        for t in (0..self.fns.len()).filter(|&t| self.fn_tests[t]) {
            for (m, r) in main.iter_mut().zip(self.reach(t)) {
                *m |= r;
            }
        }
        let mut reported = vec![false; self.fns.len()];
        let mut checked = vec![false; self.fns.len()];
        for h in 0..self.fns.len() {
            if self.handles[h].is_none() {
                continue;
            }
            let handler = self.fn_decls[h].name.name.clone();
            let runs = self.reach(h);
            for f in (0..self.fns.len()).filter(|&f| runs[f]) {
                if main[f] && !reported[f] {
                    reported[f] = true;
                    let decl = self.fn_decls[f];
                    let msg = format!(
                        "`{}` runs both in interrupt handler `{handler}` and outside it",
                        decl.name.name
                    );
                    let help = "a function's locals live at fixed addresses, so it cannot be \
                                interrupted by a handler that runs it too";
                    self.in_file_of(Def::Fn(f), |cx| {
                        cx.error_help(msg, decl.name.span.clone(), help)
                    });
                }
                if std::mem::replace(&mut checked[f], true) {
                    continue;
                }
                for (b, span) in self.builtin_calls[f].clone() {
                    if matches!(b, Builtin::Halt | Builtin::OamDma) {
                        continue;
                    }
                    let msg = format!("`{}` cannot run in interrupt handler `{handler}`", b.name());
                    let help = if b == Builtin::Save {
                        "saving takes thousands of cycles; set a flag in the handler and save \
                         outside it"
                    } else {
                        "interrupts are off while a handler runs, and turn back on when it returns"
                    };
                    self.in_file_of(Def::Fn(f), |cx| cx.error_help(msg, span, help));
                }
            }
        }
    }

    /// The root file's `main`, if it has one.
    fn peek_root_main(&self) -> Option<usize> {
        match self.names.first()?.get("main")? {
            Name::Own(Def::Fn(id)) => Some(*id),
            _ => None,
        }
    }

    /// Which functions `f` runs, itself included.
    fn reach(&self, f: usize) -> Vec<bool> {
        let mut seen = vec![false; self.fns.len()];
        seen[f] = true;
        let mut work = vec![f];
        while let Some(g) = work.pop() {
            for &(callee, _) in &self.calls[g] {
                if !seen[callee] {
                    seen[callee] = true;
                    work.push(callee);
                }
            }
        }
        seen
    }

    /// Reports each call that closes a cycle in the call graph. `state` is 0 for unvisited,
    /// 1 for on the current `path`, 2 for done.
    fn find_recursion(&mut self, f: usize, state: &mut [u8], path: &mut Vec<usize>) {
        if state[f] != 0 {
            return;
        }
        state[f] = 1;
        path.push(f);
        for (callee, span) in self.calls[f].clone() {
            match state[callee] {
                0 => self.find_recursion(callee, state, path),
                1 => {
                    let start = path.iter().position(|&g| g == callee).expect("on the path");
                    let names: Vec<String> = path[start..]
                        .iter()
                        .chain([&callee])
                        .map(|&g| format!("`{}`", self.fn_decls[g].name.name))
                        .collect();
                    let msg = if names.len() == 2 {
                        format!("{} calls itself", names[0])
                    } else {
                        format!("recursive call: {}", names.join(" calls "))
                    };
                    let help =
                        "Sprocket has no recursion; each function's locals live at fixed addresses";
                    self.in_file_of(Def::Fn(f), |cx| cx.error_help(msg, span, help));
                }
                _ => {}
            }
        }
        path.pop();
        state[f] = 2;
    }

    fn program(&mut self) -> Program {
        let structs = (0..self.structs.len())
            .map(|id| StructInfo {
                name: self.struct_decls[id].name.name.clone(),
                file: self.file_of(Def::Struct(id)),
                fields: self.struct_fields(id),
            })
            .collect();
        let enums = (0..self.enums.len())
            .map(|id| {
                let decl = self.enum_decls[id];
                EnumInfo {
                    name: decl.name.name.clone(),
                    file: self.file_of(Def::Enum(id)),
                    variants: decl
                        .variants
                        .iter()
                        .map(|v| v.name.name.clone())
                        .zip(self.enum_values(id))
                        .collect(),
                }
            })
            .collect();
        let bits = (0..self.bits.len())
            .map(|id| self.bits_layout(id))
            .collect();
        let globals = (0..self.globals.len())
            .map(|id| {
                let g = self.global(id);
                GlobalInfo {
                    name: self.global_decls[id].name.name.clone(),
                    file: self.file_of(Def::Global(id)),
                    ty: g.ty,
                    is_const: g.is_const,
                    init: g.value,
                    addr: g.addr,
                    dma_source: self.dma_sources.contains(&id),
                    fast: self.fast_globals[id].is_some(),
                    sram: self.sram_globals[id].is_some(),
                    bank: self.global_banks[id],
                }
            })
            .collect();
        let fns = (0..self.fns.len())
            .map(|id| {
                let sig = self.sig(id);
                FnInfo {
                    name: self.fn_decls[id].name.name.clone(),
                    file: self.file_of(Def::Fn(id)),
                    params: sig.params,
                    ret: sig.ret,
                    locals: std::mem::take(&mut self.fn_locals[id]),
                    interrupt: self.handles[id],
                    hints: self.fn_hints[id],
                    budget: self.fn_budgets[id].clone(),
                    bank: self.fn_banks[id],
                    test: self.fn_tests[id],
                }
            })
            .collect();
        Program {
            structs,
            enums,
            bits,
            globals,
            fns,
            exprs: std::mem::take(&mut self.exprs),
            index: {
                let mut index = std::mem::take(&mut self.index);
                index.refs.sort_by_key(|r| (r.0, r.1.start, r.1.end, r.2));
                index.refs.dedup();
                index
            },
        }
    }

    fn error(&mut self, msg: impl Into<String>, span: Span) {
        self.diags.push((self.file, Diagnostic::error(msg, span)));
    }

    fn error_help(&mut self, msg: impl Into<String>, span: Span, help: impl Into<String>) {
        let diag = Diagnostic::error(msg, span).with_help(help);
        self.diags.push((self.file, diag));
    }

    /// Runs `f` with names and diagnostics in the file that declares `def`.
    fn in_file_of<T>(&mut self, def: Def, f: impl FnOnce(&mut Self) -> T) -> T {
        let file = self.file_of(def);
        let saved = std::mem::replace(&mut self.file, file);
        let out = f(self);
        self.file = saved;
        out
    }

    /// The item `name` refers to in the current file, if it is unambiguous.
    /// Records that `span` in the current file names `sym`.
    fn note(&mut self, span: Span, sym: Sym) {
        self.index.refs.push((self.file, span, sym));
    }

    /// Records where `sym` is declared.
    fn declared(&mut self, span: Span, sym: Sym) {
        self.index
            .defs
            .entry(sym)
            .or_insert((self.file, span.clone()));
        self.note(span, sym);
    }

    fn peek_item(&self, name: &str) -> Option<Def> {
        match self.names[self.file].get(name)? {
            Name::Own(def) | Name::Imported(def) => Some(*def),
            Name::Ambiguous => None,
        }
    }

    /// Looks up a top-level name. `Err` means an error was already reported.
    fn lookup_item(&mut self, name: &str, span: &Span) -> Result<Option<Def>, ()> {
        if let Some(Name::Ambiguous) = self.names[self.file].get(name) {
            let msg = format!("`{name}` is ambiguous: more than one imported file defines it");
            self.error(msg, span.clone());
            return Err(());
        }
        let def = self.peek_item(name);
        if let Some(d) = def {
            self.note(span.clone(), def_sym(d));
        }
        Ok(def)
    }

    /// Reports that `name` does not exist, pointing out a non-`public` item in an imported file.
    fn not_found(&mut self, msg: String, name: &str, span: &Span) {
        let hidden = self.files[self.file].imports.iter().flatten().find(|&&from| {
            matches!(self.names[from].get(name), Some(Name::Own(def)) if !self.is_public(*def))
        });
        match hidden {
            Some(&from) => {
                let help = format!(
                    "`{name}` in `{}` is not `public`",
                    self.files[from].path.display()
                );
                self.error_help(msg, span.clone(), help);
            }
            None => self.error(msg, span.clone()),
        }
    }

    fn cycle_error(&mut self, name: &Ident) {
        let msg = format!("`{}` is defined in terms of itself", name.name);
        self.error(msg, name.span.clone());
    }

    fn show(&self, ty: &Ty) -> String {
        match ty {
            Ty::U8 => "u8".into(),
            Ty::I8 => "i8".into(),
            Ty::U16 => "u16".into(),
            Ty::I16 => "i16".into(),
            Ty::Bool => "bool".into(),
            Ty::Fix(i, f) => format!("fix{i}_{f}"),
            Ty::Void => "void".into(),
            Ty::Ptr(t, false) => format!("{}*", self.show(t)),
            Ty::Ptr(t, true) => format!("io {}*", self.show(t)),
            Ty::Slice(el, io, ro) => {
                // C declarator order: `u8[][16]` for a slice of `u8[16]`.
                let inner = self.show(el);
                let split = inner.find('[').unwrap_or(inner.len());
                let quals = match (ro, io) {
                    (true, true) => "const io ",
                    (true, false) => "const ",
                    (false, true) => "io ",
                    (false, false) => "",
                };
                format!("{quals}{}[]{}", &inner[..split], &inner[split..])
            }
            Ty::Array(..) => {
                let mut dims = String::new();
                let mut t = ty;
                while let Ty::Array(el, n) = t {
                    dims += &format!("[{n}]");
                    t = el;
                }
                self.show(t) + &dims
            }
            Ty::Struct(id) => self.struct_decls[*id].name.name.clone(),
            Ty::Enum(id) => self.enum_decls[*id].name.name.clone(),
            Ty::Bits(id) => self.bits_decls[*id].name.name.clone(),
            Ty::IntLit => "integer literal".into(),
            Ty::Error => "{error}".into(),
        }
    }

    /// The type as it reads after "found".
    fn describe(&self, ty: &Ty) -> String {
        match ty {
            Ty::IntLit => "an integer literal".into(),
            _ => format!("`{}`", self.show(ty)),
        }
    }

    fn struct_fields(&mut self, id: usize) -> Vec<(String, Ty)> {
        self.in_file_of(Def::Struct(id), |cx| cx.struct_fields_in(id))
    }

    fn struct_fields_in(&mut self, id: usize) -> Vec<(String, Ty)> {
        let decl = self.struct_decls[id];
        match &self.structs[id] {
            Slot::Done(fields) => return fields.clone(),
            Slot::Busy => {
                self.cycle_error(&decl.name);
                return Vec::new();
            }
            Slot::Todo => {}
        }
        self.structs[id] = Slot::Busy;
        let mut fields: Vec<(String, Ty)> = Vec::new();
        for field in &decl.fields {
            let ty = self.value_ty(&field.ty);
            if fields.iter().any(|(n, _)| *n == field.name.name) {
                let msg = format!("duplicate field `{}`", field.name.name);
                self.error(msg, field.name.span.clone());
            }
            fields.push((field.name.name.clone(), ty));
        }
        self.structs[id] = Slot::Done(fields.clone());
        self.limit_size(Ty::Struct(id), &decl.name.span);
        fields
    }

    fn bits_layout(&mut self, id: usize) -> BitsInfo {
        self.in_file_of(Def::Bits(id), |cx| cx.bits_layout_in(id))
    }

    fn bits_layout_in(&mut self, id: usize) -> BitsInfo {
        let decl = self.bits_decls[id];
        let mut info = BitsInfo {
            name: decl.name.name.clone(),
            backing: Ty::U8,
            fields: Vec::new(),
        };
        match &self.bits[id] {
            Slot::Done(info) => return info.clone(),
            Slot::Busy => {
                self.cycle_error(&decl.name);
                return info;
            }
            Slot::Todo => {}
        }
        self.bits[id] = Slot::Busy;
        match self.resolve_ty(&decl.backing) {
            t @ (Ty::U8 | Ty::U16) => info.backing = t,
            Ty::Error => {}
            t => {
                let msg = format!(
                    "a bits type is backed by `u8` or `u16`, not {}",
                    self.describe(&t)
                );
                self.error(msg, decl.backing.span.clone());
            }
        }
        let total = info.backing.bits();
        let mut pos = 0u32;
        for field in &decl.fields {
            let ty = self.value_ty(&field.ty);
            let name = &field.name.name;
            if name != "_" && info.fields.iter().any(|f| f.name == *name) {
                let msg = format!("duplicate field `{name}`");
                self.error(msg, field.name.span.clone());
            }
            let width = match &field.width {
                Some(e) => self.const_int(e),
                None => None,
            };
            let max = match &ty {
                Ty::Bool => 1,
                Ty::U8 | Ty::Enum(_) => 8,
                Ty::U16 => 16,
                Ty::Error => 0,
                t => {
                    let msg = format!(
                        "a bit field is `bool`, `u8`, `u16`, or an enum, not {}",
                        self.describe(t)
                    );
                    self.error(msg, field.ty.span.clone());
                    0
                }
            };
            let len = match (&ty, width, &field.width) {
                (_, _, _) if max == 0 => 0,
                (Ty::Bool, None, None) => 1,
                (_, None, None) => {
                    let msg = format!("field `{name}` needs a width, such as `: 2`");
                    self.error(msg, field.name.span.clone());
                    0
                }
                (_, None, Some(_)) => 0,
                (_, Some(w), Some(e)) => {
                    if !(1..=max).contains(&w) {
                        let msg = format!(
                            "a `{}` field is 1 to {max} bits wide, not {w}",
                            self.show(&ty)
                        );
                        self.error(msg, e.span.clone());
                        0
                    } else {
                        w as u32
                    }
                }
                (_, Some(_), None) => unreachable!("a width comes from an expression"),
            };
            if let (Ty::Enum(e), 1..) = (&ty, len) {
                self.check_enum_field(*e, len, field);
            }
            info.fields.push(BitFieldInfo {
                name: name.clone(),
                ty,
                pos: pos.min(255) as u8,
                len: len as u8,
                access: field.access,
            });
            pos += len;
        }
        if pos != total {
            let msg = format!(
                "`{}` has {total} bits, but its fields use {pos}",
                decl.name.name
            );
            let help = if pos < total {
                format!("pad the rest with `u8 _ : {};`", total - pos)
            } else {
                "remove or narrow fields".to_string()
            };
            self.error_help(msg, decl.name.span.clone(), help);
        }
        self.bits[id] = Slot::Done(info.clone());
        info
    }

    /// An enum field must have a variant for every value its bits can hold, since hardware
    /// can put any of them there.
    fn check_enum_field(&mut self, id: usize, len: u32, field: &BitField) {
        let values = self.enum_values(id);
        let count = 1i64 << len;
        let name = &self.enum_decls[id].name.name;
        if let Some(v) = values.iter().find(|&&v| v >= count) {
            let msg = format!("`{name}` has the value {v}, which does not fit in {len} bits");
            self.error(msg, field.ty.span.clone());
        } else if let Some(missing) = (0..count).find(|v| !values.contains(v)) {
            let msg = format!(
                "`{name}` needs a variant for every {len}-bit value, but has none for {missing}"
            );
            let help =
                "hardware can put any bit pattern in a field, so every value must mean something";
            self.error_help(msg, field.ty.span.clone(), help);
        }
    }

    fn enum_values(&mut self, id: usize) -> Vec<i64> {
        self.in_file_of(Def::Enum(id), |cx| cx.enum_values_in(id))
    }

    fn enum_values_in(&mut self, id: usize) -> Vec<i64> {
        let decl = self.enum_decls[id];
        match &self.enums[id] {
            Slot::Done(values) => return values.clone(),
            Slot::Busy => {
                self.cycle_error(&decl.name);
                return vec![0; decl.variants.len()];
            }
            Slot::Todo => {}
        }
        self.enums[id] = Slot::Busy;
        self.enum_partial.insert(id, Vec::new());
        let mut next = 0;
        for (i, variant) in decl.variants.iter().enumerate() {
            if decl.variants[..i]
                .iter()
                .any(|v| v.name.name == variant.name.name)
            {
                let msg = format!("duplicate variant `{}`", variant.name.name);
                self.error(msg, variant.name.span.clone());
            }
            let value = match &variant.value {
                Some(e) => self.const_int(e).unwrap_or(next),
                None => next,
            };
            if !(0..=255).contains(&value) {
                let span = variant
                    .value
                    .as_ref()
                    .map_or(&variant.name.span, |e| &e.span);
                let msg = format!("enum value {value} does not fit in `u8`");
                self.error(msg, span.clone());
            }
            self.enum_partial.entry(id).or_default().push(value);
            next = value + 1;
        }
        let values = self.enum_partial.remove(&id).unwrap_or_default();
        self.enums[id] = Slot::Done(values.clone());
        values
    }

    fn global(&mut self, id: usize) -> Global {
        self.in_file_of(Def::Global(id), |cx| cx.global_in(id))
    }

    fn global_in(&mut self, id: usize) -> Global {
        let decl = self.global_decls[id];
        match &self.globals[id] {
            Slot::Done(g) => return g.clone(),
            Slot::Busy => {
                self.cycle_error(&decl.name);
                return Global {
                    ty: Ty::Error,
                    is_const: decl.is_const,
                    value: None,
                    addr: None,
                };
            }
            Slot::Todo => {}
        }
        self.globals[id] = Slot::Busy;
        let ty = self.decl_ty(decl);
        let addr = decl
            .at
            .as_ref()
            .and_then(|at| self.placement(decl, at, &ty));
        let mut value = self.var_init(decl, &ty, "global initializers must be constant");
        if decl.init.is_none() && !decl.is_const && decl.at.is_none() && ty != Ty::Error {
            value = self.zero(&ty);
            if value.is_none() {
                let msg = format!("global `{}` needs an initializer", decl.name.name);
                let help = "globals start zeroed, and pointers and enums without a 0 variant have no zero value";
                self.error_help(msg, decl.name.span.clone(), help);
            }
        }
        let g = Global {
            ty,
            is_const: decl.is_const,
            value,
            addr,
        };
        self.globals[id] = Slot::Done(g.clone());
        g
    }

    /// Checks `at(addr)` on a global and returns the address.
    fn placement(&mut self, decl: &VarDecl, at: &Expr, ty: &Ty) -> Option<u16> {
        let addr = self.const_int(at)?;
        if decl.is_const {
            self.error("a constant cannot be placed at an address", at.span.clone());
        }
        if let Some(init) = &decl.init {
            let help = "it names hardware memory, which the program does not initialize";
            self.error_help(
                "a global placed at an address cannot have an initializer",
                init.span.clone(),
                help,
            );
        }
        if *ty == Ty::Error {
            return None;
        }
        if !self.any_bits_valid(ty, &mut Vec::new()) {
            let msg = format!("`{}` cannot be placed at an address", self.show(ty));
            let help = "hardware memory can hold any bit pattern, so only integer and fixed-point data (and arrays and structs of them) can live there";
            self.error_help(msg, decl.ty.span.clone(), help);
            return None;
        }
        let size = i64::from(self.size_of(ty, &mut Vec::new()));
        let region = HW_REGIONS
            .iter()
            .find(|(lo, hi, _)| (*lo..=*hi).contains(&addr));
        match region {
            Some((_, hi, _)) if addr + size - 1 <= *hi => Some(addr as u16),
            Some((_, _, name)) => {
                let msg = format!(
                    "`{}` does not fit in {name} at {addr:#06X}: it is {size} bytes",
                    decl.name.name
                );
                self.error(msg, at.span.clone());
                None
            }
            None => {
                let msg = format!("{addr:#06X} is not a hardware address");
                let help = "`at` can place globals in VRAM (0x8000-0x9FFF), cartridge RAM (0xA000-0xBFFF), OAM (0xFE00-0xFE9F), IO registers (0xFF00-0xFF7F), or IE (0xFFFF)";
                self.error_help(msg, at.span.clone(), help);
                None
            }
        }
    }

    /// Whether every bit pattern is a valid value of `ty`.
    fn any_bits_valid(&mut self, ty: &Ty, outer: &mut Vec<usize>) -> bool {
        match ty {
            Ty::Array(el, _) => self.any_bits_valid(el, outer),
            Ty::Struct(id) if outer.contains(id) => true,
            Ty::Bits(_) => true,
            Ty::Struct(id) => {
                outer.push(*id);
                let ok = self
                    .struct_fields(*id)
                    .iter()
                    .all(|(_, ty)| self.any_bits_valid(ty, outer));
                outer.pop();
                ok
            }
            t => t.is_numeric(),
        }
    }

    /// Checks a variable's initializer against its type, returning its constant value if known.
    /// `must_be_const` is the error when a constant value is required but the initializer is not one.
    fn var_init(&mut self, decl: &VarDecl, ty: &Ty, must_be_const: &str) -> Option<Const> {
        let Some(init) = &decl.init else {
            if decl.is_const {
                let msg = format!("constant `{}` needs a value", decl.name.name);
                self.error(msg, decl.name.span.clone());
            }
            return None;
        };
        let v = self.check_expr(init, Some(ty));
        if v.value.is_none() && v.ty != Ty::Error && *ty != Ty::Error && !must_be_const.is_empty() {
            self.error(must_be_const, init.span.clone());
            return None;
        }
        self.coerce(&v, ty)
    }

    fn sig(&mut self, id: usize) -> Sig {
        self.in_file_of(Def::Fn(id), |cx| cx.sig_in(id))
    }

    fn sig_in(&mut self, id: usize) -> Sig {
        let decl = self.fn_decls[id];
        match &self.fns[id] {
            Slot::Done(sig) => return sig.clone(),
            Slot::Busy => {
                self.cycle_error(&decl.name);
                return Sig {
                    params: vec![Ty::Error; decl.params.len()],
                    ret: Ty::Error,
                };
            }
            Slot::Todo => {}
        }
        self.fns[id] = Slot::Busy;
        let sig = Sig {
            params: decl.params.iter().map(|p| self.param_ty(p)).collect(),
            ret: self.resolve_ty(&decl.ret),
        };
        self.fns[id] = Slot::Done(sig.clone());
        sig
    }

    fn check_struct_cycles(&mut self) {
        let mut state = vec![0u8; self.structs.len()];
        for id in 0..self.structs.len() {
            self.visit_struct(id, &mut state);
        }
    }

    fn visit_struct(&mut self, id: usize, state: &mut [u8]) {
        match state[id] {
            1 => {
                let name = &self.struct_decls[id].name;
                let msg = format!("struct `{}` contains itself", name.name);
                let help = format!("refer to another `{}` through a pointer", name.name);
                let span = name.span.clone();
                self.in_file_of(Def::Struct(id), |cx| cx.error_help(msg, span, help));
                return;
            }
            2 => return,
            _ => {}
        }
        state[id] = 1;
        for (_, mut ty) in self.struct_fields(id) {
            while let Ty::Array(el, _) = ty {
                ty = *el;
            }
            if let Ty::Struct(inner) = ty {
                self.visit_struct(inner, state);
            }
        }
        state[id] = 2;
    }

    fn resolve_ty(&mut self, ty: &Type) -> Ty {
        match &ty.kind {
            TypeKind::Void => Ty::Void,
            TypeKind::Named(name) => match name.as_str() {
                "u8" => Ty::U8,
                "i8" => Ty::I8,
                "u16" => Ty::U16,
                "i16" => Ty::I16,
                "bool" => Ty::Bool,
                _ => {
                    if let Some((i, f)) = fixed_point_parts(name) {
                        if i >= 1 && matches!(i + f, 8 | 16) {
                            return Ty::Fix(i, f);
                        }
                        let msg = format!("`{name}` is not a valid fixed-point type");
                        let help = "integer and fraction bits must add up to 8 or 16, with at least 1 integer bit";
                        self.error_help(msg, ty.span.clone(), help);
                        return Ty::Error;
                    }
                    match self.lookup_item(name, &ty.span) {
                        Ok(Some(Def::Struct(id))) => Ty::Struct(id),
                        Ok(Some(Def::Enum(id))) => Ty::Enum(id),
                        Ok(Some(Def::Bits(id))) => Ty::Bits(id),
                        Ok(Some(_)) => {
                            self.error(format!("`{name}` is not a type"), ty.span.clone());
                            Ty::Error
                        }
                        Ok(None) => {
                            if self.lookup_local(name).is_some() {
                                let msg = format!("`{name}` is a variable, not a type");
                                let help = "a statement shaped `name[...] * name` reads as a declaration; only calls can be expression statements";
                                self.error_help(msg, ty.span.clone(), help);
                                return Ty::Error;
                            }
                            self.not_found(format!("unknown type `{name}`"), name, &ty.span);
                            Ty::Error
                        }
                        Err(()) => Ty::Error,
                    }
                }
            },
            TypeKind::Pointer(inner) => match without_io(inner) {
                Some(t) => Ty::Ptr(Box::new(self.value_ty(&t)), true),
                None => Ty::Ptr(Box::new(self.value_ty(inner)), false),
            },
            TypeKind::Io(_) => {
                let help = "write `io T*` for a pointer to hardware memory";
                self.error_help(
                    "`io` only applies to what a pointer points to",
                    ty.span.clone(),
                    help,
                );
                Ty::Error
            }
            TypeKind::Array(el, Some(len)) => {
                let el = self.value_ty(el);
                let n = self.const_int(len);
                self.array_of(el, n, &len.span, &ty.span)
            }
            TypeKind::Array(_, None) => {
                self.error_help(
                    "this array needs a length",
                    ty.span.clone(),
                    "only the first length of a variable with an initializer can be left out, as in `u8 a[] = {1, 2};`",
                );
                Ty::Error
            }
            TypeKind::Error => Ty::Error,
        }
    }

    /// `el[n]`, if `n` is a valid length. `len` is where the length came from.
    fn array_of(&mut self, el: Ty, n: Option<i64>, len: &Span, whole: &Span) -> Ty {
        match n {
            Some(n @ 1..=65535) => {
                let arr = Ty::Array(Box::new(el), n as u16);
                self.limit_size(arr, whole)
            }
            Some(n) => {
                let msg = format!("array length must be between 1 and 65535, found {n}");
                self.error(msg, len.clone());
                Ty::Error
            }
            None => Ty::Error,
        }
    }

    /// A parameter's type. An outermost array length left out, as in `u8 text[]`, makes it a
    /// slice: any length of array can be passed.
    fn param_ty(&mut self, p: &Param) -> Ty {
        let slice = match &p.ty.kind {
            TypeKind::Array(el, None) => Some(match without_io(el) {
                Some(plain) => (self.value_ty(&plain), true),
                None => (self.value_ty(el), false),
            }),
            _ => None,
        };
        match slice {
            Some((Ty::Error, _)) => Ty::Error,
            Some((el, io)) => Ty::Slice(Box::new(el), io, p.is_const),
            None => {
                if p.is_const {
                    let help = "a parameter is already a copy; `const` marks a slice parameter, as in `const u8 text[]`, whose elements cannot change";
                    self.error_help(
                        "only slice parameters can be `const`",
                        p.name.span.clone(),
                        help,
                    );
                }
                self.value_ty(&p.ty)
            }
        }
    }

    /// A declared variable's type. An outermost array length left out, as in `u8 a[] = {1, 2};`,
    /// comes from the initializer.
    fn decl_ty(&mut self, decl: &VarDecl) -> Ty {
        let TypeKind::Array(el, None) = &decl.ty.kind else {
            return self.value_ty(&decl.ty);
        };
        let el = self.value_ty(el);
        let Some(init) = &decl.init else {
            let msg = format!(
                "`{}` needs an initializer to give its length",
                decl.name.name
            );
            self.error(msg, decl.ty.span.clone());
            return Ty::Error;
        };
        let n = match &init.kind {
            ExprKind::InitList(items) if items.is_empty() => {
                let msg = "an empty initializer list cannot give an array length";
                self.error(msg, init.span.clone());
                return Ty::Error;
            }
            ExprKind::InitList(items) => Some(items.len() as i64),
            ExprKind::Str(s) if !s.is_empty() => Some(s.len() as i64),
            // The literal reports its own error.
            ExprKind::Str(_) => return Ty::Error,
            _ if asset_path(init).is_some() => match self.check_expr(init, None).ty {
                Ty::Array(_, n) => Some(i64::from(n)),
                _ => return Ty::Error,
            },
            _ => {
                let help =
                    "write the length, or initialize with a list such as `{1, 2}`, or a string";
                self.error_help(
                    "only an initializer list, a string, or an asset can give an array its length",
                    init.span.clone(),
                    help,
                );
                return Ty::Error;
            }
        };
        self.array_of(el, n, &init.span, &decl.ty.span)
    }

    /// A type that values can have, so not `void`.
    fn value_ty(&mut self, ty: &Type) -> Ty {
        match self.resolve_ty(ty) {
            Ty::Void => {
                self.error(
                    "`void` is only allowed as a function return type",
                    ty.span.clone(),
                );
                Ty::Error
            }
            t => t,
        }
    }

    /// Evaluates an integer constant expression, such as an array length or enum value.
    fn const_int(&mut self, e: &Expr) -> Option<i64> {
        let v = self.check_expr(e, None);
        match v.ty {
            Ty::Error => None,
            ref t if t.int_or_lit() || matches!(t, Ty::Enum(_)) => {
                let n = v.int();
                if n.is_none() {
                    self.error("expected a constant expression", e.span.clone());
                }
                n
            }
            ref t => {
                let msg = format!("expected an integer, found {}", self.describe(t));
                self.error(msg, e.span.clone());
                None
            }
        }
    }

    /// Implicitly converts `v` to `to`, reporting an error if that is not allowed.
    /// Returns the converted constant value, if known.
    fn note_conversion(&mut self, v: &Val, to: &Ty, value: &Option<Const>) {
        if let Some(id) = v.id
            && let Some(info) = &mut self.exprs[self.file][id.0 as usize]
        {
            info.converted = Some(to.clone());
            info.value = value.clone();
        }
    }

    fn coerce(&mut self, v: &Val, to: &Ty) -> Option<Const> {
        if v.ty == Ty::Error || *to == Ty::Error {
            return None;
        }
        if v.ty == Ty::IntLit && to.is_numeric() {
            let n = v.int()?;
            if let Some(raw) = lit_to(n, to) {
                let value = Some(Const::Int(raw));
                self.note_conversion(v, to, &value);
                return value;
            }
            let msg = format!("{n} does not fit in `{}`", self.show(to));
            self.error(msg, v.span.clone());
            return None;
        }
        if let Ty::Slice(el, io, ro) = to {
            let (from_el, from_io, from_ro) = match &v.ty {
                Ty::Array(e, _) => (&**e, v.io, v.place != Place::Mut),
                Ty::Slice(e, i, r) => (&**e, *i, *r),
                _ => (&Ty::Error, false, false),
            };
            if from_el == &**el {
                if from_io && !io {
                    let help = "declare the parameter `io`, as in `io u8 dst[]`";
                    self.error_help("this is hardware memory", v.span.clone(), help);
                } else if from_ro && !ro {
                    let help = "declare the parameter `const`, as in `const u8 text[]`, or pass a variable";
                    self.error_help(
                        "a non-`const` slice needs an array it can change",
                        v.span.clone(),
                        help,
                    );
                } else {
                    self.note_conversion(v, to, &v.value);
                }
                return None;
            }
        }
        if widens(&v.ty, to) {
            if v.ty != *to {
                self.note_conversion(v, to, &v.value);
            }
            return v.value.clone();
        }
        let msg = format!(
            "expected `{}`, found {}",
            self.show(to),
            self.describe(&v.ty)
        );
        if v.ty.is_numeric() && to.is_numeric() {
            let help = format!("narrowing needs an explicit cast: `({})`", self.show(to));
            self.error_help(msg, v.span.clone(), help);
        } else if matches!(v.ty, Ty::Bool | Ty::Enum(_)) && to.is_int() {
            let help = format!("convert with a cast: `({})`", self.show(to));
            self.error_help(msg, v.span.clone(), help);
        } else {
            self.error(msg, v.span.clone());
        }
        None
    }

    fn lookup_local(&self, name: &str) -> Option<usize> {
        self.scopes.iter().rev().find_map(|s| s.get(name).copied())
    }

    fn declare(
        &mut self,
        name: &Ident,
        ty: Ty,
        is_const: bool,
        value: Option<Const>,
        assigned: bool,
    ) {
        if name.name.is_empty() {
            return;
        }
        let scope = self.scopes.last_mut().expect("inside a function");
        if scope.contains_key(&name.name) {
            let msg = format!("`{}` is already declared in this scope", name.name);
            self.error(msg, name.span.clone());
            return;
        }
        let sym = Sym::Local(self.current_fn, self.locals.len());
        scope.insert(name.name.clone(), self.locals.len());
        self.locals.push(Local {
            name: name.name.clone(),
            ty,
            is_const,
            value,
            zeroed: false,
        });
        self.declared(name.span.clone(), sym);
        let i = self.locals.len() - 1;
        self.flow.assigned.resize(i, false);
        self.flow.assigned.push(assigned);
    }

    fn mark_assigned(&mut self, local: usize) {
        if let Some(a) = self.flow.assigned.get_mut(local) {
            *a = true;
        }
    }

    fn check_fn(&mut self, id: usize) {
        self.file = self.file_of(Def::Fn(id));
        self.current_fn = id;
        let decl = self.fn_decls[id];
        let sig = self.sig(id);
        self.ret = sig.ret;
        self.locals.clear();
        self.scopes = vec![HashMap::new()];
        self.flow = Flow::start();
        self.in_body = true;
        for (param, ty) in decl.params.iter().zip(sig.params) {
            self.declare(&param.name, ty, false, None, true);
        }
        for stmt in &decl.body.stmts {
            self.stmt(stmt);
        }
        self.in_body = false;
        if self.flow.live && !matches!(self.ret, Ty::Void | Ty::Error) {
            let msg = format!(
                "`{}` can reach its end without returning a value",
                decl.name.name
            );
            let help = format!("add `return` with a `{}` value", self.show(&self.ret));
            self.error_help(msg, decl.name.span.clone(), help);
        }
        self.fn_locals[id] = self
            .locals
            .iter()
            .map(|l| LocalInfo {
                name: l.name.clone(),
                ty: l.ty.clone(),
                zeroed: l.zeroed,
            })
            .collect();
    }

    fn scoped(&mut self, stmt: &Stmt) {
        self.scopes.push(HashMap::new());
        self.stmt(stmt);
        self.scopes.pop();
    }

    /// Checks a loop body; returns the joined flows at its `break`s and `continue`s.
    fn loop_body(&mut self, body: &Stmt) -> (Flow, Flow) {
        self.breaks.push(Flow::default());
        self.continues.push(Flow::default());
        self.scoped(body);
        let continues = self.continues.pop().expect("pushed above");
        (self.breaks.pop().expect("pushed above"), continues)
    }

    /// Flow after a loop: through its condition turning false (unless that never happens) or a `break`.
    fn after_loop(exit: Flow, cond: Option<i64>, breaks: Flow) -> Flow {
        if cond == Some(1) {
            breaks
        } else {
            exit.join(breaks)
        }
    }

    fn stmt(&mut self, stmt: &Stmt) {
        match &stmt.kind {
            StmtKind::Var(decl) => {
                let ty = self.decl_ty(decl);
                let must_be_const = if decl.is_const {
                    "a constant needs a constant value"
                } else {
                    ""
                };
                if let Some(at) = &decl.at {
                    let msg = "only globals can be placed at an address";
                    self.error(msg, at.span.clone());
                }
                let value = self.var_init(decl, &ty, must_be_const);
                let value = if decl.is_const { value } else { None };
                let assigned = decl.init.is_some();
                self.declare(&decl.name, ty, decl.is_const, value, assigned);
            }
            StmtKind::Assign {
                target,
                op: None,
                value,
            } if matches!(&target.kind, ExprKind::Name(n) if self.lookup_local(n).is_some()) => {
                let ExprKind::Name(name) = &target.kind else {
                    unreachable!()
                };
                let i = self.lookup_local(name).expect("checked by the guard");
                let place = if self.locals[i].is_const {
                    Place::Const
                } else {
                    Place::Mut
                };
                let mut t = Val::at(self.locals[i].ty.clone(), None, place, target.span.clone());
                t.res = Some(Res::Local(i));
                self.record(target, &mut t);
                self.require_mut(&t);
                let v = self.check_expr(value, Some(&t.ty));
                self.coerce(&v, &t.ty);
                self.mark_assigned(i);
            }
            StmtKind::Expr(e) => {
                if !matches!(e.kind, ExprKind::Call(..) | ExprKind::Error) {
                    self.error_help(
                        "this expression does nothing",
                        e.span.clone(),
                        "only function calls can be used as statements",
                    );
                }
                self.check_expr(e, None);
            }
            StmtKind::Assign { target, op, value } => {
                let use_ = if op.is_some() {
                    Use::ReadWrite
                } else {
                    Use::Write
                };
                let t = self.target(target, use_);
                self.require_mut(&t);
                let v = match op {
                    None => self.check_expr(value, Some(&t.ty)),
                    Some(op) => {
                        let r = self.check_expr(value, operand_expected(*op, Some(&t.ty)));
                        let l = Val {
                            value: None,
                            ..t.clone()
                        };
                        self.binary(*op, l, r, Some(&t.ty), value.span.clone())
                    }
                };
                let c = self.coerce(&v, &t.ty);
                if op.is_none() {
                    self.check_field_fits(&t, c.as_ref(), &value.span);
                }
            }
            StmtKind::IncDec { target, inc } => {
                let t = self.target(target, Use::ReadWrite);
                if self.require_mut(&t) && !t.ty.is_numeric() {
                    let op = if *inc { "++" } else { "--" };
                    let msg = format!("cannot apply `{op}` to `{}`", self.show(&t.ty));
                    self.error(msg, target.span.clone());
                }
            }
            StmtKind::If { cond, then, els } => {
                let c = self.cond(cond);
                let before = self.flow.clone();
                if c == Some(0) {
                    self.flow.live = false;
                }
                self.scoped(then);
                let after_then = std::mem::replace(&mut self.flow, before);
                if c == Some(1) {
                    self.flow.live = false;
                }
                if let Some(els) = els {
                    self.scoped(els);
                }
                self.flow = after_then.join(std::mem::take(&mut self.flow));
            }
            StmtKind::While { cond, body } => {
                let c = self.cond(cond);
                let exit = self.flow.clone();
                let (breaks, _) = self.loop_body(body);
                self.flow = Self::after_loop(exit, c, breaks);
            }
            StmtKind::DoWhile { body, cond } => {
                let (breaks, continues) = self.loop_body(body);
                self.flow = std::mem::take(&mut self.flow).join(continues);
                let c = self.cond(cond);
                self.flow = Self::after_loop(self.flow.clone(), c, breaks);
            }
            StmtKind::For {
                init,
                cond,
                step,
                body,
            } => {
                self.scopes.push(HashMap::new());
                if let Some(init) = init {
                    self.stmt(init);
                }
                let c = match cond {
                    Some(cond) => self.cond(cond),
                    None => Some(1),
                };
                let exit = self.flow.clone();
                let (breaks, continues) = self.loop_body(body);
                if let Some(step) = step {
                    self.flow = std::mem::take(&mut self.flow).join(continues);
                    self.stmt(step);
                }
                self.flow = Self::after_loop(exit, c, breaks);
                self.scopes.pop();
            }
            StmtKind::Switch { scrutinee, cases } => self.switch(scrutinee, cases),
            StmtKind::Break => {
                let flow = std::mem::take(&mut self.flow);
                match self.breaks.last_mut() {
                    Some(b) => *b = std::mem::take(b).join(flow),
                    None => self.error("`break` outside of a loop or switch", stmt.span.clone()),
                }
            }
            StmtKind::Continue => {
                let flow = std::mem::take(&mut self.flow);
                match self.continues.last_mut() {
                    Some(c) => *c = std::mem::take(c).join(flow),
                    None => self.error("`continue` outside of a loop", stmt.span.clone()),
                }
            }
            StmtKind::Return(value) => {
                self.ret(value.as_ref(), stmt.span.clone());
                self.flow.live = false;
            }
            StmtKind::Block(block) => {
                self.scopes.push(HashMap::new());
                for stmt in &block.stmts {
                    self.stmt(stmt);
                }
                self.scopes.pop();
            }
            StmtKind::Error => {}
        }
    }

    /// Checks the target of an assignment, `++`, or `--`.
    fn target(&mut self, target: &Expr, use_: Use) -> Val {
        let ExprKind::Field(base, field) = &target.kind else {
            return self.check_expr(target, None);
        };
        let mut v = self.field(base, field, target.span.clone(), use_);
        self.record(target, &mut v);
        v
    }

    /// Reports a constant too wide for the bit field `t` it is stored in.
    fn check_field_fits(&mut self, t: &Val, value: Option<&Const>, span: &Span) {
        let (Some((id, i)), Some(Const::Int(n))) = (t.bits_field, value) else {
            return;
        };
        let f = &self.bits_layout(id).fields[i];
        if (*n >> f.len) != 0 {
            let msg = format!("{n} does not fit in the {}-bit field `{}`", f.len, f.name);
            self.error(msg, span.clone());
        }
    }

    /// Reports an error unless `v` can be assigned to.
    fn require_mut(&mut self, v: &Val) -> bool {
        match v.place {
            _ if v.ty == Ty::Error => false,
            _ if matches!(v.ty, Ty::Slice(..)) => {
                self.error("a slice parameter cannot be assigned", v.span.clone());
                false
            }
            Place::Mut => true,
            Place::Const => {
                self.error("cannot assign to a constant", v.span.clone());
                false
            }
            Place::Temp => {
                self.error("cannot assign to this expression", v.span.clone());
                false
            }
        }
    }

    /// Checks a condition and returns its value if it is constant.
    fn cond(&mut self, e: &Expr) -> Option<i64> {
        let v = self.check_expr(e, Some(&Ty::Bool));
        if v.ty.int_or_lit() || v.ty.is_numeric() {
            let msg = format!("condition must be `bool`, found {}", self.describe(&v.ty));
            self.error_help(msg, e.span.clone(), "compare explicitly, e.g. `x != 0`");
            None
        } else {
            self.coerce(&v, &Ty::Bool).and_then(|c| c.int())
        }
    }

    fn ret(&mut self, value: Option<&Expr>, span: Span) {
        let ret = self.ret.clone();
        match (value, &ret) {
            (None, Ty::Void | Ty::Error) => {}
            (None, _) => {
                let help = format!("this function returns `{}`", self.show(&ret));
                self.error_help("missing return value", span, help);
            }
            (Some(e), Ty::Void) => {
                self.check_expr(e, None);
                self.error("a `void` function cannot return a value", e.span.clone());
            }
            (Some(e), _) => {
                let v = self.check_expr(e, Some(&ret));
                self.coerce(&v, &ret);
            }
        }
    }

    fn switch(&mut self, scrutinee: &Expr, cases: &[Case]) {
        let s = self.check_expr(scrutinee, None);
        let ty = match &s.ty {
            t if t.is_int() || matches!(t, Ty::Bool | Ty::Enum(_)) => s.ty.clone(),
            Ty::Error => Ty::Error,
            t => {
                let msg = format!("cannot switch on {}", self.describe(t));
                self.error(msg, scrutinee.span.clone());
                Ty::Error
            }
        };
        let mut seen = Vec::new();
        let mut has_default = false;
        let start = self.flow.clone();
        let mut ends = Flow::default();
        self.breaks.push(Flow::default());
        for case in cases {
            if case.patterns.is_empty() {
                if has_default {
                    self.error("duplicate `default` case", case.span.clone());
                }
                has_default = true;
            }
            for pattern in &case.patterns {
                let v = self.check_expr(pattern, Some(&ty));
                if v.ty == Ty::Error || ty == Ty::Error {
                    continue;
                }
                if v.value.is_none() {
                    self.error("case value must be a constant", pattern.span.clone());
                    continue;
                }
                if let Some(Const::Int(n)) = self.coerce(&v, &ty) {
                    if seen.contains(&n) {
                        self.error("duplicate case value", pattern.span.clone());
                    }
                    seen.push(n);
                }
            }
            self.flow = start.clone();
            self.scopes.push(HashMap::new());
            for stmt in &case.body {
                self.stmt(stmt);
            }
            self.scopes.pop();
            ends = ends.join(std::mem::take(&mut self.flow));
        }
        let breaks = self.breaks.pop().expect("pushed above");
        self.flow = ends.join(breaks);
        let mut exhaustive = has_default || (ty == Ty::Bool && seen.len() == 2);
        if let Ty::Enum(id) = ty
            && !has_default
        {
            let decl = self.enum_decls[id];
            let missing: Vec<String> = decl
                .variants
                .iter()
                .zip(self.enum_values(id))
                .filter(|(_, value)| !seen.contains(value))
                .map(|(v, _)| format!("`{}.{}`", decl.name.name, v.name.name))
                .collect();
            if !missing.is_empty() {
                let msg = format!("switch does not handle {}", missing.join(", "));
                self.error_help(
                    msg,
                    scrutinee.span.clone(),
                    "add the missing cases or a `default:`",
                );
            }
            exhaustive = true;
        }
        if !exhaustive {
            self.flow = std::mem::take(&mut self.flow).join(start);
        }
    }

    fn check_expr(&mut self, e: &Expr, expected: Option<&Ty>) -> Val {
        let mut v = self.expr_kind(e, expected);
        self.record(e, &mut v);
        v
    }

    /// Saves what was found about `e` for later stages and ties `v` to it.
    fn record(&mut self, e: &Expr, v: &mut Val) {
        v.id = Some(e.id);
        self.exprs[self.file][e.id.0 as usize] = Some(ExprInfo {
            ty: v.ty.clone(),
            converted: None,
            value: v.value.clone(),
            res: v.res,
        });
    }

    fn expr_kind(&mut self, e: &Expr, expected: Option<&Ty>) -> Val {
        let span = e.span.clone();
        match &e.kind {
            ExprKind::Int(n) => match i64::try_from(*n) {
                Ok(n) => Val::temp(Ty::IntLit, Some(Const::Int(n)), span),
                Err(_) => {
                    self.error("integer literal is too large", span.clone());
                    Val::error(span)
                }
            },
            ExprKind::Bool(b) => Val::temp(Ty::Bool, Some(Const::Int(i64::from(*b))), span),
            ExprKind::Str(s) => {
                let bytes = s.as_bytes();
                if bytes.is_empty() || bytes.len() > 65535 {
                    self.error("string literal must be 1 to 65535 bytes long", span.clone());
                    return Val::error(span);
                }
                let value = bytes.iter().map(|&b| Const::Int(i64::from(b))).collect();
                let ty = Ty::Array(Box::new(Ty::U8), bytes.len() as u16);
                Val::temp(ty, Some(Const::List(value)), span)
            }
            ExprKind::Name(name) => self.name(name, span),
            ExprKind::Unary(op, x) => self.unary(*op, x, expected, span),
            ExprKind::Binary(op, l, r) => {
                let exp = operand_expected(*op, expected);
                let l = self.check_expr(l, exp);
                let r_exp = if matches!(op, BinOp::Shl | BinOp::Shr) {
                    None
                } else {
                    exp
                };
                let r = self.check_expr(r, r_exp);
                self.binary(*op, l, r, expected, span)
            }
            ExprKind::Ternary(c, a, b) => {
                let c = self.check_expr(c, Some(&Ty::Bool));
                let c = self.coerce(&c, &Ty::Bool).and_then(|c| c.int());
                let a = self.check_expr(a, expected);
                let b = self.check_expr(b, expected);
                let Some(ty) = self.operand_ty(&a, &b, &span) else {
                    return Val::error(span);
                };
                let ty = contextual(&ty, expected);
                let Some(ty) = self.infer_lit(ty, c.is_some(), expected, &span) else {
                    return Val::error(span);
                };
                let a = self.coerce(&a, &ty);
                let b = self.coerce(&b, &ty);
                let value = match c {
                    Some(0) => b,
                    Some(_) => a,
                    None => None,
                };
                Val::temp(ty, value, span)
            }
            ExprKind::Call(f, args) => self.call(f, args, span),
            ExprKind::Index(base, index) => self.index(base, index, span),
            ExprKind::Field(base, field) => self.field(base, field, span, Use::Read),
            ExprKind::Cast(ty, x) => self.cast(ty, x, span),
            ExprKind::InitList(items) => self.init_list(items, expected, span),
            ExprKind::Designated(_, value) => {
                self.error(
                    "`.field = value` only works in an initializer list for a `bits` type",
                    span.clone(),
                );
                self.check_expr(value, None);
                Val::error(span)
            }
            ExprKind::Error => Val::error(span),
        }
    }

    fn name(&mut self, name: &str, span: Span) -> Val {
        if let Some(i) = self.lookup_local(name) {
            if self.flow.live && self.flow.assigned.get(i) == Some(&false) {
                let msg = format!("`{name}` is used before it is assigned");
                let help = "give it a value where it is declared";
                self.error_help(msg, span.clone(), help);
                self.mark_assigned(i);
            }
            let local = &self.locals[i];
            let place = if local.is_const {
                Place::Const
            } else {
                Place::Mut
            };
            let mut v = Val::at(local.ty.clone(), local.value.clone(), place, span.clone());
            v.res = Some(Res::Local(i));
            self.note(span, Sym::Local(self.current_fn, i));
            return v;
        }
        let Ok(def) = self.lookup_item(name, &span) else {
            return Val::error(span);
        };
        match def {
            Some(Def::Global(id)) => {
                let g = self.global(id);
                let (value, place) = if g.is_const {
                    (g.value, Place::Const)
                } else {
                    (None, Place::Mut)
                };
                let mut v = Val::at(g.ty, value, place, span);
                v.res = Some(Res::Global(id));
                v.io = g.addr.is_some();
                v
            }
            Some(Def::Fn(_)) => {
                let msg = format!("function `{name}` must be called");
                self.error_help(msg, span.clone(), format!("call it: `{name}(...)`"));
                Val::error(span)
            }
            Some(Def::Struct(_) | Def::Enum(_) | Def::Bits(_)) => {
                self.error(format!("`{name}` is a type, not a value"), span.clone());
                Val::error(span)
            }
            None => {
                self.not_found(format!("cannot find `{name}` in this scope"), name, &span);
                Val::error(span)
            }
        }
    }

    fn unary(&mut self, op: UnaryOp, x: &Expr, expected: Option<&Ty>, span: Span) -> Val {
        match op {
            UnaryOp::Not => {
                let v = self.check_expr(x, Some(&Ty::Bool));
                let value = self.coerce(&v, &Ty::Bool).and_then(|c| c.int());
                Val::temp(Ty::Bool, value.map(|b| Const::Int(1 - b)), span)
            }
            UnaryOp::Neg | UnaryOp::BitNot => {
                let v = self.check_expr(x, expected);
                if v.ty == Ty::Error {
                    return Val::error(span);
                }
                let neg = op == UnaryOp::Neg;
                let sym = if neg { "-" } else { "~" };
                let ty = match &v.ty {
                    Ty::IntLit if neg => Ty::IntLit,
                    Ty::IntLit => match expected {
                        Some(t) if t.is_int() => t.clone(),
                        _ => {
                            self.error_help(
                                "cannot infer the type of `~` applied to a literal",
                                span.clone(),
                                "cast the literal, e.g. `~(u8)0x0F`",
                            );
                            return Val::error(span);
                        }
                    },
                    t => contextual(t, expected),
                };
                let ok = match &ty {
                    Ty::IntLit | Ty::I8 | Ty::I16 | Ty::Fix(..) => neg,
                    t => !neg && t.is_int(),
                };
                if !ok {
                    let msg = format!("cannot apply `{sym}` to `{}`", self.show(&ty));
                    if neg && ty.is_int() {
                        let help = "cast to a signed type first, e.g. `-(i16)x`";
                        self.error_help(msg, span.clone(), help);
                    } else {
                        self.error(msg, span.clone());
                    }
                    return Val::error(span);
                }
                let n = self.convert(&v, &ty);
                let value = n.and_then(|n| match (&ty, neg) {
                    (Ty::IntLit, _) => n.checked_neg(),
                    (_, true) => Some(ty.wrap(-n)),
                    (_, false) => Some(ty.wrap(!n)),
                });
                Val::temp(ty, value.map(Const::Int), span)
            }
            UnaryOp::AddrOf => {
                self.zero_if_unassigned(x);
                let v = self.check_expr(x, None);
                match v.place {
                    _ if v.ty == Ty::Error => Val::error(span),
                    _ if v.bits_field.is_some() => {
                        self.error("cannot take the address of a bit field", span.clone());
                        Val::error(span)
                    }
                    _ if matches!(v.ty, Ty::Slice(..)) => {
                        let help = "index it instead: `&s[0]`";
                        self.error_help("cannot take the address of a slice", span.clone(), help);
                        Val::error(span)
                    }
                    Place::Mut => {
                        let value = self
                            .const_addr(x)
                            .and_then(|(global, offset)| {
                                Some((global, u16::try_from(offset).ok()?))
                            })
                            .map(|(global, offset)| Const::Addr { global, offset });
                        Val::temp(Ty::Ptr(Box::new(v.ty), v.io), value, span)
                    }
                    Place::Const => {
                        self.error("cannot take the address of a constant", span.clone());
                        Val::error(span)
                    }
                    Place::Temp => {
                        self.error("cannot take the address of a temporary value", span.clone());
                        Val::error(span)
                    }
                }
            }
            UnaryOp::Deref => {
                let v = self.check_expr(x, None);
                match v.ty {
                    Ty::Ptr(inner, io) => {
                        let mut v = Val::at(*inner, None, Place::Mut, span);
                        v.io = io;
                        v
                    }
                    Ty::Error => Val::error(span),
                    t => {
                        let msg = format!("cannot dereference {}", self.describe(&t));
                        self.error(msg, span.clone());
                        Val::error(span)
                    }
                }
            }
        }
    }

    /// The type both operands convert to, before any contextual widening.
    fn operand_ty(&mut self, l: &Val, r: &Val, span: &Span) -> Option<Ty> {
        match (&l.ty, &r.ty) {
            (Ty::Error, _) | (_, Ty::Error) => None,
            (Ty::IntLit, t) | (t, Ty::IntLit) => Some(t.clone()),
            (a, b) if a == b => Some(a.clone()),
            (a, b) => common(a, b).or_else(|| {
                let msg = format!("mismatched types `{}` and `{}`", self.show(a), self.show(b));
                if a.is_numeric() && b.is_numeric() {
                    let help = "cast one side so both have the same type";
                    self.error_help(msg, span.clone(), help);
                } else {
                    self.error(msg, span.clone());
                }
                None
            }),
        }
    }

    fn binary(&mut self, op: BinOp, l: Val, r: Val, expected: Option<&Ty>, span: Span) -> Val {
        use BinOp::*;
        if l.ty == Ty::Error || r.ty == Ty::Error {
            return Val::error(span);
        }
        match op {
            And | Or => {
                let a = self.coerce(&l, &Ty::Bool).and_then(|c| c.int());
                let b = self.coerce(&r, &Ty::Bool).and_then(|c| c.int());
                let value = match (op, a, b) {
                    (And, Some(0), _) | (Or, Some(1), _) => a,
                    (_, Some(_), b) => b,
                    _ => None,
                };
                Val::temp(Ty::Bool, value.map(Const::Int), span)
            }
            Eq | Ne | Lt | Gt | Le | Ge => {
                let Some(ty) = self.operand_ty(&l, &r, &span) else {
                    return Val::error(span);
                };
                let ok = if matches!(op, Eq | Ne) {
                    !matches!(ty, Ty::Array(..) | Ty::Struct(_) | Ty::Slice(..) | Ty::Void)
                } else {
                    ty.is_numeric() || ty == Ty::IntLit
                };
                if !ok {
                    let msg = format!("cannot compare `{}` with `{}`", self.show(&ty), op_str(op));
                    self.error(msg, span.clone());
                    return Val::error(span);
                }
                let a = self.convert(&l, &ty);
                let b = self.convert(&r, &ty);
                let value = a.zip(b).map(|(a, b)| match op {
                    Eq => a == b,
                    Ne => a != b,
                    Lt => a < b,
                    Gt => a > b,
                    Le => a <= b,
                    _ => a >= b,
                });
                Val::temp(Ty::Bool, value.map(|b| Const::Int(i64::from(b))), span)
            }
            Shl | Shr => {
                let ty = match &l.ty {
                    Ty::IntLit => Ty::IntLit,
                    t => contextual(t, expected),
                };
                let Some(ty) = self.infer_lit(ty, r.int().is_some(), expected, &span) else {
                    return Val::error(span);
                };
                if !ty.int_or_lit() {
                    let msg = format!("cannot shift {}", self.describe(&ty));
                    self.error(msg, l.span.clone());
                    return Val::error(span);
                }
                if !r.ty.int_or_lit() {
                    let msg = format!(
                        "shift amount must be an integer, found {}",
                        self.describe(&r.ty)
                    );
                    self.error(msg, r.span.clone());
                    return Val::error(span);
                }
                let amount = r.int();
                if amount.is_some_and(|n| n < 0) {
                    self.error("shift amount cannot be negative", r.span.clone());
                    return Val::error(span);
                }
                let a = self.convert(&l, &ty);
                let value = match (a, amount) {
                    (Some(a), Some(n)) if ty == Ty::IntLit => {
                        let shifted = if op == Shl {
                            (n < 63).then(|| a << n).filter(|s| s >> n == a)
                        } else {
                            Some(a >> n.min(63))
                        };
                        if shifted.is_none() {
                            self.error("constant expression overflows", span.clone());
                        }
                        shifted
                    }
                    (Some(a), Some(n)) if op == Shl => Some(if n >= i64::from(ty.bits()) {
                        0
                    } else {
                        ty.wrap(a << n)
                    }),
                    (Some(a), Some(n)) => Some(a >> n.min(63)),
                    _ => None,
                };
                Val::temp(ty, value.map(Const::Int), span)
            }
            Add | Sub | Mul | Div | Rem | BitAnd | BitOr | BitXor => {
                let Some(ty) = self.operand_ty(&l, &r, &span) else {
                    return Val::error(span);
                };
                let ty = contextual(&ty, expected);
                let ok = match op {
                    Add | Sub | Mul | Div => ty.is_numeric(),
                    _ => ty.is_int(),
                } || ty == Ty::IntLit;
                if !ok {
                    let msg = format!("cannot apply `{}` to `{}`", op_str(op), self.show(&ty));
                    if matches!(ty, Ty::Ptr(..)) {
                        self.error_help(
                            "pointer arithmetic is not allowed",
                            span.clone(),
                            "index an array instead",
                        );
                    } else {
                        self.error(msg, span.clone());
                    }
                    return Val::error(span);
                }
                let a = self.convert(&l, &ty);
                let b = self.convert(&r, &ty);
                if matches!(op, Div | Rem) && b == Some(0) {
                    self.error("division by zero", r.span.clone());
                    return Val::error(span);
                }
                let (Some(a), Some(b)) = (a, b) else {
                    return Val::temp(ty, None, span);
                };
                let value = if ty == Ty::IntLit {
                    let v = match op {
                        Add => a.checked_add(b),
                        Sub => a.checked_sub(b),
                        Mul => a.checked_mul(b),
                        Div => a.checked_div(b),
                        Rem => a.checked_rem(b),
                        BitAnd => Some(a & b),
                        BitOr => Some(a | b),
                        _ => Some(a ^ b),
                    };
                    if v.is_none() {
                        self.error("constant expression overflows", span.clone());
                    }
                    v
                } else if matches!(ty, Ty::Fix(..)) {
                    match op {
                        Add => Some(ty.wrap(a + b)),
                        Sub => Some(ty.wrap(a - b)),
                        _ => None,
                    }
                } else {
                    Some(ty.wrap(match op {
                        Add => a + b,
                        Sub => a - b,
                        Mul => a * b,
                        Div => a / b,
                        Rem => a % b,
                        BitAnd => a & b,
                        BitOr => a | b,
                        _ => a ^ b,
                    }))
                };
                Val::temp(ty, value.map(Const::Int), span)
            }
        }
    }

    /// An untyped literal result whose value is not known at compile time takes its type from
    /// context; without one, it is an error.
    fn infer_lit(&mut self, ty: Ty, known: bool, expected: Option<&Ty>, span: &Span) -> Option<Ty> {
        if ty != Ty::IntLit || known {
            return Some(ty);
        }
        match expected {
            Some(t) if t.is_numeric() => Some(t.clone()),
            _ => {
                self.error_help(
                    "cannot infer the type of this expression",
                    span.clone(),
                    "cast a literal in it, e.g. `(u8)1`",
                );
                None
            }
        }
    }

    /// Converts an operand to the operation's type and returns its constant value.
    fn convert(&mut self, v: &Val, ty: &Ty) -> Option<i64> {
        if *ty == Ty::IntLit {
            v.int()
        } else {
            self.coerce(v, ty).and_then(|c| c.int())
        }
    }

    fn call(&mut self, f: &Expr, args: &[Expr], span: Span) -> Val {
        let sig = match &f.kind {
            ExprKind::Name(name) if self.lookup_local(name).is_none() => {
                match self.lookup_item(name, &f.span) {
                    Ok(Some(Def::Fn(id))) if self.fn_decls[id].interrupt.is_some() => {
                        self.error_help(
                            format!("`{name}` is an interrupt handler and cannot be called"),
                            f.span.clone(),
                            "the hardware runs it when its interrupt is requested",
                        );
                        None
                    }
                    Ok(Some(Def::Fn(id))) => Some((name, id, self.sig(id))),
                    Ok(None) if Builtin::from_name(name).is_some() => {
                        let b = Builtin::from_name(name).expect("checked by the guard");
                        return self.builtin_call(b, args, span);
                    }
                    Ok(None) if AssetKind::from_name(name).is_some() => {
                        let kind = AssetKind::from_name(name).expect("checked by the guard");
                        return self.asset_call(kind, args, span);
                    }
                    Ok(Some(_)) => {
                        self.error(format!("`{name}` is not a function"), f.span.clone());
                        None
                    }
                    Ok(None) => {
                        let msg = format!("cannot find function `{name}`");
                        self.not_found(msg, name, &f.span);
                        None
                    }
                    Err(()) => None,
                }
            }
            ExprKind::Name(name) => {
                self.error(format!("`{name}` is not a function"), f.span.clone());
                None
            }
            _ => {
                self.error("only named functions can be called", f.span.clone());
                None
            }
        };
        let Some((name, id, sig)) = sig else {
            for arg in args {
                self.check_expr(arg, None);
            }
            return Val::error(span);
        };
        if args.len() != sig.params.len() {
            let msg = format!(
                "`{name}` takes {} argument{}, but {} {} given",
                sig.params.len(),
                if sig.params.len() == 1 { "" } else { "s" },
                args.len(),
                if args.len() == 1 { "was" } else { "were" },
            );
            self.error(msg, span.clone());
        }
        for (i, arg) in args.iter().enumerate() {
            match sig.params.get(i) {
                Some(ty) => {
                    let v = self.check_expr(arg, Some(ty));
                    self.coerce(&v, ty);
                }
                None => {
                    self.check_expr(arg, None);
                }
            }
        }
        let mut v = Val::temp(sig.ret, None, span);
        v.res = Some(Res::Fn(id));
        if self.in_body {
            self.calls[self.current_fn].push((id, v.span.clone()));
        }
        v
    }

    /// `tiles`, `tileset`, or `tilemap`: converts the named file into a constant array.
    fn asset_call(&mut self, kind: AssetKind, args: &[Expr], span: Span) -> Val {
        let key = (self.file, span.start);
        if let Some(v) = self.assets.get(&key) {
            return v.clone();
        }
        let vals: Vec<Val> = args.iter().map(|a| self.check_expr(a, None)).collect();
        let v = match self.convert_asset(kind, args, &vals) {
            Ok((ty, value)) => match self.limit_size(ty, &span) {
                Ty::Error => Val::error(span),
                ty => Val::temp(ty, Some(value), span),
            },
            Err(Some(msg)) => {
                self.error(msg, span.clone());
                Val::error(span)
            }
            Err(None) => Val::error(span),
        };
        self.assets.insert(key, v.clone());
        v
    }

    /// The asset's type and value. `Err(None)` means an error was already reported.
    fn convert_asset(
        &mut self,
        kind: AssetKind,
        args: &[Expr],
        vals: &[Val],
    ) -> Result<(Ty, Const), Option<String>> {
        let name = kind.name();
        let Some(ExprKind::Str(path)) = args.first().map(|a| &a.kind) else {
            let usage = match kind {
                AssetKind::Tiles => "`tiles(\"sheet.png\")` or `tiles(\"sheet.png\", 16)`",
                AssetKind::Tileset => "`tileset(\"background.png\")`",
                AssetKind::Tilemap => {
                    "`tilemap(\"background.png\")` or `tilemap(\"level.tmx\", \"layer\")`"
                }
                AssetKind::Song => "`song(\"music.uge\")`",
                AssetKind::Animation => "`animation(\"hero.json\", \"walk\")`",
            };
            return Err(Some(format!(
                "`{name}` takes a file path string, as in {usage}"
            )));
        };
        let is_tmx = path.to_ascii_lowercase().ends_with(".tmx");
        let max_args = match kind {
            AssetKind::Tiles => 2,
            AssetKind::Tileset => 1,
            AssetKind::Song => 1,
            AssetKind::Animation => 2,
            AssetKind::Tilemap if is_tmx => 2,
            AssetKind::Tilemap => 1,
        };
        if args.len() > max_args {
            let msg = format!("too many arguments to `{name}`");
            self.error(msg, args[max_args].span.clone());
            return Err(None);
        }
        let is_png = path.to_ascii_lowercase().ends_with(".png");
        if kind == AssetKind::Tilemap && !is_tmx && !is_png {
            return Err(Some(format!(
                "`tilemap` reads `.png` images and Tiled `.tmx` maps, not `{path}`"
            )));
        }
        let data = match self.files[self.file].assets.get(path) {
            Some(Ok(d)) => d,
            Some(Err(e)) => return Err(Some(format!("cannot read `{path}`: {e}"))),
            None => return Err(Some(format!("cannot read `{path}`"))),
        };
        let fail = |e: String| Some(format!("`{path}`: {e}"));
        let tiles = |t: Vec<crate::asset::Tile>| {
            let n = t.len() as u16;
            let value = t
                .iter()
                .map(|tile| Const::List(tile.iter().map(|&b| Const::Int(i64::from(b))).collect()))
                .collect();
            let ty = Ty::Array(Box::new(Ty::Array(Box::new(Ty::U8), 16)), n);
            (ty, Const::List(value))
        };
        let map = |m: Vec<Vec<u8>>| {
            let (h, w) = (m.len() as u16, m[0].len() as u16);
            let value = m
                .iter()
                .map(|row| Const::List(row.iter().map(|&b| Const::Int(i64::from(b))).collect()))
                .collect();
            let ty = Ty::Array(Box::new(Ty::Array(Box::new(Ty::U8), w)), h);
            (ty, Const::List(value))
        };
        match kind {
            AssetKind::Tiles => {
                let height = match args.get(1) {
                    None => 8,
                    Some(h) => match vals[1].int() {
                        Some(n @ (8 | 16)) => n as usize,
                        _ => {
                            let msg = "the tile height must be 8 or 16";
                            self.error(msg, h.span.clone());
                            return Err(None);
                        }
                    },
                };
                crate::asset::tiles(data, height).map(tiles).map_err(fail)
            }
            AssetKind::Tileset => crate::asset::tile_image(data)
                .map(|(set, _)| tiles(set))
                .map_err(fail),
            AssetKind::Tilemap if is_tmx => {
                let layer = match args.get(1).map(|a| &a.kind) {
                    None => None,
                    Some(ExprKind::Str(l)) => Some(l.as_str()),
                    Some(_) => {
                        let msg = "the layer must be a string naming a tile layer";
                        self.error(msg, args[1].span.clone());
                        return Err(None);
                    }
                };
                crate::asset::tmx(data, layer).map(map).map_err(fail)
            }
            AssetKind::Tilemap => crate::asset::tile_image(data)
                .map(|(_, m)| map(m))
                .map_err(fail),
            AssetKind::Animation => {
                let tag = match args.get(1).map(|a| &a.kind) {
                    Some(ExprKind::Str(t)) => t.as_str(),
                    _ => {
                        let span = args.get(1).map_or(args[0].span.clone(), |a| a.span.clone());
                        let msg = "`animation` takes the tag to read, as in `animation(\"hero.json\", \"walk\")`";
                        self.error(msg, span);
                        return Err(None);
                    }
                };
                crate::asset::animation(data, tag)
                    .map(|steps| {
                        let n = steps.len() as u16;
                        let value = steps
                            .iter()
                            .map(|s| {
                                Const::List(s.iter().map(|&b| Const::Int(i64::from(b))).collect())
                            })
                            .collect();
                        let ty = Ty::Array(Box::new(Ty::Array(Box::new(Ty::U8), 2)), n);
                        (ty, Const::List(value))
                    })
                    .map_err(fail)
            }
            AssetKind::Song => crate::song::read(data)
                .and_then(|s| crate::song::pack(&s))
                .map(|bytes| {
                    let ty = Ty::Array(Box::new(Ty::U8), bytes.len() as u16);
                    let value = bytes.iter().map(|&b| Const::Int(i64::from(b))).collect();
                    (ty, Const::List(value))
                })
                .map_err(fail),
        }
    }

    fn builtin_call(&mut self, b: Builtin, args: &[Expr], span: Span) -> Val {
        if b == Builtin::OamDma {
            self.oam_dma_source(args, &span);
        } else if b == Builtin::Save && self.sram_globals.iter().all(Option::is_none) {
            self.error_help(
                "`save` writes the `sram` globals, but there are none",
                span.clone(),
                "mark the globals to keep with `sram`, as in `sram u16 best;`",
            );
        }
        if b != Builtin::OamDma && !args.is_empty() {
            let msg = format!("`{}` takes no arguments", b.name());
            self.error(msg, span.clone());
            for arg in args {
                self.check_expr(arg, None);
            }
        }
        if self.in_body {
            self.builtin_calls[self.current_fn].push((b, span.clone()));
        }
        let mut v = Val::temp(Ty::Void, None, span);
        v.res = Some(Res::Builtin(b));
        v
    }

    /// Checks `oam_dma`'s argument: the address of a whole global in work RAM of at least the
    /// 160 bytes OAM holds.
    fn oam_dma_source(&mut self, args: &[Expr], span: &Span) {
        let usage = "`oam_dma` takes the address of a global, as in `oam_dma(&shadow)`";
        let [arg] = args else {
            self.error(usage, span.clone());
            for arg in args {
                self.check_expr(arg, None);
            }
            return;
        };
        let v = self.check_expr(arg, None);
        if v.ty == Ty::Error {
            return;
        }
        let Some(Const::Addr { global, offset: 0 }) = v.value else {
            self.error(usage, arg.span.clone());
            return;
        };
        let g = self.global(global);
        let name = self.global_decls[global].name.name.clone();
        if g.addr.is_some() {
            let msg = format!("`{name}` is hardware memory; `oam_dma` copies from work RAM");
            self.error(msg, arg.span.clone());
            return;
        }
        if self.fast_globals[global].is_some() {
            let msg = format!("`{name}` is `fast_ram`; `oam_dma` copies from work RAM");
            self.error(msg, arg.span.clone());
            return;
        }
        if self.sram_globals[global].is_some() {
            let msg = format!("`{name}` is `sram`, so `oam_dma` cannot copy from it");
            let help = "the `sram` globals sit together, and an `oam_dma` source needs an \
                        address that is a multiple of 256";
            self.error_help(msg, arg.span.clone(), help);
            return;
        }
        let size = self.size_of(&g.ty, &mut Vec::new());
        if size < 160 {
            let msg = format!("`{name}` is {size} bytes; `oam_dma` copies 160");
            self.error(msg, arg.span.clone());
            return;
        }
        self.dma_sources.insert(global);
    }

    fn index(&mut self, base: &Expr, index: &Expr, span: Span) -> Val {
        let b = self.check_expr(base, None);
        let i = self.check_expr(index, None);
        let (el, len, place, io) = match &b.ty {
            Ty::Array(el, n) => ((**el).clone(), Some(*n), b.place, b.io),
            Ty::Ptr(inner, io) => match &**inner {
                Ty::Array(el, n) => ((**el).clone(), Some(*n), Place::Mut, *io),
                _ => return self.cannot_index(&b.ty, span),
            },
            Ty::Slice(el, io, ro) => {
                let place = if *ro { Place::Const } else { Place::Mut };
                ((**el).clone(), None, place, *io)
            }
            Ty::Error => return Val::error(span),
            t => return self.cannot_index(&t.clone(), span),
        };
        if i.ty == Ty::Error {
            return Val::error(span);
        }
        if !i.ty.int_or_lit() {
            let msg = format!(
                "array index must be an integer, found {}",
                self.describe(&i.ty)
            );
            self.error(msg, index.span.clone());
            return Val::error(span);
        }
        let k = i.int();
        // A slice's length is only known at run time; its bounds check traps there.
        if let Some(k) = k
            && (k < 0 || len.is_some_and(|n| k >= i64::from(n)))
        {
            let msg = format!("index {k} is out of bounds for `{}`", self.show(&b.ty));
            self.error(msg, index.span.clone());
            return Val::error(span);
        }
        let value = match (&b.value, k) {
            (Some(Const::List(items)), Some(k)) => items.get(k as usize).cloned(),
            _ => None,
        };
        let mut v = Val::at(el, value, place, span);
        v.io = io;
        v
    }

    fn cannot_index(&mut self, ty: &Ty, span: Span) -> Val {
        let msg = format!("cannot index into {}", self.describe(ty));
        self.error(msg, span.clone());
        Val::error(span)
    }

    /// A field of a `bits` value, checked against how it is used.
    fn bit_field(
        &mut self,
        id: usize,
        place: Place,
        base: &Val,
        field: &Ident,
        use_: Use,
        span: Span,
    ) -> Val {
        let info = self.bits_layout(id);
        let found = info
            .fields
            .iter()
            .position(|f| f.name == field.name && f.name != "_");
        let Some(i) = found else {
            let msg = format!("`{}` has no field `{}`", info.name, field.name);
            self.error(msg, field.span.clone());
            return Val::error(span);
        };
        self.note(field.span.clone(), Sym::BitField(id, i));
        let f = &info.fields[i];
        let reads = use_ != Use::Write;
        let writes = use_ != Use::Read;
        if reads && f.access == FieldAccess::WriteOnly {
            let msg = format!("`{}` is write-only", f.name);
            self.error(msg, field.span.clone());
        }
        if writes && f.access == FieldAccess::ReadOnly {
            let msg = format!("`{}` is read-only", f.name);
            self.error(msg, field.span.clone());
        } else if writes
            && let Some(w) = info
                .fields
                .iter()
                .find(|f| f.access == FieldAccess::WriteOnly)
        {
            let msg = format!(
                "cannot assign one field of `{}`: setting it reads the others back, and `{}` is write-only",
                info.name, w.name
            );
            let help = "assign the whole value, e.g. `x = { .field = value };`";
            self.error_help(msg, span.clone(), help);
        }
        let value = base.int().map(|v| {
            let n = (v >> f.pos) & ((1 << f.len) - 1);
            Const::Int(n)
        });
        let mut v = Val::at(f.ty.clone(), value, place, span);
        v.bits_field = Some((id, i));
        v
    }

    fn field(&mut self, base: &Expr, field: &Ident, span: Span, use_: Use) -> Val {
        if let ExprKind::Name(name) = &base.kind
            && self.lookup_local(name).is_none()
            && let Some(Def::Enum(id)) = self.peek_item(name)
        {
            self.note(base.span.clone(), Sym::Enum(id));
            let decl = self.enum_decls[id];
            let values = match self.enum_partial.get(&id) {
                Some(partial) => partial.clone(),
                None => self.enum_values(id),
            };
            let found = decl.variants.iter().position(|v| v.name.name == field.name);
            if let Some(i) = found {
                self.note(field.span.clone(), Sym::Variant(id, i));
            }
            return match found {
                Some(i) if i < values.len() => {
                    Val::temp(Ty::Enum(id), Some(Const::Int(values[i])), span)
                }
                Some(_) => {
                    let msg = format!(
                        "`{name}.{}` is used before its value is defined",
                        field.name
                    );
                    let help = "an enum value can only refer to the variants above it";
                    self.error_help(msg, span.clone(), help);
                    Val::error(span)
                }
                None => {
                    let msg = format!("`{name}` has no variant `{}`", field.name);
                    self.error(msg, field.span.clone());
                    Val::error(span)
                }
            };
        }
        let b = self.check_expr(base, None);
        if field.name == "len" {
            let n = match &b.ty {
                Ty::Array(_, n) => Some(Some(*n)),
                Ty::Ptr(inner, _) => match &**inner {
                    Ty::Array(_, n) => Some(Some(*n)),
                    _ => None,
                },
                Ty::Slice(..) => Some(None),
                _ => None,
            };
            if let Some(n) = n {
                if use_ != Use::Read {
                    self.error("`.len` cannot be assigned", span.clone());
                    return Val::error(span);
                }
                let value = n.map(|n| Const::Int(i64::from(n)));
                return Val::temp(Ty::U16, value, span);
            }
        }
        let bits = match &b.ty {
            Ty::Bits(id) => Some((*id, b.place, b.io)),
            Ty::Ptr(inner, io) => match **inner {
                Ty::Bits(id) => Some((id, Place::Mut, *io)),
                _ => None,
            },
            _ => None,
        };
        if let Some((id, place, io)) = bits {
            let mut v = self.bit_field(id, place, &b, field, use_, span);
            v.io = io;
            return v;
        }
        let (id, place, io) = match &b.ty {
            Ty::Struct(id) => (*id, b.place, b.io),
            Ty::Ptr(inner, io) if matches!(**inner, Ty::Struct(_)) => {
                let Ty::Struct(id) = **inner else {
                    unreachable!()
                };
                (id, Place::Mut, *io)
            }
            Ty::Error => return Val::error(span),
            t => {
                let msg = format!("{} has no fields", self.describe(t));
                self.error(msg, field.span.clone());
                return Val::error(span);
            }
        };
        let fields = self.struct_fields(id);
        let Some(i) = fields.iter().position(|(n, _)| *n == field.name) else {
            let msg = format!(
                "`{}` has no field `{}`",
                self.struct_decls[id].name.name, field.name
            );
            self.error(msg, field.span.clone());
            return Val::error(span);
        };
        self.note(field.span.clone(), Sym::Field(id, i));
        let value = match &b.value {
            Some(Const::List(items)) => items.get(i).cloned(),
            _ => None,
        };
        let mut v = Val::at(fields[i].1.clone(), value, place, span);
        v.io = io;
        v
    }

    fn cast(&mut self, ty: &Type, x: &Expr, span: Span) -> Val {
        let to = self.resolve_ty(ty);
        let v = self.check_expr(x, None);
        if to == Ty::Error || v.ty == Ty::Error {
            return Val::error(span);
        }
        let scalar =
            v.ty.is_numeric() || matches!(v.ty, Ty::Bool | Ty::Enum(_) | Ty::Bits(_) | Ty::IntLit);
        if !scalar {
            let msg = format!(
                "cannot cast {} to `{}`",
                self.describe(&v.ty),
                self.show(&to)
            );
            self.error(msg, span.clone());
            return Val::error(span);
        }
        let value = v.int().map(|n| {
            let (from_frac, to_frac) = match (&v.ty, &to) {
                (Ty::Fix(_, a), Ty::Fix(_, b)) => (*a, *b),
                (Ty::Fix(_, a), Ty::Bool) => (*a, *a),
                (Ty::Fix(_, a), _) => (*a, 0),
                (_, Ty::Fix(_, b)) => (0, *b),
                _ => (0, 0),
            };
            let n = if to_frac >= from_frac {
                n.wrapping_shl(u32::from(to_frac - from_frac))
            } else {
                n >> (from_frac - to_frac)
            };
            Const::Int(to.wrap(n))
        });
        Val::temp(to, value, span)
    }

    fn init_list(&mut self, items: &[Expr], expected: Option<&Ty>, span: Span) -> Val {
        if let Some(Ty::Bits(id)) = expected {
            return self.bits_init(*id, items, span);
        }
        if let (true, Some(ty @ (Ty::Array(..) | Ty::Struct(_)))) = (items.is_empty(), expected) {
            return match self.zero(ty) {
                Some(value) => Val::temp(ty.clone(), Some(value), span),
                None => {
                    let msg = format!(
                        "`{{}}` cannot zero-fill `{}`: it contains a pointer or an enum without a 0 variant",
                        self.show(ty)
                    );
                    self.error(msg, span.clone());
                    Val::error(span)
                }
            };
        }
        let tys: Vec<Ty> = match expected {
            Some(Ty::Array(el, n)) => {
                if items.len() != usize::from(*n) {
                    let msg = format!("expected {n} elements, found {}", items.len());
                    self.error(msg, span.clone());
                }
                vec![(**el).clone(); items.len()]
            }
            Some(Ty::Struct(id)) => {
                let fields = self.struct_fields(*id);
                if items.len() != fields.len() {
                    let msg = format!(
                        "`{}` has {} fields, but {} values were given",
                        self.struct_decls[*id].name.name,
                        fields.len(),
                        items.len()
                    );
                    self.error(msg, span.clone());
                }
                fields.into_iter().map(|(_, ty)| ty).collect()
            }
            Some(Ty::Error) => Vec::new(),
            _ => {
                self.error(
                    "an initializer list needs an array or struct type here",
                    span.clone(),
                );
                Vec::new()
            }
        };
        let mut values = Vec::new();
        for (i, item) in items.iter().enumerate() {
            match tys.get(i) {
                Some(ty) => {
                    let v = self.check_expr(item, Some(ty));
                    values.push(self.coerce(&v, ty));
                }
                None => {
                    self.check_expr(item, None);
                }
            }
        }
        match expected {
            Some(Ty::Array(_, n)) if items.len() != usize::from(*n) => Val::error(span),
            Some(ty @ (Ty::Array(..) | Ty::Struct(_)))
                if values.len() == items.len() && tys.len() == items.len() =>
            {
                let value = values.into_iter().collect::<Option<Vec<_>>>();
                Val::temp(ty.clone(), value.map(Const::List), span)
            }
            _ => Val::error(span),
        }
    }
}

impl Checker<'_> {
    /// `{ .field = value, ... }` for a `bits` type. Fields left out are 0.
    fn bits_init(&mut self, id: usize, items: &[Expr], span: Span) -> Val {
        let info = self.bits_layout(id);
        let mut value = Some(0i64);
        let mut seen = Vec::new();
        for item in items {
            let ExprKind::Designated(name, e) = &item.kind else {
                self.error_help(
                    format!("`{}` fields must be named", info.name),
                    item.span.clone(),
                    "write `.field = value`",
                );
                self.check_expr(item, None);
                value = None;
                continue;
            };
            let found = info
                .fields
                .iter()
                .position(|f| f.name == name.name && f.name != "_");
            let Some(i) = found else {
                let msg = format!("`{}` has no field `{}`", info.name, name.name);
                self.error(msg, name.span.clone());
                self.check_expr(e, None);
                value = None;
                continue;
            };
            self.note(name.span.clone(), Sym::BitField(id, i));
            let f = &info.fields[i];
            if seen.contains(&i) {
                let msg = format!("field `{}` is given twice", f.name);
                self.error(msg, name.span.clone());
            }
            seen.push(i);
            if f.access == FieldAccess::ReadOnly {
                let msg = format!("`{}` is read-only", f.name);
                self.error(msg, name.span.clone());
            }
            let v = self.check_expr(e, Some(&f.ty));
            let c = self.coerce(&v, &f.ty);
            let mut t = Val::temp(f.ty.clone(), None, span.clone());
            t.bits_field = Some((id, i));
            self.check_field_fits(&t, c.as_ref(), &e.span);
            value = match (value, c.and_then(|c| c.int())) {
                (Some(acc), Some(n)) => Some(acc | ((n & ((1 << f.len) - 1)) << f.pos)),
                _ => None,
            };
        }
        Val::temp(Ty::Bits(id), value.map(Const::Int), span)
    }

    /// Size in bytes, saturating. A struct still being resolved counts as 0 bytes; it is either
    /// complete before anything needs its real size, or contains itself, which is reported elsewhere.
    fn size_of(&mut self, ty: &Ty, outer: &mut Vec<usize>) -> u32 {
        match ty {
            Ty::U8 | Ty::I8 | Ty::Bool | Ty::Enum(_) => 1,
            Ty::Bits(id) => self.bits_layout(*id).backing.bits() / 8,
            Ty::Fix(..) => ty.bits() / 8,
            Ty::U16 | Ty::I16 | Ty::Ptr(..) => 2,
            Ty::Slice(..) => 4,
            Ty::Array(el, n) => self.size_of(el, outer).saturating_mul(u32::from(*n)),
            Ty::Struct(id) if outer.contains(id) || matches!(self.structs[*id], Slot::Busy) => 0,
            Ty::Struct(id) => {
                outer.push(*id);
                let size = self.struct_fields(*id).iter().fold(0u32, |sum, (_, ty)| {
                    sum.saturating_add(self.size_of(ty, outer))
                });
                outer.pop();
                size
            }
            Ty::Void | Ty::IntLit | Ty::Error => 0,
        }
    }

    /// The local that `&e` points into, with the type of `e`, if `e` is the local itself or
    /// a field or element of it (not reached through a pointer).
    fn addr_root(&mut self, e: &Expr) -> Option<(usize, Ty)> {
        match &e.kind {
            ExprKind::Name(name) => {
                let i = self.lookup_local(name)?;
                Some((i, self.locals[i].ty.clone()))
            }
            ExprKind::Field(base, field) => {
                let (i, Ty::Struct(id)) = self.addr_root(base)? else {
                    return None;
                };
                let fields = self.struct_fields(id);
                let (_, ty) = fields.into_iter().find(|(n, _)| *n == field.name)?;
                Some((i, ty))
            }
            ExprKind::Index(base, _) => match self.addr_root(base)? {
                (i, Ty::Array(el, _)) => Some((i, *el)),
                _ => None,
            },
            _ => None,
        }
    }

    /// `&x` on a local that may be unassigned zeroes it at its declaration, so whatever reads
    /// through the pointer sees a defined value.
    fn zero_if_unassigned(&mut self, e: &Expr) {
        let Some((i, _)) = self.addr_root(e) else {
            return;
        };
        if self.flow.live && self.flow.assigned.get(i) == Some(&false) {
            let ty = self.locals[i].ty.clone();
            if self.zero(&ty).is_some() {
                self.locals[i].zeroed = true;
                self.mark_assigned(i);
            }
        }
    }

    /// The address of an already checked place as a global and byte offset, if it is constant.
    fn const_addr(&mut self, e: &Expr) -> Option<(usize, u32)> {
        let ty_of = |cx: &Self, e: &Expr| {
            cx.exprs[cx.file][e.id.0 as usize]
                .as_ref()
                .map(|i| i.ty.clone())
        };
        match &e.kind {
            ExprKind::Name(_) => match self.exprs[self.file][e.id.0 as usize].as_ref()?.res? {
                Res::Global(g) => Some((g, 0)),
                _ => None,
            },
            ExprKind::Field(base, field) => {
                let Some(Ty::Struct(id)) = ty_of(self, base) else {
                    return None;
                };
                let (g, mut offset) = self.const_addr(base)?;
                for (name, ty) in self.struct_fields(id) {
                    if name == field.name {
                        return Some((g, offset));
                    }
                    offset += self.size_of(&ty, &mut Vec::new());
                }
                None
            }
            ExprKind::Index(base, index) => {
                let Some(Ty::Array(el, _)) = ty_of(self, base) else {
                    return None;
                };
                let k = self.exprs[self.file][index.id.0 as usize]
                    .as_ref()?
                    .value
                    .as_ref()?
                    .int()?;
                let (g, offset) = self.const_addr(base)?;
                let k = u32::try_from(k).ok()?;
                Some((g, offset + k * self.size_of(&el, &mut Vec::new())))
            }
            _ => None,
        }
    }

    /// Rejects types too large for the Game Boy's 64 KiB address space.
    fn limit_size(&mut self, ty: Ty, span: &Span) -> Ty {
        let size = self.size_of(&ty, &mut Vec::new());
        if size <= 0xFFFF {
            return ty;
        }
        let msg = format!("`{}` is too large: {size} bytes", self.show(&ty));
        self.error_help(msg, span.clone(), "types must fit in 65535 bytes");
        Ty::Error
    }

    /// The all-zero value of `ty`, or `None` if it contains a pointer or an enum with no 0 variant.
    fn zero(&mut self, ty: &Ty) -> Option<Const> {
        self.zero_in(ty, &mut Vec::new())
    }

    /// `outer` holds the structs being zeroed, so a struct that contains itself (an error reported
    /// elsewhere) cannot recurse forever.
    fn zero_in(&mut self, ty: &Ty, outer: &mut Vec<usize>) -> Option<Const> {
        Some(match ty {
            Ty::Array(el, n) => Const::List(vec![self.zero_in(el, outer)?; usize::from(*n)]),
            Ty::Struct(id) if outer.contains(id) => Const::List(Vec::new()),
            Ty::Struct(id) => {
                outer.push(*id);
                let fields = self.struct_fields(*id);
                let zeros: Option<Vec<Const>> = fields
                    .iter()
                    .map(|(_, ty)| self.zero_in(ty, outer))
                    .collect();
                outer.pop();
                Const::List(zeros?)
            }
            Ty::Ptr(..) => return None,
            Ty::Enum(id) if !self.enum_values(*id).contains(&0) => return None,
            _ => Const::Int(0),
        })
    }
}

/// The pointee of `io T*`, `io T[N]*` and so on without its `io`, or `None` if it has none.
fn without_io(t: &Type) -> Option<Type> {
    match &t.kind {
        TypeKind::Io(inner) => Some((**inner).clone()),
        TypeKind::Array(el, len) => without_io(el).map(|el| Type {
            kind: TypeKind::Array(Box::new(el), len.clone()),
            span: t.span.clone(),
        }),
        _ => None,
    }
}

/// Arithmetic operands are checked against the expected result type; comparisons are not.
fn operand_expected(op: BinOp, expected: Option<&Ty>) -> Option<&Ty> {
    use BinOp::*;
    match op {
        Add | Sub | Mul | Div | Rem | BitAnd | BitOr | BitXor | Shl | Shr => expected,
        _ => None,
    }
}

fn op_str(op: BinOp) -> &'static str {
    use BinOp::*;
    match op {
        Add => "+",
        Sub => "-",
        Mul => "*",
        Div => "/",
        Rem => "%",
        BitAnd => "&",
        BitOr => "|",
        BitXor => "^",
        Shl => "<<",
        Shr => ">>",
        Eq => "==",
        Ne => "!=",
        Lt => "<",
        Gt => ">",
        Le => "<=",
        Ge => ">=",
        And => "&&",
        Or => "||",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::load::load_mem;

    fn errors(src: &str) -> Vec<String> {
        errors_in(&[("main.spk", src)])
            .into_iter()
            .map(|(_, msg)| msg)
            .collect()
    }

    /// Checks a program of in-memory files; the first is the root. Returns `(file, message)`.
    #[test]
    fn calls_outside_functions_are_errors() {
        fails(
            "u8 f() { return 1; } u8 g = f(); void main() {}",
            "global initializers must be constant",
        );
        fails(
            "u8 g = f(); u8 f() { return 1; } void main() {}",
            "global initializers must be constant",
        );
        fails(
            "u8 g[halt()]; void main() {}",
            "expected an integer, found `void`",
        );
        fails(
            "enum E { A = f() } u8 f() { return 1; } void main() {}",
            "expected a constant expression",
        );
    }

    #[test]
    fn index_records_names_and_declarations() {
        let lib = "public struct P { u8 x; u8 y; }\npublic u8 twice(u8 v) { return v * 2; }";
        let main = "import \"lib.spk\";
enum Dir { Up, Down }
bits B: u8 { bool on; u8 _ : 7; }
B flags;
P p = {1, 2};
void main() {
    u8 x = twice(p.x);
    Dir d = Dir.Down;
    flags = { .on = true };
    flags.on = x == 2;
    p.y = x;
}";
        let (files, diags) = load_mem(&[("main.spk", main), ("lib.spk", lib)]);
        assert!(diags.is_empty(), "{diags:?}");
        let (program, diags) = check(&files);
        assert!(diags.is_empty(), "{diags:?}");
        let index = &program.index;
        let named = |file: usize, sym: Sym| -> Vec<String> {
            index
                .refs
                .iter()
                .filter(|r| r.0 == file && r.2 == sym)
                .map(|r| files[file].src[r.1.clone()].to_string())
                .collect()
        };
        let lib_file = files
            .iter()
            .position(|f| f.path.ends_with("lib.spk"))
            .unwrap();
        let p = program.structs.iter().position(|s| s.name == "P").unwrap();
        assert_eq!(named(0, Sym::Field(p, 0)), ["x"]);
        assert_eq!(named(0, Sym::Field(p, 1)), ["y"]);
        assert_eq!(named(lib_file, Sym::Field(p, 0)), ["x"]);
        assert_eq!(named(0, Sym::Struct(p)), ["P"]);
        let twice = program.fns.iter().position(|f| f.name == "twice").unwrap();
        assert_eq!(named(0, Sym::Fn(twice)), ["twice"]);
        assert_eq!(index.defs[&Sym::Fn(twice)].0, lib_file);
        let main_fn = program.fns.iter().position(|f| f.name == "main").unwrap();
        assert_eq!(named(0, Sym::Local(main_fn, 0)), ["x", "x", "x"]);
        assert_eq!(named(0, Sym::Variant(0, 1)), ["Down", "Down"]);
        assert_eq!(named(0, Sym::Enum(0)), ["Dir", "Dir", "Dir"]);
        assert_eq!(named(0, Sym::BitField(0, 0)), ["on", "on", "on"]);
        assert_eq!(named(0, Sym::File(lib_file)), ["import \"lib.spk\";"]);
        for (_, _, sym) in &index.refs {
            assert!(index.defs.contains_key(sym), "{sym:?} has no declaration");
        }
    }

    fn errors_in(files: &[(&str, &str)]) -> Vec<(String, String)> {
        let (loaded, diags) = load_mem(files);
        assert!(diags.is_empty(), "load errors: {diags:#?}");
        check(&loaded)
            .1
            .into_iter()
            .map(|(f, d)| (loaded[f].path.display().to_string(), d.message))
            .collect()
    }

    fn ok(src: &str) {
        assert_eq!(errors(src), Vec::<String>::new());
    }

    fn fails(src: &str, expected: &str) {
        let errs = errors(src);
        assert!(
            errs.iter().any(|e| e == expected),
            "expected error {expected:?}, got {errs:?}"
        );
    }

    #[test]
    fn well_typed_program() {
        ok("struct Player { u8 x; u8 y; i8 vx; fix8_8 speed; }
            enum Dir { Up, Down, Left, Right }
            const u8 MAX = 4;
            const u8 TABLE[MAX] = {1, 2, 3, 4};
            u16 score = 0;
            Player players[MAX * 2];
            u16 add(u16 a, u8 b) { return a + b; }
            void step(Player* p, Dir d) {
                p.x += 1;
                p.speed = p.speed + 1;
                switch (d) {
                    case Dir.Up, Dir.Down: p.y--;
                    case Dir.Left: p.vx = -1;
                    case Dir.Right: break;
                }
            }
            void main() {
                u8 i = TABLE[2];
                for (u8 j = 0; j < MAX; j++) {
                    if (j == 2 && i != 0) { continue; }
                    score = add(score, j);
                }
                Player* p = &players[0];
                step(p, Dir.Left);
                i16 big = (i16)i * -300;
                u8 low = (u8)(score >> 8);
                bool flag = !(low > 3) || big < 0;
                while (flag) { flag = false; }
            }");
    }

    #[test]
    fn narrowing_needs_cast() {
        fails(
            "u16 a = 1; u8 b = a;",
            "global initializers must be constant",
        );
        fails("void f(u16 a) { u8 b = a; }", "expected `u8`, found `u16`");
        ok("void f(u16 a) { u8 b = (u8)a; }");
        fails("void f(u8 a) { a += 300; }", "300 does not fit in `u8`");
    }

    #[test]
    fn literals_must_fit() {
        fails("u8 x = 256;", "256 does not fit in `u8`");
        fails("i8 x = -129;", "-129 does not fit in `i8`");
        fails("fix8_8 x = 128;", "128 does not fit in `fix8_8`");
        ok("i8 x = -128; u16 y = 65535; fix8_8 z = -128;");
    }

    #[test]
    fn arithmetic_widens_to_context() {
        ok("void f(u8 a, i8 b) { u16 c = a + 1000; i16 d = a + b; i16 e = -a; }");
        fails("void f(u8 a) { u8 b = -a; }", "cannot apply `-` to `u8`");
        fails(
            "void f(u16 a, i16 b) { i16 c = a + b; }",
            "mismatched types `u16` and `i16`",
        );
    }

    #[test]
    fn constants_fold() {
        ok("const u8 N = 2 + 3; u8 a[N * 2]; u8 b[(u8)300]; const u8 M = ~0xF0; u8 c[M];");
        fails(
            "u8 a[0];",
            "array length must be between 1 and 65535, found 0",
        );
        fails("u8 a[1 / 0];", "division by zero");
        fails("u8 a[1 << 70];", "constant expression overflows");
        fails(
            "void f(u8 n) { u8 a[n]; }",
            "expected a constant expression",
        );
        fails(
            "const u8 A = B; const u8 B = A;",
            "`A` is defined in terms of itself",
        );
    }

    #[test]
    fn names_and_types_resolve() {
        fails("void f() { g(); }", "cannot find function `g`");
        fails("void f() { u8 x = y; }", "cannot find `y` in this scope");
        fails("Foo x;", "unknown type `Foo`");
        fails("fix4_2 x;", "`fix4_2` is not a valid fixed-point type");
        fails(
            "void x; ",
            "`void` is only allowed as a function return type",
        );
        fails("u8 a; u16 a;", "`a` is already defined");
        fails(
            "void f() { u8 a = 1; u8 a = 2; }",
            "`a` is already declared in this scope",
        );
        ok("void f() { u8 a = 1; { u8 a = 2; } }");
        fails(
            "struct A { B b; } struct B { A a; }",
            "struct `A` contains itself",
        );
        ok("struct Node { u8 v; Node* next; }");
    }

    #[test]
    fn statements_are_checked() {
        fails("void f() { break; }", "`break` outside of a loop or switch");
        fails(
            "void f(u8 x) { switch (x) { case 1: continue; } }",
            "`continue` outside of a loop",
        );
        fails(
            "void f(u8 x) { if (x) {} }",
            "condition must be `bool`, found `u8`",
        );
        fails(
            "const u8 C = 1; void f() { C = 2; }",
            "cannot assign to a constant",
        );
        fails("void f(u8 x) { x + 1; }", "this expression does nothing");
        fails("u8 f() { return; }", "missing return value");
        fails(
            "void f() { return 1; }",
            "a `void` function cannot return a value",
        );
        fails(
            "void f(u8 x) {} void g() { f(1, 2); }",
            "`f` takes 1 argument, but 2 were given",
        );
        fails(
            "void f() { u8 a[2] = {1, 2, 3}; }",
            "expected 2 elements, found 3",
        );
        fails(
            "void f() { u8 a[2] = {1, 2}; a[2] = 0; }",
            "index 2 is out of bounds for `u8[2]`",
        );
        fails(
            "void f(u8* p) { u8* q = p + 1; }",
            "pointer arithmetic is not allowed",
        );
        fails(
            "void f() { u8* p = &5; }",
            "cannot take the address of a temporary value",
        );
    }

    #[test]
    fn variables_are_assigned_before_use() {
        let used = "`x` is used before it is assigned";
        fails("u8 f() { u8 x; return x; }", used);
        fails("u8 f(bool c) { u8 x; if (c) { x = 1; } return x; }", used);
        fails(
            "u8 f(bool c) { u8 x; while (c) { x = 1; } return x; }",
            used,
        );
        fails("void f() { u8 x; x += 1; }", used);
        fails(
            "void f() { u8 a[2]; a[0] = 1; }",
            "`a` is used before it is assigned",
        );
        ok("u8 f(bool c) { u8 x; if (c) { x = 1; } else { x = 2; } return x; }");
        ok("u8 f(bool c) { u8 x; do { x = 1; } while (c); return x; }");
        ok("u8 f(bool c) { u8 x; while (true) { if (c) { x = 1; break; } } return x; }");
        ok("u8 f(bool c) { u8 x; if (c) { return 0; } else { x = 1; } return x; }");
        ok(
            "enum E { A, B } u8 f(E e) { u8 x; switch (e) { case E.A: x = 1; case E.B: x = 2; } return x; }",
        );
        fails(
            "u8 f(u8 n) { u8 x; switch (n) { case 0: x = 1; } return x; }",
            used,
        );
        fails(
            "u8 f(bool c) { u8 x; while (c) { if (c) { break; } x = 1; } return x; }",
            used,
        );
    }

    #[test]
    fn imports_bring_in_public_items() {
        let errs = errors_in(&[
            (
                "main.spk",
                "import \"player.spk\";
                 void main() { Player p = player_new(); p.x = MAX; Dir d = Dir.Up; }",
            ),
            (
                "player.spk",
                "import \"main.spk\";
                 public struct Player { u8 x; }
                 public enum Dir { Up }
                 public const u8 MAX = 7;
                 public Player player_new() { Player p = {}; return p; }
                 u8 hidden() { return 0; }",
            ),
        ]);
        assert!(errs.is_empty(), "{errs:?}");
    }

    #[test]
    fn private_and_ambiguous_imports_are_errors() {
        let errs = errors_in(&[
            (
                "main.spk",
                "import \"a.spk\"; import \"b.spk\";
                 void main() { u8 x = secret(); u8 y = both(); }",
            ),
            (
                "a.spk",
                "u8 secret() { return 1; } public u8 both() { return 1; }",
            ),
            ("b.spk", "public u8 both() { return 2; }"),
        ]);
        assert_eq!(
            errs,
            [
                ("main.spk".into(), "cannot find function `secret`".into()),
                (
                    "main.spk".into(),
                    "`both` is ambiguous: more than one imported file defines it".into()
                ),
            ]
        );
    }

    #[test]
    fn own_items_shadow_imports_and_errors_land_in_their_file() {
        let errs = errors_in(&[
            (
                "main.spk",
                "import \"lib.spk\"; u8 f() { return 1; } void main() { u8 x = f(); }",
            ),
            ("lib.spk", "public u8 f() { return 300; }"),
        ]);
        assert_eq!(
            errs,
            [("lib.spk".into(), "300 does not fit in `u8`".into())]
        );
    }

    #[test]
    fn program_records_types_conversions_and_names() {
        let (files, diags) = load_mem(&[(
            "main.spk",
            "struct P { u8 x; } P g; u16 f(u8 a) { u16 b = a + 1000; return b; } void h() { u16 r = f(2); }",
        )]);
        assert!(diags.is_empty());
        let (program, diags) = check(&files);
        assert!(diags.is_empty(), "{diags:?}");
        assert_eq!(
            program.globals[0].init,
            Some(Const::List(vec![Const::Int(0)]))
        );
        let f = &program.fns[0];
        let names: Vec<_> = f.locals.iter().map(|l| l.name.as_str()).collect();
        assert_eq!(names, ["a", "b"]);
        let exprs: Vec<&ExprInfo> = program.exprs[0].iter().flatten().collect();
        let widened_a = exprs.iter().find(|e| e.res == Some(Res::Local(0))).unwrap();
        assert_eq!(widened_a.ty, Ty::U8);
        assert_eq!(widened_a.converted, Some(Ty::U16));
        let lit = exprs
            .iter()
            .find(|e| e.value == Some(Const::Int(1000)))
            .unwrap();
        assert_eq!(
            (lit.ty.clone(), lit.converted.clone()),
            (Ty::IntLit, Some(Ty::U16))
        );
        let two = exprs
            .iter()
            .find(|e| e.value == Some(Const::Int(2)))
            .unwrap();
        assert_eq!(two.converted, Some(Ty::U8));
        assert!(
            exprs
                .iter()
                .any(|e| e.res == Some(Res::Fn(0)) && e.ty == Ty::U16)
        );
    }

    /// Every expression the IR will evaluate at run time must end up with a concrete type.
    fn assert_all_typed(src: &str) {
        let (files, _) = load_mem(&[("main.spk", src)]);
        let (program, diags) = check(&files);
        assert!(diags.is_empty(), "{diags:?}");
        for info in program.exprs[0].iter().flatten() {
            assert!(
                info.value.is_some() || info.converted.is_some() || info.ty != Ty::IntLit,
                "untyped run-time literal in {src}: {info:?}"
            );
        }
    }

    #[test]
    fn literals_get_a_type_when_their_value_is_not_constant() {
        assert_all_typed("u8 f(bool c, u8 n) { u8 x = c ? 1 : 2; u8 m = 1 << n; return x + m; }");
        assert_all_typed("u16 f(bool c) { return c ? 1 : 300; }");
        fails(
            "bool f(bool c, u8 x) { return (c ? 1 : 2) == x; }",
            "cannot infer the type of this expression",
        );
        fails(
            "bool f(u8 n, u8 x) { return (x & (1 << n)) != 0; }",
            "cannot infer the type of this expression",
        );
        ok("bool f(u8 n, u8 x) { return (x & ((u8)1 << n)) != 0; }");
        fails(
            "u8 f(bool c) { return c ? 1 : 300; }",
            "300 does not fit in `u8`",
        );
    }

    #[test]
    fn widened_operands_are_recorded() {
        let (files, _) = load_mem(&[("main.spk", "i16 f(u8 a) { return -a; }")]);
        let (program, diags) = check(&files);
        assert!(diags.is_empty(), "{diags:?}");
        let a = program.exprs[0]
            .iter()
            .flatten()
            .find(|e| e.res == Some(Res::Local(0)))
            .unwrap();
        assert_eq!(a.converted, Some(Ty::I16));
    }

    /// Folds `(T)a op (T)b` and compares with Rust's two's complement arithmetic.
    #[test]
    fn constant_folding_matches_wrapping_arithmetic() {
        type Wrap = fn(i64) -> i64;
        let types: [(&str, Ty, Wrap); 4] = [
            ("u8", Ty::U8, |v| v as u8 as i64),
            ("i8", Ty::I8, |v| v as i8 as i64),
            ("u16", Ty::U16, |v| v as u16 as i64),
            ("i16", Ty::I16, |v| v as i16 as i64),
        ];
        let ops = [
            "+", "-", "*", "/", "%", "&", "|", "^", "<<", ">>", "==", "<", ">=",
        ];
        let mut seed = 0x2545_F491_4F6C_DD1Du64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % 140_000) as i64 - 70_000
        };
        let mut src = String::new();
        let mut want = Vec::new();
        for i in 0..3000 {
            let (name, ty, wrap) = &types[i % 4];
            let op = ops[(i / 4) % ops.len()];
            let (a, mut b) = (wrap(next()), wrap(next()));
            let bits = ty.bits() as i64;
            if op == "<<" || op == ">>" {
                b = b.rem_euclid(bits + 4);
            }
            if (op == "/" || op == "%") && b == 0 {
                b = 1;
            }
            let expected = match op {
                "+" => wrap(a + b),
                "-" => wrap(a - b),
                "*" => wrap(a * b),
                "/" => wrap(a / b),
                "%" => wrap(a % b),
                "&" => a & b,
                "|" => a | b,
                "^" => a ^ b,
                "<<" if b >= bits => 0,
                "<<" => wrap(a << b),
                ">>" => a >> b.min(63),
                "==" => i64::from(a == b),
                "<" => i64::from(a < b),
                _ => i64::from(a >= b),
            };
            let result_ty = if matches!(op, "==" | "<" | ">=") {
                "bool"
            } else {
                name
            };
            src += &format!("const {result_ty} C{i} = ({name})({a}) {op} ({name})({b});\n");
            want.push(expected);
        }
        let (files, diags) = load_mem(&[("main.spk", &src)]);
        assert!(diags.is_empty(), "{diags:?}");
        let (program, diags) = check(&files);
        assert!(diags.is_empty(), "{:?}", &diags[..diags.len().min(3)]);
        assert_eq!(program.globals.len(), want.len());
        for (i, g) in program.globals.iter().enumerate() {
            assert_eq!(
                g.init,
                Some(Const::Int(want[i])),
                "{}",
                src.lines().nth(i).unwrap()
            );
        }
    }

    /// Checks in-memory files, sources and assets; the first is the root.
    fn check_bytes(files: &[(&str, &[u8])]) -> (Program, Vec<String>) {
        let (loaded, diags) = crate::load::load_mem_bytes(files);
        assert!(diags.is_empty(), "load errors: {diags:#?}");
        let (p, d) = check(&loaded);
        (p, d.into_iter().map(|(_, d)| d.message).collect())
    }

    fn bytes_of(c: &Const) -> Vec<u8> {
        match c {
            Const::Int(v) => vec![*v as u8],
            Const::List(items) => items.iter().flat_map(bytes_of).collect(),
            Const::Addr { .. } => panic!("an address"),
        }
    }

    #[test]
    fn assets() {
        use crate::asset::tests::{blocks, solid};
        // Two tiles across, two down: black, white / white, black.
        let png = blocks(2, 2, |x, y| if x == y { '3' } else { '.' });
        let tmx = "<map orientation=\"orthogonal\" tilewidth=\"8\" tileheight=\"8\">\
            <tileset firstgid=\"1\"/><layer name=\"a\" width=\"3\" height=\"1\">\
            <data encoding=\"csv\">1,2,3</data></layer></map>";
        let src = "import \"gfx/g.spk\";
            const u8 SHEET[][16] = tiles(\"art.png\");
            const u8 TALL[4][16] = tiles(\"art.png\", 16);
            const u8 SET[][16] = tileset(\"art.png\");
            const u8 MAP[][2] = tilemap(\"art.png\");
            const u8 LEVEL[][3] = tilemap(\"level.tmx\", \"a\");
            const u8 WALK[][2] = animation(\"hero.json\", \"walk\");
            u8 f() { u8 t[][16] = tiles(\"art.png\"); return t[3][0] + SHEET[0][0] + G[0][0]; }";
        let (p, errs) = check_bytes(&[
            ("main.spk", src.as_bytes()),
            ("art.png", &png),
            ("level.tmx", tmx.as_bytes()),
            ("gfx/g.spk", b"public const u8 G[][16] = tiles(\"g.png\");"),
            ("gfx/g.png", &blocks(1, 1, |_, _| '1')),
            (
                "hero.json",
                br#"{"frames": [{"duration": 50}, {"duration": 100}], "meta": {"frameTags": [{"name": "walk", "from": 0, "to": 1}]}}"#,
            ),
        ]);
        assert_eq!(errs, Vec::<String>::new());
        let value = |name: &str| {
            let g = p.globals.iter().find(|g| g.name == name).unwrap();
            bytes_of(g.init.as_ref().unwrap())
        };
        let cat = |ts: &[Tile]| ts.iter().flatten().copied().collect::<Vec<u8>>();
        use crate::asset::Tile;
        assert_eq!(
            value("SHEET"),
            cat(&[solid(3), solid(0), solid(0), solid(3)])
        );
        assert_eq!(
            value("TALL"),
            cat(&[solid(3), solid(0), solid(0), solid(3)])
        );
        assert_eq!(value("SET"), cat(&[solid(3), solid(0)]));
        assert_eq!(value("MAP"), [0, 1, 1, 0]);
        assert_eq!(value("LEVEL"), [0, 1, 2]);
        assert_eq!(value("WALK"), [0, 3, 1, 6]);
        assert_eq!(value("G"), cat(&[solid(1)]));

        let fails_with = |src: &str, want: &str| {
            let (_, errs) = check_bytes(&[
                ("main.spk", src.as_bytes()),
                ("art.png", &png),
                ("bad.png", b"GIF89a"),
            ]);
            assert!(
                errs.iter().any(|e| e == want),
                "expected {want:?}, got {errs:?}"
            );
        };
        fails_with(
            "const u8 A[][16] = tiles(\"nope.png\");",
            "cannot read `nope.png`: not found",
        );
        fails_with(
            "const u8 A[][16] = tiles(\"bad.png\");",
            "`bad.png`: not a PNG file",
        );
        fails_with(
            "const u8 A[][16] = tiles(1);",
            "`tiles` takes a file path string, as in `tiles(\"sheet.png\")` or `tiles(\"sheet.png\", 16)`",
        );
        fails_with(
            "const u8 A[][16] = tiles(\"art.png\", 12);",
            "the tile height must be 8 or 16",
        );
        fails_with(
            "const u8 A[][16] = tileset(\"art.png\", 8);",
            "too many arguments to `tileset`",
        );
        fails_with(
            "const u8 A[][2] = tilemap(\"art.png\", \"x\");",
            "too many arguments to `tilemap`",
        );
        fails_with(
            "const u8 A[][2] = tilemap(\"art.bmp\");",
            "`tilemap` reads `.png` images and Tiled `.tmx` maps, not `art.bmp`",
        );
        fails_with(
            "const u8 A[3][16] = tiles(\"art.png\");",
            "expected `u8[3][16]`, found `u8[4][16]`",
        );
        // A program's own function hides the asset one.
        let (_, errs) = check_bytes(&[(
            "main.spk",
            b"u8 tiles(u8 x) { return x; } u8 f() { return tiles(3); }",
        )]);
        assert_eq!(errs, Vec::<String>::new());
    }

    #[test]
    fn slices() {
        ok("u16 sum(const u8 v[]) {
                u16 s = 0;
                for (u16 i = 0; i < v.len; i++) { s += v[i]; }
                return s;
            }
            void fill(u8 d[], u8 x) { for (u16 i = 0; i < d.len; i++) { d[i] = x; } }
            void rows(u8 t[][2]) { t[0][1] = 3; fill(t[1], 4); }
            u16 pass(const u8 v[]) { return sum(v); }
            void hw(io u8 m[]) { m[0] = 1; }
            u8 g[4];
            const u8 C[2] = {1, 2};
            u8 M[4] at(0x9800);
            u16 main() {
                u8 a[3] = {1, 2, 3};
                fill(a, 2);
                fill(g, 1);
                u8 m[2][2] = {};
                rows(m);
                hw(M);
                hw(g);
                return sum(a) + sum(C) + sum(\"hi\") + pass(g) + a.len + C.len;
            }");
        let cases = [
            (
                "void f(u8 v[]) {} void g() { f(C); } const u8 C[2] = {1, 2};",
                "a non-`const` slice needs an array it can change",
            ),
            (
                "void f(u8 v[]) {} void g() { f(\"ab\"); }",
                "a non-`const` slice needs an array it can change",
            ),
            (
                "void f(u8 v[]) {} void g(const u8 w[]) { f(w); }",
                "a non-`const` slice needs an array it can change",
            ),
            (
                "void f(const u8 v[]) { v[0] = 1; }",
                "cannot assign to a constant",
            ),
            ("void f(u8 v[]) { v.len = 2; }", "`.len` cannot be assigned"),
            (
                "void f(u8 v[], u8 w[]) { v = w; }",
                "a slice parameter cannot be assigned",
            ),
            (
                "void f(u8 v[]) { u8[]* p = &v; }",
                "this array needs a length",
            ),
            (
                "u8* f(u8 v[]) { return &v; }",
                "cannot take the address of a slice",
            ),
            (
                "void f(const u8 x) {}",
                "only slice parameters can be `const`",
            ),
            (
                "u8 M[4] at(0x9800); void f(u8 v[]) {} void g() { f(M); }",
                "this is hardware memory",
            ),
            (
                "void f(io u8 v[]) {} void g(io u8 w[]) { f(w); } void h(u8 v[]) { g(v); }",
                "",
            ),
            (
                "void f(u8 v[]) {} void g() { i8 a[2] = {1, 2}; f(a); }",
                "expected `u8[]`, found `i8[2]`",
            ),
            (
                "void f(u8 t[][2]) {} void g() { u8 a[3] = {}; f(a); }",
                "expected `u8[][2]`, found `u8[3]`",
            ),
            (
                "void f(const io u8 t[]) {} void g() { u8 a = 1; f(a); }",
                "expected `const io u8[]`, found `u8`",
            ),
            (
                "void f(u8 v[]) { v[-1] = 0; }",
                "index -1 is out of bounds for `u8[]`",
            ),
            (
                "u8 f(u8 v[], u8 w[]) { if (v == w) { return 1; } return 0; }",
                "cannot compare `u8[]` with `==`",
            ),
        ];
        for (src, want) in cases {
            if want.is_empty() {
                ok(src);
            } else {
                fails(src, want);
            }
        }
    }

    #[test]
    fn inferred_array_lengths() {
        ok("const u8 T[] = {1, 2, 3};
            u8 grid[][2] = {{1, 2}, {3, 4}};
            u8 f() { u8 a[] = {4, 5}; return a[1] + T[2] + grid[1][0]; }");
        assert_eq!(
            global_init("const u8 T[] = {7, 8};", "T"),
            Some(Const::List(vec![Const::Int(7), Const::Int(8)]))
        );
        fails(
            "const u8 T[] = {1, 2}; u8 f() { return T[2]; }",
            "index 2 is out of bounds for `u8[2]`",
        );
        ok("const u8 MSG[] = \"HI\"; u8 f() { return MSG[1]; }");
        assert_eq!(
            errors("const u8 MSG[] = \"\";"),
            ["string literal must be 1 to 65535 bytes long"]
        );
        fails("u8 a[];", "`a` needs an initializer to give its length");
        fails(
            "u8 a[] = {};",
            "an empty initializer list cannot give an array length",
        );
        fails(
            "const u8 B[2] = {1, 2}; const u8 a[] = B;",
            "only an initializer list, a string, or an asset can give an array its length",
        );
        fails("u8 a[2][] = {{1}, {2}};", "this array needs a length");
        fails("struct S { u8 a[]; }", "this array needs a length");
        fails("void f() { u8[]* p; }", "this array needs a length");
    }

    #[test]
    fn interrupt_handlers() {
        ok("u8 ticks;
            void tick() { ticks++; }
            interrupt(vblank) void on_vblank() { tick(); halt(); }
            interrupt(timer) void on_timer() { tick(); }
            void main() { enable_interrupts(); halt(); disable_interrupts(); }");
        // A program's own function hides a built-in one.
        ok("u8 halt() { return 1; } u8 main() { return halt(); }");
        fails(
            "interrupt(hblank) void f() {}",
            "unknown interrupt `hblank`",
        );
        fails(
            "interrupt(vblank) void f() {} interrupt(vblank) void g() {}",
            "`vblank` already has a handler, `f`",
        );
        fails(
            "interrupt(stat) void f(u8 a) {}",
            "an interrupt handler cannot take parameters",
        );
        fails(
            "interrupt(stat) u8 f() { return 1; }",
            "an interrupt handler must return `void`",
        );
        fails(
            "interrupt(stat) void main() {}",
            "`main` cannot be an interrupt handler",
        );
        fails(
            "interrupt(stat) void f() {} void main() { f(); }",
            "`f` is an interrupt handler and cannot be called",
        );
        fails(
            "void g() {} void h() { g(); }
             interrupt(serial) void f() { h(); } void main() { g(); }",
            "`g` runs both in interrupt handler `f` and outside it",
        );
        fails(
            "interrupt(serial) void f() {} void main() { main2(); } void main2() {}
             interrupt(joypad) void j() { main(); }",
            "`main` runs both in interrupt handler `j` and outside it",
        );
        fails(
            "void on() { enable_interrupts(); }
             interrupt(timer) void f() { on(); } void main() {}",
            "`enable_interrupts` cannot run in interrupt handler `f`",
        );
        fails(
            "interrupt(timer) void f() { disable_interrupts(); } void main() {}",
            "`disable_interrupts` cannot run in interrupt handler `f`",
        );
        fails("void main() { halt(1); }", "`halt` takes no arguments");
        ok(
            "struct Obj { u8 y; u8 x; u8 t; u8 f; } Obj s[40]; u8 big[200];
            interrupt(vblank) void v() { oam_dma(&s); } void main() { oam_dma(&big); }",
        );
        let dma = "`oam_dma` takes the address of a global, as in `oam_dma(&shadow)`";
        fails("u8 b[160]; void main() { oam_dma(); }", dma);
        fails("u8 b[160]; void main() { oam_dma(b); }", dma);
        fails("u8 b[161]; void main() { oam_dma(&b[1]); }", dma);
        fails("void main() { u8 b[160] = {}; oam_dma(&b); }", dma);
        fails(
            "u8 b[159]; void main() { oam_dma(&b); }",
            "`b` is 159 bytes; `oam_dma` copies 160",
        );
        fails(
            "u8 V[160] at(0x8000); void main() { oam_dma(&V); }",
            "`V` is hardware memory; `oam_dma` copies from work RAM",
        );
        fails(
            "void main() { u8 x = halt(); }",
            "expected `u8`, found `void`",
        );
        // Two handlers can share a function: handlers never interrupt each other.
        let errs = errors(
            "void on() { enable_interrupts(); }
             interrupt(timer) void f() { on(); } interrupt(stat) void g() { on(); } void main() {}",
        );
        assert_eq!(errs.len(), 1, "{errs:?}");
    }

    #[test]
    fn saves_and_banks_are_checked() {
        ok(
            "sram u16 best = 3; sram u8 a[4]; bits B: u8 { bool x; u8 y: 7; } sram B b;
            bank(2) const u8 T[2] = {1, 2}; bank(0) u8 f() { return T[1]; }
            void main() { best = f(); save(); }",
        );
        fails("sram bool won; void main() {}", "`bool` cannot be `sram`");
        fails(
            "enum E { A, B } sram E e; void main() {}",
            "`E` cannot be `sram`",
        );
        fails(
            "sram u8* p = &x; u8 x; void main() {}",
            "`u8*` cannot be `sram`",
        );
        fails(
            "sram const u8 x = 1; void main() {}",
            "a `const` global lives in ROM, so it cannot be `sram`",
        );
        fails(
            "sram u8 x at(0xA000); void main() {}",
            "a global placed with `at` cannot also be `sram`",
        );
        fails(
            "fast_ram sram u8 x; void main() {}",
            "`sram` conflicts with `fast_ram`",
        );
        fails("sram void main() {}", "only global variables can be `sram`");
        fails(
            "sram u8 x[4000]; sram u8 y[100]; void main() {}",
            "the `sram` globals need 4100 bytes, but a save holds 4088",
        );
        fails(
            "void main() { save(); }",
            "`save` writes the `sram` globals, but there are none",
        );
        fails(
            "sram u8 x; void main() { save(1); }",
            "`save` takes no arguments",
        );
        fails(
            "sram u8 x; interrupt(vblank) void v() { save(); } void main() {}",
            "`save` cannot run in interrupt handler `v`",
        );
        fails(
            "sram u8 s[256]; void main() { oam_dma(&s); }",
            "`s` is `sram`, so `oam_dma` cannot copy from it",
        );
        fails(
            "bank(512) void f() {} void main() {}",
            "`bank` needs a number from 0 to 511",
        );
        fails(
            "bank(N) void f() {} const u8 N = 1; void main() {}",
            "`bank` needs a number from 0 to 511",
        );
        fails(
            "bank(1) u8 x; void main() {}",
            "only functions and `const` globals can be placed in a bank",
        );
        fails(
            "bank(1) struct S { u8 a; } void main() {}",
            "only functions and `const` globals can be placed in a bank",
        );
        fails(
            "bank(1) interrupt(vblank) void v() {} void main() {}",
            "an interrupt handler lives in bank 0",
        );
        fails(
            "bank(1) bank(2) void f() {} void main() {}",
            "`bank` is repeated",
        );
        ok("bank(0) interrupt(vblank) void v() {} void main() {}");
    }

    #[test]
    fn attributes_are_checked() {
        ok("inline hot u8 f() { return 1; }
            noinline cold optimize(size) void g() {}
            optimize(speed) void h() {}
            fast_ram u8 x = 3;
            fast_ram u16 y;
            void main() { g(); h(); x = f(); y = 2; }");
        let cases = [
            (
                "inline noinline void f() {}",
                "`noinline` conflicts with `inline`",
            ),
            (
                "noinline inline void f() {}",
                "`inline` conflicts with `noinline`",
            ),
            ("cold hot void f() {}", "`hot` conflicts with `cold`"),
            ("hot hot void f() {}", "`hot` is repeated"),
            (
                "optimize(size) optimize(speed) void f() {}",
                "`optimize` is repeated",
            ),
            (
                "optimize(fast) void f() {}",
                "unknown optimization goal `fast`",
            ),
            ("inline u8 x;", "only functions can be `inline`"),
            ("cold struct S { u8 a; }", "only functions can be `cold`"),
            (
                "fast_ram void f() {}",
                "only global variables can be `fast_ram`",
            ),
            (
                "fast_ram enum E { A }",
                "only global variables can be `fast_ram`",
            ),
            (
                "fast_ram const u8 x = 1;",
                "a `const` global lives in ROM, so it cannot be `fast_ram`",
            ),
            (
                "fast_ram u8 x at(0x8000);",
                "a global placed with `at` cannot also be `fast_ram`",
            ),
            (
                "inline interrupt(vblank) void f() {}",
                "an interrupt handler is never called, so it cannot be `inline`",
            ),
            (
                "fast_ram u8 a[60]; fast_ram u8 b[40];",
                "the `fast_ram` globals need 100 bytes, but high RAM has 99 free",
            ),
            (
                "fast_ram u8 s[160]; void main() { oam_dma(&s); }",
                "`s` is `fast_ram`; `oam_dma` copies from work RAM",
            ),
        ];
        for (src, msg) in cases {
            let src = if src.contains("main") {
                src.to_string()
            } else {
                format!("{src} void main() {{}}")
            };
            assert!(
                errors(&src).contains(&msg.to_string()),
                "{src}: {:?}",
                errors(&src)
            );
        }
        let (files, _) = load_mem(&[(
            "main.spk",
            "inline cold optimize(size) void f() {} fast_ram u8 x; u8 y; void main() { f(); }",
        )]);
        let (program, diags) = check(&files);
        assert!(diags.is_empty());
        assert_eq!(
            program.fns[0].hints,
            FnHints {
                inline: Inline::Always,
                heat: Heat::Cold,
                goal: Some(Goal::Size),
            }
        );
        assert_eq!(program.fns[1].hints, FnHints::default());
        assert!(program.globals[0].fast);
        assert!(!program.globals[1].fast);
    }

    #[test]
    fn tests_are_checked() {
        let (files, _) = load_mem(&[(
            "main.spk",
            "test bool t() { return true; }
             test void u() {}
             struct test { u8 a; }
             test x;
             u8 f(test t) { return t.a; }
             void main() {}",
        )]);
        let (program, diags) = check(&files);
        assert!(diags.is_empty(), "{diags:?}");
        assert!(program.fns[0].test && program.fns[1].test && !program.fns[2].test);
        fails(
            "test u8 t() { return 1; }",
            "a test must return `void` or `bool`",
        );
        fails("test void t(u8 a) {}", "a test cannot take parameters");
        fails(
            "interrupt(vblank) test void t() {}",
            "an interrupt handler cannot be a test",
        );
        fails("test void main() {}", "`main` cannot be a test");
        fails("test void x;", "only functions can be `test`");
        fails(
            "u8 n; void f() { n++; } interrupt(vblank) void v() { f(); } test void t() { f(); }",
            "`f` runs both in interrupt handler `v` and outside it",
        );
    }

    #[test]
    fn recursion_is_rejected() {
        fails("u8 f(u8 n) { return f(n); }", "`f` calls itself");
        fails(
            "void a() { b(); } void b() { c(); } void c() { a(); }",
            "recursive call: `a` calls `b` calls `c` calls `a`",
        );
        ok("void a() { b(); b(); } void b() { c(); } void c() {}");
    }

    #[test]
    fn pointer_globals_need_an_initializer() {
        fails("u8* p;", "global `p` needs an initializer");
        fails("enum E { A = 1 } E e;", "global `e` needs an initializer");
        fails(
            "enum E { A = 1 } struct S { E e; } void f() { S s = {}; }",
            "`{}` cannot zero-fill `S`: it contains a pointer or an enum without a 0 variant",
        );
        ok("enum E { A, B } struct S { E e; } S g; void f() { S s = {}; }");
    }

    fn global_init(src: &str, name: &str) -> Option<Const> {
        let (loaded, _) = load_mem(&[("main.spk", src)]);
        let (program, diags) = check(&loaded);
        assert!(diags.is_empty(), "{diags:#?}");
        let g = program
            .globals
            .iter()
            .find(|g| g.name == name)
            .expect("global");
        g.init.clone()
    }

    #[test]
    fn global_addresses_are_constant() {
        let addr = |global, offset| Some(Const::Addr { global, offset });
        let src = "struct P { u8 x; u16 y; u8 z[4]; }
            P ps[3] = {};
            u8 n;
            u8* pn = &n;
            u16* py = &ps[2].y;
            u8* pz = &ps[1].z[3];
            P* two[2] = {&ps[0], &ps[1]};";
        assert_eq!(global_init(src, "pn"), addr(1, 0));
        assert_eq!(global_init(src, "py"), addr(0, 2 * 7 + 1));
        assert_eq!(global_init(src, "pz"), addr(0, 7 + 3 + 3));
        assert_eq!(
            global_init(src, "two"),
            Some(Const::List(vec![addr(0, 0).unwrap(), addr(0, 7).unwrap()]))
        );
        fails(
            "u8 a[4]; u8 i; u8* q = &a[i];",
            "global initializers must be constant",
        );
        fails(
            "const u8 C = 1; u8* p = &C;",
            "cannot take the address of a constant",
        );
    }

    #[test]
    fn enum_values_use_earlier_variants() {
        ok("enum E { A = 4, B = E.A, C = (u8)E.B + 2 } u8 f() { return (u8)E.C; }");
        ok("enum F { X = (u8)G.Q } enum G { P, Q = 3 }");
        fails(
            "enum E { A = E.B, B }",
            "`E.B` is used before its value is defined",
        );
        fails(
            "enum E { A = E.A }",
            "`E.A` is used before its value is defined",
        );
    }

    #[test]
    fn address_of_unassigned_local_zeroes_it() {
        let src = "struct S { u8 a; u8 b[2]; }
            void fill(u8* p) { *p = 1; }
            u8 f() { u8 x; fill(&x); S s; fill(&s.b[1]); return x + s.a; }";
        ok(src);
        let (loaded, _) = load_mem(&[("main.spk", src)]);
        let (program, _) = check(&loaded);
        let f = program.fns.iter().find(|f| f.name == "f").unwrap();
        assert!(f.locals.iter().all(|l| l.zeroed));
        fails(
            "u8 f() { u8* q; u8** p = &q; return 0; }",
            "`q` is used before it is assigned",
        );
        fails(
            "struct S { u8 a; } void f() { S* p; u8* q = &p.a; }",
            "`p` is used before it is assigned",
        );
        ok("void g(u8* p) {} void f() { u8 x = 1; g(&x); }");
    }

    #[test]
    fn empty_braces_zero_fill() {
        ok("struct P { u8 x; i8 v[2]; } P ps[3] = {}; void f() { u8 buf[16] = {}; buf[0] = 1; }");
        fails(
            "struct N { N* next; } void f() { N n = {}; }",
            "`{}` cannot zero-fill `N`: it contains a pointer or an enum without a 0 variant",
        );
        fails(
            "void f() { u8 x = {}; }",
            "an initializer list needs an array or struct type here",
        );
        fails("u16 big[40000];", "`u16[40000]` is too large: 80000 bytes");
        fails(
            "struct S { u8 a[40000]; u8 b[40000]; }",
            "`S` is too large: 80000 bytes",
        );
        fails("struct S { u8 x; S s[2]; }", "struct `S` contains itself");
    }

    #[test]
    fn functions_return_on_every_path() {
        let msg = "`f` can reach its end without returning a value";
        fails("u8 f(bool c) { if (c) { return 1; } }", msg);
        fails("u8 f(bool c) { while (c) { return 1; } }", msg);
        ok("u8 f(bool c) { if (c) { return 1; } else { return 2; } }");
        ok("u8 f() { while (true) {} }");
        ok("u8 f() { for (;;) {} }");
        fails("u8 f(bool c) { while (true) { if (c) { break; } } }", msg);
        ok("enum E { A, B } u8 f(E e) { switch (e) { case E.A: return 1; case E.B: return 2; } }");
    }

    #[test]
    fn switch_is_exhaustive_over_enums() {
        fails(
            "enum Dir { Up, Down, Left } void f(Dir d) { switch (d) { case Dir.Up: break; } }",
            "switch does not handle `Dir.Down`, `Dir.Left`",
        );
        ok("enum Dir { Up, Down } void f(Dir d) { switch (d) { case Dir.Up: default: } }");
        fails(
            "void f(u8 x) { switch (x) { case 1, 2: case 1: } }",
            "duplicate case value",
        );
        fails(
            "enum E { A, B } void f() { E e = E.C; }",
            "`E` has no variant `C`",
        );
        fails(
            "enum E { A = 255, B }",
            "enum value 256 does not fit in `u8`",
        );
    }

    #[test]
    fn globals_placed_at_hardware_addresses() {
        ok("u8 LCDC at(0xFF40); u8 MAP[32][32] at(0x9800); struct O { u8 y; u8 x; u8 t; u8 f; } O OAM[40] at(0xFE00); u8 IE at(0xFFFF);
            void f(u8 i) { LCDC = 0x91; MAP[i][2] = LCDC; OAM[i].x = 8; }");
        fails("u8 X at(0xC000);", "0xC000 is not a hardware address");
        fails(
            "u8 X[2] at(0xFF7F);",
            "`X` does not fit in the IO registers at 0xFF7F: it is 2 bytes",
        );
        fails(
            "bool X at(0xFF40);",
            "`bool` cannot be placed at an address",
        );
        fails("u8* X at(0xFF40);", "`u8*` cannot be placed at an address");
        fails(
            "u8 X at(0xFF40) = 1;",
            "a global placed at an address cannot have an initializer",
        );
        fails(
            "const u8 X at(0xFF40) = 1;",
            "a constant cannot be placed at an address",
        );
        fails(
            "void f() { u8 x at(0xFF40); }",
            "only globals can be placed at an address",
        );
        fails(
            "u8 X at(0xFF40); u8* p = &X;",
            "expected `u8*`, found `io u8*`",
        );
        fails(
            "u8 X[4] at(0x8000); void f() { u8* p = &X[1]; }",
            "expected `u8*`, found `io u8*`",
        );
        ok("struct S { u8 a; } S s; void f(S* p) { u8* q = &p.a; }");
    }

    #[test]
    fn io_pointers() {
        ok("u8 X at(0xFF40); io u8* p = &X; u8 M[32][32] at(0x9800); u8 N[32][32] at(0x9C00);
            u8 ram;
            void fill(io u8[32][32]* map, u8 t) { map[0][1] = t; io u8* q = &map[2][3]; *q = t; }
            void f(bool hi) { fill(hi ? &N : &M, 1); io u8* r = &ram; bool same = r == p; *p = 2; }");
        fails(
            "u8 ram; void f(io u8* p) { u8* q = p; }",
            "expected `u8*`, found `io u8*`",
        );
        fails(
            "u8* r; void f(io u8** p) { u8** q = &r; p = q; }",
            "expected `io u8**`, found `u8**`",
        );
        fails("io u8 x;", "`io` only applies to what a pointer points to");
        fails(
            "void f(io u8 x) {}",
            "`io` only applies to what a pointer points to",
        );
        ok(
            "struct O { u8 y; u8 x; } O OAM[40] at(0xFE00); void f(u8 i) { io O* o = &OAM[i]; o.x = 8; }",
        );
    }

    #[test]
    fn pointers_to_arrays() {
        ok(
            "u8 g[4][8]; void f(u8[4][8]* p, u8[3]* q) { p[1][2] = q[0]; } void h() { u8 a[3] = {}; f(&g, &a); }",
        );
        ok("struct S { u8[2]* p; } u8 b[2]; S s = {&b};");
        ok("u8 g[2]; u8* ps[2] = {&g[0], &g[1]}; u8*[2]* pp = &ps;");
        fails(
            "void f(u8[3]* q) { u8[4]* r = q; }",
            "expected `u8[4]*`, found `u8[3]*`",
        );
        fails(
            "void f(u8 a[3]) { a[1] * a[2]; }",
            "`a` is a variable, not a type",
        );
    }

    const LCDC: &str = "enum ObjSize { Small, Tall }
        enum Mode { HBlank, VBlank, Search, Transfer }
        bits Lcdc: u8 {
            bool bg_on; bool obj_on; ObjSize obj_size : 1; bool bg_map;
            bool tiles; bool win_on; bool win_map; bool lcd_on;
        }
        bits Stat: u8 { readonly Mode mode : 2; readonly bool lyc; u8 ints : 4; u8 _ : 1; }
        bits Sweep: u8 { writeonly u8 shift : 3; bool down; u8 time : 3; u8 _ : 1; }
        Lcdc LCDC at(0xFF40);
        Stat STAT at(0xFF41);
        Sweep NR10 at(0xFF10);
        ";

    fn ok_hw(src: &str) {
        ok(&format!("{LCDC}{src}"));
    }

    fn fails_hw(src: &str, expected: &str) {
        fails(&format!("{LCDC}{src}"), expected);
    }

    #[test]
    fn bits_layouts() {
        ok_hw("");
        ok("bits W: u16 { u16 lo : 12; u8 hi : 4; }");
        fails(
            "bits B: u8 { bool a; }",
            "`B` has 8 bits, but its fields use 1",
        );
        fails(
            "bits B: u8 { u8 a : 5; u8 b : 4; }",
            "`B` has 8 bits, but its fields use 9",
        );
        fails(
            "bits B: i8 { u8 a : 8; }",
            "a bits type is backed by `u8` or `u16`, not `i8`",
        );
        fails(
            "bits B: u8 { u8 a; }",
            "field `a` needs a width, such as `: 2`",
        );
        fails(
            "bits B: u8 { u8 a : 9; }",
            "a `u8` field is 1 to 8 bits wide, not 9",
        );
        fails(
            "bits B: u8 { bool a : 2; u8 _ : 6; }",
            "a `bool` field is 1 to 1 bits wide, not 2",
        );
        fails(
            "bits B: u8 { i8 a : 8; }",
            "a bit field is `bool`, `u8`, `u16`, or an enum, not `i8`",
        );
        fails(
            "enum E { A, B, C } bits B: u8 { E e : 2; u8 _ : 6; }",
            "`E` needs a variant for every 2-bit value, but has none for 3",
        );
        fails(
            "enum E { A, B = 4 } bits B: u8 { E e : 1; u8 _ : 7; }",
            "`E` has the value 4, which does not fit in 1 bits",
        );
        fails(
            "bits B: u8 { bool a; bool a; u8 _ : 6; }",
            "duplicate field `a`",
        );
        ok("bits B: u8 { u8 _ : 4; u8 _ : 4; }");
    }

    #[test]
    fn bit_field_access() {
        ok_hw(
            "void f() {
            LCDC = { .lcd_on = true, .obj_size = ObjSize.Tall };
            LCDC.bg_on = true;
            LCDC = {};
            Mode m = STAT.mode;
            bool on = LCDC.lcd_on && STAT.lyc;
            STAT.ints = 3;
            STAT.ints++;
            NR10 = { .shift = 7, .down = true };
            u8 raw = (u8)LCDC;
            Lcdc copy = LCDC;
            copy.win_on = true;
            Lcdc* p = &copy;
            p.win_map = copy == LCDC;
        }",
        );
        fails_hw(
            "void f() { STAT.mode = Mode.VBlank; }",
            "`mode` is read-only",
        );
        fails_hw("void f() { STAT = { .lyc = true }; }", "`lyc` is read-only");
        fails_hw("void f() { u8 s = NR10.shift; }", "`shift` is write-only");
        fails_hw(
            "void f() { NR10.down = true; }",
            "cannot assign one field of `Sweep`: setting it reads the others back, and `shift` is write-only",
        );
        fails_hw("void f() { NR10.shift += 1; }", "`shift` is write-only");
        fails_hw(
            "void f() { STAT.ints = 16; }",
            "16 does not fit in the 4-bit field `ints`",
        );
        fails_hw(
            "void f() { NR10 = { .shift = 8 }; }",
            "8 does not fit in the 3-bit field `shift`",
        );
        fails_hw(
            "void f() { LCDC = { true }; }",
            "`Lcdc` fields must be named",
        );
        fails_hw(
            "void f() { LCDC = { .on = true }; }",
            "`Lcdc` has no field `on`",
        );
        fails_hw(
            "void f() { LCDC = { .bg_on = true, .bg_on = false }; }",
            "field `bg_on` is given twice",
        );
        fails_hw("void f() { bool b = LCDC._; }", "`Lcdc` has no field `_`");
        fails_hw(
            "void f() { Lcdc l = {}; bool* p = &l.bg_on; }",
            "cannot take the address of a bit field",
        );
        fails_hw(
            "void f() { LCDC = 0x91; }",
            "expected `Lcdc`, found an integer literal",
        );
        fails(
            "struct S { u8 a; } S s = { .a = 1 };",
            "`.field = value` only works in an initializer list for a `bits` type",
        );
        ok_hw(
            "Lcdc on = { .lcd_on = true }; const Lcdc C = { .bg_on = true }; u8 a[(u8)C.bg_on + 1];",
        );
    }
}
