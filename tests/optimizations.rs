//! Results of the executor fast paths (fused scan, top-N sort, value hash
//! keys, byte-wise LIKE) must match the general code paths.

mod common;
use common::*;

fn setup() -> pgrs::engine::Session {
    let mut s = session();
    run(&mut s, "create table t (id int primary key, g int, f float8, n numeric, s text)");
    run(
        &mut s,
        "insert into t values (1, 1, 1.0, 1.00, 'abc'), (2, 1, 1.5, 1.50, 'a_c'), (3, 2, 2.0, 2, 'a%c'), \
         (4, 2, null, null, null), (5, 3, -0.0, 0.000, 'äbc'), (6, 3, 3.0, 3.10, 'ABC'), (8, null, 1.0, 1, 'abc')",
    );
    s
}

fn col(r: Vec<Vec<String>>) -> Vec<String> {
    r.into_iter().map(|mut x| x.remove(0)).collect()
}

#[test]
fn top_n_keeps_stable_order_of_ties() {
    let mut s = setup();
    // ties on g keep scan order, exactly like a full stable sort
    assert_eq!(col(rows(&mut s, "select id from t order by g limit 3")), ["1", "2", "3"]);
    assert_eq!(col(rows(&mut s, "select id from t order by g desc nulls last limit 2 offset 2")), ["3", "4"]);
    assert_eq!(col(rows(&mut s, "select id from t order by g limit 100 offset 5")), ["6", "8"]);
    assert!(rows(&mut s, "select id from t order by g limit 0").is_empty());
}

#[test]
fn hash_keys_treat_equal_numbers_alike() {
    let mut s = setup();
    // 1 = 1.0 = 1.00 across int, float8 and numeric
    assert_eq!(rows(&mut s, "select count(*) from t a join t b on a.g = b.f"), [["8"]]);
    assert_eq!(rows(&mut s, "select count(distinct n), count(distinct f) from t"), [["5", "5"]]);
    assert_eq!(col(rows(&mut s, "select f from t intersect select n::float8 from t order by 1")), ["0", "1", "1.5", "2", "NULL"]);
    assert_eq!(rows(&mut s, "select count(*) from (select distinct f from t) x"), [["6"]]);
}

#[test]
fn fused_scan_filter_project_aggregate() {
    let mut s = setup();
    assert_eq!(rows(&mut s, "select id * 2, upper(s) from t where g = 1 order by 1"), [["2", "ABC"], ["4", "A_C"]]);
    assert_eq!(rows(&mut s, "select count(*), sum(n) from t where g is not null"), [["6", "7.600"]]);
    // correlated predicate evaluated against the outer row
    assert_eq!(
        col(rows(&mut s, "select id from t a where exists (select 1 from t b where b.g = a.g and b.id <> a.id) order by id")),
        ["1", "2", "3", "4", "5", "6"]
    );
    let e = s.execute("select count(*) from t where 10 / (id - 4) > 1").pop().unwrap().unwrap_err();
    assert_eq!(e.code, "22012");
    // UPDATE/DELETE scans carry tuple ids
    assert_eq!(rows(&mut s, "update t set n = n + 1 where g = 1 returning id"), [["1"], ["2"]]);
    assert_eq!(rows(&mut s, "delete from t where s like 'a%' returning id"), [["3"], ["8"], ["1"], ["2"]]);
}

#[test]
fn sequence_functions_in_filters() {
    let mut s = session();
    run(&mut s, "create table q (id serial primary key, v int)");
    run(&mut s, "insert into q (v) values (10), (20), (30), (40)");
    assert_eq!(col(rows(&mut s, "select v from q where nextval('q_id_seq') % 2 = 0 order by v")), ["20", "40"]);
    assert_eq!(rows(&mut s, "select currval('q_id_seq')"), [["8"]]);
}

#[test]
fn like_ascii_and_unicode() {
    let mut s = setup();
    assert_eq!(col(rows(&mut s, "select id from t where s like '_bc' order by id")), ["1", "5", "8"]);
    assert_eq!(col(rows(&mut s, "select id from t where s like 'a\\%c'")), ["3"]);
    assert_eq!(col(rows(&mut s, "select id from t where s ilike 'abc' order by id")), ["1", "6", "8"]);
    let e = s.execute("select id from t where s like 'a\\'").pop().unwrap().unwrap_err();
    assert_eq!(e.code, "22025");
}
