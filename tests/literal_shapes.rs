//! Queries with their values written into the SQL text (psycopg2, PHP PDO,
//! JDBC `Statement`, Go's simple protocol) are planned once per shape and
//! run with their constants as parameters. Every such query must give
//! exactly what planning its own text gives: the same columns, types, rows,
//! order, tag and errors, whatever the constants mean (values, positions,
//! types) and whatever changed in between.
mod common;
use common::*;
use pgrs::engine::{Engine, QueryResult, Session};
use pgrs::error::Result;
use std::sync::Arc;

fn outcome(r: Result<QueryResult>) -> String {
    match r {
        Ok(r) => {
            let types: Vec<_> = r.columns.clone().unwrap_or_default().into_iter().map(|c| c.1).collect();
            let rows: Vec<String> = r
                .rows
                .iter()
                .map(|row| row.iter().enumerate().map(|(i, v)| if v.is_null() { "NULL".into() } else { v.to_text_typed(types[i]) }).collect::<Vec<_>>().join("|"))
                .collect();
            format!("{:?} {} {:?}", r.columns, r.tag, rows)
        }
        Err(e) => format!("ERROR {} {} at {:?}", e.code, e.message, e.position),
    }
}

/// Run `sql` in the long-lived session and in a new session (which plans
/// it from its text), and compare.
fn same(e: &Arc<Engine>, s: &mut Session, sql: &str) {
    let mut fresh = Session::new(e.clone());
    let want: Vec<String> = fresh.execute(sql).into_iter().map(outcome).collect();
    let got: Vec<String> = s.execute(sql).into_iter().map(outcome).collect();
    assert_eq!(got, want, "{sql}");
}

fn setup(s: &mut Session) {
    exec(s, "create table t (id int primary key, k int, name text, v varchar(10), n numeric(10,2), d date, ts timestamp, big bigint, j jsonb, arr int[])");
    exec(s, "create index t_k on t (k)");
    exec(
        s,
        "insert into t select g, g % 10, 'user' || g, 'v' || g, g * 1.25, date '2024-01-01' + g % 28, timestamp '2024-01-01' + g * interval '1 hour', \
         5000000000 + g, ('{\"a\":' || g || '}')::jsonb, array[g, g + 1] from generate_series(1, 200) g",
    );
    exec(s, "create table c (id int, c char(5))");
    exec(s, "insert into c values (1, 'ab'), (2, 'abc'), (3, 'x')");
}

const TEMPLATES: &[&str] = &[
    "select * from t where id = {i}",
    "select name, v from t where name = 'user{i}'",
    "select id from t where k in ({i}, {j}, 3) and id < 60 order by id",
    "select id, name from t where id > {i} order by 1 limit 5",
    "select k, count(*) from t where id < {i} group by 1 order by 1",
    "select k, count(*) from t where id < {i} group by k order by 2 desc, 1 limit 3",
    "select k % 3, count(*) from t where id < {i} group by k % 3 order by 1",
    "select distinct on (k) k, id from t where id > {i} order by k, id desc",
    "select id from t where d = '2024-01-{dd}' order by id",
    "select count(*) from t where ts > '2024-01-02 10:00' and id < {i}",
    "select 'x{i}' as a, {i} as b, {i}::text || 'y', '{i}'",
    "select {i} + {j}, {i} / 3, -{i}, {i} % 7",
    "select {big}, {big} + 1",
    "select id from t where big = {big}",
    "select id from t where n = {i}",
    "select id from t where n > '{i}.5' order by id limit 3",
    "select id from t where v = 'v{i}'",
    "select id from t where name like 'user{i}%' order by id",
    "select count(*) from t where id between {i} and {j}",
    "select extract('year' from d), date_part('day', d) from t where id = {i}",
    "select coalesce(null, 'z{i}'), nullif({i}, 3)",
    "select case when id > {i} then 'a' else 'b' end from t where id < 5 order by id",
    "select id from t where id = '{i}'",
    "select id from t where id = 'abc{i}'",
    "select 1 / ({i} - {i})",
    "select j->>'a' from t where j @> '{\"a\":{i}}'",
    "select arr[1], arr[{one}] from t where id = {i}",
    "select * from (select id, name from t where k = {k}) s where id < {i} order by id",
    "select id from t where id in (select id from t where k = {k}) and id < 50 order by id",
    "select id from t t1 where exists (select 1 from t t2 where t2.k = t1.k and t2.id = {i}) order by id limit 3",
    "select name || 'x' from t where id = {i} union select 'q{i}' order by 1",
    "select id, row_number() over (order by id desc) from t where id <= {k} order by id",
    "select string_agg(name, ',' order by id) from t where id < {k}",
    "select substring(name from 2 for {k}) from t where id = {i}",
    "select id from t order by id offset {k} limit 2",
    "select {i} where false",
    "select generate_series(1, {k})",
    "select g from generate_series(1, {k}) g",
    "select date '2024-01-01' + {k}, interval '1 day' * {k}",
    "select now() > '2000-01-01', {i}",
    "select id from t where ts::date = '2024-01-{dd}' order by id limit 2",
    "select length('hello{i}'), upper('x{i}'), 'a' || {i}",
    "select max(id) from t where name > 'user{i}'",
    "select id from t where k = {k} order by name desc limit 2",
    "select id from c where c = 'ab' or id = {k}",
    "select id from c where c = 'ab   ' or c = 'x{i}'",
    "select c || '|' from c where id < {k} order by id",
    "select '{i}'::int + 1, '{i}'::numeric / 4",
    "select {i}::bigint, {i}::smallint, {i}::numeric(6,1)",
    "select id from t where id = {i} or id = {j} order by id",
    "select id from t where id in ({i}) and k = {k}",
    "select 'abc' = 'abc ', 'abc{k}' < 'abd'",
    "select id from t where name in ('user{i}', 'user{j}') order by id",
    "select {i} = any(arr), arr || {i} from t where id = {i}",
    "select to_char(d, 'YYYY-MM'), date_trunc('month', ts) from t where id = {i}",
    "select round(n, {one}), n * {k} from t where id = {i}",
    "select id from t where k = {k} and id > {i} order by id desc limit 1",
    "select count(*) filter (where k = {k}) from t",
    "with x as (select id from t where k = {k}) select count(*) from x where id > {i}",
    "select (select name from t where id = {i}), {j}",
    "select id from t where name = 'user{i}' for update",
    "select id from t where id = {i};",
];

const VALUES: &[i64] = &[1, 2, 3, 7, 50, 150, 199, 0, -1, 12];

fn instantiate(t: &str, i: i64) -> String {
    let k = i.rem_euclid(10) + 1;
    t.replace("{i}", &i.to_string())
        .replace("{j}", &(i + 5).to_string())
        .replace("{k}", &k.to_string())
        .replace("{dd}", &format!("{:02}", i.rem_euclid(28) + 1))
        .replace("{big}", &(5000000000 + i).to_string())
        .replace("{one}", &(1 + i.rem_euclid(2)).to_string())
}

#[test]
fn shapes_give_the_text_plans_results() {
    let e = Engine::in_memory();
    let mut s = Session::new(e.clone());
    setup(&mut s);
    let mut shaped = Vec::new();
    for t in TEMPLATES {
        let r0 = s.shape_runs();
        for &i in VALUES {
            same(&e, &mut s, &instantiate(t, i));
        }
        if s.shape_runs() - r0 >= VALUES.len() as u64 - 3 {
            shaped.push(*t);
        }
    }
    // the common forms are kept after their second query (a range on an
    // index or a subquery is planned from the values each time, as before)
    for t in [
        "select * from t where id = {i}",
        "select name, v from t where name = 'user{i}'",
        "select id from t where k in ({i}, {j}, 3) and id < 60 order by id",
        "select id from t where name like 'user{i}%' order by id",
        "select id from t where k = {k} order by name desc limit 2",
        "select {i}::bigint, {i}::smallint, {i}::numeric(6,1)",
        "select id from t where id = {i};",
    ] {
        assert!(shaped.contains(&t), "not kept: {t}");
    }
    assert!(shaped.len() > TEMPLATES.len() / 2, "kept {} of {}", shaped.len(), TEMPLATES.len());
    // interleaved: every template once per value
    for &i in VALUES.iter().rev() {
        for t in TEMPLATES {
            same(&e, &mut s, &instantiate(t, i));
        }
    }
}

#[test]
fn shapes_follow_catalog_changes() {
    let e = Engine::in_memory();
    let mut s = Session::new(e.clone());
    setup(&mut s);
    let qs = [
        "select * from t where id = {i}",
        "select id from t where k in ({i}, {j}) and id < 60 order by id",
        "select name from t where name = 'user{i}'",
        "select k + {k} from t where id = {i}",
    ];
    let round = |s: &mut Session| {
        for q in qs {
            for &i in &VALUES[..5] {
                same(&e, s, &instantiate(q, i));
            }
        }
    };
    round(&mut s);
    let before = s.shape_runs();
    assert!(before > 0);
    let mut other = Session::new(e.clone());
    exec(&mut other, "alter table t add column z int default 4");
    round(&mut s);
    exec(&mut other, "drop index t_k");
    round(&mut s);
    exec(&mut other, "alter table t drop column name");
    exec(&mut other, "alter table t add column name text default 'n'");
    round(&mut s);
    exec(&mut other, "drop table t");
    exec(&mut other, "create table t (id text, k text, name text)");
    exec(&mut other, "insert into t values ('1', '2', 'user1'), ('7', 'x', 'user7')");
    round(&mut s);
    assert!(s.shape_runs() > before);
}

#[test]
fn shapes_in_transactions() {
    let e = Engine::in_memory();
    let mut s = Session::new(e.clone());
    setup(&mut s);
    exec(&mut s, "begin");
    for &i in VALUES {
        exec(&mut s, &format!("update t set name = 'changed{i}' where id = {}", i.rem_euclid(200) + 1));
        same_in_tx(&mut s, i);
    }
    // a failed statement aborts the block as it does from the text
    assert_eq!(err(&mut s, "select id from t where id = 'oops'").code, "22P02");
    assert_eq!(err(&mut s, "select id from t where id = 5").code, "25P02");
    exec(&mut s, "rollback");
    assert_eq!(val(&mut s, "select name from t where id = 8"), "user8");
    assert_eq!(val(&mut s, "select name from t where id = 9"), "user9");
}

/// Inside a transaction a new session cannot see the changes: compare with
/// the expected value instead.
fn same_in_tx(s: &mut Session, i: i64) {
    let id = i.rem_euclid(200) + 1;
    assert_eq!(val(s, &format!("select name from t where id = {id}")), format!("changed{i}"));
}
