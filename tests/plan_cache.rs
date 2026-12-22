//! The per-session statement and plan cache: running the same query string
//! again reuses its parse and SELECT plan, and must give the same results
//! as planning it afresh, whatever changed in between (DDL by this or other
//! sessions, data, parameters, replicated changes).
mod common;
use common::*;
use pgrs::engine::{Engine, Session};
use pgrs::types::Value;

#[test]
fn select_star_follows_ddl() {
    let e = Engine::in_memory();
    let mut s = Session::new(e.clone());
    exec(&mut s, "create table t (a int primary key, b text)");
    exec(&mut s, "insert into t values (1, 'x')");
    let q = "select * from t where a = 1";
    assert_eq!(flat(&mut s, q), ["1|x"]);
    assert_eq!(flat(&mut s, q), ["1|x"]);
    exec(&mut s, "alter table t add column c int default 7");
    assert_eq!(flat(&mut s, q), ["1|x|7"]);
    exec(&mut s, "alter table t drop column b");
    assert_eq!(flat(&mut s, q), ["1|7"]);
    // DDL from another session invalidates this session's plans too
    let mut other = Session::new(e);
    exec(&mut other, "drop table t");
    exec(&mut other, "create table t (z text, a int)");
    exec(&mut other, "insert into t values ('new', 1)");
    assert_eq!(flat(&mut s, q), ["new|1"]);
    exec(&mut other, "drop table t");
    assert_eq!(err(&mut s, q).code, "42P01");
}

#[test]
fn new_index_and_data_changes() {
    let mut s = session();
    exec(&mut s, "create table t (a int, b int)");
    exec(&mut s, "insert into t select g, g % 10 from generate_series(1, 5000) g");
    let eq = "select a from t where b = 3 and a < 40 order by a";
    let range = "select count(*) from t where a between 100 and 200";
    assert_eq!(flat(&mut s, eq), ["3", "13", "23", "33"]);
    assert_eq!(val(&mut s, range), "101");
    exec(&mut s, "create index t_b on t (b)");
    exec(&mut s, "create index t_a on t (a)");
    assert_eq!(flat(&mut s, eq), ["3", "13", "23", "33"]);
    assert_eq!(val(&mut s, range), "101");
    exec(&mut s, "delete from t where a in (13, 150)");
    exec(&mut s, "insert into t values (199, 3), (1, 3)");
    assert_eq!(flat(&mut s, eq), ["1", "3", "23", "33"]);
    assert_eq!(val(&mut s, range), "101");
    exec(&mut s, "drop index t_b");
    assert_eq!(flat(&mut s, eq), ["1", "3", "23", "33"]);
}

#[test]
fn subqueries_and_catalog_views_are_not_stale() {
    let mut s = session();
    exec(&mut s, "create table t (a int)");
    let sub = "select (select count(*) from t), exists (select 1 from t where a = 5), 5 in (select a from t)";
    assert_eq!(flat(&mut s, sub), ["0|f|f"]);
    exec(&mut s, "insert into t values (5)");
    assert_eq!(flat(&mut s, sub), ["1|t|t"]);
    let cat = "select count(*) from pg_tables where tablename like 'pc_%'";
    assert_eq!(val(&mut s, cat), "0");
    exec(&mut s, "create table pc_x (a int)");
    assert_eq!(val(&mut s, cat), "1");
}

#[test]
fn transaction_blocks_and_rollback() {
    let mut s = session();
    exec(&mut s, "create table t (a int)");
    exec(&mut s, "insert into t values (1)");
    let q = "select * from t";
    assert_eq!(flat(&mut s, q), ["1"]);
    exec(&mut s, "begin");
    assert_eq!(flat(&mut s, q), ["1"]);
    exec(&mut s, "alter table t add column b int default 2");
    assert_eq!(flat(&mut s, q), ["1|2"]);
    exec(&mut s, "rollback");
    assert_eq!(flat(&mut s, q), ["1"]);
    exec(&mut s, "begin");
    exec(&mut s, "savepoint p");
    exec(&mut s, "alter table t add column c text default 'c'");
    assert_eq!(flat(&mut s, q), ["1|c"]);
    exec(&mut s, "rollback to p");
    assert_eq!(flat(&mut s, q), ["1"]);
    exec(&mut s, "commit");
    // several statements in one string share one cache entry
    let multi = "select count(*) from t; select max(a) from t";
    for _ in 0..3 {
        let r = s.execute(multi);
        assert_eq!(r.len(), 2);
        assert!(r.iter().all(|r| r.is_ok()));
    }
}

#[test]
fn prepared_statements_reuse_plans() {
    let mut s = session();
    exec(&mut s, "create table t (a int primary key, b text)");
    exec(&mut s, "insert into t select g, 'v' || g from generate_series(1, 100) g");
    let sql = "select b from t where a = $1";
    let stmt = s.prepare(sql, true).unwrap();
    let cols = s.describe_prepared(sql, &stmt, 1).unwrap().unwrap();
    assert_eq!(cols[0].0, "b");
    for i in [1, 50, 100, 101] {
        let r = s.run_prepared(sql, &stmt, &[Value::Text(i.to_string())]).unwrap();
        let got: Vec<String> = r.rows.iter().map(|r| r[0].to_text()).collect();
        let want: Vec<String> = if i <= 100 { vec![format!("v{i}")] } else { vec![] };
        assert_eq!(got, want);
    }
    // the same text parsed again is the same statement
    let again = s.prepare(sql, true).unwrap();
    assert!(std::sync::Arc::ptr_eq(&stmt, &again));
    // a schema change between Describe and Execute
    exec(&mut s, "alter table t rename column b to c");
    let cols = s.describe_prepared(sql, &stmt, 1);
    assert_eq!(cols.unwrap_err().code, "42703");
    exec(&mut s, "alter table t add column b int default 0");
    let cols = s.describe_prepared(sql, &stmt, 1).unwrap().unwrap();
    assert_eq!(cols[0].1, pgrs::types::DataType::Int4);
    let r = s.run_prepared(sql, &stmt, &[Value::Text("3".into())]).unwrap();
    assert_eq!(r.rows[0][0].to_text(), "0");
    // multiple commands cannot be prepared
    assert_eq!(s.prepare("select 1; select 2", true).unwrap_err().code, "42601");
}

#[test]
fn many_distinct_strings_stay_correct() {
    let mut s = session();
    exec(&mut s, "create table t (a int primary key)");
    exec(&mut s, "insert into t select generate_series(1, 2000)");
    for round in 0..2 {
        for i in 1..=1000 {
            assert_eq!(val(&mut s, &format!("select a + {round} from t where a = {i}")), (i + round).to_string());
        }
    }
}

#[test]
fn replica_plans_follow_replicated_ddl() {
    let dir = std::env::temp_dir().join(format!("pgrs-plancache-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let store = pgrs::storage::blob::open_store(dir.to_str().unwrap()).unwrap();
    let primary = Engine::open_store(store.clone()).unwrap();
    let mut p = Session::new(primary.clone());
    exec(&mut p, "create table t (a int primary key, b int)");
    exec(&mut p, "insert into t values (1, 10)");
    let replica = Engine::open_replica(store, None).unwrap();
    let mut r = Session::new(replica.clone());
    let q = "select * from t where a = 1";
    assert_eq!(flat(&mut r, q), ["1|10"]);
    assert_eq!(flat(&mut r, q), ["1|10"]);
    exec(&mut p, "update t set b = 11 where a = 1");
    replica.refresh().unwrap();
    assert_eq!(flat(&mut r, q), ["1|11"]);
    exec(&mut p, "alter table t add column c text default 'c'");
    replica.refresh().unwrap();
    assert_eq!(flat(&mut r, q), ["1|11|c"]);
    exec(&mut p, "drop table t");
    exec(&mut p, "create table t (a int, z int)");
    exec(&mut p, "insert into t values (1, 99)");
    primary.checkpoint().unwrap();
    exec(&mut p, "insert into t values (2, 98)");
    replica.refresh().unwrap();
    assert_eq!(flat(&mut r, q), ["1|99"]);
    drop(p);
    drop(r);
    let _ = std::fs::remove_dir_all(&dir);
}
