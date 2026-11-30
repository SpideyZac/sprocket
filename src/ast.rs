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
    pub kind: ItemKind,
    pub span: Span,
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
