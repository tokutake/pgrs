//! Parallel sequential scans and partial aggregation must give exactly the
//! same results (row order, group order, numeric scale, ties, errors) as a
//! single-threaded run.

mod common;
use common::*;
use pgrs::engine::Session;
use pgrs::executor::{parallel_scans, set_parallel_workers, PARALLEL_MIN_SLOTS};

fn table(s: &mut Session) {
    exec(s, "create table t (id int primary key, g int, v int, a numeric(10,2), f float8, note text, b bool)");
    let n = PARALLEL_MIN_SLOTS + 8000;
    let mut i = 0;
    while i < n {
        let end = (i + 1000).min(n);
        let rows: Vec<String> = (i..end)
            .map(|i| {
                let a = if i % 17 == 0 { "null".to_string() } else { format!("{}.{:02}", (i * 7919) % 1000, i % 100) };
                format!(
                    "({i}, {}, {}, {a}, {}.25, 'n{}', {})",
                    i % 101,
                    (i * 37) % 5003,
                    i % 9,
                    (i * 13) % 977,
                    if i % 5 == 0 { "null" } else if i % 3 == 0 { "false" } else { "true" }
                )
            })
            .collect();
        exec(s, &format!("insert into t values {}", rows.join(",")));
        i = end;
    }
}

fn both(s: &mut Session, sql: &str) -> (Result<Vec<String>, String>, Result<Vec<String>, String>) {
    let get = |s: &mut Session| -> Result<Vec<String>, String> {
        let mut res = s.execute(sql);
        match res.pop().unwrap() {
            Ok(_) => Ok(flat(s, sql)),
            Err(e) => Err(format!("{} {}", e.code, e)),
        }
    };
    set_parallel_workers(Some(1));
    let seq = get(s);
    set_parallel_workers(Some(4));
    let before = parallel_scans();
    let par = get(s);
    // float sums, string_agg and DISTINCT aggregates stay single-threaded
    let fallback = sql.contains("string_agg") || sql.contains("distinct");
    assert_eq!(parallel_scans() > before, !fallback, "parallel or not: {sql}");
    set_parallel_workers(None);
    (seq, par)
}

const QUERIES: &[&str] = &[
    "select count(*) from t",
    "select count(*) from t where v % 7 = 3",
    "select count(*), sum(v), sum(a), avg(a), avg(v), min(a), max(a), min(note), max(note) from t where g < 50",
    "select bool_and(b), bool_or(b), count(b), sum(f), avg(f), string_agg(note, ',' ) is not null from t where id % 3 = 0",
    "select count(distinct g), sum(distinct v) from t",
    "select g, count(*), sum(a), min(v), max(v) from t group by g",
    "select v % 1000, count(*) from t group by 1",
    "select note, count(*), max(a) from t where note like '%9%' group by note",
    "select g, sum(a) filter (where v > 100), count(*) filter (where b) from t group by g",
    "select g % 3 = 0, avg(a) from t group by 1",
    "select id, v from t where g = 42",
    "select id, v * 2 + 1, note || '!' from t where note like 'n1%' and v > 10",
    "select id, case when b then 'y' when not b then 'n' end from t where id % 997 = 0",
    "select count(*) from t where v > 100000",
    "select g, count(*) from t where v > 100000 group by g",
    "select max(a), min(a) from t where a is not null and a::int = 500",
    "select sum(v / (id - 39000)) from t",
    "select count(*) from t where 10 / (id - 39000) > 0",
    "select id from t where 10 / (id - 20) > 0 and id < 30000",
];

#[test]
fn parallel_matches_sequential() {
    let mut s = session();
    table(&mut s);
    for q in QUERIES {
        let (seq, par) = both(&mut s, q);
        assert_eq!(seq, par, "{q}");
    }
}

#[test]
fn parallel_sees_the_same_versions() {
    let mut s = session();
    table(&mut s);
    exec(&mut s, "update t set v = v + 1, a = a * 2 where id % 4 = 0");
    exec(&mut s, "delete from t where id % 10 = 7");
    for q in QUERIES {
        let (seq, par) = both(&mut s, q);
        assert_eq!(seq, par, "{q}");
    }
    // uncommitted changes of the current transaction
    exec(&mut s, "begin");
    exec(&mut s, "update t set g = g + 1000 where id % 3 = 1");
    exec(&mut s, "delete from t where id % 11 = 2");
    for q in QUERIES.iter().filter(|q| !q.contains("/ (")) {
        let (seq, par) = both(&mut s, q);
        assert_eq!(seq, par, "in transaction: {q}");
    }
    exec(&mut s, "rollback");
}

#[test]
fn min_max_ties_keep_the_last_value() {
    let mut s = session();
    exec(&mut s, "create table m (id int, x numeric)");
    let n = PARALLEL_MIN_SLOTS + 100;
    let mut i = 0;
    while i < n {
        let end = (i + 1000).min(n);
        // equal values with different display scales spread over all chunks
        let rows: Vec<String> = (i..end).map(|i| format!("({i}, {})", ["1", "1.0", "1.00", "2", "2.000"][i % 5])).collect();
        exec(&mut s, &format!("insert into m values {}", rows.join(",")));
        i = end;
    }
    for q in ["select min(x), max(x) from m", "select id % 2, min(x), max(x), sum(x), avg(x) from m group by 1"] {
        let (seq, par) = both(&mut s, q);
        assert_eq!(seq, par, "{q}");
    }
}

/// Hash joins probed by parallel workers, DISTINCT with a parallel hash
/// partitioned duplicate check, parallel sorts, and the merge of many
/// partial groups split among threads.
const OPERATOR_QUERIES: &[&str] = &[
    // inner and left joins against a small table (unmatched and NULL keys)
    "select d.label, count(*), sum(t.a) from t join d on t.g = d.id group by d.label",
    "select t.id, d.label from t join d on t.g = d.id where t.v < 300",
    "select t.id, d.label, d.k from t left join d on t.g = d.id where t.id % 97 = 0",
    "select count(*), count(d.id) from t left join d on t.g = d.id",
    "select count(*) from t left join d on t.g = d.id where d.id is null",
    // expression keys, extra join condition, filter above the join
    "select count(*), sum(t.v) from t join d on t.g + 1 = d.k and t.v > d.id",
    "select t.id, d.k from t join d on t.g = d.id and d.label like '%1%' where t.v % 5 = 0 and d.k > 3",
    // large self join
    "select count(*), min(a.id), max(b.id) from t a join t b on a.id = b.v",
    "select a.id, b.note from t a join t b on a.v = b.id where a.g = 7",
    // errors inside the probe come from the first failing row
    "select count(*) from t join d on t.g = d.id where 10 / (t.id - 39000) > 0",
    // DISTINCT
    "select distinct v % 5000 from t",
    "select distinct g, b from t",
    "select count(*) from (select distinct v % 20000, note from t) s",
    "select distinct on (g) g, id, v from t",
    "select distinct a from t where id > 100",
    // sorts: integer keys with ties and NULLs, several keys, text, descending
    "select id, v from t order by v",
    "select id, g from t order by g desc, id",
    "select id, a from t order by a nulls first",
    "select id, a from t order by a desc nulls last",
    "select note, id from t where id % 3 = 0 order by note, v desc",
    "select id, v % 13 from t order by 2",
    "select id from t order by b, f desc",
    // single integer keys are radix-sorted over all parts at once
    "select id, g - v from t order by g - v desc",
    "select id, v from t where id % 4 <> 1 order by nullif(v % 50, 3) desc nulls first",
    "select id, v from t order by case when id % 11 = 0 then null else v * 1000003 end nulls first",
    // parts with only NULL keys next to parts with numeric keys
    "select id, a from t order by case when id > 30000 then a end",
    "select id, a from t order by case when id < 3000 then a end desc",
    // many groups: the merge of partial groups runs on several threads
    "select v, count(*), sum(a), min(note) from t group by v",
    "select v % 3000, g % 2, count(*) from t group by 1, 2",
    "select note, count(*) from t group by note having count(*) > 40",
];

#[test]
fn parallel_operators_match_sequential() {
    let mut s = session();
    table(&mut s);
    exec(&mut s, "create table d (id int, label text, k int)");
    let dims: Vec<String> = (0..150)
        .map(|i| if i % 13 == 0 { format!("(null, 'none{i}', {i})") } else { format!("({i}, 'lbl{}', {})", i % 40, i % 7) })
        .collect();
    exec(&mut s, &format!("insert into d values {}", dims.join(",")));
    // duplicate build-side keys: each probe row matches several rows, in order
    exec(&mut s, "insert into d values (5, 'dup5a', 1), (5, 'dup5b', 2), (7, 'dup7', 3)");
    let check = |s: &mut Session| {
        for q in OPERATOR_QUERIES {
            set_parallel_workers(Some(1));
            let seq = flat_or_err(s, q);
            set_parallel_workers(Some(4));
            let before = parallel_scans();
            let par = flat_or_err(s, q);
            assert!(parallel_scans() > before, "not parallel: {q}");
            set_parallel_workers(None);
            assert_eq!(seq, par, "{q}");
        }
    };
    check(&mut s);
    exec(&mut s, "update t set v = v + 1 where id % 5 = 1");
    exec(&mut s, "delete from d where id % 9 = 4");
    check(&mut s);
}

fn flat_or_err(s: &mut Session, sql: &str) -> Result<Vec<String>, String> {
    let mut res = s.execute(sql);
    match res.pop().unwrap() {
        Ok(_) => Ok(flat(s, sql)),
        Err(e) => Err(format!("{} {}", e.code, e)),
    }
}

/// Run `sqls` on a fresh table with 1 and with 4 workers; each statement's
/// outcome (tag or error, RETURNING rows) and the final table must match.
fn update_both(sqls: &[&str], expect_parallel: bool) {
    let mut outs = Vec::new();
    for workers in [1, 4] {
        let mut s = session();
        table(&mut s);
        set_parallel_workers(Some(workers));
        let before = parallel_scans();
        let mut out = Vec::new();
        for sql in sqls {
            let mut res = s.execute(sql);
            out.push(match res.pop().unwrap() {
                Ok(r) => format!("{} {:?}", r.tag, r.rows),
                Err(e) => format!("{} {}", e.code, e),
            });
        }
        if workers == 4 {
            assert_eq!(parallel_scans() > before, expect_parallel, "parallel or not: {sqls:?}");
        }
        out.push(format!("{:?}", flat(&mut s, "select * from t order by id")));
        // index lookups must find the new versions
        out.push(format!("{:?}", flat(&mut s, "select id, v, a from t where id = 4000")));
        out.push(format!("{:?}", flat(&mut s, "select id, v, a from t where id = 39999")));
        set_parallel_workers(None);
        outs.push(out);
    }
    assert_eq!(outs[0], outs[1], "{sqls:?}");
}

#[test]
fn parallel_update_matches_sequential() {
    update_both(&["update t set v = v + 1, a = a * 2 where id % 4 = 0"], true);
    update_both(&["update t set note = note || 'x', b = not b"], true);
    update_both(&["update t set a = a + 1 where g = 7 returning id, a, note"], true);
    update_both(&["update t set v = 10 / (id - 39000) where id % 2 = 0"], true);
    update_both(&["update t set v = v / (id - 20) where 10 / (id - 30000) > 0"], true);
    update_both(&["update t set v = 99999999999 where id > 1000"], true);
    // unique key changes are checked one row at a time, in scan order
    update_both(&["update t set id = id + 1 where id % 2 = 0"], true);
    update_both(&["update t set id = 40000 + id where id > 100"], true);
    // in a transaction, after earlier changes of the same transaction
    update_both(
        &[
            "begin",
            "delete from t where id % 10 = 7",
            "update t set g = g + 1000 where id % 3 = 1",
            "update t set v = v + g where id % 3 = 1",
            "rollback",
            "update t set v = -v where id % 5 = 0",
        ],
        true,
    );
    // repeated updates leave dead versions for vacuum and compaction
    let many: Vec<String> = (0..12).map(|i| format!("update t set v = v + {i} where id % 2 = {}", i % 2)).collect();
    update_both(&many.iter().map(|s| s.as_str()).collect::<Vec<_>>(), true);
    // subqueries and volatile functions stay sequential
    update_both(&["update t set v = (select max(v) from t) where id % 1000 = 0"], false);
    update_both(&["update t set v = 1 where id = 5"], false);
}

/// Uncorrelated `IN (subquery)` in a parallel scan: the hash set is built
/// once before the workers start and probed by them.
const IN_SUB_QUERIES: &[&str] = &[
    "select count(*) from t where g in (select id from d)",
    "select count(*) from t where g not in (select id from d)",
    "select count(*) from t where g not in (select id from d where id is not null)",
    "select count(*) from t where (g in (select id from d)) is null",
    "select count(*) from t where (g not in (select id from d where id > 30)) is null",
    "select id, v from t where v in (select k from d) and id % 50 = 0",
    "select count(*) from t where a in (select id from d)",
    "select count(*) from t where a in (select id::numeric(10,2) + 0.5 from d)",
    "select count(*) from t where v in (select id::numeric(10,2) from d)",
    "select count(*) from t where f in (select id + 0.25 from d)",
    "select count(*) from t where f::int in (select id from d)",
    "select count(*) from t where note in (select label from d)",
    "select count(*) from t where note in (select 'n' || id from d)",
    "select count(*) from t where b in (select id > 50 from d)",
    "select g, count(*) from t where v % 101 in (select id from d where id < 20) group by g",
    "select count(*) from t where g in (select id from d where false)",
    "select count(*) from t where g not in (select id from d where false)",
    "select count(*) from t where g in (select null::int from d)",
    "select count(*) from t where g in (select id from d) or v in (select k from d)",
    "select count(*) from t where g in (select g from t where id < 100)",
    "select count(*) from t where v + 1 in (select v from t where id % 7 = 0)",
    "select id from t where g in (select id from d where id in (select k from d)) and id % 100 = 0",
    "select id, note from t where g in (select id from d where id < 3) order by v desc, id",
    "select distinct v % 13 from t where g in (select id from d where id < 40)",
    "select count(*), sum(t.v) from t join d on t.g = d.id where t.v % 7 in (select k from d)",
    "select sum(case when g in (select id from d where id < 10) then 1 else 0 end) from t",
    "select count(*) from t where g in (select id from d where id < 10) and 10 / (id - 39000) > 0",
];

/// Same results, but not necessarily run in parallel: errors, short
/// circuits and volatile functions.
const IN_SUB_ANY: &[&str] = &[
    "select count(*) from t where g in (select id from d where 1 / (id - 5) > 0)",
    "select count(*) from t where id < 0 and g in (select 1 / (id - 5) from d)",
    "select count(*) from t where g in (select (random() * 0)::int from d)",
    "select count(*) from t where note in (select id from d)",
    "select count(*) from t where g = any (select id from d)",
];

#[test]
fn parallel_in_subquery_matches_sequential() {
    let mut s = session();
    table(&mut s);
    exec(&mut s, "create table d (id int, label text, k int)");
    let dims: Vec<String> = (0..150)
        .map(|i| if i % 13 == 0 { format!("(null, 'none{i}', {i})") } else { format!("({i}, 'n{}', {})", i * 3, i % 7) })
        .collect();
    exec(&mut s, &format!("insert into d values {}", dims.join(",")));
    let check = |s: &mut Session, phase: &str| {
        for q in IN_SUB_QUERIES.iter().chain(IN_SUB_ANY) {
            // an error would abort the transaction
            if phase == "in transaction" && (q.contains("/ (") || IN_SUB_ANY.contains(q)) {
                continue;
            }
            set_parallel_workers(Some(1));
            let seq = flat_or_err(s, q);
            set_parallel_workers(Some(4));
            let before = parallel_scans();
            let par = flat_or_err(s, q);
            if IN_SUB_QUERIES.contains(q) {
                assert!(parallel_scans() > before, "not parallel ({phase}): {q}");
            }
            set_parallel_workers(None);
            assert_eq!(seq, par, "({phase}) {q}");
        }
    };
    check(&mut s, "initial");
    exec(&mut s, "update t set v = v + 1 where id % 5 = 1");
    exec(&mut s, "delete from d where id % 9 = 4");
    check(&mut s, "after changes");
    exec(&mut s, "begin");
    exec(&mut s, "delete from t where id % 11 = 2");
    exec(&mut s, "insert into d values (1, 'n7', 3), (null, null, null)");
    check(&mut s, "in transaction");
    exec(&mut s, "rollback");
}

#[test]
fn parallel_update_with_in_subquery() {
    update_both(&["update t set v = v + 1 where g in (select g from t where id < 50)"], true);
    update_both(&["update t set v = v + 1 where g not in (select g from t where id < 50)"], true);
    update_both(&["update t set note = 'x' where v in (select v from t where id % 3 = 0) returning id, note"], true);
    update_both(&["update t set b = g in (select id % 7 from t where id < 1000)"], true);
}

const TOP_N_QUERIES: &[&str] = &[
    "select * from t order by v desc limit 10",
    "select * from t order by v limit 10",
    // many ties: equal keys must keep scan order
    "select id, g from t order by g limit 200",
    "select id, g from t order by g desc limit 200 offset 37",
    "select id, a from t order by a nulls first limit 40",
    "select id, a from t order by a desc nulls last limit 40",
    "select id, a from t order by a limit 40",
    "select id, note, b from t order by b, note desc, id limit 25",
    "select id, v * 2 + 1 as w from t order by w desc limit 7",
    "select id from t order by v % 13, g desc limit 30",
    "select id, note from t where g = 42 order by note limit 15",
    "select id, v from t where v > 100000 order by v limit 5",
    "select id, v from t order by v limit 100000",
    "select t.id, d.label from t join d on t.g = d.id order by d.label, t.v desc limit 33",
    "select id from t order by 10 / (id - 39000) limit 5",
    "select id, 10 / (id - 39000) from t order by v limit 5",
];

#[test]
fn parallel_top_n_matches_sequential() {
    let mut s = session();
    table(&mut s);
    exec(&mut s, "create table d (id int, label text)");
    let dims: Vec<String> = (0..101).map(|i| format!("({i}, 'lbl{}')", i % 17)).collect();
    exec(&mut s, &format!("insert into d values {}", dims.join(",")));
    let check = |s: &mut Session, tag: &str| {
        for q in TOP_N_QUERIES {
            set_parallel_workers(Some(1));
            let seq = flat_or_err(s, q);
            set_parallel_workers(Some(4));
            let before = parallel_scans();
            let par = flat_or_err(s, q);
            assert!(parallel_scans() > before, "not parallel: {q}");
            set_parallel_workers(None);
            assert_eq!(seq, par, "{tag}: {q}");
        }
    };
    check(&mut s, "initial");
    exec(&mut s, "update t set v = v + 1, a = a * 2 where id % 4 = 0");
    exec(&mut s, "delete from t where id % 10 = 7");
    check(&mut s, "after update");
    exec(&mut s, "begin");
    exec(&mut s, "update t set g = g + 1000 where id % 3 = 1");
    exec(&mut s, "delete from t where id % 11 = 2");
    let q = "select id, g from t order by g desc limit 50";
    set_parallel_workers(Some(1));
    let seq = flat_or_err(&mut s, q);
    set_parallel_workers(Some(4));
    let par = flat_or_err(&mut s, q);
    set_parallel_workers(None);
    assert_eq!(seq, par, "in transaction");
    exec(&mut s, "rollback");
}
