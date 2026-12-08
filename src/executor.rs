//! Plan execution and expression evaluation (executor/ and utils/adt/ in
//! PostgreSQL). Plans are executed eagerly: each node materialises its rows.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use crate::ast::{BinaryOp, JoinKind, SetOp, UnaryOp};
use crate::error::{PgError, Result};
use crate::plan::*;
use crate::storage::heap::Key;
use crate::storage::mvcc::Snapshot;
use crate::storage::{Storage, Transaction};
use crate::types::{check_int_range, DataType, RowKey, Value};

pub struct Env<'a> {
    pub row: &'a [Value],
    pub parent: Option<&'a Env<'a>>,
}

impl<'a> Env<'a> {
    fn lookup(&self, depth: usize, idx: usize) -> Result<Value> {
        let mut e = self;
        for _ in 0..depth {
            e = e.parent.ok_or_else(|| PgError::internal("bad outer reference"))?;
        }
        e.row.get(idx).cloned().ok_or_else(|| PgError::internal(format!("bad column index {idx}")))
    }
}

const EMPTY: &[Value] = &[];

pub struct Executor<'a> {
    pub st: &'a mut Storage,
    pub tx: &'a mut Transaction,
    pub snap: Snapshot,
    pub params: &'a [Value],
    ctes: HashMap<usize, Rc<Vec<Row>>>,
    worktables: HashMap<usize, Rc<Vec<Row>>>,
}

impl<'a> Executor<'a> {
    pub fn new(st: &'a mut Storage, tx: &'a mut Transaction, params: &'a [Value]) -> Self {
        let snap = st.snapshot(tx);
        Executor { st, tx, snap, params, ctes: HashMap::new(), worktables: HashMap::new() }
    }

    pub fn exec(&mut self, plan: &Plan, env: Option<&Env>) -> Result<Vec<Row>> {
        match plan {
            Plan::Result => Ok(vec![vec![]]),
            Plan::SeqScan { oid, with_tid, .. } => {
                let rows = self
                    .st
                    .scan(*oid, &self.snap)?
                    .map(|(tid, v)| {
                        let mut r = v.to_vec();
                        if *with_tid {
                            r.push(Value::Int(tid as i64));
                        }
                        r
                    })
                    .collect();
                Ok(rows)
            }
            Plan::IndexScan { oid, index_no, key, with_tid, .. } => {
                let mut kv = Vec::new();
                {
                    let kenv = Env { row: EMPTY, parent: env };
                    for k in key {
                        kv.push(self.eval(k, &kenv)?);
                    }
                }
                if kv.iter().any(|v| v.is_null()) {
                    return Ok(vec![]);
                }
                let rows = self.st.index_lookup(*oid, *index_no, &Key(kv), &self.snap)?;
                Ok(rows
                    .into_iter()
                    .map(|(tid, mut v)| {
                        if *with_tid {
                            v.push(Value::Int(tid as i64));
                        }
                        v
                    })
                    .collect())
            }
            Plan::Values { rows } => {
                let venv = Env { row: EMPTY, parent: env };
                let mut out = Vec::new();
                for r in rows {
                    let mut row = Vec::with_capacity(r.len());
                    for e in r {
                        row.push(self.eval(e, &venv)?);
                    }
                    out.push(row);
                }
                Ok(out)
            }
            Plan::WorkTableScan { id, .. } => {
                let rows = self.worktables.get(id).ok_or_else(|| PgError::internal("work table not set"))?;
                Ok(rows.as_ref().clone())
            }
            Plan::RecursiveUnion { id, nonrec, rec, all } => {
                let mut seen: HashSet<RowKey> = HashSet::new();
                let mut result = Vec::new();
                let mut working = Vec::new();
                for r in self.exec(nonrec, env)? {
                    if *all || seen.insert(row_key(r.iter())) {
                        result.push(r.clone());
                        working.push(r);
                    }
                }
                while !working.is_empty() {
                    self.worktables.insert(*id, Rc::new(std::mem::take(&mut working)));
                    for r in self.exec(rec, env)? {
                        if *all || seen.insert(row_key(r.iter())) {
                            result.push(r.clone());
                            working.push(r);
                        }
                    }
                }
                self.worktables.remove(id);
                Ok(result)
            }
            Plan::CteScan { id, .. } => {
                let rows = self.ctes.get(id).ok_or_else(|| PgError::internal("CTE not computed"))?;
                Ok(rows.as_ref().clone())
            }
            Plan::Filter { input, pred } => {
                if let Plan::SeqScan { oid, with_tid, .. } = &**input {
                    if let Some(rows) = self.scan_fused(*oid, *with_tid, Some(pred), None, env)? {
                        return Ok(rows);
                    }
                }
                let rows = self.exec(input, env)?;
                let mut out = Vec::with_capacity(rows.len());
                for r in rows {
                    let keep = {
                        let e = Env { row: &r, parent: env };
                        self.eval(pred, &e)?.as_bool()? == Some(true)
                    };
                    if keep {
                        out.push(r);
                    }
                }
                Ok(out)
            }
            Plan::Project { input, exprs } => {
                let fused = match &**input {
                    Plan::SeqScan { oid, with_tid, .. } => self.scan_fused(*oid, *with_tid, None, Some(exprs), env)?,
                    Plan::Filter { input: scan, pred } => match &**scan {
                        Plan::SeqScan { oid, with_tid, .. } => self.scan_fused(*oid, *with_tid, Some(pred), Some(exprs), env)?,
                        _ => None,
                    },
                    _ => None,
                };
                if let Some(rows) = fused {
                    return Ok(rows);
                }
                let rows = self.exec(input, env)?;
                let mut out = Vec::with_capacity(rows.len());
                for r in &rows {
                    let e = Env { row: r, parent: env };
                    let mut nr = Vec::with_capacity(exprs.len());
                    for x in exprs {
                        nr.push(self.eval(x, &e)?);
                    }
                    out.push(nr);
                }
                Ok(out)
            }
            Plan::Trim { input, n } => {
                let mut rows = self.exec(input, env)?;
                for r in rows.iter_mut() {
                    r.truncate(*n);
                }
                Ok(rows)
            }
            Plan::NestedLoop { left, right, kind, cond, lwidth, rwidth } => {
                let l = self.exec(left, env)?;
                let r = self.exec(right, env)?;
                let mut out = Vec::new();
                let mut rmatched = vec![false; r.len()];
                for lr in &l {
                    let mut matched = false;
                    for (ri, rr) in r.iter().enumerate() {
                        let mut row = lr.clone();
                        row.extend(rr.iter().cloned());
                        let ok = match cond {
                            None => true,
                            Some(c) => {
                                let e = Env { row: &row, parent: env };
                                self.eval(c, &e)?.as_bool()? == Some(true)
                            }
                        };
                        if ok {
                            matched = true;
                            rmatched[ri] = true;
                            out.push(row);
                        }
                    }
                    if !matched && matches!(kind, JoinKind::Left | JoinKind::Full) {
                        let mut row = lr.clone();
                        row.extend(std::iter::repeat_n(Value::Null, *rwidth));
                        out.push(row);
                    }
                }
                if matches!(kind, JoinKind::Right | JoinKind::Full) {
                    for (ri, rr) in r.iter().enumerate() {
                        if !rmatched[ri] {
                            let mut row: Row = std::iter::repeat_n(Value::Null, *lwidth).collect();
                            row.extend(rr.iter().cloned());
                            out.push(row);
                        }
                    }
                }
                Ok(out)
            }
            Plan::HashJoin { left, right, kind, lkeys, rkeys, extra, lwidth, rwidth } => {
                let l = self.exec(left, env)?;
                let r = self.exec(right, env)?;
                // build on the right side
                let mut table: HashMap<RowKey, Vec<usize>> = HashMap::new();
                for (i, rr) in r.iter().enumerate() {
                    let e = Env { row: rr, parent: env };
                    if let Some(k) = self.hash_key(rkeys, &e)? {
                        table.entry(k).or_default().push(i);
                    }
                }
                let mut out = Vec::new();
                let mut rmatched = vec![false; r.len()];
                for lr in &l {
                    let key = {
                        let e = Env { row: lr, parent: env };
                        self.hash_key(lkeys, &e)?
                    };
                    let mut matched = false;
                    if let Some(k) = key {
                        if let Some(cands) = table.get(&k) {
                            for &ri in cands {
                                let mut row = lr.clone();
                                row.extend(r[ri].iter().cloned());
                                let ok = match extra {
                                    None => true,
                                    Some(c) => {
                                        let e = Env { row: &row, parent: env };
                                        self.eval(c, &e)?.as_bool()? == Some(true)
                                    }
                                };
                                if ok {
                                    matched = true;
                                    rmatched[ri] = true;
                                    out.push(row);
                                }
                            }
                        }
                    }
                    if !matched && matches!(kind, JoinKind::Left | JoinKind::Full) {
                        let mut row = lr.clone();
                        row.extend(std::iter::repeat_n(Value::Null, *rwidth));
                        out.push(row);
                    }
                }
                if matches!(kind, JoinKind::Right | JoinKind::Full) {
                    for (ri, rr) in r.iter().enumerate() {
                        if !rmatched[ri] {
                            let mut row: Row = std::iter::repeat_n(Value::Null, *lwidth).collect();
                            row.extend(rr.iter().cloned());
                            out.push(row);
                        }
                    }
                }
                Ok(out)
            }
            Plan::Aggregate { input, groups, aggs, hash } => {
                let mut lookups = Vec::new();
                // Aggregate straight from the stored tuples of a (filtered) scan.
                let scan = match &**input {
                    Plan::SeqScan { oid, with_tid: false, .. } => Some((*oid, None)),
                    Plan::Filter { input: scan, pred } => match &**scan {
                        Plan::SeqScan { oid, with_tid: false, .. } => Some((*oid, Some(pred))),
                        _ => None,
                    },
                    _ => None,
                };
                let fused = match scan {
                    Some((oid, pred)) => {
                        let mut exprs: Vec<&BExpr> = pred.into_iter().chain(groups).collect();
                        for a in aggs.iter() {
                            exprs.extend(a.args.iter().chain(a.filter.as_ref()));
                        }
                        let lk = &mut lookups;
                        self.with_scan(oid, &exprs, |ev, it| ev.aggregate(it.map(|(_, v)| v), pred, groups, aggs, env, lk))?
                    }
                    None => None,
                };
                let out = match fused {
                    Some(out) => out,
                    None => {
                        let rows = self.exec(input, env)?;
                        self.aggregate(rows.into_iter(), None, groups, aggs, env, &mut lookups)?
                    }
                };
                Ok(match hash {
                    Some((types, n)) if out.len() > 1 => {
                        let hashes: Vec<u32> = out.iter().map(|r| crate::pghash::hash_key(&r[..types.len()], types)).collect();
                        let order = crate::pghash::simplehash_order(&hashes, &lookups, *n);
                        let mut slots: Vec<Option<Row>> = out.into_iter().map(Some).collect();
                        order.into_iter().map(|i| slots[i].take().unwrap()).collect()
                    }
                    _ => out,
                })
            }
            Plan::Sort { input, keys } => self.sort(input, keys, None, env),
            Plan::Limit { input, limit, offset } => {
                let (lim, off) = {
                    let e = Env { row: EMPTY, parent: env };
                    let lim = match limit {
                        Some(l) => match self.eval(l, &e)? {
                            Value::Null => None,
                            v => {
                                let n = v.as_i64().unwrap_or(0);
                                if n < 0 {
                                    return Err(PgError::new("2201W", "LIMIT must not be negative"));
                                }
                                Some(n as usize)
                            }
                        },
                        None => None,
                    };
                    let off = match offset {
                        Some(o) => match self.eval(o, &e)? {
                            Value::Null => 0,
                            v => {
                                let n = v.as_i64().unwrap_or(0);
                                if n < 0 {
                                    return Err(PgError::new("2201X", "OFFSET must not be negative"));
                                }
                                n as usize
                            }
                        },
                        None => 0,
                    };
                    (lim, off)
                };
                let rows = match (&**input, lim) {
                    // Top-N: only the first offset+limit rows of the sort are needed.
                    (Plan::Sort { input, keys }, Some(n)) => self.sort(input, keys, Some(off.saturating_add(n)), env)?,
                    (Plan::Trim { input, n: width }, Some(n)) if matches!(**input, Plan::Sort { .. }) => {
                        let Plan::Sort { input, keys } = &**input else { unreachable!() };
                        let mut rows = self.sort(input, keys, Some(off.saturating_add(n)), env)?;
                        rows.iter_mut().for_each(|r| r.truncate(*width));
                        rows
                    }
                    _ => self.exec(input, env)?,
                };
                let it = rows.into_iter().skip(off);
                Ok(match lim {
                    Some(n) => it.take(n).collect(),
                    None => it.collect(),
                })
            }
            Plan::Distinct { input, key_cols } => {
                let rows = self.exec(input, env)?;
                let mut seen = HashSet::new();
                let mut out = Vec::new();
                for r in rows {
                    let k = row_key(key_cols.iter().map(|&i| &r[i]));
                    if seen.insert(k) {
                        out.push(r);
                    }
                }
                Ok(out)
            }
            Plan::SetOp { op, all, left, right } => {
                let l = self.exec(left, env)?;
                let r = self.exec(right, env)?;
                Ok(set_op(*op, *all, l, r))
            }
            Plan::WithCte { ctes, body } => {
                for (id, _, p) in ctes {
                    let rows = self.exec(p, env)?;
                    self.ctes.insert(*id, Rc::new(rows));
                }
                self.exec(body, env)
            }
        }
    }

    /// Sort the input. With `top = Some(k)`, return only the first k rows of
    /// the sorted output, found by partial selection (O(n + k log k)) instead
    /// of a full sort. Ties are broken by input position, which makes the
    /// result identical to the stable full sort.
    fn sort(&mut self, input: &Plan, keys: &[SortKey], top: Option<usize>, env: Option<&Env>) -> Result<Vec<Row>> {
        let rows = self.exec(input, env)?;
        let mut keyed = Vec::with_capacity(rows.len());
        for (pos, r) in rows.into_iter().enumerate() {
            let mut kv = Vec::with_capacity(keys.len());
            {
                let e = Env { row: &r, parent: env };
                for k in keys {
                    kv.push(self.eval(&k.expr, &e)?);
                }
            }
            keyed.push((kv, pos, r));
        }
        let cmp = |(a, ap, _): &(Vec<Value>, usize, Row), (b, bp, _): &(Vec<Value>, usize, Row)| {
            for (i, k) in keys.iter().enumerate() {
                let o = compare_sort(&a[i], &b[i], k.asc, k.nulls_first);
                if o != Ordering::Equal {
                    return o;
                }
            }
            ap.cmp(bp)
        };
        match top {
            Some(k) if k < keyed.len() => {
                if k == 0 {
                    return Ok(Vec::new());
                }
                keyed.select_nth_unstable_by(k - 1, cmp);
                keyed.truncate(k);
                keyed.sort_unstable_by(cmp);
            }
            _ => keyed.sort_unstable_by(cmp),
        }
        Ok(keyed.into_iter().map(|(_, _, r)| r).collect())
    }

    /// Run `f` over the visible tuples of a table *in place* (no copying),
    /// with a detached executor that evaluates `exprs` against them.
    ///
    /// Returns None (the caller runs the plan nodes one by one) when one of
    /// `exprs` needs storage access (subqueries, sequence functions) or refers
    /// to the appended tuple-id column (`with_tid`).
    fn with_scan<T>(
        &mut self,
        oid: crate::storage::catalog::Oid,
        exprs: &[&BExpr],
        f: impl FnOnce(&mut Executor<'_>, &mut dyn Iterator<Item = (crate::storage::heap::Tid, &[Value])>) -> Result<T>,
    ) -> Result<Option<T>> {
        if !exprs.iter().all(|x| is_storage_free(x)) {
            return Ok(None);
        }
        let st: &Storage = self.st;
        let ncols = st.rel(oid)?.def.columns.len();
        let mut uses_tid = false;
        for x in exprs {
            x.walk_cols(0, &mut |d, i| {
                if d == 0 && i >= ncols {
                    uses_tid = true;
                }
            });
        }
        if uses_tid {
            return Ok(None);
        }
        // The expressions cannot reach storage, so evaluate them with a
        // detached executor while the real storage is borrowed by the scan.
        let mut no_st = Storage::in_memory();
        let mut no_tx = Transaction::detached();
        let mut ev = Executor {
            st: &mut no_st,
            tx: &mut no_tx,
            snap: self.snap.clone(),
            params: self.params,
            ctes: HashMap::new(),
            worktables: HashMap::new(),
        };
        let mut it = st.scan(oid, &self.snap)?;
        f(&mut ev, &mut it).map(Some)
    }

    /// Sequential scan with an optional filter and projection fused into it:
    /// rows failing the filter are never copied, and a projection copies only
    /// the values it needs.
    fn scan_fused(
        &mut self,
        oid: crate::storage::catalog::Oid,
        with_tid: bool,
        pred: Option<&BExpr>,
        proj: Option<&[BExpr]>,
        env: Option<&Env>,
    ) -> Result<Option<Vec<Row>>> {
        let exprs: Vec<&BExpr> = pred.into_iter().chain(proj.into_iter().flatten()).collect();
        self.with_scan(oid, &exprs, |ev, it| {
            let mut out = Vec::new();
            for (tid, v) in it {
                let e = Env { row: v, parent: env };
                if let Some(p) = pred {
                    if ev.eval(p, &e)?.as_bool()? != Some(true) {
                        continue;
                    }
                }
                let mut r;
                match proj {
                    Some(xs) => {
                        r = Vec::with_capacity(xs.len());
                        for x in xs {
                            r.push(ev.eval(x, &e)?);
                        }
                    }
                    None => {
                        r = Vec::with_capacity(v.len() + with_tid as usize);
                        r.extend_from_slice(v);
                        if with_tid {
                            r.push(Value::Int(tid as i64));
                        }
                    }
                }
                out.push(r);
            }
            Ok(out)
        })
    }

    fn hash_key(&mut self, keys: &[BExpr], e: &Env) -> Result<Option<RowKey>> {
        let mut s = Vec::with_capacity(keys.len());
        for k in keys {
            let v = self.eval(k, e)?;
            if v.is_null() {
                return Ok(None);
            }
            s.push(v.key_part());
        }
        Ok(Some(s))
    }

    /// Aggregate `rows`, skipping those for which `pred` (if any) is not true.
    fn aggregate<R: AsRef<[Value]>>(
        &mut self,
        rows: impl Iterator<Item = R>,
        pred: Option<&BExpr>,
        groups: &[BExpr],
        aggs: &[AggSpec],
        env: Option<&Env>,
        lookups: &mut Vec<usize>,
    ) -> Result<Vec<Row>> {
        let mut index: HashMap<RowKey, usize> = HashMap::new();
        let mut states: Vec<(Row, Vec<AggWithState>)> = Vec::new();
        let new_accs = || aggs.iter().map(AggAcc::new).collect::<Vec<_>>();
        if groups.is_empty() {
            states.push((vec![], new_accs()));
        }
        for r in rows {
            let e = Env { row: r.as_ref(), parent: env };
            if let Some(p) = pred {
                if self.eval(p, &e)?.as_bool()? != Some(true) {
                    continue;
                }
            }
            let gi = if groups.is_empty() {
                0
            } else {
                let mut gv = Vec::with_capacity(groups.len());
                for g in groups {
                    gv.push(self.eval(g, &e)?);
                }
                let k = row_key(gv.iter());
                match index.get(&k) {
                    Some(&i) => i,
                    None => {
                        states.push((gv, new_accs()));
                        index.insert(k, states.len() - 1);
                        states.len() - 1
                    }
                }
            };
            lookups.push(gi);
            for (ai, spec) in aggs.iter().enumerate() {
                if let Some(f) = &spec.filter {
                    if self.eval(f, &e)? != Value::Bool(true) {
                        continue;
                    }
                }
                let mut args = Vec::with_capacity(spec.args.len());
                for a in &spec.args {
                    args.push(self.eval(a, &e)?);
                }
                states[gi].1[ai].add(spec, args)?;
            }
        }
        let mut out = Vec::with_capacity(states.len());
        for (mut g, accs) in states {
            for (acc, spec) in accs.into_iter().zip(aggs) {
                g.push(acc.finish(spec)?);
            }
            out.push(g);
        }
        Ok(out)
    }

    fn sub_rows(&mut self, sub: &SubPlan, env: &Env) -> Result<Rc<Vec<Row>>> {
        if !sub.correlated {
            if let Some(c) = sub.cache.borrow().as_ref() {
                return Ok(c.clone());
            }
        }
        let rows = Rc::new(self.exec(&sub.plan, Some(env))?);
        if !sub.correlated {
            *sub.cache.borrow_mut() = Some(rows.clone());
        }
        Ok(rows)
    }

    pub fn eval(&mut self, e: &BExpr, env: &Env) -> Result<Value> {
        match e {
            BExpr::Const(v) => Ok(v.clone()),
            BExpr::UnknownLit(t, _) => Ok(Value::Text(t.clone())),
            BExpr::Col { depth, idx } => env.lookup(*depth, *idx),
            BExpr::Param(i) => self
                .params
                .get(*i)
                .cloned()
                .ok_or_else(|| PgError::new("08P01", format!("there is no parameter ${}", i + 1))),
            BExpr::Unary { op, expr, ty } => {
                let v = self.eval(expr, env)?;
                match op {
                    UnaryOp::Not => Ok(match v.as_bool()? {
                        None => Value::Null,
                        Some(b) => Value::Bool(!b),
                    }),
                    UnaryOp::Plus => Ok(v),
                    UnaryOp::Neg => match v {
                        Value::Null => Ok(Value::Null),
                        Value::Int(i) => {
                            let n = i.checked_neg().ok_or_else(|| out_of_range(*ty))?;
                            check_int_range(n, *ty)?;
                            Ok(Value::Int(n))
                        }
                        Value::Float(f) => Ok(Value::Float(-f)),
                        Value::Numeric(n) => Ok(Value::Numeric(n.neg())),
                        other => Err(PgError::new("42883", format!("operator does not exist: - {}", other.type_name()))),
                    },
                }
            }
            BExpr::Binary { op, left, right, ty } => {
                match op {
                    BinaryOp::And => {
                        let l = self.eval(left, env)?.as_bool()?;
                        if l == Some(false) {
                            return Ok(Value::Bool(false));
                        }
                        let r = self.eval(right, env)?.as_bool()?;
                        return Ok(match (l, r) {
                            (_, Some(false)) => Value::Bool(false),
                            (Some(true), Some(true)) => Value::Bool(true),
                            _ => Value::Null,
                        });
                    }
                    BinaryOp::Or => {
                        let l = self.eval(left, env)?.as_bool()?;
                        if l == Some(true) {
                            return Ok(Value::Bool(true));
                        }
                        let r = self.eval(right, env)?.as_bool()?;
                        return Ok(match (l, r) {
                            (_, Some(true)) => Value::Bool(true),
                            (Some(false), Some(false)) => Value::Bool(false),
                            _ => Value::Null,
                        });
                    }
                    _ => {}
                }
                let l = self.eval(left, env)?;
                let r = self.eval(right, env)?;
                binary_op(*op, l, r, *ty)
            }
            BExpr::IsNull { expr, negated } => {
                let v = self.eval(expr, env)?;
                Ok(Value::Bool(v.is_null() != *negated))
            }
            BExpr::IsBool { expr, value, negated } => {
                let v = self.eval(expr, env)?.as_bool()?;
                Ok(Value::Bool((v == *value) != *negated))
            }
            BExpr::IsDistinct { left, right, negated } => {
                let l = self.eval(left, env)?;
                let r = self.eval(right, env)?;
                let distinct = match (l.is_null(), r.is_null()) {
                    (true, true) => false,
                    (true, false) | (false, true) => true,
                    _ => l.sql_cmp(&r)? != Some(Ordering::Equal),
                };
                Ok(Value::Bool(distinct != *negated))
            }
            BExpr::InList { expr, list, negated } => {
                let v = self.eval(expr, env)?;
                if v.is_null() {
                    return Ok(Value::Null);
                }
                let mut saw_null = false;
                for item in list {
                    let x = self.eval(item, env)?;
                    match v.sql_cmp(&x)? {
                        Some(Ordering::Equal) => return Ok(Value::Bool(!*negated)),
                        None => saw_null = true,
                        _ => {}
                    }
                }
                Ok(if saw_null { Value::Null } else { Value::Bool(*negated) })
            }
            BExpr::InSub { expr, sub, negated } => {
                let v = self.eval(expr, env)?;
                let rows = self.sub_rows(sub, env)?;
                if rows.is_empty() {
                    return Ok(Value::Bool(*negated));
                }
                if v.is_null() {
                    return Ok(Value::Null);
                }
                let mut saw_null = false;
                for r in rows.iter() {
                    match v.sql_cmp(&r[0])? {
                        Some(Ordering::Equal) => return Ok(Value::Bool(!*negated)),
                        None => saw_null = true,
                        _ => {}
                    }
                }
                Ok(if saw_null { Value::Null } else { Value::Bool(*negated) })
            }
            BExpr::AnyAll { op, all, expr, sub } => {
                let v = self.eval(expr, env)?;
                let rows = self.sub_rows(sub, env)?;
                if rows.is_empty() {
                    return Ok(Value::Bool(*all));
                }
                let mut saw_null = false;
                for r in rows.iter() {
                    let res = binary_op(*op, v.clone(), r[0].clone(), DataType::Bool)?.as_bool()?;
                    match (res, all) {
                        (Some(true), false) => return Ok(Value::Bool(true)),
                        (Some(false), true) => return Ok(Value::Bool(false)),
                        (None, _) => saw_null = true,
                        _ => {}
                    }
                }
                Ok(if saw_null { Value::Null } else { Value::Bool(*all) })
            }
            BExpr::Exists { sub, negated } if sub.hashed.is_some() => {
                let h = sub.hashed.as_ref().unwrap();
                let mut key = Vec::with_capacity(h.outer_keys.len());
                for k in &h.outer_keys {
                    let v = self.eval(k, env)?;
                    if v.is_null() {
                        // `=` with NULL never matches
                        return Ok(Value::Bool(*negated));
                    }
                    key.push(v.key_part());
                }
                let set = match h.set.borrow().as_ref() {
                    Some(s) => Some(s.clone()),
                    None => None,
                };
                let set = match set {
                    Some(s) => s,
                    None => {
                        let rows = self.exec(&h.plan, Some(env))?;
                        let mut s = HashSet::with_capacity(rows.len());
                        'rows: for r in rows {
                            let mut k = Vec::with_capacity(r.len());
                            for v in &r {
                                if v.is_null() {
                                    continue 'rows;
                                }
                                k.push(v.key_part());
                            }
                            s.insert(k);
                        }
                        let s = Rc::new(s);
                        *h.set.borrow_mut() = Some(s.clone());
                        s
                    }
                };
                Ok(Value::Bool(set.contains(&key) != *negated))
            }
            BExpr::Exists { sub, negated } => {
                let rows = self.sub_rows(sub, env)?;
                Ok(Value::Bool(rows.is_empty() == *negated))
            }
            BExpr::ScalarSub(sub) => {
                let rows = self.sub_rows(sub, env)?;
                match rows.len() {
                    0 => Ok(Value::Null),
                    1 => Ok(rows[0][0].clone()),
                    _ => Err(PgError::new("21000", "more than one row returned by a subquery used as an expression")),
                }
            }
            BExpr::Like { expr, pattern, negated, ci } => {
                let v = self.eval(expr, env)?;
                let p = self.eval(pattern, env)?;
                if v.is_null() || p.is_null() {
                    return Ok(Value::Null);
                }
                let m = match (&v, &p) {
                    (Value::Text(s), Value::Text(p)) if !*ci => like_match(s, p)?,
                    _ if *ci => like_match(&v.to_text().to_lowercase(), &p.to_text().to_lowercase())?,
                    _ => like_match(&v.to_text(), &p.to_text())?,
                };
                Ok(Value::Bool(m != *negated))
            }
            BExpr::Case { operand, whens, else_expr } => {
                let op = match operand {
                    Some(o) => Some(self.eval(o, env)?),
                    None => None,
                };
                for (c, r) in whens {
                    let cv = self.eval(c, env)?;
                    let hit = match &op {
                        Some(ov) => ov.sql_cmp(&cv)? == Some(Ordering::Equal),
                        None => cv.as_bool()? == Some(true),
                    };
                    if hit {
                        return self.eval(r, env);
                    }
                }
                match else_expr {
                    Some(e) => self.eval(e, env),
                    None => Ok(Value::Null),
                }
            }
            BExpr::Cast { expr, ty } => {
                let v = self.eval(expr, env)?;
                v.cast(*ty)
            }
            BExpr::Func { name, args, ty } => {
                let mut vals = Vec::with_capacity(args.len());
                for a in args {
                    vals.push(self.eval(a, env)?);
                }
                self.call_function(name, vals, *ty)
            }
        }
    }

    fn call_function(&mut self, name: &str, a: Vec<Value>, ty: DataType) -> Result<Value> {
        // functions that handle NULL themselves
        match name {
            "__assign__" => return a[0].assign(ty),
            "__float4_numeric__" => {
                return Ok(match &a[0] {
                    Value::Float(f) => Value::Numeric(crate::numeric::Numeric::from_f32(*f)?),
                    v => v.clone(),
                })
            }
            "__bpchar_trim__" => {
                return Ok(match &a[0] {
                    Value::Text(t) => Value::Text(t.trim_end_matches(' ').to_string()),
                    v => v.clone(),
                })
            }
            "coalesce" => return Ok(a.into_iter().find(|v| !v.is_null()).unwrap_or(Value::Null)),
            "nullif" => {
                return Ok(if !a[0].is_null() && a[0].sql_cmp(&a[1])? == Some(Ordering::Equal) {
                    Value::Null
                } else {
                    a[0].clone()
                })
            }
            "greatest" | "least" => {
                let mut best: Option<Value> = None;
                for v in a.into_iter().filter(|v| !v.is_null()) {
                    best = Some(match best {
                        None => v,
                        Some(b) => {
                            let o = v.sql_cmp(&b)?.unwrap_or(Ordering::Equal);
                            if (name == "greatest" && o == Ordering::Greater) || (name == "least" && o == Ordering::Less) { v } else { b }
                        }
                    });
                }
                return Ok(best.unwrap_or(Value::Null));
            }
            "concat" => return Ok(Value::Text(a.iter().filter(|v| !v.is_null()).map(|v| v.to_text()).collect())),
            "concat_ws" => {
                if a[0].is_null() {
                    return Ok(Value::Null);
                }
                let sep = a[0].to_text();
                let parts: Vec<String> = a[1..].iter().filter(|v| !v.is_null()).map(|v| v.to_text()).collect();
                return Ok(Value::Text(parts.join(&sep)));
            }
            "version" => {
                return Ok(Value::Text(format!(
                    "PostgreSQL 16.0 (pgrs {}, a Rust port) on {}, 64-bit",
                    env!("CARGO_PKG_VERSION"),
                    std::env::consts::ARCH
                )))
            }
            "current_database" | "current_catalog" => return Ok(Value::Text("postgres".into())),
            "current_user" | "session_user" | "user" => return Ok(Value::Text("postgres".into())),
            "current_schema" => return Ok(Value::Text("public".into())),
            "pi" => return Ok(Value::Float(std::f64::consts::PI)),
            "random" => return Ok(Value::Float(rand_f64())),
            "gen_random_uuid" => {
                let mut b = [0u8; 16];
                for x in b.iter_mut() {
                    *x = (rand_f64() * 256.0) as u8;
                }
                b[6] = (b[6] & 0x0f) | 0x40;
                b[8] = (b[8] & 0x3f) | 0x80;
                let h: Vec<String> = b.iter().map(|x| format!("{x:02x}")).collect();
                let h = h.concat();
                return Ok(Value::Text(format!("{}-{}-{}-{}-{}", &h[0..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32])));
            }
            _ => {}
        }
        // strict functions: NULL in, NULL out
        if a.iter().any(|v| v.is_null()) {
            return Ok(Value::Null);
        }
        let s = |i: usize| a[i].to_text();
        let int = |i: usize| a[i].as_i64().unwrap_or(0);
        let fl = |i: usize| a[i].as_f64().unwrap_or(0.0);
        let num = |i: usize| to_numeric(&a[i]);
        let is_num = matches!(ty, DataType::Numeric(_));
        Ok(match name {
            "lower" => Value::Text(s(0).to_lowercase()),
            "upper" => Value::Text(s(0).to_uppercase()),
            "initcap" => {
                let mut out = String::new();
                let mut prev_alnum = false;
                for c in s(0).chars() {
                    if prev_alnum { out.extend(c.to_lowercase()) } else { out.extend(c.to_uppercase()) }
                    prev_alnum = c.is_alphanumeric();
                }
                Value::Text(out)
            }
            "reverse" => Value::Text(s(0).chars().rev().collect()),
            "length" | "char_length" | "character_length" => Value::Int(s(0).chars().count() as i64),
            "octet_length" => Value::Int(s(0).len() as i64),
            "ascii" => Value::Int(s(0).chars().next().map(|c| c as i64).unwrap_or(0)),
            "chr" => {
                let c = char::from_u32(int(0) as u32).ok_or_else(|| PgError::new("54000", "requested character too large for encoding"))?;
                if int(0) == 0 {
                    return Err(PgError::new("54000", "null character not permitted"));
                }
                Value::Text(c.to_string())
            }
            "md5" => Value::Text(md5_hex(s(0).as_bytes())),
            "quote_ident" => {
                let x = s(0);
                let simple = !x.is_empty()
                    && x.chars().next().is_some_and(|c| c.is_ascii_lowercase() || c == '_')
                    && x.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
                Value::Text(if simple { x } else { format!("\"{}\"", x.replace('"', "\"\"")) })
            }
            "quote_literal" => Value::Text(format!("'{}'", s(0).replace('\'', "''"))),
            "btrim" | "ltrim" | "rtrim" => {
                let chars: Vec<char> = if a.len() > 1 { s(1).chars().collect() } else { vec![' '] };
                let x = s(0);
                let r = match name {
                    "btrim" => x.trim_matches(|c| chars.contains(&c)),
                    "ltrim" => x.trim_start_matches(|c| chars.contains(&c)),
                    _ => x.trim_end_matches(|c| chars.contains(&c)),
                };
                Value::Text(r.to_string())
            }
            "strpos" => {
                let h = s(0);
                let n = s(1);
                Value::Int(match h.find(&n) {
                    Some(b) => h[..b].chars().count() as i64 + 1,
                    None => 0,
                })
            }
            "substr" => {
                let chars: Vec<char> = s(0).chars().collect();
                let start = int(1);
                let (from, to) = if a.len() > 2 {
                    let len = int(2);
                    if len < 0 {
                        return Err(PgError::new("22011", "negative substring length not allowed"));
                    }
                    (start, start.saturating_add(len))
                } else {
                    (start, i64::MAX)
                };
                let from = (from.max(1) - 1) as usize;
                let to = (to.max(1) - 1).min(chars.len() as i64) as usize;
                Value::Text(if from >= to || from >= chars.len() { String::new() } else { chars[from..to].iter().collect() })
            }
            "left" | "right" => {
                let chars: Vec<char> = s(0).chars().collect();
                let n = int(1);
                let len = chars.len() as i64;
                let k = if n >= 0 { n.min(len) } else { (len + n).max(0) } as usize;
                Value::Text(if name == "left" { chars[..k].iter().collect() } else { chars[chars.len() - k..].iter().collect() })
            }
            "repeat" => Value::Text(s(0).repeat(int(1).max(0) as usize)),
            "lpad" | "rpad" => {
                let x: Vec<char> = s(0).chars().collect();
                let n = int(1).max(0) as usize;
                let fill: Vec<char> = if a.len() > 2 { s(2).chars().collect() } else { vec![' '] };
                if x.len() >= n {
                    Value::Text(x[..n].iter().collect())
                } else if fill.is_empty() {
                    Value::Text(x.iter().collect())
                } else {
                    let pad: String = fill.iter().cycle().take(n - x.len()).collect();
                    let body: String = x.iter().collect();
                    Value::Text(if name == "lpad" { pad + &body } else { body + &pad })
                }
            }
            "replace" => {
                let from = s(1);
                Value::Text(if from.is_empty() { s(0) } else { s(0).replace(&from, &s(2)) })
            }
            "translate" => {
                let from: Vec<char> = s(1).chars().collect();
                let to: Vec<char> = s(2).chars().collect();
                Value::Text(
                    s(0).chars()
                        .filter_map(|c| match from.iter().position(|f| *f == c) {
                            Some(i) => to.get(i).copied(),
                            None => Some(c),
                        })
                        .collect(),
                )
            }
            "split_part" => {
                let n = int(2);
                if n == 0 {
                    return Err(PgError::new("22023", "field position must not be zero"));
                }
                let x = s(0);
                let d = s(1);
                let parts: Vec<&str> = if d.is_empty() { vec![x.as_str()] } else { x.split(d.as_str()).collect() };
                let idx = if n > 0 { n - 1 } else { parts.len() as i64 + n };
                Value::Text(parts.get(idx as usize).filter(|_| idx >= 0).map(|p| p.to_string()).unwrap_or_default())
            }
            "starts_with" => Value::Bool(s(0).starts_with(&s(1))),
            "abs" => match &a[0] {
                Value::Int(i) => {
                    let r = i.checked_abs().ok_or_else(|| out_of_range(ty))?;
                    check_int_range(r, ty)?;
                    Value::Int(r)
                }
                Value::Float(f) => Value::Float(f.abs()),
                Value::Numeric(n) => Value::Numeric(n.abs()),
                v => v.clone(),
            },
            "sign" => {
                if is_num {
                    Value::Numeric(num(0)?.sign())
                } else {
                    let f = fl(0);
                    Value::Float(if f > 0.0 { 1.0 } else if f < 0.0 { -1.0 } else { 0.0 })
                }
            }
            "round" | "trunc" => {
                let d = if a.len() > 1 { int(1) } else { 0 };
                if is_num {
                    let n = num(0)?;
                    Value::Numeric(if name == "round" { n.round(d) } else { n.trunc(d) })
                } else {
                    let f = fl(0);
                    Value::Float(if name == "round" { f.round_ties_even() } else { f.trunc() })
                }
            }
            "ceil" | "ceiling" | "floor" => {
                if is_num {
                    let n = num(0)?;
                    Value::Numeric(if name == "floor" { n.floor() } else { n.ceil() })
                } else {
                    let f = fl(0);
                    Value::Float(if name == "floor" { f.floor() } else { f.ceil() })
                }
            }
            "sqrt" if is_num => Value::Numeric(num(0)?.sqrt()?),
            "exp" if is_num => Value::Numeric(num(0)?.exp()?),
            "ln" if is_num => Value::Numeric(num(0)?.ln()?),
            "log" if is_num && a.len() == 1 => Value::Numeric(crate::numeric::Numeric::log(&crate::numeric::Numeric::from_i64(10), &num(0)?)?),
            "log" if is_num => Value::Numeric(crate::numeric::Numeric::log(&num(0)?, &num(1)?)?),
            "power" | "pow" if is_num => Value::Numeric(num(0)?.pow(&num(1)?)?),
            "sqrt" => {
                if fl(0) < 0.0 {
                    return Err(PgError::new("2201F", "cannot take square root of a negative number"));
                }
                Value::Float(fl(0).sqrt())
            }
            "cbrt" => Value::Float(fl(0).cbrt()),
            "exp" => Value::Float(fl(0).exp()),
            "ln" | "log" => {
                let f = fl(0);
                if f == 0.0 {
                    return Err(PgError::new("2201E", "cannot take logarithm of zero"));
                }
                if f < 0.0 {
                    return Err(PgError::new("2201E", "cannot take logarithm of a negative number"));
                }
                Value::Float(if name == "ln" { f.ln() } else { f.log10() })
            }
            "sin" => Value::Float(fl(0).sin()),
            "cos" => Value::Float(fl(0).cos()),
            "tan" => Value::Float(fl(0).tan()),
            "atan2" => Value::Float(fl(0).atan2(fl(1))),
            "degrees" => Value::Float(fl(0).to_degrees()),
            "radians" => Value::Float(fl(0).to_radians()),
            "power" | "pow" => {
                let (x, y) = (fl(0), fl(1));
                if x == 0.0 && y < 0.0 {
                    return Err(PgError::new("2201F", "zero raised to a negative power is undefined"));
                }
                if x < 0.0 && y.fract() != 0.0 {
                    return Err(PgError::new("2201F", "a negative number raised to a non-integer power yields a complex result"));
                }
                Value::Float(x.powf(y))
            }
            "mod" => binary_op(BinaryOp::Mod, a[0].clone(), a[1].clone(), ty)?,
            "div" => {
                Value::Numeric(num(0)?.div_trunc(&num(1)?)?)
            }
            "to_hex" => Value::Text(format!("{:x}", int(0))),
            "nextval" => {
                let n = s(0);
                Value::Int(self.st.nextval(self.tx, &n)?)
            }
            "currval" => {
                let n = s(0);
                if !self.st.sequences.contains_key(&n) {
                    return Err(PgError::new("42P01", format!("relation \"{n}\" does not exist")));
                }
                match self.tx.currvals.get(&n) {
                    Some(v) => Value::Int(*v),
                    None => return Err(PgError::new("55000", format!("currval of sequence \"{n}\" is not yet defined in this session"))),
                }
            }
            "setval" => {
                let n = s(0);
                let called = if a.len() > 2 { a[2].as_bool()?.unwrap_or(true) } else { true };
                Value::Int(self.st.setval(self.tx, &n, int(1), called)?)
            }
            _ => return Err(PgError::new("42883", format!("function {name} does not exist"))),
        })
    }
}

fn out_of_range(ty: DataType) -> PgError {
    PgError::new("22003", format!("{} out of range", ty.name()))
}

pub fn to_numeric(v: &Value) -> Result<crate::numeric::Numeric> {
    use crate::numeric::Numeric;
    match v {
        Value::Numeric(n) => Ok(n.clone()),
        Value::Int(i) => Ok(Numeric::from_i64(*i)),
        Value::Float(f) => Numeric::from_f64(*f),
        Value::Text(t) => Numeric::parse(t),
        other => Err(PgError::new("42846", format!("cannot cast type {} to numeric", other.type_name()))),
    }
}

pub fn binary_op(op: BinaryOp, l: Value, r: Value, ty: DataType) -> Result<Value> {
    use BinaryOp::*;
    if l.is_null() || r.is_null() {
        return Ok(Value::Null);
    }
    match op {
        Eq | NotEq | Lt | LtEq | Gt | GtEq => {
            let o = l.sql_cmp(&r)?;
            let Some(o) = o else { return Ok(Value::Null) };
            let b = match op {
                Eq => o == Ordering::Equal,
                NotEq => o != Ordering::Equal,
                Lt => o == Ordering::Less,
                LtEq => o != Ordering::Greater,
                Gt => o == Ordering::Greater,
                GtEq => o != Ordering::Less,
                _ => unreachable!(),
            };
            Ok(Value::Bool(b))
        }
        Concat => Ok(Value::Text(format!("{}{}", l.to_text(), r.to_text()))),
        And | Or => unreachable!(),
        Add | Sub | Mul | Div | Mod | Pow => match ty {
            DataType::Int2 | DataType::Int4 | DataType::Int8 => {
                let (a, b) = (
                    l.as_i64().ok_or_else(|| PgError::internal("non-integer operand"))?,
                    r.as_i64().ok_or_else(|| PgError::internal("non-integer operand"))?,
                );
                let res = match op {
                    Add => a.checked_add(b),
                    Sub => a.checked_sub(b),
                    Mul => a.checked_mul(b),
                    Div => {
                        if b == 0 {
                            return Err(PgError::new("22012", "division by zero"));
                        }
                        a.checked_div(b)
                    }
                    Mod => {
                        if b == 0 {
                            return Err(PgError::new("22012", "division by zero"));
                        }
                        Some(a.checked_rem(b).unwrap_or(0))
                    }
                    _ => unreachable!(),
                }
                .ok_or_else(|| out_of_range(ty))?;
                check_int_range(res, ty)?;
                Ok(Value::Int(res))
            }
            DataType::Float4 | DataType::Float8 => {
                let (a, b) = (l.as_f64().unwrap_or(0.0), r.as_f64().unwrap_or(0.0));
                let res = match op {
                    Add => a + b,
                    Sub => a - b,
                    Mul => a * b,
                    Div => {
                        if b == 0.0 {
                            return Err(PgError::new("22012", "division by zero"));
                        }
                        a / b
                    }
                    Mod => {
                        if b == 0.0 {
                            return Err(PgError::new("22012", "division by zero"));
                        }
                        a % b
                    }
                    Pow => {
                        if a == 0.0 && b < 0.0 {
                            return Err(PgError::new("2201F", "zero raised to a negative power is undefined"));
                        }
                        if a < 0.0 && b.fract() != 0.0 {
                            return Err(PgError::new("2201F", "a negative number raised to a non-integer power yields a complex result"));
                        }
                        a.powf(b)
                    }
                    _ => unreachable!(),
                };
                if res.is_infinite() && !a.is_infinite() && !b.is_infinite() {
                    return Err(PgError::new("22003", "value out of range: overflow"));
                }
                Ok(Value::Float(if ty == DataType::Float4 { res as f32 as f64 } else { res }))
            }
            _ => {
                // numeric
                let (a, b) = (to_numeric(&l)?, to_numeric(&r)?);
                let res = match op {
                    Add => a.add(&b),
                    Sub => a.sub(&b),
                    Mul => a.mul(&b),
                    Div => a.div(&b)?,
                    Mod => a.rem(&b)?,
                    Pow => a.pow(&b)?,
                    _ => unreachable!(),
                };
                Ok(Value::Numeric(res))
            }
        },
    }
}

fn compare_sort(a: &Value, b: &Value, asc: bool, nulls_first: bool) -> Ordering {
    match (a.is_null(), b.is_null()) {
        (true, true) => Ordering::Equal,
        (true, false) => if nulls_first { Ordering::Less } else { Ordering::Greater },
        (false, true) => if nulls_first { Ordering::Greater } else { Ordering::Less },
        _ => {
            let o = a.sort_cmp(b);
            if asc { o } else { o.reverse() }
        }
    }
}

fn row_key<'a>(vals: impl Iterator<Item = &'a Value>) -> RowKey {
    vals.map(Value::key_part).collect()
}

/// True if evaluating `e` never touches storage, the transaction or CTE state:
/// no subqueries and no sequence functions.
fn is_storage_free(e: &BExpr) -> bool {
    match e {
        BExpr::Const(_) | BExpr::UnknownLit(..) | BExpr::Col { .. } | BExpr::Param(_) => true,
        BExpr::InSub { .. } | BExpr::Exists { .. } | BExpr::ScalarSub(_) | BExpr::AnyAll { .. } => false,
        BExpr::Unary { expr, .. } | BExpr::IsNull { expr, .. } | BExpr::IsBool { expr, .. } | BExpr::Cast { expr, .. } => {
            is_storage_free(expr)
        }
        BExpr::Binary { left, right, .. } | BExpr::IsDistinct { left, right, .. } => {
            is_storage_free(left) && is_storage_free(right)
        }
        BExpr::InList { expr, list, .. } => is_storage_free(expr) && list.iter().all(is_storage_free),
        BExpr::Like { expr, pattern, .. } => is_storage_free(expr) && is_storage_free(pattern),
        BExpr::Case { operand, whens, else_expr } => {
            operand.as_deref().is_none_or(is_storage_free)
                && whens.iter().all(|(c, r)| is_storage_free(c) && is_storage_free(r))
                && else_expr.as_deref().is_none_or(is_storage_free)
        }
        BExpr::Func { name, args, .. } => {
            !matches!(name.as_str(), "nextval" | "currval" | "setval" | "lastval") && args.iter().all(is_storage_free)
        }
    }
}

fn set_op(op: SetOp, all: bool, l: Vec<Row>, r: Vec<Row>) -> Vec<Row> {
    match op {
        SetOp::Union => {
            if all {
                let mut l = l;
                l.extend(r);
                l
            } else {
                let mut seen = HashSet::new();
                let mut out = Vec::new();
                for row in l.into_iter().chain(r) {
                    if seen.insert(row_key(row.iter())) {
                        out.push(row);
                    }
                }
                out
            }
        }
        SetOp::Intersect | SetOp::Except => {
            let mut counts: HashMap<RowKey, usize> = HashMap::new();
            for row in &r {
                *counts.entry(row_key(row.iter())).or_default() += 1;
            }
            let mut out = Vec::new();
            let mut emitted = HashSet::new();
            for row in l {
                let k = row_key(row.iter());
                let c = counts.get(&k).copied().unwrap_or(0);
                let keep = if op == SetOp::Intersect {
                    if all {
                        if c > 0 {
                            *counts.get_mut(&k).unwrap() -= 1;
                            true
                        } else {
                            false
                        }
                    } else {
                        c > 0 && emitted.insert(k)
                    }
                } else if all {
                    if c > 0 {
                        *counts.get_mut(&k).unwrap() -= 1;
                        false
                    } else {
                        true
                    }
                } else {
                    c == 0 && emitted.insert(k)
                };
                if keep {
                    out.push(row);
                }
            }
            out
        }
    }
}

/// SQL LIKE with `%`, `_` and backslash escapes.
pub fn like_match(s: &str, p: &str) -> Result<bool> {
    if s.is_ascii() && p.is_ascii() {
        // one byte per character: match the bytes without decoding
        return like_slices(s.as_bytes(), p.as_bytes(), b'%', b'_', b'\\');
    }
    let s: Vec<char> = s.chars().collect();
    let p: Vec<char> = p.chars().collect();
    like_slices(&s, &p, '%', '_', '\\')
}

fn like_slices<T: Copy + PartialEq>(s: &[T], p: &[T], any: T, one: T, esc: T) -> Result<bool> {
    // iterative matcher with backtracking on '%'
    let (mut si, mut pi) = (0usize, 0usize);
    let mut star: Option<(usize, usize)> = None;
    loop {
        if pi < p.len() {
            match p[pi] {
                c if c == any => {
                    star = Some((pi, si));
                    pi += 1;
                    continue;
                }
                c if c == one && si < s.len() => {
                    si += 1;
                    pi += 1;
                    continue;
                }
                c if c == esc => {
                    if pi + 1 >= p.len() {
                        return Err(PgError::new("22025", "LIKE pattern must not end with escape character"));
                    }
                    if si < s.len() && s[si] == p[pi + 1] {
                        si += 1;
                        pi += 2;
                        continue;
                    }
                }
                c if c != one && si < s.len() && s[si] == c => {
                    si += 1;
                    pi += 1;
                    continue;
                }
                _ => {}
            }
        } else if si == s.len() {
            return Ok(true);
        }
        // mismatch: backtrack
        match star {
            Some((sp, ss)) if ss < s.len() => {
                star = Some((sp, ss + 1));
                pi = sp + 1;
                si = ss + 1;
            }
            _ => return Ok(false),
        }
    }
}

// ---------------------------------------------------------------- aggregates

enum AggAcc {
    Count(i64),
    SumInt(i128, bool),
    SumFloat(f64, bool),
    SumNum(crate::numeric::Numeric, bool),
    Avg(f64, i64),
    AvgNum(crate::numeric::Numeric, i64),
    MinMax(Option<Value>),
    Bool(Option<bool>),
    Str(Option<String>),
}

impl AggAcc {
    fn new(spec: &AggSpec) -> AggWithState {
        let acc = match spec.func {
            AggFunc::Count | AggFunc::CountStar => AggAcc::Count(0),
            AggFunc::Sum => match spec.ty {
                DataType::Int8 => AggAcc::SumInt(0, false),
                DataType::Numeric(_) => AggAcc::SumNum(crate::numeric::Numeric::zero(), false),
                _ => AggAcc::SumFloat(0.0, false),
            },
            AggFunc::Avg => match spec.ty {
                DataType::Numeric(_) => AggAcc::AvgNum(crate::numeric::Numeric::zero(), 0),
                _ => AggAcc::Avg(0.0, 0),
            },
            AggFunc::Min | AggFunc::Max => AggAcc::MinMax(None),
            AggFunc::BoolAnd | AggFunc::BoolOr => AggAcc::Bool(None),
            AggFunc::StringAgg => AggAcc::Str(None),
        };
        AggWithState { acc, seen: if spec.distinct { Some(HashSet::new()) } else { None } }
    }
}

struct AggWithState {
    acc: AggAcc,
    seen: Option<HashSet<RowKey>>,
}

impl AggWithState {
    fn add(&mut self, spec: &AggSpec, args: Vec<Value>) -> Result<()> {
        if spec.func == AggFunc::CountStar {
            if let AggAcc::Count(c) = &mut self.acc {
                *c += 1;
            }
            return Ok(());
        }
        let v = args[0].clone();
        if v.is_null() {
            return Ok(());
        }
        if let Some(seen) = &mut self.seen {
            if !seen.insert(row_key(args.iter())) {
                return Ok(());
            }
        }
        match &mut self.acc {
            AggAcc::Count(c) => *c += 1,
            AggAcc::SumInt(s, any) => {
                *s += v.as_i64().unwrap_or(0) as i128;
                *any = true;
            }
            AggAcc::SumFloat(s, any) => {
                *s += v.as_f64().unwrap_or(0.0);
                *any = true;
            }
            AggAcc::SumNum(s, any) => {
                *s = s.add(&to_numeric(&v)?);
                *any = true;
            }
            AggAcc::Avg(s, n) => {
                *s += v.as_f64().unwrap_or(0.0);
                *n += 1;
            }
            AggAcc::AvgNum(s, n) => {
                *s = s.add(&to_numeric(&v)?);
                *n += 1;
            }
            AggAcc::MinMax(cur) => {
                let replace = match cur {
                    None => true,
                    Some(c) => {
                        let o = v.sql_cmp(c)?.unwrap_or(Ordering::Equal);
                        // ties take the newer value, like numeric_larger/text_larger
                        (spec.func == AggFunc::Min && o != Ordering::Greater) || (spec.func == AggFunc::Max && o != Ordering::Less)
                    }
                };
                if replace {
                    *cur = Some(v);
                }
            }
            AggAcc::Bool(cur) => {
                let b = v.as_bool()?.unwrap_or(false);
                *cur = Some(match (*cur, spec.func) {
                    (None, _) => b,
                    (Some(c), AggFunc::BoolAnd) => c && b,
                    (Some(c), _) => c || b,
                });
            }
            AggAcc::Str(cur) => {
                let delim = args.get(1).filter(|d| !d.is_null()).map(|d| d.to_text()).unwrap_or_default();
                match cur {
                    None => *cur = Some(v.to_text()),
                    Some(s) => {
                        s.push_str(&delim);
                        s.push_str(&v.to_text());
                    }
                }
            }
        }
        Ok(())
    }

    fn finish(self, spec: &AggSpec) -> Result<Value> {
        Ok(match self.acc {
            AggAcc::Count(c) => Value::Int(c),
            AggAcc::SumInt(s, any) => {
                if !any {
                    Value::Null
                } else {
                    let v = i64::try_from(s).map_err(|_| PgError::new("22003", "bigint out of range"))?;
                    Value::Int(v)
                }
            }
            AggAcc::SumFloat(s, any) => {
                if !any {
                    Value::Null
                } else {
                    Value::Float(if spec.ty == DataType::Float4 { s as f32 as f64 } else { s })
                }
            }
            AggAcc::SumNum(s, any) => {
                if !any {
                    Value::Null
                } else {
                    Value::Numeric(s)
                }
            }
            AggAcc::Avg(s, n) => {
                if n == 0 {
                    Value::Null
                } else {
                    Value::Float(s / n as f64)
                }
            }
            AggAcc::AvgNum(s, n) => {
                if n == 0 {
                    Value::Null
                } else {
                    Value::Numeric(s.div(&crate::numeric::Numeric::from_i64(n))?)
                }
            }
            AggAcc::MinMax(v) => v.unwrap_or(Value::Null),
            AggAcc::Bool(b) => b.map(Value::Bool).unwrap_or(Value::Null),
            AggAcc::Str(s) => s.map(Value::Text).unwrap_or(Value::Null),
        })
    }
}

// ---------------------------------------------------------------- misc

fn rand_f64() -> f64 {
    use std::cell::Cell;
    use std::time::{SystemTime, UNIX_EPOCH};
    thread_local! {
        static STATE: Cell<u64> = Cell::new(
            SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(42) | 1
        );
    }
    STATE.with(|s| {
        // xorshift64*
        let mut x = s.get();
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        s.set(x);
        (x.wrapping_mul(0x2545F4914F6CDD1D) >> 11) as f64 / (1u64 << 53) as f64
    })
}

/// MD5 (RFC 1321), used by md5() and password authentication.
pub fn md5_hex(data: &[u8]) -> String {
    md5(data).iter().map(|b| format!("{b:02x}")).collect()
}

pub fn md5(data: &[u8]) -> [u8; 16] {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20, 4, 11,
        16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    let k: Vec<u32> = (0..64).map(|i| ((i as f64 + 1.0).sin().abs() * 4294967296.0) as u32).collect();
    let (mut a0, mut b0, mut c0, mut d0) = (0x67452301u32, 0xefcdab89u32, 0x98badcfeu32, 0x10325476u32);
    let mut msg = data.to_vec();
    let bitlen = (data.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bitlen.to_le_bytes());
    for chunk in msg.chunks(64) {
        let m: Vec<u32> = chunk.chunks(4).map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]])).collect();
        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | (!b & d), i),
                16..=31 => ((d & b) | (!d & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | !d), (7 * i) % 16),
            };
            let f2 = f.wrapping_add(a).wrapping_add(k[i]).wrapping_add(m[g]);
            a = d;
            d = c;
            c = b;
            b = b.wrapping_add(f2.rotate_left(S[i]));
        }
        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }
    let mut out = [0u8; 16];
    out[..4].copy_from_slice(&a0.to_le_bytes());
    out[4..8].copy_from_slice(&b0.to_le_bytes());
    out[8..12].copy_from_slice(&c0.to_le_bytes());
    out[12..].copy_from_slice(&d0.to_le_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn like() {
        assert!(like_match("hello", "h%o").unwrap());
        assert!(like_match("hello", "_ello").unwrap());
        assert!(!like_match("hello", "h_o").unwrap());
        assert!(like_match("100%", "100\\%").unwrap());
        assert!(like_match("", "%").unwrap());
        assert!(like_match("abcabc", "%abc").unwrap());
    }

    #[test]
    fn md5_vectors() {
        assert_eq!(md5_hex(b""), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(md5_hex(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
    }
}
