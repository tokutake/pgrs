//! Plan tree and bound expressions (nodes/plannodes.h, nodes/primnodes.h).

use std::cell::RefCell;
use std::rc::Rc;

use crate::ast::{BinaryOp, JoinKind, SetOp, UnaryOp};
use crate::storage::catalog::Oid;
use crate::types::{DataType, Value};

pub type Row = Vec<Value>;

#[derive(Debug, Clone)]
pub struct ColInfo {
    pub table: Option<String>,
    pub name: String,
    pub ty: DataType,
    /// Not visible to unqualified references (e.g. merged USING columns).
    pub qualified_only: bool,
    /// Only visible to unqualified references.
    pub unqualified_only: bool,
    /// Underlying relation name when `table` is an alias for a table/CTE.
    pub relname: Option<String>,
}

impl ColInfo {
    pub fn new(table: Option<String>, name: impl Into<String>, ty: DataType) -> Self {
        ColInfo { table, name: name.into(), ty, qualified_only: false, unqualified_only: false, relname: None }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Scope {
    pub cols: Vec<ColInfo>,
    /// Column order for `*` expansion.
    pub star: Vec<usize>,
}

impl Scope {
    pub fn new(cols: Vec<ColInfo>) -> Self {
        let star = (0..cols.len()).collect();
        Scope { cols, star }
    }
}

#[derive(Debug)]
pub struct SubPlan {
    pub plan: Plan,
    /// ARRAY(subquery): collect the rows into one array value.
    pub as_array: bool,
    pub correlated: bool,
    pub cache: RefCell<Option<Rc<Vec<Row>>>>,
    /// For a correlated EXISTS whose correlation is only through equality
    /// conditions: run the subquery once without them and probe a hash set,
    /// like PostgreSQL's semi/anti join (or hashed SubPlan).
    pub hashed: Option<HashedExists>,
    /// Hash set for an uncorrelated `IN (subquery)`, built on first use.
    /// Once set it is only read, so parallel workers may probe it.
    pub in_set: std::sync::OnceLock<InSet>,
}

/// Search condition of an index range scan (single integer column).
#[derive(Debug)]
pub enum IndexRange {
    /// `col IN (e1, e2, ...)`
    List(Vec<BExpr>),
    /// `lo <= col <= hi` (either side may be open; strictness is rechecked)
    Bounds { lo: Option<BExpr>, hi: Option<BExpr> },
}

impl IndexRange {
    pub fn exprs(&self) -> Vec<&BExpr> {
        match self {
            IndexRange::List(l) => l.iter().collect(),
            IndexRange::Bounds { lo, hi } => lo.iter().chain(hi.iter()).collect(),
        }
    }
    pub fn exprs_mut(&mut self) -> Vec<&mut BExpr> {
        match self {
            IndexRange::List(l) => l.iter_mut().collect(),
            IndexRange::Bounds { lo, hi } => lo.iter_mut().chain(hi.iter_mut()).collect(),
        }
    }
}

/// Hashed form of an uncorrelated `IN (subquery)`: the subquery's values,
/// built once on first use (PostgreSQL's hashed SubPlan).
#[derive(Debug)]
pub struct InSet {
    /// The subquery's values (for the comparison fallback).
    pub vals: Vec<Value>,
    /// Keys of the non-null values when they are not all integers.
    pub set: std::collections::HashSet<crate::types::KeyPart>,
    /// The values when every non-null one is a `Value::Int`.
    pub ints: Option<std::collections::HashSet<i64, std::hash::BuildHasherDefault<IntHasher>>>,
    pub has_null: bool,
    /// Value class shared by every non-null value, or None when mixed.
    pub class: Option<u8>,
}

/// Hasher for exact `i64` keys (multiply and fold, no SipHash rounds).
#[derive(Default)]
pub struct IntHasher(u64);

impl std::hash::Hasher for IntHasher {
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0.rotate_left(8) ^ b as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        }
    }
    fn write_i64(&mut self, n: i64) {
        let h = (n as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        self.0 = h ^ (h >> 29);
    }
    fn finish(&self) -> u64 {
        self.0
    }
}

#[derive(Debug)]
pub struct HashedExists {
    /// Uncorrelated subquery producing the inner key values.
    pub plan: Plan,
    /// Outer key expressions, evaluated in the EXISTS expression's own scope.
    pub outer_keys: Vec<BExpr>,
    pub set: RefCell<Option<Rc<std::collections::HashSet<crate::types::HKey>>>>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AggFunc {
    Count,
    CountStar,
    Sum,
    Avg,
    Min,
    Max,
    BoolAnd,
    BoolOr,
    StringAgg,
}

#[derive(Debug)]
pub struct AggSpec {
    pub func: AggFunc,
    pub args: Vec<BExpr>,
    pub distinct: bool,
    pub ty: DataType,
    /// FILTER (WHERE ...) condition.
    pub filter: Option<BExpr>,
}

/// What a window call computes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum WinKind {
    RowNumber,
    Rank,
    DenseRank,
    PercentRank,
    CumeDist,
    Ntile,
    Lag,
    Lead,
    FirstValue,
    LastValue,
    NthValue,
    /// An aggregate used as a window function (uses `WinCall::agg`).
    Agg,
}

/// One window function call: results are appended to each input row.
#[derive(Debug)]
pub struct WinCall {
    pub kind: WinKind,
    pub args: Vec<BExpr>,
    pub agg: Option<AggSpec>,
    pub ty: DataType,
    pub partition: Vec<BExpr>,
    pub order: Vec<SortKey>,
    pub frame: Option<crate::ast::WindowFrame>,
}

/// Column indexes at or above this value are window-result placeholders
/// (`WIN_BASE + k` = k-th window call), fixed up once the width is known.
pub const WIN_BASE: usize = usize::MAX / 2;

#[derive(Debug)]
pub enum BExpr {
    Const(Value),
    /// A string literal whose type is not yet decided (text at run time).
    UnknownLit(String, Option<usize>),
    Col { depth: usize, idx: usize },
    Param(usize),
    Unary { op: UnaryOp, expr: Box<BExpr>, ty: DataType },
    Binary { op: BinaryOp, left: Box<BExpr>, right: Box<BExpr>, ty: DataType },
    IsNull { expr: Box<BExpr>, negated: bool },
    IsBool { expr: Box<BExpr>, value: Option<bool>, negated: bool },
    IsDistinct { left: Box<BExpr>, right: Box<BExpr>, negated: bool },
    InList { expr: Box<BExpr>, list: Vec<BExpr>, negated: bool },
    InSub { expr: Box<BExpr>, sub: Box<SubPlan>, negated: bool },
    Exists { sub: Box<SubPlan>, negated: bool },
    ScalarSub(Box<SubPlan>),
    AnyAll { op: BinaryOp, all: bool, expr: Box<BExpr>, sub: Box<SubPlan> },
    Like { expr: Box<BExpr>, pattern: Box<BExpr>, negated: bool, ci: bool },
    Case { operand: Option<Box<BExpr>>, whens: Vec<(BExpr, BExpr)>, else_expr: Option<Box<BExpr>> },
    Cast { expr: Box<BExpr>, ty: DataType },
    Func { name: String, args: Vec<BExpr>, ty: DataType },
}

impl BExpr {
    /// Does the expression reference any column of the current level?
    pub fn uses_level0(&self) -> bool {
        let mut found = false;
        self.walk_cols(0, &mut |d, _| {
            if d == 0 {
                found = true
            }
        });
        found
    }

    /// Visit columns referenced at relative `depth` from this expression,
    /// including inside correlated subplans (adjusting depth).
    pub fn walk_cols(&self, base: usize, f: &mut dyn FnMut(usize, usize)) {
        match self {
            BExpr::Const(_) | BExpr::UnknownLit(..) | BExpr::Param(_) => {}
            BExpr::Col { depth, idx } => {
                if *depth >= base {
                    f(depth - base, *idx)
                }
            }
            BExpr::Unary { expr, .. }
            | BExpr::IsNull { expr, .. }
            | BExpr::IsBool { expr, .. }
            | BExpr::Cast { expr, .. } => expr.walk_cols(base, f),
            BExpr::Binary { left, right, .. } | BExpr::IsDistinct { left, right, .. } => {
                left.walk_cols(base, f);
                right.walk_cols(base, f);
            }
            BExpr::InList { expr, list, .. } => {
                expr.walk_cols(base, f);
                for e in list {
                    e.walk_cols(base, f);
                }
            }
            BExpr::InSub { expr, sub, .. } | BExpr::AnyAll { expr, sub, .. } => {
                expr.walk_cols(base, f);
                sub.plan.walk_cols(base + 1, f);
            }
            BExpr::Exists { sub, .. } | BExpr::ScalarSub(sub) => {
                sub.plan.walk_cols(base + 1, f);
                if let Some(h) = &sub.hashed {
                    h.outer_keys.iter().for_each(|e| e.walk_cols(base, f));
                    h.plan.walk_cols(base + 1, f);
                }
            }
            BExpr::Like { expr, pattern, .. } => {
                expr.walk_cols(base, f);
                pattern.walk_cols(base, f);
            }
            BExpr::Case { operand, whens, else_expr } => {
                if let Some(o) = operand {
                    o.walk_cols(base, f);
                }
                for (a, b) in whens {
                    a.walk_cols(base, f);
                    b.walk_cols(base, f);
                }
                if let Some(e) = else_expr {
                    e.walk_cols(base, f);
                }
            }
            BExpr::Func { args, .. } => {
                for a in args {
                    a.walk_cols(base, f);
                }
            }
        }
    }

    /// Shift level-0 column indexes by `-offset` (used when pushing a
    /// predicate below a join).
    pub fn shift_cols(&mut self, offset: usize) {
        self.map_cols(0, &mut |idx| idx - offset);
    }

    pub fn map_cols(&mut self, base: usize, f: &mut dyn FnMut(usize) -> usize) {
        match self {
            BExpr::Const(_) | BExpr::UnknownLit(..) | BExpr::Param(_) => {}
            BExpr::Col { depth, idx } => {
                if *depth == base {
                    *idx = f(*idx)
                }
            }
            BExpr::Unary { expr, .. }
            | BExpr::IsNull { expr, .. }
            | BExpr::IsBool { expr, .. }
            | BExpr::Cast { expr, .. } => expr.map_cols(base, f),
            BExpr::Binary { left, right, .. } | BExpr::IsDistinct { left, right, .. } => {
                left.map_cols(base, f);
                right.map_cols(base, f);
            }
            BExpr::InList { expr, list, .. } => {
                expr.map_cols(base, f);
                for e in list {
                    e.map_cols(base, f);
                }
            }
            BExpr::InSub { expr, sub, .. } | BExpr::AnyAll { expr, sub, .. } => {
                expr.map_cols(base, f);
                sub.plan.map_cols(base + 1, f);
            }
            BExpr::Exists { sub, .. } | BExpr::ScalarSub(sub) => {
                sub.plan.map_cols(base + 1, f);
                if let Some(h) = &mut sub.hashed {
                    h.outer_keys.iter_mut().for_each(|e| e.map_cols(base, f));
                    h.plan.map_cols(base + 1, f);
                }
            }
            BExpr::Like { expr, pattern, .. } => {
                expr.map_cols(base, f);
                pattern.map_cols(base, f);
            }
            BExpr::Case { operand, whens, else_expr } => {
                if let Some(o) = operand {
                    o.map_cols(base, f);
                }
                for (a, b) in whens {
                    a.map_cols(base, f);
                    b.map_cols(base, f);
                }
                if let Some(e) = else_expr {
                    e.map_cols(base, f);
                }
            }
            BExpr::Func { args, .. } => {
                for a in args {
                    a.map_cols(base, f);
                }
            }
        }
    }

    /// Visit this expression and its subexpressions (not those inside subplans).
    pub fn visit<'e>(&'e self, f: &mut dyn FnMut(&'e BExpr)) {
        f(self);
        match self {
            BExpr::Const(_) | BExpr::UnknownLit(..) | BExpr::Param(_) | BExpr::Col { .. } | BExpr::Exists { .. } | BExpr::ScalarSub(_) => {}
            BExpr::Unary { expr, .. }
            | BExpr::IsNull { expr, .. }
            | BExpr::IsBool { expr, .. }
            | BExpr::Cast { expr, .. }
            | BExpr::InSub { expr, .. }
            | BExpr::AnyAll { expr, .. } => expr.visit(f),
            BExpr::Binary { left, right, .. } | BExpr::IsDistinct { left, right, .. } => {
                left.visit(f);
                right.visit(f);
            }
            BExpr::InList { expr, list, .. } => {
                expr.visit(f);
                list.iter().for_each(|e| e.visit(f));
            }
            BExpr::Like { expr, pattern, .. } => {
                expr.visit(f);
                pattern.visit(f);
            }
            BExpr::Case { operand, whens, else_expr } => {
                if let Some(o) = operand {
                    o.visit(f);
                }
                for (a, b) in whens {
                    a.visit(f);
                    b.visit(f);
                }
                if let Some(e) = else_expr {
                    e.visit(f);
                }
            }
            BExpr::Func { args, .. } => args.iter().for_each(|a| a.visit(f)),
        }
    }

    /// Does the expression call a volatile function, here or in a subplan?
    pub fn has_volatile(&self) -> bool {
        let mut found = false;
        self.visit(&mut |e| match e {
            BExpr::Func { name, .. } => found |= is_volatile(name),
            BExpr::InSub { sub, .. } | BExpr::AnyAll { sub, .. } | BExpr::Exists { sub, .. } | BExpr::ScalarSub(sub) => {
                found |= sub.plan.has_volatile() || sub.hashed.as_ref().is_some_and(|h| h.plan.has_volatile() || h.outer_keys.iter().any(|k| k.has_volatile()))
            }
            _ => {}
        });
        found
    }

    pub fn has_subplan(&self) -> bool {
        match self {
            BExpr::InSub { .. } | BExpr::Exists { .. } | BExpr::ScalarSub(_) | BExpr::AnyAll { .. } => true,
            BExpr::Const(_) | BExpr::UnknownLit(..) | BExpr::Param(_) | BExpr::Col { .. } => false,
            BExpr::Unary { expr, .. }
            | BExpr::IsNull { expr, .. }
            | BExpr::IsBool { expr, .. }
            | BExpr::Cast { expr, .. } => expr.has_subplan(),
            BExpr::Binary { left, right, .. } | BExpr::IsDistinct { left, right, .. } => {
                left.has_subplan() || right.has_subplan()
            }
            BExpr::InList { expr, list, .. } => expr.has_subplan() || list.iter().any(|e| e.has_subplan()),
            BExpr::Like { expr, pattern, .. } => expr.has_subplan() || pattern.has_subplan(),
            BExpr::Case { operand, whens, else_expr } => {
                operand.as_ref().is_some_and(|o| o.has_subplan())
                    || whens.iter().any(|(a, b)| a.has_subplan() || b.has_subplan())
                    || else_expr.as_ref().is_some_and(|e| e.has_subplan())
            }
            BExpr::Func { name, args, .. } => {
                is_volatile(name) || args.iter().any(|a| a.has_subplan())
            }
        }
    }
}

pub fn is_volatile(name: &str) -> bool {
    matches!(name, "random" | "nextval" | "setval" | "currval")
}

#[derive(Debug)]
pub struct SortKey {
    pub expr: BExpr,
    pub asc: bool,
    pub nulls_first: bool,
}

#[derive(Debug)]
pub enum Plan {
    /// A single empty row (SELECT without FROM).
    Result,
    SeqScan { oid: Oid, name: String, with_tid: bool },
    /// With `range` set, `key` is empty and the index is searched by an
    /// integer range or IN list instead; the rows come back in tid order
    /// (the order of a sequential scan) and the caller rechecks the
    /// predicates, so the search only has to return a superset.
    IndexScan { oid: Oid, name: String, index_no: usize, index_name: String, key: Vec<BExpr>, range: Option<IndexRange>, with_tid: bool },
    Values { rows: Vec<Vec<BExpr>> },
    /// A set-returning function in FROM (`generate_series`, `unnest`, ...).
    FunctionScan { name: String, args: Vec<BExpr>, ty: DataType },
    /// For each left row, run `right` with the left row visible as the
    /// enclosing row (LATERAL). `kind` is Inner or Left.
    LateralJoin { left: Box<Plan>, right: Box<Plan>, kind: JoinKind, cond: Option<BExpr>, lwidth: usize, rwidth: usize },
    /// Append one column per window call to every input row.
    Window { input: Box<Plan>, calls: Vec<WinCall> },
    CteScan { id: usize, name: String },
    Filter { input: Box<Plan>, pred: BExpr },
    Project { input: Box<Plan>, exprs: Vec<BExpr> },
    NestedLoop { left: Box<Plan>, right: Box<Plan>, kind: JoinKind, cond: Option<BExpr>, lwidth: usize, rwidth: usize },
    HashJoin {
        left: Box<Plan>,
        right: Box<Plan>,
        kind: JoinKind,
        lkeys: Vec<BExpr>,
        rkeys: Vec<BExpr>,
        extra: Option<BExpr>,
        lwidth: usize,
        rwidth: usize,
    },
    /// `hash`: group key types and estimated group count, used to emit
    /// groups in PostgreSQL's hash-table order.
    Aggregate { input: Box<Plan>, groups: Vec<BExpr>, aggs: Vec<AggSpec>, hash: Option<(Vec<DataType>, usize)> },
    Sort { input: Box<Plan>, keys: Vec<SortKey> },
    Limit { input: Box<Plan>, limit: Option<BExpr>, offset: Option<BExpr> },
    /// Keep the first row of each group of equal `key_cols` (DISTINCT [ON]).
    Distinct { input: Box<Plan>, key_cols: Vec<usize> },
    SetOp { op: SetOp, all: bool, left: Box<Plan>, right: Box<Plan> },
    /// Keep only the first `n` columns.
    Trim { input: Box<Plan>, n: usize },
    WithCte { ctes: Vec<(usize, String, Plan)>, body: Box<Plan> },
    /// WITH RECURSIVE: iterate `rec` over the work table until no new rows.
    RecursiveUnion { id: usize, nonrec: Box<Plan>, rec: Box<Plan>, all: bool },
    WorkTableScan { id: usize, name: String },
}

impl Plan {
    pub fn walk_cols(&self, base: usize, f: &mut dyn FnMut(usize, usize)) {
        self.for_each_expr(&mut |e| e.walk_cols(base, f));
        self.for_each_child(&mut |p| p.walk_cols(base, f));
    }

    /// Does any expression of the plan tree call a volatile function?
    pub fn has_volatile(&self) -> bool {
        let mut found = false;
        self.for_each_expr(&mut |e| found |= e.has_volatile());
        if let Plan::Aggregate { aggs, .. } = self {
            found |= aggs.iter().filter_map(|a| a.filter.as_ref()).any(|e| e.has_volatile());
        }
        self.for_each_child(&mut |p| found |= p.has_volatile());
        found
    }

    pub fn map_cols(&mut self, base: usize, f: &mut dyn FnMut(usize) -> usize) {
        self.for_each_expr_mut(&mut |e| e.map_cols(base, f));
        self.for_each_child_mut(&mut |p| p.map_cols(base, f));
    }

    fn for_each_child(&self, f: &mut dyn FnMut(&Plan)) {
        match self {
            Plan::Result | Plan::SeqScan { .. } | Plan::IndexScan { .. } | Plan::Values { .. } | Plan::FunctionScan { .. } | Plan::CteScan { .. } | Plan::WorkTableScan { .. } => {}
            Plan::RecursiveUnion { nonrec, rec, .. } => {
                f(nonrec);
                f(rec);
            }
            Plan::Window { input, .. } => f(input),
            Plan::LateralJoin { left, right, .. } => {
                f(left);
                f(right);
            }
            Plan::Filter { input, .. }
            | Plan::Project { input, .. }
            | Plan::Aggregate { input, .. }
            | Plan::Sort { input, .. }
            | Plan::Limit { input, .. }
            | Plan::Distinct { input, .. }
            | Plan::Trim { input, .. } => f(input),
            Plan::NestedLoop { left, right, .. } | Plan::HashJoin { left, right, .. } | Plan::SetOp { left, right, .. } => {
                f(left);
                f(right);
            }
            Plan::WithCte { ctes, body } => {
                for (_, _, p) in ctes {
                    f(p);
                }
                f(body);
            }
        }
    }

    fn for_each_child_mut(&mut self, f: &mut dyn FnMut(&mut Plan)) {
        match self {
            Plan::Result | Plan::SeqScan { .. } | Plan::IndexScan { .. } | Plan::Values { .. } | Plan::FunctionScan { .. } | Plan::CteScan { .. } | Plan::WorkTableScan { .. } => {}
            Plan::RecursiveUnion { nonrec, rec, .. } => {
                f(nonrec);
                f(rec);
            }
            Plan::Window { input, .. } => f(input),
            Plan::LateralJoin { left, right, .. } => {
                f(left);
                f(right);
            }
            Plan::Filter { input, .. }
            | Plan::Project { input, .. }
            | Plan::Aggregate { input, .. }
            | Plan::Sort { input, .. }
            | Plan::Limit { input, .. }
            | Plan::Distinct { input, .. }
            | Plan::Trim { input, .. } => f(input),
            Plan::NestedLoop { left, right, .. } | Plan::HashJoin { left, right, .. } | Plan::SetOp { left, right, .. } => {
                f(left);
                f(right);
            }
            Plan::WithCte { ctes, body } => {
                for (_, _, p) in ctes {
                    f(p);
                }
                f(body);
            }
        }
    }

    fn for_each_expr(&self, f: &mut dyn FnMut(&BExpr)) {
        match self {
            Plan::IndexScan { key, range, .. } => {
                key.iter().for_each(|e| f(e));
                range.iter().flat_map(|r| r.exprs()).for_each(|e| f(e));
            }
            Plan::Values { rows } => rows.iter().flatten().for_each(|e| f(e)),
            Plan::FunctionScan { args, .. } => args.iter().for_each(|e| f(e)),
            Plan::LateralJoin { cond, .. } => cond.iter().for_each(|e| f(e)),
            Plan::Window { calls, .. } => {
                for c in calls {
                    c.args.iter().for_each(|e| f(e));
                    c.partition.iter().for_each(|e| f(e));
                    c.order.iter().for_each(|k| f(&k.expr));
                    if let Some(a) = &c.agg {
                        a.args.iter().for_each(|e| f(e));
                        a.filter.iter().for_each(|e| f(e));
                    }
                }
            }
            Plan::Filter { pred, .. } => f(pred),
            Plan::Project { exprs, .. } => exprs.iter().for_each(|e| f(e)),
            Plan::NestedLoop { cond, .. } => cond.iter().for_each(|e| f(e)),
            Plan::HashJoin { lkeys, rkeys, extra, .. } => {
                lkeys.iter().chain(rkeys.iter()).chain(extra.iter()).for_each(|e| f(e))
            }
            Plan::Aggregate { groups, aggs, .. } => {
                groups.iter().for_each(|e| f(e));
                aggs.iter().flat_map(|a| a.args.iter()).for_each(|e| f(e));
            }
            Plan::Sort { keys, .. } => keys.iter().for_each(|k| f(&k.expr)),
            Plan::Limit { limit, offset, .. } => limit.iter().chain(offset.iter()).for_each(|e| f(e)),
            _ => {}
        }
    }

    fn for_each_expr_mut(&mut self, f: &mut dyn FnMut(&mut BExpr)) {
        match self {
            Plan::IndexScan { key, range, .. } => {
                key.iter_mut().for_each(|e| f(e));
                if let Some(r) = range {
                    r.exprs_mut().into_iter().for_each(|e| f(e));
                }
            }
            Plan::Values { rows } => rows.iter_mut().flatten().for_each(|e| f(e)),
            Plan::FunctionScan { args, .. } => args.iter_mut().for_each(|e| f(e)),
            Plan::LateralJoin { cond, .. } => cond.iter_mut().for_each(|e| f(e)),
            Plan::Window { calls, .. } => {
                for c in calls {
                    c.args.iter_mut().for_each(|e| f(e));
                    c.partition.iter_mut().for_each(|e| f(e));
                    c.order.iter_mut().for_each(|k| f(&mut k.expr));
                    if let Some(a) = &mut c.agg {
                        a.args.iter_mut().for_each(|e| f(e));
                        a.filter.iter_mut().for_each(|e| f(e));
                    }
                }
            }
            Plan::Filter { pred, .. } => f(pred),
            Plan::Project { exprs, .. } => exprs.iter_mut().for_each(|e| f(e)),
            Plan::NestedLoop { cond, .. } => cond.iter_mut().for_each(|e| f(e)),
            Plan::HashJoin { lkeys, rkeys, extra, .. } => {
                lkeys.iter_mut().chain(rkeys.iter_mut()).chain(extra.iter_mut()).for_each(|e| f(e))
            }
            Plan::Aggregate { groups, aggs, .. } => {
                groups.iter_mut().for_each(|e| f(e));
                aggs.iter_mut().flat_map(|a| a.args.iter_mut()).for_each(|e| f(e));
            }
            Plan::Sort { keys, .. } => keys.iter_mut().for_each(|k| f(&mut k.expr)),
            Plan::Limit { limit, offset, .. } => limit.iter_mut().chain(offset.iter_mut()).for_each(|e| f(e)),
            _ => {}
        }
    }

    /// EXPLAIN output, in the style of PostgreSQL's text format (without costs).
    pub fn explain(&self, out: &mut Vec<String>, indent: usize) {
        let pad = if indent == 0 { String::new() } else { format!("{}->  ", " ".repeat(indent * 6 - 6)) };
        let detail_pad = " ".repeat(if indent == 0 { 2 } else { indent * 6 });
        let child = |p: &Plan, out: &mut Vec<String>| p.explain(out, indent + 1);
        match self {
            Plan::Result => out.push(format!("{pad}Result")),
            Plan::SeqScan { name, .. } => out.push(format!("{pad}Seq Scan on {name}")),
            Plan::IndexScan { name, index_name, .. } => {
                out.push(format!("{pad}Index Scan using {index_name} on {name}"))
            }
            Plan::Values { rows } => out.push(format!("{pad}Values Scan ({} rows)", rows.len())),
            Plan::FunctionScan { name, .. } => out.push(format!("{pad}Function Scan on {name}")),
            Plan::LateralJoin { left, right, kind, .. } => {
                out.push(format!("{pad}Nested Loop{}", join_suffix(*kind)));
                child(left, out);
                child(right, out);
            }
            Plan::Window { input, .. } => {
                out.push(format!("{pad}WindowAgg"));
                child(input, out);
            }
            Plan::CteScan { name, .. } => out.push(format!("{pad}CTE Scan on {name}")),
            Plan::Filter { input, .. } => {
                // Fold filters into the node below, like PostgreSQL's "Filter:" line
                let mut sub = Vec::new();
                input.explain(&mut sub, indent);
                if let Some(first) = sub.first_mut() {
                    out.push(first.clone());
                    out.push(format!("{detail_pad}Filter: (...)"));
                    out.extend(sub.into_iter().skip(1));
                }
            }
            Plan::Project { input, .. } | Plan::Trim { input, .. } => input.explain(out, indent),
            Plan::NestedLoop { left, right, kind, .. } => {
                out.push(format!("{pad}Nested Loop{}", join_suffix(*kind)));
                child(left, out);
                child(right, out);
            }
            Plan::HashJoin { left, right, kind, .. } => {
                out.push(format!("{pad}Hash{} Join", join_suffix(*kind).replace(" Join", "")));
                child(left, out);
                let hpad = format!("{}->  ", " ".repeat(indent * 6));
                out.push(format!("{hpad}Hash"));
                right.explain(out, indent + 2);
            }
            Plan::Aggregate { input, groups, .. } => {
                out.push(format!("{pad}{}", if groups.is_empty() { "Aggregate" } else { "HashAggregate" }));
                child(input, out);
            }
            Plan::Sort { input, .. } => {
                out.push(format!("{pad}Sort"));
                child(input, out);
            }
            Plan::Limit { input, .. } => {
                out.push(format!("{pad}Limit"));
                child(input, out);
            }
            Plan::Distinct { input, .. } => {
                out.push(format!("{pad}Unique"));
                child(input, out);
            }
            Plan::SetOp { op, left, right, all } => {
                let name = match (op, all) {
                    (SetOp::Union, true) => "Append",
                    (SetOp::Union, false) => "HashAggregate (Union)",
                    (SetOp::Intersect, _) => "HashSetOp Intersect",
                    (SetOp::Except, _) => "HashSetOp Except",
                };
                out.push(format!("{pad}{name}"));
                child(left, out);
                child(right, out);
            }
            Plan::RecursiveUnion { nonrec, rec, .. } => {
                out.push(format!("{pad}Recursive Union"));
                child(nonrec, out);
                child(rec, out);
            }
            Plan::WorkTableScan { name, .. } => out.push(format!("{pad}WorkTable Scan on {name}")),
            Plan::WithCte { ctes, body } => {
                body.explain(out, indent);
                for (_, name, p) in ctes {
                    out.push(format!("{detail_pad}CTE {name}"));
                    p.explain(out, indent + 1);
                }
            }
        }
    }
}

fn join_suffix(k: JoinKind) -> &'static str {
    match k {
        JoinKind::Inner | JoinKind::Cross => "",
        JoinKind::Left => " Left Join",
        JoinKind::Right => " Right Join",
        JoinKind::Full => " Full Join",
    }
}
