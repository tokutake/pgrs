//! Tests for behaviour added while matching PostgreSQL's output exactly:
//! error positions, numeric precision, column naming, unknown-literal
//! resolution, recursive CTEs and hash-aggregate output order.

mod common;
use common::*;

fn setup() -> pgrs::engine::Session {
    let mut s = session();
    exec(
        &mut s,
        "create table emp (id int primary key, name text not null, dept text, salary numeric);
         insert into emp values (1, 'alice', 'eng', 120), (2, 'bob', 'eng', 100), (3, 'carol', 'sales', 90),
                                (4, 'dave', 'sales', 85), (5, 'erin', null, 70)",
    );
    s
}

#[test]
fn error_positions_are_byte_offsets_of_the_offending_token() {
    let mut s = setup();
    let sql = "select nope from emp";
    assert_eq!(err(&mut s, sql).position, Some(7));
    let sql = "select * from emp where name + 1 > 0";
    assert_eq!(err(&mut s, sql).position, Some(sql.find('+').unwrap()));
    let sql = "insert into emp (id, name) values (1, 'a', 3)";
    assert_eq!(err(&mut s, sql).position, Some(sql.find("3)").unwrap()));
    let sql = "select 'abc'::int";
    assert_eq!(err(&mut s, sql).position, Some(7));
    let sql = "select 1 union select 1, 2";
    assert_eq!(err(&mut s, sql).position, Some(22));
    // runtime errors carry no position
    assert_eq!(err(&mut s, "select 1 / 0").position, None);
}

#[test]
fn numeric_is_exact() {
    let mut s = session();
    assert_eq!(val(&mut s, "select 0.1 + 0.2 = 0.3"), "t");
    assert_eq!(val(&mut s, "select 1 / 3.0"), "0.33333333333333333333");
    assert_eq!(val(&mut s, "select 22::numeric / 7 * 7"), "22.0000000000000003");
    assert_eq!(val(&mut s, "select 12345678901234567890::numeric + 1"), "12345678901234567891");
    assert_eq!(val(&mut s, "select 2 ^ 0.5"), "1.4142135623730950");
    assert_eq!(val(&mut s, "select sqrt(2.0)"), "1.414213562373095");
    assert_eq!(val(&mut s, "select round(2.5), round(-2.5)"), "3");
    assert_eq!(val(&mut s, "select 2.5::float8::int"), "2");
    assert_eq!(val(&mut s, "select 1.005::numeric(4,2)"), "1.01");
    assert_eq!(err(&mut s, "select 123.4::numeric(3,1)").message, "numeric field overflow");
}

#[test]
fn column_names_follow_figure_colname() {
    let mut s = setup();
    let r = run(&mut s, "select 1::int, 'a'::text, id::text, (id + 1)::bigint, case when true then 'x' else name end, case when true then 1 end from emp");
    let names: Vec<String> = r.columns.unwrap().into_iter().map(|c| c.0).collect();
    assert_eq!(names, ["int4", "text", "id", "int8", "name", "case"]);
    let r = run(&mut s, "select count(*) filter (where id > 1) from emp");
    assert_eq!(r.columns.unwrap()[0].0, "count");
}

#[test]
fn unknown_literals_resolve_from_context() {
    let mut s = session();
    assert_eq!(flat(&mut s, "select null union select 1 order by 1"), ["1", "NULL"]);
    assert_eq!(err(&mut s, "select 1 union select 'x'").message, "invalid input syntax for type integer: \"x\"");
    exec(&mut s, "create table t (n int)");
    exec(&mut s, "insert into t select '5'");
    assert_eq!(val(&mut s, "select n + 1 from t"), "6");
}

#[test]
fn recursive_cte() {
    let mut s = session();
    assert_eq!(
        flat(&mut s, "with recursive r(n) as (select 1 union all select n + 1 from r where n < 4) select * from r"),
        ["1", "2", "3", "4"]
    );
    assert_eq!(val(&mut s, "with recursive r(n) as (select 1 union select n % 3 + 1 from r) select count(*) from r"), "3");
}

#[test]
fn aggregate_filter_and_hash_order() {
    let mut s = setup();
    // same order PostgreSQL's HashAggregate produces for this data
    assert_eq!(
        flat(&mut s, "select dept, sum(salary) filter (where id > 1) from emp group by dept"),
        ["NULL|70", "eng|100", "sales|175"]
    );
}

#[test]
fn hints_and_details() {
    let mut s = setup();
    let e = err(&mut s, "select nme from emp");
    assert_eq!(e.hint.as_deref(), Some("Perhaps you meant to reference the column \"emp.name\"."));
    let e = err(&mut s, "select emp.name from emp e");
    assert_eq!(e.message, "invalid reference to FROM-clause entry for table \"emp\"");
    let e = err(&mut s, "insert into emp values (9, null)");
    assert_eq!(e.detail.as_deref(), Some("Failing row contains (9, null, null, null)."));
}
