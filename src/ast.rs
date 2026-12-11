//! Raw parse tree (corresponds to PostgreSQL's `nodes/parsenodes.h`).

use crate::types::{DataType, Value};

/// Byte offset of a token in the query string. Locations never affect
/// equality, so structurally equal expressions compare equal.
#[derive(Debug, Clone, Copy, Default)]
pub struct Loc(pub Option<usize>);

impl Loc {
    pub fn at(p: usize) -> Loc {
        Loc(Some(p))
    }
    pub fn none() -> Loc {
        Loc(None)
    }
    /// The leftmost of two known locations.
    pub fn min(self, o: Loc) -> Loc {
        match (self.0, o.0) {
            (Some(a), Some(b)) => Loc(Some(a.min(b))),
            (Some(a), None) | (None, Some(a)) => Loc(Some(a)),
            _ => Loc(None),
        }
    }
}

impl PartialEq for Loc {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Statement {
    Select(Box<Query>),
    Insert(Insert),
    Update(Update),
    Delete(Delete),
    CreateTable(CreateTable),
    DropTable { names: Vec<String>, if_exists: bool },
    CreateIndex(CreateIndex),
    DropIndex { names: Vec<String>, if_exists: bool },
    AlterTable { table: String, action: AlterAction },
    Truncate { tables: Vec<String> },
    Begin,
    /// BEGIN / START TRANSACTION with an ISOLATION LEVEL
    BeginIso { start: bool, level: String },
    Copy(Box<CopyStmt>),
    Savepoint(String),
    ReleaseSavepoint(String),
    RollbackTo(String),
    /// SET TRANSACTION ISOLATION LEVEL ...
    SetTransaction { level: String },
    /// START TRANSACTION (same as BEGIN, different command tag)
    StartTransaction,
    Commit,
    Rollback,
    Set { name: String, value: String },
    Show { name: String },
    Explain(Box<Statement>),
    Empty,
}

/// COPY table/(query) FROM STDIN | TO STDOUT
#[derive(Debug, Clone, PartialEq)]
pub struct CopyStmt {
    pub table: String,
    pub columns: Option<Vec<String>>,
    pub query: Option<Box<Query>>,
    pub from: bool,
    pub csv: bool,
    pub header: bool,
    pub delimiter: char,
    pub null: String,
    pub quote: char,
}

#[derive(Debug, Clone, PartialEq)]
pub enum AlterAction {
    AddColumn(ColumnDef),
    DropColumn { name: String, if_exists: bool },
    RenameColumn { from: String, to: String },
    RenameTable { to: String },
}

#[derive(Debug, Clone, PartialEq)]
pub struct ColumnDef {
    pub name: String,
    pub ty: DataType,
    pub not_null: bool,
    pub primary_key: bool,
    pub unique: bool,
    pub default: Option<Expr>,
    /// serial / bigserial
    pub serial: bool,
    /// location of a column-level PRIMARY KEY
    pub pk_loc: Loc,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CreateTable {
    pub name: String,
    pub if_not_exists: bool,
    pub columns: Vec<ColumnDef>,
    /// table-level PRIMARY KEY (cols)
    pub primary_key: Option<Vec<String>>,
    pub pk_loc: Loc,
    /// table-level UNIQUE (cols)
    pub uniques: Vec<Vec<String>>,
    pub as_query: Option<Box<Query>>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CreateIndex {
    pub name: Option<String>,
    pub table: String,
    pub columns: Vec<String>,
    pub unique: bool,
    pub if_not_exists: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Insert {
    pub table: String,
    pub table_loc: Loc,
    pub columns: Option<Vec<String>>,
    pub column_locs: Vec<Loc>,
    pub source: InsertSource,
    pub on_conflict_do_nothing: bool,
    pub returning: Vec<SelectItem>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum InsertSource {
    Values(Vec<Vec<Expr>>),
    Query(Box<Query>),
    DefaultValues,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Update {
    pub table: String,
    pub table_loc: Loc,
    pub alias: Option<String>,
    pub assignments: Vec<(String, Expr)>,
    pub assignment_locs: Vec<Loc>,
    pub selection: Option<Expr>,
    pub returning: Vec<SelectItem>,
    /// UPDATE ... FROM list
    pub from: Vec<TableRef>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Delete {
    pub table: String,
    pub table_loc: Loc,
    pub alias: Option<String>,
    pub selection: Option<Expr>,
    pub returning: Vec<SelectItem>,
    /// DELETE ... USING list
    pub using: Vec<TableRef>,
}

/// A full query: set operations + ORDER BY / LIMIT / OFFSET.
#[derive(Debug, Clone, PartialEq)]
pub struct Query {
    pub ctes: Vec<Cte>,
    pub recursive: bool,
    pub body: SetExpr,
    pub order_by: Vec<OrderByItem>,
    pub limit: Option<Expr>,
    pub offset: Option<Expr>,
    /// FOR UPDATE / FOR SHARE ...
    pub lock: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Cte {
    pub name: String,
    /// optional column name list: WITH name(a, b) AS (...)
    pub columns: Vec<String>,
    pub query: Query,
    pub loc: Loc,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SetExpr {
    Select(Box<Select>),
    Values(Vec<Vec<Expr>>),
    SetOp {
        op: SetOp,
        all: bool,
        left: Box<SetExpr>,
        right: Box<SetExpr>,
    },
    Query(Box<Query>),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SetOp {
    Union,
    Intersect,
    Except,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Select {
    pub distinct: Distinct,
    pub projection: Vec<SelectItem>,
    pub from: Vec<TableRef>,
    pub selection: Option<Expr>,
    pub group_by: Vec<Expr>,
    pub having: Option<Expr>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Distinct {
    None,
    All,
    On(Vec<Expr>),
}

#[derive(Debug, Clone, PartialEq)]
pub enum SelectItem {
    Wildcard,
    QualifiedWildcard(String),
    Expr { expr: Expr, alias: Option<String> },
}

#[derive(Debug, Clone, PartialEq)]
pub enum TableRef {
    Table {
        name: String,
        alias: Option<String>,
        loc: Loc,
    },
    Subquery {
        query: Box<Query>,
        alias: String,
        column_aliases: Vec<String>,
        lateral: bool,
    },
    /// A set-returning function in FROM, e.g. `generate_series(1, 3) AS g(x)`.
    Function {
        name: String,
        args: Vec<Expr>,
        alias: Option<String>,
        column_aliases: Vec<String>,
        lateral: bool,
        loc: Loc,
    },
    Join {
        left: Box<TableRef>,
        right: Box<TableRef>,
        kind: JoinKind,
        constraint: JoinConstraint,
    },
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum JoinKind {
    Inner,
    Left,
    Right,
    Full,
    Cross,
}

#[derive(Debug, Clone, PartialEq)]
pub enum JoinConstraint {
    On(Expr),
    Using(Vec<String>),
    Natural,
    None,
}

#[derive(Debug, Clone, PartialEq)]
pub struct OrderByItem {
    pub expr: Expr,
    pub asc: bool,
    pub nulls_first: Option<bool>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    Literal(Value, Loc),
    Column {
        table: Option<String>,
        name: String,
        loc: Loc,
    },
    Param(u32),
    Unary {
        op: UnaryOp,
        expr: Box<Expr>,
        loc: Loc,
    },
    Binary {
        op: BinaryOp,
        left: Box<Expr>,
        right: Box<Expr>,
        loc: Loc,
    },
    IsNull {
        expr: Box<Expr>,
        negated: bool,
    },
    IsBool {
        expr: Box<Expr>,
        value: Option<bool>, // None => IS UNKNOWN
        negated: bool,
    },
    IsDistinctFrom {
        left: Box<Expr>,
        right: Box<Expr>,
        negated: bool,
    },
    Between {
        expr: Box<Expr>,
        low: Box<Expr>,
        high: Box<Expr>,
        negated: bool,
    },
    InList {
        expr: Box<Expr>,
        list: Vec<Expr>,
        negated: bool,
    },
    InSubquery {
        expr: Box<Expr>,
        query: Box<Query>,
        negated: bool,
        loc: Loc,
    },
    Exists {
        query: Box<Query>,
        negated: bool,
        loc: Loc,
    },
    ScalarSubquery(Box<Query>, Loc),
    Like {
        expr: Box<Expr>,
        pattern: Box<Expr>,
        negated: bool,
        case_insensitive: bool,
    },
    Case {
        operand: Option<Box<Expr>>,
        whens: Vec<(Expr, Expr)>,
        else_expr: Option<Box<Expr>>,
    },
    Cast {
        expr: Box<Expr>,
        ty: DataType,
        loc: Loc,
    },
    Function {
        name: String,
        args: Vec<Expr>,
        distinct: bool,
        star: bool,
        loc: Loc,
    },
    /// A window function call: `func(...) OVER (...)`.
    Window {
        func: Box<Expr>,
        over: WindowSpec,
        loc: Loc,
    },
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct WindowSpec {
    pub partition_by: Vec<Expr>,
    pub order_by: Vec<OrderByItem>,
    pub frame: Option<WindowFrame>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct WindowFrame {
    /// ROWS (true) or RANGE/GROUPS (false)
    pub rows: bool,
    pub start: FrameBound,
    pub end: FrameBound,
}

#[derive(Debug, Clone, PartialEq)]
pub enum FrameBound {
    UnboundedPreceding,
    Preceding(i64),
    CurrentRow,
    Following(i64),
    UnboundedFollowing,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum UnaryOp {
    Not,
    Neg,
    Plus,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum BinaryOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Pow,
    Concat,
    Eq,
    NotEq,
    Lt,
    LtEq,
    Gt,
    GtEq,
    And,
    Or,
}

impl BinaryOp {
    pub fn symbol(&self) -> &'static str {
        match self {
            BinaryOp::Add => "+",
            BinaryOp::Sub => "-",
            BinaryOp::Mul => "*",
            BinaryOp::Div => "/",
            BinaryOp::Mod => "%",
            BinaryOp::Pow => "^",
            BinaryOp::Concat => "||",
            BinaryOp::Eq => "=",
            BinaryOp::NotEq => "<>",
            BinaryOp::Lt => "<",
            BinaryOp::LtEq => "<=",
            BinaryOp::Gt => ">",
            BinaryOp::GtEq => ">=",
            BinaryOp::And => "AND",
            BinaryOp::Or => "OR",
        }
    }
}

impl Expr {
    /// Leftmost known location of the expression (exprLocation).
    pub fn start_loc(&self) -> Loc {
        match self {
            Expr::Literal(_, l) | Expr::ScalarSubquery(_, l) => *l,
            Expr::Column { loc, .. } | Expr::Unary { loc, .. } | Expr::Function { loc, .. } | Expr::Exists { loc, .. } | Expr::Window { loc, .. } => *loc,
            Expr::Binary { left, loc, .. } => left.start_loc().min(*loc),
            Expr::Cast { expr, loc, .. } => expr.start_loc().min(*loc),
            Expr::InSubquery { expr, loc, .. } => expr.start_loc().min(*loc),
            Expr::IsNull { expr, .. }
            | Expr::IsBool { expr, .. }
            | Expr::Between { expr, .. }
            | Expr::InList { expr, .. }
            | Expr::Like { expr, .. } => expr.start_loc(),
            Expr::IsDistinctFrom { left, .. } => left.start_loc(),
            Expr::Param(_) | Expr::Case { .. } => Loc::none(),
        }
    }

    /// Default output column name, following PostgreSQL's FigureColname.
    pub fn default_name(&self) -> String {
        self.figure_colname().0.unwrap_or_else(|| "?column?".into())
    }

    /// (name, strength) as in parse_target.c FigureColnameInternal:
    /// 0 = no name, 1 = type name of a cast, 2 = column/function name.
    fn figure_colname(&self) -> (Option<String>, u8) {
        match self {
            Expr::Column { name, .. } => (Some(name.clone()), 2),
            Expr::Function { name, .. } => {
                if name.starts_with("__any__") || name.starts_with("__all__") || name.starts_with("__") && !name.starts_with("__filter__") {
                    (None, 0)
                } else if let Some(n) = name.strip_prefix("__filter__") {
                    (Some(n.to_string()), 2)
                } else {
                    (Some(name.clone()), 2)
                }
            }
            Expr::Cast { expr, ty, .. } => {
                let (n, st) = expr.figure_colname();
                if st <= 1 && *ty != DataType::Unknown {
                    (Some(cast_type_name(*ty).into()), 1)
                } else {
                    (n, st)
                }
            }
            Expr::Case { else_expr, .. } => {
                let (n, st) = match else_expr {
                    Some(e) => e.figure_colname(),
                    None => (None, 0),
                };
                if st <= 1 {
                    (Some("case".into()), 1)
                } else {
                    (n, st)
                }
            }
            Expr::Exists { .. } => (Some("exists".into()), 2),
            Expr::Window { func, .. } => func.figure_colname(),
            Expr::ScalarSubquery(q, _) => {
                let mut body = &q.body;
                loop {
                    match body {
                        SetExpr::SetOp { left, .. } => body = left,
                        SetExpr::Query(q) => body = &q.body,
                        _ => break,
                    }
                }
                match body {
                    SetExpr::Select(s) => match s.projection.first() {
                        Some(SelectItem::Expr { alias: Some(a), .. }) => (Some(a.clone()), 2),
                        Some(SelectItem::Expr { expr, .. }) => (Some(expr.default_name()), 2),
                        _ => (None, 0),
                    },
                    SetExpr::Values(_) => (Some("column1".into()), 2),
                    _ => (None, 0),
                }
            }
            _ => (None, 0),
        }
    }
}

/// The internal type name PostgreSQL uses for a cast target in column names.
pub fn cast_type_name(ty: DataType) -> &'static str {
    match ty {
        DataType::Int4 => "int4",
        DataType::Int8 => "int8",
        DataType::Int2 => "int2",
        DataType::Float8 => "float8",
        DataType::Float4 => "float4",
        DataType::Bool => "bool",
        DataType::Text => "text",
        DataType::Numeric(_) => "numeric",
        DataType::Varchar(_) => "varchar",
        DataType::Char(_) => "bpchar",
        DataType::Uuid => "uuid",
        DataType::Date => "date",
        DataType::Time => "time",
        DataType::Timestamp => "timestamp",
        DataType::Timestamptz => "timestamptz",
        DataType::Interval => "interval",
        DataType::Bytea => "bytea",
        DataType::Json => "json",
        DataType::Jsonb => "jsonb",
        DataType::Array(_) => "anyarray",
        DataType::Unknown => "unknown",
    }
}
