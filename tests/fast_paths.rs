//! Tests for the faster execution paths: streamed scans, top-N sorting,
//! typed hash keys, column pruning in joins, read-only statements under the
//! shared lock and group commit.

mod common;
use common::*;
use pgrs::engine::{Engine, Session};
use std::path::PathBuf;

fn tempdir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("pgrs-fast-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}

fn table(s: &mut Session) {
    exec(s, "create table t (id int primary key, g int, v int, a numeric(8,2), note text)");
    let rows: Vec<String> = (0..500)
        .map(|i| format!("({i}, {}, {}, {}.{:02}, 'n{}')", i % 7, (i * 37) % 50, i % 13, i % 100, i % 11))
        .collect();
    exec(s, &format!("insert into t values {}", rows.join(",")));
}

#[test]
fn top_n_matches_full_sort() {
    let mut s = session();
    table(&mut s);
    // many ties on v: LIMIT must return the same rows as a stable full sort
    for (order, lim, off) in [("v", 10, 0), ("v desc", 7, 3), ("v, id desc", 25, 40), ("g", 100, 0), ("v", 1, 499), ("v", 5, 600)] {
        let full = flat(&mut s, &format!("select id, v from t order by {order}"));
        let want: Vec<String> = full.into_iter().skip(off).take(lim).collect();
        let got = flat(&mut s, &format!("select id, v from t order by {order} limit {lim} offset {off}"));
        assert_eq!(got, want, "order by {order} limit {lim} offset {off}");
    }
    assert_eq!(flat(&mut s, "select id from t order by v limit 0"), Vec::<String>::new());
}

#[test]
fn limit_without_sort_stops_early() {
    let mut s = session();
    table(&mut s);
    // the division by zero is on a row after the first three
    assert_eq!(flat(&mut s, "select id from t where 10 / (id - 50) is not null limit 3"), vec!["0", "1", "2"]);
}

#[test]
fn hash_keys_follow_value_equality() {
    let mut s = session();
    exec(&mut s, "create table a (k int, x text)");
    exec(&mut s, "create table b (k numeric, y text)");
    exec(&mut s, "insert into a values (1, 'one'), (2, 'two'), (null, 'null'), (3, 'three')");
    exec(&mut s, "insert into b values (1.0, 'uno'), (2.50, 'dos y medio'), (null, 'nulo'), (3, 'tres'), (1, 'un')");
    assert_eq!(
        flat(&mut s, "select a.x, b.y from a join b on a.k = b.k order by 1, 2"),
        vec!["one|un", "one|uno", "three|tres"]
    );
    assert_eq!(val(&mut s, "select count(*) from (select distinct k from b) s"), "4");
    assert_eq!(flat(&mut s, "select k, count(*) from b group by k order by 1"), vec!["1.0|2", "2.50|1", "3|1", "NULL|1"]);
    // text keys never equal numbers
    exec(&mut s, "create table c (k text)");
    exec(&mut s, "insert into c values ('1'), ('1'), (null), (null)");
    assert_eq!(flat(&mut s, "select k, count(*) from c group by k order by 1"), vec!["1|2", "NULL|2"]);
}

#[test]
fn joins_with_pruned_columns() {
    let mut s = session();
    table(&mut s);
    exec(&mut s, "create table d (id int primary key, label text)");
    exec(&mut s, "insert into d values (0, 'zero'), (1, 'one'), (2, 'two'), (3, 'three'), (9, 'nine')");
    assert_eq!(
        flat(&mut s, "select d.label, count(*), sum(t.a) from t join d on t.g = d.id group by d.label order by 1"),
        vec!["one|72|462.64", "three|71|470.08", "two|72|469.36", "zero|72|455.92"]
    );
    // left join: unmatched rows keep their own columns, the rest are NULL
    assert_eq!(
        flat(&mut s, "select d.id, t.note from d left join t on t.g = d.id and t.id < 3 order by 1, 2"),
        vec!["0|n0", "1|n1", "2|n2", "3|NULL", "9|NULL"]
    );
    // a join condition that is not an equality reads columns the parent does not
    assert_eq!(val(&mut s, "select count(*) from t join d on t.g = d.id and t.note > d.label"), "0");
    assert_eq!(val(&mut s, "select count(*) from t join d on t.g < d.id"), "932");
}

#[test]
fn numeric_aggregates_keep_scale() {
    let mut s = session();
    exec(&mut s, "create table n (x numeric, i int)");
    exec(&mut s, "insert into n values (1.5, 1), (2.25, 2), (3, 3), (null, null), (-0.75, 4)");
    assert_eq!(flat(&mut s, "select sum(x), avg(x), sum(i), avg(i) from n"), vec!["6.00|1.5000000000000000|10|2.5000000000000000"]);
    exec(&mut s, "create table m (x numeric(10,2))");
    exec(&mut s, "insert into m values (0), (0)");
    assert_eq!(val(&mut s, "select sum(x) from m"), "0.00");
    assert_eq!(val(&mut s, "select sum(x) from m where false"), "NULL");
}

#[test]
fn like_with_multibyte_text() {
    let mut s = session();
    exec(&mut s, "create table l (s text)");
    exec(&mut s, "insert into l values ('日本語'), ('日本'), ('abc'), ('a日c')");
    assert_eq!(flat(&mut s, "select s from l where s like '日_語' order by 1"), vec!["日本語"]);
    assert_eq!(flat(&mut s, "select s from l where s like '%本%' order by 1"), vec!["日本", "日本語"]);
    assert_eq!(flat(&mut s, "select s from l where s like 'a_c' order by 1"), vec!["abc", "a日c"]);
    assert_eq!(flat(&mut s, "select s from l where s not like '%c' order by 1"), vec!["日本", "日本語"]);
}

#[test]
fn update_and_delete_returning() {
    let mut s = session();
    table(&mut s);
    assert_eq!(
        flat(&mut s, "update t set v = v + 1000 where id < 3 returning id, v, (select count(*) from t where v >= 1000)"),
        vec!["0|1000|0", "1|1037|0", "2|1024|0"]
    );
    assert_eq!(flat(&mut s, "delete from t where id < 2 returning id, note"), vec!["0|n0", "1|n1"]);
    assert_eq!(val(&mut s, "select count(*) from t where v >= 1000"), "1");
}

#[test]
fn nextval_in_autocommit_select_is_durable() {
    let dir = tempdir("seq");
    {
        let engine = Engine::open(&dir).unwrap();
        let mut s = Session::new(engine.clone());
        exec(&mut s, "create table q (id serial, x int)");
        assert_eq!(val(&mut s, "select nextval('q_id_seq')"), "1");
        assert_eq!(val(&mut s, "select nextval('q_id_seq')"), "2");
        assert_eq!(val(&mut s, "select currval('q_id_seq')"), "2");
        std::mem::forget(s);
        drop(engine);
    }
    let engine = Engine::open(&dir).unwrap();
    let mut s = Session::new(engine);
    assert_eq!(val(&mut s, "select nextval('q_id_seq')"), "3");
    drop(s);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn concurrent_commits_are_all_durable() {
    let dir = tempdir("group");
    {
        let engine = Engine::open(&dir).unwrap();
        let mut s = Session::new(engine.clone());
        exec(&mut s, "create table h (w int, i int)");
        exec(&mut s, "create table c (id int primary key, n int)");
        exec(&mut s, "insert into c values (1, 0)");
        let threads: Vec<_> = (0..4)
            .map(|w| {
                let engine = engine.clone();
                std::thread::spawn(move || {
                    let mut s = Session::new(engine);
                    for i in 0..50 {
                        exec(&mut s, &format!("insert into h values ({w}, {i})"));
                        exec(&mut s, "begin; update c set n = n + 1 where id = 1; commit");
                        // readers run alongside the writers
                        let n: i64 = val(&mut s, "select n from c where id = 1").parse().unwrap();
                        assert!(n >= 1);
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        std::mem::forget(s);
        drop(engine);
    }
    let engine = Engine::open(&dir).unwrap();
    let mut s = Session::new(engine);
    assert_eq!(val(&mut s, "select count(*) from h"), "200");
    assert_eq!(val(&mut s, "select n from c"), "200");
    assert_eq!(flat(&mut s, "select w, count(*) from h group by w order by w"), vec!["0|50", "1|50", "2|50", "3|50"]);
    drop(s);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn integer_expression_fast_path_keeps_null_and_error_rules() {
    let mut s = session();
    exec(&mut s, "create table x (id int primary key, n int, b bigint)");
    exec(&mut s, "insert into x values (1, 5, 10), (2, null, 20), (3, -7, null), (4, 2147483647, 9223372036854775807)");
    assert_eq!(val(&mut s, "select count(*) from x where id < 4 and n + 1 > 0"), "1");
    assert_eq!(val(&mut s, "select count(*) from x where id < 4 and not (n > 0)"), "1");
    assert_eq!(val(&mut s, "select count(*) from x where n > 0 or n is null"), "3");
    assert_eq!(val(&mut s, "select count(*) from x where id < 4 and n % 2 = 1 and b > 0"), "1");
    assert_eq!(val(&mut s, "select count(*) from x where id < 4 and n % 2 = -1"), "1");
    assert_eq!(flat(&mut s, "select id, n * 2 - b from x where id < 4 order by id"), vec!["1|0", "2|NULL", "3|NULL"]);
    assert_eq!(err(&mut s, "select count(*) from x where n % (id - 1) = 0").code, "22012");
    assert_eq!(err(&mut s, "select n + 1 from x where id = 4").code, "22003");
    assert_eq!(err(&mut s, "select count(*) from x where b * 2 > 0").code, "22003");
}

#[test]
fn integer_sort_is_stable_with_nulls_and_direction() {
    let mut s = session();
    exec(&mut s, "create table y (id int primary key, k int)");
    let rows: Vec<String> = (0..300)
        .map(|i| if i % 17 == 0 { format!("({i}, null)") } else { format!("({i}, {})", (i * 7919) % 23 - 11) })
        .collect();
    exec(&mut s, &format!("insert into y values {}", rows.join(",")));
    for dir in ["", " desc", " nulls first", " desc nulls last"] {
        // equal keys keep their input (id) order
        let got = flat(&mut s, &format!("select id, k from y order by k{dir}"));
        let want = flat(&mut s, &format!("select id, k from y order by k{dir}, id"));
        assert_eq!(got, want, "order by k{dir}");
    }
    assert_eq!(flat(&mut s, "select k from y order by k limit 2"), vec!["-11", "-11"]);
    assert_eq!(flat(&mut s, "select k from y order by k desc limit 1"), vec!["NULL"]);
    // mixed key types fall back to the general comparison
    assert_eq!(flat(&mut s, "select v from (values (2.5), (1), (null), (2)) t(v) order by v"), vec!["1", "2", "2.5", "NULL"]);
}

#[test]
fn radix_sort_over_wide_bigint_keys() {
    let mut s = session();
    exec(&mut s, "create table w (id int primary key, k bigint)");
    let mut x: u64 = 99;
    let rows: Vec<String> = (0..2000)
        .map(|i| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            match i % 9 {
                0 => format!("({i}, null)"),
                // repeated keys on every byte pass, including the extremes
                1 => format!("({i}, {})", [i64::MIN, i64::MAX, -1, 0, 1 << 40][(i / 9) % 5]),
                _ => format!("({i}, {})", x as i64 >> (i % 50)),
            }
        })
        .collect();
    exec(&mut s, &format!("insert into w values {}", rows.join(",")));
    for dir in ["", " desc", " nulls first", " desc nulls last"] {
        // through a projection (owned rows) and without one
        for cols in ["id, k", "*"] {
            let got = flat(&mut s, &format!("select {cols} from w order by k{dir}"));
            let want = flat(&mut s, &format!("select {cols} from w order by k{dir}, id"));
            assert_eq!(got, want, "select {cols} order by k{dir}");
        }
    }
}

#[test]
fn numeric_arithmetic_beyond_the_fast_path() {
    let mut s = session();
    // 36-digit operands use i128; larger ones and overflowing results fall back
    let big = "9".repeat(36);
    assert_eq!(val(&mut s, &format!("select {big} + 1")), format!("1{}", "0".repeat(36)));
    assert_eq!(val(&mut s, &format!("select -{big} - {big}")), format!("-1{}8", "9".repeat(35)));
    assert_eq!(val(&mut s, &format!("select {big} * {big}")), format!("{}8{}1", "9".repeat(35), "0".repeat(35)));
    assert_eq!(val(&mut s, &format!("select {big}.5::numeric(40,0)")), format!("1{}", "0".repeat(36)));
    assert_eq!(val(&mut s, "select 0.000000000000000000000000000000000000000049::numeric(5,2)"), "0.00");
    assert_eq!(val(&mut s, "select round(-2.5), round(2.45, 1), trunc(-2.59, 1), round(1234.5, -2)"), "-3");
    assert_eq!(flat(&mut s, "select round(2.45, 1), trunc(-2.59, 1), round(1250, -2), round(-0.004, 2)"), vec!["2.5|-2.5|1300|0.00"]);
    assert_eq!(flat(&mut s, "select 1.10 = 1.1, 0.1 + 0.20, 12.345 * -0.1, 2.5 > 2.49"), vec!["t|0.30|-1.2345|t"]);
}

#[test]
fn update_unique_checks_and_scan_order() {
    let mut s = session();
    exec(&mut s, "create table u (id int primary key, code text unique, v int)");
    exec(&mut s, "insert into u values (1, 'a', 0), (2, 'b', 0), (3, 'c', 0)");
    // keys unchanged: no false duplicate
    assert_eq!(run(&mut s, "update u set v = v + 1").tag, "UPDATE 3");
    assert_eq!(run(&mut s, "update u set id = id, code = code where id = 2").tag, "UPDATE 1");
    // changed keys are still checked
    assert_eq!(err(&mut s, "update u set id = 3 where id = 2").code, "23505");
    assert_eq!(err(&mut s, "update u set code = 'a' where id = 3").code, "23505");
    assert_eq!(run(&mut s, "update u set id = id + 10").tag, "UPDATE 3");
    assert_eq!(flat(&mut s, "select id, code, v from u order by id"), vec!["11|a|1", "12|b|1", "13|c|1"]);
    // an updated row moves to the end of the heap, deleted rows disappear
    exec(&mut s, "update u set v = 5 where id = 11");
    exec(&mut s, "delete from u where id = 12");
    assert_eq!(flat(&mut s, "select id from u"), vec!["13", "11"]);
    exec(&mut s, "begin");
    exec(&mut s, "delete from u");
    exec(&mut s, "insert into u values (20, 'z', 0)");
    assert_eq!(flat(&mut s, "select id from u"), vec!["20"]);
    exec(&mut s, "rollback");
    assert_eq!(flat(&mut s, "select id from u"), vec!["13", "11"]);
}

fn big_table(s: &mut Session) {
    exec(s, "create table r (id int primary key, k bigint, v int, s text)");
    exec(s, "create index r_k on r (k)");
    let rows: Vec<String> = (1..=5000)
        .map(|i| {
            let k = if i % 50 == 0 { "null".to_string() } else { (i * 3).to_string() };
            format!("({i}, {k}, {}, 'x{}')", i % 13, i % 20)
        })
        .collect();
    exec(s, &format!("insert into r values {}", rows.join(",")));
}

#[test]
fn index_range_scans_match_seq_scans() {
    let mut s = session();
    big_table(&mut s);
    // `id + 0` / `k + 0` hide the column from the index planner
    for cond in [
        "id between 100 and 200",
        "id >= 4990",
        "3 > id",
        "id < 10 and id > 5",
        "id between 200 and 100",
        "id < null",
        "id in (5, 3, 3, null, 9999999999, 1, -7)",
        "id in (1, 2.5, 3)",
        "id < 4.5 and id > 1",
        "id between -5 and 2",
        "id <= -2147483649",
        "k between 30 and 60",
        "k in (3, 6, 150, null)",
        "k < 9999999999 and k > 14900",
        "id between 10 and 20 and v % 2 = 0",
    ] {
        let seq = cond.replace("id", "id + 0").replace("k ", "k + 0 ");
        let want = flat(&mut s, &format!("select id, k, v from r where {seq}"));
        let got = flat(&mut s, &format!("select id, k, v from r where {cond}"));
        assert_eq!(got, want, "{cond}");
    }
    let plan = flat(&mut s, "explain select id from r where id between 1 and 5").join("\n");
    assert!(plan.contains("Index Scan using r_pkey"), "{plan}");
    let plan = flat(&mut s, "explain select id from r where id in (1, 2)").join("\n");
    assert!(plan.contains("Index Scan using r_pkey"), "{plan}");
    // a wide range keeps the (parallel) sequential scan
    let plan = flat(&mut s, "explain select id from r where id > 10").join("\n");
    assert!(plan.contains("Seq Scan"), "{plan}");

    // DML through the range scan, and visibility of new versions
    exec(&mut s, "update r set v = 100 where id between 10 and 20");
    exec(&mut s, "delete from r where id in (11, 12, 13)");
    assert_eq!(flat(&mut s, "select count(*), sum(v) from r where id between 8 and 22"), vec!["12|834"]);
    exec(&mut s, "begin");
    exec(&mut s, "update r set id = id + 10000 where id < 5");
    assert_eq!(flat(&mut s, "select id from r where id between 10001 and 10010"), vec!["10001", "10002", "10003", "10004"]);
    assert_eq!(flat(&mut s, "select id from r where id between 1 and 5"), vec!["5"]);
    exec(&mut s, "rollback");
    assert_eq!(flat(&mut s, "select id from r where id between 1 and 5"), vec!["1", "2", "3", "4", "5"]);
}

#[test]
fn hashed_in_subquery_matches_linear() {
    let mut s = session();
    big_table(&mut s);
    // `= any` / `<> all` take the linear path and are equivalent to IN / NOT IN
    for (lhs, sub) in [
        ("v", "select id from r where id < 20"),
        ("v", "select k::int from r where id < 101"),
        ("v", "select id from r where id < 0"),
        ("v::numeric", "select id::numeric / 2 from r where id < 40"),
        ("s", "select 'x' || id from r where id < 15"),
        ("v + 0.5", "select id + 0.5 from r where id < 15"),
        ("v::float8", "select id::float8 from r where id < 15"),
        ("null::int", "select id from r where id < 15"),
        ("k", "select k from r where id between 40 and 60"),
    ] {
        let q = |w: &str| format!("select count(*), count(nullif(true, ({w}) is null)), sum(id) from r where ({w}) is not false");
        let got_in = flat(&mut s, &q(&format!("{lhs} in ({sub})")));
        let want_in = flat(&mut s, &q(&format!("{lhs} = any ({sub})")));
        assert_eq!(got_in, want_in, "{lhs} in ({sub})");
        let got_not = flat(&mut s, &q(&format!("{lhs} not in ({sub})")));
        let want_not = flat(&mut s, &q(&format!("{lhs} <> all ({sub})")));
        assert_eq!(got_not, want_not, "{lhs} not in ({sub})");
    }
}
