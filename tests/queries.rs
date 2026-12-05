//! End-to-end SQL tests written for pgrs (independent of PostgreSQL's own
//! regression suite). Expected values follow PostgreSQL 16 behaviour.

mod common;
use common::*;

fn setup() -> pgrs::engine::Session {
    let mut s = session();
    exec(
        &mut s,
        "create table emp (id int primary key, name text not null, dept text, salary numeric, boss int);
         insert into emp values
           (1, 'alice', 'eng', 120, null),
           (2, 'bob', 'eng', 100, 1),
           (3, 'carol', 'sales', 90, 1),
           (4, 'dave', 'sales', 85, 3),
           (5, 'erin', null, 70, 3);
         create table dept (name text primary key, floor int);
         insert into dept values ('eng', 3), ('sales', 1), ('hr', 2);",
    );
    s
}

#[test]
fn literals_and_arithmetic() {
    let mut s = session();
    assert_eq!(val(&mut s, "select 1 + 2 * 3"), "7");
    assert_eq!(val(&mut s, "select 7 / 2"), "3");
    assert_eq!(val(&mut s, "select -7 / 2"), "-3");
    assert_eq!(val(&mut s, "select 7 % 3"), "1");
    assert_eq!(val(&mut s, "select 7.0 / 2"), "3.5000000000000000");
    assert_eq!(val(&mut s, "select 1.5 + 2.25"), "3.75");
    assert_eq!(val(&mut s, "select 2 ^ 10"), "1024");
    assert_eq!(val(&mut s, "select 0.1::float8 + 0.2::float8"), "0.30000000000000004");
    assert_eq!(val(&mut s, "select 1e20::float8"), "1e+20");
    assert_eq!(val(&mut s, "select 'a' || 'b' || 1"), "ab1");
    assert_eq!(val(&mut s, "select null::int + 1"), "NULL");
    assert_eq!(val(&mut s, "select 2147483647::bigint + 1"), "2147483648");
    assert_eq!(err(&mut s, "select 2147483647 + 1").message, "integer out of range");
    assert_eq!(err(&mut s, "select 1 / 0").code, "22012");
    assert_eq!(val(&mut s, "select round(2.5)"), "3");
    assert_eq!(val(&mut s, "select round(3.14159, 2)"), "3.14");
    assert_eq!(val(&mut s, "select 10::numeric / 4"), "2.5000000000000000");
    assert_eq!(val(&mut s, "select 1.10 * 3"), "3.30");
}

#[test]
fn column_naming() {
    let mut s = session();
    let r = run(&mut s, "select 1, 1 as one, 'x', count(*), lower('A'), 2::int8, case when true then 1 end");
    let names: Vec<String> = r.columns.unwrap().into_iter().map(|c| c.0).collect();
    assert_eq!(names, vec!["?column?", "one", "?column?", "count", "lower", "int8", "case"]);
}

#[test]
fn three_valued_logic() {
    let mut s = session();
    assert_eq!(val(&mut s, "select null and false"), "f");
    assert_eq!(val(&mut s, "select null and true"), "NULL");
    assert_eq!(val(&mut s, "select null or true"), "t");
    assert_eq!(val(&mut s, "select not null::bool"), "NULL");
    assert_eq!(val(&mut s, "select 1 in (2, null)"), "NULL");
    assert_eq!(val(&mut s, "select 1 not in (2, 3)"), "t");
    assert_eq!(val(&mut s, "select null is distinct from null"), "f");
    assert_eq!(val(&mut s, "select 1 is distinct from null"), "t");
    assert_eq!(val(&mut s, "select null::bool is unknown"), "t");
    assert_eq!(val(&mut s, "select 5 between 1 and 10"), "t");
    assert_eq!(val(&mut s, "select 5 not between 1 and 4"), "t");
}

#[test]
fn string_functions() {
    let mut s = session();
    assert_eq!(val(&mut s, "select upper('héllo')"), "HÉLLO");
    assert_eq!(val(&mut s, "select length('héllo')"), "5");
    assert_eq!(val(&mut s, "select substring('postgres' from 2 for 3)"), "ost");
    assert_eq!(val(&mut s, "select substr('postgres', 5)"), "gres");
    assert_eq!(val(&mut s, "select position('gre' in 'postgres')"), "5");
    assert_eq!(val(&mut s, "select trim('  x  ')"), "x");
    assert_eq!(val(&mut s, "select trim(both 'x' from 'xxaxx')"), "a");
    assert_eq!(val(&mut s, "select replace('aXbX', 'X', '-')"), "a-b-");
    assert_eq!(val(&mut s, "select lpad('7', 3, '0')"), "007");
    assert_eq!(val(&mut s, "select split_part('a,b,c', ',', 2)"), "b");
    assert_eq!(val(&mut s, "select concat('a', null, 1)"), "a1");
    assert_eq!(val(&mut s, "select concat_ws('-', 'a', null, 'b')"), "a-b");
    assert_eq!(val(&mut s, "select initcap('hello wORLD')"), "Hello World");
    assert_eq!(val(&mut s, "select md5('abc')"), "900150983cd24fb0d6963f7d28e17f72");
    assert_eq!(val(&mut s, "select coalesce(null, null, 3)"), "3");
    assert_eq!(val(&mut s, "select nullif(1, 1)"), "NULL");
    assert_eq!(val(&mut s, "select greatest(1, 5, 3)"), "5");
    assert_eq!(val(&mut s, "select 'abc' like 'a%'"), "t");
    assert_eq!(val(&mut s, "select 'ABC' ilike 'a_c'"), "t");
    assert_eq!(val(&mut s, "select E'a\\tb'"), "a\tb");
    assert_eq!(val(&mut s, "select $$it's$$"), "it's");
}

#[test]
fn casts() {
    let mut s = session();
    assert_eq!(val(&mut s, "select '42'::int + 1"), "43");
    assert_eq!(val(&mut s, "select cast('t' as boolean)"), "t");
    assert_eq!(val(&mut s, "select 3.7::int"), "4");
    assert_eq!(val(&mut s, "select 'abc'::varchar(2)"), "ab");
    assert_eq!(val(&mut s, "select 'ab'::char(4) || '|'"), "ab  |");
    assert_eq!(err(&mut s, "select 'x'::int").message, "invalid input syntax for type integer: \"x\"");
    assert_eq!(val(&mut s, "select pg_typeof(1.5)"), "numeric");
    assert_eq!(val(&mut s, "select pg_typeof(1::int8 + 1)"), "bigint");
}

#[test]
fn select_where_order_limit() {
    let mut s = setup();
    assert_eq!(flat(&mut s, "select name from emp where salary > 88 order by salary desc"), vec!["alice", "bob", "carol"]);
    assert_eq!(flat(&mut s, "select name from emp order by name limit 2 offset 1"), vec!["bob", "carol"]);
    assert_eq!(flat(&mut s, "select dept from emp order by dept nulls first, id limit 2"), vec!["NULL", "eng"]);
    assert_eq!(flat(&mut s, "select dept, name from emp order by 1 desc, 2"), vec!["NULL|erin", "sales|carol", "sales|dave", "eng|alice", "eng|bob"]);
    assert_eq!(flat(&mut s, "select id * 10 as x from emp order by x desc limit 1"), vec!["50"]);
    assert_eq!(flat(&mut s, "select name from emp order by salary * -1 limit 1"), vec!["alice"]);
    assert_eq!(flat(&mut s, "select name from emp where dept is null"), vec!["erin"]);
    assert_eq!(flat(&mut s, "select name from emp where name in ('bob', 'zed') or id = 5 order by 1"), vec!["bob", "erin"]);
    assert_eq!(flat(&mut s, "select distinct dept from emp order by dept"), vec!["eng", "sales", "NULL"]);
    assert_eq!(flat(&mut s, "select name from emp fetch first 1 row only"), vec!["alice"]);
}

#[test]
fn aggregates() {
    let mut s = setup();
    assert_eq!(flat(&mut s, "select count(*), count(dept), sum(salary), min(name), max(salary) from emp"), vec!["5|4|465|alice|120"]);
    assert_eq!(val(&mut s, "select avg(salary) from emp"), "93.0000000000000000");
    assert_eq!(val(&mut s, "select avg(id) from emp"), "3.0000000000000000");
    assert_eq!(val(&mut s, "select sum(id) from emp"), "15");
    assert_eq!(
        flat(&mut s, "select dept, count(*), sum(salary) from emp group by dept order by dept"),
        vec!["eng|2|220", "sales|2|175", "NULL|1|70"]
    );
    assert_eq!(flat(&mut s, "select dept, count(*) c from emp group by 1 having count(*) > 1 order by c, dept"), vec!["eng|2", "sales|2"]);
    assert_eq!(flat(&mut s, "select count(distinct dept) from emp"), vec!["2"]);
    assert_eq!(flat(&mut s, "select string_agg(name, ',') from emp where dept = 'eng'"), vec!["alice,bob"]);
    assert_eq!(flat(&mut s, "select bool_and(salary > 60), bool_or(salary > 110) from emp"), vec!["t|t"]);
    // aggregate over an empty input yields one row
    assert_eq!(flat(&mut s, "select count(*), sum(salary) from emp where false"), vec!["0|NULL"]);
    // but grouped aggregate over empty input yields none
    assert!(flat(&mut s, "select dept, count(*) from emp where false group by dept").is_empty());
    assert_eq!(flat(&mut s, "select upper(dept) d, max(salary) - min(salary) from emp group by upper(dept) order by d"), vec!["ENG|20", "SALES|5", "NULL|0"]);
    let e = err(&mut s, "select name, count(*) from emp");
    assert_eq!(e.code, "42803");
    assert_eq!(e.message, "column \"emp.name\" must appear in the GROUP BY clause or be used in an aggregate function");
    assert_eq!(err(&mut s, "select * from emp where count(*) > 1").code, "42803");
}

#[test]
fn joins() {
    let mut s = setup();
    assert_eq!(
        flat(&mut s, "select e.name, d.floor from emp e join dept d on e.dept = d.name order by e.id"),
        vec!["alice|3", "bob|3", "carol|1", "dave|1"]
    );
    assert_eq!(
        flat(&mut s, "select e.name, d.floor from emp e left join dept d on e.dept = d.name order by e.id"),
        vec!["alice|3", "bob|3", "carol|1", "dave|1", "erin|NULL"]
    );
    assert_eq!(
        flat(&mut s, "select d.name, count(e.id) from emp e right join dept d on e.dept = d.name group by d.name order by d.name"),
        vec!["eng|2", "hr|0", "sales|2"]
    );
    assert_eq!(
        flat(&mut s, "select coalesce(e.name, '-'), coalesce(d.name, '-') from emp e full join dept d on e.dept = d.name where e.id is null or d.name is null order by 1"),
        vec!["-|hr", "erin|-"]
    );
    // self join
    assert_eq!(
        flat(&mut s, "select e.name, b.name from emp e join emp b on e.boss = b.id order by e.id"),
        vec!["bob|alice", "carol|alice", "dave|carol", "erin|carol"]
    );
    // comma join with WHERE condition (pushed into a hash join)
    assert_eq!(flat(&mut s, "select count(*) from emp, dept where emp.dept = dept.name and dept.floor > 1"), vec!["2"]);
    assert_eq!(flat(&mut s, "select count(*) from emp cross join dept"), vec!["15"]);
    // USING merges the column
    let r = run(&mut s, "create table d2 (dept text, label text); insert into d2 values ('eng', 'E'); select * from emp join d2 using (dept)");
    let names: Vec<String> = r.columns.unwrap().into_iter().map(|c| c.0).collect();
    assert_eq!(names, vec!["dept", "id", "name", "salary", "boss", "label"]);
    assert_eq!(r.rows.len(), 2);
    assert_eq!(err(&mut s, "select name from emp, dept").code, "42702");
    // non-equi join
    assert_eq!(flat(&mut s, "select count(*) from emp a join emp b on a.salary < b.salary"), vec!["10"]);
}

#[test]
fn subqueries() {
    let mut s = setup();
    assert_eq!(flat(&mut s, "select name from emp where salary > (select avg(salary) from emp) order by 1"), vec!["alice", "bob"]);
    assert_eq!(flat(&mut s, "select name from emp where dept in (select name from dept where floor = 1) order by 1"), vec!["carol", "dave"]);
    // correlated
    assert_eq!(
        flat(&mut s, "select name from emp e where salary = (select max(salary) from emp x where x.dept = e.dept) order by 1"),
        vec!["alice", "carol"]
    );
    assert_eq!(
        flat(&mut s, "select d.name from dept d where not exists (select 1 from emp e where e.dept = d.name)"),
        vec!["hr"]
    );
    assert_eq!(
        flat(&mut s, "select name, (select count(*) from emp r where r.boss = e.id) from emp e order by id"),
        vec!["alice|2", "bob|0", "carol|2", "dave|0", "erin|0"]
    );
    assert_eq!(flat(&mut s, "select x from (select id * 2 as x from emp) t where x > 6 order by x"), vec!["8", "10"]);
    assert_eq!(flat(&mut s, "select a, b from (values (1, 'x'), (2, 'y')) v(a, b) order by a desc"), vec!["2|y", "1|x"]);
    assert_eq!(flat(&mut s, "select salary > all (select salary from emp where dept = 'sales') from emp where id = 2"), vec!["t"]);
    assert_eq!(flat(&mut s, "select 85 = any (select salary from emp)"), vec!["t"]);
    assert_eq!(err(&mut s, "select (select id from emp)").code, "21000");
    // NOT IN with NULLs returns no rows
    assert!(flat(&mut s, "select 1 where 3 not in (select boss from emp)").is_empty());
    // group by in a correlated subquery referencing an outer grouped column
    assert_eq!(
        flat(&mut s, "select dept, (select count(*) from dept d where d.name = e.dept) from emp e group by dept order by dept"),
        vec!["eng|1", "sales|1", "NULL|0"]
    );
}

#[test]
fn ctes_and_set_operations() {
    let mut s = setup();
    assert_eq!(
        flat(&mut s, "with rich as (select * from emp where salary >= 100) select name from rich order by name"),
        vec!["alice", "bob"]
    );
    assert_eq!(flat(&mut s, "select 1 union select 1 union all select 2 order by 1"), vec!["1", "2"]);
    assert_eq!(flat(&mut s, "select dept from emp intersect select name from dept order by 1"), vec!["eng", "sales"]);
    assert_eq!(flat(&mut s, "select name from dept except select dept from emp"), vec!["hr"]);
    assert_eq!(flat(&mut s, "select 1 union all select 1 except all select 1"), vec!["1"]);
    assert_eq!(flat(&mut s, "select 1 as a union select 2.5 order by a desc"), vec!["2.5", "1"]);
    assert_eq!(err(&mut s, "select 1 union select 1, 2").code, "42601");
    assert_eq!(flat(&mut s, "values (1), (3), (2) order by 1 limit 2"), vec!["1", "2"]);
}

#[test]
fn case_and_distinct_on() {
    let mut s = setup();
    assert_eq!(
        flat(&mut s, "select name, case when salary >= 100 then 'high' when salary >= 85 then 'mid' else 'low' end from emp order by id"),
        vec!["alice|high", "bob|high", "carol|mid", "dave|mid", "erin|low"]
    );
    assert_eq!(flat(&mut s, "select case dept when 'eng' then 1 else 0 end from emp where id = 1"), vec!["1"]);
    assert_eq!(
        flat(&mut s, "select distinct on (dept) dept, name from emp order by dept, salary desc"),
        vec!["eng|alice", "sales|carol", "NULL|erin"]
    );
}

#[test]
fn insert_update_delete() {
    let mut s = session();
    exec(&mut s, "create table t (id serial primary key, v text default 'none', n int)");
    let r = run(&mut s, "insert into t (n) values (1), (2) returning id, v");
    assert_eq!(r.tag, "INSERT 0 2");
    assert_eq!(r.rows.len(), 2);
    exec(&mut s, "insert into t (v, n) values ('x', 3)");
    exec(&mut s, "insert into t default values");
    assert_eq!(flat(&mut s, "select id, v, n from t order by id"), vec!["1|none|1", "2|none|2", "3|x|3", "4|none|NULL"]);
    let r = run(&mut s, "update t set n = n * 10, v = upper(v) where n >= 2");
    assert_eq!(r.tag, "UPDATE 2");
    assert_eq!(flat(&mut s, "select id, v, n from t order by id"), vec!["1|none|1", "2|NONE|20", "3|X|30", "4|none|NULL"]);
    let r = run(&mut s, "delete from t where n is null or n > 25 returning id");
    assert_eq!(r.tag, "DELETE 2");
    assert_eq!(flat(&mut s, "select count(*) from t"), vec!["2"]);
    // update sees old values only (no Halloween problem)
    exec(&mut s, "update t set n = n + 1");
    assert_eq!(flat(&mut s, "select n from t order by id"), vec!["2", "21"]);
    // insert ... select
    exec(&mut s, "insert into t (n) select n * 100 from t");
    assert_eq!(flat(&mut s, "select n from t order by n"), vec!["2", "21", "200", "2100"]);
    // update with subquery
    exec(&mut s, "update t set v = 'max' where n = (select max(n) from t)");
    assert_eq!(val(&mut s, "select v from t where n = 2100"), "max");
    assert_eq!(val(&mut s, "select currval('t_id_seq')"), "6");
}

#[test]
fn constraints() {
    let mut s = session();
    exec(&mut s, "create table u (id int primary key, email varchar(10) unique, age int not null)");
    exec(&mut s, "insert into u values (1, 'a@x', 30)");
    let e = err(&mut s, "insert into u values (1, 'b@x', 20)");
    assert_eq!(e.code, "23505");
    assert_eq!(e.message, "duplicate key value violates unique constraint \"u_pkey\"");
    assert_eq!(e.detail.as_deref(), Some("Key (id)=(1) already exists."));
    let e = err(&mut s, "insert into u values (2, 'a@x', 20)");
    assert_eq!(e.message, "duplicate key value violates unique constraint \"u_email_key\"");
    let e = err(&mut s, "insert into u values (3, 'c@x', null)");
    assert_eq!(e.code, "23502");
    assert_eq!(e.message, "null value in column \"age\" of relation \"u\" violates not-null constraint");
    let e = err(&mut s, "insert into u values (4, 'waytoolong@x', 1)");
    assert_eq!(e.message, "value too long for type character varying(10)");
    // NULLs never conflict in unique indexes
    exec(&mut s, "insert into u values (5, null, 1), (6, null, 1)");
    // ON CONFLICT DO NOTHING
    let r = run(&mut s, "insert into u values (1, 'z', 1), (7, 'q', 1) on conflict do nothing");
    assert_eq!(r.tag, "INSERT 0 1");
    // update that creates a duplicate fails
    assert_eq!(err(&mut s, "update u set id = 1 where id = 7").code, "23505");
    // update of the key to itself is fine
    exec(&mut s, "update u set id = id where id = 7");
    // the failed statements left nothing behind
    assert_eq!(val(&mut s, "select count(*) from u"), "4");
    // type checks
    assert_eq!(err(&mut s, "insert into u values ('x', 'y', 1)").code, "22P02");
    assert_eq!(err(&mut s, "insert into u select 'a'::text, 'b', 1").code, "42804");
    assert_eq!(err(&mut s, "select * from u where id = 'a'::text").code, "42883");
}

#[test]
fn ddl() {
    let mut s = session();
    exec(&mut s, "create table a (x int)");
    assert_eq!(err(&mut s, "create table a (y int)").code, "42P07");
    exec(&mut s, "create table if not exists a (y int)");
    assert_eq!(s.notices.len(), 1);
    exec(&mut s, "insert into a values (1), (2)");
    exec(&mut s, "alter table a add column y text default 'd'");
    assert_eq!(flat(&mut s, "select x, y from a order by x"), vec!["1|d", "2|d"]);
    exec(&mut s, "alter table a rename column y to z");
    exec(&mut s, "alter table a drop column x");
    assert_eq!(flat(&mut s, "select * from a"), vec!["d", "d"]);
    exec(&mut s, "alter table a rename to b");
    assert_eq!(err(&mut s, "select * from a").code, "42P01");
    exec(&mut s, "create index b_z on b (z)");
    assert_eq!(err(&mut s, "create unique index b_zu on b (z)").code, "23505");
    exec(&mut s, "truncate b");
    assert_eq!(val(&mut s, "select count(*) from b"), "0");
    exec(&mut s, "drop index b_z; drop table b; drop table if exists b");
    assert_eq!(err(&mut s, "drop table b").message, "table \"b\" does not exist");
    exec(&mut s, "create table c as select 1 as k, 'v' as w");
    assert_eq!(flat(&mut s, "select * from c"), vec!["1|v"]);
    assert_eq!(err(&mut s, "create table d (a int, a int)").code, "42701");
}

#[test]
fn transactions() {
    let mut s = session();
    exec(&mut s, "create table t (x int)");
    exec(&mut s, "begin; insert into t values (1); rollback");
    assert_eq!(val(&mut s, "select count(*) from t"), "0");
    exec(&mut s, "begin; insert into t values (1); commit");
    assert_eq!(val(&mut s, "select count(*) from t"), "1");
    // error aborts the transaction block
    exec(&mut s, "begin; insert into t values (2)");
    assert_eq!(err(&mut s, "select 1/0").code, "22012");
    assert_eq!(err(&mut s, "select 1").code, "25P02");
    let r = run(&mut s, "commit");
    assert_eq!(r.tag, "ROLLBACK");
    assert_eq!(val(&mut s, "select count(*) from t"), "1");
    // DDL is transactional
    exec(&mut s, "begin; create table tmp (y int); drop table t; rollback");
    assert_eq!(err(&mut s, "select * from tmp").code, "42P01");
    assert_eq!(val(&mut s, "select count(*) from t"), "1");
    // multiple statements in one query string run atomically
    let res = s.execute("insert into t values (5); select 1/0");
    assert!(res[1].is_err());
    assert_eq!(val(&mut s, "select count(*) from t"), "1");
}

#[test]
fn concurrent_sessions_mvcc() {
    let engine = pgrs::engine::Engine::in_memory();
    let mut a = pgrs::engine::Session::new(engine.clone());
    let mut b = pgrs::engine::Session::new(engine.clone());
    exec(&mut a, "create table acct (id int primary key, bal int)");
    exec(&mut a, "insert into acct values (1, 100), (2, 50)");
    exec(&mut a, "begin");
    exec(&mut a, "update acct set bal = bal - 10 where id = 1");
    // b doesn't see a's uncommitted change
    assert_eq!(val(&mut b, "select bal from acct where id = 1"), "100");
    // a sees its own change
    assert_eq!(val(&mut a, "select bal from acct where id = 1"), "90");
    exec(&mut a, "commit");
    assert_eq!(val(&mut b, "select bal from acct where id = 1"), "90");

    // write-write conflict: b waits for a, then re-reads the committed row
    exec(&mut a, "begin");
    exec(&mut a, "update acct set bal = bal + 1 where id = 2");
    let engine2 = engine.clone();
    let h = std::thread::spawn(move || {
        let mut b = pgrs::engine::Session::new(engine2);
        exec(&mut b, "update acct set bal = bal * 2 where id = 2");
    });
    std::thread::sleep(std::time::Duration::from_millis(50));
    exec(&mut a, "commit");
    h.join().unwrap();
    // read committed: (50 + 1) * 2
    assert_eq!(val(&mut b, "select bal from acct where id = 2"), "102");

    // unique conflict against an uncommitted insert waits, then fails
    exec(&mut a, "begin");
    exec(&mut a, "insert into acct values (3, 0)");
    let engine3 = engine.clone();
    let h = std::thread::spawn(move || {
        let mut c = pgrs::engine::Session::new(engine3);
        c.execute("insert into acct values (3, 1)").pop().unwrap()
    });
    std::thread::sleep(std::time::Duration::from_millis(50));
    exec(&mut a, "commit");
    let r = h.join().unwrap();
    assert_eq!(r.unwrap_err().code, "23505");
}

#[test]
fn index_scans_are_used_and_correct() {
    let mut s = session();
    exec(&mut s, "create table big (id int primary key, grp int, label text)");
    let mut sql = String::from("insert into big values ");
    for i in 0..2000 {
        if i > 0 {
            sql.push(',');
        }
        sql.push_str(&format!("({i}, {}, 'l{i}')", i % 10));
    }
    exec(&mut s, &sql);
    exec(&mut s, "create index big_grp on big (grp)");
    let plan = flat(&mut s, "explain select * from big where id = 42");
    assert!(plan[0].contains("Index Scan using big_pkey on big"), "{plan:?}");
    assert_eq!(flat(&mut s, "select label from big where id = 42"), vec!["l42"]);
    assert_eq!(val(&mut s, "select count(*) from big where grp = 3 and id < 100"), "10");
    exec(&mut s, "update big set grp = 99 where id = 42");
    assert_eq!(val(&mut s, "select count(*) from big where grp = 99"), "1");
    assert_eq!(val(&mut s, "select count(*) from big where grp = 2"), "199");
    let plan = flat(&mut s, "explain select * from big a join big b on a.id = b.grp");
    assert!(plan[0].starts_with("Hash Join"), "{plan:?}");
}

#[test]
fn errors_have_postgres_codes() {
    let mut s = setup();
    assert_eq!(err(&mut s, "selec 1").message, "syntax error at or near \"selec\"");
    assert_eq!(err(&mut s, "select * from nope").message, "relation \"nope\" does not exist");
    assert_eq!(err(&mut s, "select nope from emp").message, "column \"nope\" does not exist");
    assert_eq!(err(&mut s, "select emp.nope from emp").message, "column emp.nope does not exist");
    assert_eq!(err(&mut s, "select x.id from emp").message, "missing FROM-clause entry for table \"x\"");
    assert_eq!(err(&mut s, "select nosuchfn(1)").code, "42883");
    assert_eq!(err(&mut s, "select 1 + 'a'::text").code, "42883");
    assert_eq!(err(&mut s, "select * from emp where 1").code, "42804");
}

#[test]
fn settings() {
    let mut s = session();
    assert_eq!(val(&mut s, "show server_version"), "16.0");
    exec(&mut s, "set application_name = 'myapp'");
    assert_eq!(val(&mut s, "show application_name"), "myapp");
    assert_eq!(err(&mut s, "show nope").code, "42704");
    assert!(val(&mut s, "select version()").starts_with("PostgreSQL 16.0"));
}
