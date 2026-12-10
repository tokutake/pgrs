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
    let mut get = |s: &mut Session| -> Result<Vec<String>, String> {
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
