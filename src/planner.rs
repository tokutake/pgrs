//! Semantic analysis + planning: turns the raw parse tree into a plan tree
//! (parser/analyze.c, parser/parse_*.c and optimizer/ in PostgreSQL).

use std::cell::RefCell;
use std::collections::HashMap;

use crate::ast::*;
use crate::error::{PgError, Result};
use crate::plan::*;
use crate::storage::catalog::TableDef;
use crate::storage::Storage;
use crate::types::{DataType, Value, NUMERIC};

mod ext;

#[derive(Debug, Clone)]
struct CteInfo {
    id: usize,
    cols: Vec<ColInfo>,
    /// the self-reference inside a recursive CTE (reads the work table)
    work: bool,
}

struct AggState {
    group_ast: Vec<Expr>,
    groups: Vec<BExpr>,
    group_types: Vec<DataType>,
    aggs: Vec<AggSpec>,
    agg_types: Vec<DataType>,
    agg_ast: Vec<Expr>,
    /// true while binding the argument of an aggregate
    in_agg_arg: bool,
}

struct WinState {
    calls: Vec<WinCall>,
    asts: Vec<Expr>,
    types: Vec<DataType>,
}

struct Level {
    scope: Scope,
    agg: Option<AggState>,
    win: Option<WinState>,
}

pub struct Planner<'a> {
    st: &'a Storage,
    levels: Vec<Level>,
    cte_frames: Vec<HashMap<String, CteInfo>>,
    next_cte_id: usize,
    /// For each subquery being bound: (level index of the subquery, correlated?)
    sub_frames: Vec<(usize, bool)>,
    pub param_types: Vec<DataType>,
    /// Output aliases of the current select list (for GROUP BY alias lookup).
    _dummy: (),
    /// Clause being bound, for "aggregate functions are not allowed in ...".
    expr_kind: Option<&'static str>,
    /// Keep unknown-type output columns unresolved (set-operation leaves,
    /// INSERT ... SELECT); consumed by the next plan_select.
    pub keep_unknown: bool,
    /// Every table this planner looked up: the statement locks them before
    /// it runs (see `Storage::lock_tables`).
    tables: std::cell::RefCell<Vec<crate::storage::catalog::Oid>>,
    /// Set when the plan may not be reused for a later execution: it holds
    /// per-execution state (subquery results), rows read at planning time
    /// (catalog views), or a choice made from the current data (index
    /// range selectivity).
    one_shot: std::cell::Cell<bool>,
    /// The parameters stand for constants lifted out of the query text
    /// (see `engine::shape`): a parameter where a literal would mean an
    /// output column position (ORDER BY 1, GROUP BY 1, DISTINCT ON (1))
    /// is refused, so the query is planned from its own text instead.
    pub lifted: bool,
}

pub struct PlannedQuery {
    pub plan: Plan,
    pub cols: Vec<ColInfo>,
}

fn is_agg_name(n: &str) -> bool {
    let n = n.strip_prefix("__filter__").unwrap_or(n);
    matches!(n, "count" | "sum" | "avg" | "min" | "max" | "bool_and" | "bool_or" | "every" | "string_agg")
}

/// Does an expression contain an aggregate call at this query level?
fn contains_agg(e: &Expr) -> bool {
    match e {
        Expr::Function { name, args, .. } => is_agg_name(name) || args.iter().any(contains_agg),
        Expr::Literal(..) | Expr::Column { .. } | Expr::Param(_) => false,
        Expr::Unary { expr, .. } | Expr::IsNull { expr, .. } | Expr::IsBool { expr, .. } | Expr::Cast { expr, .. } => {
            contains_agg(expr)
        }
        Expr::Binary { left, right, .. } | Expr::IsDistinctFrom { left, right, .. } => {
            contains_agg(left) || contains_agg(right)
        }
        Expr::Between { expr, low, high, .. } => contains_agg(expr) || contains_agg(low) || contains_agg(high),
        Expr::InList { expr, list, .. } => contains_agg(expr) || list.iter().any(contains_agg),
        Expr::InSubquery { expr, .. } => contains_agg(expr),
        Expr::Exists { .. } | Expr::ScalarSubquery(..) => false,
        Expr::Window { func, over, .. } => {
            let Expr::Function { args, .. } = func.as_ref() else { return false };
            args.iter().any(contains_agg)
                || over.partition_by.iter().any(contains_agg)
                || over.order_by.iter().any(|o| contains_agg(&o.expr))
        }
        Expr::Like { expr, pattern, .. } => contains_agg(expr) || contains_agg(pattern),
        Expr::Case { operand, whens, else_expr } => {
            operand.as_deref().is_some_and(contains_agg)
                || whens.iter().any(|(a, b)| contains_agg(a) || contains_agg(b))
                || else_expr.as_deref().is_some_and(contains_agg)
        }
    }
}

/// A lifted constant where the query's literal would be a position.
fn lifted_position() -> PgError {
    PgError::new("0A000", "constant in a position reference cannot be a parameter")
}

fn bin_and(op: BinaryOp, l: Expr, r: Expr, loc: Loc) -> Expr {
    Expr::Binary { op, left: Box::new(l), right: Box::new(r), loc }
}

fn type_mismatch(op: &str, l: DataType, r: DataType) -> PgError {
    PgError::new("42883", format!("operator does not exist: {} {} {}", l.name(), op, r.name()))
        .with_hint("No operator matches the given name and argument types. You might need to add explicit type casts.")
}

impl<'a> Planner<'a> {
    pub fn new(st: &'a Storage) -> Self {
        Planner {
            st,
            levels: Vec::new(),
            cte_frames: Vec::new(),
            next_cte_id: 0,
            sub_frames: Vec::new(),
            param_types: Vec::new(),
            _dummy: (),
            expr_kind: None,
            keep_unknown: false,
            tables: Default::default(),
            one_shot: Default::default(),
            lifted: false,
        }
    }

    pub fn table_def(&self, name: &str) -> Result<&'a TableDef> {
        let def = self
            .st
            .table(name)
            .ok_or_else(|| PgError::new("42P01", format!("relation \"{name}\" does not exist")))?;
        self.tables.borrow_mut().push(def.oid);
        Ok(def)
    }

    /// The tables looked up so far (with repeats).
    /// Whether the plan may be cached and executed again as long as the
    /// catalog does not change (see `one_shot`).
    pub fn reusable(&self) -> bool {
        !self.one_shot.get()
    }

    pub fn used_tables(&self) -> Vec<crate::storage::catalog::Oid> {
        self.tables.borrow().clone()
    }

    // ------------------------------------------------------------ scopes

    pub fn push_scope(&mut self, scope: Scope) {
        self.levels.push(Level { scope, agg: None, win: None });
    }

    pub fn pop_scope(&mut self) {
        self.levels.pop();
    }

    fn resolve_in_scope(scope: &Scope, table: Option<&str>, name: &str) -> Result<Option<usize>> {
        let mut found = None;
        for (i, c) in scope.cols.iter().enumerate() {
            let ok = match table {
                Some(t) => !c.unqualified_only && c.table.as_deref() == Some(t) && c.name == name,
                None => !c.qualified_only && c.name == name,
            };
            if ok {
                if found.is_some() {
                    return Err(PgError::new("42702", format!("column reference \"{name}\" is ambiguous")));
                }
                found = Some(i);
            }
        }
        Ok(found)
    }

    fn resolve_column(&mut self, table: Option<&str>, name: &str) -> Result<(BExpr, DataType)> {
        let n = self.levels.len();
        for li in (0..n).rev() {
            let level = &self.levels[li];
            let in_agg_arg = level.agg.as_ref().is_some_and(|a| a.in_agg_arg);
            let idx = Self::resolve_in_scope(&level.scope, table, name)?;
            let Some(idx) = idx else {
                if let Some(t) = table {
                    // table exists at this level but not column?
                    if level.scope.cols.iter().any(|c| c.table.as_deref() == Some(t)) {
                        let mut err = PgError::new("42703", format!("column {t}.{name} does not exist"));
                        if let Some(h) = self.fuzzy_column_hint(table, name) {
                            err = err.with_hint(h);
                        }
                        return Err(err);
                    }
                }
                continue;
            };
            let ty = level.scope.cols[idx].ty;
            let depth = n - 1 - li;
            // mark enclosing subqueries as correlated
            for f in self.sub_frames.iter_mut() {
                if f.0 > li {
                    f.1 = true;
                }
            }
            if let (Some(agg), false) = (&level.agg, in_agg_arg) {
                // after aggregation: the column must be a grouping column
                for (gi, g) in agg.groups.iter().enumerate() {
                    if let BExpr::Col { depth: 0, idx: gidx } = g {
                        if *gidx == idx {
                            return Ok((BExpr::Col { depth, idx: gi }, agg.group_types[gi]));
                        }
                    }
                }
                let qual = match &level.scope.cols[idx].table {
                    Some(t) => format!("{t}.{name}"),
                    None => name.to_string(),
                };
                return Err(PgError::new(
                    "42803",
                    format!("column \"{qual}\" must appear in the GROUP BY clause or be used in an aggregate function"),
                ));
            }
            return Ok((BExpr::Col { depth, idx }, ty));
        }
        let full = match table {
            Some(t) => {
                if !self.levels.iter().any(|l| l.scope.cols.iter().any(|c| c.table.as_deref() == Some(t))) {
                    // referenced by its real name although it has an alias?
                    let aliased = self.levels.iter().rev().find_map(|l| {
                        l.scope.cols.iter().find(|c| c.relname.as_deref() == Some(t) && c.table.as_deref() != Some(t)).and_then(|c| c.table.clone())
                    });
                    if let Some(alias) = aliased {
                        return Err(PgError::new("42P01", format!("invalid reference to FROM-clause entry for table \"{t}\""))
                            .with_hint(format!("Perhaps you meant to reference the table alias \"{alias}\".")));
                    }
                    return Err(PgError::new(
                        "42P01",
                        format!("missing FROM-clause entry for table \"{t}\""),
                    ));
                }
                format!("{t}.{name}")
            }
            None => name.to_string(),
        };
        let mut err = PgError::new("42703", format!("column \"{full}\" does not exist"));
        if table.is_some() {
            err.message = format!("column {full} does not exist");
        }
        if let Some(h) = self.fuzzy_column_hint(table, name) {
            err = err.with_hint(h);
        }
        Err(err)
    }

    /// errorMissingColumn(): suggest columns within a small edit distance.
    fn fuzzy_column_hint(&self, table: Option<&str>, name: &str) -> Option<String> {
        const MAX_FUZZY_DISTANCE: usize = 3;
        let mut best = MAX_FUZZY_DISTANCE + 1;
        let mut found: Vec<(String, String)> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for level in self.levels.iter().rev() {
            for c in &level.scope.cols {
                let Some(alias) = &c.table else { continue };
                if c.unqualified_only || !seen.insert((alias.clone(), c.name.clone())) {
                    continue;
                }
                let penalty = match table {
                    Some(t) if t != alias => levenshtein(t, alias),
                    _ => 0,
                };
                if penalty > MAX_FUZZY_DISTANCE {
                    continue;
                }
                let d = levenshtein(&c.name, name);
                if d > name.chars().count() / 2 {
                    continue;
                }
                let d = d + penalty;
                if d < best {
                    best = d;
                    found = vec![(alias.clone(), c.name.clone())];
                } else if d == best && !found.is_empty() {
                    if found.len() >= 2 {
                        found.clear();
                        best = d.saturating_sub(1);
                    } else {
                        found.push((alias.clone(), c.name.clone()));
                    }
                }
            }
        }
        match found.as_slice() {
            [(t, c)] => Some(format!("Perhaps you meant to reference the column \"{t}.{c}\".")),
            [(t1, c1), (t2, c2)] => Some(format!(
                "Perhaps you meant to reference the column \"{t1}.{c1}\" or the column \"{t2}.{c2}\"."
            )),
            _ => None,
        }
    }

    // ------------------------------------------------------------ expressions

    pub fn bind_expr(&mut self, e: &Expr) -> Result<(BExpr, DataType)> {
        self.bind_expr_inner(e).map_err(|err| err.at_loc(expr_loc(e)))
    }

    fn bind_expr_inner(&mut self, e: &Expr) -> Result<(BExpr, DataType)> {
        // Whole-expression match against GROUP BY expressions.
        if let Some(level) = self.levels.last() {
            if let Some(agg) = &level.agg {
                if !agg.in_agg_arg {
                    if let Some(gi) = agg.group_ast.iter().position(|g| g == e) {
                        if !matches!(e, Expr::Literal(..)) {
                            return Ok((BExpr::Col { depth: 0, idx: gi }, agg.group_types[gi]));
                        }
                    }
                }
            }
        }
        match e {
            Expr::Cast { expr: inner, ty: DataType::Unknown, .. } if matches!(inner.as_ref(), Expr::Literal(Value::Text(_), _)) => {
                let Expr::Literal(Value::Text(t), loc) = inner.as_ref() else { unreachable!() };
                Ok((BExpr::UnknownLit(t.clone(), loc.0), DataType::Unknown))
            }
            Expr::Literal(v, _) => {
                let ty = match v {
                    Value::Null => DataType::Unknown,
                    Value::Bool(_) => DataType::Bool,
                    Value::Int(i) => {
                        if i32::try_from(*i).is_ok() {
                            DataType::Int4
                        } else {
                            DataType::Int8
                        }
                    }
                    Value::Float(_) => DataType::Float8,
                    Value::Numeric(..) => NUMERIC,
                    Value::Text(_) => DataType::Unknown,
                    Value::Interval(_) => DataType::Interval,
                    Value::Bytes(_) => DataType::Bytea,
                    Value::Array(_) => DataType::Unknown,
                };
                Ok((BExpr::Const(v.clone()), ty))
            }
            Expr::Column { table, name, .. } => self.resolve_column(table.as_deref(), name),
            Expr::Param(n) => {
                let i = *n as usize;
                if i == 0 {
                    return Err(PgError::new("42P02", "there is no parameter $0"));
                }
                if self.param_types.len() < i {
                    self.param_types.resize(i, DataType::Unknown);
                }
                Ok((BExpr::Param(i - 1), self.param_types[i - 1]))
            }
            Expr::Unary { op, expr, .. } => {
                let (b, ty) = self.bind_expr(expr)?;
                match op {
                    UnaryOp::Not => {
                        let b = self.coerce(b, ty, DataType::Bool, "NOT")?;
                        Ok((BExpr::Unary { op: *op, expr: Box::new(b), ty: DataType::Bool }, DataType::Bool))
                    }
                    _ if ty == DataType::Interval => {
                        if matches!(op, UnaryOp::Neg) {
                            Ok((BExpr::Func { name: "__iv_neg__".into(), args: vec![b], ty }, ty))
                        } else {
                            Ok((b, ty))
                        }
                    }
                    _ => {
                        let (b, ty) = if ty == DataType::Unknown {
                            (self.cast_unknown(b, NUMERIC)?, NUMERIC)
                        } else {
                            (b, ty)
                        };
                        if !ty.is_numeric() {
                            return Err(PgError::new(
                                "42883",
                                format!("operator does not exist: - {}", ty.name()),
                            ));
                        }
                        Ok((BExpr::Unary { op: *op, expr: Box::new(b), ty }, ty))
                    }
                }
            }
            Expr::Binary { op, left, right, .. } => self.bind_binary(*op, left, right),
            Expr::IsNull { expr, negated } => {
                let (b, _) = self.bind_expr(expr)?;
                Ok((BExpr::IsNull { expr: Box::new(b), negated: *negated }, DataType::Bool))
            }
            Expr::IsBool { expr, value, negated } => {
                let (b, ty) = self.bind_expr(expr)?;
                let b = self.coerce(b, ty, DataType::Bool, "IS")?;
                Ok((BExpr::IsBool { expr: Box::new(b), value: *value, negated: *negated }, DataType::Bool))
            }
            Expr::IsDistinctFrom { left, right, negated } => {
                let (l, r, _) = self.bind_comparable(left, right, "=")?;
                Ok((BExpr::IsDistinct { left: Box::new(l), right: Box::new(r), negated: *negated }, DataType::Bool))
            }
            Expr::Between { expr, low, high, negated } => {
                let n = Loc::none();
                let ge = Expr::Binary { op: BinaryOp::GtEq, left: expr.clone(), right: low.clone(), loc: n };
                let le = Expr::Binary { op: BinaryOp::LtEq, left: expr.clone(), right: high.clone(), loc: n };
                let and = Expr::Binary { op: BinaryOp::And, left: Box::new(ge), right: Box::new(le), loc: n };
                let e = if *negated { Expr::Unary { op: UnaryOp::Not, expr: Box::new(and), loc: n } } else { and };
                self.bind_expr(&e)
            }
            Expr::InList { expr, list, negated } => {
                let (mut b, mut ty) = self.bind_expr(expr)?;
                let mut items = Vec::new();
                for it in list {
                    items.push(self.bind_expr(it)?);
                }
                // resolve common type
                let mut common = ty;
                for (_, t) in &items {
                    common = DataType::common(common, *t).ok_or_else(|| type_mismatch("=", ty, *t))?;
                }
                if common == DataType::Unknown {
                    common = DataType::Text;
                }
                if ty != common {
                    b = self.coerce(b, ty, common, "=")?;
                    ty = common;
                }
                let _ = ty;
                let mut out = Vec::new();
                for (ib, it) in items {
                    out.push(self.coerce(ib, it, common, "=")?);
                }
                Ok((BExpr::InList { expr: Box::new(b), list: out, negated: *negated }, DataType::Bool))
            }
            Expr::InSubquery { expr, query, negated, .. } => {
                let (b, ty) = self.bind_expr(expr)?;
                let (sub, cols) = self.bind_subquery(query)?;
                if cols.len() != 1 {
                    return Err(PgError::new("42601", "subquery has too many columns"));
                }
                let b = if ty == DataType::Unknown { self.cast_unknown(b, cols[0].ty)? } else { b };
                if DataType::common(ty, cols[0].ty).is_none() {
                    return Err(type_mismatch("=", ty, cols[0].ty));
                }
                Ok((BExpr::InSub { expr: Box::new(b), sub: Box::new(sub), negated: *negated }, DataType::Bool))
            }
            Expr::Exists { query, negated, .. } => {
                let (mut sub, _) = self.bind_subquery(query)?;
                if sub.correlated {
                    decorrelate_exists(&mut sub);
                }
                Ok((BExpr::Exists { sub: Box::new(sub), negated: *negated }, DataType::Bool))
            }
            Expr::Function { name, args, .. } if name == "__array_subquery__" => {
                let Expr::ScalarSubquery(q, _) = &args[0] else { unreachable!() };
                let (mut sub, cols) = self.bind_subquery(q)?;
                if cols.len() != 1 {
                    return Err(PgError::new("42601", "subquery must return only one column"));
                }
                let ae = crate::types::ArrElem::from_data_type(cols[0].ty).ok_or_else(|| PgError::new("42704", "could not find array type for data type"))?;
                sub.as_array = true;
                Ok((BExpr::ScalarSub(Box::new(sub)), DataType::Array(ae)))
            }
            Expr::ScalarSubquery(q, _) => {
                let (sub, cols) = self.bind_subquery(q)?;
                if cols.len() != 1 {
                    return Err(PgError::new("42601", "subquery must return only one column"));
                }
                Ok((BExpr::ScalarSub(Box::new(sub)), cols[0].ty))
            }
            Expr::Like { expr, pattern, negated, case_insensitive } => {
                let (b, ty) = self.bind_expr(expr)?;
                let (p, pty) = self.bind_expr(pattern)?;
                let b = self.coerce(b, ty, DataType::Text, "~~")?;
                let p = self.coerce(p, pty, DataType::Text, "~~")?;
                Ok((
                    BExpr::Like { expr: Box::new(b), pattern: Box::new(p), negated: *negated, ci: *case_insensitive },
                    DataType::Bool,
                ))
            }
            Expr::Case { operand, whens, else_expr } => self.bind_case(operand.as_deref(), whens, else_expr.as_deref()),
            Expr::Cast { expr, ty, .. } => {
                let (b, from) = self.bind_expr(expr)?;
                if let BExpr::UnknownLit(..) = &b {
                    if *ty == DataType::Unknown {
                        return Ok((b, DataType::Unknown));
                    }
                    let c = self.cast_unknown(b, *ty)?;
                    let c = if ty.without_typmod() != *ty { BExpr::Cast { expr: Box::new(c), ty: *ty } } else { c };
                    return Ok((c, *ty));
                }
                if *ty == DataType::Unknown {
                    // bare string literal: stays "unknown" until context decides
                    return Ok((b, if from == DataType::Unknown { DataType::Unknown } else { from }));
                }
                if let BExpr::Param(i) = &b {
                    if self.param_types[*i] == DataType::Unknown {
                        self.param_types[*i] = *ty;
                    }
                }
                if ext::is_special(from) || ext::is_special(*ty) {
                    let c = self.cast_expr(b, from, *ty)?;
                    return Ok((c, *ty));
                }
                check_castable(from, *ty)?;
                let b = if matches!(from, DataType::Char(_)) && matches!(ty, DataType::Text | DataType::Varchar(_)) { bpchar_trim(b) } else { b };
                // float4 -> numeric keeps 6 significant digits (float4_numeric)
                let b = if from == DataType::Float4 && matches!(ty, DataType::Numeric(_)) {
                    BExpr::Func { name: "__float4_numeric__".into(), args: vec![b], ty: NUMERIC }
                } else {
                    b
                };
                Ok((BExpr::Cast { expr: Box::new(b), ty: *ty }, *ty))
            }
            Expr::Function { name, args, .. } if name.starts_with("__any__") || name.starts_with("__all__") => {
                let all = name.starts_with("__all__");
                let opname = &name[7..];
                let op = match opname {
                    "=" => BinaryOp::Eq,
                    "<>" | "!=" => BinaryOp::NotEq,
                    "<" => BinaryOp::Lt,
                    "<=" => BinaryOp::LtEq,
                    ">" => BinaryOp::Gt,
                    ">=" => BinaryOp::GtEq,
                    _ => return Err(PgError::syntax("bad ANY/ALL operator")),
                };
                let (b, ty) = self.bind_expr(&args[0])?;
                let Expr::ScalarSubquery(q, _) = &args[1] else { unreachable!() };
                let (sub, cols) = self.bind_subquery(q)?;
                if cols.len() != 1 {
                    return Err(PgError::new("42601", "subquery has too many columns"));
                }
                if DataType::common(ty, cols[0].ty).is_none() {
                    return Err(type_mismatch(opname, ty, cols[0].ty));
                }
                let b = if ty == DataType::Unknown { self.cast_unknown(b, cols[0].ty)? } else { b };
                Ok((BExpr::AnyAll { op, all, expr: Box::new(b), sub: Box::new(sub) }, DataType::Bool))
            }
            Expr::Function { name, args, distinct, star, .. } => self.bind_function(e, name, args, *distinct, *star),
            Expr::Window { func, over, .. } => self.bind_window(e, func, over),
        }
    }

    fn bind_window(&mut self, whole: &Expr, func: &Expr, over: &WindowSpec) -> Result<(BExpr, DataType)> {
        let li = self.levels.len() - 1;
        if self.levels[li].win.is_none() {
            return Err(PgError::new("42P20", format!("window functions are not allowed in {}", self.expr_kind.unwrap_or("this context"))));
        }
        if let Some(k) = self.levels[li].win.as_ref().unwrap().asts.iter().position(|a| a == whole) {
            let t = self.levels[li].win.as_ref().unwrap().types[k];
            return Ok((BExpr::Col { depth: 0, idx: WIN_BASE + k }, t));
        }
        let Expr::Function { name, args, distinct, star, .. } = func else {
            return Err(PgError::syntax("OVER requires a function call"));
        };
        let (name, filter) = match name.strip_prefix("__filter__") {
            Some(n) => (n.to_string(), args.last()),
            None => (name.clone(), None),
        };
        let args: &[Expr] = if filter.is_some() { &args[..args.len() - 1] } else { args };
        let mut bargs = Vec::new();
        for a in args {
            bargs.push(self.bind_expr(a)?);
        }
        let mut partition = Vec::new();
        for p in &over.partition_by {
            let (b, t) = self.bind_expr(p)?;
            partition.push(if t == DataType::Unknown { self.cast_unknown(b, DataType::Text)? } else { b });
        }
        let mut order = Vec::new();
        for o in &over.order_by {
            let (b, t) = self.bind_expr(&o.expr)?;
            let b = if t == DataType::Unknown { self.cast_unknown(b, DataType::Text)? } else { b };
            order.push(SortKey { expr: b, asc: o.asc, nulls_first: o.nulls_first.unwrap_or(!o.asc) });
        }
        let nargs = bargs.len();
        let bad = || {
            let names: Vec<String> = bargs.iter().map(|(_, t)| t.name()).collect();
            PgError::new("42883", format!("function {name}({}) does not exist", names.join(", ")))
                .with_hint("No function matches the given name and argument types. You might need to add explicit type casts.")
        };
        let int4 = DataType::Int4;
        let (kind, ty): (WinKind, DataType) = match (name.as_str(), nargs) {
            ("row_number", 0) => (WinKind::RowNumber, DataType::Int8),
            ("rank", 0) => (WinKind::Rank, DataType::Int8),
            ("dense_rank", 0) => (WinKind::DenseRank, DataType::Int8),
            ("percent_rank", 0) => (WinKind::PercentRank, DataType::Float8),
            ("cume_dist", 0) => (WinKind::CumeDist, DataType::Float8),
            ("ntile", 1) => (WinKind::Ntile, int4),
            ("lag" | "lead", 1..=3) => (if name == "lag" { WinKind::Lag } else { WinKind::Lead }, bargs[0].1),
            ("first_value", 1) => (WinKind::FirstValue, bargs[0].1),
            ("last_value", 1) => (WinKind::LastValue, bargs[0].1),
            ("nth_value", 2) => (WinKind::NthValue, bargs[0].1),
            _ => (WinKind::Agg, DataType::Unknown),
        };
        if kind != WinKind::Agg && (*distinct || *star || filter.is_some()) {
            return Err(PgError::new("0A000", format!("DISTINCT/FILTER/* is not implemented for window function {name}")));
        }
        let mut call = WinCall { kind, args: Vec::new(), agg: None, ty, partition, order, frame: over.frame.clone() };
        let mut out_ty = ty;
        if kind == WinKind::Agg {
            if !is_agg_name(&name) {
                return Err(bad());
            }
            let fb = match filter {
                Some(c) => {
                    let (b, t) = self.bind_expr(c)?;
                    Some(self.coerce(b, t, DataType::Bool, "FILTER")?)
                }
                None => None,
            };
            let (func, aty, bargs2) = self.resolve_agg(&name, *star, bargs)?;
            out_ty = aty;
            call.agg = Some(AggSpec { func, args: bargs2.into_iter().map(|(b, _)| b).collect(), distinct: *distinct, ty: aty, filter: fb });
            call.ty = aty;
        } else {
            let mut bs = Vec::new();
            for (i, (b, t)) in bargs.into_iter().enumerate() {
                let want = match (kind, i) {
                    (WinKind::Ntile, _) | (WinKind::Lag | WinKind::Lead, 1) | (WinKind::NthValue, 1) => Some(int4),
                    (WinKind::Lag | WinKind::Lead, 2) => Some(ty),
                    _ => None,
                };
                let b = match want {
                    Some(w) if w != t => self.coerce(b, t, w, "window function")?,
                    _ => b,
                };
                bs.push(b);
            }
            call.args = bs;
            if out_ty == DataType::Unknown {
                out_ty = DataType::Text;
                call.ty = out_ty;
            }
        }
        let w = self.levels[li].win.as_mut().unwrap();
        w.calls.push(call);
        w.asts.push(whole.clone());
        w.types.push(out_ty);
        Ok((BExpr::Col { depth: 0, idx: WIN_BASE + w.calls.len() - 1 }, out_ty))
    }

    /// Coerce an unknown-typed expression. String literals are converted
    /// right away (as PostgreSQL does), reporting errors at the literal.
    pub fn cast_unknown(&mut self, b: BExpr, ty: DataType) -> Result<BExpr> {
        if let BExpr::Param(i) = &b {
            if self.param_types[*i] == DataType::Unknown {
                self.param_types[*i] = ty;
            }
        }
        if ty == DataType::Unknown {
            return Ok(b);
        }
        if let BExpr::UnknownLit(text, loc) = b {
            // The input function runs without the typmod; length/precision
            // coercion happens afterwards (and reports no position).
            let base = ty.without_typmod();
            let v = Value::Text(text).cast(base).map_err(|e| match loc {
                Some(p) => e.at(p),
                None => e,
            })?;
            return Ok(BExpr::Const(v));
        }
        Ok(BExpr::Cast { expr: Box::new(b), ty })
    }

    /// Implicit coercion of an expression to `to`.
    fn coerce(&mut self, b: BExpr, from: DataType, to: DataType, op: &str) -> Result<BExpr> {
        if from == to {
            return Ok(b);
        }
        if from == DataType::Unknown {
            return self.cast_unknown(b, to);
        }
        let ok = (from.is_numeric() && to.is_numeric()) || (from.is_string() && to.is_string());
        if ok && matches!(from, DataType::Char(_)) && !matches!(to, DataType::Char(_)) {
            return Ok(BExpr::Cast { expr: Box::new(bpchar_trim(b)), ty: to });
        }
        if !ok {
            if to == DataType::Bool {
                return Err(PgError::new(
                    "42804",
                    format!("argument of {op} must be type boolean, not type {}", from.name()),
                ));
            }
            return Err(type_mismatch(op, from, to));
        }
        Ok(BExpr::Cast { expr: Box::new(b), ty: to })
    }

    fn bind_comparable(&mut self, left: &Expr, right: &Expr, op: &str) -> Result<(BExpr, BExpr, DataType)> {
        let (l, lt) = self.bind_expr(left)?;
        let (r, rt) = self.bind_expr(right)?;
        if lt != rt && lt != DataType::Unknown && rt != DataType::Unknown && (ext::is_special(lt) || ext::is_special(rt)) {
            let common = DataType::common(lt, rt).ok_or_else(|| type_mismatch(op, lt, rt))?;
            let l = self.cast_expr(l, lt, common)?;
            let r = self.cast_expr(r, rt, common)?;
            return Ok((l, r, common));
        }
        let common = match (lt, rt) {
            (DataType::Unknown, DataType::Unknown) => DataType::Text,
            _ => DataType::common(lt, rt).ok_or_else(|| type_mismatch(op, lt, rt))?,
        };
        // Avoid needless casts between numeric types: comparisons work across them.
        let l = if lt == DataType::Unknown || (lt.is_string() && rt.is_string()) {
            self.coerce(l, lt, common, op)?
        } else {
            l
        };
        let r = if rt == DataType::Unknown || (lt.is_string() && rt.is_string()) {
            self.coerce(r, rt, common, op)?
        } else {
            r
        };
        if matches!(common, DataType::Char(_)) {
            return Ok((bpchar_trim(l), bpchar_trim(r), common));
        }
        Ok((l, r, common))
    }

    fn bind_binary(&mut self, op: BinaryOp, left: &Expr, right: &Expr) -> Result<(BExpr, DataType)> {
        use BinaryOp::*;
        // row comparison: (a, b) < (c, d) expands element-wise
        if let (Expr::Function { name: ln, args: la, loc, .. }, Expr::Function { name: rn, args: ra, .. }) = (left, right) {
            if ln == "__row__" && rn == "__row__" && matches!(op, Eq | NotEq | Lt | LtEq | Gt | GtEq) {
                if la.len() != ra.len() {
                    return Err(PgError::new("42601", "unequal number of entries in row expressions"));
                }
                let bin = |o: BinaryOp, a: &Expr, b: &Expr| Expr::Binary { op: o, left: Box::new(a.clone()), right: Box::new(b.clone()), loc: *loc };
                let e = match op {
                    Eq => la.iter().zip(ra).map(|(a, b)| bin(Eq, a, b)).reduce(|x, y| bin_and(And, x, y, *loc)).unwrap(),
                    NotEq => la.iter().zip(ra).map(|(a, b)| bin(NotEq, a, b)).reduce(|x, y| bin_and(Or, x, y, *loc)).unwrap(),
                    _ => {
                        // lexicographic; the last element uses the full operator
                        let strict = if matches!(op, Lt | LtEq) { Lt } else { Gt };
                        let n = la.len();
                        let mut acc = bin(op, &la[n - 1], &ra[n - 1]);
                        for k in (0..n - 1).rev() {
                            let eq = bin(Eq, &la[k], &ra[k]);
                            acc = bin_and(Or, bin(strict, &la[k], &ra[k]), bin_and(And, eq, acc, *loc), *loc);
                        }
                        acc
                    }
                };
                return self.bind_expr(&e);
            }
        }
        match op {
            And | Or => {
                let (l, lt) = self.bind_expr(left)?;
                let (r, rt) = self.bind_expr(right)?;
                let name = if op == And { "AND" } else { "OR" };
                let l = self.coerce(l, lt, DataType::Bool, name).map_err(|e| e.at_loc(left.start_loc()))?;
                let r = self.coerce(r, rt, DataType::Bool, name).map_err(|e| e.at_loc(right.start_loc()))?;
                Ok((BExpr::Binary { op, left: Box::new(l), right: Box::new(r), ty: DataType::Bool }, DataType::Bool))
            }
            Eq | NotEq | Lt | LtEq | Gt | GtEq => {
                let (l, r, _) = self.bind_comparable(left, right, op.symbol())?;
                Ok((BExpr::Binary { op, left: Box::new(l), right: Box::new(r), ty: DataType::Bool }, DataType::Bool))
            }
            Concat => {
                let (l, lt) = self.bind_expr(left)?;
                let (r, rt) = self.bind_expr(right)?;
                if ext::is_special(lt) || ext::is_special(rt) {
                    return self.ext_binop("||", l, lt, r, rt);
                }
                if !lt.is_string() && !rt.is_string() && lt != DataType::Unknown && rt != DataType::Unknown {
                    return Err(type_mismatch("||", lt, rt));
                }
                let l = if lt == DataType::Unknown { self.cast_unknown(l, DataType::Text)? } else { l };
                let r = if rt == DataType::Unknown { self.cast_unknown(r, DataType::Text)? } else { r };
                let l = if matches!(lt, DataType::Char(_)) { bpchar_trim(l) } else { l };
                let r = if matches!(rt, DataType::Char(_)) { bpchar_trim(r) } else { r };
                Ok((BExpr::Binary { op, left: Box::new(l), right: Box::new(r), ty: DataType::Text }, DataType::Text))
            }
            Add | Sub | Mul | Div | Mod | Pow => {
                let (l, lt) = self.bind_expr(left)?;
                let (r, rt) = self.bind_expr(right)?;
                if ext::is_special(lt) || ext::is_special(rt) {
                    return self.ext_binop(op.symbol(), l, lt, r, rt);
                }
                let (lt2, rt2) = match (lt, rt) {
                    (DataType::Unknown, DataType::Unknown) => (NUMERIC, NUMERIC),
                    (DataType::Unknown, t) => (t, t),
                    (t, DataType::Unknown) => (t, t),
                    (a, b) => (a, b),
                };
                if !lt2.is_numeric() || !rt2.is_numeric() {
                    return Err(type_mismatch(op.symbol(), lt, rt));
                }
                let l = if lt == DataType::Unknown { self.cast_unknown(l, lt2)? } else { l };
                let r = if rt == DataType::Unknown { self.cast_unknown(r, rt2)? } else { r };
                let mut ty = DataType::common(lt2, rt2).unwrap();
                if ty == DataType::Int2 {
                    ty = DataType::Int2;
                }
                if let DataType::Numeric(_) = ty {
                    ty = NUMERIC;
                }
                if op == Pow {
                    ty = if matches!(ty, DataType::Numeric(_)) { NUMERIC } else { DataType::Float8 };
                }
                if ty == DataType::Float4 {
                    ty = if lt2 == DataType::Float4 && rt2 == DataType::Float4 { DataType::Float4 } else { DataType::Float8 };
                }
                Ok((BExpr::Binary { op, left: Box::new(l), right: Box::new(r), ty }, ty))
            }
        }
    }

    fn bind_case(&mut self, operand: Option<&Expr>, whens: &[(Expr, Expr)], else_expr: Option<&Expr>) -> Result<(BExpr, DataType)> {
        let op = match operand {
            Some(o) => Some(self.bind_expr(o)?),
            None => None,
        };
        let mut conds = Vec::new();
        let mut results = Vec::new();
        for (c, r) in whens {
            let (cb, ct) = self.bind_expr(c)?;
            let cb = match &op {
                Some((_, ot)) => {
                    // compare operand = c; operand is re-evaluated per WHEN
                    let common = DataType::common(*ot, ct).ok_or_else(|| type_mismatch("=", *ot, ct))?;
                    let common = if common == DataType::Unknown { DataType::Text } else { common };
                    if ct == DataType::Unknown || (ct.is_string() && ot.is_string()) {
                        self.coerce(cb, ct, common, "=")?
                    } else {
                        cb
                    }
                }
                None => self.coerce(cb, ct, DataType::Bool, "CASE/WHEN")?,
            };
            conds.push(cb);
            results.push(self.bind_expr(r)?);
        }
        let els = match else_expr {
            Some(e) => Some(self.bind_expr(e)?),
            None => None,
        };
        // result type
        let mut ty = DataType::Unknown;
        for (_, t) in results.iter().chain(els.iter()) {
            ty = DataType::common(ty, *t).ok_or_else(|| {
                PgError::new("42804", format!("CASE types {} and {} cannot be matched", ty.name(), t.name()))
            })?;
        }
        if ty == DataType::Unknown {
            ty = DataType::Text;
        }
        let mut whens_b = Vec::new();
        for (c, (r, rt)) in conds.into_iter().zip(results) {
            whens_b.push((c, self.coerce(r, rt, ty, "CASE")?));
        }
        let else_b = match els {
            Some((e, t)) => Some(Box::new(self.coerce(e, t, ty, "CASE")?)),
            None => None,
        };
        let operand_b = match op {
            Some((b, ot)) => Some(Box::new(if ot == DataType::Unknown { self.cast_unknown(b, DataType::Text)? } else { b })),
            None => None,
        };
        Ok((BExpr::Case { operand: operand_b, whens: whens_b, else_expr: else_b }, ty))
    }

    fn bind_function(&mut self, whole: &Expr, name: &str, args: &[Expr], distinct: bool, star: bool) -> Result<(BExpr, DataType)> {
        if let Some(real) = name.strip_prefix("__filter__") {
            let (cond, rest) = args.split_last().unwrap();
            return self.bind_aggregate(whole, real, rest, distinct, star, Some(cond));
        }
        if is_agg_name(name) {
            return self.bind_aggregate(whole, name, args, distinct, star, None);
        }
        if star || distinct {
            return Err(PgError::new("42809", format!("{name}(*) specified, but {name} is not an aggregate function")));
        }
        if let Some(op) = name.strip_prefix("__op__") {
            if args.len() == 2 {
                return self.bind_custom_op(op, &args[0], &args[1]);
            }
        }
        if let Some(r) = self.bind_ext_function(name, args)? {
            return Ok(r);
        }
        let mut bargs = Vec::new();
        for a in args {
            bargs.push(self.bind_expr(a)?);
        }
        let types: Vec<DataType> = bargs.iter().map(|(_, t)| *t).collect();
        let nargs = args.len();
        let bad = || {
            let names: Vec<String> = types.iter().map(|t| t.name()).collect();
            PgError::new("42883", format!("function {name}({}) does not exist", names.join(", ")))
                .with_hint("No function matches the given name and argument types. You might need to add explicit type casts.")
        };
        // (argument coercion targets, return type)
        let text = DataType::Text;
        let (targets, ret): (Vec<DataType>, DataType) = match (name, nargs) {
            ("lower" | "upper" | "initcap" | "reverse" | "md5" | "btrim" | "ltrim" | "rtrim" | "quote_ident" | "quote_literal", 1) => {
                (vec![text], text)
            }
            ("btrim" | "ltrim" | "rtrim", 2) => (vec![text, text], text),
            ("length" | "char_length" | "character_length" | "octet_length" | "ascii", 1) => (vec![text], DataType::Int4),
            ("chr", 1) => (vec![DataType::Int4], text),
            ("strpos" | "position", 2) => (vec![text, text], DataType::Int4),
            ("substr" | "substring", 2) => (vec![text, DataType::Int4], text),
            ("substr" | "substring", 3) => (vec![text, DataType::Int4, DataType::Int4], text),
            ("left" | "right" | "repeat", 2) => (vec![text, DataType::Int4], text),
            ("lpad" | "rpad", 2) => (vec![text, DataType::Int4], text),
            ("lpad" | "rpad", 3) => (vec![text, DataType::Int4, text], text),
            ("replace" | "translate", 3) => (vec![text, text, text], text),
            ("split_part", 3) => (vec![text, text, DataType::Int4], text),
            ("starts_with", 2) => (vec![text, text], DataType::Bool),
            ("concat", _) => (types.iter().map(|t| if *t == DataType::Unknown { text } else { *t }).collect(), text),
            ("concat_ws", n) if n >= 1 => {
                let mut v = vec![text];
                v.extend(types[1..].iter().map(|t| if *t == DataType::Unknown { text } else { *t }));
                (v, text)
            }
            ("abs", 1) => {
                let t = num_arg(types[0]).ok_or_else(bad)?;
                (vec![t], t)
            }
            ("sign", 1) => {
                let t = num_arg(types[0]).ok_or_else(bad)?;
                let t = if matches!(t, DataType::Numeric(_)) { t } else { DataType::Float8 };
                (vec![t], t)
            }
            ("round" | "trunc", 1) | ("ceil" | "ceiling" | "floor", 1) => {
                let t = match num_arg(types[0]).ok_or_else(bad)? {
                    DataType::Float4 | DataType::Float8 => DataType::Float8,
                    _ => NUMERIC,
                };
                (vec![t], t)
            }
            ("round" | "trunc", 2) => (vec![NUMERIC, DataType::Int4], NUMERIC),
            ("sqrt" | "exp" | "ln" | "log", 1) if matches!(types[0], DataType::Numeric(_)) => (vec![NUMERIC], NUMERIC),
            ("log", 2) if types.iter().all(|t| t.is_numeric() || *t == DataType::Unknown) => (vec![NUMERIC, NUMERIC], NUMERIC),
            ("power" | "pow", 2) if types.iter().any(|t| matches!(t, DataType::Numeric(_)))
                && types.iter().all(|t| t.is_numeric() && !matches!(t, DataType::Float4 | DataType::Float8) || *t == DataType::Unknown) =>
            {
                (vec![NUMERIC, NUMERIC], NUMERIC)
            }
            ("sqrt" | "exp" | "ln" | "cbrt" | "sin" | "cos" | "tan" | "degrees" | "radians", 1) => {
                (vec![DataType::Float8], DataType::Float8)
            }
            ("log", 1) => (vec![DataType::Float8], DataType::Float8),
            ("power" | "pow" | "atan2", 2) => (vec![DataType::Float8, DataType::Float8], DataType::Float8),
            ("mod", 2) => {
                let t = DataType::common(num_arg(types[0]).ok_or_else(bad)?, num_arg(types[1]).ok_or_else(bad)?).ok_or_else(bad)?;
                (vec![t, t], t)
            }
            ("div", 2) => (vec![NUMERIC, NUMERIC], NUMERIC),
            ("pi", 0) => (vec![], DataType::Float8),
            ("random", 0) => (vec![], DataType::Float8),
            ("coalesce" | "greatest" | "least", n) if n >= 1 => {
                let mut t = DataType::Unknown;
                for a in &types {
                    t = DataType::common(t, *a).ok_or_else(|| {
                        PgError::new("42804", format!("{} types {} and {} cannot be matched", name.to_uppercase(), t.name(), a.name()))
                    })?;
                }
                if t == DataType::Unknown {
                    t = text;
                }
                (vec![t; n], t)
            }
            ("nullif", 2) => {
                let t = DataType::common(types[0], types[1]).ok_or_else(bad)?;
                let t = if t == DataType::Unknown { text } else { t };
                (vec![t, t], t)
            }
            ("nextval" | "currval", 1) => (vec![text], DataType::Int8),
            ("pg_is_in_recovery", 0) => (vec![], DataType::Bool),
            ("setval", 2) => (vec![text, DataType::Int8], DataType::Int8),
            ("setval", 3) => (vec![text, DataType::Int8, DataType::Bool], DataType::Int8),
            ("version" | "current_database" | "current_user" | "session_user" | "current_schema" | "current_catalog" | "user", 0) => {
                (vec![], text)
            }
            ("pg_typeof", 1) => (vec![types[0]], text),
            ("to_hex", 1) => (vec![DataType::Int8], text),
            ("gen_random_uuid", 0) => (vec![], DataType::Uuid),
            ("__default__", 0) => return Err(PgError::new("42601", "DEFAULT is not allowed in this context")),
            _ => return Err(bad()),
        };
        let mut out = Vec::new();
        for ((b, t), target) in bargs.into_iter().zip(targets) {
            if name == "pg_typeof" {
                // keep the original type for display
                out.push(BExpr::Const(Value::Text(if t == DataType::Unknown { "unknown".into() } else { t.name() })));
                continue;
            }
            let b = if t == target {
                b
            } else if t == DataType::Unknown {
                self.cast_unknown(b, target)?
            } else if (t.is_numeric() && target.is_numeric()) || (t.is_string() && target.is_string()) {
                BExpr::Cast { expr: Box::new(b), ty: target }
            } else if name == "concat" || name == "concat_ws" {
                b
            } else {
                return Err(bad());
            };
            out.push(b);
        }
        if name == "pg_typeof" {
            return Ok((out.pop().unwrap(), text));
        }
        let fname = match name {
            "position" => "strpos",
            "substring" => "substr",
            n => n,
        };
        Ok((BExpr::Func { name: fname.to_string(), args: out, ty: ret }, ret))
    }

    fn bind_aggregate(&mut self, whole: &Expr, name: &str, args: &[Expr], distinct: bool, star: bool, filter: Option<&Expr>) -> Result<(BExpr, DataType)> {
        let li = self.levels.len().checked_sub(1);
        let has_agg_level = li.is_some_and(|i| self.levels[i].agg.is_some());
        if !has_agg_level {
            return Err(PgError::new(
                "42803",
                format!("aggregate functions are not allowed in {}", self.expr_kind.unwrap_or("this context")),
            ));
        }
        let li = li.unwrap();
        {
            let agg = self.levels[li].agg.as_ref().unwrap();
            if agg.in_agg_arg {
                return Err(PgError::new("42803", "aggregate function calls cannot be nested"));
            }
            if let Some(k) = agg.agg_ast.iter().position(|a| a == whole) {
                let ng = agg.groups.len();
                return Ok((BExpr::Col { depth: 0, idx: ng + k }, agg.agg_types[k]));
            }
        }
        self.levels[li].agg.as_mut().unwrap().in_agg_arg = true;
        let r = (|| {
            let mut bargs = Vec::new();
            for a in args {
                bargs.push(self.bind_expr(a)?);
            }
            let f = match filter {
                Some(c) => {
                    let (b, t) = self.bind_expr(c)?;
                    Some(self.coerce(b, t, DataType::Bool, "FILTER").map_err(|e| e.at_loc(expr_loc(c)))?)
                }
                None => None,
            };
            Ok::<_, PgError>((bargs, f))
        })();
        self.levels[li].agg.as_mut().unwrap().in_agg_arg = false;
        let (bargs, filter_b) = r?;
        let (func, ty, bargs) = self.resolve_agg(name, star, bargs)?;
        let agg = self.levels[li].agg.as_mut().unwrap();
        agg.aggs.push(AggSpec { func, args: bargs.into_iter().map(|(b, _)| b).collect(), distinct, ty, filter: filter_b });
        agg.agg_types.push(ty);
        agg.agg_ast.push(whole.clone());
        let idx = agg.groups.len() + agg.aggs.len() - 1;
        Ok((BExpr::Col { depth: 0, idx }, ty))
    }

    /// Pick the aggregate implementation and result type, coercing arguments.
    fn resolve_agg(&mut self, name: &str, star: bool, bargs: Vec<(BExpr, DataType)>) -> Result<(AggFunc, DataType, Vec<(BExpr, DataType)>)> {
        let nargs = bargs.len();
        let mut bargs = bargs;
        let at = bargs.first().map(|(_, t)| *t);
        let bad = || {
            let names: Vec<String> = bargs_types(nargs, at);
            PgError::new("42883", format!("function {name}({}) does not exist", names.join(", ")))
        };
        if matches!(name, "sum" | "avg") && !star && at == Some(DataType::Unknown) {
            return Err(PgError::new("42725", format!("function {name}(unknown) is not unique"))
                .with_hint("Could not choose a best candidate function. You might need to add explicit type casts."));
        }
        let (func, ty) = match (name, star, nargs) {
            ("count", true, 0) => (AggFunc::CountStar, DataType::Int8),
            ("count", false, 1) => (AggFunc::Count, DataType::Int8),
            ("sum", false, 1) => {
                let t = match at.unwrap() {
                    DataType::Int2 | DataType::Int4 => DataType::Int8,
                    DataType::Int8 | DataType::Numeric(_) | DataType::Unknown => NUMERIC,
                    DataType::Float4 => DataType::Float4,
                    DataType::Float8 => DataType::Float8,
                    _ => return Err(bad()),
                };
                (AggFunc::Sum, t)
            }
            ("avg", false, 1) => {
                let t = match at.unwrap() {
                    DataType::Int2 | DataType::Int4 | DataType::Int8 | DataType::Numeric(_) | DataType::Unknown => NUMERIC,
                    DataType::Float4 | DataType::Float8 => DataType::Float8,
                    _ => return Err(bad()),
                };
                (AggFunc::Avg, t)
            }
            ("min", false, 1) => (AggFunc::Min, if at == Some(DataType::Unknown) { DataType::Text } else { at.unwrap() }),
            ("max", false, 1) => (AggFunc::Max, if at == Some(DataType::Unknown) { DataType::Text } else { at.unwrap() }),
            ("bool_and" | "every", false, 1) => (AggFunc::BoolAnd, DataType::Bool),
            ("bool_or", false, 1) => (AggFunc::BoolOr, DataType::Bool),
            ("string_agg", false, 2) => (AggFunc::StringAgg, DataType::Text),
            _ => return Err(bad()),
        };
        // coerce arguments
        if matches!(func, AggFunc::BoolAnd | AggFunc::BoolOr) {
            let (b, t) = bargs.remove(0);
            let b = self.coerce(b, t, DataType::Bool, name)?;
            bargs.insert(0, (b, DataType::Bool));
        }
        if func == AggFunc::StringAgg {
            let mut nb = Vec::new();
            for (b, t) in bargs.drain(..) {
                nb.push((self.coerce(b, t, DataType::Text, name)?, DataType::Text));
            }
            bargs = nb;
        }
        if matches!(func, AggFunc::Sum | AggFunc::Avg) && at == Some(DataType::Unknown) {
            let (b, _) = bargs.remove(0);
            bargs.insert(0, (self.cast_unknown(b, NUMERIC)?, NUMERIC));
        }
        Ok((func, ty, bargs))
    }

    fn bind_subquery(&mut self, q: &Query) -> Result<(SubPlan, Vec<ColInfo>)> {
        let level = self.levels.len();
        self.sub_frames.push((level, false));
        let r = self.plan_query(q);
        let (_, correlated) = self.sub_frames.pop().unwrap();
        let pq = r?;
        self.one_shot.set(true);
        Ok((SubPlan { plan: pq.plan, as_array: false, correlated, cache: RefCell::new(None), hashed: None, in_set: std::sync::OnceLock::new() }, pq.cols))
    }

    // ------------------------------------------------------------ queries

    /// WITH RECURSIVE name AS (non-recursive term UNION [ALL] recursive term)
    fn plan_recursive_cte(&mut self, cte: &Cte, id: usize) -> Result<PlannedQuery> {
        let q = &cte.query;
        let SetExpr::SetOp { op: SetOp::Union, all, left, right } = &q.body else {
            return Err(PgError::new(
                "42P19",
                format!("recursive query \"{}\" does not have the form non-recursive-term UNION [ALL] recursive-term", cte.name),
            )
            .at_loc(cte.loc));
        };
        if !q.order_by.is_empty() || q.limit.is_some() || q.offset.is_some() {
            return Err(PgError::new("0A000", "ORDER BY/LIMIT/OFFSET in a recursive query is not implemented"));
        }
        let mut nonrec = match left.as_ref() {
            SetExpr::Select(s) => self.plan_select(s, &[])?,
            other => self.plan_set_expr(other)?,
        };
        for c in nonrec.cols.iter_mut() {
            if c.ty == DataType::Unknown {
                c.ty = DataType::Text;
            }
        }
        let nonrec = apply_cte_columns(cte, nonrec)?;
        // the recursive term sees the CTE as the work table
        self.cte_frames.last_mut().unwrap().insert(cte.name.clone(), CteInfo { id, cols: nonrec.cols.clone(), work: true });
        let rec = match right.as_ref() {
            SetExpr::Select(s) => {
                self.keep_unknown = true;
                self.plan_select(s, &[])
            }
            other => self.plan_set_expr(other),
        };
        self.cte_frames.last_mut().unwrap().remove(&cte.name);
        let mut rec = rec?;
        if rec.cols.len() != nonrec.cols.len() {
            return Err(PgError::new("42601", "each UNION query must have the same number of columns")
                .at_loc(set_expr_first_loc(right)));
        }
        for (k, (a, b)) in nonrec.cols.iter().zip(rec.cols.clone()).enumerate() {
            if b.ty == DataType::Unknown {
                if self.coerce_output(&mut rec.plan, k, a.ty)? {
                    rec.cols[k].ty = a.ty;
                }
                continue;
            }
            if a.ty.without_typmod() != b.ty.without_typmod() {
                return Err(PgError::new(
                    "42804",
                    format!(
                        "recursive query \"{}\" column {} has type {} in non-recursive term but type {} overall",
                        cte.name,
                        k + 1,
                        a.ty.name(),
                        DataType::common(a.ty, b.ty).unwrap_or(b.ty).name()
                    ),
                )
                .with_hint("Cast the output of the non-recursive term to the correct type.")
                .at_loc(set_expr_col_loc(left, k)));
            }
        }
        let rec_plan = cast_plan(rec.plan, &rec.cols, &nonrec.cols.iter().map(|c| c.ty).collect::<Vec<_>>());
        Ok(PlannedQuery {
            plan: Plan::RecursiveUnion { id, nonrec: Box::new(nonrec.plan), rec: Box::new(rec_plan), all: *all },
            cols: nonrec.cols,
        })
    }

    pub fn plan_query(&mut self, q: &Query) -> Result<PlannedQuery> {
        let keep = std::mem::take(&mut self.keep_unknown);
        let mut cte_plans = Vec::new();
        if !q.ctes.is_empty() {
            self.cte_frames.push(HashMap::new());
            for cte in &q.ctes {
                let id = self.next_cte_id;
                self.next_cte_id += 1;
                let r = if q.recursive && references_table(&cte.query, &cte.name) {
                    self.plan_recursive_cte(cte, id)
                } else {
                    self.plan_query(&cte.query)
                };
                let mut pq = match r.and_then(|pq| apply_cte_columns(cte, pq)) {
                    Ok(p) => p,
                    Err(e) => {
                        self.cte_frames.pop();
                        return Err(e);
                    }
                };
                for c in pq.cols.iter_mut() {
                    if c.ty == DataType::Unknown {
                        c.ty = DataType::Text;
                    }
                }
                self.cte_frames.last_mut().unwrap().insert(cte.name.clone(), CteInfo { id, cols: pq.cols.clone(), work: false });
                cte_plans.push((id, cte.name.clone(), pq.plan));
            }
        }
        self.keep_unknown = keep;
        let r = self.plan_query_body(q);
        self.keep_unknown = false;
        if !q.ctes.is_empty() {
            self.cte_frames.pop();
        }
        let mut pq = r?;
        if !cte_plans.is_empty() {
            pq.plan = Plan::WithCte { ctes: cte_plans, body: Box::new(pq.plan) };
        }
        Ok(pq)
    }

    fn plan_query_body(&mut self, q: &Query) -> Result<PlannedQuery> {
        let mut pq = match &q.body {
            SetExpr::Select(sel) => self.plan_select(sel, &q.order_by)?,
            body => {
                self.keep_unknown = false;
                let mut pq = self.plan_set_expr(body)?;
                if !q.order_by.is_empty() {
                    // ORDER BY over the output columns only
                    let scope = Scope::new(pq.cols.iter().map(|c| ColInfo::new(None, c.name.clone(), c.ty)).collect());
                    self.push_scope(scope);
                    let r = (|| {
                        let mut keys = Vec::new();
                        for ob in &q.order_by {
                            let e = self.resolve_output_ref(&ob.expr, &pq.cols)?;
                            let expr = match e {
                                Some(i) => BExpr::Col { depth: 0, idx: i },
                                None => {
                                    // only output column names/numbers are allowed
                                    self.bind_expr(&ob.expr)?;
                                    return Err(PgError::new("0A000", "invalid UNION/INTERSECT/EXCEPT ORDER BY clause")
                                        .with_detail("Only result column names can be used, not expressions or functions.")
                                        .with_hint("Add the expression/function to every SELECT, or move the UNION into a FROM clause.")
                                        .at_loc(ob.expr.start_loc()));
                                }
                            };
                            keys.push(SortKey { expr, asc: ob.asc, nulls_first: ob.nulls_first.unwrap_or(!ob.asc) });
                        }
                        Ok::<_, PgError>(keys)
                    })();
                    self.pop_scope();
                    pq.plan = Plan::Sort { input: Box::new(pq.plan), keys: r? };
                }
                pq
            }
        };
        if q.limit.is_some() || q.offset.is_some() {
            self.push_scope(Scope::default());
            let r = (|| {
                let mut bind_int = |e: &Option<Expr>, what: &str| -> Result<Option<BExpr>> {
                    match e {
                        None => Ok(None),
                        Some(e) => {
                            let (b, t) = self.bind_expr(e)?;
                            if b.uses_level0() {
                                return Err(PgError::new("42P10", format!("argument of {what} must not contain variables")));
                            }
                            Ok(Some(self.coerce(b, t, DataType::Int8, what)?))
                        }
                    }
                };
                Ok::<_, PgError>((bind_int(&q.limit, "LIMIT")?, bind_int(&q.offset, "OFFSET")?))
            })();
            self.pop_scope();
            let (limit, offset) = r?;
            pq.plan = Plan::Limit { input: Box::new(pq.plan), limit, offset };
        }
        Ok(pq)
    }

    /// ORDER BY / GROUP BY item referring to an output column by ordinal or name.
    fn resolve_output_ref(&self, e: &Expr, cols: &[ColInfo]) -> Result<Option<usize>> {
        match e {
            Expr::Param(_) if self.lifted => Err(lifted_position()),
            Expr::Literal(Value::Int(k), loc) => {
                if *k < 1 || *k as usize > cols.len() {
                    return Err(PgError::new("42P10", format!("ORDER BY position {k} is not in select list")).at_loc(*loc));
                }
                Ok(Some(*k as usize - 1))
            }
            Expr::Column { table: None, name, .. } => {
                let matches: Vec<usize> = cols.iter().enumerate().filter(|(_, c)| &c.name == name).map(|(i, _)| i).collect();
                match matches.len() {
                    0 => Ok(None),
                    1 => Ok(Some(matches[0])),
                    _ => Err(PgError::new("42702", format!("ORDER BY \"{name}\" is ambiguous"))),
                }
            }
            _ => Ok(None),
        }
    }

    fn plan_set_expr(&mut self, body: &SetExpr) -> Result<PlannedQuery> {
        match body {
            SetExpr::Select(sel) => {
                self.keep_unknown = true;
                self.plan_select(sel, &[])
            }
            SetExpr::Query(q) => {
                self.keep_unknown = true;
                self.plan_query(q)
            }
            SetExpr::Values(rows) => self.plan_values(rows),
            SetExpr::SetOp { op, all, left, right } => {
                let l = self.plan_set_expr(left)?;
                let r = self.plan_set_expr(right)?;
                let opname = match op {
                    SetOp::Union => "UNION",
                    SetOp::Intersect => "INTERSECT",
                    SetOp::Except => "EXCEPT",
                };
                if l.cols.len() != r.cols.len() {
                    return Err(PgError::new("42601", format!("each {opname} query must have the same number of columns"))
                        .at_loc(set_expr_first_loc(right)));
                }
                let mut types = Vec::new();
                for (k, (a, b)) in l.cols.iter().zip(&r.cols).enumerate() {
                    let t = match (a.ty, b.ty) {
                        (DataType::Unknown, DataType::Unknown) => DataType::Text,
                        (DataType::Unknown, t) | (t, DataType::Unknown) => t,
                        (x, y) => DataType::common(x, y).ok_or_else(|| {
                            PgError::new("42804", format!("{opname} types {} and {} cannot be matched", x.name(), y.name()))
                                .at_loc(set_expr_col_loc(right, k))
                        })?,
                    };
                    types.push(t);
                }
                let mut lp = l.plan;
                let mut rp = r.plan;
                let mut lcols = l.cols.clone();
                let mut rcols = r.cols.clone();
                for (k, t) in types.iter().enumerate() {
                    if lcols[k].ty == DataType::Unknown && self.coerce_output(&mut lp, k, *t)? {
                        lcols[k].ty = *t;
                    }
                    if rcols[k].ty == DataType::Unknown && self.coerce_output(&mut rp, k, *t)? {
                        rcols[k].ty = *t;
                    }
                }
                let lp = cast_plan(lp, &lcols, &types);
                let rp = cast_plan(rp, &rcols, &types);
                let cols = l.cols.iter().zip(&types).map(|(c, t)| ColInfo::new(None, c.name.clone(), *t)).collect();
                Ok(PlannedQuery { plan: Plan::SetOp { op: *op, all: *all, left: Box::new(lp), right: Box::new(rp) }, cols })
            }
        }
    }

    fn plan_values(&mut self, rows: &[Vec<Expr>]) -> Result<PlannedQuery> {
        let width = rows[0].len();
        self.push_scope(Scope::default());
        let r = (|| {
            let mut bound = Vec::new();
            for row in rows {
                if row.len() != width {
                    return Err(PgError::new("42601", "VALUES lists must all be the same length"));
                }
                let mut br = Vec::new();
                for e in row {
                    br.push(self.bind_expr(e)?);
                }
                bound.push(br);
            }
            let mut types = vec![DataType::Unknown; width];
            for br in &bound {
                for (i, (_, t)) in br.iter().enumerate() {
                    types[i] = DataType::common(types[i], *t).ok_or_else(|| {
                        PgError::new("42804", format!("VALUES types {} and {} cannot be matched", types[i].name(), t.name()))
                    })?;
                }
            }
            for t in types.iter_mut() {
                if *t == DataType::Unknown {
                    *t = DataType::Text;
                }
            }
            let mut out = Vec::new();
            for br in bound {
                let mut r = Vec::new();
                for (i, (b, t)) in br.into_iter().enumerate() {
                    r.push(self.coerce(b, t, types[i], "VALUES")?);
                }
                out.push(r);
            }
            let cols = types.iter().enumerate().map(|(i, t)| ColInfo::new(None, format!("column{}", i + 1), *t)).collect();
            Ok(PlannedQuery { plan: Plan::Values { rows: out }, cols })
        })();
        self.pop_scope();
        r
    }

    // ------------------------------------------------------------ FROM clause

    /// A set-returning function used as a table.
    fn function_scan(&mut self, name: &str, bargs: Vec<(BExpr, DataType)>, alias: Option<&str>, column_aliases: &[String]) -> Result<(Plan, Scope)> {
        let n = bargs.len();
        let bad = |bargs: &[(BExpr, DataType)]| {
            let names: Vec<String> = bargs.iter().map(|(_, t)| t.name()).collect();
            PgError::new("42883", format!("function {name}({}) does not exist", names.join(", ")))
                .with_hint("No function matches the given name and argument types. You might need to add explicit type casts.")
        };
        let (args, cols): (Vec<BExpr>, Vec<(String, DataType)>) = match (name, n) {
            ("generate_series", 2 | 3) => {
                let mut ty = DataType::Unknown;
                for (_, t) in &bargs {
                    ty = match (ty, *t) {
                        (x, DataType::Unknown) => x,
                        (DataType::Unknown, t) => t,
                        (a, b) => DataType::common(a, b).ok_or_else(|| bad(&bargs))?,
                    };
                }
                if ty == DataType::Unknown {
                    ty = DataType::Int4;
                }
                // the step of a date/timestamp series is an interval
                let step_ty = if matches!(ty, DataType::Date | DataType::Timestamp | DataType::Timestamptz) { DataType::Interval } else { ty };
                let mut out = Vec::new();
                for (i, (b, t)) in bargs.into_iter().enumerate() {
                    let want = if i == 2 { step_ty } else if ty == DataType::Date { DataType::Timestamptz } else { ty };
                    let want = if matches!(want, DataType::Float4 | DataType::Float8) { return Err(bad(&[(BExpr::Const(Value::Null), want)])) } else { want };
                    out.push(if t == want { b } else if t == DataType::Unknown { self.cast_unknown(b, want)? } else if t.is_datetime() { self.cast_expr(b, t, want)? } else { self.coerce(b, t, want, "generate_series")? });
                }
                let rty = if ty == DataType::Date { DataType::Timestamptz } else { ty };
                (out, vec![("generate_series".to_string(), rty)])
            }
            ("generate_subscripts", 2) => {
                let mut it = bargs.into_iter();
                let (a, at) = it.next().unwrap();
                let (b, bt) = it.next().unwrap();
                if !matches!(at, DataType::Array(_)) {
                    return Err(PgError::new("42883", "function generate_subscripts(unknown, integer) does not exist"));
                }
                let b = self.coerce(b, bt, DataType::Int4, "generate_subscripts")?;
                (vec![a, b], vec![("generate_subscripts".to_string(), DataType::Int4)])
            }
            ("unnest", 1) => {
                let (b, t) = bargs.into_iter().next().unwrap();
                match t {
                    DataType::Array(e) => (vec![b], vec![("unnest".to_string(), e.data_type())]),
                    _ => return Err(PgError::new("42883", format!("function unnest({}) does not exist", t.name()))
                        .with_hint("No function matches the given name and argument types. You might need to add explicit type casts.")),
                }
            }
            ("regexp_split_to_table" | "string_to_table", 2 | 3) => {
                let mut out = Vec::new();
                for (b, t) in bargs {
                    out.push(self.coerce(b, t, DataType::Text, name)?);
                }
                (out, vec![(name.to_string(), DataType::Text)])
            }
            ("json_array_elements" | "jsonb_array_elements" | "json_array_elements_text" | "jsonb_array_elements_text", 1) => {
                let (b, t) = bargs.into_iter().next().unwrap();
                let want = if name.starts_with("jsonb") { DataType::Jsonb } else { DataType::Json };
                let b = self.coerce(b, t, want, name)?;
                let rt = if name.ends_with("_text") { DataType::Text } else { want };
                (vec![b], vec![(name.to_string(), rt)])
            }
            ("json_each" | "jsonb_each" | "json_each_text" | "jsonb_each_text", 1) => {
                let (b, t) = bargs.into_iter().next().unwrap();
                let want = if name.starts_with("jsonb") { DataType::Jsonb } else { DataType::Json };
                let b = self.coerce(b, t, want, name)?;
                let vt = if name.ends_with("_text") { DataType::Text } else { want };
                (vec![b], vec![("key".to_string(), DataType::Text), ("value".to_string(), vt)])
            }
            _ => return Err(bad(&bargs)),
        };
        let tname = alias.map(|a| a.to_string()).unwrap_or_else(|| name.to_string());
        let single = cols.len() == 1;
        let colinfo: Vec<ColInfo> = cols
            .iter()
            .enumerate()
            .map(|(i, (cn, ty))| {
                let nm = match column_aliases.get(i) {
                    Some(a) => a.clone(),
                    None if single && alias.is_some() => tname.clone(),
                    None => cn.clone(),
                };
                ColInfo::new(Some(tname.clone()), nm, *ty)
            })
            .collect();
        let ty = cols[0].1;
        Ok((Plan::FunctionScan { name: name.to_string(), args, ty }, Scope::new(colinfo)))
    }

    fn plan_table_ref(&mut self, t: &TableRef) -> Result<(Plan, Scope)> {
        match t {
            TableRef::Table { name, alias, loc } => {
                // CTE reference?
                for frame in self.cte_frames.iter().rev() {
                    if let Some(info) = frame.get(name) {
                        let tname = alias.clone().unwrap_or_else(|| name.clone());
                        let plan = if info.work {
                            Plan::WorkTableScan { id: info.id, name: name.clone() }
                        } else {
                            Plan::CteScan { id: info.id, name: name.clone() }
                        };
                        let cols = info
                            .cols
                            .iter()
                            .map(|c| ColInfo { relname: Some(name.clone()), ..ColInfo::new(Some(tname.clone()), c.name.clone(), c.ty) })
                            .collect();
                        return Ok((plan, Scope::new(cols)));
                    }
                }
                if self.st.table(name).is_none() {
                    if let Some((cols, rows)) = crate::catalog_views::catalog_table(self.st, name) {
                        self.one_shot.set(true);
                        let tname = alias.clone().unwrap_or_else(|| name.clone());
                        let colinfo = cols.iter().map(|(n, ty)| ColInfo::new(Some(tname.clone()), n.to_string(), *ty)).collect();
                        let rows = rows.into_iter().map(|r| r.into_iter().map(BExpr::Const).collect()).collect();
                        return Ok((Plan::Values { rows }, Scope::new(colinfo)));
                    }
                }
                let def = self.table_def(name).map_err(|e| e.at_loc(*loc))?;
                let tname = alias.clone().unwrap_or_else(|| name.clone());
                let cols = def
                    .columns
                    .iter()
                    .map(|c| ColInfo { relname: Some(name.clone()), ..ColInfo::new(Some(tname.clone()), c.name.clone(), c.ty) })
                    .collect();
                Ok((Plan::SeqScan { oid: def.oid, name: if alias.is_some() { format!("{} {}", name, tname) } else { name.clone() }, with_tid: false }, Scope::new(cols)))
            }
            TableRef::Function { name, args, alias, column_aliases, loc, .. } => {
                // arguments see the enclosing levels (and, for LATERAL, the
                // earlier FROM items) one level further out
                self.push_scope(Scope::default());
                let r = (|| {
                    let mut v = Vec::new();
                    for a in args {
                        v.push(self.bind_expr(a)?);
                    }
                    Ok::<_, PgError>(v)
                })();
                self.pop_scope();
                let bargs = r.map_err(|e| if e.position.is_none() { e.at_loc(*loc) } else { e })?;
                self.function_scan(name, bargs, alias.as_deref(), column_aliases).map_err(|e| e.at_loc(*loc))
            }
            TableRef::Subquery { query, alias, column_aliases, .. } => {
                // Subqueries in FROM cannot see sibling FROM items, but can see outer levels.
                let pq = self.plan_query(query)?;
                if column_aliases.len() > pq.cols.len() {
                    return Err(PgError::new(
                        "42P10",
                        format!("table \"{alias}\" has {} columns available but {} columns specified", pq.cols.len(), column_aliases.len()),
                    ));
                }
                let cols = pq
                    .cols
                    .iter()
                    .enumerate()
                    .map(|(i, c)| {
                        let t = if alias.is_empty() { None } else { Some(alias.clone()) };
                        ColInfo::new(t, column_aliases.get(i).cloned().unwrap_or_else(|| c.name.clone()), c.ty)
                    })
                    .collect();
                Ok((pq.plan, Scope::new(cols)))
            }
            TableRef::Join { left, right, kind, constraint } => {
                let (lp, ls) = self.plan_table_ref(left)?;
                let rlateral = is_lateral_item(right);
                let (rp, rs) = if rlateral {
                    if matches!(kind, JoinKind::Right | JoinKind::Full) {
                        return Err(PgError::new("42601", "invalid reference to FROM-clause entry: The combining JOIN type must be INNER or LEFT for a LATERAL reference."));
                    }
                    self.push_scope(ls.clone());
                    let r = self.plan_table_ref(right);
                    self.pop_scope();
                    r?
                } else {
                    self.plan_table_ref(right)?
                };
                let lw = ls.cols.len();
                let rw = rs.cols.len();
                let mut cols = ls.cols.clone();
                cols.extend(rs.cols.iter().cloned());
                let mut scope = Scope { cols, star: Vec::new() };
                let using: Vec<String> = match constraint {
                    JoinConstraint::Using(u) => u.clone(),
                    JoinConstraint::Natural => ls
                        .cols
                        .iter()
                        .filter(|c| !c.qualified_only && rs.cols.iter().any(|r| !r.qualified_only && r.name == c.name))
                        .map(|c| c.name.clone())
                        .collect(),
                    _ => vec![],
                };
                let mut cond_parts: Vec<BExpr> = Vec::new();
                let mut merged: Vec<(usize, usize, DataType, String)> = Vec::new();
                for u in &using {
                    let li = Self::resolve_in_scope(&ls, None, u)?.ok_or_else(|| {
                        PgError::new("42703", format!("column \"{u}\" specified in USING clause does not exist in left table"))
                    })?;
                    let ri = Self::resolve_in_scope(&rs, None, u)?.ok_or_else(|| {
                        PgError::new("42703", format!("column \"{u}\" specified in USING clause does not exist in right table"))
                    })?;
                    let lt = ls.cols[li].ty;
                    let rt = rs.cols[ri].ty;
                    let ty = DataType::common(lt, rt).ok_or_else(|| type_mismatch("=", lt, rt))?;
                    cond_parts.push(BExpr::Binary {
                        op: BinaryOp::Eq,
                        left: Box::new(BExpr::Col { depth: 0, idx: li }),
                        right: Box::new(BExpr::Col { depth: 0, idx: lw + ri }),
                        ty: DataType::Bool,
                    });
                    merged.push((li, lw + ri, ty, u.clone()));
                }
                let mut cond = and_all(cond_parts);
                if let JoinConstraint::On(e) = constraint {
                    self.push_scope(scope.clone());
                    let saved = self.expr_kind.replace("JOIN conditions");
                    let r = self.bind_expr(e);
                    self.expr_kind = saved;
                    self.pop_scope();
                    let (b, t) = r?;
                    let b = self.coerce(b, t, DataType::Bool, "JOIN/ON").map_err(|er| er.at_loc(e.start_loc()))?;
                    cond = Some(b);
                }
                let mut plan = if rlateral {
                    let k = if *kind == JoinKind::Left { JoinKind::Left } else { JoinKind::Inner };
                    Plan::LateralJoin { left: Box::new(lp), right: Box::new(rp), kind: k, cond, lwidth: lw, rwidth: rw }
                } else {
                    make_join(lp, rp, *kind, cond, lw, rw)
                };
                if merged.is_empty() {
                    scope.star = (0..lw + rw).collect();
                } else {
                    // Append merged columns (COALESCE for outer joins) visible unqualified.
                    let mut exprs: Vec<BExpr> = (0..lw + rw).map(|i| BExpr::Col { depth: 0, idx: i }).collect();
                    let mut star = Vec::new();
                    for (k, (li, ri, ty, name)) in merged.iter().enumerate() {
                        let e = match kind {
                            JoinKind::Inner | JoinKind::Left | JoinKind::Cross => BExpr::Col { depth: 0, idx: *li },
                            JoinKind::Right => BExpr::Col { depth: 0, idx: *ri },
                            JoinKind::Full => BExpr::Func {
                                name: "coalesce".into(),
                                args: vec![BExpr::Col { depth: 0, idx: *li }, BExpr::Col { depth: 0, idx: *ri }],
                                ty: *ty,
                            },
                        };
                        exprs.push(e);
                        scope.cols[*li].qualified_only = true;
                        scope.cols[*ri].qualified_only = true;
                        let mut ci = ColInfo::new(None, name.clone(), *ty);
                        ci.unqualified_only = true;
                        scope.cols.push(ci);
                        star.push(lw + rw + k);
                    }
                    let merged_l: Vec<usize> = merged.iter().map(|m| m.0).collect();
                    let merged_r: Vec<usize> = merged.iter().map(|m| m.1).collect();
                    star.extend((0..lw).filter(|i| !merged_l.contains(i)));
                    star.extend((lw..lw + rw).filter(|i| !merged_r.contains(i)));
                    scope.star = star;
                    plan = Plan::Project { input: Box::new(plan), exprs };
                }
                Ok((plan, scope))
            }
        }
    }

    /// Plan the FROM list together with WHERE, pushing predicates down and
    /// choosing hash joins / index scans where possible.
    fn plan_from_where(&mut self, from: &[TableRef], selection: Option<&Expr>, with_tid: bool) -> Result<(Plan, Scope)> {
        if from.is_empty() {
            let plan = Plan::Result;
            let scope = Scope::default();
            if let Some(w) = selection {
                self.push_scope(scope.clone());
                let saved = self.expr_kind.replace("WHERE");
                let r = self.bind_expr(w);
                self.expr_kind = saved;
                self.pop_scope();
                let (b, t) = r?;
                let b = self.coerce(b, t, DataType::Bool, "WHERE").map_err(|e| e.at_loc(w.start_loc()))?;
                return Ok((Plan::Filter { input: Box::new(plan), pred: b }, scope));
            }
            return Ok((plan, scope));
        }
        let mut items: Vec<(Plan, Scope)> = Vec::new();
        let mut lateral_flags: Vec<bool> = Vec::new();
        for t in from {
            let lateral = !items.is_empty() && is_lateral_item(t);
            let (mut p, s) = if lateral {
                let mut sc = Scope::default();
                for (_, s) in &items {
                    sc.cols.extend(s.cols.iter().cloned());
                }
                self.push_scope(sc);
                let r = self.plan_table_ref(t);
                self.pop_scope();
                r?
            } else {
                self.plan_table_ref(t)?
            };
            lateral_flags.push(lateral);
            let mut s = s;
            if with_tid && items.is_empty() {
                if let Plan::SeqScan { with_tid, .. } = &mut p {
                    *with_tid = true;
                    // the row id follows the table's columns (hidden from `*`)
                    let t = s.cols.first().and_then(|c| c.table.clone());
                    s.cols.push(ColInfo::new(t, "ctid".to_string(), DataType::Int8));
                }
            }
            items.push((p, s));
        }
        // check duplicate table names
        {
            let mut seen = std::collections::HashSet::new();
            for (t, (_, s)) in from.iter().zip(&items) {
                if let TableRef::Table { .. } | TableRef::Subquery { .. } = t {
                    if let Some(name) = s.cols.first().and_then(|c| c.table.clone()) {
                        if !seen.insert(name.clone()) {
                            return Err(PgError::new("42712", format!("table name \"{name}\" specified more than once")));
                        }
                    }
                }
            }
        }
        // combined scope
        let mut scope = Scope::default();
        let mut ranges = Vec::new();
        for (_, s) in &items {
            let base = scope.cols.len();
            ranges.push(base..base + s.cols.len());
            scope.star.extend(s.star.iter().map(|i| i + base));
            scope.cols.extend(s.cols.iter().cloned());
        }
        let mut conjuncts = Vec::new();
        if let Some(w) = selection {
            self.push_scope(scope.clone());
            let saved = self.expr_kind.replace("WHERE");
            let r = self.bind_expr(w);
            self.expr_kind = saved;
            self.pop_scope();
            let (b, t) = r?;
            let b = self.coerce(b, t, DataType::Bool, "WHERE").map_err(|e| e.at_loc(w.start_loc()))?;
            split_and(b, &mut conjuncts);
        }
        // classify conjuncts
        let mut per_item: Vec<Vec<BExpr>> = (0..items.len()).map(|_| Vec::new()).collect();
        let mut rest: Vec<BExpr> = Vec::new();
        for c in conjuncts {
            if c.has_subplan() {
                rest.push(c);
                continue;
            }
            let mut used = Vec::new();
            c.walk_cols(0, &mut |d, i| {
                if d == 0 {
                    used.push(i)
                }
            });
            let owner = ranges.iter().position(|r| used.iter().all(|i| r.contains(i)));
            match owner {
                Some(k) if !used.is_empty() => {
                    let mut c = c;
                    c.shift_cols(ranges[k].start);
                    per_item[k].push(c);
                }
                _ => rest.push(c),
            }
        }
        // apply pushed-down filters (and index scans)
        let mut planned: Vec<(Plan, usize, bool)> = Vec::new();
        for (((p, s), preds), lat) in items.into_iter().zip(per_item).zip(lateral_flags) {
            let w = s.cols.len();
            planned.push((self.apply_filters(p, preds), w, lat));
        }
        // left-deep join
        let mut iter = planned.into_iter();
        let (mut plan, mut width, _) = iter.next().unwrap();
        for (rp, rw, lat) in iter {
            // conjuncts that are now fully available
            let avail = width + rw;
            let mut join_conds = Vec::new();
            let mut keep = Vec::new();
            for c in rest.drain(..) {
                let mut used = Vec::new();
                c.walk_cols(0, &mut |d, i| {
                    if d == 0 {
                        used.push(i)
                    }
                });
                if !c.has_subplan() && !used.is_empty() && used.iter().all(|i| *i < avail) {
                    join_conds.push(c);
                } else {
                    keep.push(c);
                }
            }
            rest = keep;
            let kind = if join_conds.is_empty() { JoinKind::Cross } else { JoinKind::Inner };
            plan = if lat {
                Plan::LateralJoin { left: Box::new(plan), right: Box::new(rp), kind: JoinKind::Inner, cond: and_all(join_conds), lwidth: width, rwidth: rw }
            } else {
                make_join(plan, rp, kind, and_all(join_conds), width, rw)
            };
            width = avail;
        }
        if let Some(pred) = and_all(rest) {
            plan = Plan::Filter { input: Box::new(plan), pred };
        }
        Ok((plan, scope))
    }

    /// Put filters on a scan, turning `col = const` into an index scan when possible.
    fn apply_filters(&self, plan: Plan, mut preds: Vec<BExpr>) -> Plan {
        if preds.is_empty() {
            return plan;
        }
        let plan = match plan {
            Plan::SeqScan { oid, name, with_tid } => {
                let def = self.st.rel(oid).map(|r| r.def.clone()).ok();
                let mut chosen = None;
                if let Some(def) = def {
                    // equality predicates: column index -> predicate position
                    let mut eqs: HashMap<usize, usize> = HashMap::new();
                    for (pi, p) in preds.iter().enumerate() {
                        if let Some((col, _)) = eq_const(p) {
                            eqs.entry(col).or_insert(pi);
                        }
                    }
                    // prefer unique indexes, then longer keys
                    let mut best: Option<(usize, bool, usize)> = None;
                    for (ii, idx) in def.indexes.iter().enumerate() {
                        if idx.columns.iter().all(|c| eqs.contains_key(c)) {
                            let cand = (ii, idx.unique, idx.columns.len());
                            if best.is_none_or(|b| (cand.1, cand.2) > (b.1, b.2)) {
                                best = Some(cand);
                            }
                        }
                    }
                    if let Some((ii, _, _)) = best {
                        let idx = &def.indexes[ii];
                        let mut used: Vec<usize> = idx.columns.iter().map(|c| eqs[c]).collect();
                        let mut key = Vec::new();
                        for c in &idx.columns {
                            let pi = eqs[c];
                            let (_, e) = eq_const(&preds[pi]).unwrap();
                            key.push(clone_simple(e).with_type_cast(def.columns[*c].ty));
                        }
                        used.sort_unstable();
                        // Keep all predicates as a recheck filter except the ones consumed.
                        for pi in used.into_iter().rev() {
                            preds.remove(pi);
                        }
                        chosen = Some(Plan::IndexScan { oid, name: name.clone(), index_no: ii, index_name: idx.name.clone(), key, range: None, with_tid });
                    } else {
                        chosen = index_range(&def, &preds, |ii, lo, hi| {
                            self.one_shot.set(true);
                            self.st.index_range_selective(oid, ii, lo, hi)
                        }).map(|(ii, range)| Plan::IndexScan {
                            oid,
                            name: name.clone(),
                            index_no: ii,
                            index_name: def.indexes[ii].name.clone(),
                            key: Vec::new(),
                            range: Some(range),
                            with_tid,
                        });
                    }
                }
                chosen.unwrap_or(Plan::SeqScan { oid, name, with_tid })
            }
            p => p,
        };
        match and_all(preds) {
            Some(pred) => Plan::Filter { input: Box::new(plan), pred },
            None => plan,
        }
    }

    fn plan_select(&mut self, sel: &Select, order_by: &[OrderByItem]) -> Result<PlannedQuery> {
        if let Some(sel2) = rewrite_srf(sel)? {
            return self.plan_select(&sel2, order_by);
        }
        let keep = std::mem::take(&mut self.keep_unknown);
        let (input, scope) = self.plan_from_where(&sel.from, sel.selection.as_ref(), false)?;
        let agg_mode = !sel.group_by.is_empty()
            || sel.having.is_some()
            || sel.projection.iter().any(|p| matches!(p, SelectItem::Expr { expr, .. } if contains_agg(expr)))
            || order_by.iter().any(|o| contains_agg(&o.expr));
        self.push_scope(scope);
        let r = self.plan_select_inner(sel, order_by, input, agg_mode, keep);
        self.pop_scope();
        r
    }

    /// Rough row-count estimate mirroring PostgreSQL's for never-analyzed tables.
    fn est_rows(&self, plan: &Plan) -> f64 {
        match plan {
            Plan::Result => 1.0,
            Plan::SeqScan { oid, .. } | Plan::IndexScan { oid, .. } => {
                let width: i64 = self
                    .st
                    .rel(*oid)
                    .map(|r| r.def.columns.iter().map(|c| type_avg_width(c.ty)).sum())
                    .unwrap_or(32);
                let density = (8192 - 24) / (width + 28);
                let rows = (density * 10) as f64;
                if matches!(plan, Plan::IndexScan { .. }) { 1.0f64.max(rows * 0.005) } else { rows }
            }
            Plan::Values { rows } => rows.len() as f64,
            Plan::Filter { input, .. } => self.est_rows(input),
            Plan::Project { input, .. } => self.est_rows(input),
            Plan::NestedLoop { left, right, .. } | Plan::HashJoin { left, right, .. } => {
                self.est_rows(left) * self.est_rows(right)
            }
            _ => 1000.0,
        }
    }

    fn plan_select_inner(&mut self, sel: &Select, order_by: &[OrderByItem], input: Plan, agg_mode: bool, keep_unknown: bool) -> Result<PlannedQuery> {
        let est_groups = {
            let rows = self.est_rows(&input);
            // estimate_num_groups(): 200 distinct values per column without
            // statistics, clamped to the input size (or a tenth of it, but not
            // below the largest single-column estimate, for several columns)
            let k = sel.group_by.len().max(1);
            let maxnd = 200f64.min(rows);
            let clamp = if k > 1 { (rows * 0.1).max(maxnd).min(rows) } else { rows };
            200f64.powi(k as i32).min(clamp).max(1.0) as usize
        };
        let mut plan = input;
        let li = self.levels.len() - 1;
        // projection item ASTs (with * expanded later)
        if agg_mode {
            // bind GROUP BY in the input scope
            let mut group_ast = Vec::new();
            for g in &sel.group_by {
                let ast = match g {
                    Expr::Param(_) if self.lifted => return Err(lifted_position()),
                    Expr::Literal(Value::Int(k), loc) => {
                        let k = *k as usize;
                        match sel.projection.get(k.wrapping_sub(1)) {
                            Some(SelectItem::Expr { expr, .. }) => expr.clone(),
                            _ => return Err(PgError::new("42P10", format!("GROUP BY position {k} is not in select list")).at_loc(*loc)),
                        }
                    }
                    Expr::Column { table: None, name, .. }
                        if Self::resolve_in_scope(&self.levels[li].scope, None, name)?.is_none() =>
                    {
                        // output alias
                        let found = sel.projection.iter().find_map(|p| match p {
                            SelectItem::Expr { expr, alias: Some(a) } if a == name => Some(expr.clone()),
                            _ => None,
                        });
                        found.unwrap_or_else(|| g.clone())
                    }
                    _ => g.clone(),
                };
                group_ast.push(ast);
            }
            let mut groups = Vec::new();
            let mut group_types = Vec::new();
            for g in &group_ast {
                let saved = self.expr_kind.replace("GROUP BY");
                let r = self.bind_expr(g);
                self.expr_kind = saved;
                let (b, t) = r?;
                groups.push(b);
                group_types.push(if t == DataType::Unknown { DataType::Text } else { t });
            }
            self.levels[li].agg = Some(AggState {
                group_ast,
                groups,
                group_types,
                aggs: Vec::new(),
                agg_types: Vec::new(),
                agg_ast: Vec::new(),
                in_agg_arg: false,
            });
        }

        let has_window = sel.projection.iter().any(|p| matches!(p, SelectItem::Expr { expr, .. } if contains_window(expr)))
            || order_by.iter().any(|o| contains_window(&o.expr));
        if has_window {
            self.levels[li].win = Some(WinState { calls: Vec::new(), asts: Vec::new(), types: Vec::new() });
        }
        // select list
        let mut exprs = Vec::new();
        let mut cols = Vec::new();
        for item in &sel.projection {
            match item {
                SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) => {
                    let scope = self.levels[li].scope.clone();
                    let idxs: Vec<usize> = match item {
                        SelectItem::Wildcard => {
                            if scope.cols.is_empty() {
                                return Err(PgError::new("42601", "SELECT * with no tables specified is not valid"));
                            }
                            scope.star.clone()
                        }
                        SelectItem::QualifiedWildcard(t) => {
                            let v: Vec<usize> = scope
                                .star
                                .iter()
                                .copied()
                                .filter(|&i| scope.cols[i].table.as_deref() == Some(t.as_str()) || (scope.cols[i].unqualified_only && false))
                                .collect();
                            let v2: Vec<usize> = (0..scope.cols.len()).filter(|&i| scope.cols[i].table.as_deref() == Some(t.as_str())).collect();
                            let v = if v.is_empty() { v2 } else { v };
                            if v.is_empty() {
                                return Err(PgError::new("42P01", format!("missing FROM-clause entry for table \"{t}\"")));
                            }
                            v
                        }
                        _ => unreachable!(),
                    };
                    for i in idxs {
                        let c = &scope.cols[i];
                        let e = Expr::Column { table: c.table.clone().filter(|_| !c.unqualified_only), name: c.name.clone(), loc: Loc::none() };
                        let (b, t) = if self.levels[li].agg.is_some() {
                            self.bind_expr(&e)?
                        } else {
                            (BExpr::Col { depth: 0, idx: i }, c.ty)
                        };
                        exprs.push(b);
                        cols.push(ColInfo::new(None, c.name.clone(), t));
                    }
                }
                SelectItem::Expr { expr, alias } => {
                    let (b, t) = self.bind_expr(expr)?;
                    let t = if t == DataType::Unknown && !keep_unknown { DataType::Text } else { t };
                    exprs.push(b);
                    cols.push(ColInfo::new(None, alias.clone().unwrap_or_else(|| expr.default_name()), t));
                }
            }
        }
        let nvisible = exprs.len();

        // HAVING
        let win_saved = self.levels[li].win.take();
        let having = match &sel.having {
            Some(h) => {
                let (b, t) = self.bind_expr(h)?;
                Some(self.coerce(b, t, DataType::Bool, "HAVING").map_err(|e| e.at_loc(h.start_loc()))?)
            }
            None => None,
        };
        self.levels[li].win = win_saved;

        // ORDER BY: output refs or extra hidden columns
        let mut sort_keys = Vec::new();
        for ob in order_by {
            let out_ref = match &ob.expr {
                Expr::Literal(Value::Int(_), _) => self.resolve_output_ref(&ob.expr, &cols)?,
                Expr::Param(_) if self.lifted => return Err(lifted_position()),
                Expr::Column { table: None, name, .. } => {
                    let n = cols.iter().filter(|c| &c.name == name).count();
                    if n > 1 {
                        // ambiguous only if they're different expressions
                        let firsts: Vec<usize> = cols.iter().enumerate().filter(|(_, c)| &c.name == name).map(|(i, _)| i).collect();
                        Some(firsts[0])
                    } else {
                        self.resolve_output_ref(&ob.expr, &cols)?
                    }
                }
                _ => None,
            };
            let idx = match out_ref {
                Some(i) => i,
                None => {
                    // same expression as a select item?
                    let pos = sel.projection.iter().position(|p| matches!(p, SelectItem::Expr { expr, .. } if *expr == ob.expr));
                    let pos = pos.filter(|_| !sel.projection.iter().any(|p| matches!(p, SelectItem::Wildcard | SelectItem::QualifiedWildcard(_))));
                    match pos {
                        Some(p) => p,
                        None => {
                            if !matches!(sel.distinct, Distinct::None) && matches!(sel.distinct, Distinct::All) {
                                return Err(PgError::new("42P10", "for SELECT DISTINCT, ORDER BY expressions must appear in select list")
                                    .at_loc(ob.expr.start_loc()));
                            }
                            let (b, _) = self.bind_expr(&ob.expr)?;
                            exprs.push(b);
                            exprs.len() - 1
                        }
                    }
                }
            };
            sort_keys.push(SortKey { expr: BExpr::Col { depth: 0, idx }, asc: ob.asc, nulls_first: ob.nulls_first.unwrap_or(!ob.asc) });
        }

        // DISTINCT ON keys
        let mut distinct_keys = None;
        match &sel.distinct {
            Distinct::None => {}
            Distinct::All => distinct_keys = Some((0..nvisible).collect::<Vec<_>>()),
            Distinct::On(on) => {
                let mut keys = Vec::new();
                for e in on {
                    let r = self.resolve_output_ref(e, &cols)?;
                    let idx = match r {
                        Some(i) => i,
                        None => {
                            let (b, _) = self.bind_expr(e)?;
                            exprs.push(b);
                            exprs.len() - 1
                        }
                    };
                    keys.push(idx);
                }
                // ORDER BY must start with the DISTINCT ON expressions
                for (k, sk) in keys.iter().zip(&sort_keys) {
                    if let BExpr::Col { idx, .. } = &sk.expr {
                        let same = idx == k
                            || matches!((&on[keys.iter().position(|x| x == k).unwrap()], order_by.get(keys.iter().position(|x| x == k).unwrap())), (a, Some(b)) if *a == b.expr);
                        if !same {
                            return Err(PgError::new("42P10", "SELECT DISTINCT ON expressions must match initial ORDER BY expressions"));
                        }
                    }
                }
                distinct_keys = Some(keys);
            }
        }

        let mut input_width = self.levels[li].scope.cols.len();
        if let Some(agg) = self.levels[li].agg.take() {
            input_width = agg.groups.len() + agg.aggs.len();
            let hash = if agg.groups.is_empty() { None } else { Some((agg.group_types.clone(), est_groups)) };
            plan = Plan::Aggregate { input: Box::new(plan), groups: agg.groups, aggs: agg.aggs, hash };
        }
        if let Some(h) = having {
            plan = Plan::Filter { input: Box::new(plan), pred: h };
        }
        if let Some(w) = self.levels[li].win.take() {
            if !w.calls.is_empty() {
                for e in exprs.iter_mut() {
                    e.map_cols(0, &mut |i| if i >= WIN_BASE { input_width + (i - WIN_BASE) } else { i });
                }
                plan = Plan::Window { input: Box::new(plan), calls: w.calls };
            }
        }
        let total = exprs.len();
        plan = Plan::Project { input: Box::new(plan), exprs };
        match (&sel.distinct, distinct_keys) {
            (Distinct::All, Some(keys)) => {
                plan = Plan::Distinct { input: Box::new(plan), key_cols: keys };
                if !sort_keys.is_empty() {
                    plan = Plan::Sort { input: Box::new(plan), keys: sort_keys };
                }
            }
            (Distinct::On(_), Some(keys)) => {
                if !sort_keys.is_empty() {
                    plan = Plan::Sort { input: Box::new(plan), keys: sort_keys };
                }
                plan = Plan::Distinct { input: Box::new(plan), key_cols: keys };
            }
            _ => {
                if !sort_keys.is_empty() {
                    plan = Plan::Sort { input: Box::new(plan), keys: sort_keys };
                }
            }
        }
        if total > nvisible {
            plan = Plan::Trim { input: Box::new(plan), n: nvisible };
        }
        Ok(PlannedQuery { plan, cols })
    }

    /// Coerce output column `k` of an unknown type (a string literal or
    /// NULL in the select list) to `ty`, folding literals like PostgreSQL
    /// does so that bad input is reported at the literal.
    /// Assignment cast of a bound expression to a column's type (date and
    /// time values are plain integers at run time, so conversions are explicit).
    pub fn assign_coerce(&mut self, b: BExpr, from: DataType, to: DataType) -> Result<BExpr> {
        if from != to && from.is_datetime() && (to.is_datetime() || to.is_string()) {
            self.cast_expr(b, from, to)
        } else {
            Ok(b)
        }
    }

    pub fn coerce_output(&mut self, plan: &mut Plan, k: usize, ty: DataType) -> Result<bool> {
        match plan {
            Plan::Project { exprs, .. } => {
                let e = std::mem::replace(&mut exprs[k], BExpr::Const(Value::Null));
                exprs[k] = match e {
                    BExpr::Const(Value::Null) => BExpr::Const(Value::Null),
                    e => self.cast_unknown(e, ty)?,
                };
                Ok(true)
            }
            Plan::Distinct { input, .. }
            | Plan::Sort { input, .. }
            | Plan::Limit { input, .. }
            | Plan::Trim { input, .. } => self.coerce_output(input, k, ty),
            Plan::WithCte { body, .. } => self.coerce_output(body, k, ty),
            _ => Ok(false),
        }
    }

    // ------------------------------------------------------------ DML helpers

    /// Plan a scan of one table (with optional WHERE) producing rows with a
    /// trailing tid column. Used by UPDATE and DELETE.
    pub fn plan_modify_scan(&mut self, table: &str, alias: Option<&str>, extra: &[TableRef], selection: Option<&Expr>) -> Result<(Plan, Scope)> {
        let mut from = vec![TableRef::Table { name: table.to_string(), alias: alias.map(|s| s.to_string()), loc: Loc::none() }];
        from.extend(extra.iter().cloned());
        let (plan, scope) = self.plan_from_where(&from, selection, true)?;
        Ok((plan, scope))
    }
}

trait WithCast {
    fn with_type_cast(self, ty: DataType) -> BExpr;
}

impl WithCast for BExpr {
    fn with_type_cast(self, ty: DataType) -> BExpr {
        BExpr::Cast { expr: Box::new(self), ty }
    }
}

/// FROM items that may refer to earlier FROM items.
fn is_lateral_item(t: &TableRef) -> bool {
    matches!(t, TableRef::Function { .. } | TableRef::Subquery { lateral: true, .. })
}

fn bargs_types(n: usize, first: Option<DataType>) -> Vec<String> {
    let mut v = Vec::new();
    if let Some(t) = first {
        v.push(t.name());
    }
    while v.len() < n {
        v.push("unknown".into());
    }
    v
}

fn num_arg(t: DataType) -> Option<DataType> {
    if t.is_numeric() {
        Some(t)
    } else if t == DataType::Unknown {
        // float8 is the preferred type of the numeric category
        Some(DataType::Float8)
    } else {
        None
    }
}

fn check_castable(from: DataType, to: DataType) -> Result<()> {
    let ok = from == to
        || from == DataType::Unknown
        || to.is_string()
        || from.is_string()
        || (from.is_numeric() && to.is_numeric())
        || (from == DataType::Bool && to == DataType::Int4)
        || (from == DataType::Int4 && to == DataType::Bool);
    if ok {
        Ok(())
    } else {
        Err(PgError::new("42846", format!("cannot cast type {} to {}", from.name(), to.name())))
    }
}

/// If the predicate is `col = expr-without-level0-columns`, return them.
/// Pick an index range scan for `col IN (consts)` or `col <op> const`
/// predicates on a single-column integer index. The predicates stay as a
/// recheck filter, so the search only needs to cover the matching rows.
/// An IN list wins over bounds (it is usually far more selective).
/// Only constant bounds are used, so that `selective` can judge the range
/// against the index's key span (otherwise the parallel seq scan is kept).
fn index_range(
    def: &crate::storage::catalog::TableDef,
    preds: &[BExpr],
    selective: impl Fn(usize, Option<i64>, Option<i64>) -> bool,
) -> Option<(usize, IndexRange)> {
    // an integer constant, or NULL (Some(None))
    fn const_int(e: &BExpr) -> Option<Option<i64>> {
        match e {
            BExpr::Const(Value::Int(i)) => Some(Some(*i)),
            BExpr::Const(Value::Null) => Some(None),
            BExpr::Cast { expr, ty: DataType::Int2 | DataType::Int4 | DataType::Int8 } => match &**expr {
                BExpr::Const(Value::Int(i)) => Some(Some(*i)),
                _ => None,
            },
            _ => None,
        }
    }
    let free = |e: &BExpr| const_int(e).is_some();
    let int_col = |c: usize| matches!(def.columns.get(c).map(|c| c.ty), Some(DataType::Int2 | DataType::Int4 | DataType::Int8));
    let index_on = |c: usize| def.indexes.iter().position(|i| i.columns.len() == 1 && i.columns[0] == c);
    let col_of = |e: &BExpr| match e {
        BExpr::Col { depth: 0, idx } if int_col(*idx) => index_on(*idx).map(|ii| (*idx, ii)),
        _ => None,
    };
    for p in preds {
        if let BExpr::InList { expr, list, negated: false } = p {
            if let Some((_, ii)) = col_of(expr) {
                // parameters too: the list is evaluated when the scan
                // runs (the scan falls back to reading the table if an
                // item is not an integer), and no choice here depends on
                // the values
                let param = |e: &BExpr| match e {
                    BExpr::Param(_) => true,
                    BExpr::Cast { expr, ty: DataType::Int2 | DataType::Int4 | DataType::Int8 } => matches!(**expr, BExpr::Param(_)),
                    _ => false,
                };
                if list.iter().all(|e| free(e) || param(e)) {
                    return Some((ii, IndexRange::List(list.iter().map(clone_simple).collect())));
                }
            }
        }
    }
    // per indexed column: (index, lower bound, upper bound)
    let mut cols: Vec<(usize, usize, Option<&BExpr>, Option<&BExpr>)> = Vec::new();
    for p in preds {
        let BExpr::Binary { op, left, right, .. } = p else { continue };
        let (col, other, op) = match (col_of(left), col_of(right)) {
            (Some(c), _) if free(right) => (c, &**right, *op),
            (_, Some(c)) if free(left) => (
                c,
                &**left,
                match op {
                    BinaryOp::Lt => BinaryOp::Gt,
                    BinaryOp::LtEq => BinaryOp::GtEq,
                    BinaryOp::Gt => BinaryOp::Lt,
                    BinaryOp::GtEq => BinaryOp::LtEq,
                    o => *o,
                },
            ),
            _ => continue,
        };
        let is_lo = match op {
            BinaryOp::Gt | BinaryOp::GtEq => true,
            BinaryOp::Lt | BinaryOp::LtEq => false,
            _ => continue,
        };
        let pos = match cols.iter().position(|c| c.0 == col.0) {
            Some(p) => p,
            None => {
                cols.push((col.0, col.1, None, None));
                cols.len() - 1
            }
        };
        let slot = if is_lo { &mut cols[pos].2 } else { &mut cols[pos].3 };
        slot.get_or_insert(other);
    }
    // the narrowest range that is selective enough (NULL bounds match nothing)
    let bound = |e: Option<&BExpr>| e.and_then(|e| const_int(e).flatten());
    let best = cols.iter().filter(|c| selective(c.1, bound(c.2), bound(c.3))).min_by_key(|c| {
        match (bound(c.2), bound(c.3)) {
            (Some(l), Some(h)) => (h as i128 - l as i128).max(0),
            _ => i128::MAX,
        }
    });
    best.map(|&(_, ii, lo, hi)| (ii, IndexRange::Bounds { lo: lo.map(clone_simple), hi: hi.map(clone_simple) }))
}

fn eq_const(p: &BExpr) -> Option<(usize, &BExpr)> {
    if let BExpr::Binary { op: BinaryOp::Eq, left, right, .. } = p {
        let col_of = |e: &BExpr| match e {
            BExpr::Col { depth: 0, idx } => Some(*idx),
            _ => None,
        };
        if let Some(c) = col_of(left) {
            if !right.uses_level0() && !right.has_subplan() {
                return Some((c, right));
            }
        }
        if let Some(c) = col_of(right) {
            if !left.uses_level0() && !left.has_subplan() {
                return Some((c, left));
            }
        }
    }
    None
}

/// Clone a subplan-free expression.
fn clone_simple(e: &BExpr) -> BExpr {
    match e {
        BExpr::Const(v) => BExpr::Const(v.clone()),
        BExpr::UnknownLit(t, l) => BExpr::UnknownLit(t.clone(), *l),
        BExpr::Col { depth, idx } => BExpr::Col { depth: *depth, idx: *idx },
        BExpr::Param(i) => BExpr::Param(*i),
        BExpr::Unary { op, expr, ty } => BExpr::Unary { op: *op, expr: Box::new(clone_simple(expr)), ty: *ty },
        BExpr::Binary { op, left, right, ty } => {
            BExpr::Binary { op: *op, left: Box::new(clone_simple(left)), right: Box::new(clone_simple(right)), ty: *ty }
        }
        BExpr::IsNull { expr, negated } => BExpr::IsNull { expr: Box::new(clone_simple(expr)), negated: *negated },
        BExpr::IsBool { expr, value, negated } => {
            BExpr::IsBool { expr: Box::new(clone_simple(expr)), value: *value, negated: *negated }
        }
        BExpr::IsDistinct { left, right, negated } => {
            BExpr::IsDistinct { left: Box::new(clone_simple(left)), right: Box::new(clone_simple(right)), negated: *negated }
        }
        BExpr::InList { expr, list, negated } => {
            BExpr::InList { expr: Box::new(clone_simple(expr)), list: list.iter().map(clone_simple).collect(), negated: *negated }
        }
        BExpr::Like { expr, pattern, negated, ci } => BExpr::Like {
            expr: Box::new(clone_simple(expr)),
            pattern: Box::new(clone_simple(pattern)),
            negated: *negated,
            ci: *ci,
        },
        BExpr::Case { operand, whens, else_expr } => BExpr::Case {
            operand: operand.as_ref().map(|o| Box::new(clone_simple(o))),
            whens: whens.iter().map(|(a, b)| (clone_simple(a), clone_simple(b))).collect(),
            else_expr: else_expr.as_ref().map(|e| Box::new(clone_simple(e))),
        },
        BExpr::Cast { expr, ty } => BExpr::Cast { expr: Box::new(clone_simple(expr)), ty: *ty },
        BExpr::Func { name, args, ty } => BExpr::Func { name: name.clone(), args: args.iter().map(clone_simple).collect(), ty: *ty },
        BExpr::InSub { .. } | BExpr::Exists { .. } | BExpr::ScalarSub(_) | BExpr::AnyAll { .. } => {
            panic!("clone_simple on subplan")
        }
    }
}

/// Turn `EXISTS (SELECT ... FROM x WHERE x.k = outer.k AND <uncorrelated>)`
/// into a hashed probe: the subquery runs once without the correlated
/// equalities, its key values go into a hash set, and each outer row looks
/// its own key up. This is what PostgreSQL's semi join (and anti join for
/// NOT EXISTS) achieves; the outer row order is unchanged.
fn decorrelate_exists(sub: &mut SubPlan) {
    // Find the filter chain below the select list (which EXISTS ignores).
    let mut p = &sub.plan;
    while let Plan::Project { input, .. } | Plan::Trim { input, .. } = p {
        p = input;
    }
    let mut conj: Vec<&BExpr> = Vec::new();
    while let Plan::Filter { input, pred } = p {
        collect_and(pred, &mut conj);
        p = input;
    }
    let refs_outer = |walk: &dyn Fn(&mut dyn FnMut(usize, usize))| {
        let mut outer = false;
        walk(&mut |d, _| outer |= d >= 1);
        outer
    };
    if conj.is_empty() || refs_outer(&|f| p.walk_cols(0, f)) {
        return;
    }
    // Every conjunct must be either uncorrelated or `inner = outer`.
    let mut nkeys = 0;
    for c in &conj {
        if !refs_outer(&|f| c.walk_cols(0, f)) {
            if c.has_subplan() {
                return;
            }
            continue;
        }
        match eq_key_sides(c) {
            Some(_) => nkeys += 1,
            None => return,
        }
    }
    if nkeys == 0 {
        return;
    }
    // Rewrite: take the filter chain apart.
    let mut plan = std::mem::replace(&mut sub.plan, Plan::Result);
    while let Plan::Project { input, .. } | Plan::Trim { input, .. } = plan {
        plan = *input;
    }
    let mut owned = Vec::new();
    while let Plan::Filter { input, pred } = plan {
        split_and(pred, &mut owned);
        plan = *input;
    }
    let (mut inner_keys, mut outer_keys, mut rest) = (Vec::new(), Vec::new(), Vec::new());
    for c in owned {
        if !refs_outer(&|f| c.walk_cols(0, f)) {
            rest.push(c);
            continue;
        }
        let inner_left = eq_key_sides(&c).unwrap();
        let BExpr::Binary { left, right, .. } = c else { unreachable!() };
        let (i, o) = if inner_left { (*left, *right) } else { (*right, *left) };
        inner_keys.push(i);
        outer_keys.push(lower_depth(o).unwrap());
    }
    if let Some(pred) = and_all(rest) {
        plan = Plan::Filter { input: Box::new(plan), pred };
    }
    sub.correlated = false;
    sub.hashed = Some(HashedExists {
        plan: Plan::Project { input: Box::new(plan), exprs: inner_keys },
        outer_keys,
        set: RefCell::new(None),
    });
}

fn collect_and<'a>(e: &'a BExpr, out: &mut Vec<&'a BExpr>) {
    match e {
        BExpr::Binary { op: BinaryOp::And, left, right, .. } => {
            collect_and(left, out);
            collect_and(right, out);
        }
        e => out.push(e),
    }
}

/// For `a = b` with one side on the subquery's own level and the other only
/// on the next outer level: Some(true) when the inner side is on the left.
fn eq_key_sides(e: &BExpr) -> Option<bool> {
    let BExpr::Binary { op: BinaryOp::Eq, left, right, .. } = e else { return None };
    let side = |e: &BExpr| -> (bool, bool) {
        let (mut inner, mut outer, mut other) = (false, false, false);
        e.walk_cols(0, &mut |d, _| match d {
            0 => inner = true,
            1 => outer = true,
            _ => other = true,
        });
        let simple = !e.has_subplan() && !other;
        (simple && inner && !outer, simple && outer && !inner && lowerable(e))
    };
    let (li, lo) = side(left);
    let (ri, ro) = side(right);
    if li && ro {
        Some(true)
    } else if lo && ri {
        Some(false)
    } else {
        None
    }
}

fn lowerable(e: &BExpr) -> bool {
    match e {
        BExpr::Const(_) | BExpr::UnknownLit(..) | BExpr::Param(_) | BExpr::Col { .. } => true,
        BExpr::Cast { expr, .. } | BExpr::Unary { expr, .. } => lowerable(expr),
        BExpr::Binary { left, right, .. } => lowerable(left) && lowerable(right),
        BExpr::Func { args, .. } => args.iter().all(lowerable),
        _ => false,
    }
}

/// Rewrite an expression referencing only the next outer level so that it
/// can be evaluated in that level's own scope.
fn lower_depth(mut e: BExpr) -> Option<BExpr> {
    fn go(e: &mut BExpr, d: isize) -> bool {
        match e {
            BExpr::Const(_) | BExpr::UnknownLit(..) | BExpr::Param(_) => true,
            BExpr::Col { depth, .. } => {
                *depth = (*depth as isize + d) as usize;
                true
            }
            BExpr::Cast { expr, .. } | BExpr::Unary { expr, .. } => go(expr, d),
            BExpr::Binary { left, right, .. } => go(left, d) && go(right, d),
            BExpr::Func { args, .. } => args.iter_mut().all(|a| go(a, d)),
            _ => false,
        }
    }
    if go(&mut e, -1) {
        Some(e)
    } else {
        None
    }
}

fn split_and(e: BExpr, out: &mut Vec<BExpr>) {
    match e {
        BExpr::Binary { op: BinaryOp::And, left, right, .. } => {
            split_and(*left, out);
            split_and(*right, out);
        }
        e => out.push(e),
    }
}

fn and_all(mut v: Vec<BExpr>) -> Option<BExpr> {
    if v.is_empty() {
        return None;
    }
    let mut e = v.remove(0);
    for x in v {
        e = BExpr::Binary { op: BinaryOp::And, left: Box::new(e), right: Box::new(x), ty: DataType::Bool };
    }
    Some(e)
}

/// Build a join node, using a hash join when the condition has equi-join keys.
fn make_join(left: Plan, right: Plan, kind: JoinKind, cond: Option<BExpr>, lw: usize, rw: usize) -> Plan {
    let Some(cond) = cond else {
        return Plan::NestedLoop { left: Box::new(left), right: Box::new(right), kind, cond: None, lwidth: lw, rwidth: rw };
    };
    let mut parts = Vec::new();
    split_and(cond, &mut parts);
    let mut lkeys = Vec::new();
    let mut rkeys = Vec::new();
    let mut extra = Vec::new();
    let side = |e: &BExpr| -> Option<bool> {
        // Some(true) => only left columns, Some(false) => only right columns
        if e.has_subplan() {
            return None;
        }
        let mut l = false;
        let mut r = false;
        e.walk_cols(0, &mut |d, i| {
            if d == 0 {
                if i < lw {
                    l = true
                } else {
                    r = true
                }
            }
        });
        match (l, r) {
            (true, false) => Some(true),
            (false, true) => Some(false),
            _ => None,
        }
    };
    for p in parts {
        let mut taken = false;
        if let BExpr::Binary { op: BinaryOp::Eq, left: a, right: b, .. } = &p {
            match (side(a), side(b)) {
                (Some(true), Some(false)) => {
                    lkeys.push(clone_simple(a));
                    let mut rb = clone_simple(b);
                    rb.shift_cols(lw);
                    rkeys.push(rb);
                    taken = true;
                }
                (Some(false), Some(true)) => {
                    lkeys.push(clone_simple(b));
                    let mut ra = clone_simple(a);
                    ra.shift_cols(lw);
                    rkeys.push(ra);
                    taken = true;
                }
                _ => {}
            }
        }
        if !taken {
            extra.push(p);
        }
    }
    let kind = if kind == JoinKind::Cross { JoinKind::Inner } else { kind };
    if lkeys.is_empty() {
        return Plan::NestedLoop { left: Box::new(left), right: Box::new(right), kind, cond: and_all(extra), lwidth: lw, rwidth: rw };
    }
    Plan::HashJoin { left: Box::new(left), right: Box::new(right), kind, lkeys, rkeys, extra: and_all(extra), lwidth: lw, rwidth: rw }
}

fn cast_plan(plan: Plan, cols: &[ColInfo], types: &[DataType]) -> Plan {
    if cols.iter().zip(types).all(|(c, t)| c.ty == *t) {
        return plan;
    }
    let exprs = cols
        .iter()
        .zip(types)
        .enumerate()
        .map(|(i, (c, t))| {
            let col = BExpr::Col { depth: 0, idx: i };
            if c.ty == *t { col } else { BExpr::Cast { expr: Box::new(col), ty: *t } }
        })
        .collect();
    Plan::Project { input: Box::new(plan), exprs }
}

/// Location used for errors raised while binding this expression.
/// Does the expression contain a window function call?
fn contains_window(e: &Expr) -> bool {
    match e {
        Expr::Window { .. } => true,
        Expr::Function { args, .. } => args.iter().any(contains_window),
        Expr::Literal(..) | Expr::Column { .. } | Expr::Param(_) => false,
        Expr::Unary { expr, .. } | Expr::IsNull { expr, .. } | Expr::IsBool { expr, .. } | Expr::Cast { expr, .. } => contains_window(expr),
        Expr::Binary { left, right, .. } | Expr::IsDistinctFrom { left, right, .. } => contains_window(left) || contains_window(right),
        Expr::Between { expr, low, high, .. } => contains_window(expr) || contains_window(low) || contains_window(high),
        Expr::InList { expr, list, .. } => contains_window(expr) || list.iter().any(contains_window),
        Expr::InSubquery { expr, .. } => contains_window(expr),
        Expr::Exists { .. } | Expr::ScalarSubquery(..) => false,
        Expr::Like { expr, pattern, .. } => contains_window(expr) || contains_window(pattern),
        Expr::Case { operand, whens, else_expr } => {
            operand.as_deref().is_some_and(contains_window)
                || whens.iter().any(|(a, b)| contains_window(a) || contains_window(b))
                || else_expr.as_deref().is_some_and(contains_window)
        }
    }
}

fn expr_loc(e: &Expr) -> Loc {
    match e {
        Expr::Literal(_, l) | Expr::ScalarSubquery(_, l) => *l,
        Expr::Column { loc, .. }
        | Expr::Unary { loc, .. }
        | Expr::Binary { loc, .. }
        | Expr::InSubquery { loc, .. }
        | Expr::Exists { loc, .. }
        | Expr::Cast { loc, .. }
        | Expr::Window { loc, .. }
        | Expr::Function { loc, .. } => *loc,
        _ => Loc::none(),
    }
}

/// Location of output expression `k` of a set-operation branch.
fn set_expr_col_loc(body: &SetExpr, k: usize) -> Loc {
    match body {
        SetExpr::SetOp { left, .. } => set_expr_col_loc(left, k),
        SetExpr::Query(q) => set_expr_col_loc(&q.body, k),
        SetExpr::Select(s) => match s.projection.get(k) {
            Some(SelectItem::Expr { expr, .. }) => expr.start_loc(),
            _ => Loc::none(),
        },
        SetExpr::Values(rows) => rows.first().and_then(|r| r.get(k)).map(|e| e.start_loc()).unwrap_or_default(),
    }
}

/// Location of the first output expression of a set-operation branch.
fn set_expr_first_loc(body: &SetExpr) -> Loc {
    match body {
        SetExpr::SetOp { left, .. } => set_expr_first_loc(left),
        SetExpr::Query(q) => set_expr_first_loc(&q.body),
        SetExpr::Select(s) => match s.projection.first() {
            Some(SelectItem::Expr { expr, .. }) => expr.start_loc(),
            _ => Loc::none(),
        },
        SetExpr::Values(rows) => rows.first().and_then(|r| r.first()).map(|e| e.start_loc()).unwrap_or_default(),
    }
}

/// bpchar values compare and convert to text without trailing spaces.
fn bpchar_trim(b: BExpr) -> BExpr {
    BExpr::Func { name: "__bpchar_trim__".into(), args: vec![b], ty: DataType::Text }
}

/// get_typavgwidth() for types without statistics.
fn type_avg_width(ty: DataType) -> i64 {
    match ty {
        DataType::Bool => 1,
        DataType::Int2 => 2,
        DataType::Int4 | DataType::Float4 => 4,
        DataType::Int8 | DataType::Float8 => 8,
        DataType::Char(Some(n)) => n as i64 * 4 + 4,
        DataType::Varchar(Some(n)) => {
            let max = n as i64 * 4 + 4;
            if max <= 32 {
                max
            } else if max < 1000 {
                32 + (max - 32) / 2
            } else {
                32 + (1000 - 32) / 2
            }
        }
        DataType::Numeric(Some((p, _))) => {
            // numeric_maximum_size(): header + base-10000 digits
            let ndigits = (p as i64 + 3) / 4 + 1;
            let max = 8 + ndigits * 2;
            if max <= 32 { max } else { 32 + (max - 32) / 2 }
        }
        _ => 32,
    }
}

fn levenshtein(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for i in 1..=a.len() {
        let mut cur = vec![i; b.len() + 1];
        for j in 1..=b.len() {
            let sub = prev[j - 1] + usize::from(a[i - 1] != b[j - 1]);
            cur[j] = sub.min(prev[j] + 1).min(cur[j - 1] + 1);
        }
        prev = cur;
    }
    prev[b.len()]
}

/// Rename the output columns of a CTE according to its column list.
fn apply_cte_columns(cte: &Cte, mut pq: PlannedQuery) -> Result<PlannedQuery> {
    if cte.columns.len() > pq.cols.len() {
        return Err(PgError::new(
            "42P10",
            format!(
                "WITH query \"{}\" has {} columns available but {} columns specified",
                cte.name,
                pq.cols.len(),
                cte.columns.len()
            ),
        )
        .at_loc(cte.loc));
    }
    for (c, n) in pq.cols.iter_mut().zip(&cte.columns) {
        c.name = n.clone();
    }
    Ok(pq)
}

/// Does the query mention table `name` anywhere (used to detect
/// self-references in WITH RECURSIVE)?
fn references_table(q: &Query, name: &str) -> bool {
    let needle = format!("Table {{ name: {:?},", name);
    format!("{q:?}").contains(&needle)
}

/// Set-returning functions in the select list become LATERAL FROM items
/// (`select generate_series(1,3)` = `select generate_series from generate_series(1,3)`).
/// Only one such call per query, at the top level of a select item.
fn rewrite_srf(sel: &Select) -> Result<Option<Select>> {
    const SRF: [&str; 8] = [
        "generate_series",
        "generate_subscripts",
        "unnest",
        "regexp_split_to_table",
        "string_to_table",
        "json_array_elements",
        "jsonb_array_elements",
        "json_array_elements_text",
    ];
    let is_srf = |e: &Expr| matches!(e, Expr::Function { name, .. } if SRF.contains(&name.as_str()) || name == "jsonb_array_elements_text");
    let n = sel.projection.iter().filter(|p| matches!(p, SelectItem::Expr { expr, .. } if is_srf(expr))).count();
    if n == 0 {
        return Ok(None);
    }
    if n > 1 {
        return Err(PgError::new("0A000", "more than one set-returning function in the select list is not supported"));
    }
    let mut out = sel.clone();
    for item in out.projection.iter_mut() {
        if let SelectItem::Expr { expr, alias } = item {
            if is_srf(expr) {
                let Expr::Function { name, args, loc, .. } = expr.clone() else { unreachable!() };
                out.from.push(TableRef::Function {
                    name: name.clone(),
                    args,
                    alias: Some("__srf".into()),
                    column_aliases: vec![name.clone()],
                    lateral: true,
                    loc,
                });
                if alias.is_none() {
                    *alias = Some(name.clone());
                }
                *expr = Expr::Column { table: Some("__srf".into()), name, loc };
            }
        }
    }
    Ok(Some(out))
}
