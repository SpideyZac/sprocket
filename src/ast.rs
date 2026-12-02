use crate::lexer::Span;

#[derive(Debug, Clone, PartialEq)]
pub struct Module {
    pub items: Vec<Item>,
    /// Every `ExprId` in this module is below this.
    pub expr_count: u32,
}

/// Identifies an expression within its module, so later stages can look up what sema found.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ExprId(pub u32);

#[derive(Debug, Clone, PartialEq)]
pub struct Ident {
    pub name: String,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    pub public: bool,
    /// Optimization attributes before the item, in source order.
    pub attrs: Vec<Attr>,
    pub kind: ItemKind,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Attr {
    pub kind: AttrKind,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub enum AttrKind {
    Inline,
    Noinline,
    Hot,
    Cold,
    /// `optimize(name)`; the name is checked by sema.
    Optimize(Ident),
    FastRam,
    Sram,
    /// `bank(n)`: the ROM bank for a function or constant. `None` when `n` is not a plain number.
    Bank(Option<u64>),
    /// `cycles(n)` or `bytes(n)`: the most a function may take. `None` when the limit is not a
    /// plain number.
    Budget(BudgetKind, Option<u64>),
    /// `test`: `sprk test` runs the function on its own.
    Test,
}

impl AttrKind {
    /// How the attribute is written, without its argument.
    pub fn keyword(&self) -> &'static str {
        match self {
            AttrKind::Inline => "inline",
            AttrKind::Noinline => "noinline",
            AttrKind::Hot => "hot",
            AttrKind::Cold => "cold",
            AttrKind::Optimize(_) => "optimize",
            AttrKind::FastRam => "fast_ram",
            AttrKind::Sram => "sram",
            AttrKind::Bank(_) => "bank",
            AttrKind::Budget(BudgetKind::Cycles, _) => "cycles",
            AttrKind::Budget(BudgetKind::Bytes, _) => "bytes",
            AttrKind::Test => "test",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BudgetKind {
    /// Machine cycles for one call, or one interrupt.
    Cycles,
    /// Bytes of ROM for the function's code.
    Bytes,
}

/// A function's budgets, each with where it was written.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Budget {
    pub cycles: Option<(u32, Span)>,
    pub bytes: Option<(u32, Span)>,
}

/// Whether the optimizer may, must, or must not inline a function's calls.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum Inline {
    #[default]
    Auto,
    Always,
    Never,
}

/// How often a function runs, from `hot` and `cold`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum Heat {
    #[default]
    Normal,
    Hot,
    Cold,
}

/// What `optimize(...)` asks the optimizer to favor in one function.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Goal {
    Size,
    Speed,
}

/// The optimization attributes of a function.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct FnHints {
    pub inline: Inline,
    pub heat: Heat,
    pub goal: Option<Goal>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ItemKind {
    Import(String),
    Fn(FnDecl),
    Struct(StructDecl),
    Enum(EnumDecl),
    Bits(BitsDecl),
    Global(VarDecl),
}

#[derive(Debug, Clone, PartialEq)]
pub struct FnDecl {
    /// The interrupt from `interrupt(name)`, making this function its handler.
    pub interrupt: Option<Ident>,
    pub ret: Type,
    pub name: Ident,
    pub params: Vec<Param>,
    pub body: Block,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Param {
    pub ty: Type,
    pub name: Ident,
    /// `const` before a parameter: a slice whose elements are read-only.
    pub is_const: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct StructDecl {
    pub name: Ident,
    pub fields: Vec<Param>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct EnumDecl {
    pub name: Ident,
    pub variants: Vec<Variant>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Variant {
    pub name: Ident,
    pub value: Option<Expr>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct VarDecl {
    pub is_const: bool,
    pub ty: Type,
    pub name: Ident,
    pub init: Option<Expr>,
    /// The fixed address from `at(addr)`.
    pub at: Option<Expr>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Type {
    pub kind: TypeKind,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub enum TypeKind {
    Void,
    Named(String),
    Pointer(Box<Type>),
    /// `io T`: only valid as a pointee, marking hardware memory.
    Io(Box<Type>),
    /// The length is `None` for `[]`, which only a declaration with an initializer may use.
    Array(Box<Type>, Option<Box<Expr>>),
    Error,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Block {
    pub stmts: Vec<Stmt>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Stmt {
    pub kind: StmtKind,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub enum StmtKind {
    Var(VarDecl),
    Expr(Expr),
    /// `target op= value`; `op` is `None` for plain `=`. Assignment is a statement, not an expression.
    Assign {
        target: Expr,
        op: Option<BinOp>,
        value: Expr,
    },
    IncDec {
        target: Expr,
        inc: bool,
    },
    If {
        cond: Expr,
        then: Box<Stmt>,
        els: Option<Box<Stmt>>,
    },
    While {
        cond: Expr,
        body: Box<Stmt>,
    },
    DoWhile {
        body: Box<Stmt>,
        cond: Expr,
    },
    For {
        init: Option<Box<Stmt>>,
        cond: Option<Expr>,
        step: Option<Box<Stmt>>,
        body: Box<Stmt>,
    },
    Switch {
        scrutinee: Expr,
        cases: Vec<Case>,
    },
    Break,
    Continue,
    Return(Option<Expr>),
    Block(Block),
    Error,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Case {
    /// Empty for `default`.
    pub patterns: Vec<Expr>,
    pub body: Vec<Stmt>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Expr {
    pub id: ExprId,
    pub kind: ExprKind,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ExprKind {
    Int(u64),
    Bool(bool),
    Str(String),
    Name(String),
    Unary(UnaryOp, Box<Expr>),
    Binary(BinOp, Box<Expr>, Box<Expr>),
    Ternary(Box<Expr>, Box<Expr>, Box<Expr>),
    Call(Box<Expr>, Vec<Expr>),
    Index(Box<Expr>, Box<Expr>),
    /// `.` also reaches through pointers; there is no `->`.
    Field(Box<Expr>, Ident),
    Cast(Type, Box<Expr>),
    /// `{a, b, c}`, only valid as an initializer.
    InitList(Vec<Expr>),
    /// `.name = value`, only valid in an initializer list for a `bits` type.
    Designated(Ident, Box<Expr>),
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnaryOp {
    Neg,
    Not,
    BitNot,
    AddrOf,
    Deref,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    BitAnd,
    BitOr,
    BitXor,
    Shl,
    Shr,
    Eq,
    Ne,
    Lt,
    Gt,
    Le,
    Ge,
    And,
    Or,
}

/// The hardware interrupts, in priority order: an interrupt's bit in `IE` and `IF` is its index.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Interrupt {
    VBlank,
    Stat,
    Timer,
    Serial,
    Joypad,
}

impl Interrupt {
    pub const ALL: [Interrupt; 5] = [
        Interrupt::VBlank,
        Interrupt::Stat,
        Interrupt::Timer,
        Interrupt::Serial,
        Interrupt::Joypad,
    ];

    pub fn name(self) -> &'static str {
        ["vblank", "stat", "timer", "serial", "joypad"][self as usize]
    }

    pub fn from_name(name: &str) -> Option<Interrupt> {
        Interrupt::ALL.into_iter().find(|i| i.name() == name)
    }
}

/// Built-in scalar type names. A parenthesized one of these starts a C-style cast.
pub fn is_builtin_type(name: &str) -> bool {
    matches!(name, "u8" | "i8" | "u16" | "i16" | "bool") || fixed_point_parts(name).is_some()
}

/// Splits `fixI_F` into integer and fraction bit counts, e.g. `fix8_8` into `(8, 8)`.
pub fn fixed_point_parts(name: &str) -> Option<(u8, u8)> {
    let (int, frac) = name.strip_prefix("fix")?.split_once('_')?;
    let parse = |s: &str| {
        s.parse::<u8>()
            .ok()
            .filter(|_| !s.starts_with('0') || s == "0")
    };
    Some((parse(int)?, parse(frac)?))
}

/// `bits Name: backing { fields }`: named bit fields packed into an integer, from bit 0 up.
#[derive(Debug, Clone, PartialEq)]
pub struct BitsDecl {
    pub name: Ident,
    pub backing: Type,
    pub fields: Vec<BitField>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldAccess {
    ReadWrite,
    ReadOnly,
    WriteOnly,
}

#[derive(Debug, Clone, PartialEq)]
pub struct BitField {
    pub access: FieldAccess,
    pub ty: Type,
    pub name: Ident,
    /// The `: width`; `bool` fields may leave it out.
    pub width: Option<Expr>,
}

/// Calls `f` on every expression in the module, outermost first, types' array lengths included.
pub fn walk_exprs(module: &Module, f: &mut impl FnMut(&Expr)) {
    fn ty(t: &Type, f: &mut impl FnMut(&Expr)) {
        match &t.kind {
            TypeKind::Pointer(inner) | TypeKind::Io(inner) => ty(inner, f),
            TypeKind::Array(el, len) => {
                ty(el, f);
                if let Some(len) = len {
                    expr(len, f);
                }
            }
            TypeKind::Void | TypeKind::Named(_) | TypeKind::Error => {}
        }
    }
    fn var(v: &VarDecl, f: &mut impl FnMut(&Expr)) {
        ty(&v.ty, f);
        for e in v.init.iter().chain(&v.at) {
            expr(e, f);
        }
    }
    fn expr(e: &Expr, f: &mut impl FnMut(&Expr)) {
        f(e);
        match &e.kind {
            ExprKind::Unary(_, x) | ExprKind::Field(x, _) | ExprKind::Designated(_, x) => {
                expr(x, f)
            }
            ExprKind::Cast(t, x) => {
                ty(t, f);
                expr(x, f);
            }
            ExprKind::Binary(_, a, b) | ExprKind::Index(a, b) => {
                expr(a, f);
                expr(b, f);
            }
            ExprKind::Ternary(a, b, c) => {
                for x in [a, b, c] {
                    expr(x, f);
                }
            }
            ExprKind::Call(callee, args) => {
                expr(callee, f);
                for a in args {
                    expr(a, f);
                }
            }
            ExprKind::InitList(items) => {
                for x in items {
                    expr(x, f);
                }
            }
            ExprKind::Int(_)
            | ExprKind::Bool(_)
            | ExprKind::Str(_)
            | ExprKind::Name(_)
            | ExprKind::Error => {}
        }
    }
    fn stmt(s: &Stmt, f: &mut impl FnMut(&Expr)) {
        match &s.kind {
            StmtKind::Var(v) => var(v, f),
            StmtKind::Expr(e) => expr(e, f),
            StmtKind::Assign { target, value, .. } => {
                expr(target, f);
                expr(value, f);
            }
            StmtKind::IncDec { target, .. } => expr(target, f),
            StmtKind::If { cond, then, els } => {
                expr(cond, f);
                stmt(then, f);
                if let Some(e) = els {
                    stmt(e, f);
                }
            }
            StmtKind::While { cond, body } | StmtKind::DoWhile { body, cond } => {
                expr(cond, f);
                stmt(body, f);
            }
            StmtKind::For {
                init,
                cond,
                step,
                body,
            } => {
                for s in init.iter().chain(step) {
                    stmt(s, f);
                }
                if let Some(c) = cond {
                    expr(c, f);
                }
                stmt(body, f);
            }
            StmtKind::Switch { scrutinee, cases } => {
                expr(scrutinee, f);
                for c in cases {
                    for p in &c.patterns {
                        expr(p, f);
                    }
                    for s in &c.body {
                        stmt(s, f);
                    }
                }
            }
            StmtKind::Return(e) => {
                if let Some(e) = e {
                    expr(e, f);
                }
            }
            StmtKind::Block(b) => {
                for s in &b.stmts {
                    stmt(s, f);
                }
            }
            StmtKind::Break | StmtKind::Continue | StmtKind::Error => {}
        }
    }
    for item in &module.items {
        match &item.kind {
            ItemKind::Import(_) => {}
            ItemKind::Fn(d) => {
                ty(&d.ret, f);
                for p in &d.params {
                    ty(&p.ty, f);
                }
                for s in &d.body.stmts {
                    stmt(s, f);
                }
            }
            ItemKind::Struct(s) => {
                for p in &s.fields {
                    ty(&p.ty, f);
                }
            }
            ItemKind::Enum(e) => {
                for v in &e.variants {
                    if let Some(x) = &v.value {
                        expr(x, f);
                    }
                }
            }
            ItemKind::Bits(b) => {
                ty(&b.backing, f);
                for field in &b.fields {
                    ty(&field.ty, f);
                    if let Some(w) = &field.width {
                        expr(w, f);
                    }
                }
            }
            ItemKind::Global(v) => var(v, f),
        }
    }
}

/// Built-in functions that turn a file into constant data at compile time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AssetKind {
    /// `tiles("sheet.png")` or `tiles("sheet.png", 16)`: every tile, in reading order.
    Tiles,
    /// `tileset("bg.png")`: the image's distinct tiles.
    Tileset,
    /// `tilemap("bg.png")` indexes `tileset` of the same image; `tilemap("level.tmx")` or
    /// `tilemap("level.tmx", "layer")` reads a Tiled map.
    Tilemap,
    /// `song("music.uge")`: a hUGETracker song packed for `std/sound.spk`.
    Song,
    /// `animation("hero.json", "walk")`: a tagged animation from Aseprite's sprite sheet data.
    Animation,
}

impl AssetKind {
    pub fn from_name(name: &str) -> Option<AssetKind> {
        Some(match name {
            "tiles" => AssetKind::Tiles,
            "tileset" => AssetKind::Tileset,
            "tilemap" => AssetKind::Tilemap,
            "song" => AssetKind::Song,
            "animation" => AssetKind::Animation,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            AssetKind::Tiles => "tiles",
            AssetKind::Tileset => "tileset",
            AssetKind::Tilemap => "tilemap",
            AssetKind::Song => "song",
            AssetKind::Animation => "animation",
        }
    }
}

/// The file path of an asset call, if `e` is one: an asset function's name called with a string
/// first.
pub fn asset_path(e: &Expr) -> Option<(AssetKind, &str)> {
    let ExprKind::Call(callee, args) = &e.kind else {
        return None;
    };
    let ExprKind::Name(name) = &callee.kind else {
        return None;
    };
    let kind = AssetKind::from_name(name)?;
    match &args.first()?.kind {
        ExprKind::Str(path) => Some((kind, path)),
        _ => None,
    }
}
