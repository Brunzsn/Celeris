use crate::number::Number;

#[derive(Debug, Clone)]
pub enum FormattedPart {
    Text(String),
    Expr(Expr),
}

#[derive(Debug, Clone)]
pub struct Expr {
    pub line: usize,
    pub kind: ExprKind,
}

/// One formal parameter: `name` or `name = default` (SPEC §3, §6.3).
#[derive(Debug, Clone)]
pub struct Param {
    pub name: String,
    pub default: Option<Box<Expr>>,
}

/// One call argument: positional (`expr`) or keyword (`name = expr`) (SPEC §3, §6.3).
#[derive(Debug, Clone)]
pub struct CallArg {
    pub keyword: Option<String>,
    pub expr: Expr,
}

#[derive(Debug, Clone)]
pub enum ExprKind {
    NoneLit,
    BoolLit(bool),
    NumberLit(Number),
    StrLit(String),
    BytesLit(Vec<u8>),
    FormattedString(Vec<FormattedPart>),
    Var(String),
    List(Vec<Expr>),
    Map(Vec<(Expr, Expr)>),
    Unary(UnaryOp, Box<Expr>),
    Binary(BinaryOp, Box<Expr>, Box<Expr>),
    Call(Box<Expr>, Vec<CallArg>),
    Index(Box<Expr>, Box<Expr>),
    Slice { object: Box<Expr>, start: Option<Box<Expr>>, stop: Option<Box<Expr>>, step: Option<Box<Expr>> },
    Get(Box<Expr>, String),
    /// Parenthesized expression: transparent when evaluated, but not a
    /// place (SPEC 7.1/5.5), so a parenthesized receiver is a temporary.
    Paren(Box<Expr>),
    IfExpr { cond: Box<Expr>, then_expr: Box<Expr>, else_expr: Box<Expr> },
    Function { name: Option<String>, params: Vec<Param>, body: Vec<Stmt>, is_async: bool },
    // Construction literal Head { field: value, ... }: head is the dotted
    // path as an expression; field initializers keep source order
    // (validation and storage order are the runtime's job, spec 3.3/4.10/4.11).
    Construct { head: Box<Expr>, fields: Vec<(String, Expr)> },
    Match { scrutinee: Box<Expr>, arms: Vec<MatchArm> },
}

#[derive(Debug, Clone)]
pub struct MatchArm {
    pub pattern: Pattern,
    pub guard: Option<Expr>,
    pub body: MatchBody,
}

#[derive(Debug, Clone)]
pub enum MatchBody {
    Expr(Expr),
    Block(Vec<Stmt>),
}

#[derive(Debug, Clone)]
pub enum Pattern {
    Wildcard,
    Binding(String),
    NoneLit,
    BoolLit(bool),
    NumberLit(Number),
    StrLit(String),
    BytesLit(Vec<u8>),
    // Head.Variant with optional field subpatterns; a bare field name is
    // shorthand binding for the same-named field.
    Variant { head: Vec<String>, variant: String, fields: Vec<(String, Pattern)> },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnaryOp { Neg, Not, BitNot, Await }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinaryOp {
    Add, Sub, Mul, Div, Rem, Pow,
    BitAnd, BitOr, BitXor, Shl, Shr,
    Eq, NotEq, Lt, LtEq, Gt, GtEq, In,
    And, Or,
}

#[derive(Debug, Clone)]
pub struct Stmt {
    pub line: usize,
    pub kind: StmtKind,
}

#[derive(Debug, Clone)]
pub enum StmtKind {
    Expr(Expr),
    Assign { target: Box<Expr>, op: AssignOp, value: Expr },
    If { cond: Expr, then_body: Vec<Stmt>, else_body: Vec<Stmt> },
    While { cond: Expr, body: Vec<Stmt> },
    For { pattern: Box<Expr>, iter: Expr, body: Vec<Stmt> },
    FnDef { name: String, params: Vec<Param>, body: Vec<Stmt>, is_async: bool },
    EnumDecl { name: String, variants: Vec<EnumVariantDecl> },
    RecordDecl { name: String, fields: Vec<String> },
    Return(Option<Expr>),
    Break,
    Continue,
    Try { try_body: Vec<Stmt>, catch_binding: Option<String>, catch_body: Option<Vec<Stmt>>, finally_body: Option<Vec<Stmt>> },
    Throw(Expr),
    Import { module: Vec<String>, alias: Option<String> },
    FromImport { module: Vec<String>, items: Vec<(String, Option<String>)> },
}

#[derive(Debug, Clone)]
pub struct EnumVariantDecl {
    pub name: String,
    // Declared field names in declaration order; empty for a nullary
    // variant and for a zero-field variant (both are the same value).
    pub fields: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssignOp { Set, Add, Sub, Mul, Div, Rem, Pow }

impl AssignOp {
    pub fn binary(self) -> Option<BinaryOp> {
        Some(match self {
            AssignOp::Set => return None,
            AssignOp::Add => BinaryOp::Add,
            AssignOp::Sub => BinaryOp::Sub,
            AssignOp::Mul => BinaryOp::Mul,
            AssignOp::Div => BinaryOp::Div,
            AssignOp::Rem => BinaryOp::Rem,
            AssignOp::Pow => BinaryOp::Pow,
        })
    }
}
