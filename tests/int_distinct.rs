//! DISTINCT of a single integer key takes a fast path (integer hash table,
//! parallel deduplication by hash partition). Its results — rows, row order,
//! errors — must equal those of the general path, which `coalesce(key, key)`
//! forces, with one thread and with several.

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

/// (key expression, rest of the query after `from`)
const CASES: &[(&str, &str)] = &[
    ("g", "t"),
    ("k", "t"),
    ("v % 1000", "t"),
    ("v", "t"),
    ("id", "t"),
    ("v % 1000", "t where id % 3 = 0"),
    ("(v - 2500) % 97", "t"),
    ("k * 2 + 1", "t"),
    ("big % 1000", "t"),
    ("big", "t"),
    ("t.g", "t join d on t.g = d.id"),
    ("d.id", "t left join d on t.k = d.id"),
    ("7 + 0", "t"),
    ("g", "t where v > 100000"),
    ("v % 500", "t where k in (select id from d where id % 2 = 0)"),
];

fn check(s: &mut Session, label: &str, errors: bool) {
    for (key, from) in CASES {
        let shapes = [
            (format!("select distinct {key} from {from}"), format!("select distinct coalesce({key}, {key}) from {from}")),
            (
                format!("select count(*), count(x) from (select distinct {key} as x from {from}) s"),
                format!("select count(*), count(x) from (select distinct coalesce({key}, {key}) as x from {from}) s"),
            ),
            (
                format!("select * from (select distinct {key} from {from}) s limit 7"),
                format!("select * from (select distinct coalesce({key}, {key}) from {from}) s limit 7"),
            ),
            (
                format!("select distinct {key} from {from} order by 1 desc nulls last"),
                format!("select distinct coalesce({key}, {key}) from {from} order by 1 desc nulls last"),
            ),
            (
                format!("select sum(x), min(x) from (select distinct {key} as x from {from}) s"),
                format!("select sum(x), min(x) from (select distinct coalesce({key}, {key}) as x from {from}) s"),
            ),
        ];
        for (fast, slow) in &shapes {
            for workers in [1, 4] {
                set_parallel_workers(Some(workers));
                let f = get(s, fast);
                let g = get(s, slow);
                set_parallel_workers(None);
                assert_eq!(f, g, "{label}, {workers} workers: {fast}");
            }
        }
    }
    // correlated: the distinct runs once per outer row
    for workers in [1, 4] {
        set_parallel_workers(Some(workers));
        let f = get(s, "select id, (select count(*) from (select distinct t.v % 50 from t where t.g = d.id) s) from d order by id");
        let g = get(s, "select id, (select count(*) from (select distinct coalesce(t.v % 50, 0) from t where t.g = d.id) s) from d order by id");
        set_parallel_workers(None);
        assert_eq!(f, g, "{label}, {workers} workers: correlated");
    }
    if !errors {
        return;
    }
    // errors in the key: the fast path gives way to the general one
    for (sql, code) in [
        ("select distinct g * 2147483647 from t", "22003"),
        ("select distinct v % (g - 50) from t", "22012"),
        ("select count(*) from (select distinct big + 1 from t) s", "22003"),
    ] {
        for workers in [1, 4] {
            set_parallel_workers(Some(workers));
            let r = get(s, sql);
            set_parallel_workers(None);
            assert!(matches!(&r, Err(e) if e.starts_with(code)), "{label}, {workers} workers: {sql}: {r:?}");
        }
    }
}

#[test]
fn int_distinct_matches_general_path_small() {
    let mut s = session();
    table(&mut s, 5000);
    check(&mut s, "small", true);
}

#[test]
fn int_distinct_matches_general_path_parallel() {
    let mut s = session();
    table(&mut s, PARALLEL_MIN_SLOTS + 8000);
    check(&mut s, "parallel", true);
    // in a transaction, after updates and deletes
    exec(&mut s, "begin");
    exec(&mut s, "update t set k = k + 1000, v = v + 7 where id % 4 = 0");
    exec(&mut s, "delete from t where id % 9 = 0");
    check(&mut s, "in transaction", false);
    exec(&mut s, "rollback");
}

#[test]
fn int_distinct_first_appearance_order() {
    let mut s = session();
    exec(&mut s, "create table u (x int)");
    exec(&mut s, "insert into u values (3), (null), (1), (3), (2), (null), (1), (-5)");
    for workers in [1, 4] {
        set_parallel_workers(Some(workers));
        let r = get(&mut s, "select distinct x from u");
        set_parallel_workers(None);
        assert_eq!(r, Ok(["3", "NULL", "1", "2", "-5"].map(String::from).to_vec()));
    }
}

#[test]
fn int_distinct_volatile_input_is_not_run_twice() {
    let mut s = session();
    exec(&mut s, "create table q (id serial primary key)");
    exec(&mut s, "create table u (x int)");
    let vals: Vec<String> = (1..=100).map(|i| format!("({i})")).collect();
    exec(&mut s, &format!("insert into u values {}", vals.join(",")));
    let r = get(&mut s, "select count(*) from (select distinct x * 1000000000 from u where nextval('q_id_seq') > 0) s");
    assert!(r.is_err(), "{r:?}");
    let n = rows(&mut s, "select nextval('q_id_seq')");
    // the key overflows on x = 3: three calls, not three more on a rerun
    assert_eq!(n[0][0], "4");
}
