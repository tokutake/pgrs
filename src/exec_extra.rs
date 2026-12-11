//! Execution of set-returning functions, LATERAL joins and window functions.

use std::cmp::Ordering;

use crate::ast::{FrameBound, JoinKind};
use crate::error::{PgError, Result};
use crate::executor::{compare_sort, AggAcc, AggWithState, Env, Executor};
use crate::plan::*;
use crate::types::Value;

impl<'a> Executor<'a> {
    pub(crate) fn function_scan(&mut self, name: &str, args: &[BExpr], env: Option<&Env>) -> Result<Vec<Row>> {
        let kenv = Env { row: &[], parent: env };
        let mut a = Vec::with_capacity(args.len());
        for e in args {
            a.push(self.eval(e, &kenv)?);
        }
        crate::funcs::set_returning(name, &a)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn lateral_join(
        &mut self,
        left: &Plan,
        right: &Plan,
        kind: JoinKind,
        cond: Option<&BExpr>,
        lwidth: usize,
        rwidth: usize,
        env: Option<&Env>,
    ) -> Result<Vec<Row>> {
        let lrows = self.exec(left, env)?;
        let mut out = Vec::new();
        for l in lrows {
            let rows = {
                let renv = Env { row: &l, parent: env };
                self.exec(right, Some(&renv))?
            };
            let mut matched = false;
            for r in rows {
                let mut row = Vec::with_capacity(lwidth + rwidth);
                row.extend(l.iter().cloned());
                row.extend(r);
                if let Some(c) = cond {
                    let e = Env { row: &row, parent: env };
                    if self.eval(c, &e)?.as_bool()? != Some(true) {
                        continue;
                    }
                }
                matched = true;
                out.push(row);
            }
            if !matched && kind == JoinKind::Left {
                let mut row = l.clone();
                row.extend(std::iter::repeat_n(Value::Null, rwidth));
                out.push(row);
            }
        }
        Ok(out)
    }

    pub(crate) fn window(&mut self, input: &Plan, calls: &[WinCall], env: Option<&Env>) -> Result<Vec<Row>> {
        let mut rows = self.exec(input, env)?;
        for call in calls {
            rows = self.window_call(rows, call, env)?;
        }
        Ok(rows)
    }

    fn window_call(&mut self, rows: Vec<Row>, call: &WinCall, env: Option<&Env>) -> Result<Vec<Row>> {
        let n = rows.len();
        // per-row partition keys, order keys and argument values
        let mut pk: Vec<Vec<Value>> = Vec::with_capacity(n);
        let mut ok: Vec<Vec<Value>> = Vec::with_capacity(n);
        let mut av: Vec<Vec<Value>> = Vec::with_capacity(n);
        let mut filt: Vec<bool> = Vec::with_capacity(n);
        for r in &rows {
            let e = Env { row: r, parent: env };
            let mut p = Vec::new();
            for x in &call.partition {
                p.push(self.eval(x, &e)?);
            }
            let mut o = Vec::new();
            for k in &call.order {
                o.push(self.eval(&k.expr, &e)?);
            }
            let mut a = Vec::new();
            let argexprs: &[BExpr] = match &call.agg {
                Some(s) => &s.args,
                None => &call.args,
            };
            for x in argexprs {
                a.push(self.eval(x, &e)?);
            }
            let keep = match call.agg.as_ref().and_then(|s| s.filter.as_ref()) {
                Some(f) => self.eval(f, &e)?.as_bool()? == Some(true),
                None => true,
            };
            pk.push(p);
            ok.push(o);
            av.push(a);
            filt.push(keep);
        }
        let mut idx: Vec<usize> = (0..n).collect();
        if !call.partition.is_empty() || !call.order.is_empty() {
            idx.sort_by(|&a, &b| {
                for (x, y) in pk[a].iter().zip(&pk[b]) {
                    let c = x.sort_cmp(y);
                    if c != Ordering::Equal {
                        return c;
                    }
                }
                for (i, k) in call.order.iter().enumerate() {
                    let c = compare_sort(&ok[a][i], &ok[b][i], k.asc, k.nulls_first);
                    if c != Ordering::Equal {
                        return c;
                    }
                }
                Ordering::Equal
            });
        }
        let mut results: Vec<Value> = vec![Value::Null; n];
        let same_part = |a: usize, b: usize| pk[a].iter().zip(&pk[b]).all(|(x, y)| x.sort_cmp(y) == Ordering::Equal);
        let same_peer = |a: usize, b: usize| ok[a].iter().zip(&ok[b]).all(|(x, y)| x.sort_cmp(y) == Ordering::Equal);
        let mut start = 0;
        while start < n {
            let mut end = start + 1;
            while end < n && same_part(idx[start], idx[end]) {
                end += 1;
            }
            let part = &idx[start..end];
            let m = part.len();
            // peer groups
            let mut peer_start = vec![0usize; m];
            let mut peer_end = vec![m; m];
            let mut dense = vec![0i64; m];
            let mut ps = 0;
            let mut d = 1;
            for i in 0..m {
                if i > 0 && !same_peer(part[i - 1], part[i]) {
                    for j in ps..i {
                        peer_end[j] = i;
                    }
                    ps = i;
                    d += 1;
                }
                peer_start[i] = ps;
                dense[i] = d;
            }
            let frame = self.frame_bounds(call, m, &peer_start, &peer_end)?;
            let mut inc: Option<(AggWithState, usize)> = None;
            for p in 0..m {
                let row = part[p];
                let v = match call.kind {
                    WinKind::RowNumber => Value::Int(p as i64 + 1),
                    WinKind::Rank => Value::Int(peer_start[p] as i64 + 1),
                    WinKind::DenseRank => Value::Int(dense[p]),
                    WinKind::PercentRank => Value::Float(if m <= 1 { 0.0 } else { peer_start[p] as f64 / (m - 1) as f64 }),
                    WinKind::CumeDist => Value::Float(peer_end[p] as f64 / m as f64),
                    WinKind::Ntile => {
                        let nb = av[row][0].as_i64().unwrap_or(0);
                        if av[row][0].is_null() {
                            Value::Null
                        } else if nb <= 0 {
                            return Err(PgError::new("22014", "argument of ntile must be greater than zero"));
                        } else {
                            let (m, nb, p) = (m as i64, nb, p as i64);
                            let base = m / nb;
                            let extra = m % nb;
                            // first `extra` buckets have base+1 rows
                            let big = extra * (base + 1);
                            Value::Int(if p < big { p / (base + 1) + 1 } else { (p - big) / base.max(1) + extra + 1 })
                        }
                    }
                    WinKind::Lag | WinKind::Lead => {
                        let off = match av[row].get(1) {
                            Some(v) if v.is_null() => None,
                            Some(v) => v.as_i64(),
                            None => Some(1),
                        };
                        let target = off.and_then(|o| {
                            let t = if call.kind == WinKind::Lag { p as i64 - o } else { p as i64 + o };
                            if t >= 0 && (t as usize) < m { Some(t as usize) } else { None }
                        });
                        match target {
                            Some(t) => av[part[t]][0].clone(),
                            None => av[row].get(2).cloned().unwrap_or(Value::Null),
                        }
                    }
                    WinKind::FirstValue | WinKind::LastValue | WinKind::NthValue => {
                        let (fs, fe) = frame[p];
                        if fs >= fe {
                            Value::Null
                        } else {
                            let t = match call.kind {
                                WinKind::FirstValue => fs,
                                WinKind::LastValue => fe - 1,
                                _ => {
                                    let k = av[row][1].as_i64().unwrap_or(0);
                                    if k <= 0 {
                                        return Err(PgError::new("22016", "argument of nth_value must be greater than zero"));
                                    }
                                    let t = fs + k as usize - 1;
                                    if t >= fe {
                                        results[row] = Value::Null;
                                        continue;
                                    }
                                    t
                                }
                            };
                            av[part[t]][0].clone()
                        }
                    }
                    WinKind::Agg => {
                        let spec = call.agg.as_ref().unwrap();
                        let (fs, fe) = frame[p];
                        let feed = |st: &mut AggWithState, i: usize| -> Result<()> {
                            if filt[part[i]] {
                                st.add(spec, &av[part[i]])
                            } else {
                                Ok(())
                            }
                        };
                        if fs == 0 && !matches!(spec.func, crate::plan::AggFunc::Min | crate::plan::AggFunc::Max) || fs == 0 {
                            // growing frame: keep accumulating
                            let (st, done) = inc.get_or_insert_with(|| (AggAcc::new(spec), 0));
                            while *done < fe {
                                feed(st, *done)?;
                                *done += 1;
                            }
                            st.clone().finish(spec)?
                        } else {
                            let mut st = AggAcc::new(spec);
                            for i in fs..fe {
                                feed(&mut st, i)?;
                            }
                            st.finish(spec)?
                        }
                    }
                };
                results[row] = v;
            }
            start = end;
        }
        let mut slots: Vec<Option<Row>> = rows.into_iter().map(Some).collect();
        let mut out = Vec::with_capacity(n);
        for &i in &idx {
            let mut r = slots[i].take().unwrap();
            r.push(std::mem::replace(&mut results[i], Value::Null));
            out.push(r);
        }
        Ok(out)
    }

    /// Frame [start, end) (positions inside the partition) for each row.
    fn frame_bounds(&self, call: &WinCall, m: usize, peer_start: &[usize], peer_end: &[usize]) -> Result<Vec<(usize, usize)>> {
        let ordered = !call.order.is_empty();
        let (rows_mode, start_b, end_b) = match &call.frame {
            Some(f) => (f.rows, f.start.clone(), f.end.clone()),
            None if ordered => (false, FrameBound::UnboundedPreceding, FrameBound::CurrentRow),
            None => (false, FrameBound::UnboundedPreceding, FrameBound::UnboundedFollowing),
        };
        let mut out = Vec::with_capacity(m);
        for p in 0..m {
            let lo = |b: &FrameBound| -> Result<i64> {
                Ok(match b {
                    FrameBound::UnboundedPreceding => 0,
                    FrameBound::Preceding(k) if rows_mode => p as i64 - k,
                    FrameBound::CurrentRow if rows_mode => p as i64,
                    FrameBound::CurrentRow => peer_start[p] as i64,
                    FrameBound::Following(k) if rows_mode => p as i64 + k,
                    FrameBound::UnboundedFollowing => m as i64,
                    _ => return Err(PgError::new("0A000", "RANGE with offset PRECEDING/FOLLOWING is not supported")),
                })
            };
            let hi = |b: &FrameBound| -> Result<i64> {
                Ok(match b {
                    FrameBound::UnboundedFollowing => m as i64,
                    FrameBound::Preceding(k) if rows_mode => p as i64 - k + 1,
                    FrameBound::CurrentRow if rows_mode => p as i64 + 1,
                    FrameBound::CurrentRow => peer_end[p] as i64,
                    FrameBound::Following(k) if rows_mode => p as i64 + k + 1,
                    FrameBound::UnboundedPreceding => 0,
                    _ => return Err(PgError::new("0A000", "RANGE with offset PRECEDING/FOLLOWING is not supported")),
                })
            };
            let s = lo(&start_b)?.clamp(0, m as i64) as usize;
            let e = hi(&end_b)?.clamp(0, m as i64) as usize;
            out.push((s, e.max(s)));
        }
        Ok(out)
    }
}
