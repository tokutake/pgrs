//! `ORDER BY <indexed integer column> LIMIT n` and `min`/`max` of an indexed
//! integer column walk the index instead of reading the whole table. The
//! results — rows, row order (ties in table order), NULL placement, MVCC
//! visibility — must equal those over an unindexed copy of the same table.

mod common;
use common::*;
use pgrs::engine::{Engine, Session};

fn load(s: &mut Session, n: usize) {
    exec(s, "create table t (id int primary key, k int, big bigint, v int, note text)");
    let mut i = 0;
    while i < n {
        let end = (i + 1000).min(n);
        let rows: Vec<String> = (i..end)
            .map(|i| {
                let k = if i % 13 == 0 { "null".to_string() } else { format!("{}", (i * 31) % 257) };
                let big = match i % 7 {
                    0 => "9223372036854775807".to_string(),
                    1 => "-9223372036854775808".to_string(),
                    _ => format!("{}", (i as i64 - 2000) * 1_000_003),
                };
                format!("({}, {k}, {big}, {}, 'n{}')", (i * 7919) % 100_003, (i * 37) % 5003, i % 977)
            })
            .collect();
        exec(s, &format!("insert into t values {}", rows.join(",")));
        i = end;
    }
    exec(s, "create index t_k on t (k)");
    exec(s, "create index t_big on t (big)");
}

/// Copy `t` (same rows, same tid order) into `u` without indexes.
fn copy(s: &mut Session) {
    exec(s, "drop table if exists u");
    exec(s, "create table u as select * from t");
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

const QUERIES: &[&str] = &[
    "select * from T order by id limit 10",
    "select * from T order by id desc limit 10",
    "select id, v from T order by id limit 5 offset 20",
    "select id from T order by id desc limit 3 offset 100000",
    "select * from T order by k limit 40",
    "select * from T order by k desc limit 40",
    "select * from T order by k nulls first limit 10",
    "select * from T order by k desc nulls last limit 10",
    "select k, id from T order by k limit 200 offset 30",
    "select * from T order by big limit 30",
    "select * from T order by big desc limit 30",
    "select id, v from T where id > 50000 order by id limit 5",
    "select id, v from T where id >= 50000 and id < 50100 order by id desc limit 5",
    "select id, v from T where 100 > id order by id desc limit 5",
    "select id, v from T where id = 7919 order by id limit 5",
    "select id, v from T where id > 10 and id < 5 order by id limit 5",
    "select id, v from T where id > 2147483647 order by id limit 5",
    "select id, k from T where k > 250 order by k desc limit 15",
    "select id, k from T where k < 3 order by k limit 15",
    "select id, k from T where k is null order by k limit 5",
    "select id, v from T where v = 17 order by id limit 3",
    "select id, v from T where v % 1000 = 999 order by id desc limit 50",
    "select id, v from T where note = 'none' order by id limit 5",
    "select v, id + 1 from T order by id limit 4",
    "select id from T order by id limit 0",
    "select id from T order by id limit null",
    "select max(id) from T",
    "select min(id), max(id) from T",
    "select min(k), max(k) from T",
    "select max(big), min(big) from T",
    "select min(id) from T where id > 70000",
    "select max(id) from T where id < 70000 and v > 10",
    "select max(id) from T where v = 4",
    "select max(id) from T where note = 'none'",
    "select min(k) from T where k > 1000",
    "select max(k) from T where k is null",
    "select min(id), count(*) from T",
    "select max(id) + 1 from T",
];

fn compare(s: &mut Session, what: &str) {
    for q in QUERIES {
        let a = get(s, &q.replace(" T", " t"));
        let b = get(s, &q.replace(" T", " u"));
        assert_eq!(a, b, "{what}: {q}");
    }
}

#[test]
fn ordered_index_scan_matches_sort() {
    let mut s = Session::new(Engine::in_memory());
    load(&mut s, 30_000);
    copy(&mut s);
    compare(&mut s, "fresh");

    // updated and deleted rows move or disappear; ties change tid order
    exec(&mut s, "update t set k = 5 where id % 11 = 0");
    exec(&mut s, "update t set id = id + 200000 where id % 97 = 3");
    exec(&mut s, "delete from t where id % 5 = 1");
    copy(&mut s);
    compare(&mut s, "after update/delete");

    // the statement's own transaction sees its writes
    exec(&mut s, "begin");
    exec(&mut s, "insert into t values (-5, null, null, 1, 'x'), (999999, 5, 0, 2, 'y')");
    exec(&mut s, "delete from t where id = (select min(id) from t where id > 0)");
    copy(&mut s);
    compare(&mut s, "inside transaction");
    exec(&mut s, "rollback");
}

#[test]
fn ordered_index_scan_respects_snapshots() {
    let engine = Engine::in_memory();
    let mut a = Session::new(engine.clone());
    let mut b = Session::new(engine);
    exec(&mut a, "create table t (id int primary key, v int)");
    let vals: Vec<String> = (1..=100).map(|i| format!("({i}, {i})")).collect();
    exec(&mut a, &format!("insert into t values {}", vals.join(",")));
    exec(&mut b, "begin");
    exec(&mut b, "insert into t values (0, 0), (1000, 1000)");
    exec(&mut b, "delete from t where id = 1");
    // a does not see b's uncommitted changes
    assert_eq!(flat(&mut a, "select id from t order by id limit 2"), vec!["1", "2"]);
    assert_eq!(flat(&mut a, "select id from t order by id desc limit 1"), vec!["100"]);
    assert_eq!(val(&mut a, "select min(id) from t"), "1");
    assert_eq!(val(&mut a, "select max(id) from t"), "100");
    // b does
    assert_eq!(flat(&mut b, "select id from t order by id limit 2"), vec!["0", "2"]);
    assert_eq!(val(&mut b, "select max(id) from t"), "1000");
    exec(&mut b, "commit");
    assert_eq!(val(&mut a, "select min(id) from t"), "0");
}

#[test]
fn ordered_index_scan_empty_and_null() {
    let mut s = Session::new(Engine::in_memory());
    exec(&mut s, "create table t (id int, v int)");
    exec(&mut s, "create index t_id on t (id)");
    assert_eq!(val(&mut s, "select max(id) from t"), "NULL");
    assert_eq!(flat(&mut s, "select id from t order by id limit 3"), Vec::<String>::new());
    exec(&mut s, "insert into t values (null, 1), (3, 2), (null, 3), (1, 4)");
    assert_eq!(val(&mut s, "select max(id) from t"), "3");
    assert_eq!(val(&mut s, "select min(id) from t"), "1");
    assert_eq!(flat(&mut s, "select id, v from t order by id limit 3"), vec!["1|4", "3|2", "NULL|1"]);
    assert_eq!(flat(&mut s, "select id, v from t order by id desc limit 3"), vec!["NULL|1", "NULL|3", "3|2"]);
    assert_eq!(flat(&mut s, "select id, v from t order by id nulls first limit 3"), vec!["NULL|1", "NULL|3", "1|4"]);
    exec(&mut s, "update t set id = null");
    assert_eq!(val(&mut s, "select max(id) from t"), "NULL");
}
