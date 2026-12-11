//! Integer keys of single-column indexes are kept in a separate `i64` map,
//! and plain integer literals are lexed without building a string. These
//! tests check the lookups, uniqueness, ranges and ordered walks that go
//! through that map against the same queries on an unindexed copy, and the
//! literal edge cases.

mod common;
use common::*;

#[test]
fn integer_literals() {
    let mut s = session();
    assert_eq!(val(&mut s, "select 0"), "0");
    assert_eq!(val(&mut s, "select 007"), "7");
    assert_eq!(val(&mut s, "select 123456789012345678"), "123456789012345678");
    assert_eq!(val(&mut s, "select 9223372036854775807"), "9223372036854775807");
    assert_eq!(val(&mut s, "select pg_typeof(9223372036854775807)::text"), "bigint");
    assert_eq!(val(&mut s, "select pg_typeof(9223372036854775808)::text"), "numeric");
    assert_eq!(val(&mut s, "select 9223372036854775808"), "9223372036854775808");
    assert_eq!(val(&mut s, "select 1_000_000"), "1000000");
    assert_eq!(val(&mut s, "select pg_typeof(2147483647)::text"), "integer");
    assert_eq!(val(&mut s, "select pg_typeof(2147483648)::text"), "bigint");
    assert_eq!(val(&mut s, "select -5 + 3"), "-2");
    assert_eq!(val(&mut s, "select 1.5"), "1.5");
    assert_eq!(val(&mut s, "select 1e3"), "1000");
}

#[test]
fn unique_through_int_keys() {
    let mut s = session();
    exec(&mut s, "create table t (id int primary key, v int)");
    exec(&mut s, "insert into t values (1, 10), (2, 20), (3, 30)");
    assert_eq!(err(&mut s, "insert into t values (2, 99)").code, "23505");
    // update keeping the key, then moving it onto a taken one
    exec(&mut s, "update t set v = v + 1 where id = 2");
    assert_eq!(err(&mut s, "update t set id = 3 where id = 2").code, "23505");
    // a deleted key may be reused, a rolled back insert leaves no key
    exec(&mut s, "delete from t where id = 3");
    exec(&mut s, "insert into t values (3, 33)");
    exec(&mut s, "begin; insert into t values (4, 40); rollback");
    exec(&mut s, "insert into t values (4, 44)");
    assert_eq!(flat(&mut s, "select id, v from t order by id"), ["1|10", "2|21", "3|33", "4|44"]);
    assert_eq!(val(&mut s, "select v from t where id = 4"), "44");
    assert_eq!(val(&mut s, "select count(*) from t where id = 5"), "0");
}

#[test]
fn mixed_keys_match_seqscan() {
    let mut s = session();
    exec(&mut s, "create table t (id int primary key, k int, b bigint, name text, x int, y int)");
    let rows: Vec<String> = (0..3000)
        .map(|i| {
            let k = if i % 11 == 0 { "null".to_string() } else { format!("{}", (i * 37) % 401 - 200) };
            let b = if i % 17 == 0 { "null".to_string() } else { format!("{}", (i as i64 - 1500) * 6_000_000_000) };
            format!("({i}, {k}, {b}, 'n{}', {}, {})", i % 53, i % 7, i % 5)
        })
        .collect();
    exec(&mut s, &format!("insert into t values {}", rows.join(",")));
    exec(&mut s, "create index t_k on t (k)");
    exec(&mut s, "create index t_b on t (b)");
    exec(&mut s, "create index t_name on t (name)");
    exec(&mut s, "create index t_xy on t (x, y)");
    exec(&mut s, "update t set k = k + 1 where id % 5 = 0");
    exec(&mut s, "delete from t where id % 9 = 0");
    exec(&mut s, "create table u as select * from t");
    for q in [
        "select id from {} where k = 17 order by id",
        "select id from {} where k = -200 order by id",
        "select count(*) from {} where k is null",
        "select id from {} where k in (1, 2, 3, -7) order by id",
        "select id from {} where k between -5 and 5 order by id",
        "select id from {} where k > 190 order by id",
        "select id from {} where k < -190 order by id",
        "select id, k from {} order by k limit 30",
        "select id, k from {} order by k desc limit 30",
        "select id, k from {} order by k desc nulls last limit 30",
        "select id, k from {} where k > 150 order by k limit 20",
        "select id, k from {} where k < -150 order by k desc limit 20",
        "select min(k), max(k), min(b), max(b) from {}",
        "select id from {} where b = 6000000000 order by id",
        "select id, b from {} where b > 8000000000000 order by b limit 7",
        "select id, b from {} order by b desc limit 7",
        "select id from {} where name = 'n7' order by id",
        "select id from {} where x = 3 and y = 4 order by id",
        "select id from {} where id = 1234",
        "select id from {} where id between 100 and 140 order by id",
    ] {
        let a = flat(&mut s, &q.replace("{}", "t"));
        let b = flat(&mut s, &q.replace("{}", "u"));
        assert_eq!(a, b, "{q}");
    }
}
