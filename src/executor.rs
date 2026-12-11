//! Plan execution and expression evaluation (executor/ and utils/adt/ in
//! PostgreSQL). Plans are executed eagerly: each node materialises its rows.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use crate::ast::{BinaryOp, JoinKind, SetOp, UnaryOp};
use crate::error::{PgError, Result};
use crate::plan::*;
use crate::storage::heap::Key;
use crate::storage::catalog::Oid;
use crate::storage::mvcc::Snapshot;
use crate::storage::{Storage, Transaction};
use crate::types::{check_int_range, DataType, HKey, Value};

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

    fn get(&self, depth: usize, idx: usize) -> Result<&Value> {
        let mut e = self;
        for _ in 0..depth {
            e = e.parent.ok_or_else(|| PgError::internal("bad outer reference"))?;
        }
        e.row.get(idx).ok_or_else(|| PgError::internal(format!("bad column index {idx}")))
    }
}

const EMPTY: &[Value] = &[];

pub struct Executor<'a> {
    pub st: &'a Storage,
    pub tx: &'a mut Transaction,
    pub snap: Rc<Snapshot>,
    pub params: &'a [Value],
    ctes: HashMap<usize, Rc<Vec<Row>>>,
    /// Columns the consumer of the next join will read (others are passed
    /// as NULL instead of being copied). Taken by the join node.
    join_mask: Option<Vec<bool>>,
    worktables: HashMap<usize, Rc<Vec<Row>>>,
}

impl<'a> Executor<'a> {
    pub fn new(st: &'a Storage, tx: &'a mut Transaction, params: &'a [Value]) -> Self {
        let snap = Rc::new(st.snapshot(tx));
        Executor { st, tx, snap, params, ctes: HashMap::new(), worktables: HashMap::new(), join_mask: None }
    }

    /// An executor that reuses an existing snapshot (e.g. for RETURNING after
    /// the rows of a DML statement have been written).
    pub fn with_snapshot(st: &'a Storage, tx: &'a mut Transaction, params: &'a [Value], snap: Rc<Snapshot>) -> Self {
        Executor { st, tx, snap, params, ctes: HashMap::new(), worktables: HashMap::new(), join_mask: None }
    }

    pub fn exec(&mut self, plan: &Plan, env: Option<&Env>) -> Result<Vec<Row>> {
        match plan {
            Plan::Result => Ok(vec![vec![]]),
            Plan::IndexScan { oid, index_no, range: Some(range), with_tid, .. } => {
                let mut out = Vec::new();
                self.index_range_rows(*oid, *index_no, range, *with_tid, env, &mut |_, r| {
                    out.push(r.to_vec());
                    Ok(true)
                })?;
                Ok(out)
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
                let mut seen: HashSet<HKey> = HashSet::new();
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
            Plan::Project { input, exprs } => {
                if env.is_none() {
                    if let Some(rows) = self.par_rows(plan)? {
                        return Ok(rows);
                    }
                }
                if matches!(**input, Plan::Aggregate { .. })
                    && exprs.iter().enumerate().all(|(i, x)| matches!(x, BExpr::Col { depth: 0, idx } if *idx == i))
                {
                    // the projection keeps the aggregate's rows as they are
                    let rows = self.exec(input, env)?;
                    if rows.iter().all(|r| r.len() == exprs.len()) {
                        return Ok(rows);
                    }
                    return Ok(rows.into_iter().map(|mut r| {
                        r.truncate(exprs.len());
                        r
                    }).collect());
                }
                let mut out = Vec::new();
                if is_join(input) {
                    self.join_mask = Some(cols_used(exprs.iter()));
                }
                self.for_each_row(input, env, &mut |ex, r| {
                    let e = Env { row: r, parent: env };
                    let mut nr = Vec::with_capacity(exprs.len());
                    for x in exprs {
                        nr.push(ex.eval(x, &e)?);
                    }
                    out.push(nr);
                    Ok(true)
                })?;
                Ok(out)
            }
            Plan::SeqScan { .. } | Plan::Filter { .. } | Plan::Trim { .. } | Plan::NestedLoop { .. } | Plan::HashJoin { .. } => {
                if env.is_none() {
                    if let Some(rows) = self.par_rows(plan)? {
                        return Ok(rows);
                    }
                }
                let mut out = Vec::new();
                self.for_each_row(plan, env, &mut |_, r| {
                    out.push(r.to_vec());
                    Ok(true)
                })?;
                Ok(out)
            }
            Plan::Aggregate { input, groups, aggs, hash } => {
                let mut lookups = Vec::new();
                let out = self.aggregate(input, groups, aggs, env, &mut lookups)?;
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
            Plan::Sort { input, keys } => {
                if env.is_none() && keys.iter().all(|k| par_safe(&k.expr)) {
                    if let Some(parts) = self.par_row_parts(input, true)? {
                        return self.par_sort(parts, keys);
                    }
                }
                let mut kvals: Vec<Value> = Vec::new();
                let mut rows: Vec<Row> = Vec::new();
                // A projection builds owned rows; with column keys (which
                // cannot fail) take them as they are instead of copying.
                if matches!(**input, Plan::Project { .. })
                    && keys.iter().all(|k| matches!(k.expr, BExpr::Col { depth: 0, .. } | BExpr::Const(_)))
                {
                    let rows = self.exec(input, env)?;
                    kvals.reserve(rows.len() * keys.len());
                    for r in &rows {
                        self.push_sort_keys(keys, r, env, &mut kvals)?;
                    }
                    let perm = sort_perm(keys, &kvals, rows.len());
                    let mut rows = rows;
                    return Ok(perm.into_iter().map(|i| std::mem::take(&mut rows[i as usize])).collect());
                }
                self.for_each_row(input, env, &mut |ex, r| {
                    ex.push_sort_keys(keys, r, env, &mut kvals)?;
                    rows.push(r.to_vec());
                    Ok(true)
                })?;
                let perm = sort_perm(keys, &kvals, rows.len());
                Ok(perm.into_iter().map(|i| std::mem::take(&mut rows[i as usize])).collect())
            }
            Plan::Limit { input, limit, offset } => {
                let (lim, off) = self.limit_offset(limit.as_ref(), offset.as_ref(), env)?;
                if let (Some(n), Plan::Sort { input: sinput, keys }) = (lim, &**input) {
                    if n > 0 {
                        if let Some(rows) = self.index_top_n(sinput, keys, n.saturating_add(off), off, env)? {
                            return Ok(rows);
                        }
                        return self.top_n(sinput, keys, n.saturating_add(off), off, env);
                    }
                }
                let mut out = Vec::new();
                if lim == Some(0) {
                    // still run the input for its side effects / errors, like before
                    self.for_each_row(input, env, &mut |_, _| Ok(true))?;
                    return Ok(out);
                }
                let mut skipped = 0usize;
                self.for_each_row(input, env, &mut |_, r| {
                    if skipped < off {
                        skipped += 1;
                        return Ok(true);
                    }
                    out.push(r.to_vec());
                    Ok(lim.is_none_or(|n| out.len() < n))
                })?;
                Ok(out)
            }
            Plan::Distinct { input, key_cols } => {
                if let Some(keys) = self.int_distinct(input, key_cols, env)? {
                    return Ok(keys.into_iter().map(|k| vec![k]).collect());
                }
                self.distinct_rows(input, key_cols, env)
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
            Plan::FunctionScan { name, args, .. } => self.function_scan(name, args, env),
            Plan::LateralJoin { left, right, kind, cond, lwidth, rwidth } => self.lateral_join(left, right, *kind, cond.as_ref(), *lwidth, *rwidth, env),
            Plan::Window { input, calls } => self.window(input, calls, env),
        }
    }

    /// Push-based execution: call `f` for each output row of `plan` without
    /// materialising it where the node allows (scans, filters, projections,
    /// joins). `f` returns false to stop early. Returns false if stopped.
    pub fn for_each_row(
        &mut self,
        plan: &Plan,
        env: Option<&Env>,
        f: &mut dyn FnMut(&mut Executor<'a>, &[Value]) -> Result<bool>,
    ) -> Result<bool> {
        match plan {
            Plan::IndexScan { oid, index_no, range: Some(range), with_tid, .. } => self.index_range_rows(*oid, *index_no, range, *with_tid, env, f),
            Plan::SeqScan { oid, with_tid, .. } => {
                let st = self.st;
                let snap = self.snap.clone();
                if *with_tid {
                    let mut buf = Vec::new();
                    for (tid, v) in st.scan(*oid, &snap)? {
                        buf.clear();
                        buf.extend_from_slice(v);
                        buf.push(Value::Int(tid as i64));
                        if !f(self, &buf)? {
                            return Ok(false);
                        }
                    }
                } else {
                    for (_, v) in st.scan(*oid, &snap)? {
                        if !f(self, v)? {
                            return Ok(false);
                        }
                    }
                }
                Ok(true)
            }
            Plan::Filter { input, pred } if matches!(&**input, Plan::SeqScan { with_tid: true, .. }) => {
                // scan for UPDATE/DELETE: test the predicate on the stored
                // tuple and copy only the rows that pass (with their tid)
                let Plan::SeqScan { oid, .. } = &**input else { unreachable!() };
                let mut max_col = None;
                pred.walk_cols(0, &mut |d, i| {
                    if d == 0 {
                        max_col = max_col.max(Some(i));
                    }
                });
                let st = self.st;
                let snap = self.snap.clone();
                let mut buf = Vec::new();
                for (tid, v) in st.scan(*oid, &snap)? {
                    buf.clear();
                    let keep = if max_col.is_none_or(|m| m < v.len()) {
                        let e = Env { row: v, parent: env };
                        self.eval_bool(pred, &e)?
                    } else {
                        buf.extend_from_slice(v);
                        buf.push(Value::Int(tid as i64));
                        let e = Env { row: &buf, parent: env };
                        self.eval_bool(pred, &e)?
                    };
                    if keep {
                        if buf.is_empty() {
                            buf.extend_from_slice(v);
                            buf.push(Value::Int(tid as i64));
                        }
                        if !f(self, &buf)? {
                            return Ok(false);
                        }
                    }
                }
                Ok(true)
            }
            Plan::Filter { input, pred } => self.for_each_row(input, env, &mut |ex, r| {
                let keep = {
                    let e = Env { row: r, parent: env };
                    ex.eval_bool(pred, &e)?
                };
                if keep {
                    f(ex, r)
                } else {
                    Ok(true)
                }
            }),
            Plan::Project { input, exprs } => {
                // a projection of the leading input columns in order is a no-op
                let prefix = exprs.iter().enumerate().all(|(i, e)| matches!(e, BExpr::Col { depth: 0, idx } if *idx == i));
                if prefix {
                    let n = exprs.len();
                    return self.for_each_row(input, env, &mut |ex, r| f(ex, &r[..n]));
                }
                let mut nr = Vec::with_capacity(exprs.len());
                if is_join(input) {
                    self.join_mask = Some(cols_used(exprs.iter()));
                }
                self.for_each_row(input, env, &mut |ex, r| {
                    nr.clear();
                    let e = Env { row: r, parent: env };
                    for x in exprs {
                        nr.push(ex.eval(x, &e)?);
                    }
                    f(ex, &nr)
                })
            }
            Plan::Trim { input, n } => self.for_each_row(input, env, &mut |ex, r| f(ex, &r[..(*n).min(r.len())])),
            Plan::CteScan { id, .. } => {
                let rows = self.ctes.get(id).cloned().ok_or_else(|| PgError::internal("CTE not computed"))?;
                for r in rows.iter() {
                    if !f(self, r)? {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            Plan::NestedLoop { left, right, kind, cond, lwidth, rwidth } => {
                let mask = self.join_mask.take().map(|mut m| {
                    for (i, u) in cols_used(cond.iter()).into_iter().enumerate() {
                        if u {
                            if m.len() <= i {
                                m.resize(i + 1, false);
                            }
                            m[i] = true;
                        }
                    }
                    m
                });
                let owned;
                let r: Vec<&[Value]> = match self.borrow_rows(right, env)? {
                    Some(v) => v,
                    None => {
                        owned = self.exec(right, env)?;
                        owned.iter().map(|r| r.as_slice()).collect()
                    }
                };
                let mut rmatched = vec![false; r.len()];
                let mut row: Row = Vec::new();
                let cont = self.for_each_row(left, env, &mut |ex, lr| {
                    let mut matched = false;
                    for (ri, rr) in r.iter().enumerate() {
                        row.clear();
                        extend_masked(&mut row, lr, mask.as_ref(), 0);
                        extend_masked(&mut row, rr, mask.as_ref(), *lwidth);
                        let ok = match cond {
                            None => true,
                            Some(c) => {
                                let e = Env { row: &row, parent: env };
                                ex.eval_bool(c, &e)?
                            }
                        };
                        if ok {
                            matched = true;
                            rmatched[ri] = true;
                            if !f(ex, &row)? {
                                return Ok(false);
                            }
                        }
                    }
                    if !matched && matches!(kind, JoinKind::Left | JoinKind::Full) {
                        row.clear();
                        extend_masked(&mut row, lr, mask.as_ref(), 0);
                        row.extend(std::iter::repeat_n(Value::Null, *rwidth));
                        if !f(ex, &row)? {
                            return Ok(false);
                        }
                    }
                    Ok(true)
                })?;
                if !cont {
                    return Ok(false);
                }
                if matches!(kind, JoinKind::Right | JoinKind::Full) {
                    for (ri, rr) in r.iter().enumerate() {
                        if !rmatched[ri] {
                            let mut row: Row = std::iter::repeat_n(Value::Null, *lwidth).collect();
                            row.extend(rr.iter().cloned());
                            if !f(self, &row)? {
                                return Ok(false);
                            }
                        }
                    }
                }
                Ok(true)
            }
            Plan::HashJoin { left, right, kind, lkeys, rkeys, extra, lwidth, rwidth } => {
                let mask = self.join_mask.take().map(|mut m| {
                    for (i, u) in cols_used(extra.iter()).into_iter().enumerate() {
                        if u {
                            if m.len() <= i {
                                m.resize(i + 1, false);
                            }
                            m[i] = true;
                        }
                    }
                    m
                });
                let owned;
                let r: Vec<&[Value]> = match self.borrow_rows(right, env)? {
                    Some(v) => v,
                    None => {
                        owned = self.exec(right, env)?;
                        owned.iter().map(|r| r.as_slice()).collect()
                    }
                };
                // build on the right side
                let nk = rkeys.len();
                // plain column keys on both sides are compared in place
                let cols = plain_cols(lkeys).zip(plain_cols(rkeys));
                let mut rkeyvals: Vec<Value> = Vec::new();
                let mut hashes: Vec<Option<u64>> = Vec::with_capacity(r.len());
                let mut kbuf = Vec::new();
                for rr in r.iter() {
                    if let Some((_, rc)) = &cols {
                        let null = rc.iter().any(|&i| rr[i].is_null());
                        hashes.push(if null { None } else { Some(hash_values(rc.iter().map(|&i| &rr[i]))) });
                        continue;
                    }
                    let e = Env { row: rr, parent: env };
                    let has_null = self.eval_keys(rkeys, &e, &mut kbuf)?;
                    hashes.push(if has_null { None } else { Some(hash_values(kbuf.iter())) });
                    rkeyvals.append(&mut kbuf);
                }
                // insert backwards so that each chain lists rows in input order
                let mut table = HashIndex::with_capacity(r.len());
                for (i, h) in hashes.iter().enumerate().rev() {
                    if let Some(h) = h {
                        table.insert(*h, i);
                    }
                }
                let mut rmatched = vec![false; r.len()];
                let mut row: Row = Vec::new();
                let cont = self.for_each_row(left, env, &mut |ex, lr| {
                    let mut matched = false;
                    let h = if let Some((lc, _)) = &cols {
                        if lc.iter().any(|&i| lr[i].is_null()) { None } else { Some(hash_values(lc.iter().map(|&i| &lr[i]))) }
                    } else {
                        let e = Env { row: lr, parent: env };
                        if ex.eval_keys(lkeys, &e, &mut kbuf)? { None } else { Some(hash_values(kbuf.iter())) }
                    };
                    if let Some(h) = h {
                        for ri in table.chain(h) {
                            let eq = match &cols {
                                Some((lc, rc)) => keys_eq(lc.iter().map(|&i| &lr[i]), rc.iter().map(|&i| &r[ri][i])),
                                None => keys_eq(kbuf.iter(), rkeyvals[ri * nk..(ri + 1) * nk].iter()),
                            };
                            if !eq {
                                continue;
                            }
                            row.clear();
                            extend_masked(&mut row, lr, mask.as_ref(), 0);
                            extend_masked(&mut row, r[ri], mask.as_ref(), *lwidth);
                            let ok = match extra {
                                None => true,
                                Some(c) => {
                                    let e = Env { row: &row, parent: env };
                                    ex.eval_bool(c, &e)?
                                }
                            };
                            if ok {
                                matched = true;
                                rmatched[ri] = true;
                                if !f(ex, &row)? {
                                    return Ok(false);
                                }
                            }
                        }
                    }
                    if !matched && matches!(kind, JoinKind::Left | JoinKind::Full) {
                        row.clear();
                        extend_masked(&mut row, lr, mask.as_ref(), 0);
                        row.extend(std::iter::repeat_n(Value::Null, *rwidth));
                        if !f(ex, &row)? {
                            return Ok(false);
                        }
                    }
                    Ok(true)
                })?;
                if !cont {
                    return Ok(false);
                }
                if matches!(kind, JoinKind::Right | JoinKind::Full) {
                    for (ri, rr) in r.iter().enumerate() {
                        if !rmatched[ri] {
                            let mut row: Row = std::iter::repeat_n(Value::Null, *lwidth).collect();
                            row.extend(rr.iter().cloned());
                            if !f(self, &row)? {
                                return Ok(false);
                            }
                        }
                    }
                }
                Ok(true)
            }
            Plan::Distinct { input, key_cols } if matches!(&**input, Plan::Project { exprs, .. } if exprs.len() == 1) => {
                // integer keys stream out without a row allocation each
                let Some(keys) = self.int_distinct(input, key_cols, env)? else {
                    let rows = self.distinct_rows(input, key_cols, env)?;
                    for r in &rows {
                        if !f(self, r)? {
                            return Ok(false);
                        }
                    }
                    return Ok(true);
                };
                for k in &keys {
                    if !f(self, std::slice::from_ref(k))? {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            _ => {
                let rows = self.exec(plan, env)?;
                for r in &rows {
                    if !f(self, r)? {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
        }
    }

    /// Rows of a plain table scan (optionally filtered), borrowed from
    /// storage instead of copied. None for other plan shapes.
    fn borrow_rows(&mut self, plan: &Plan, env: Option<&Env>) -> Result<Option<Vec<&'a [Value]>>> {
        match plan {
            Plan::SeqScan { oid, with_tid: false, .. } => {
                let st: &'a Storage = self.st;
                Ok(Some(st.scan_rows(*oid, &self.snap)?))
            }
            Plan::Filter { input, pred } => {
                let Some(rows) = self.borrow_rows(input, env)? else { return Ok(None) };
                let mut out = Vec::with_capacity(rows.len());
                for r in rows {
                    let e = Env { row: r, parent: env };
                    if self.eval_bool(pred, &e)? {
                        out.push(r);
                    }
                }
                Ok(Some(out))
            }
            _ => Ok(None),
        }
    }

    fn eval_bool(&mut self, e: &BExpr, env: &Env) -> Result<bool> {
        Ok(self.eval_tri(e, env)? == Some(true))
    }

    /// Three-valued boolean evaluation. Comparisons of integers and of
    /// in-place text values, AND/OR/NOT and LIKE are computed without
    /// building intermediate `Value`s; everything else goes through `eval`.
    fn eval_tri(&mut self, e: &BExpr, env: &Env) -> Result<Option<bool>> {
        match e {
            BExpr::Binary { op: BinaryOp::And, left, right, .. } => {
                let l = self.eval_tri(left, env)?;
                if l == Some(false) {
                    return Ok(Some(false));
                }
                let r = self.eval_tri(right, env)?;
                Ok(match (l, r) {
                    (_, Some(false)) => Some(false),
                    (Some(true), Some(true)) => Some(true),
                    _ => None,
                })
            }
            BExpr::Binary { op: BinaryOp::Or, left, right, .. } => {
                let l = self.eval_tri(left, env)?;
                if l == Some(true) {
                    return Ok(Some(true));
                }
                let r = self.eval_tri(right, env)?;
                Ok(match (l, r) {
                    (_, Some(true)) => Some(true),
                    (Some(false), Some(false)) => Some(false),
                    _ => None,
                })
            }
            BExpr::Unary { op: UnaryOp::Not, expr, .. } => Ok(self.eval_tri(expr, env)?.map(|b| !b)),
            BExpr::Binary { op, left, right, .. } if is_cmp(*op) => {
                if let (Some(a), Some(b)) = (int_val(left, env), int_val(right, env)) {
                    return Ok(match (a, b) {
                        (Some(a), Some(b)) => Some(cmp_holds(*op, a.cmp(&b))),
                        _ => None,
                    });
                }
                if let (Some(Value::Text(a)), Some(Value::Text(b))) = (operand(left, env), operand(right, env)) {
                    return Ok(Some(cmp_holds(*op, a.as_str().cmp(b.as_str()))));
                }
                self.eval(e, env)?.as_bool()
            }
            BExpr::InSub { expr, sub, negated } if !sub.correlated => {
                // integer probe of a built all-integer set, without a Value
                if let Some(set) = sub.in_set.get()
                    && let Some(ints) = &set.ints
                    && !set.vals.is_empty()
                    && let Some(a) = int_val(expr, env)
                {
                    return Ok(match a {
                        None => None,
                        Some(i) if ints.contains(&i) => Some(!*negated),
                        Some(_) if set.has_null => None,
                        Some(_) => Some(*negated),
                    });
                }
                self.eval(e, env)?.as_bool()
            }
            BExpr::Like { expr, pattern, negated, ci: false } => {
                if let (Some(Value::Text(sv)), Some(Value::Text(pv))) = (operand(expr, env), operand(pattern, env)) {
                    return Ok(Some(like_match(sv, pv)? != *negated));
                }
                self.eval(e, env)?.as_bool()
            }
            BExpr::IsNull { expr, negated } => {
                if let Some(v) = operand(expr, env) {
                    return Ok(Some(v.is_null() != *negated));
                }
                self.eval(e, env)?.as_bool()
            }
            _ => self.eval(e, env)?.as_bool(),
        }
    }

    fn push_sort_keys(&mut self, keys: &[SortKey], r: &[Value], env: Option<&Env>, out: &mut Vec<Value>) -> Result<()> {
        let e = Env { row: r, parent: env };
        for k in keys {
            out.push(match operand(&k.expr, &e) {
                Some(v) => v.clone(),
                None => self.eval(&k.expr, &e)?,
            });
        }
        Ok(())
    }

    /// ORDER BY <integer column> LIMIT over one table with an index on that
    /// column: walk the index in order and stop after `k` rows that pass the
    /// filter, instead of reading and sorting the whole table (PostgreSQL's
    /// ordered index scan under a Limit). Equal keys come in tid order, so
    /// the rows are those of a stable sort. None when the shape does not fit,
    /// or when a filter rejects so many rows that the walk gives up.
    fn index_top_n(&mut self, input: &Plan, keys: &[SortKey], k: usize, off: usize, env: Option<&Env>) -> Result<Option<Vec<Row>>> {
        let [key] = keys else { return Ok(None) };
        let BExpr::Col { depth: 0, idx: j } = key.expr else { return Ok(None) };
        let Plan::Project { input: pin, exprs } = input else { return Ok(None) };
        let Some(&BExpr::Col { depth: 0, idx: col }) = exprs.get(j) else { return Ok(None) };
        let (scan, pred) = match &**pin {
            Plan::Filter { input, pred } => (&**input, Some(pred)),
            p => (p, None),
        };
        let Plan::SeqScan { oid, with_tid: false, .. } = scan else { return Ok(None) };
        if pin.has_volatile() || exprs.iter().any(|e| e.has_volatile()) {
            return Ok(None);
        }
        let Some((ii, has_null, live)) = self.st.int_order_index(*oid, col) else { return Ok(None) };
        // index order puts NULLs last ascending and first descending
        if has_null && key.nulls_first == key.asc {
            return Ok(None);
        }
        let (lo, hi) = pred.map_or((None, None), |p| int_bounds(p, col));
        let budget = if pred.is_some() { (live / 32).max(1024).max(k.saturating_mul(8)) } else { usize::MAX };
        let st = self.st;
        let snap = self.snap.clone();
        let mut out: Vec<Row> = Vec::with_capacity(k.min(1024));
        let mut seen = 0usize;
        let mut visited = 0usize;
        for (_, vals) in st.index_ordered(*oid, ii, lo, hi, !key.asc, &snap)? {
            visited += 1;
            if visited > budget {
                return Ok(None);
            }
            let e = Env { row: vals, parent: env };
            if let Some(p) = pred {
                if !self.eval_bool(p, &e)? {
                    continue;
                }
            }
            seen += 1;
            if seen <= off {
                continue;
            }
            let mut row = Vec::with_capacity(exprs.len());
            for x in exprs {
                row.push(self.eval(x, &e)?);
            }
            out.push(row);
            if seen >= k {
                break;
            }
        }
        Ok(Some(out))
    }

    /// min/max of integer columns of one table, each with an index on its
    /// column, with no grouping: the first visible row (passing the filter)
    /// at the matching end of the index (PostgreSQL's MinMaxAgg path).
    fn index_minmax(&mut self, input: &Plan, aggs: &[AggSpec], env: Option<&Env>) -> Result<Option<Row>> {
        if aggs.is_empty() {
            return Ok(None);
        }
        let (scan, pred) = match input {
            Plan::Filter { input, pred } => (&**input, Some(pred)),
            p => (p, None),
        };
        let Plan::SeqScan { oid, with_tid: false, .. } = scan else { return Ok(None) };
        if input.has_volatile() {
            return Ok(None);
        }
        let mut plan = Vec::with_capacity(aggs.len());
        for a in aggs {
            let desc = match a.func {
                AggFunc::Min => false,
                AggFunc::Max => true,
                _ => return Ok(None),
            };
            let ([BExpr::Col { depth: 0, idx: col }], None) = (a.args.as_slice(), &a.filter) else { return Ok(None) };
            let Some((ii, _, live)) = self.st.int_order_index(*oid, *col) else { return Ok(None) };
            plan.push((*col, ii, desc, live));
        }
        let st = self.st;
        let snap = self.snap.clone();
        let mut row = Vec::with_capacity(aggs.len());
        for (col, ii, desc, live) in plan {
            let (mut lo, hi) = pred.map_or((None, None), |p| int_bounds(p, col));
            if lo.is_none() && hi.is_none() {
                // skip the NULL keys (they do not count)
                lo = Some(i64::MIN);
            }
            let budget = if pred.is_some() { (live / 32).max(1024) } else { usize::MAX };
            let mut found = Value::Null;
            for (visited, (_, vals)) in st.index_ordered(*oid, ii, lo, hi, desc, &snap)?.enumerate() {
                if visited >= budget {
                    return Ok(None);
                }
                if let Some(p) = pred {
                    if !self.eval_bool(p, &Env { row: vals, parent: env })? {
                        continue;
                    }
                }
                found = vals[col].clone();
                break;
            }
            row.push(found);
        }
        Ok(Some(row))
    }

    /// ORDER BY ... LIMIT: keep only the first `k` rows in sort order (stable,
    /// so the result equals a full stable sort followed by LIMIT/OFFSET).
    fn top_n(&mut self, input: &Plan, keys: &[SortKey], k: usize, off: usize, env: Option<&Env>) -> Result<Vec<Row>> {
        if env.is_none() && keys.iter().all(|k| par_safe(&k.expr)) {
            if let Some(rows) = self.par_top_n(input, keys, k, off)? {
                return Ok(rows);
            }
        }
        let mut buf: Vec<(Vec<Value>, Row)> = Vec::new();
        // key of the current k-th row once `buf` has been cut down to k rows
        let mut bound: Option<Vec<Value>> = None;
        let mut kv: Vec<Value> = Vec::with_capacity(keys.len());
        self.for_each_row(input, env, &mut |ex, r| {
            kv.clear();
            ex.push_sort_keys(keys, r, env, &mut kv)?;
            if let Some(b) = &bound {
                // a later row that ties with the k-th row sorts after it
                if cmp_keys(keys, &kv, b) != Ordering::Less {
                    return Ok(true);
                }
            }
            buf.push((kv.clone(), r.to_vec()));
            if buf.len() >= k.saturating_mul(2).max(64) {
                buf.sort_by(|(a, _), (b, _)| cmp_keys(keys, a, b));
                buf.truncate(k);
                bound = buf.last().map(|(kv, _)| kv.clone());
            }
            Ok(true)
        })?;
        buf.sort_by(|(a, _), (b, _)| cmp_keys(keys, a, b));
        buf.truncate(k);
        Ok(buf.into_iter().skip(off).map(|(_, r)| r).collect())
    }

    fn limit_offset(&mut self, limit: Option<&BExpr>, offset: Option<&BExpr>, env: Option<&Env>) -> Result<(Option<usize>, usize)> {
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
        Ok((lim, off))
    }

    /// Evaluate key expressions into `buf`; returns true if any is NULL.
    fn eval_keys(&mut self, keys: &[BExpr], e: &Env, buf: &mut Vec<Value>) -> Result<bool> {
        buf.clear();
        let mut has_null = false;
        for x in keys {
            let v = match x {
                BExpr::Col { depth, idx } => e.get(*depth, *idx)?.clone(),
                _ => self.eval(x, e)?,
            };
            has_null |= v.is_null();
            buf.push(v);
        }
        Ok(has_null)
    }

    /// DISTINCT by the general path: rows are kept on first appearance.
    fn distinct_rows(&mut self, input: &Plan, key_cols: &[usize], env: Option<&Env>) -> Result<Vec<Row>> {
        if env.is_none() {
            if let Some(parts) = self.par_row_parts(input, true)? {
                return self.par_distinct(parts, key_cols);
            }
        }
        let mut seen = HashIndex::default();
        let mut out: Vec<Row> = Vec::new();
        self.for_each_row(input, env, &mut |_, r| {
            let h = hash_values(key_cols.iter().map(|&i| &r[i]));
            let dup = seen
                .chain(h)
                .any(|j| keys_eq(key_cols.iter().map(|&i| &out[j][i]), key_cols.iter().map(|&i| &r[i])));
            if !dup {
                seen.insert(h, out.len());
                out.push(r.to_vec());
            }
            Ok(true)
        })?;
        Ok(out)
    }

    /// DISTINCT of a single integer key (`select distinct <int expr>` over
    /// a projection of one column): the keys go through the integer group
    /// table, sequentially or in workers whose groups are then deduplicated
    /// by hash partition in parallel, so they come out in order of first
    /// appearance like the general path. None when the plan is not of that
    /// shape or a value needs the general path (which then runs instead and
    /// gives the same rows or error).
    fn int_distinct(&mut self, plan: &Plan, key_cols: &[usize], env: Option<&Env>) -> Result<Option<Vec<Value>>> {
        let (Plan::Project { input, exprs }, [0]) = (plan, key_cols) else { return Ok(None) };
        let [x] = exprs.as_slice() else { return Ok(None) };
        if !int_key_shape(x) {
            return Ok(None);
        }
        let input: &Plan = input;
        if env.is_none() && par_safe(x) {
            {
                let mut xs = vec![x];
                if let Some(oid) = par_chain(input, &mut xs) {
                    self.prebuild_in_sets(oid, &xs);
                }
            }
            if let Some(src) = par_source(input) {
                let mask = Some(cols_used(std::iter::once(x)));
                let sx = Shared(x);
                match self.par_scan(&src, mask, IntGroups::new, |ex, p: &mut IntGroups, r| {
                    let e = Env { row: r, parent: None };
                    if p.add_row(ex, *sx.get(), &[], &e)? { Ok(()) } else { Err(int_groups_bail()) }
                }) {
                    Ok(None) => {}
                    Ok(Some(parts)) => return self.par_int_dedup(parts).map(Some),
                    Err(e) if is_int_groups_bail(&e) => return Ok(None),
                    Err(e) => return Err(e),
                }
            }
        }
        // the input may run twice (when the fast path gives up)
        if input.has_volatile() {
            return Ok(None);
        }
        let mut p = IntGroups::new();
        let mut bailed = false;
        self.for_each_row(input, env, &mut |ex, r| {
            let e = Env { row: r, parent: env };
            if !p.add_row(ex, x, &[], &e)? {
                bailed = true;
                return Ok(false);
            }
            Ok(true)
        })?;
        Ok(if bailed { None } else { Some((0..p.len()).map(|g| p.key_value(g)).collect()) })
    }

    /// The distinct keys of the workers' groups (each in order of first
    /// appearance within its range), in order of first appearance overall:
    /// thread q keeps the first occurrence of the keys of hash partition q.
    fn par_int_dedup(&self, parts: Vec<IntGroups>) -> Result<Vec<Value>> {
        let w = parts.len();
        // each part's groups, split by hash partition: (key, group number)
        let buckets: Vec<Vec<Vec<(i64, u32)>>> = self.par_run(w, |_, p| {
            let part = &parts[p];
            let mut b: Vec<Vec<(i64, u32)>> = (0..w).map(|_| Vec::with_capacity(part.len() / w + 16)).collect();
            for g in 0..part.len() {
                let k = part.keys[g];
                let q = if part.is_null[g] { 0 } else { hash_part((k as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15), w) };
                b[q].push((k, g as u32));
            }
            Ok(b)
        })?;
        let parts_ref = &parts;
        let kept: Vec<Vec<(u32, u32)>> = self.par_run(w, |_, q| {
            let n: usize = buckets.iter().map(|b| b[q].len()).sum();
            let mut seen = IntGroups::with_capacity(n);
            let mut kept = Vec::with_capacity(n);
            for (p, b) in buckets.iter().enumerate() {
                let part = &parts_ref[p];
                for &(k, g) in &b[q] {
                    let key = if part.is_null[g as usize] { None } else { Some(k) };
                    let before = seen.len();
                    if seen.group(key, &[]) == before {
                        kept.push((p as u32, g));
                    }
                }
            }
            Ok(kept)
        })?;
        let mut flags: Vec<Vec<bool>> = parts.iter().map(|p| vec![false; p.len()]).collect();
        let mut n = 0;
        for &(p, g) in kept.iter().flatten() {
            flags[p as usize][g as usize] = true;
            n += 1;
        }
        let mut out = Vec::with_capacity(n);
        for (part, fl) in parts.iter().zip(&flags) {
            out.extend(fl.iter().enumerate().filter(|(_, k)| **k).map(|(g, _)| part.key_value(g)));
        }
        Ok(out)
    }

    fn aggregate(&mut self, input: &Plan, groups: &[BExpr], aggs: &[AggSpec], env: Option<&Env>, lookups: &mut Vec<usize>) -> Result<Vec<Row>> {
        if groups.is_empty() {
            if let Some(row) = self.index_minmax(input, aggs, env)? {
                return Ok(vec![row]);
            }
        }
        if env.is_none() {
            if let Some(out) = self.par_aggregate(input, groups, aggs, lookups)? {
                return Ok(out);
            }
        }
        if let [group] = groups {
            // the input may run twice (when the fast path gives up), so only
            // when that cannot be observed
            if int_key_shape(group) && !input.has_volatile() && !aggs.iter().any(|a| a.args.iter().chain(a.filter.iter()).any(|x| x.has_volatile())) {
                if is_join(input) {
                    let exprs = groups.iter().chain(aggs.iter().flat_map(|a| a.args.iter().chain(a.filter.iter())));
                    self.join_mask = Some(cols_used(exprs));
                }
                let mut p = IntGroups::new();
                let mut bailed = false;
                self.for_each_row(input, env, &mut |ex, r| {
                    let e = Env { row: r, parent: env };
                    if !p.add_row(ex, group, aggs, &e)? {
                        bailed = true;
                        return Ok(false);
                    }
                    Ok(true)
                })?;
                if !bailed {
                    return p.finish(aggs, lookups);
                }
            }
        }
        let mut index = HashIndex::default();
        let mut gbuf: Vec<Value> = Vec::with_capacity(groups.len());
        let gcols = plain_cols(groups);
        let mut states: Vec<(Row, Vec<AggWithState>)> = Vec::new();
        let new_accs = || aggs.iter().map(AggAcc::new).collect::<Vec<_>>();
        if groups.is_empty() {
            states.push((vec![], new_accs()));
        }
        let mut args = Vec::new();
        if is_join(input) {
            let exprs = groups.iter().chain(aggs.iter().flat_map(|a| a.args.iter().chain(a.filter.iter())));
            self.join_mask = Some(cols_used(exprs));
        }
        self.for_each_row(input, env, &mut |ex, r| {
            let e = Env { row: r, parent: env };
            let gi = if groups.is_empty() {
                0
            } else if let Some(gc) = &gcols {
                let h = hash_values(gc.iter().map(|&i| &r[i]));
                let found = index.chain(h).find(|&i| keys_eq(states[i].0.iter(), gc.iter().map(|&i| &r[i])));
                match found {
                    Some(i) => i,
                    None => {
                        states.push((gc.iter().map(|&i| r[i].clone()).collect(), new_accs()));
                        index.insert(h, states.len() - 1);
                        states.len() - 1
                    }
                }
            } else {
                ex.eval_keys(groups, &e, &mut gbuf)?;
                let h = hash_values(gbuf.iter());
                let found = index.chain(h).find(|&i| keys_eq(states[i].0.iter(), gbuf.iter()));
                match found {
                    Some(i) => i,
                    None => {
                        states.push((gbuf.clone(), new_accs()));
                        index.insert(h, states.len() - 1);
                        states.len() - 1
                    }
                }
            };
            lookups.push(gi);
            for (ai, spec) in aggs.iter().enumerate() {
                if let Some(f) = &spec.filter {
                    if ex.eval(f, &e)? != Value::Bool(true) {
                        continue;
                    }
                }
                if let [a] = spec.args.as_slice() {
                    // single argument: read a plain column in place
                    if let Some(v) = operand(a, &e) {
                        states[gi].1[ai].add(spec, std::slice::from_ref(v))?;
                        continue;
                    }
                }
                args.clear();
                for a in &spec.args {
                    args.push(ex.eval(a, &e)?);
                }
                states[gi].1[ai].add(spec, &args)?;
            }
            Ok(true)
        })?;
        let mut out = Vec::with_capacity(states.len());
        for (mut g, accs) in states {
            for (acc, spec) in accs.into_iter().zip(aggs) {
                g.push(acc.finish(spec)?);
            }
            out.push(g);
        }
        Ok(out)
    }

    /// Rows of an index range scan, in tid order. Falls back to a full scan
    /// when a bound is not an integer or the range is not selective; the
    /// predicates above are rechecked either way.
    fn index_range_rows(
        &mut self,
        oid: Oid,
        index_no: usize,
        range: &IndexRange,
        with_tid: bool,
        env: Option<&Env>,
        f: &mut dyn FnMut(&mut Executor<'a>, &[Value]) -> Result<bool>,
    ) -> Result<bool> {
        let kenv = Env { row: EMPTY, parent: env };
        let int = |v: &Value| match v {
            Value::Int(i) => Some(Some(*i)),
            Value::Null => Some(None),
            _ => None,
        };
        let mut tids = None;
        let mut ints_ok = true;
        match range {
            IndexRange::List(list) => {
                let mut vals = Vec::with_capacity(list.len());
                for e in list {
                    match int(&self.eval(e, &kenv)?) {
                        Some(Some(i)) => vals.push(i),
                        Some(None) => {}
                        None => ints_ok = false,
                    }
                }
                if ints_ok {
                    tids = self.st.index_range_tids(oid, index_no, Some(&vals), None, None)?;
                }
            }
            IndexRange::Bounds { lo, hi } => {
                let mut b = [None, None];
                let mut null = false;
                for (i, e) in [lo, hi].into_iter().enumerate() {
                    if let Some(e) = e {
                        match int(&self.eval(e, &kenv)?) {
                            Some(Some(v)) => b[i] = Some(v),
                            Some(None) => null = true,
                            None => ints_ok = false,
                        }
                    }
                }
                if null && ints_ok {
                    // a comparison with NULL is never true
                    tids = Some(Vec::new());
                } else if ints_ok {
                    tids = self.st.index_range_tids(oid, index_no, None, b[0], b[1])?;
                }
            }
        }
        let st = self.st;
        let snap = self.snap.clone();
        let mut buf = Vec::new();
        let mut emit = |ex: &mut Executor<'a>, tid: crate::storage::heap::Tid, v: &[Value]| -> Result<bool> {
            if with_tid {
                buf.clear();
                buf.extend_from_slice(v);
                buf.push(Value::Int(tid as i64));
                f(ex, &buf)
            } else {
                f(ex, v)
            }
        };
        match tids {
            Some(tids) => {
                for (tid, v) in st.fetch_visible(oid, &tids, &snap)? {
                    if !emit(self, tid, v)? {
                        return Ok(false);
                    }
                }
            }
            None => {
                for (tid, v) in st.scan(oid, &snap)? {
                    if !emit(self, tid, v)? {
                        return Ok(false);
                    }
                }
            }
        }
        Ok(true)
    }

    /// Hash set of an uncorrelated `IN (subquery)`'s values, built once.
    fn in_set<'s>(&mut self, sub: &'s SubPlan, env: &Env) -> Result<&'s InSet> {
        if let Some(s) = sub.in_set.get() {
            return Ok(s);
        }
        let rows = self.first_col_values(&sub.plan, env)?;
        let mut has_null = false;
        let mut class = None;
        let mut mixed = false;
        let mut all_int = true;
        for v in &rows {
            if v.is_null() {
                has_null = true;
                continue;
            }
            all_int &= matches!(v, Value::Int(_));
            let c = hash_class(v);
            if *class.get_or_insert(c) != c {
                mixed = true;
                break;
            }
        }
        let mut set = HashSet::new();
        let mut ints = None;
        if !mixed {
            if all_int {
                let mut is = HashSet::with_capacity_and_hasher(rows.len(), Default::default());
                for v in &rows {
                    if let Value::Int(i) = v {
                        is.insert(*i);
                    }
                }
                ints = Some(is);
            } else {
                set.reserve(rows.len());
                for v in &rows {
                    if !v.is_null() {
                        set.insert(v.key_part());
                    }
                }
            }
        }
        let s = InSet { vals: rows, set, ints, has_null, class: if mixed { None } else { class } };
        let _ = sub.in_set.set(s);
        Ok(sub.in_set.get().expect("in_set was just set"))
    }

    /// The first column of `plan`'s rows (a one-column subquery), computed
    /// by parallel workers when the plan allows, without building rows.
    fn first_col_values(&mut self, plan: &Plan, env: &Env) -> Result<Vec<Value>> {
        if let Plan::Project { input, exprs } = plan
            && exprs.len() == 1
        {
            let mut xs: Vec<&BExpr> = exprs.iter().collect();
            if let Some(oid) = par_chain(input, &mut xs) {
                self.prebuild_in_sets(oid, &xs);
            }
            if par_safe(&exprs[0])
                && let Some(ps) = par_source(input)
            {
                let x = Shared(&exprs[0]);
                let mask = Some(cols_used(exprs.iter()));
                let parts = self.par_scan(&ps, mask, Vec::new, |ex, out: &mut Vec<Value>, r| {
                    let x = *x.get();
                    let e = Env { row: r, parent: None };
                    out.push(match operand(x, &e) {
                        Some(v) => v.clone(),
                        None => ex.eval(x, &e)?,
                    });
                    Ok(())
                })?;
                if let Some(parts) = parts {
                    return Ok(parts.into_iter().flatten().collect());
                }
            }
        }
        let mut out = Vec::new();
        self.for_each_row(plan, Some(env), &mut |_, r| {
            out.push(r[0].clone());
            Ok(true)
        })?;
        Ok(out)
    }

    /// Build the hash sets of the uncorrelated `IN (subquery)`s in `exprs`
    /// ahead of a parallel scan of `oid`, so that workers can probe them
    /// (`par_safe` accepts an `IN` only once its set exists). A set is built
    /// only when the scan will run in parallel and the subquery calls no
    /// volatile function; if building fails the set stays unbuilt, and the
    /// sequential evaluation meets the same error if (and when) it gets there.
    fn prebuild_in_sets(&mut self, oid: Oid, exprs: &[&BExpr]) {
        let mut subs = Vec::new();
        for e in exprs {
            e.visit(&mut |x| {
                if let BExpr::InSub { sub, .. } = x
                    && !sub.correlated
                    && sub.in_set.get().is_none()
                {
                    subs.push(&**sub);
                }
            });
        }
        if subs.is_empty() {
            return;
        }
        match self.st.scan_bounds(oid) {
            Ok((lo, hi)) if parallel_workers(hi - lo) > 1 => {}
            _ => return,
        }
        for sub in subs {
            if !sub.plan.has_volatile() {
                let _ = self.in_set(sub, &Env { row: EMPTY, parent: None });
            }
        }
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
                // fast path: integer expressions of columns and constants
                if let (Some(a), Some(b)) = (int_val(left, env), int_val(right, env)) {
                    match (a, b) {
                        (Some(a), Some(b)) => {
                            if let Some(v) = int_binary(*op, a, b, *ty) {
                                return v;
                            }
                        }
                        _ if is_cmp(*op) || is_int_arith(*op, *ty) => return Ok(Value::Null),
                        _ => {}
                    }
                }
                let l = self.eval(left, env)?;
                let r = self.eval(right, env)?;
                if let (Value::Int(a), Value::Int(b)) = (&l, &r) {
                    if let Some(v) = int_binary(*op, *a, *b, *ty) {
                        return v;
                    }
                }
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
                if !sub.correlated {
                    return self.in_set(sub, env)?.probe(&v, *negated);
                }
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
                let mut key: HKey = Vec::with_capacity(h.outer_keys.len());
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
                        let mut s = HashSet::new();
                        self.for_each_row(&h.plan, Some(env), &mut |_, r| {
                            if r.iter().all(|v| !v.is_null()) {
                                s.insert(row_key(r.iter()));
                            }
                            Ok(true)
                        })?;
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
                if sub.as_array {
                    return Ok(Value::Array(rows.iter().map(|r| r[0].clone()).collect()));
                }
                match rows.len() {
                    0 => Ok(Value::Null),
                    1 => Ok(rows[0][0].clone()),
                    _ => Err(PgError::new("21000", "more than one row returned by a subquery used as an expression")),
                }
            }
            BExpr::Like { expr, pattern, negated, ci: false } => {
                if let (Some(Value::Text(sv)), Some(Value::Text(pv))) = (operand(expr, env), operand(pattern, env)) {
                    return Ok(Value::Bool(like_match(sv, pv)? != *negated));
                }
                let v = self.eval(expr, env)?;
                let p = self.eval(pattern, env)?;
                if v.is_null() || p.is_null() {
                    return Ok(Value::Null);
                }
                Ok(Value::Bool(like_match(&v.to_text(), &p.to_text())? != *negated))
            }
            BExpr::Like { expr, pattern, negated, ci } => {
                let v = self.eval(expr, env)?;
                let p = self.eval(pattern, env)?;
                if v.is_null() || p.is_null() {
                    return Ok(Value::Null);
                }
                let (s, p) = if *ci {
                    (v.to_text().to_lowercase(), p.to_text().to_lowercase())
                } else {
                    (v.to_text(), p.to_text())
                };
                Ok(Value::Bool(like_match(&s, &p)? != *negated))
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
        if let Some(r) = crate::funcs::call(name, &a, ty) {
            return r;
        }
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
            // true on replicas (PostgreSQL: on a standby in recovery)
            "pg_is_in_recovery" => return Ok(Value::Bool(self.st.is_read_only())),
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
                if !self.st.sequences.lock().unwrap().contains_key(&n) {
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

/// Which level-0 columns `exprs` read.
fn cols_used<'e>(exprs: impl Iterator<Item = &'e BExpr>) -> Vec<bool> {
    let mut mask = Vec::new();
    for e in exprs {
        e.walk_cols(0, &mut |d, i| {
            if d == 0 {
                if mask.len() <= i {
                    mask.resize(i + 1, false);
                }
                mask[i] = true;
            }
        });
    }
    mask
}

/// Column indexes if every key is a plain column of the current row.
fn plain_cols(keys: &[BExpr]) -> Option<Vec<usize>> {
    keys.iter()
        .map(|k| match k {
            BExpr::Col { depth: 0, idx } => Some(*idx),
            _ => None,
        })
        .collect()
}

fn is_join(p: &Plan) -> bool {
    matches!(p, Plan::HashJoin { .. } | Plan::NestedLoop { .. })
}

/// Append `src` to `row`, copying only the columns set in `mask` (offset by
/// `base`); the rest become NULL.
#[inline]
fn extend_masked(row: &mut Row, src: &[Value], mask: Option<&Vec<bool>>, base: usize) {
    match mask {
        None => row.extend_from_slice(src),
        Some(m) => row.extend(src.iter().enumerate().map(|(i, v)| {
            if m.get(base + i).copied().unwrap_or(false) {
                v.clone()
            } else {
                Value::Null
            }
        })),
    }
}

#[inline]
fn is_cmp(op: BinaryOp) -> bool {
    use BinaryOp::*;
    matches!(op, Eq | NotEq | Lt | LtEq | Gt | GtEq)
}

#[inline]
fn is_int_arith(op: BinaryOp, ty: DataType) -> bool {
    use BinaryOp::*;
    matches!(op, Add | Sub | Mul | Mod) && matches!(ty, DataType::Int2 | DataType::Int4 | DataType::Int8)
}

#[inline]
fn cmp_holds(op: BinaryOp, o: Ordering) -> bool {
    use BinaryOp::*;
    match op {
        Eq => o == Ordering::Equal,
        NotEq => o != Ordering::Equal,
        Lt => o == Ordering::Less,
        LtEq => o != Ordering::Greater,
        Gt => o == Ordering::Greater,
        _ => o != Ordering::Less,
    }
}

/// Value of an integer expression built from columns, constants and
/// `+ - * %` without allocating: `Some(None)` is NULL; `None` means the
/// expression is not of that shape or needs the general path (overflow,
/// division by zero), which then reports the error.
#[inline]
fn int_val(e: &BExpr, env: &Env) -> Option<Option<i64>> {
    match e {
        BExpr::Col { depth: 0, idx } => match env.row.get(*idx)? {
            Value::Int(i) => Some(Some(*i)),
            Value::Null => Some(None),
            _ => None,
        },
        BExpr::Col { depth, idx } => match env.get(*depth, *idx).ok()? {
            Value::Int(i) => Some(Some(*i)),
            Value::Null => Some(None),
            _ => None,
        },
        BExpr::Const(Value::Int(i)) => Some(Some(*i)),
        BExpr::Binary { op, left, right, ty } if is_int_arith(*op, *ty) => {
            let a = int_val(left, env)?;
            let b = int_val(right, env)?;
            let (Some(a), Some(b)) = (a, b) else { return Some(None) };
            let r = match op {
                BinaryOp::Add => a.checked_add(b)?,
                BinaryOp::Sub => a.checked_sub(b)?,
                BinaryOp::Mul => a.checked_mul(b)?,
                _ => {
                    if b == 0 {
                        return None;
                    }
                    a.checked_rem(b).unwrap_or(0)
                }
            };
            let ok = match ty {
                DataType::Int2 => i16::try_from(r).is_ok(),
                DataType::Int4 => i32::try_from(r).is_ok(),
                _ => true,
            };
            ok.then_some(Some(r))
        }
        _ => None,
    }
}

/// A column of the current row or a constant, without cloning.
#[inline]
fn operand<'x>(e: &'x BExpr, env: &'x Env) -> Option<&'x Value> {
    match e {
        BExpr::Col { depth: 0, idx } => env.row.get(*idx),
        BExpr::Const(v) => Some(v),
        _ => None,
    }
}

/// Integer comparison / arithmetic; None when the general path is needed.
#[inline]
fn int_binary(op: BinaryOp, a: i64, b: i64, ty: DataType) -> Option<Result<Value>> {
    use BinaryOp::*;
    Some(Ok(match op {
        Eq => Value::Bool(a == b),
        NotEq => Value::Bool(a != b),
        Lt => Value::Bool(a < b),
        LtEq => Value::Bool(a <= b),
        Gt => Value::Bool(a > b),
        GtEq => Value::Bool(a >= b),
        Add | Sub | Mul | Mod if matches!(ty, DataType::Int2 | DataType::Int4 | DataType::Int8) => {
            let r = match op {
                Add => a.checked_add(b),
                Sub => a.checked_sub(b),
                Mul => a.checked_mul(b),
                _ => {
                    if b == 0 {
                        return None;
                    }
                    Some(a.checked_rem(b).unwrap_or(0))
                }
            };
            match r {
                Some(r) if check_int_range(r, ty).is_ok() => Value::Int(r),
                _ => return None,
            }
        }
        _ => return None,
    }))
}

pub fn binary_op(op: BinaryOp, l: Value, r: Value, ty: DataType) -> Result<Value> {
    use BinaryOp::*;
    if l.is_null() || r.is_null() {
        return Ok(Value::Null);
    }
    match op {
        Eq | NotEq | Lt | LtEq | Gt | GtEq => {
            let o = match (&l, &r) {
                (Value::Int(a), Value::Int(b)) => Some(a.cmp(b)),
                (Value::Text(a), Value::Text(b)) => Some(a.as_str().cmp(b.as_str())),
                _ => l.sql_cmp(&r)?,
            };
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

/// Exact numeric sum. Integers and same-scale numerics are added in i128;
/// the result is the same as adding every input as a numeric in turn.
#[derive(Default, Clone)]
struct NumSum {
    num: Option<crate::numeric::Numeric>,
    ints: i128,
    scaled: i128,
    scale: Option<u32>,
}

impl NumSum {
    fn add(&mut self, v: &Value) -> Result<()> {
        use crate::numeric::Numeric;
        match v {
            Value::Int(i) => {
                if let Some(x) = self.ints.checked_add(*i as i128) {
                    self.ints = x;
                    return Ok(());
                }
            }
            Value::Numeric(n) => {
                if let Some((m, sc)) = n.to_scaled() {
                    if self.scale.is_none_or(|s| s == sc) {
                        if let Some(x) = self.scaled.checked_add(m) {
                            self.scaled = x;
                            self.scale = Some(sc);
                            return Ok(());
                        }
                    }
                }
            }
            _ => {}
        }
        let x = to_numeric(v)?;
        self.num = Some(match &self.num {
            None => Numeric::zero().add(&x),
            Some(s) => s.add(&x),
        });
        Ok(())
    }

    /// Add another partial sum (exact, so the order does not matter).
    fn merge(&mut self, o: NumSum) -> Result<()> {
        use crate::numeric::Numeric;
        let mut extra: Vec<Numeric> = o.num.into_iter().collect();
        match self.ints.checked_add(o.ints) {
            Some(x) => self.ints = x,
            None => extra.push(Numeric::parse(&o.ints.to_string())?),
        }
        if let Some(sc) = o.scale {
            match self.scaled.checked_add(o.scaled) {
                Some(x) if self.scale.is_none_or(|s| s == sc) => {
                    self.scaled = x;
                    self.scale = Some(sc);
                }
                _ => extra.push(Numeric::from_scaled(o.scaled, sc)),
            }
        }
        for x in extra {
            self.num = Some(match &self.num {
                None => Numeric::zero().add(&x),
                Some(s) => s.add(&x),
            });
        }
        Ok(())
    }

    fn finish(self) -> Result<crate::numeric::Numeric> {
        use crate::numeric::Numeric;
        let mut s = self.num.unwrap_or_else(Numeric::zero);
        if let Some(sc) = self.scale {
            s = s.add(&Numeric::from_scaled(self.scaled, sc));
        }
        if self.ints != 0 {
            s = s.add(&Numeric::parse(&self.ints.to_string())?);
        }
        Ok(s)
    }
}

pub(crate) fn compare_sort(a: &Value, b: &Value, asc: bool, nulls_first: bool) -> Ordering {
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

// ---------------------------------------------------------------- hashing

/// Hasher for keys that are already well-mixed 64-bit hashes.
#[derive(Default)]
struct IdHasher(u64);

impl std::hash::Hasher for IdHasher {
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = mix(self.0, b as u64);
        }
    }
    fn write_u64(&mut self, n: u64) {
        self.0 = n;
    }
    fn finish(&self) -> u64 {
        self.0
    }
}

type IdMap<V> = HashMap<u64, V, std::hash::BuildHasherDefault<IdHasher>>;

const NO_ENTRY: u32 = u32::MAX;

/// Hash -> entry ids, chained through a flat array (no per-bucket
/// allocation). A chain yields ids in reverse insertion order.
#[derive(Default)]
struct HashIndex {
    heads: IdMap<u32>,
    next: Vec<u32>,
}

impl HashIndex {
    fn with_capacity(n: usize) -> Self {
        HashIndex { heads: IdMap::with_capacity_and_hasher(n, Default::default()), next: Vec::with_capacity(n) }
    }
    fn insert(&mut self, h: u64, id: usize) {
        if self.next.len() <= id {
            self.next.resize(id + 1, NO_ENTRY);
        }
        self.next[id] = self.heads.insert(h, id as u32).unwrap_or(NO_ENTRY);
    }
    fn chain(&self, h: u64) -> impl Iterator<Item = usize> + '_ {
        let mut cur = self.heads.get(&h).copied().unwrap_or(NO_ENTRY);
        std::iter::from_fn(move || {
            if cur == NO_ENTRY {
                return None;
            }
            let id = cur as usize;
            cur = self.next[id];
            Some(id)
        })
    }
}

#[inline]
fn mix(h: u64, x: u64) -> u64 {
    (h.rotate_left(5) ^ x).wrapping_mul(0x51_7c_c1_b7_27_22_0a_95)
}

/// Hash of a value consistent with `key_eq` (and with `Value::key_part`).
fn hash_value(h: u64, v: &Value) -> u64 {
    use crate::types::KeyPart;
    match v {
        Value::Null => mix(h, 1),
        Value::Int(i) => mix(mix(h, 2), *i as u64),
        Value::Bool(b) => mix(mix(h, 3), *b as u64),
        Value::Text(t) => {
            let mut h = mix(h, 4);
            let b = t.as_bytes();
            let mut chunks = b.chunks_exact(8);
            for c in &mut chunks {
                h = mix(h, u64::from_le_bytes(c.try_into().unwrap()));
            }
            let mut last = 0u64;
            for (i, &x) in chunks.remainder().iter().enumerate() {
                last |= (x as u64) << (8 * i);
            }
            mix(mix(h, last), b.len() as u64)
        }
        _ => match v.key_part() {
            KeyPart::Num(i) => mix(mix(h, 2), i as u64),
            KeyPart::NumStr(s) => {
                let mut h = mix(h, 5);
                for &x in s.as_bytes() {
                    h = mix(h, x as u64);
                }
                h
            }
            other => hash_value(h, &match other {
                KeyPart::Null => Value::Null,
                KeyPart::Bool(b) => Value::Bool(b),
                KeyPart::Text(t) => Value::Text(t),
                _ => unreachable!(),
            }),
        },
    }
}

fn hash_values<'v>(vals: impl Iterator<Item = &'v Value>) -> u64 {
    let mut h = 0u64;
    for v in vals {
        h = hash_value(h, v);
    }
    h
}

/// Equality used for grouping / hashing (NULL equals NULL).
#[inline]
fn key_eq(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Int(x), Value::Int(y)) => x == y,
        (Value::Text(x), Value::Text(y)) => x == y,
        (Value::Null, Value::Null) => true,
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::Null, _) | (_, Value::Null) => false,
        (Value::Text(_), _) | (_, Value::Text(_)) => false,
        _ => a.key_part() == b.key_part(),
    }
}

fn keys_eq<'v>(a: impl Iterator<Item = &'v Value>, b: impl Iterator<Item = &'v Value>) -> bool {
    a.zip(b).all(|(x, y)| key_eq(x, y))
}

impl InSet {
    /// `v IN (rows)` (or NOT IN), with SQL's NULL rules.
    fn probe(&self, v: &Value, negated: bool) -> Result<Value> {
        if self.vals.is_empty() {
            return Ok(Value::Bool(negated));
        }
        if v.is_null() {
            return Ok(Value::Null);
        }
        let found = match (&self.ints, v) {
            (Some(ints), Value::Int(i)) => Some(ints.contains(i)),
            // hash only when every value is of the same kind as `v`, so that
            // hash equality is exactly SQL equality
            _ if self.class == Some(hash_class(v)) => Some(match &self.ints {
                Some(ints) => matches!(v.key_part(), crate::types::KeyPart::Num(i) if ints.contains(&i)),
                None => self.set.contains(&v.key_part()),
            }),
            _ => None,
        };
        match found {
            Some(true) => return Ok(Value::Bool(!negated)),
            Some(false) => return Ok(if self.has_null { Value::Null } else { Value::Bool(negated) }),
            None => {}
        }
        let mut saw_null = false;
        for x in &self.vals {
            match v.sql_cmp(x)? {
                Some(Ordering::Equal) => return Ok(Value::Bool(!negated)),
                None => saw_null = true,
                _ => {}
            }
        }
        Ok(if saw_null { Value::Null } else { Value::Bool(negated) })
    }
}

/// Kinds of values whose `key_part` equality matches SQL `=` within the kind
/// (integers and numerics compare exactly with each other).
fn hash_class(v: &Value) -> u8 {
    match v {
        Value::Int(_) | Value::Numeric(_) => 0,
        Value::Float(_) => 1,
        Value::Text(_) => 2,
        Value::Bool(_) => 3,
        Value::Null => 4,
        Value::Interval(_) => 5,
        Value::Bytes(_) => 6,
        Value::Array(_) => 7,
    }
}

pub(crate) fn row_key<'a>(vals: impl Iterator<Item = &'a Value>) -> HKey {
    vals.map(|v| v.key_part()).collect()
}

/// Stable sort order of `n` rows whose sort keys are stored row-major in
/// `kvals`. A single integer key is sorted as packed integers (the row
/// number breaks ties, so the order equals the stable comparison sort).
fn sort_perm(keys: &[SortKey], kvals: &[Value], n: usize) -> Vec<u32> {
    if let [k] = keys {
        if kvals.iter().all(|v| matches!(v, Value::Int(_) | Value::Null)) {
            let mut nulls: Vec<u32> = Vec::new();
            let mut packed: Vec<(u64, u32)> = Vec::with_capacity(kvals.len());
            for (i, v) in kvals.iter().enumerate() {
                match v {
                    Value::Int(x) => packed.push((pack_int(*x, k.asc), i as u32)),
                    _ => nulls.push(i as u32),
                }
            }
            radix_sort(&mut packed);
            let sorted = packed.into_iter().map(|(_, i)| i);
            return if k.nulls_first { nulls.into_iter().chain(sorted).collect() } else { sorted.chain(nulls).collect() };
        }
    }
    let nk = keys.len();
    let mut perm: Vec<u32> = (0..n as u32).collect();
    perm.sort_by(|&a, &b| {
        let (a, b) = (a as usize * nk, b as usize * nk);
        cmp_keys(keys, &kvals[a..a + nk], &kvals[b..b + nk])
    });
    perm
}

/// An integer as a u64 whose unsigned order is the sort order.
#[inline]
fn pack_int(x: i64, asc: bool) -> u64 {
    let c = (x as u64) ^ (1 << 63);
    if asc { c } else { !c }
}

fn unpack_int(c: u64, asc: bool) -> i64 {
    ((if asc { c } else { !c }) ^ (1 << 63)) as i64
}

/// Stable LSD radix sort on the u64 key, one byte per pass; passes where
/// every key has the same byte are skipped.
fn radix_sort(v: &mut Vec<(u64, u32)>) {
    let n = v.len();
    if n < 256 {
        v.sort_by_key(|&(k, _)| k);
        return;
    }
    let mut counts = [[0usize; 256]; 8];
    for &(k, _) in v.iter() {
        for (b, c) in counts.iter_mut().enumerate() {
            c[((k >> (b * 8)) & 0xff) as usize] += 1;
        }
    }
    let mut buf: Vec<(u64, u32)> = vec![(0, 0); n];
    for (b, c) in counts.iter().enumerate() {
        if c.iter().any(|&x| x == n) {
            continue;
        }
        let mut pos = [0usize; 256];
        let mut sum = 0;
        for d in 0..256 {
            pos[d] = sum;
            sum += c[d];
        }
        for &e in v.iter() {
            let d = ((e.0 >> (b * 8)) & 0xff) as usize;
            buf[pos[d]] = e;
            pos[d] += 1;
        }
        std::mem::swap(v, &mut buf);
    }
}

fn cmp_keys(keys: &[SortKey], a: &[Value], b: &[Value]) -> Ordering {
    for (i, k) in keys.iter().enumerate() {
        let o = compare_sort(&a[i], &b[i], k.asc, k.nulls_first);
        if o != Ordering::Equal {
            return o;
        }
    }
    Ordering::Equal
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
            let mut counts: HashMap<HKey, usize> = HashMap::new();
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
    // Byte-wise matching is exact unless `_` has to match a multi-byte char.
    if s.is_ascii() || !p.contains('_') {
        return like_match_units(s.as_bytes(), p.as_bytes(), b'%', b'_', b'\\');
    }
    let s: Vec<char> = s.chars().collect();
    let p: Vec<char> = p.chars().collect();
    like_match_units(&s, &p, '%', '_', '\\')
}

fn like_match_units<T: Copy + PartialEq>(s: &[T], p: &[T], pct: T, us: T, esc: T) -> Result<bool> {
    // iterative matcher with backtracking on '%'
    let (mut si, mut pi) = (0usize, 0usize);
    let mut star: Option<(usize, usize)> = None;
    loop {
        if pi < p.len() {
            let c = p[pi];
            if c == pct {
                star = Some((pi, si));
                pi += 1;
                continue;
            }
            match c {
                _ if c == us && si < s.len() => {
                    si += 1;
                    pi += 1;
                    continue;
                }
                _ if c == esc => {
                    if pi + 1 >= p.len() {
                        return Err(PgError::new("22025", "LIKE pattern must not end with escape character"));
                    }
                    if si < s.len() && s[si] == p[pi + 1] {
                        si += 1;
                        pi += 2;
                        continue;
                    }
                }
                _ if c != us && si < s.len() && s[si] == c => {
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

#[derive(Clone)]
pub(crate) enum AggAcc {
    Count(i64),
    SumInt(i128, bool),
    SumFloat(f64, bool),
    SumNum(Box<NumSum>, bool),
    Avg(f64, i64),
    AvgNum(Box<NumSum>, i64),
    MinMax(Option<Value>),
    Bool(Option<bool>),
    Str(Option<String>),
}

impl AggAcc {
    pub(crate) fn new(spec: &AggSpec) -> AggWithState {
        let acc = match spec.func {
            AggFunc::Count | AggFunc::CountStar => AggAcc::Count(0),
            AggFunc::Sum => match spec.ty {
                DataType::Int8 => AggAcc::SumInt(0, false),
                DataType::Numeric(_) => AggAcc::SumNum(Box::default(), false),
                _ => AggAcc::SumFloat(0.0, false),
            },
            AggFunc::Avg => match spec.ty {
                DataType::Numeric(_) => AggAcc::AvgNum(Box::default(), 0),
                _ => AggAcc::Avg(0.0, 0),
            },
            AggFunc::Min | AggFunc::Max => AggAcc::MinMax(None),
            AggFunc::BoolAnd | AggFunc::BoolOr => AggAcc::Bool(None),
            AggFunc::StringAgg => AggAcc::Str(None),
        };
        AggWithState { acc, seen: if spec.distinct { Some(Box::default()) } else { None } }
    }
}

#[derive(Clone)]
pub(crate) struct AggWithState {
    acc: AggAcc,
    seen: Option<Box<HashSet<HKey>>>,
}

impl AggWithState {
    pub(crate) fn add(&mut self, spec: &AggSpec, args: &[Value]) -> Result<()> {
        if spec.func == AggFunc::CountStar {
            if let AggAcc::Count(c) = &mut self.acc {
                *c += 1;
            }
            return Ok(());
        }
        if args[0].is_null() {
            return Ok(());
        }
        if let Some(seen) = &mut self.seen {
            if !seen.insert(row_key(args.iter())) {
                return Ok(());
            }
        }
        let v = &args[0];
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
                s.add(v)?;
                *any = true;
            }
            AggAcc::Avg(s, n) => {
                *s += v.as_f64().unwrap_or(0.0);
                *n += 1;
            }
            AggAcc::AvgNum(s, n) => {
                s.add(v)?;
                *n += 1;
            }
            AggAcc::MinMax(cur) => {
                if minmax_replaces(spec, cur, v)? {
                    *cur = Some(v.clone());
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

    /// Fold in the state of a later part of the input (see `mergeable`).
    fn merge(&mut self, spec: &AggSpec, o: AggWithState) -> Result<()> {
        match (&mut self.acc, o.acc) {
            (AggAcc::Count(a), AggAcc::Count(b)) => *a += b,
            (AggAcc::SumInt(a, any), AggAcc::SumInt(b, bany)) => {
                *a += b;
                *any |= bany;
            }
            (AggAcc::SumNum(a, any), AggAcc::SumNum(b, bany)) => {
                a.merge(*b)?;
                *any |= bany;
            }
            (AggAcc::AvgNum(a, n), AggAcc::AvgNum(b, bn)) => {
                a.merge(*b)?;
                *n += bn;
            }
            (AggAcc::MinMax(cur), AggAcc::MinMax(Some(v))) => {
                if minmax_replaces(spec, cur, &v)? {
                    *cur = Some(v);
                }
            }
            (AggAcc::MinMax(_), AggAcc::MinMax(None)) => {}
            (AggAcc::Bool(cur), AggAcc::Bool(b)) => {
                *cur = match (*cur, b) {
                    (None, x) | (x, None) => x,
                    (Some(c), Some(b)) => Some(if spec.func == AggFunc::BoolAnd { c && b } else { c || b }),
                };
            }
            _ => return Err(PgError::internal("aggregate states cannot be combined")),
        }
        Ok(())
    }

    pub(crate) fn finish(self, spec: &AggSpec) -> Result<Value> {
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
                    Value::Numeric(s.finish()?)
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
                    Value::Numeric(s.finish()?.div(&crate::numeric::Numeric::from_i64(n))?)
                }
            }
            AggAcc::MinMax(v) => v.unwrap_or(Value::Null),
            AggAcc::Bool(b) => b.map(Value::Bool).unwrap_or(Value::Null),
            AggAcc::Str(s) => s.map(Value::Text).unwrap_or(Value::Null),
        })
    }
}

/// Does `v` replace the current min/max? Ties take the newer value, like
/// numeric_larger/text_larger.
fn minmax_replaces(spec: &AggSpec, cur: &Option<Value>, v: &Value) -> Result<bool> {
    Ok(match cur {
        None => true,
        Some(c) => {
            let o = v.sql_cmp(c)?.unwrap_or(Ordering::Equal);
            (spec.func == AggFunc::Min && o != Ordering::Greater) || (spec.func == AggFunc::Max && o != Ordering::Less)
        }
    })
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

// ---------------------------------------------------------------- parallel scans

/// Tables with at least this many heap slots are scanned by several threads
/// (like PostgreSQL's parallel sequential scan with partial aggregation).
pub const PARALLEL_MIN_SLOTS: usize = 32 * 1024;
/// Smallest slot range given to one worker.
const PARALLEL_CHUNK_MIN: usize = 16 * 1024;
/// Partial groups needed before the merge of partial aggregates is split
/// among threads.
const PARALLEL_MERGE_MIN_GROUPS: usize = 4096;

thread_local! {
    static PARALLEL_LIMIT: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

/// Override the number of worker threads on this thread (1 disables
/// parallel scans; None restores the default). Used by tests and benchmarks.
pub fn set_parallel_workers(n: Option<usize>) {
    PARALLEL_LIMIT.with(|c| c.set(n));
}

thread_local! {
    static PARALLEL_SCANS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Number of scans this thread has handed to parallel workers (for tests).
pub fn parallel_scans() -> u64 {
    PARALLEL_SCANS.with(|c| c.get())
}

fn parallel_workers(slots: usize) -> usize {
    static DEFAULT: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    let max = PARALLEL_LIMIT.with(|c| c.get()).unwrap_or_else(|| {
        *DEFAULT.get_or_init(|| {
            std::env::var("PGRS_PARALLEL_WORKERS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or_else(|| std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1))
                .clamp(1, 64)
        })
    });
    // PGRS_PARALLEL_MIN_SLOTS lowers the thresholds (tests use 1 to run
    // every scan of their small tables in parallel)
    let (min_slots, chunk) = match parallel_min_override() {
        Some(m) => (m.max(1), 1),
        None => (PARALLEL_MIN_SLOTS, PARALLEL_CHUNK_MIN),
    };
    if slots < min_slots {
        return 1;
    }
    max.min(slots / chunk).max(1)
}

fn parallel_min_override() -> Option<usize> {
    static MIN: std::sync::OnceLock<Option<usize>> = std::sync::OnceLock::new();
    *MIN.get_or_init(|| std::env::var("PGRS_PARALLEL_MIN_SLOTS").ok().and_then(|v| v.parse().ok()))
}

fn parallel_merge_min() -> usize {
    if parallel_min_override().is_some() { 1 } else { PARALLEL_MERGE_MIN_GROUPS }
}

/// Shares plan pieces with worker threads. Only built for expressions that
/// `par_safe` accepted: those contain no subplans (whose result cache is the
/// only interior mutability in a plan) and no volatile or session-state
/// functions, so evaluating them from several threads at once is sound and
/// gives the same values as evaluating them in turn.
struct Shared<T>(T);
unsafe impl<T> Sync for Shared<T> {}
unsafe impl<T> Send for Shared<T> {}

impl<T> Shared<T> {
    // a method call makes closures capture the whole wrapper (edition 2021+
    // closures would otherwise capture the non-Sync field itself)
    fn get(&self) -> &T {
        &self.0
    }
}

/// Can `e` be evaluated by a worker thread with the same result?
fn par_safe(e: &BExpr) -> bool {
    match e {
        BExpr::Const(_) | BExpr::UnknownLit(..) | BExpr::Param(_) => true,
        // outer references would need the caller's Env
        BExpr::Col { depth, .. } => *depth == 0,
        BExpr::Unary { expr, .. } | BExpr::IsNull { expr, .. } | BExpr::IsBool { expr, .. } | BExpr::Cast { expr, .. } => par_safe(expr),
        BExpr::Binary { left, right, .. } | BExpr::IsDistinct { left, right, .. } => par_safe(left) && par_safe(right),
        BExpr::InList { expr, list, .. } => par_safe(expr) && list.iter().all(par_safe),
        // an uncorrelated IN whose hash set is built is only read
        BExpr::InSub { expr, sub, .. } => !sub.correlated && sub.in_set.get().is_some() && par_safe(expr),
        BExpr::Exists { .. } | BExpr::ScalarSub(_) | BExpr::AnyAll { .. } => false,
        BExpr::Like { expr, pattern, .. } => par_safe(expr) && par_safe(pattern),
        BExpr::Case { operand, whens, else_expr } => {
            operand.as_deref().is_none_or(par_safe)
                && whens.iter().all(|(a, b)| par_safe(a) && par_safe(b))
                && else_expr.as_deref().is_none_or(par_safe)
        }
        BExpr::Func { name, args, .. } => {
            !matches!(name.as_str(), "random" | "gen_random_uuid" | "nextval" | "currval" | "setval" | "lastval")
                && args.iter().all(par_safe)
        }
    }
}

/// Hash join whose probe (left) side is split among workers; the build
/// (right) side is computed once and shared read-only.
struct ParJoin<'p> {
    right: &'p Plan,
    left_join: bool,
    lkeys: &'p [BExpr],
    rkeys: &'p [BExpr],
    extra: Option<&'p BExpr>,
    lwidth: usize,
    rwidth: usize,
}

/// A sequential scan of a table under zero or more filters (innermost
/// first), optionally probing one hash join with further filters above it
/// (`post`), all safe for workers.
struct ParSrc<'p> {
    oid: Oid,
    preds: Vec<&'p BExpr>,
    join: Option<ParJoin<'p>>,
    post: Vec<&'p BExpr>,
}

fn par_source(plan: &Plan) -> Option<ParSrc<'_>> {
    match plan {
        Plan::SeqScan { oid, with_tid: false, .. } => Some(ParSrc { oid: *oid, preds: Vec::new(), join: None, post: Vec::new() }),
        Plan::Filter { input, pred } if par_safe(pred) => {
            let mut s = par_source(input)?;
            if s.join.is_some() {
                s.post.push(pred);
            } else {
                s.preds.push(pred);
            }
            Some(s)
        }
        Plan::HashJoin { left, right, kind, lkeys, rkeys, extra, lwidth, rwidth }
            if matches!(kind, JoinKind::Inner | JoinKind::Left) && lkeys.iter().all(par_safe) && extra.as_ref().is_none_or(par_safe) =>
        {
            let s = par_source(left)?;
            if s.join.is_some() {
                return None;
            }
            Some(ParSrc {
                join: Some(ParJoin {
                    right,
                    left_join: matches!(kind, JoinKind::Left),
                    lkeys,
                    rkeys,
                    extra: extra.as_ref(),
                    lwidth: *lwidth,
                    rwidth: *rwidth,
                }),
                ..s
            })
        }
        _ => None,
    }
}

/// The scanned table and the expressions of a plan shaped like `par_source`
/// accepts (without its `par_safe` checks), for `prebuild_in_sets`.
fn par_chain<'p>(plan: &'p Plan, out: &mut Vec<&'p BExpr>) -> Option<Oid> {
    match plan {
        Plan::SeqScan { oid, with_tid: false, .. } => Some(*oid),
        Plan::Filter { input, pred } => {
            out.push(pred);
            par_chain(input, out)
        }
        Plan::HashJoin { left, lkeys, extra, .. } => {
            out.extend(lkeys.iter().chain(extra.iter()));
            par_chain(left, out)
        }
        _ => None,
    }
}

/// The build side of a parallel hash join.
struct ParBuild<'r> {
    rows: Vec<&'r [Value]>,
    table: HashIndex,
    /// Evaluated right keys (row-major) when the keys are not plain columns.
    rkeyvals: Vec<Value>,
    cols: Option<(Vec<usize>, Vec<usize>)>,
    nk: usize,
}

/// Partition (0..n) of a hash, for splitting hash work among threads.
#[inline]
fn hash_part(h: u64, n: usize) -> usize {
    (((h >> 32) * n as u64) >> 32) as usize
}

/// Partial aggregation state of one worker.
struct PartAgg {
    states: Vec<(Row, Vec<AggWithState>)>,
    hashes: Vec<u64>,
    index: HashIndex,
    /// Row number (within the worker's range) where each group first appeared.
    first: Vec<usize>,
    rows: usize,
    gbuf: Vec<Value>,
    args: Vec<Value>,
}

/// Groups of a single integer key (GROUP BY of an integer column or
/// `+ - * %` of one): the key is computed without building a `Value` and
/// looked up in an open-addressing table, and the aggregate states of all
/// groups live in one flat vector (no allocation per group).
struct IntGroups {
    /// slot -> (key, group number + 1); group 0 marks an empty slot
    table: Vec<(i64, u32)>,
    keys: Vec<i64>,
    null_group: Option<u32>,
    /// `accs[g * naggs + a]`
    accs: Vec<AggWithState>,
    /// Row number (within the scanned range) where each group first appeared.
    first: Vec<usize>,
    rows: usize,
    args: Vec<Value>,
    /// Is group g the NULL key? (`keys[g]` is then unused)
    is_null: Vec<bool>,
}

/// Error used by a worker to stop the integer-key fast path (the key was
/// not an integer, or its arithmetic needs the general path for its error).
fn int_groups_bail() -> PgError {
    PgError::internal("int-groups: general path needed")
}

fn is_int_groups_bail(e: &PgError) -> bool {
    e.code == "XX000" && e.message == "int-groups: general path needed"
}

/// Is `e` made of columns, integer constants and integer `+ - * %` only?
fn int_key_shape(e: &BExpr) -> bool {
    match e {
        BExpr::Col { .. } | BExpr::Const(Value::Int(_)) => true,
        BExpr::Binary { op, left, right, ty } => is_int_arith(*op, *ty) && int_key_shape(left) && int_key_shape(right),
        _ => false,
    }
}

#[inline]
fn int_slot(k: i64, mask: usize) -> usize {
    let h = (k as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    (h ^ (h >> 32)) as usize & mask
}

impl IntGroups {
    fn new() -> Self {
        IntGroups { table: vec![(0, 0); 64], keys: Vec::new(), null_group: None, accs: Vec::new(), first: Vec::new(), rows: 0, args: Vec::new(), is_null: Vec::new() }
    }

    /// An empty table sized for about `n` groups without rehashing.
    fn with_capacity(n: usize) -> Self {
        let mut g = IntGroups::new();
        g.table = vec![(0, 0); (n * 2 + 1).next_power_of_two().max(64)];
        g.keys.reserve(n);
        g.is_null.reserve(n);
        g.first.reserve(n);
        g
    }

    fn len(&self) -> usize {
        self.keys.len()
    }

    /// Group of key `k` (None: NULL), created with fresh states if new.
    #[inline]
    fn group(&mut self, k: Option<i64>, aggs: &[AggSpec]) -> usize {
        let Some(k) = k else {
            if let Some(g) = self.null_group {
                return g as usize;
            }
            let g = self.push_group(0, true, aggs);
            self.null_group = Some(g as u32);
            return g;
        };
        let mask = self.table.len() - 1;
        let mut i = int_slot(k, mask);
        loop {
            let (ek, e) = self.table[i];
            if e == 0 {
                break;
            }
            if ek == k {
                return (e - 1) as usize;
            }
            i = (i + 1) & mask;
        }
        let g = self.push_group(k, false, aggs);
        self.table[i] = (k, g as u32 + 1);
        if self.keys.len() * 2 > self.table.len() {
            self.rehash();
        }
        g
    }

    fn push_group(&mut self, k: i64, null: bool, aggs: &[AggSpec]) -> usize {
        let g = self.keys.len();
        self.keys.push(k);
        self.is_null.push(null);
        self.first.push(self.rows);
        self.accs.extend(aggs.iter().map(AggAcc::new));
        g
    }

    fn rehash(&mut self) {
        let size = self.table.len() * 2;
        let mask = size - 1;
        let mut table = vec![(0i64, 0u32); size];
        for (g, (&k, &null)) in self.keys.iter().zip(&self.is_null).enumerate() {
            if null {
                continue;
            }
            let mut i = int_slot(k, mask);
            while table[i].1 != 0 {
                i = (i + 1) & mask;
            }
            table[i] = (k, g as u32 + 1);
        }
        self.table = table;
    }

    /// Feed one input row; Ok(false) when the key needs the general path.
    #[inline]
    fn add_row(&mut self, ex: &mut Executor, group: &BExpr, aggs: &[AggSpec], e: &Env) -> Result<bool> {
        let Some(k) = int_val(group, e) else { return Ok(false) };
        let gi = self.group(k, aggs);
        self.rows += 1;
        let base = gi * aggs.len();
        for (ai, spec) in aggs.iter().enumerate() {
            if let Some(f) = &spec.filter {
                if ex.eval(f, e)? != Value::Bool(true) {
                    continue;
                }
            }
            if let [a] = spec.args.as_slice() {
                if let Some(v) = operand(a, e) {
                    self.accs[base + ai].add(spec, std::slice::from_ref(v))?;
                    continue;
                }
            }
            let mut args = std::mem::take(&mut self.args);
            args.clear();
            let mut res = Ok(());
            for a in &spec.args {
                match ex.eval(a, e) {
                    Ok(v) => args.push(v),
                    Err(err) => {
                        res = Err(err);
                        break;
                    }
                }
            }
            if res.is_ok() {
                res = self.accs[base + ai].add(spec, &args);
            }
            self.args = args;
            res?;
        }
        Ok(true)
    }

    fn key_value(&self, g: usize) -> Value {
        if self.is_null[g] { Value::Null } else { Value::Int(self.keys[g]) }
    }

    /// Output rows in group order, and the lookups of the hash-order
    /// emulation (a lookup per new group, plus one standing for the lookups
    /// of the rows after the last new group).
    fn finish(self, aggs: &[AggSpec], lookups: &mut Vec<usize>) -> Result<Vec<Row>> {
        let n = self.len();
        lookups.extend(0..n);
        if let Some(&last) = self.first.last() {
            if self.rows > last + 1 {
                lookups.push(0);
            }
        }
        let keys: Vec<Value> = (0..n).map(|g| self.key_value(g)).collect();
        let mut out = Vec::with_capacity(n);
        let mut accs = self.accs.into_iter();
        for key in keys {
            let mut row = Vec::with_capacity(1 + aggs.len());
            row.push(key);
            for spec in aggs {
                row.push(accs.next().expect("aggregate state").finish(spec)?);
            }
            out.push(row);
        }
        Ok(out)
    }

    /// Fold the workers' groups together in scan order (the order the
    /// sequential pass would create groups and meet merge errors in).
    fn merge_parts(parts: Vec<IntGroups>, aggs: &[AggSpec]) -> Result<IntGroups> {
        let mut m = IntGroups::new();
        let na = aggs.len();
        for part in parts {
            let offset = m.rows;
            let mut accs = part.accs.into_iter();
            for g in 0..part.keys.len() {
                let k = if part.is_null[g] { None } else { Some(part.keys[g]) };
                let before = m.len();
                m.rows = offset + part.first[g];
                let gi = m.group(k, &[]);
                if gi == before {
                    m.accs.extend(accs.by_ref().take(na));
                } else {
                    for (ai, spec) in aggs.iter().enumerate() {
                        let other = accs.next().expect("aggregate state");
                        m.accs[gi * na + ai].merge(spec, other)?;
                    }
                }
            }
            m.rows = offset + part.rows;
        }
        Ok(m)
    }
}

/// Aggregates whose partial states combine into exactly the sequential
/// result (float sums depend on the order of addition, string_agg and
/// DISTINCT on seeing every input in one place).
fn mergeable(spec: &AggSpec) -> bool {
    if spec.distinct {
        return false;
    }
    match spec.func {
        AggFunc::Count | AggFunc::CountStar | AggFunc::Min | AggFunc::Max | AggFunc::BoolAnd | AggFunc::BoolOr => true,
        AggFunc::Sum => matches!(spec.ty, DataType::Int8 | DataType::Numeric(_)),
        AggFunc::Avg => matches!(spec.ty, DataType::Numeric(_)),
        AggFunc::StringAgg => false,
    }
}

/// Merge two sorted runs of (part, row) entries; on ties the entry of `a`
/// comes first, so merging adjacent runs keeps the sort stable.
fn merge_runs(a: Vec<(u32, u32)>, b: Vec<(u32, u32)>, less: &(impl Fn((u32, u32), (u32, u32)) -> bool + Sync)) -> Vec<(u32, u32)> {
    let mut out = Vec::with_capacity(a.len() + b.len());
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        if less(b[j], a[i]) {
            out.push(b[j]);
            j += 1;
        } else {
            out.push(a[i]);
            i += 1;
        }
    }
    out.extend_from_slice(&a[i..]);
    out.extend_from_slice(&b[j..]);
    out
}

/// Packed key of a single integer sort key (see `sort_perm`).
fn packed_key(v: &Value, k: (bool, bool)) -> Option<(u8, u64)> {
    match v {
        Value::Int(x) => {
            let c = (*x as u64) ^ (1 << 63);
            Some((1, if k.0 { c } else { !c }))
        }
        Value::Null => Some((if k.1 { 0 } else { 2 }, 0)),
        _ => None,
    }
}

fn cmp_flags(flags: &[(bool, bool)], a: &[Value], b: &[Value]) -> Ordering {
    for (i, &(asc, nf)) in flags.iter().enumerate() {
        let o = compare_sort(&a[i], &b[i], asc, nf);
        if o != Ordering::Equal {
            return o;
        }
    }
    Ordering::Equal
}

impl<'a> Executor<'a> {
    /// Run `f(executor, i)` for i in 0..n on n threads, each with its own
    /// executor sharing this one's snapshot. Results come back in order of
    /// `i`; the error of the lowest failing `i` wins.
    fn par_run<T, F>(&self, n: usize, f: F) -> Result<Vec<T>>
    where
        T: Send,
        F: for<'w> Fn(&mut Executor<'w>, usize) -> Result<T> + Sync,
    {
        let st = self.st;
        let snap: &Snapshot = &self.snap;
        let params = self.params;
        let (xid, cid) = (self.tx.xid, self.tx.cid);
        let results: Vec<Result<T>> = std::thread::scope(|s| {
            let handles: Vec<_> = (0..n)
                .map(|w| {
                    let f = &f;
                    let snap = snap.clone();
                    s.spawn(move || -> Result<T> {
                        let mut tx = Transaction::virtual_tx();
                        tx.xid = xid;
                        tx.cid = cid;
                        let mut ex = Executor::with_snapshot(st, &mut tx, params, Rc::new(snap));
                        f(&mut ex, w)
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap_or_else(|p| std::panic::resume_unwind(p))).collect()
        });
        results.into_iter().collect()
    }

    /// Run `per_row` over the rows of a parallel-safe source, its table split
    /// into consecutive slot ranges, one per worker. Returns the per-range
    /// states in scan order, or None when the table is too small to split.
    /// On error, returns the error of the first range that failed, which is
    /// the error a sequential scan would have hit first. `mask` lists the
    /// columns of joined rows the consumer reads (None: all).
    fn par_scan<T, I, F>(&mut self, src: &ParSrc, mask: Option<Vec<bool>>, init: I, per_row: F) -> Result<Option<Vec<T>>>
    where
        T: Send,
        I: Fn() -> T + Sync,
        F: for<'w> Fn(&mut Executor<'w>, &mut T, &[Value]) -> Result<()> + Sync,
    {
        let (lo, hi) = self.st.scan_bounds(src.oid)?;
        let workers = parallel_workers(hi - lo);
        if workers <= 1 {
            return Ok(None);
        }
        let mut mask = mask;
        let owned: Vec<Row>;
        let build = match &src.join {
            None => None,
            Some(j) => {
                if let Some(m) = &mut mask {
                    for (i, u) in cols_used(j.extra.into_iter().chain(src.post.iter().copied())).into_iter().enumerate() {
                        if u {
                            if m.len() <= i {
                                m.resize(i + 1, false);
                            }
                            m[i] = true;
                        }
                    }
                }
                let rows: Vec<&[Value]> = match self.borrow_rows(j.right, None)? {
                    Some(v) => v,
                    None => {
                        owned = self.exec(j.right, None)?;
                        owned.iter().map(|r| r.as_slice()).collect()
                    }
                };
                let cols = plain_cols(j.lkeys).zip(plain_cols(j.rkeys));
                let mut rkeyvals = Vec::new();
                let mut hashes: Vec<Option<u64>> = Vec::with_capacity(rows.len());
                let mut kbuf = Vec::new();
                for rr in rows.iter() {
                    if let Some((_, rc)) = &cols {
                        let null = rc.iter().any(|&i| rr[i].is_null());
                        hashes.push(if null { None } else { Some(hash_values(rc.iter().map(|&i| &rr[i]))) });
                        continue;
                    }
                    let e = Env { row: rr, parent: None };
                    let has_null = self.eval_keys(j.rkeys, &e, &mut kbuf)?;
                    hashes.push(if has_null { None } else { Some(hash_values(kbuf.iter())) });
                    rkeyvals.append(&mut kbuf);
                }
                let mut table = HashIndex::with_capacity(rows.len());
                for (i, h) in hashes.iter().enumerate().rev() {
                    if let Some(h) = h {
                        table.insert(*h, i);
                    }
                }
                Some(ParBuild { rows, table, rkeyvals, cols, nk: j.rkeys.len() })
            }
        };
        PARALLEL_SCANS.with(|c| c.set(c.get() + 1));
        let st = self.st;
        let per = (hi - lo).div_ceil(workers);
        let sh = Shared((src, &build, &mask));
        self.par_run(workers, |ex, w| {
            let (src, build, mask) = *sh.get();
            let mask = mask.as_ref();
            let (a, b) = (lo + w * per, (lo + (w + 1) * per).min(hi));
            let snap = ex.snap.clone();
            let mut state = init();
            let mut row: Row = Vec::new();
            let mut kbuf: Vec<Value> = Vec::new();
            'rows: for r in st.scan_slots(src.oid, &snap, a, b)? {
                let e = Env { row: r, parent: None };
                for p in &src.preds {
                    if !ex.eval_bool(p, &e)? {
                        continue 'rows;
                    }
                }
                let (Some(j), Some(bd)) = (&src.join, build) else {
                    per_row(ex, &mut state, r)?;
                    continue;
                };
                let h = match &bd.cols {
                    Some((lc, _)) => {
                        if lc.iter().any(|&i| r[i].is_null()) { None } else { Some(hash_values(lc.iter().map(|&i| &r[i]))) }
                    }
                    None => {
                        if ex.eval_keys(j.lkeys, &e, &mut kbuf)? { None } else { Some(hash_values(kbuf.iter())) }
                    }
                };
                let mut matched = false;
                if let Some(h) = h {
                    for ri in bd.table.chain(h) {
                        let rr = bd.rows[ri];
                        let eq = match &bd.cols {
                            Some((lc, rc)) => keys_eq(lc.iter().map(|&i| &r[i]), rc.iter().map(|&i| &rr[i])),
                            None => keys_eq(kbuf.iter(), bd.rkeyvals[ri * bd.nk..(ri + 1) * bd.nk].iter()),
                        };
                        if !eq {
                            continue;
                        }
                        row.clear();
                        extend_masked(&mut row, r, mask, 0);
                        extend_masked(&mut row, rr, mask, j.lwidth);
                        let je = Env { row: &row, parent: None };
                        if let Some(c) = j.extra {
                            if !ex.eval_bool(c, &je)? {
                                continue;
                            }
                        }
                        matched = true;
                        let mut pass = true;
                        for p in &src.post {
                            if !ex.eval_bool(p, &je)? {
                                pass = false;
                                break;
                            }
                        }
                        if pass {
                            per_row(ex, &mut state, &row)?;
                        }
                    }
                }
                if !matched && j.left_join {
                    row.clear();
                    extend_masked(&mut row, r, mask, 0);
                    row.extend(std::iter::repeat_n(Value::Null, j.rwidth));
                    let je = Env { row: &row, parent: None };
                    for p in &src.post {
                        if !ex.eval_bool(p, &je)? {
                            continue 'rows;
                        }
                    }
                    per_row(ex, &mut state, &row)?;
                }
            }
            Ok(state)
        })
        .map(Some)
    }

    /// Rows of `plan` computed by parallel workers, one batch per worker in
    /// scan order (their concatenation is the sequential result). None if
    /// the plan shape is not supported, or (unless `bare_ok`) if the plan is
    /// a bare table scan that is not worth threads.
    fn par_row_parts(&mut self, plan: &Plan, bare_ok: bool) -> Result<Option<Vec<Vec<Row>>>> {
        {
            let mut xs = Vec::new();
            let src = match plan {
                Plan::Project { input, exprs } => {
                    xs.extend(exprs.iter());
                    &**input
                }
                p => p,
            };
            if let Some(oid) = par_chain(src, &mut xs) {
                self.prebuild_in_sets(oid, &xs);
            }
        }
        let (src, exprs): (&Plan, Option<&Vec<BExpr>>) = match plan {
            Plan::Project { input, exprs } if exprs.iter().all(par_safe) => (input, Some(exprs)),
            Plan::Project { .. } => return Ok(None),
            p => (p, None),
        };
        let Some(ps) = par_source(src) else { return Ok(None) };
        if !bare_ok && ps.preds.is_empty() && ps.join.is_none() && exprs.is_none() {
            return Ok(None); // a bare scan is a plain copy; not worth threads
        }
        let mask = exprs.map(|x| cols_used(x.iter()));
        // without a filter every visible row comes out: size the parts for it
        let cap = if ps.preds.is_empty() && ps.join.is_none() {
            let (lo, hi) = self.st.scan_bounds(ps.oid)?;
            (hi - lo) / parallel_workers(hi - lo).max(1) + 1
        } else {
            0
        };
        let exprs = Shared(exprs);
        self.par_scan(&ps, mask, || Vec::with_capacity(cap), |ex, out: &mut Vec<Row>, r| {
            match *exprs.get() {
                None => out.push(r.to_vec()),
                Some(xs) => {
                    let e = Env { row: r, parent: None };
                    let mut nr = Vec::with_capacity(xs.len());
                    for x in xs {
                        nr.push(match operand(x, &e) {
                            Some(v) => v.clone(),
                            None => ex.eval(x, &e)?,
                        });
                    }
                    out.push(nr);
                }
            }
            Ok(())
        })
    }

    /// ORDER BY ... LIMIT split among parallel workers: each worker keeps the
    /// first `k` rows of its slot range in (stable) sort order without
    /// copying rows that cannot make it, then the per-range survivors are
    /// concatenated in scan order and stably sorted again. The global first
    /// `k` rows of a stable sort are among the per-range first `k`, and ties
    /// keep scan order, so the result equals the sequential `top_n`. None if
    /// the plan is not safe for workers or the table is small.
    fn par_top_n(&mut self, input: &Plan, keys: &[SortKey], k: usize, off: usize) -> Result<Option<Vec<Row>>> {
        {
            let mut xs: Vec<&BExpr> = keys.iter().map(|k| &k.expr).collect();
            let src = match input {
                Plan::Project { input, exprs } => {
                    xs.extend(exprs.iter());
                    &**input
                }
                p => p,
            };
            if let Some(oid) = par_chain(src, &mut xs) {
                self.prebuild_in_sets(oid, &xs);
            }
        }
        let (src, exprs): (&Plan, Option<&Vec<BExpr>>) = match input {
            Plan::Project { input, exprs } if exprs.iter().all(par_safe) => (input, Some(exprs)),
            Plan::Project { .. } => return Ok(None),
            p => (p, None),
        };
        let Some(ps) = par_source(src) else { return Ok(None) };
        let mask = exprs.map(|x| cols_used(x.iter()));
        // When the projection only copies columns / constants (it cannot
        // fail) and every key is one of its outputs, keys come straight from
        // the scanned row and the projected row is built only for survivors.
        let direct: Option<Vec<&BExpr>> = match exprs {
            Some(xs) if xs.iter().all(|x| matches!(x, BExpr::Col { depth: 0, .. } | BExpr::Const(_))) => keys
                .iter()
                .map(|key| match &key.expr {
                    BExpr::Col { depth: 0, idx } => xs.get(*idx),
                    c @ BExpr::Const(_) => Some(c),
                    _ => None,
                })
                .collect(),
            _ => None,
        };
        struct Part {
            buf: Vec<(Vec<Value>, Row)>,
            bound: Option<Vec<Value>>,
            kv: Vec<Value>,
            proj: Row,
        }
        let nk = keys.len();
        let ctx = Shared((exprs, direct, keys));
        let parts = self.par_scan(
            &ps,
            mask,
            || Part { buf: Vec::new(), bound: None, kv: Vec::with_capacity(nk), proj: Vec::new() },
            |ex, p: &mut Part, r| {
                let (exprs, direct, keys) = ctx.get();
                let keys: &[SortKey] = keys;
                p.kv.clear();
                let e = Env { row: r, parent: None };
                let row: &[Value] = match (exprs, direct) {
                    (Some(_), Some(dk)) => {
                        for x in dk {
                            p.kv.push(operand(x, &e).cloned().unwrap_or(Value::Null));
                        }
                        r
                    }
                    (Some(xs), None) => {
                        p.proj.clear();
                        for x in xs.iter() {
                            let v = match operand(x, &e) {
                                Some(v) => v.clone(),
                                None => ex.eval(x, &e)?,
                            };
                            p.proj.push(v);
                        }
                        ex.push_sort_keys(keys, &p.proj, None, &mut p.kv)?;
                        &p.proj
                    }
                    (None, _) => {
                        ex.push_sort_keys(keys, r, None, &mut p.kv)?;
                        r
                    }
                };
                if let Some(b) = &p.bound {
                    if cmp_keys(keys, &p.kv, b) != Ordering::Less {
                        return Ok(());
                    }
                }
                let out = match (exprs, direct) {
                    (Some(xs), Some(_)) => xs.iter().map(|x| operand(x, &e).cloned().unwrap_or(Value::Null)).collect(),
                    _ => row.to_vec(),
                };
                p.buf.push((p.kv.clone(), out));
                if p.buf.len() >= k.saturating_mul(2).max(64) {
                    p.buf.sort_by(|(a, _), (b, _)| cmp_keys(keys, a, b));
                    p.buf.truncate(k);
                    p.bound = p.buf.last().map(|(kv, _)| kv.clone());
                }
                Ok(())
            },
        )?;
        let Some(parts) = parts else { return Ok(None) };
        let mut all: Vec<(Vec<Value>, Row)> = Vec::new();
        for mut p in parts {
            p.buf.sort_by(|(a, _), (b, _)| cmp_keys(keys, a, b));
            p.buf.truncate(k);
            all.append(&mut p.buf);
        }
        all.sort_by(|(a, _), (b, _)| cmp_keys(keys, a, b));
        all.truncate(k);
        Ok(Some(all.into_iter().skip(off).map(|(_, r)| r).collect()))
    }

    /// The target rows of an UPDATE, computed by parallel workers: for each
    /// row of the modify scan `plan` (a table scan with tids, optionally
    /// under one filter) in scan order, its tid and its new values (`assigns`
    /// evaluated on the old row, then coerced to `tys`). None if the plan or
    /// an expression is not safe for workers or the table is small. Errors
    /// are those a sequential pass would hit first.
    pub fn par_update_rows(
        &mut self,
        plan: &Plan,
        ncols: usize,
        assigns: &[(usize, BExpr)],
        tys: &[DataType],
    ) -> Result<Option<Vec<(u64, Row)>>> {
        let (oid, pred) = match plan {
            Plan::SeqScan { oid, with_tid: true, .. } => (*oid, None),
            Plan::Filter { input, pred } => match &**input {
                Plan::SeqScan { oid, with_tid: true, .. } => (*oid, Some(pred)),
                _ => return Ok(None),
            },
            _ => return Ok(None),
        };
        let xs: Vec<&BExpr> = pred.into_iter().chain(assigns.iter().map(|(_, e)| e)).collect();
        self.prebuild_in_sets(oid, &xs);
        // the tid column (ncols) is not stored in the tuple
        let reads_tid = |e: &BExpr| cols_used(std::iter::once(e)).iter().skip(ncols).any(|&u| u);
        if pred.is_some_and(|p| !par_safe(p) || reads_tid(p)) || assigns.iter().any(|(_, e)| !par_safe(e) || reads_tid(e)) {
            return Ok(None);
        }
        let (lo, hi) = self.st.scan_bounds(oid)?;
        let workers = parallel_workers(hi - lo);
        if workers <= 1 {
            return Ok(None);
        }
        PARALLEL_SCANS.with(|c| c.set(c.get() + 1));
        let st = self.st;
        let per = (hi - lo).div_ceil(workers);
        let sh = Shared((pred, assigns));
        let parts = self.par_run(workers, |ex, w| {
            let (pred, assigns) = *sh.get();
            let (a, b) = (lo + w * per, (lo + (w + 1) * per).min(hi));
            let snap = ex.snap.clone();
            let mut out = Vec::new();
            for (tid, r) in st.scan_slots_tid(oid, &snap, a, b)? {
                let e = Env { row: r, parent: None };
                if let Some(p) = pred {
                    if !ex.eval_bool(p, &e)? {
                        continue;
                    }
                }
                let mut newv: Row = r[..ncols].to_vec();
                for (k, (i, x)) in assigns.iter().enumerate() {
                    newv[*i] = ex.eval(x, &e)?.assign(tys[k])?;
                }
                out.push((tid, newv));
            }
            Ok(out)
        })?;
        let mut rows = Vec::with_capacity(parts.iter().map(|p| p.len()).sum());
        for p in parts {
            rows.extend(p);
        }
        Ok(Some(rows))
    }

    /// Rows of `plan` computed by parallel workers, in the same order as a
    /// sequential run. None if the plan shape is not supported.
    fn par_rows(&mut self, plan: &Plan) -> Result<Option<Vec<Row>>> {
        Ok(self.par_row_parts(plan, false)?.map(|parts| {
            let mut out = Vec::with_capacity(parts.iter().map(|p| p.len()).sum());
            for p in parts {
                out.extend(p);
            }
            out
        }))
    }

    /// DISTINCT over batches of rows: duplicates are found by several
    /// threads, each owning a range of hash values, and the first row of each
    /// group (in batch order) is kept, as a sequential pass would.
    fn par_distinct(&self, parts: Vec<Vec<Row>>, key_cols: &[usize]) -> Result<Vec<Row>> {
        let w = parts.len();
        let hashes: Vec<Vec<u64>> =
            self.par_run(w, |_, p| Ok(parts[p].iter().map(|r| hash_values(key_cols.iter().map(|&i| &r[i]))).collect()))?;
        let kept: Vec<Vec<(u32, u32)>> = self.par_run(w, |_, q| {
            let mut index = HashIndex::default();
            let mut kept: Vec<(u32, u32)> = Vec::new();
            for (p, hs) in hashes.iter().enumerate() {
                for (i, &h) in hs.iter().enumerate() {
                    if hash_part(h, w) != q {
                        continue;
                    }
                    let r = &parts[p][i];
                    let dup = index.chain(h).any(|k| {
                        let (kp, ki) = kept[k];
                        keys_eq(key_cols.iter().map(|&c| &parts[kp as usize][ki as usize][c]), key_cols.iter().map(|&c| &r[c]))
                    });
                    if !dup {
                        index.insert(h, kept.len());
                        kept.push((p as u32, i as u32));
                    }
                }
            }
            Ok(kept)
        })?;
        let mut flags: Vec<Vec<bool>> = parts.iter().map(|p| vec![false; p.len()]).collect();
        let mut n = 0;
        for &(p, i) in kept.iter().flatten() {
            flags[p as usize][i as usize] = true;
            n += 1;
        }
        let mut out = Vec::with_capacity(n);
        for (rows, fl) in parts.into_iter().zip(flags) {
            out.extend(rows.into_iter().zip(fl).filter(|(_, k)| *k).map(|(r, _)| r));
        }
        Ok(out)
    }

    /// Stable sort of batches of rows: each batch is sorted by its own
    /// thread, then the sorted runs are merged pairwise (earlier batch first
    /// on ties), which gives the order of a stable sort of the concatenation.
    fn par_sort(&self, mut parts: Vec<Vec<Row>>, keys: &[SortKey]) -> Result<Vec<Row>> {
        let flags: Vec<(bool, bool)> = keys.iter().map(|k| (k.asc, k.nulls_first)).collect();
        let sk = Shared(keys);
        // A single integer key is packed by the workers and radix-sorted once
        // over all parts; other keys are sorted per part and merged.
        enum Run {
            Int(Vec<(u64, u32)>, Vec<u32>),
            Gen(Vec<Value>, Vec<u32>),
        }
        let runs: Vec<Run> = self.par_run(parts.len(), |ex, p| {
            let keys = *sk.get();
            let part = &parts[p];
            if let [k] = keys {
                let mut packed = Vec::with_capacity(part.len());
                let mut nulls = Vec::new();
                let mut kb = Vec::with_capacity(1);
                let mut all_int = true;
                for (i, r) in part.iter().enumerate() {
                    kb.clear();
                    ex.push_sort_keys(keys, r, None, &mut kb)?;
                    match kb[0] {
                        Value::Int(x) => packed.push((pack_int(x, k.asc), i as u32)),
                        Value::Null => nulls.push(i as u32),
                        _ => {
                            all_int = false;
                            break;
                        }
                    }
                }
                if all_int {
                    return Ok(Run::Int(packed, nulls));
                }
            }
            let mut kv = Vec::with_capacity(part.len() * keys.len());
            for r in part {
                ex.push_sort_keys(keys, r, None, &mut kv)?;
            }
            let perm = sort_perm(keys, &kv, part.len());
            Ok(Run::Gen(kv, perm))
        })?;
        if let [k] = keys {
            if runs.iter().all(|r| matches!(r, Run::Int(..))) {
                // parts are in scan order, so global row numbers keep stability
                let total: usize = parts.iter().map(|p| p.len()).sum();
                let mut packed: Vec<(u64, u32)> = Vec::with_capacity(total);
                let mut nulls: Vec<u32> = Vec::new();
                let mut base = Vec::with_capacity(parts.len());
                let mut n = 0u32;
                for (run, part) in runs.iter().zip(&parts) {
                    if let Run::Int(pk, nl) = run {
                        packed.extend(pk.iter().map(|&(c, i)| (c, n + i)));
                        nulls.extend(nl.iter().map(|&i| n + i));
                    }
                    base.push(n);
                    n += part.len() as u32;
                }
                drop(runs);
                radix_sort(&mut packed);
                let sorted = packed.into_iter().map(|(_, g)| g);
                let order: Vec<u32> = if k.nulls_first { nulls.into_iter().chain(sorted).collect() } else { sorted.chain(nulls).collect() };
                return Ok(order
                    .into_iter()
                    .map(|g| {
                        let p = base.partition_point(|&b| b <= g) - 1;
                        std::mem::take(&mut parts[p][(g - base[p]) as usize])
                    })
                    .collect());
            }
        }
        let runs: Vec<(Vec<Value>, Vec<u32>)> = runs
            .into_iter()
            .zip(&parts)
            .map(|(run, part)| match run {
                Run::Gen(kv, perm) => (kv, perm),
                Run::Int(pk, nl) => {
                    // mixed key types across parts: back to values
                    let mut kv = vec![Value::Null; part.len()];
                    for (c, i) in pk {
                        kv[i as usize] = Value::Int(unpack_int(c, keys[0].asc));
                    }
                    drop(nl);
                    let perm = sort_perm(keys, &kv, part.len());
                    (kv, perm)
                }
            })
            .collect();
        let nk = flags.len();
        // single integer key everywhere: compare packed keys
        let packed: Option<Vec<Vec<(u8, u64)>>> = if nk == 1 {
            runs.iter().map(|(kv, _)| kv.iter().map(|v| packed_key(v, flags[0])).collect::<Option<Vec<_>>>()).collect()
        } else {
            None
        };
        let less = |a: (u32, u32), b: (u32, u32)| -> bool {
            match &packed {
                Some(pk) => pk[a.0 as usize][a.1 as usize] < pk[b.0 as usize][b.1 as usize],
                None => {
                    let (ka, kb) = (&runs[a.0 as usize].0, &runs[b.0 as usize].0);
                    let (x, y) = (a.1 as usize * nk, b.1 as usize * nk);
                    cmp_flags(&flags, &ka[x..x + nk], &kb[y..y + nk]) == Ordering::Less
                }
            }
        };
        let mut level: Vec<Vec<(u32, u32)>> =
            runs.iter().enumerate().map(|(p, (_, perm))| perm.iter().map(|&i| (p as u32, i)).collect()).collect();
        while level.len() > 1 {
            let less = &less;
            level = std::thread::scope(|s| {
                let mut handles = Vec::new();
                let mut it = level.into_iter();
                while let Some(a) = it.next() {
                    match it.next() {
                        Some(b) => handles.push(s.spawn(move || merge_runs(a, b, less))),
                        None => handles.push(s.spawn(move || a)),
                    }
                }
                handles.into_iter().map(|h| h.join().unwrap_or_else(|p| std::panic::resume_unwind(p))).collect()
            });
        }
        let order = level.pop().unwrap_or_default();
        Ok(order.into_iter().map(|(p, i)| std::mem::take(&mut parts[p as usize][i as usize])).collect())
    }

    /// Partial aggregation in workers, then a merge in scan order. The groups
    /// come out in order of first appearance and `lookups` gets an equivalent
    /// sequence for the hash-order emulation, so the result equals
    /// `aggregate`'s. None if the plan shape or an aggregate is not supported.
    fn par_aggregate(&mut self, input: &Plan, groups: &[BExpr], aggs: &[AggSpec], lookups: &mut Vec<usize>) -> Result<Option<Vec<Row>>> {
        {
            let mut xs: Vec<&BExpr> = groups.iter().chain(aggs.iter().flat_map(|a| a.args.iter().chain(a.filter.iter()))).collect();
            if let Some(oid) = par_chain(input, &mut xs) {
                self.prebuild_in_sets(oid, &xs);
            }
        }
        if !groups.iter().all(par_safe)
            || !aggs.iter().all(|a| mergeable(a) && a.args.iter().chain(a.filter.iter()).all(par_safe))
        {
            return Ok(None);
        }
        let Some(src) = par_source(input) else { return Ok(None) };
        let mask = src.join.as_ref().map(|_| cols_used(groups.iter().chain(aggs.iter().flat_map(|a| a.args.iter().chain(a.filter.iter())))));
        if let [group] = groups {
            if int_key_shape(group) {
                let sh = Shared((group, aggs));
                match self.par_scan(&src, mask.clone(), IntGroups::new, |ex, p: &mut IntGroups, r| {
                    let (group, aggs) = *sh.get();
                    let e = Env { row: r, parent: None };
                    if p.add_row(ex, group, aggs, &e)? { Ok(()) } else { Err(int_groups_bail()) }
                }) {
                    Ok(None) => return Ok(None),
                    Ok(Some(parts)) => return IntGroups::merge_parts(parts, aggs)?.finish(aggs, lookups).map(Some),
                    Err(e) if is_int_groups_bail(&e) => {}
                    Err(e) => return Err(e),
                }
            }
        }
        let gcols = plain_cols(groups);
        let sh = Shared((groups, aggs, &gcols));
        let init = || PartAgg {
            states: if groups.is_empty() { vec![(vec![], aggs.iter().map(AggAcc::new).collect())] } else { Vec::new() },
            hashes: if groups.is_empty() { vec![0] } else { Vec::new() },
            index: HashIndex::default(),
            first: if groups.is_empty() { vec![0] } else { Vec::new() },
            rows: 0,
            gbuf: Vec::new(),
            args: Vec::new(),
        };
        let init = Shared(init);
        let parts = self.par_scan(&src, mask, || (init.get())(), |ex, p: &mut PartAgg, r| {
            let (groups, aggs, gcols) = *sh.get();
            let e = Env { row: r, parent: None };
            let gi = if groups.is_empty() {
                0
            } else {
                let h = if let Some(gc) = gcols {
                    let h = hash_values(gc.iter().map(|&i| &r[i]));
                    if let Some(i) = p.index.chain(h).find(|&i| keys_eq(p.states[i].0.iter(), gc.iter().map(|&i| &r[i]))) {
                        Err(i)
                    } else {
                        p.gbuf.clear();
                        p.gbuf.extend(gc.iter().map(|&i| r[i].clone()));
                        Ok(h)
                    }
                } else {
                    ex.eval_keys(groups, &e, &mut p.gbuf)?;
                    let h = hash_values(p.gbuf.iter());
                    match p.index.chain(h).find(|&i| keys_eq(p.states[i].0.iter(), p.gbuf.iter())) {
                        Some(i) => Err(i),
                        None => Ok(h),
                    }
                };
                match h {
                    Err(i) => i,
                    Ok(h) => {
                        p.states.push((p.gbuf.clone(), aggs.iter().map(AggAcc::new).collect()));
                        p.hashes.push(h);
                        p.first.push(p.rows);
                        p.index.insert(h, p.states.len() - 1);
                        p.states.len() - 1
                    }
                }
            };
            p.rows += 1;
            for (ai, spec) in aggs.iter().enumerate() {
                if let Some(f) = &spec.filter {
                    if ex.eval(f, &e)? != Value::Bool(true) {
                        continue;
                    }
                }
                if let [a] = spec.args.as_slice() {
                    if let Some(v) = operand(a, &e) {
                        p.states[gi].1[ai].add(spec, std::slice::from_ref(v))?;
                        continue;
                    }
                }
                p.args.clear();
                for a in &spec.args {
                    let v = ex.eval(a, &e)?;
                    p.args.push(v);
                }
                let args = std::mem::take(&mut p.args);
                let res = p.states[gi].1[ai].add(spec, &args);
                p.args = args;
                res?;
            }
            Ok(())
        })?;
        let Some(parts) = parts else { return Ok(None) };
        let nstates: usize = parts.iter().map(|p| p.states.len()).sum();
        if !groups.is_empty() && parts.len() > 1 && nstates >= parallel_merge_min() {
            return self.par_merge_groups(parts, aggs, lookups).map(Some);
        }
        // merge in scan order
        let mut states: Vec<(Row, Vec<AggWithState>)> = Vec::new();
        let mut index = HashIndex::default();
        let (mut offset, mut last_new) = (0usize, None::<usize>);
        for part in parts {
            for (((key, accs), first), h) in part.states.into_iter().zip(part.first).zip(part.hashes) {
                let found = if groups.is_empty() { states.first().map(|_| 0) } else { index.chain(h).find(|&i| keys_eq(states[i].0.iter(), key.iter())) };
                match found {
                    Some(gi) => {
                        for ((acc, other), spec) in states[gi].1.iter_mut().zip(accs).zip(aggs) {
                            acc.merge(spec, other)?;
                        }
                    }
                    None => {
                        states.push((key, accs));
                        index.insert(h, states.len() - 1);
                        lookups.push(states.len() - 1);
                        last_new = Some(offset + first);
                    }
                }
            }
            offset += part.rows;
        }
        // the hash-order emulation can grow its table on any lookup after
        // the last new group; one repeated lookup stands for all of them
        if let Some(l) = last_new {
            if offset > l + 1 && !groups.is_empty() {
                lookups.push(lookups[0]);
            }
        }
        let mut out = Vec::with_capacity(states.len());
        for (mut g, accs) in states {
            for (acc, spec) in accs.into_iter().zip(aggs) {
                g.push(acc.finish(spec)?);
            }
            out.push(g);
        }
        Ok(Some(out))
    }

    /// Merge the workers' partial groups with one thread per range of hash
    /// values, then order the groups by the row where each first appeared
    /// (the order of the sequential merge). Errors are reported as the
    /// sequential merge would meet them: merge errors in scan order first,
    /// then errors of the final values in group order.
    fn par_merge_groups(&self, parts: Vec<PartAgg>, aggs: &[AggSpec], lookups: &mut Vec<usize>) -> Result<Vec<Row>> {
        let w = parts.len();
        let mut offsets = Vec::with_capacity(w);
        let mut total = 0usize;
        for p in &parts {
            offsets.push(total);
            total += p.rows;
        }
        // Each thread merges the groups of one range of hash values, reading
        // the workers' states in place: memory is only allocated and freed
        // by the thread that owns it (freeing another thread's allocations
        // from several threads at once contends on the allocator's locks).
        let sa = Shared(aggs);
        type Merged = std::result::Result<Vec<(usize, Row)>, ((u8, usize), PgError)>;
        let merged: Vec<Merged> = std::thread::scope(|s| {
            let handles: Vec<_> = (0..w)
                .map(|q| {
                    let (sa, parts, offsets) = (&sa, &parts, &offsets);
                    s.spawn(move || -> Merged {
                        let aggs = *sa.get();
                        let mut states: Vec<(usize, Row, Vec<AggWithState>)> = Vec::new();
                        let mut index = HashIndex::default();
                        for (part, off) in parts.iter().zip(offsets) {
                            for (i, &h) in part.hashes.iter().enumerate() {
                                if hash_part(h, w) != q {
                                    continue;
                                }
                                let (key, accs) = &part.states[i];
                                let first = off + part.first[i];
                                let found = index.chain(h).find(|&g| keys_eq(states[g].1.iter(), key.iter()));
                                match found {
                                    Some(g) => {
                                        for ((acc, other), spec) in states[g].2.iter_mut().zip(accs).zip(aggs) {
                                            acc.merge(spec, other.clone()).map_err(|e| ((0, first), e))?;
                                        }
                                    }
                                    None => {
                                        states.push((first, key.clone(), accs.clone()));
                                        index.insert(h, states.len() - 1);
                                    }
                                }
                            }
                        }
                        let mut out = Vec::with_capacity(states.len());
                        for (first, mut g, accs) in states {
                            for (acc, spec) in accs.into_iter().zip(aggs) {
                                g.push(acc.finish(spec).map_err(|e| ((1, first), e))?);
                            }
                            out.push((first, g));
                        }
                        Ok(out)
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap_or_else(|p| std::panic::resume_unwind(p))).collect()
        });
        // free each worker's states on its own thread
        std::thread::scope(|s| {
            for p in parts {
                s.spawn(move || drop(p));
            }
        });
        let mut groups: Vec<(usize, Row)> = Vec::new();
        let mut err: Option<((u8, usize), PgError)> = None;
        for m in merged {
            match m {
                Ok(g) => groups.extend(g),
                Err((pos, e)) => {
                    if err.as_ref().is_none_or(|(p, _)| pos < *p) {
                        err = Some((pos, e));
                    }
                }
            }
        }
        if let Some((_, e)) = err {
            return Err(e);
        }
        groups.sort_unstable_by_key(|(first, _)| *first);
        lookups.extend(0..groups.len());
        if let Some((last, _)) = groups.last() {
            if total > last + 1 {
                lookups.push(0);
            }
        }
        Ok(groups.into_iter().map(|(_, r)| r).collect())
    }
}

/// Integer bounds `lo..=hi` on column `col` implied by the top-level AND
/// terms of `pred` that compare the column with an integer constant. The
/// predicate is still evaluated on every row, so the bounds only narrow.
fn int_bounds(pred: &BExpr, col: usize) -> (Option<i64>, Option<i64>) {
    fn const_int(e: &BExpr) -> Option<i64> {
        match e {
            BExpr::Const(Value::Int(i)) => Some(*i),
            BExpr::Cast { expr, ty: DataType::Int2 | DataType::Int4 | DataType::Int8 } => match &**expr {
                BExpr::Const(Value::Int(i)) => Some(*i),
                _ => None,
            },
            _ => None,
        }
    }
    fn walk(e: &BExpr, col: usize, lo: &mut Option<i64>, hi: &mut Option<i64>) {
        let BExpr::Binary { op, left, right, .. } = e else { return };
        if *op == BinaryOp::And {
            walk(left, col, lo, hi);
            walk(right, col, lo, hi);
            return;
        }
        let is_col = |e: &BExpr| matches!(e, BExpr::Col { depth: 0, idx } if *idx == col);
        let (op, v) = match (is_col(left), is_col(right)) {
            (true, false) => match const_int(right) {
                Some(v) => (*op, v),
                None => return,
            },
            (false, true) => match const_int(left) {
                Some(v) => (
                    match op {
                        BinaryOp::Lt => BinaryOp::Gt,
                        BinaryOp::LtEq => BinaryOp::GtEq,
                        BinaryOp::Gt => BinaryOp::Lt,
                        BinaryOp::GtEq => BinaryOp::LtEq,
                        o => *o,
                    },
                    v,
                ),
                None => return,
            },
            _ => return,
        };
        let raise = |b: &mut Option<i64>, v: i64| *b = Some(b.map_or(v, |x| x.max(v)));
        let lower = |b: &mut Option<i64>, v: i64| *b = Some(b.map_or(v, |x| x.min(v)));
        match op {
            BinaryOp::Eq => {
                raise(lo, v);
                lower(hi, v);
            }
            BinaryOp::GtEq => raise(lo, v),
            BinaryOp::LtEq => lower(hi, v),
            BinaryOp::Gt => match v.checked_add(1) {
                Some(v) => raise(lo, v),
                None => {
                    raise(lo, i64::MAX);
                    lower(hi, i64::MIN);
                }
            },
            BinaryOp::Lt => match v.checked_sub(1) {
                Some(v) => lower(hi, v),
                None => {
                    raise(lo, i64::MAX);
                    lower(hi, i64::MIN);
                }
            },
            _ => {}
        }
    }
    let (mut lo, mut hi) = (None, None);
    walk(pred, col, &mut lo, &mut hi);
    (lo, hi)
}
