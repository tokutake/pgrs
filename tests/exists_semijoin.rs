//! Correlated EXISTS / NOT EXISTS evaluated through a hash set of the
//! subquery's keys (semi/anti join). Results must match row-by-row evaluation.

mod common;
use common::*;

fn setup() -> pgrs::engine::Session {
    let mut s = session();
    exec(
        &mut s,
        "create table o (id int, k int, name text);
         insert into o values (1, 10, 'a'), (2, 20, 'b'), (3, null, 'c'), (4, 30, 'd'), (5, 10, 'e');
         create table i (k int, flag bool, label text);
         insert into i values (10, true, 'x'), (10, false, 'y'), (30, false, 'z'), (null, true, 'n')",
    );
    s
}

#[test]
fn exists_keeps_outer_order_and_matches_once() {
    let mut s = setup();
    assert_eq!(flat(&mut s, "select id from o where exists (select 1 from i where i.k = o.k)"), ["1", "4", "5"]);
    assert_eq!(flat(&mut s, "select id from o where exists (select 1 from i where o.k = i.k and i.flag)"), ["1", "5"]);
}

#[test]
fn not_exists_treats_null_keys_as_unmatched() {
    let mut s = setup();
    // o.k is NULL for id 3: `=` never matches, so NOT EXISTS is true;
    // the NULL key in i matches nothing either.
    assert_eq!(flat(&mut s, "select id from o where not exists (select 1 from i where i.k = o.k) order by id"), ["2", "3"]);
}

#[test]
fn exists_in_select_list_and_or() {
    let mut s = setup();
    assert_eq!(
        flat(&mut s, "select id, exists (select 1 from i where i.k = o.k and i.label > 'x') from o order by id"),
        ["1|t", "2|f", "3|f", "4|t", "5|t"]
    );
    assert_eq!(
        flat(&mut s, "select id from o where id = 2 or not exists (select 1 from i where i.k = o.k) order by id"),
        ["2", "3"]
    );
}

#[test]
fn multi_column_and_expression_keys() {
    let mut s = setup();
    exec(&mut s, "create table p (a int, b text); insert into p values (10, 'a'), (10, 'z'), (20, 'b')");
    assert_eq!(flat(&mut s, "select id from o where exists (select 1 from p where p.a = o.k and p.b = o.name) order by id"), ["1", "2"]);
    assert_eq!(flat(&mut s, "select id from o where exists (select 1 from p where p.a / 10 = o.id) order by id"), ["1", "2"]);
}

#[test]
fn non_equality_correlation_still_works() {
    let mut s = setup();
    assert_eq!(flat(&mut s, "select id from o where exists (select 1 from i where i.k > o.k) order by id"), ["1", "2", "5"]);
    assert_eq!(
        flat(&mut s, "select id from o where exists (select 1 from i where i.k = o.k and i.label <> o.name) order by id"),
        ["1", "4", "5"]
    );
}

#[test]
fn nested_exists_referencing_outer_levels() {
    let mut s = setup();
    assert_eq!(
        flat(
            &mut s,
            "select id from o where exists (select 1 from i where i.k = o.k and exists (select 1 from o o2 where o2.k = i.k and o2.id <> o.id)) order by id"
        ),
        ["1", "5"]
    );
}

#[test]
fn reexecuted_statement_sees_new_rows() {
    let mut s = setup();
    assert_eq!(flat(&mut s, "select count(*) from o where exists (select 1 from i where i.k = o.k)"), ["3"]);
    exec(&mut s, "insert into i values (20, true, 'w')");
    assert_eq!(flat(&mut s, "select count(*) from o where exists (select 1 from i where i.k = o.k)"), ["4"]);
}
