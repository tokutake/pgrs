//! Concurrent writers under table-level locks: statements that change rows
//! hold the storage in shared mode and lock only their tables, so writers
//! (and readers) run in parallel. These tests check that the results stay
//! the same as with one writer at a time.

mod common;
use common::*;
use pgrs::engine::{Engine, Session};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

fn tempdir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("pgrs-test-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}

/// Deterministic per-thread pseudo-random numbers.
fn rng(seed: u64) -> impl FnMut(u64) -> u64 {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    move |m| {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x % m
    }
}

/// Transfers between accounts from many threads: the total never changes,
/// every committed transfer leaves exactly one history row, and failed
/// ones (deadlocks) leave nothing behind.
fn run_transfers(engine: Arc<Engine>, threads: usize, per_thread: usize, accounts: u64) -> u64 {
    let committed = Arc::new(AtomicU64::new(0));
    let barrier = Arc::new(Barrier::new(threads));
    let hs: Vec<_> = (0..threads)
        .map(|t| {
            let (engine, committed, barrier) = (engine.clone(), committed.clone(), barrier.clone());
            std::thread::spawn(move || {
                let mut s = Session::new(engine);
                let mut r = rng(t as u64 + 1);
                barrier.wait();
                for _ in 0..per_thread {
                    let (a, b) = (r(accounts), r(accounts));
                    let amt = r(50) + 1;
                    let sql = format!(
                        "begin; update acct set bal = bal - {amt} where id = {a}; update acct set bal = bal + {amt} where id = {b}; \
                         insert into hist values ({a}, {b}, {amt}); commit"
                    );
                    if s.execute(&sql).iter().all(|r| r.is_ok()) {
                        committed.fetch_add(1, Ordering::Relaxed);
                    } else {
                        let _ = s.execute("rollback");
                    }
                }
            })
        })
        .collect();
    for h in hs {
        h.join().unwrap();
    }
    committed.load(Ordering::Relaxed)
}

fn setup_accounts(s: &mut Session, accounts: u64) {
    exec(s, "create table acct (id int primary key, bal int not null)");
    exec(s, "create table hist (src int, dst int, amt int)");
    let rows: Vec<String> = (0..accounts).map(|i| format!("({i}, 1000)")).collect();
    exec(s, &format!("insert into acct values {}", rows.join(",")));
}

#[test]
fn concurrent_transfers_keep_the_total() {
    let engine = Engine::in_memory();
    let mut s = Session::new(engine.clone());
    // few accounts: many conflicts, waits and some deadlocks
    setup_accounts(&mut s, 20);
    let committed = run_transfers(engine, 8, 300, 20);
    assert!(committed > 0);
    assert_eq!(val(&mut s, "select sum(bal) from acct"), "20000");
    assert_eq!(val(&mut s, "select count(*) from hist"), committed.to_string());
    // the history agrees with the balances
    let net = flat(
        &mut s,
        "select a.id, a.bal - 1000 = coalesce((select sum(amt) from hist where dst = a.id), 0) - coalesce((select sum(amt) from hist where src = a.id), 0) from acct a order by a.id",
    );
    assert!(net.iter().all(|r| r.ends_with("|t")), "{net:?}");
    // each account still has exactly one live version
    assert_eq!(val(&mut s, "select count(*) from acct"), "20");
    assert_eq!(val(&mut s, "select count(distinct id) from acct"), "20");
}

#[test]
fn concurrent_transfers_survive_restart() {
    let dir = tempdir("tablelocks-wal");
    let committed;
    {
        let engine = Engine::open(&dir).unwrap();
        let mut s = Session::new(engine.clone());
        setup_accounts(&mut s, 200);
        committed = run_transfers(engine.clone(), 8, 200, 200);
        std::mem::forget(s); // crash: no checkpoint at shutdown
        drop(engine);
    }
    let engine = Engine::open(&dir).unwrap();
    let mut s = Session::new(engine);
    assert_eq!(val(&mut s, "select sum(bal) from acct"), "200000");
    assert_eq!(val(&mut s, "select count(*) from hist"), committed.to_string());
    assert_eq!(val(&mut s, "select count(*) from acct"), "200");
    assert_eq!(err(&mut s, "insert into acct values (1, 0)").code, "23505");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn writers_on_different_tables_do_not_wait_for_each_other() {
    let engine = Engine::in_memory();
    let mut a = Session::new(engine.clone());
    exec(&mut a, "create table t1 (id int primary key, v int)");
    exec(&mut a, "create table t2 (id int primary key, v int)");
    exec(&mut a, "insert into t1 values (1, 0)");
    exec(&mut a, "insert into t2 values (1, 0)");
    // an open transaction that changed t1 ...
    exec(&mut a, "begin; update t1 set v = 1 where id = 1");
    // ... does not block a writer on t2, nor a writer on another row of t1
    let mut b = Session::new(engine.clone());
    exec(&mut b, "update t2 set v = 2 where id = 1");
    exec(&mut b, "insert into t1 values (2, 2)");
    assert_eq!(flat(&mut b, "select id, v from t1 order by id"), vec!["1|0", "2|2"]);
    // a writer of the same row waits until the first transaction commits
    let e2 = engine.clone();
    let h = std::thread::spawn(move || {
        let mut c = Session::new(e2);
        let t = Instant::now();
        exec(&mut c, "update t1 set v = v + 10 where id = 1");
        t.elapsed()
    });
    std::thread::sleep(Duration::from_millis(200));
    exec(&mut a, "commit");
    let waited = h.join().unwrap();
    assert!(waited >= Duration::from_millis(150), "waited {waited:?}");
    assert_eq!(val(&mut b, "select v from t1 where id = 1"), "11");
}

#[test]
fn rollback_restores_rows_while_others_write() {
    let engine = Engine::in_memory();
    let mut a = Session::new(engine.clone());
    exec(&mut a, "create table t (id int primary key, v text)");
    exec(&mut a, "insert into t values (1, 'a'), (2, 'b'), (3, 'c')");
    exec(&mut a, "begin; update t set v = 'x' where id = 1; delete from t where id = 2; insert into t values (4, 'd')");
    let mut b = Session::new(engine.clone());
    exec(&mut b, "insert into t values (5, 'e')");
    exec(&mut a, "rollback");
    assert_eq!(flat(&mut b, "select id, v from t order by id"), vec!["1|a", "2|b", "3|c", "5|e"]);
    // the rolled-back key can be used again
    exec(&mut b, "insert into t values (4, 'D')");
    assert_eq!(val(&mut b, "select v from t where id = 4"), "D");
}

#[test]
fn deadlocks_are_still_detected() {
    let engine = Engine::in_memory();
    let mut a = Session::new(engine.clone());
    exec(&mut a, "create table t (id int primary key, v int)");
    exec(&mut a, "insert into t values (1, 0), (2, 0)");
    let mut b = Session::new(engine.clone());
    exec(&mut a, "begin; update t set v = 1 where id = 1");
    exec(&mut b, "begin; update t set v = 2 where id = 2");
    let h = std::thread::spawn(move || {
        // waits for b
        let r = a.execute("update t set v = 1 where id = 2");
        let ok = r.iter().all(|r| r.is_ok());
        let _ = a.execute(if ok { "commit" } else { "rollback" });
        (ok, r.into_iter().find_map(|r| r.err()).map(|e| e.code.clone()))
    });
    std::thread::sleep(Duration::from_millis(100));
    let rb = b.execute("update t set v = 2 where id = 1");
    let b_ok = rb.iter().all(|r| r.is_ok());
    let _ = b.execute(if b_ok { "commit" } else { "rollback" });
    let (a_ok, a_code) = h.join().unwrap();
    // exactly one of the two fails with a deadlock
    assert!(a_ok != b_ok, "a: {a_ok} {a_code:?}, b: {b_ok}");
    let code = if a_ok { rb.into_iter().find_map(|r| r.err()).map(|e| e.code.clone()) } else { a_code };
    assert_eq!(code.as_deref(), Some("40P01"));
    let mut c = Session::new(engine);
    let v = flat(&mut c, "select id, v from t order by id");
    assert!(v == vec!["1|1", "2|1"] || v == vec!["1|2", "2|2"], "{v:?}");
}

#[test]
fn ddl_runs_between_concurrent_writers() {
    let engine = Engine::in_memory();
    let mut s = Session::new(engine.clone());
    exec(&mut s, "create table w (id int, v int)");
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let writers: Vec<_> = (0..4)
        .map(|t| {
            let (engine, stop) = (engine.clone(), stop.clone());
            std::thread::spawn(move || {
                let mut s = Session::new(engine);
                let mut n = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    exec(&mut s, &format!("insert into w values ({t}, {n})"));
                    n += 1;
                }
                n
            })
        })
        .collect();
    // meanwhile: create, fill, alter, read and drop other tables
    for i in 0..30 {
        exec(&mut s, &format!("create table d{i} (id int primary key)"));
        exec(&mut s, &format!("insert into d{i} select distinct id from w where v < 5"));
        exec(&mut s, &format!("alter table d{i} add column x int default 7"));
        assert_eq!(val(&mut s, &format!("select count(*) from d{i} where x = 7")), val(&mut s, &format!("select count(*) from d{i}")));
        exec(&mut s, &format!("drop table d{i}"));
    }
    stop.store(true, Ordering::Relaxed);
    let total: u64 = writers.into_iter().map(|h| h.join().unwrap()).sum();
    assert_eq!(val(&mut s, "select count(*) from w"), total.to_string());
}
