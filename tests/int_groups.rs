//! GROUP BY of a single integer key takes a fast path (integer hash table,
//! flat aggregate states). Its results — rows, group order, errors — must
//! equal those of the general path, which `coalesce(key, key)` forces, with
//! one thread and with several.

mod common;
use common::*;
use pgrs::engine::Session;
use pgrs::executor::{set_parallel_workers, PARALLEL_MIN_SLOTS};

fn table(s: &mut Session, n: usize) {
    exec(s, "create table t (id int primary key, g int, k int, big bigint, v int, a numeric(10,2), note text, b bool)");
    let mut i = 0;
    while i < n {
        let end = (i + 1000).min(n);
        let rows: Vec<String> = (i..end)
            .map(|i| {
                let k = if i % 13 == 0 { "null".to_string() } else { format!("{}", (i * 31) % 257) };
                let a = if i % 17 == 0 { "null".to_string() } else { format!("{}.{:02}", (i * 7919) % 1000, i % 100) };
                let big = match i % 5 {
                    0 => "9223372036854775807".to_string(),
                    1 => "-9223372036854775808".to_string(),
                    _ => format!("{}", (i as i64 - 20000) * 1_000_003),
                };
                format!(
                    "({i}, {}, {k}, {big}, {}, {a}, 'n{}', {})",
                    i % 101,
                    (i * 37) % 5003,
                    (i * 13) % 977,
                    if i % 5 == 0 { "null" } else if i % 3 == 0 { "false" } else { "true" }
                )
            })
            .collect();
        exec(s, &format!("insert into t values {}", rows.join(",")));
        i = end;
    }
    exec(s, "create table d (id int primary key, label text)");
    let vals: Vec<String> = (0..=80).map(|i| format!("({i}, 'd{i}')")).collect();
    exec(s, &format!("insert into d values {}", vals.join(",")));
}

fn get(s: &mut Session, sql: &str) -> Result<Vec<String>, String> {
    let mut res = s.execute(sql);
    match res.pop().unwrap() {
        Ok(r) => {
            let types: Vec<_> = r.columns.clone().unwrap_or_default().into_iter().map(|c| c.1).collect();
            Ok(r.rows
                .iter()
                .map(|row| {
                    row.iter()
                        .enumerate()
                        .map(|(i, v)| if v.is_null() { "NULL".to_string() } else { v.to_text_typed(types[i]) })
                        .collect::<Vec<_>>()
                        .join("|")
                })
                .collect())
        }
        Err(e) => Err(format!("{} {}", e.code, e)),
    }
}

/// (key expression, rest of the query after `from`, aggregates)
const CASES: &[(&str, &str, &str)] = &[
    ("g", "t", "count(*), sum(v), sum(a), avg(a), min(a), max(a), min(note), max(note)"),
    ("k", "t", "count(*), count(k), sum(k), bool_and(b), bool_or(b)"),
    ("v % 1000", "t", "count(*)"),
    ("v % 1000", "t where id % 3 = 0", "count(*), max(id)"),
    ("(v - 2500) % 97", "t", "count(*), min(v)"),
    ("k * 2 + 1", "t", "count(*), sum(v)"),
    ("big % 1000", "t", "count(*), min(big), max(big)"),
    ("big", "t", "count(*)"),
    ("g", "t", "sum(a) filter (where v > 100), count(*) filter (where b)"),
    ("g", "t", "avg(v), sum(v::float8)"),
    ("g", "t", "count(distinct k), string_agg(note, ',' order by note) is not null"),
    ("t.g", "t join d on t.g = d.id", "count(*), max(d.label)"),
    ("t.k", "t left join d on t.k = d.id", "count(d.id), count(*)"),
    ("7 + 0", "t", "count(*)"),
    ("g", "t where v > 100000", "count(*)"),
];

fn check(s: &mut Session, label: &str, errors: bool) {
    for (key, from, aggs) in CASES {
        let fast = format!("select {key}, {aggs} from {from} group by {key}");
        let slow = format!("select coalesce({key}, {key}), {aggs} from {from} group by coalesce({key}, {key})");
        for workers in [1, 4] {
            set_parallel_workers(Some(workers));
            let f = get(s, &fast);
            let g = get(s, &slow);
            set_parallel_workers(None);
            assert_eq!(f, g, "{label}, {workers} workers: {fast}");
        }
    }
    if !errors {
        // an error would abort the open transaction
        return;
    }
    // errors in the key: the fast path gives way to the general one
    for (sql, code) in [
        ("select g * 2147483647, count(*) from t group by 1", "22003"),
        ("select v % (g - 50), count(*) from t group by 1", "22012"),
        ("select big + 1, count(*) from t group by 1", "22003"),
    ] {
        for workers in [1, 4] {
            set_parallel_workers(Some(workers));
            let r = get(s, sql);
            set_parallel_workers(None);
            assert!(matches!(&r, Err(e) if e.starts_with(code)), "{label}, {workers} workers: {sql}: {r:?}");
        }
    }
    // aggregate errors are reported as the general path reports them
    for workers in [1, 4] {
        set_parallel_workers(Some(workers));
        let f = get(s, "select g, sum(v / (id - 3000)) from t group by g");
        let g = get(s, "select coalesce(g, g), sum(v / (id - 3000)) from t group by coalesce(g, g)");
        set_parallel_workers(None);
        assert_eq!(f, g, "{label}, {workers} workers: division error");
    }
}

#[test]
fn int_groups_match_general_path_small() {
    let mut s = session();
    table(&mut s, 5000);
    check(&mut s, "small", true);
}

#[test]
fn int_groups_match_general_path_parallel() {
    let mut s = session();
    table(&mut s, PARALLEL_MIN_SLOTS + 8000);
    check(&mut s, "parallel", true);
    // in a transaction, after updates and deletes
    exec(&mut s, "begin");
    exec(&mut s, "update t set k = k + 1000 where id % 4 = 0");
    exec(&mut s, "delete from t where id % 9 = 0");
    check(&mut s, "in transaction", false);
    exec(&mut s, "rollback");
}

#[test]
fn int_groups_volatile_input_is_not_run_twice() {
    let mut s = session();
    exec(&mut s, "create table q (id serial primary key)");
    exec(&mut s, "create table u (x int)");
    let vals: Vec<String> = (1..=100).map(|i| format!("({i})")).collect();
    exec(&mut s, &format!("insert into u values {}", vals.join(",")));
    // a key the fast path can't compute: nextval() must still run once per row
    let r = get(&mut s, "select x * 0 + 1, count(*), max(nextval('q_id_seq')) from u group by 1");
    assert_eq!(r, Ok(vec!["1|100|100".to_string()]));
    let r = get(&mut s, "select x * 1000000000, count(*) from u where nextval('q_id_seq') > 0 group by 1");
    assert!(r.is_err(), "{r:?}");
    let n = rows(&mut s, "select nextval('q_id_seq')");
    // the key overflows on x = 3: three calls, not three more on a rerun
    assert_eq!(n[0][0], "104");
}
