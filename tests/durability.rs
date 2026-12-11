//! Persistence tests: WAL replay, checkpoints and torn WAL tails.

mod common;
use common::*;
use pgrs::engine::{Engine, Session};
use std::path::PathBuf;

fn tempdir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("pgrs-test-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}

#[test]
fn survives_restart_via_wal_replay() {
    let dir = tempdir("wal");
    {
        let engine = Engine::open(&dir).unwrap();
        let mut s = Session::new(engine.clone());
        exec(&mut s, "create table t (id serial primary key, v text)");
        exec(&mut s, "insert into t (v) values ('a'), ('b'), ('c')");
        exec(&mut s, "update t set v = 'B' where id = 2");
        exec(&mut s, "delete from t where id = 3");
        exec(&mut s, "begin; insert into t (v) values ('uncommitted')");
        // dropped without commit or checkpoint: simulates a crash
        std::mem::forget(s);
        drop(engine);
    }
    let engine = Engine::open(&dir).unwrap();
    let mut s = Session::new(engine);
    assert_eq!(flat(&mut s, "select id, v from t order by id"), vec!["1|a", "2|B"]);
    // sequence continues after the highest value handed out before the crash
    exec(&mut s, "insert into t (v) values ('d')");
    let id: i64 = val(&mut s, "select max(id) from t").parse().unwrap();
    assert!(id >= 4, "id {id}");
    // primary key index was rebuilt
    assert_eq!(err(&mut s, "insert into t values (1, 'dup')").code, "23505");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn checkpoint_then_more_changes() {
    let dir = tempdir("ckpt");
    {
        let engine = Engine::open(&dir).unwrap();
        let mut s = Session::new(engine.clone());
        exec(&mut s, "create table t (x int, y text)");
        for i in 0..200 {
            exec(&mut s, &format!("insert into t values ({i}, repeat('x', {}))", i * 10));
        }
        drop(s);
        engine.checkpoint().unwrap();
        let mut s = Session::new(engine.clone());
        exec(&mut s, "delete from t where x % 2 = 0");
        exec(&mut s, "alter table t add column z int default 7");
        exec(&mut s, "create index t_x on t (x)");
    }
    let engine = Engine::open(&dir).unwrap();
    let mut s = Session::new(engine);
    assert_eq!(val(&mut s, "select count(*) from t"), "100");
    assert_eq!(val(&mut s, "select sum(z) from t"), "700");
    assert_eq!(val(&mut s, "select length(y) from t where x = 199"), "1990");
    let plan = flat(&mut s, "explain select * from t where x = 5");
    assert!(plan[0].contains("Index Scan"), "{plan:?}");
    // heap files are written as 8 KiB pages
    let base = std::fs::read_dir(dir.join("base")).unwrap().next().unwrap().unwrap().path();
    for f in std::fs::read_dir(base).unwrap() {
        let len = f.unwrap().metadata().unwrap().len();
        assert_eq!(len % 8192, 0);
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn torn_wal_tail_is_ignored() {
    let dir = tempdir("torn");
    {
        let engine = Engine::open(&dir).unwrap();
        let mut s = Session::new(engine);
        exec(&mut s, "create table t (x int)");
        exec(&mut s, "insert into t values (1)");
    }
    // simulate a partially written record at the end of the WAL
    {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new().append(true).open(dir.join("pg_wal")).unwrap();
        f.write_all(&[200, 0, 0, 0, 1, 2, 3, 4, 9, 9]).unwrap();
    }
    let engine = Engine::open(&dir).unwrap();
    let mut s = Session::new(engine.clone());
    assert_eq!(val(&mut s, "select count(*) from t"), "1");
    exec(&mut s, "insert into t values (2)");
    drop(s);
    drop(engine);
    let engine = Engine::open(&dir).unwrap();
    let mut s = Session::new(engine);
    assert_eq!(val(&mut s, "select sum(x) from t"), "3");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn rolled_back_ddl_is_not_persisted() {
    let dir = tempdir("ddl");
    {
        let engine = Engine::open(&dir).unwrap();
        let mut s = Session::new(engine);
        exec(&mut s, "create table keep (x int); insert into keep values (1)");
        exec(&mut s, "begin; drop table keep; create table gone (y int); rollback");
        exec(&mut s, "begin; alter table keep rename to kept; commit");
    }
    let engine = Engine::open(&dir).unwrap();
    let mut s = Session::new(engine);
    assert_eq!(val(&mut s, "select x from kept"), "1");
    assert_eq!(err(&mut s, "select * from gone").code, "42P01");
    assert_eq!(err(&mut s, "select * from keep").code, "42P01");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn checkpoint_renumbers_tids_after_updates() {
    let dir = tempdir("compact");
    {
        let engine = Engine::open(&dir).unwrap();
        let mut s = Session::new(engine.clone());
        exec(&mut s, "create table t (id int primary key, v int)");
        exec(&mut s, "insert into t select g, 0 from (values (1), (2), (3), (4), (5)) x(g)");
        for _ in 0..50 {
            exec(&mut s, "update t set v = v + 1 where id % 2 = 1");
        }
        exec(&mut s, "delete from t where id = 4");
        drop(s);
        // old versions are removed and the image is written with new tids
        engine.checkpoint().unwrap();
        let mut s = Session::new(engine.clone());
        // WAL records after the checkpoint name the renumbered tids
        exec(&mut s, "update t set v = v + 100 where id = 3");
        exec(&mut s, "delete from t where id = 2");
        exec(&mut s, "insert into t values (6, 6)");
        assert_eq!(flat(&mut s, "select id, v from t order by id"), vec!["1|50", "3|150", "5|50", "6|6"]);
        std::mem::forget(s);
        drop(engine);
    }
    let engine = Engine::open(&dir).unwrap();
    let mut s = Session::new(engine.clone());
    assert_eq!(flat(&mut s, "select id, v from t order by id"), vec!["1|50", "3|150", "5|50", "6|6"]);
    assert_eq!(err(&mut s, "insert into t values (3, 0)").code, "23505");
    exec(&mut s, "update t set v = 0 where id = 6");
    drop(s);
    engine.checkpoint().unwrap();
    drop(engine);
    let engine = Engine::open(&dir).unwrap();
    let mut s = Session::new(engine);
    assert_eq!(flat(&mut s, "select id, v from t order by id"), vec!["1|50", "3|150", "5|50", "6|0"]);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn in_memory_vacuum_reclaims_slots() {
    let mut s = session();
    exec(&mut s, "create table t (id int primary key, v int)");
    exec(&mut s, "insert into t values (1, 0), (2, 0), (3, 0)");
    // enough dead versions to trigger vacuum (and slot compaction) several times
    for _ in 0..12_000 {
        exec(&mut s, "update t set v = v + 1 where id = 2");
    }
    assert_eq!(flat(&mut s, "select id, v from t"), vec!["1|0", "3|0", "2|12000"]);
    assert_eq!(err(&mut s, "insert into t values (2, 0)").code, "23505");
    assert_eq!(flat(&mut s, "select v from t where id = 2"), vec!["12000"]);
}

/// The local WAL file is zero-filled ahead of the records. Commits that
/// cross the end of the zeroed part, restarts, a torn record inside the
/// zeroed tail and a checkpoint (which empties the file) all keep every
/// committed row and nothing else.
#[test]
fn preallocated_wal_tail() {
    use pgrs::storage::wal::{parse_frames, PREALLOC};
    let dir = tempdir("prealloc");
    let wal = dir.join("pg_wal");
    let valid_end = || {
        let data = std::fs::read(&wal).unwrap();
        let (_, end) = parse_frames(&data);
        (end as u64, data.len() as u64)
    };
    let mut expect = 0i64;
    {
        let engine = Engine::open(&dir).unwrap();
        let mut s = Session::new(engine.clone());
        exec(&mut s, "create table t (x int, pad text)");
        // about 3 * PREALLOC of records, one commit each
        let pad = "p".repeat(2000);
        let mut i = 0;
        while valid_end().0 < 3 * PREALLOC {
            exec(&mut s, &format!("insert into t values ({i}, '{pad}')"));
            expect += i;
            i += 1;
        }
        let (end, len) = valid_end();
        assert!(len >= end && len % PREALLOC == 0, "end {end} len {len}");
        assert!(len > end, "the tail past the records is zeroed ahead");
        std::mem::forget(s);
    }
    {
        let engine = Engine::open(&dir).unwrap();
        let mut s = Session::new(engine.clone());
        assert_eq!(val(&mut s, "select sum(x) from t"), expect.to_string());
        exec(&mut s, "insert into t values (1000000, 'a')");
        expect += 1000000;
        std::mem::forget(s);
    }
    // a torn record right after the last one, inside the zeroed tail
    let (end, len) = valid_end();
    assert!(len > end);
    {
        use std::os::unix::fs::FileExt;
        let f = std::fs::OpenOptions::new().write(true).open(&wal).unwrap();
        f.write_all_at(&[200, 0, 0, 0, 1, 2, 3, 4, 9, 9], end).unwrap();
    }
    {
        let engine = Engine::open(&dir).unwrap();
        let mut s = Session::new(engine.clone());
        assert_eq!(val(&mut s, "select sum(x) from t"), expect.to_string());
        exec(&mut s, "insert into t values (5, 'b')");
        expect += 5;
        assert_eq!(valid_end().1 % PREALLOC, 0);
        drop(s);
        engine.checkpoint().unwrap();
        let mut s = Session::new(engine.clone());
        exec(&mut s, "insert into t values (7, 'c')");
        expect += 7;
        std::mem::forget(s);
    }
    let engine = Engine::open(&dir).unwrap();
    let mut s = Session::new(engine);
    assert_eq!(val(&mut s, "select sum(x) from t"), expect.to_string());
    assert_eq!(val(&mut s, "select count(*) from t where pad in ('a', 'b', 'c')"), "3");
    std::fs::remove_dir_all(&dir).unwrap();
}
