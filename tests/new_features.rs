//! Window functions, LATERAL, set-returning functions, date/time, arrays,
//! json, regular expressions, savepoints, row locks, COPY, catalogs.
//! Expected values follow PostgreSQL 16.

mod common;
use common::*;

#[test]
fn window_functions() {
    let mut s = session();
    run(&mut s, "create table w(g int, v int); insert into w values (1,10),(1,20),(2,5),(2,5),(2,7)");
    assert_eq!(flat(&mut s, "select v, row_number() over (order by v, g) from w order by 2"), ["5|1", "5|2", "7|3", "10|4", "20|5"]);
    assert_eq!(flat(&mut s, "select g, v, rank() over (partition by g order by v) from w order by g, v"), ["1|10|1", "1|20|2", "2|5|1", "2|5|1", "2|7|3"]);
    assert_eq!(flat(&mut s, "select g, v, dense_rank() over (partition by g order by v) from w order by g, v"), ["1|10|1", "1|20|2", "2|5|1", "2|5|1", "2|7|2"]);
    assert_eq!(flat(&mut s, "select v, sum(v) over (order by v rows between unbounded preceding and current row) from w order by v, 2"), ["5|5", "5|10", "7|17", "10|27", "20|47"]);
    assert_eq!(flat(&mut s, "select v, lag(v) over (order by v), lead(v, 1, -1) over (order by v) from w order by v, 2"), ["5|5|7", "5|NULL|5", "7|5|10", "10|7|20", "20|10|-1"]);
    assert_eq!(flat(&mut s, "select g, count(*) over (partition by g) from w order by g, 2 limit 1"), ["1|2"]);
}

#[test]
fn lateral_and_set_returning() {
    let mut s = session();
    assert_eq!(flat(&mut s, "select * from generate_series(1,4)"), ["1", "2", "3", "4"]);
    assert_eq!(flat(&mut s, "select * from generate_series(10,1,-4)"), ["10", "6", "2"]);
    assert_eq!(flat(&mut s, "select generate_series(1,3) as g"), ["1", "2", "3"]);
    assert_eq!(flat(&mut s, "select unnest(array[10,20])"), ["10", "20"]);
    run(&mut s, "create table t(a int); insert into t values (1),(2)");
    assert_eq!(flat(&mut s, "select a, g from t, lateral generate_series(1, a) g order by 1, 2"), ["1|1", "2|1", "2|2"]);
    assert_eq!(flat(&mut s, "select a, x from t, lateral (select a * 10 as x) q order by a"), ["1|10", "2|20"]);
    assert_eq!(flat(&mut s, "select * from generate_series('2024-01-30'::date, '2024-02-02'::date, '1 day')"), ["2024-01-30 00:00:00+00", "2024-01-31 00:00:00+00", "2024-02-01 00:00:00+00", "2024-02-02 00:00:00+00"]);
}

#[test]
fn date_time() {
    let mut s = session();
    assert_eq!(val(&mut s, "select date '2024-01-15' + 1"), "2024-01-16");
    assert_eq!(val(&mut s, "select date '2024-03-01' - date '2024-01-01'"), "60");
    assert_eq!(val(&mut s, "select '2024-02-29'::date + interval '1 year'"), "2025-02-28 00:00:00");
    assert_eq!(val(&mut s, "select timestamp '2024-01-01 10:00' + interval '1 month 2 days'"), "2024-02-03 10:00:00");
    assert_eq!(val(&mut s, "select timestamp '2024-01-03 12:00' - timestamp '2024-01-01'"), "2 days 12:00:00");
    assert_eq!(val(&mut s, "select extract(year from date '2024-03-01')"), "2024");
    assert_eq!(val(&mut s, "select extract(dow from date '2024-03-01')"), "5");
    assert_eq!(val(&mut s, "select date_trunc('month', timestamp '2024-05-17 12:30:00')"), "2024-05-01 00:00:00");
    assert_eq!(val(&mut s, "select to_char(date '2024-03-01', 'YYYY/MM/DD')"), "2024/03/01");
    assert_eq!(val(&mut s, "select interval '1 day' * 3"), "3 days");
    assert_eq!(val(&mut s, "select '2024-01-01'::date < '2024-01-02'::timestamp"), "t");
    assert_eq!(val(&mut s, "select now() is not null"), "t");
    assert_eq!(val(&mut s, "select make_date(2024, 2, 29)"), "2024-02-29");
    assert_eq!(val(&mut s, "select age(timestamp '2024-03-01', timestamp '2023-01-15')"), "1 year 1 mon 15 days");
    run(&mut s, "create table ev(d date, ts timestamp); insert into ev values ('2024-01-02', '2024-01-02 03:04:05')");
    assert_eq!(flat(&mut s, "select d, ts, d + 1 from ev"), ["2024-01-02|2024-01-02 03:04:05|2024-01-03"]);
}

#[test]
fn arrays_json_bytea_regex() {
    let mut s = session();
    assert_eq!(val(&mut s, "select array[1,2,3]"), "{1,2,3}");
    assert_eq!(val(&mut s, "select (array[10,20,30])[2]"), "20");
    assert_eq!(val(&mut s, "select (array[10,20,30])[2:3]"), "{20,30}");
    assert_eq!(val(&mut s, "select array[1,2] || array[3]"), "{1,2,3}");
    assert_eq!(val(&mut s, "select 2 = any(array[1,2])"), "t");
    assert_eq!(val(&mut s, "select array_length(array[1,2,3], 1)"), "3");
    assert_eq!(val(&mut s, "select array_to_string(array['a','b'], ',')"), "a,b");
    assert_eq!(val(&mut s, "select string_to_array('a,b,c', ',')"), "{a,b,c}");
    assert_eq!(val(&mut s, "select array[1,2] @> array[2]"), "t");
    assert_eq!(val(&mut s, "select '{\"a\":1}'::jsonb -> 'a'"), "1");
    assert_eq!(val(&mut s, "select '{\"a\":\"x\"}'::jsonb ->> 'a'"), "x");
    assert_eq!(val(&mut s, "select '{\"a\":[1,2]}'::jsonb #>> '{a,1}'"), "2");
    assert_eq!(val(&mut s, "select '{\"b\":2,\"a\":1}'::jsonb"), "{\"a\": 1, \"b\": 2}");
    assert_eq!(val(&mut s, "select '{\"a\":1}'::jsonb @> '{\"a\":1}'"), "t");
    assert_eq!(val(&mut s, "select '\\xdead'::bytea"), "\\xdead");
    assert_eq!(val(&mut s, "select 'abc' ~ 'b'"), "t");
    assert_eq!(val(&mut s, "select 'ABC' ~* 'b'"), "t");
    assert_eq!(val(&mut s, "select 'abc' !~ 'x'"), "t");
    assert_eq!(val(&mut s, "select regexp_replace('hello world', 'o', '0', 'g')"), "hell0 w0rld");
    assert_eq!(val(&mut s, "select substring('foobar' from 'o+')"), "oo");
    assert_eq!(val(&mut s, "select format('%s-%s', 'a', 'b')"), "a-b");
    run(&mut s, "create table j(id int, a int[], d jsonb); insert into j values (1, '{1,2}', '{\"k\": [1,2,3]}')");
    assert_eq!(flat(&mut s, "select a[1], d->'k'->2 from j"), ["1|3"]);
}

#[test]
fn savepoints_and_isolation() {
    let mut s = session();
    run(&mut s, "create table sp(a int)");
    run(&mut s, "begin");
    run(&mut s, "insert into sp values (1)");
    run(&mut s, "savepoint s1");
    run(&mut s, "insert into sp values (2)");
    run(&mut s, "savepoint s2");
    run(&mut s, "insert into sp values (3)");
    run(&mut s, "rollback to savepoint s1");
    assert_eq!(flat(&mut s, "select a from sp"), ["1"]);
    run(&mut s, "insert into sp values (4)");
    run(&mut s, "release savepoint s1");
    assert_eq!(err(&mut s, "rollback to s1").code, "3B001");
    run(&mut s, "commit");
    assert_eq!(flat(&mut s, "select a from sp order by a"), ["1", "4"]);
    // an error inside a block can be recovered with ROLLBACK TO
    run(&mut s, "begin");
    run(&mut s, "savepoint x");
    assert_eq!(err(&mut s, "select 1/0").code, "22012");
    run(&mut s, "rollback to x");
    assert_eq!(val(&mut s, "select 1"), "1");
    run(&mut s, "commit");
    assert_eq!(err(&mut s, "savepoint nope").code, "25P01");
}

#[test]
fn repeatable_read_and_row_locks() {
    let e = pgrs::engine::Engine::in_memory();
    let mut a = pgrs::engine::Session::new(e.clone());
    let mut b = pgrs::engine::Session::new(e);
    run(&mut a, "create table acc(id int primary key, bal int); insert into acc values (1, 100)");
    run(&mut a, "begin isolation level repeatable read");
    assert_eq!(val(&mut a, "show transaction_isolation"), "repeatable read");
    assert_eq!(val(&mut a, "select bal from acc"), "100");
    run(&mut b, "update acc set bal = 50");
    // the snapshot is fixed: still 100
    assert_eq!(val(&mut a, "select bal from acc"), "100");
    // writing a row changed after the snapshot fails
    assert_eq!(err(&mut a, "update acc set bal = bal + 1").code, "40001");
    run(&mut a, "rollback");
    assert_eq!(val(&mut a, "select bal from acc"), "50");
    // read committed sees new commits
    run(&mut a, "begin");
    assert_eq!(val(&mut a, "select bal from acc"), "50");
    run(&mut b, "update acc set bal = 7");
    assert_eq!(val(&mut a, "select bal from acc"), "7");
    run(&mut a, "commit");
    // FOR UPDATE keeps the row until commit
    run(&mut a, "begin");
    run(&mut a, "select * from acc where id = 1 for update");
    let t = std::thread::spawn(move || {
        run(&mut b, "update acc set bal = 99 where id = 1");
        b
    });
    std::thread::sleep(std::time::Duration::from_millis(200));
    assert!(!t.is_finished(), "writer must wait for the row lock");
    run(&mut a, "commit");
    let mut b = t.join().unwrap();
    assert_eq!(val(&mut b, "select bal from acc"), "99");
}

#[test]
fn update_from_and_delete_using() {
    let mut s = session();
    run(&mut s, "create table a(id int primary key, v int); create table b(id int, x int)");
    run(&mut s, "insert into a values (1,10),(2,20),(3,30); insert into b values (1,100),(1,101),(3,300)");
    assert_eq!(run(&mut s, "update a set v = b.x from b where a.id = b.id").tag, "UPDATE 2");
    assert_eq!(flat(&mut s, "select id, v from a order by id"), ["1|100", "2|20", "3|300"]);
    assert_eq!(run(&mut s, "delete from a using b where a.id = b.id and b.x = 300").tag, "DELETE 1");
    assert_eq!(flat(&mut s, "select id from a order by id"), ["1", "2"]);
}

#[test]
fn system_catalogs() {
    let mut s = session();
    run(&mut s, "create table emp(id int primary key, name varchar(20) not null)");
    assert_eq!(flat(&mut s, "select relname, relkind from pg_class where relname = 'emp'"), ["emp|r"]);
    assert_eq!(flat(&mut s, "select table_name from information_schema.tables"), ["emp"]);
    assert_eq!(
        flat(&mut s, "select column_name, is_nullable, data_type from information_schema.columns where table_name = 'emp' order by ordinal_position"),
        ["id|NO|integer", "name|NO|character varying"]
    );
    assert_eq!(flat(&mut s, "select attname from pg_attribute a join pg_class c on c.oid = a.attrelid where c.relname = 'emp' and attnum > 0 order by attnum"), ["id", "name"]);
    assert_eq!(val(&mut s, "select pg_catalog.format_type(atttypid, atttypmod) from pg_attribute a join pg_class c on c.oid = a.attrelid where c.relname='emp' and attname='name'"), "character varying(20)");
}

#[test]
fn copy_in_and_out() {
    let mut s = session();
    run(&mut s, "create table c(id int, name text)");
    run(&mut s, "copy c from stdin");
    let r = s.finish_copy(b"1\talice\n2\t\\N\n3\tb\\tb\n\\.\n").unwrap();
    assert_eq!(r.tag, "COPY 3");
    assert_eq!(flat(&mut s, "select id, name from c order by id"), ["1|alice", "2|NULL", "3|b\tb"]);
    let out = run(&mut s, "copy c to stdout");
    let lines: Vec<String> = out.rows.iter().map(|r| r[0].to_text()).collect();
    assert_eq!(lines, ["1\talice\n", "2\t\\N\n", "3\tb\\tb\n"]);
    run(&mut s, "copy c (id, name) from stdin csv header");
    s.finish_copy(b"id,name\n10,\"x,y\"\n11,\n").unwrap();
    assert_eq!(flat(&mut s, "select id, name from c where id >= 10 order by id"), ["10|x,y", "11|NULL"]);
}
