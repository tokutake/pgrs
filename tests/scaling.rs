//! Shared storage, read replicas and primary failover.
//!
//! These run against the in-process object store (`MemStore`), which
//! behaves like S3: no local WAL file, one create-only object per WAL batch.

mod common;
use common::*;
use pgrs::engine::{Engine, Session};
use pgrs::storage::blob::{BlobStore, FsStore, MemStore};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

fn mem() -> Arc<dyn BlobStore> {
    Arc::new(MemStore::default())
}

fn keys(store: &Arc<dyn BlobStore>, prefix: &str) -> Vec<String> {
    store.list(prefix).unwrap()
}

#[test]
fn object_store_survives_restart() {
    let store = mem();
    {
        let engine = Engine::open_store(store.clone()).unwrap();
        let mut s = Session::new(engine.clone());
        exec(&mut s, "create table t (id serial primary key, v text)");
        exec(&mut s, "insert into t (v) values ('a'), ('b'), ('c')");
        exec(&mut s, "update t set v = 'B' where id = 2");
        exec(&mut s, "delete from t where id = 3");
        exec(&mut s, "begin; insert into t (v) values ('uncommitted')");
        std::mem::forget(s); // crash: no commit, no checkpoint
    }
    assert!(!keys(&store, "wal/").is_empty(), "commits are in WAL objects");
    assert_eq!(keys(&store, "control/").len(), 1);
    let engine = Engine::open_store(store.clone()).unwrap();
    let mut s = Session::new(engine.clone());
    assert_eq!(flat(&mut s, "select id, v from t order by id"), vec!["1|a", "2|B"]);
    exec(&mut s, "insert into t (v) values ('d')");
    assert_eq!(err(&mut s, "insert into t values (1, 'dup')").code, "23505");
    // checkpoint: older generations are removed; the WAL objects it covers
    // are kept for replicas until the next checkpoint
    drop(s);
    engine.checkpoint().unwrap();
    let covered = keys(&store, "wal/");
    assert!(!covered.is_empty());
    engine.checkpoint().unwrap();
    // only the marks written right after the last two checkpoints are left
    assert_eq!(keys(&store, "wal/").len(), 2);
    assert_eq!(keys(&store, "control/").len(), 1);
    let bases: std::collections::BTreeSet<String> =
        keys(&store, "base/").iter().map(|k| k.split('/').nth(1).unwrap().to_string()).collect();
    assert_eq!(bases.len(), 1, "{bases:?}");
    drop(engine);
    let engine = Engine::open_store(store).unwrap();
    let mut s = Session::new(engine);
    assert_eq!(flat(&mut s, "select v from t order by id"), vec!["a", "B", "d"]);
}

#[test]
fn replica_follows_primary() {
    let store = mem();
    let primary = Engine::open_store(store.clone()).unwrap();
    let mut p = Session::new(primary.clone());
    exec(&mut p, "create table t (id serial primary key, v text)");
    exec(&mut p, "insert into t (v) values ('a')");

    let replica = Engine::open_replica(store.clone(), None).unwrap();
    let mut r = Session::new(replica.clone());
    assert_eq!(flat(&mut r, "select v from t"), vec!["a"]);

    exec(&mut p, "insert into t (v) values ('b'), ('c')");
    exec(&mut p, "begin; update t set v = 'A' where id = 1; delete from t where id = 3; commit");
    exec(&mut p, "create index t_v on t (v)");
    assert_eq!(flat(&mut r, "select v from t order by id"), vec!["a"], "not refreshed yet");
    assert!(replica.refresh().unwrap());
    assert!(!replica.refresh().unwrap(), "nothing new");
    assert_eq!(flat(&mut r, "select v from t order by id"), vec!["A", "b"]);

    // writes are refused the way a PostgreSQL hot standby refuses them
    let e = err(&mut r, "insert into t (v) values ('x')");
    assert_eq!((e.code.as_str(), e.message.as_str()), ("25006", "cannot execute INSERT in a read-only transaction"));
    assert_eq!(err(&mut r, "update t set v = 'x'").message, "cannot execute UPDATE in a read-only transaction");
    assert_eq!(err(&mut r, "create table u (x int)").message, "cannot execute CREATE TABLE in a read-only transaction");
    assert_eq!(err(&mut r, "truncate t").message, "cannot execute TRUNCATE TABLE in a read-only transaction");
    assert_eq!(err(&mut r, "select nextval('t_id_seq')").message, "cannot execute nextval() in a read-only transaction");
    exec(&mut r, "begin; select count(*) from t; commit");

    // clients can tell the roles apart
    assert_eq!(val(&mut r, "show transaction_read_only"), "on");
    assert_eq!(val(&mut r, "select pg_is_in_recovery()"), "t");
    assert_eq!(val(&mut p, "show transaction_read_only"), "off");
    assert_eq!(val(&mut p, "select pg_is_in_recovery()"), "f");

    // sequences continue on the primary
    exec(&mut p, "insert into t (v) values ('d')");
    replica.refresh().unwrap();
    assert_eq!(flat(&mut r, "select id, v from t order by id"), vec!["1|A", "2|b", "4|d"]);
}

#[test]
fn replica_catches_up_across_checkpoints() {
    let store = mem();
    let primary = Engine::open_store(store.clone()).unwrap();
    let mut p = Session::new(primary.clone());
    exec(&mut p, "create table t (x int)");
    let replica = Engine::open_replica(store.clone(), None).unwrap();
    let mut r = Session::new(replica.clone());

    // the replica misses WAL that checkpoints then delete
    exec(&mut p, "insert into t values (1), (2)");
    primary.checkpoint().unwrap();
    primary.checkpoint().unwrap();
    assert_eq!(keys(&store, "wal/").len(), 2, "only the marks of the two checkpoints");
    assert!(replica.refresh().unwrap());
    assert_eq!(val(&mut r, "select sum(x) from t"), "3");

    // a checkpoint the replica had already caught up with needs no reload
    exec(&mut p, "insert into t values (10)");
    replica.refresh().unwrap();
    primary.checkpoint().unwrap();
    exec(&mut p, "insert into t values (100)");
    replica.refresh().unwrap();
    assert_eq!(val(&mut r, "select sum(x) from t"), "113");

    // DDL that rewrites the table
    exec(&mut p, "alter table t add column y text default 'y'; alter table t rename to t2");
    replica.refresh().unwrap();
    assert_eq!(flat(&mut r, "select x, y from t2 order by x"), vec!["1|y", "2|y", "10|y", "100|y"]);
}

#[test]
fn replica_survives_tid_renumbering_at_checkpoint() {
    let store = mem();
    let primary = Engine::open_store(store.clone()).unwrap();
    let mut p = Session::new(primary.clone());
    exec(&mut p, "create table t (id int primary key, v int)");
    let values: Vec<String> = (1..=50).map(|i| format!("({i}, 0)")).collect();
    exec(&mut p, &format!("insert into t values {}", values.join(", ")));
    let replica = Engine::open_replica(store.clone(), None).unwrap();
    let mut r = Session::new(replica.clone());
    // updates leave holes; the checkpoint renumbers every tuple
    for i in 0..5 {
        exec(&mut p, &format!("update t set v = v + {i} where id % 3 = 0"));
    }
    replica.refresh().unwrap();
    primary.checkpoint().unwrap();
    // WAL after the checkpoint names tuples by their new tids
    exec(&mut p, "delete from t where id <= 5; update t set v = -1 where id = 40");
    replica.refresh().unwrap();
    let all = "select id, v from t order by id";
    assert_eq!(flat(&mut r, all), flat(&mut p, all));
    assert_eq!(val(&mut r, "select count(*) from t"), "45");
}

#[test]
fn replicas_scale_reads_while_primary_writes() {
    let store = mem();
    let primary = Engine::open_store(store.clone()).unwrap();
    let mut p = Session::new(primary.clone());
    exec(&mut p, "create table t (id int primary key, v int)");
    let replicas: Vec<Arc<Engine>> =
        (0..3).map(|_| Engine::open_replica(store.clone(), Some(Duration::from_millis(5))).unwrap()).collect();

    let writer = std::thread::spawn(move || {
        let primary = primary;
        for i in 1..=200 {
            exec(&mut p, &format!("insert into t values ({i}, {i})"));
            if i % 50 == 0 {
                // checkpoints remove WAL that slow replicas may still need
                primary.checkpoint().unwrap();
            }
        }
    });
    let mut readers = Vec::new();
    for (n, replica) in replicas.iter().enumerate() {
        for _ in 0..4 {
            let replica = replica.clone();
            readers.push(std::thread::spawn(move || {
                let mut s = Session::new(replica);
                let mut last = 0i64;
                let deadline = Instant::now() + Duration::from_secs(20);
                while last < 200 {
                    assert!(Instant::now() < deadline, "replica {n} stuck at {last}");
                    let row = rows(&mut s, "select count(*), coalesce(sum(v), 0) from t");
                    let (count, sum): (i64, i64) = (row[0][0].parse().unwrap(), row[0][1].parse().unwrap());
                    // every snapshot is a whole prefix of the primary's commits
                    assert_eq!(sum, count * (count + 1) / 2, "replica {n} saw a partial state");
                    assert!(count >= last, "replica {n} went backwards");
                    last = count;
                }
            }));
        }
    }
    writer.join().unwrap();
    for r in readers {
        r.join().unwrap();
    }
}

#[test]
fn second_primary_fences_the_first() {
    let store = mem();
    let old = Engine::open_store(store.clone()).unwrap();
    let mut a = Session::new(old.clone());
    exec(&mut a, "create table t (x int)");
    exec(&mut a, "insert into t values (1)");

    // failover: a new primary starts while the old one is still running
    let new = Engine::open_store(store.clone()).unwrap();
    let mut b = Session::new(new.clone());
    exec(&mut b, "insert into t values (2)");

    // the old primary's next commit fails instead of forking the history
    let e = err(&mut a, "insert into t values (999)");
    assert_eq!(e.code, "25006", "{}", e.message);
    assert!(old.is_read_only());
    assert_eq!(val(&mut a, "show transaction_read_only"), "on");
    // ... and it turns into a replica of the new primary
    old.refresh().unwrap();
    assert_eq!(val(&mut a, "select sum(x) from t"), "3");
    assert_eq!(err(&mut a, "insert into t values (999)").code, "25006");

    exec(&mut b, "insert into t values (4)");
    new.checkpoint().unwrap();
    drop((a, b, old, new));
    let engine = Engine::open_store(store).unwrap();
    let mut s = Session::new(engine);
    assert_eq!(flat(&mut s, "select x from t order by x"), vec!["1", "2", "4"]);
}

#[test]
fn stale_primary_cannot_checkpoint_over_new_one() {
    let store = mem();
    let old = Engine::open_store(store.clone()).unwrap();
    let mut a = Session::new(old.clone());
    exec(&mut a, "create table t (x int); insert into t values (1)");
    let new = Engine::open_store(store.clone()).unwrap();
    let mut b = Session::new(new.clone());
    exec(&mut b, "insert into t values (2)");
    new.checkpoint().unwrap();
    // the old primary never wrote again; its checkpoint must not win
    assert_eq!(old.checkpoint().unwrap_err().code, "25006");
    drop((a, b, old, new));
    let engine = Engine::open_store(store).unwrap();
    let mut s = Session::new(engine);
    assert_eq!(val(&mut s, "select sum(x) from t"), "3");
}

#[test]
fn local_directory_replica() {
    let dir = std::env::temp_dir().join(format!("pgrs-test-localrep-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let primary = Engine::open(&dir).unwrap();
    let mut p = Session::new(primary.clone());
    exec(&mut p, "create table t (x int)");
    exec(&mut p, "insert into t values (1)");
    let replica = Engine::open_replica(Arc::new(FsStore::new(&dir).unwrap()), None).unwrap();
    let mut r = Session::new(replica.clone());
    assert_eq!(val(&mut r, "select sum(x) from t"), "1");
    exec(&mut p, "insert into t values (2)");
    replica.refresh().unwrap();
    assert_eq!(val(&mut r, "select sum(x) from t"), "3");
    primary.checkpoint().unwrap();
    exec(&mut p, "insert into t values (4)");
    replica.refresh().unwrap();
    assert_eq!(val(&mut r, "select sum(x) from t"), "7");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn connection_limit_refuses_with_53300() {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};

    fn startup(addr: std::net::SocketAddr) -> (TcpStream, u8, Vec<u8>) {
        let mut c = TcpStream::connect(addr).unwrap();
        let mut body = Vec::new();
        body.extend_from_slice(&196608i32.to_be_bytes());
        body.extend_from_slice(b"user\0postgres\0\0");
        let mut pkt = ((body.len() + 4) as i32).to_be_bytes().to_vec();
        pkt.extend_from_slice(&body);
        c.write_all(&pkt).unwrap();
        let mut head = [0u8; 5];
        c.read_exact(&mut head).unwrap();
        let len = i32::from_be_bytes(head[1..5].try_into().unwrap()) as usize - 4;
        let mut rest = vec![0u8; len];
        c.read_exact(&mut rest).unwrap();
        (c, head[0], rest)
    }

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let engine = Engine::in_memory();
    std::thread::spawn(move || {
        pgrs::protocol::serve_listener(engine, listener, pgrs::protocol::ServeOptions { max_connections: 2, ..Default::default() }).unwrap();
    });
    let (c1, t1, _) = startup(addr);
    let (_c2, t2, _) = startup(addr);
    assert_eq!((t1, t2), (b'R', b'R'));
    let (_, t3, body) = startup(addr);
    assert_eq!(t3, b'E');
    let text = String::from_utf8_lossy(&body);
    assert!(text.contains("53300") && text.contains("too many clients") && text.contains("FATAL"), "{text}");
    // a slot frees up when a client leaves
    drop(c1);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let (_c, t, _) = startup(addr);
        if t == b'R' {
            break;
        }
        assert!(Instant::now() < deadline, "slot was not released");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Large tables are checkpointed as several segment objects, encoded and
/// loaded in parallel, with indexes bulk-built: a replica (or a restarted
/// primary) must see exactly what the primary sees.
#[test]
fn segmented_checkpoint_loads_the_same_data() {
    let store = mem();
    let primary = Engine::open_store(store.clone()).unwrap();
    let mut p = Session::new(primary.clone());
    exec(&mut p, "create table big (id int primary key, k int, s text, n numeric)");
    exec(&mut p, "create index big_k on big (k)");
    exec(&mut p, "create index big_sk on big (s, k)");
    exec(&mut p, "create table empty (x int primary key)");
    exec(&mut p, "create table small (x int)");
    exec(&mut p, "insert into small values (1), (null)");
    let rows = 150_000;
    for lo in (0..rows).step_by(10_000) {
        let vals: Vec<String> = (lo..lo + 10_000)
            .map(|i| {
                let k = if i % 97 == 0 { "null".to_string() } else { (i % 1000).to_string() };
                let s = if i % 89 == 0 { "null".to_string() } else { format!("'s{}'", i % 50) };
                format!("({i}, {k}, {s}, {}.{})", i % 7, if i % 2 == 0 { "50" } else { "5" })
            })
            .collect();
        exec(&mut p, &format!("insert into big values {}", vals.join(",")));
    }
    // holes and newer versions before the checkpoint renumbers tids
    exec(&mut p, "delete from big where id % 10 = 3");
    exec(&mut p, "update big set k = k + 1 where id % 10 = 4");
    drop(p);
    primary.checkpoint().unwrap();
    // big (the first table) is split into segments; the others have one each
    let objects = keys(&store, "base/");
    // (an empty table has no segment object)
    assert_eq!(objects.len(), 3 + 1, "{objects:?}");
    assert_eq!(objects.iter().filter(|k| k.contains('.')).count(), 2, "{objects:?}");

    let queries = [
        "select count(*), sum(id), sum(k), count(k), count(s) from big",
        "select k, count(*) from big where k between 10 and 12 group by k order by k",
        "select id from big where k is null order by id limit 5",
        "select id from big where s = 's7' and k = 7 order by id",
        "select id from big where s is null order by id desc limit 3",
        "select n, count(*) from big group by n order by n",
        "select id, k from big where id in (4, 13, 14, 149994, 149999) order by id",
        "select min(id), max(id) from big",
        "select count(*) from empty",
        "select x from small order by x",
    ];
    let mut p = Session::new(primary.clone());
    let expected: Vec<Vec<String>> = queries.iter().map(|q| flat(&mut p, q)).collect();
    let replica = Engine::open_replica(store.clone(), None).unwrap();
    let mut r = Session::new(replica.clone());
    for (q, want) in queries.iter().zip(&expected) {
        assert_eq!(&flat(&mut r, q), want, "{q}");
    }
    // the replica keeps following, with indexes that accept new entries
    exec(&mut p, "insert into big values (200000, 11, 's7', 1)");
    exec(&mut p, "update big set s = 's7' where id = 7");
    replica.refresh().unwrap();
    assert_eq!(flat(&mut r, "select id from big where k = 11 and id > 149000 order by id"), flat(&mut p, "select id from big where k = 11 and id > 149000 order by id"));
    assert_eq!(flat(&mut r, "select id from big where s = 's7' and k = 7 order by id"), flat(&mut p, "select id from big where s = 's7' and k = 7 order by id"));
    // a primary taking over loads the same image and enforces uniqueness
    drop(p);
    drop(primary);
    let next = Engine::open_store(store.clone()).unwrap();
    let mut n = Session::new(next);
    assert_eq!(err(&mut n, "insert into big values (5, 1, 'x', 1)").code, "23505");
    exec(&mut n, "insert into big values (3, 1, 'x', 1)"); // deleted before the checkpoint
    assert_eq!(val(&mut n, "select count(*) from big"), (rows - rows / 10 + 2).to_string());
}

/// Counts the GETs of heap images (what a full reload fetches), all GETs
/// and all LISTs.
struct CountingStore {
    inner: MemStore,
    heap_gets: AtomicUsize,
    heap_puts: AtomicUsize,
    gets: AtomicUsize,
    lists: AtomicUsize,
}

impl CountingStore {
    fn requests(&self) -> (usize, usize) {
        (self.gets.load(Ordering::SeqCst), self.lists.load(Ordering::SeqCst))
    }
}

impl BlobStore for CountingStore {
    fn get(&self, key: &str) -> pgrs::error::Result<Option<Vec<u8>>> {
        if key.starts_with("base/") {
            self.heap_gets.fetch_add(1, Ordering::SeqCst);
        }
        self.gets.fetch_add(1, Ordering::SeqCst);
        self.inner.get(key)
    }
    fn put(&self, key: &str, data: &[u8]) -> pgrs::error::Result<()> {
        if key.starts_with("base/") {
            self.heap_puts.fetch_add(1, Ordering::SeqCst);
        }
        self.inner.put(key, data)
    }
    fn put_new(&self, key: &str, data: &[u8]) -> pgrs::error::Result<bool> {
        self.inner.put_new(key, data)
    }
    fn delete(&self, key: &str) -> pgrs::error::Result<()> {
        self.inner.delete(key)
    }
    fn list(&self, prefix: &str) -> pgrs::error::Result<Vec<String>> {
        self.lists.fetch_add(1, Ordering::SeqCst);
        self.inner.list(prefix)
    }
    fn list_after(&self, prefix: &str, start_after: &str) -> pgrs::error::Result<Vec<String>> {
        self.lists.fetch_add(1, Ordering::SeqCst);
        self.inner.list_after(prefix, start_after)
    }
    fn describe(&self) -> String {
        "counting://".into()
    }
}

fn counting() -> (Arc<CountingStore>, Arc<dyn BlobStore>) {
    let c = Arc::new(CountingStore {
        inner: MemStore::default(),
        heap_gets: AtomicUsize::new(0),
        heap_puts: AtomicUsize::new(0),
        gets: AtomicUsize::new(0),
        lists: AtomicUsize::new(0),
    });
    (c.clone(), c)
}

/// Adding replicas must not multiply full reloads: a checkpoint that keeps
/// tuple ids lets every replica continue with the WAL, even one that had
/// not yet seen the last commits before it.
#[test]
fn replicas_follow_checkpoints_without_reloading() {
    let (counter, store) = counting();
    let primary = Engine::open_store(store.clone()).unwrap();
    let mut p = Session::new(primary.clone());
    exec(&mut p, "create table t (id int primary key, v int, s text)");
    exec(&mut p, "create index t_v on t (v)");
    let values: Vec<String> = (1..=2000).map(|i| format!("({i}, {}, 's{i}')", i % 17)).collect();
    exec(&mut p, &format!("insert into t values {}", values.join(", ")));
    primary.checkpoint().unwrap();
    let replicas: Vec<Arc<Engine>> = (0..10).map(|_| Engine::open_replica(store.clone(), None).unwrap()).collect();
    let loaded = counter.heap_gets.load(Ordering::SeqCst);
    assert!(loaded >= 10);

    let all = "select id, v, s from t order by id";
    for round in 0..4 {
        // holes from updates and deletes, a new table, a sequence
        exec(&mut p, &format!("update t set v = v + 1 where id % 5 = {round}"));
        exec(&mut p, &format!("delete from t where id % 97 = {round}"));
        exec(&mut p, &format!("create table u{round} (x serial, y text); insert into u{round} (y) values ('a'), ('b')"));
        // half of the replicas see these commits before the checkpoint
        for r in replicas.iter().step_by(2) {
            r.refresh().unwrap();
        }
        primary.checkpoint().unwrap();
        exec(&mut p, &format!("insert into t values ({}, 1, 'new'); update t set s = 'x' where id = {}", 10_000 + round, 50 + round));
        for r in &replicas {
            assert!(r.refresh().unwrap());
            let mut s = Session::new(r.clone());
            assert_eq!(flat(&mut s, all), flat(&mut p, all), "round {round}");
            assert_eq!(flat(&mut s, "select id from t where v = 3 order by id"), flat(&mut p, "select id from t where v = 3 order by id"));
            assert_eq!(flat(&mut s, &format!("select x, y from u{round} order by x")), vec!["1|a", "2|b"]);
        }
    }
    assert_eq!(counter.heap_gets.load(Ordering::SeqCst), loaded, "no replica reloaded the database");

    // a replica that missed more than one checkpoint's WAL reloads, and is right
    let late = &replicas[0];
    exec(&mut p, "insert into t values (20000, 2, 'late')");
    primary.checkpoint().unwrap();
    exec(&mut p, "insert into t values (20001, 2, 'later')");
    primary.checkpoint().unwrap();
    late.refresh().unwrap();
    assert!(counter.heap_gets.load(Ordering::SeqCst) > loaded);
    let mut s = Session::new(late.clone());
    assert_eq!(flat(&mut s, all), flat(&mut p, all));
}

/// Once removed versions leave many empty slots, a checkpoint renumbers
/// tuple ids; replicas notice the new tid epoch and reload.
#[test]
fn renumbering_checkpoint_makes_replicas_reload() {
    let (counter, store) = counting();
    let primary = Engine::open_store(store.clone()).unwrap();
    let mut p = Session::new(primary.clone());
    exec(&mut p, "create table t (id int primary key, v int)");
    for lo in (0..70_000).step_by(10_000) {
        let vals: Vec<String> = (lo..lo + 10_000).map(|i| format!("({i}, 0)")).collect();
        exec(&mut p, &format!("insert into t values {}", vals.join(",")));
    }
    let replica = Engine::open_replica(store.clone(), None).unwrap();
    let mut r = Session::new(replica.clone());
    // two updates of every row: more empty slots than live rows
    exec(&mut p, "update t set v = v + 1");
    exec(&mut p, "update t set v = v + 1");
    replica.refresh().unwrap();
    let before = counter.heap_gets.load(Ordering::SeqCst);
    primary.checkpoint().unwrap();
    // WAL after the checkpoint names tuples by their new tids
    exec(&mut p, "delete from t where id < 10; update t set v = -1 where id = 40000");
    replica.refresh().unwrap();
    assert!(counter.heap_gets.load(Ordering::SeqCst) > before, "the replica reloaded");
    let q = "select count(*), sum(v), min(id) from t";
    assert_eq!(flat(&mut r, q), flat(&mut p, q));
    assert_eq!(val(&mut r, "select v from t where id = 40000"), "-1");
    // ... and follows the next checkpoint (no renumbering) without reloading
    let before = counter.heap_gets.load(Ordering::SeqCst);
    exec(&mut p, "insert into t values (-5, 7)");
    primary.checkpoint().unwrap();
    exec(&mut p, "update t set v = 8 where id = -5");
    replica.refresh().unwrap();
    assert_eq!(counter.heap_gets.load(Ordering::SeqCst), before);
    assert_eq!(flat(&mut r, q), flat(&mut p, q));
}

/// Polling must stay cheap as replicas are added: an idle replica asks the
/// store with two GETs and no LIST (LISTs cost over ten times as much as
/// GETs on S3 and grow with the number of WAL objects kept), and one that
/// has something to read uses a single LIST of the newer keys.
#[test]
fn replica_polls_without_listing() {
    let (counter, store) = counting();
    let primary = Engine::open_store(store.clone()).unwrap();
    let mut p = Session::new(primary.clone());
    exec(&mut p, "create table t (id int primary key, v int)");
    exec(&mut p, "insert into t values (1, 1), (2, 2)");
    primary.checkpoint().unwrap();
    // many WAL objects kept (one per commit)
    for i in 3..300 {
        exec(&mut p, &format!("insert into t values ({i}, {i})"));
    }
    let replicas: Vec<Arc<Engine>> = (0..10).map(|_| Engine::open_replica(store.clone(), None).unwrap()).collect();
    let q = "select count(*), sum(v) from t";

    // idle: no LIST, two GETs per replica
    let before = counter.requests();
    for r in &replicas {
        assert!(!r.refresh().unwrap());
    }
    let after = counter.requests();
    assert_eq!(after.1 - before.1, 0, "no LIST while idle");
    assert_eq!(after.0 - before.0, 2 * replicas.len());

    // new commits: one LIST per replica, of the newer keys only
    for i in 300..305 {
        exec(&mut p, &format!("insert into t values ({i}, {i})"));
    }
    let before = counter.requests();
    for r in &replicas {
        assert!(r.refresh().unwrap());
        assert_eq!(flat(&mut Session::new(r.clone()), q), flat(&mut p, q));
    }
    let after = counter.requests();
    assert_eq!(after.1 - before.1, replicas.len());
    assert_eq!(after.0 - before.0, 5 * replicas.len(), "one GET per new WAL object");

    // checkpoints (without renumbering) are followed through their marks
    let heap_gets = counter.heap_gets.load(Ordering::SeqCst);
    for round in 0..3 {
        exec(&mut p, &format!("update t set v = v + 1 where id % 7 = {round}"));
        primary.checkpoint().unwrap();
        exec(&mut p, &format!("delete from t where id = {}", 10 + round));
        let before = counter.requests();
        for r in &replicas {
            assert!(r.refresh().unwrap());
            assert!(!r.refresh().unwrap());
            assert_eq!(flat(&mut Session::new(r.clone()), q), flat(&mut p, q), "round {round}");
        }
        assert_eq!(counter.requests().1 - before.1, replicas.len(), "round {round}");
    }
    assert_eq!(counter.heap_gets.load(Ordering::SeqCst), heap_gets, "no replica reloaded");

    // a replica whose WAL was deleted by later checkpoints notices and reloads
    let late = &replicas[0];
    exec(&mut p, "insert into t values (1000, 1)");
    primary.checkpoint().unwrap();
    exec(&mut p, "insert into t values (1001, 1)");
    primary.checkpoint().unwrap();
    exec(&mut p, "insert into t values (1002, 1)");
    late.refresh().unwrap();
    assert!(counter.heap_gets.load(Ordering::SeqCst) > heap_gets);
    assert_eq!(flat(&mut Session::new(late.clone()), q), flat(&mut p, q));
    // ... and polls cheaply again
    let before = counter.requests();
    assert!(!late.refresh().unwrap());
    assert_eq!(counter.requests().1, before.1);
}

/// A new primary marks where it takes over; a replica that follows the
/// WAL object by object passes the mark and keeps going.
#[test]
fn replica_follows_a_new_primary() {
    let store = mem();
    let primary = Engine::open_store(store.clone()).unwrap();
    let mut p = Session::new(primary.clone());
    exec(&mut p, "create table t (id int primary key, v int)");
    exec(&mut p, "insert into t values (1, 1)");
    let replica = Engine::open_replica(store.clone(), None).unwrap();
    exec(&mut p, "insert into t values (2, 2)");
    std::mem::forget(p);
    std::mem::forget(primary); // crash
    let next = Engine::open_store(store.clone()).unwrap();
    let mut n = Session::new(next);
    exec(&mut n, "insert into t values (3, 3); update t set v = 10 where id = 1");
    replica.refresh().unwrap();
    let q = "select id, v from t order by id";
    assert_eq!(flat(&mut Session::new(replica.clone()), q), vec!["1|10", "2|2", "3|3"]);
}

/// Heap GETs that wait until the WAL has been listed: a server that only
/// fetches the WAL after its heaps are in would never see the LIST.
struct WalFirstStore {
    inner: MemStore,
    gate: std::sync::Mutex<bool>,
    listed: std::sync::Condvar,
    armed: std::sync::atomic::AtomicBool,
    overlapped: std::sync::atomic::AtomicBool,
}

impl BlobStore for WalFirstStore {
    fn get(&self, key: &str) -> pgrs::error::Result<Option<Vec<u8>>> {
        if key.starts_with("base/") && self.armed.load(Ordering::SeqCst) {
            let g = self.gate.lock().unwrap();
            let (g, _) = self.listed.wait_timeout_while(g, Duration::from_secs(5), |listed| !*listed).unwrap();
            if *g {
                self.overlapped.store(true, Ordering::SeqCst);
            }
        }
        self.inner.get(key)
    }
    fn put(&self, key: &str, data: &[u8]) -> pgrs::error::Result<()> {
        self.inner.put(key, data)
    }
    fn put_new(&self, key: &str, data: &[u8]) -> pgrs::error::Result<bool> {
        self.inner.put_new(key, data)
    }
    fn delete(&self, key: &str) -> pgrs::error::Result<()> {
        self.inner.delete(key)
    }
    fn list(&self, prefix: &str) -> pgrs::error::Result<Vec<String>> {
        if prefix == "wal/" {
            *self.gate.lock().unwrap() = true;
            self.listed.notify_all();
        }
        self.inner.list(prefix)
    }
    fn describe(&self) -> String {
        "walfirst://".into()
    }
}

/// A new replica fetches the WAL after the checkpoint while it loads the
/// heap images, not after: with hundreds of WAL objects that is most of
/// the extra cold-start time. The result is the same as the primary's.
#[test]
fn replica_fetches_wal_while_loading_heaps() {
    let w = Arc::new(WalFirstStore {
        inner: MemStore::default(),
        gate: std::sync::Mutex::new(false),
        listed: std::sync::Condvar::new(),
        armed: std::sync::atomic::AtomicBool::new(false),
        overlapped: std::sync::atomic::AtomicBool::new(false),
    });
    let store: Arc<dyn BlobStore> = w.clone();
    let primary = Engine::open_store(store.clone()).unwrap();
    let mut p = Session::new(primary.clone());
    exec(&mut p, "create table t (id int primary key, v int)");
    exec(&mut p, "insert into t select g, g from generate_series(1, 1000) g");
    primary.checkpoint().unwrap();
    for i in 0..20 {
        exec(&mut p, &format!("update t set v = v + 1 where id % 20 = {i}"));
    }
    exec(&mut p, "insert into t values (1001, 0)");
    *w.gate.lock().unwrap() = false; // the primary has listed the WAL before
    w.armed.store(true, Ordering::SeqCst);
    let replica = Engine::open_replica(store.clone(), None).unwrap();
    assert!(w.overlapped.load(Ordering::SeqCst), "the WAL was listed before the heaps finished loading");
    let q = "select count(*), sum(v) from t";
    assert_eq!(flat(&mut Session::new(replica), q), flat(&mut p, q));
}

/// A new replica finds the checkpoint with one GET of the control record's
/// copy (no LIST before it can start fetching heaps), and a stale copy only
/// costs a fallback to the listing, never stale data.
#[test]
fn new_replica_starts_without_listing() {
    let (counter, store) = counting();
    let primary = Engine::open_store(store.clone()).unwrap();
    let mut p = Session::new(primary.clone());
    exec(&mut p, "create table t (id int primary key, v text)");
    exec(&mut p, "create index t_v on t (v)");
    exec(&mut p, "insert into t select g, 'v' || (g % 10) from generate_series(1, 1000) g");
    primary.checkpoint().unwrap();
    let hint = store.get("control-latest").unwrap().expect("checkpoint writes the copy");
    exec(&mut p, "insert into t values (1001, 'x')");
    let q = "select count(*), count(distinct v), max(id) from t";
    let want = flat(&mut p, q);

    // no WAL LIST either when there is none: count only the control LISTs
    let lists_before = counter.requests().1;
    let replica = Engine::open_replica(store.clone(), None).unwrap();
    assert_eq!(flat(&mut Session::new(replica.clone()), q), want);
    let lists = counter.requests().1 - lists_before;
    assert_eq!(lists, 1, "only the WAL is listed, not the control records");

    // the copy lags (an older checkpoint whose heaps were removed): the
    // replica notices and loads the newest checkpoint instead
    exec(&mut p, "update t set v = 'y' where id <= 10");
    primary.checkpoint().unwrap();
    exec(&mut p, "delete from t where id > 990");
    primary.checkpoint().unwrap();
    store.put("control-latest", &hint).unwrap();
    let want = flat(&mut p, q);
    let replica = Engine::open_replica(store.clone(), None).unwrap();
    assert_eq!(flat(&mut Session::new(replica.clone()), q), want);
    // and it keeps following the primary from there
    exec(&mut p, "insert into t values (2000, 'z')");
    replica.refresh().unwrap();
    assert_eq!(flat(&mut Session::new(replica.clone()), q), flat(&mut p, q));

    // a corrupt copy is ignored
    store.put("control-latest", b"garbage").unwrap();
    let replica = Engine::open_replica(store.clone(), None).unwrap();
    assert_eq!(flat(&mut Session::new(replica.clone()), q), flat(&mut p, q));
}

/// A checkpoint writes only the segments that changed since the last one
/// and names the earlier objects for the rest, so its cost (and the time it
/// holds up the primary) follows the writes, not the size of the database.
/// Replicas, new ones and a primary taking over read the mixed image.
#[test]
fn checkpoint_writes_only_changed_segments() {
    let (counts, store) = counting();
    let primary = Engine::open_store(store.clone()).unwrap();
    let mut p = Session::new(primary.clone());
    exec(&mut p, "create table big (id int primary key, v int)");
    exec(&mut p, "create table other (id int primary key, v text)");
    exec(&mut p, "insert into other values (1, 'x')");
    let rows = 300_000;
    for lo in (0..rows).step_by(20_000) {
        let vals: Vec<String> = (lo..lo + 20_000).map(|i| format!("({i}, {})", i % 100)).collect();
        exec(&mut p, &format!("insert into big values {}", vals.join(",")));
    }
    primary.checkpoint().unwrap();
    let full = counts.heap_puts.load(Ordering::SeqCst);
    assert!(full >= 6, "{full}"); // 5 segments of big, 1 of other
    let replica = Engine::open_replica(store.clone(), None).unwrap();

    // nothing changed: nothing is written, and the old objects stay
    counts.heap_puts.store(0, Ordering::SeqCst);
    primary.checkpoint().unwrap();
    assert_eq!(counts.heap_puts.load(Ordering::SeqCst), 0);

    // a few rows in one tid range (and an insert at the end): two segments
    exec(&mut p, "update big set v = -1 where id between 10 and 20");
    exec(&mut p, "delete from big where id = 30");
    exec(&mut p, "insert into big values (1000000, 7)");
    counts.heap_puts.store(0, Ordering::SeqCst);
    primary.checkpoint().unwrap();
    let puts = counts.heap_puts.load(Ordering::SeqCst);
    assert!(puts <= 2, "wrote {puts} of {full} segments");
    // the objects left are exactly the ones the newest checkpoint names
    let objects = keys(&store, "base/");
    assert_eq!(objects.len(), full, "{objects:?}");

    let queries = [
        "select count(*), sum(id), sum(v) from big",
        "select id, v from big where id between 8 and 32 order by id",
        "select v from big where id = 1000000",
        "select * from other",
    ];
    let expected: Vec<Vec<String>> = queries.iter().map(|q| flat(&mut p, q)).collect();
    replica.refresh().unwrap();
    let fresh = Engine::open_replica(store.clone(), None).unwrap();
    for engine in [&replica, &fresh] {
        let mut r = Session::new(engine.clone());
        for (q, want) in queries.iter().zip(&expected) {
            assert_eq!(&flat(&mut r, q), want, "{q}");
        }
    }
    // a primary taking over loads the mixed image and also writes only
    // what changed at its first checkpoint
    drop(p);
    drop(primary);
    let next = Engine::open_store(store.clone()).unwrap();
    let mut n = Session::new(next.clone());
    for (q, want) in queries.iter().zip(&expected) {
        assert_eq!(&flat(&mut n, q), want, "{q}");
    }
    exec(&mut n, "update other set v = 'y'");
    counts.heap_puts.store(0, Ordering::SeqCst);
    next.checkpoint().unwrap();
    assert_eq!(counts.heap_puts.load(Ordering::SeqCst), 1);
    drop(n);
    drop(next);
    let again = Engine::open_store(store.clone()).unwrap();
    assert_eq!(val(&mut Session::new(again), "select v from other"), "y");
}

/// Every kind of change between incremental checkpoints ends up in the
/// image: rolled back inserts, deletes that empty a range or a table,
/// ALTER TABLE, TRUNCATE, DROP and a renumbering checkpoint. (Debug builds
/// also check at each checkpoint that every range not marked dirty encodes
/// to the bytes of the object kept for it.)
#[test]
fn incremental_checkpoints_track_every_change() {
    let store = mem();
    let primary = Engine::open_store(store.clone()).unwrap();
    let mut p = Session::new(primary.clone());
    exec(&mut p, "create table a (id int primary key, v text)");
    exec(&mut p, "create table b (id int, w int)");
    exec(&mut p, "create table c (x int)");
    let vals: Vec<String> = (0..140_000).map(|i| format!("({i}, 'v{i}')")).collect();
    exec(&mut p, &format!("insert into a values {}", vals.join(",")));
    exec(&mut p, "insert into b select g, g * 2 from generate_series(1, 1000) g");
    exec(&mut p, "insert into c values (1), (2)");
    let check = |p: &mut Session| {
        primary.checkpoint().unwrap();
        let queries = [
            "select count(*), sum(id), max(v) from a",
            "select count(*), sum(id) from b",
            "select * from b order by id",
            "select * from information_schema.columns where table_name = 'b' order by ordinal_position",
            "select table_name from information_schema.tables order by 1",
        ];
        let fresh = Engine::open_replica(store.clone(), None).unwrap();
        let mut r = Session::new(fresh);
        for q in queries {
            assert_eq!(flat(&mut r, q), flat(p, q), "{q}");
        }
    };
    check(&mut p);
    exec(&mut p, "begin");
    exec(&mut p, "insert into a values (500000, 'gone')");
    exec(&mut p, "rollback");
    exec(&mut p, "delete from a where id < 65536"); // empties the first range
    check(&mut p);
    exec(&mut p, "alter table b add column z int default 7");
    exec(&mut p, "update b set z = 8 where id = 3");
    check(&mut p);
    exec(&mut p, "alter table b drop column w");
    exec(&mut p, "truncate c");
    check(&mut p);
    exec(&mut p, "drop table c");
    exec(&mut p, "delete from b");
    check(&mut p);
    // enough holes to renumber the tids, then more changes on top
    exec(&mut p, "delete from a where id % 3 <> 0");
    check(&mut p);
    exec(&mut p, "insert into a values (1000001, 'new'), (1000002, 'newer')");
    exec(&mut p, "update a set v = 'changed' where id = 99999");
    check(&mut p);
    // a primary taking over writes on top of the image it loaded
    drop(p);
    drop(primary);
    let next = Engine::open_store(store.clone()).unwrap();
    let mut n = Session::new(next.clone());
    exec(&mut n, "update a set v = 'again' where id = 99999");
    exec(&mut n, "insert into b values (1, 1)");
    next.checkpoint().unwrap();
    let mut r = Session::new(Engine::open_replica(store.clone(), None).unwrap());
    for q in ["select count(*), sum(id), max(v) from a", "select v from a where id = 99999", "select * from b"] {
        assert_eq!(flat(&mut r, q), flat(&mut n, q), "{q}");
    }
}

#[test]
fn replica_applies_rows_without_stalling_queries() {
    let store = mem();
    let primary = Engine::open_store(store.clone()).unwrap();
    let mut p = Session::new(primary.clone());
    exec(&mut p, "create table a (id int primary key)");
    exec(&mut p, "create table b (id int primary key, v text)");
    exec(&mut p, "insert into a values (1); insert into b values (1, 'x')");
    let replica = Engine::open_replica(store.clone(), None).unwrap();
    let oid_a = replica.read().table_oid("a").unwrap();
    assert!(oid_a < replica.read().table_oid("b").unwrap());

    // A long query on "a" (holding its lock) while the primary changes "b":
    // the replica applies the change at once, and queries on "b" see it
    // without waiting for the long query.
    let (hold_tx, hold_rx) = std::sync::mpsc::channel::<()>();
    let (held_tx, held_rx) = std::sync::mpsc::channel::<()>();
    let r2 = replica.clone();
    let long_query = std::thread::spawn(move || {
        let st = r2.read();
        let _locks = st.lock_tables(&[oid_a], &[]);
        held_tx.send(()).unwrap();
        hold_rx.recv().unwrap();
    });
    held_rx.recv().unwrap();
    exec(&mut p, "insert into b values (2, 'y'); update b set v = 'X' where id = 1; insert into b values (3, 'z')");
    exec(&mut p, "delete from b where id = 3");
    let r3 = replica.clone();
    let refresher = std::thread::spawn(move || r3.refresh().unwrap());
    let started = Instant::now();
    while !refresher.is_finished() {
        assert!(started.elapsed() < Duration::from_secs(10), "refresh waited for a query on another table");
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(refresher.join().unwrap());
    let mut r = Session::new(replica.clone());
    assert_eq!(flat(&mut r, "select id, v from b order by id"), vec!["1|X", "2|y"]);

    // A change to "a" itself waits for the long query, and then applies
    // (the transaction touching both tables appears whole).
    exec(&mut p, "begin; insert into a values (2); insert into b values (4, 'w'); commit");
    let r4 = replica.clone();
    let refresher = std::thread::spawn(move || r4.refresh().unwrap());
    std::thread::sleep(Duration::from_millis(50));
    assert!(!refresher.is_finished(), "a table being read is not changed under the query");
    // "b" is not changed yet either (the record is applied as a whole), and
    // can still be read: tables are locked in OID order, "a" first
    assert_eq!(flat(&mut r, "select count(*) from b"), vec!["2"]);
    hold_tx.send(()).unwrap();
    long_query.join().unwrap();
    assert!(refresher.join().unwrap());
    assert_eq!(flat(&mut r, "select (select count(*) from a), (select count(*) from b)"), vec!["2|3"]);

    // DDL still goes through exclusive access, and rows after it apply too
    exec(&mut p, "alter table b add column n int");
    exec(&mut p, "insert into b values (5, 'v', 7)");
    assert!(replica.refresh().unwrap());
    assert_eq!(flat(&mut r, "select id, n from b where n is not null"), vec!["5|7"]);
    // and across a checkpoint (marks, row counts) the replica stays in step
    primary.checkpoint().unwrap();
    exec(&mut p, "insert into a values (3)");
    assert!(replica.refresh().unwrap());
    assert_eq!(flat(&mut r, "select count(*) from a"), vec!["3"]);
    assert_eq!(flat(&mut p, "select count(*) from b"), flat(&mut r, "select count(*) from b"));
}

/// A store whose WAL writes take a little while (so concurrent commits
/// overlap, as over a network) and whose deletes can be held back.
struct LoadStore {
    inner: MemStore,
    wal_delay: Duration,
    hold_deletes: std::sync::atomic::AtomicBool,
    checkpoints: AtomicUsize,
    deletes: AtomicUsize,
}

impl LoadStore {
    fn new(wal_delay: Duration) -> Arc<LoadStore> {
        Arc::new(LoadStore {
            inner: MemStore::default(),
            wal_delay,
            hold_deletes: std::sync::atomic::AtomicBool::new(false),
            checkpoints: AtomicUsize::new(0),
            deletes: AtomicUsize::new(0),
        })
    }
}

impl BlobStore for LoadStore {
    fn get(&self, key: &str) -> pgrs::error::Result<Option<Vec<u8>>> {
        self.inner.get(key)
    }
    fn put(&self, key: &str, data: &[u8]) -> pgrs::error::Result<()> {
        self.inner.put(key, data)
    }
    fn put_new(&self, key: &str, data: &[u8]) -> pgrs::error::Result<bool> {
        if key.starts_with("wal/") {
            std::thread::sleep(self.wal_delay);
        }
        let created = self.inner.put_new(key, data)?;
        if created && key.starts_with("control/") {
            self.checkpoints.fetch_add(1, Ordering::SeqCst);
        }
        Ok(created)
    }
    fn delete(&self, key: &str) -> pgrs::error::Result<()> {
        while self.hold_deletes.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(1));
        }
        self.deletes.fetch_add(1, Ordering::SeqCst);
        self.inner.delete(key)
    }
    fn list(&self, prefix: &str) -> pgrs::error::Result<Vec<String>> {
        self.inner.list(prefix)
    }
    fn describe(&self) -> String {
        "load://".into()
    }
}

/// Under a steady stream of overlapping transactions there is never a
/// moment with none running, which a checkpoint needs. Once one is due,
/// new transactions wait for the running ones to end, so it still happens
/// (and the WAL a new replica must replay stays bounded); every commit
/// makes it into the image or the WAL after it.
#[test]
fn checkpoints_run_under_steady_load() {
    let load = LoadStore::new(Duration::from_millis(5));
    let store: Arc<dyn BlobStore> = load.clone();
    let primary = Engine::open_store(store.clone()).unwrap();
    let mut s = Session::new(primary.clone());
    exec(&mut s, "create table t (id int primary key, v int)");
    let vals: Vec<String> = (0..128).map(|i| format!("({i}, 0)")).collect();
    exec(&mut s, &format!("insert into t values {}", vals.join(",")));
    primary.checkpoint().unwrap();
    let before = load.checkpoints.load(Ordering::SeqCst);

    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let writers: Vec<_> = (0..8)
        .map(|w| {
            let (stop, primary) = (stop.clone(), primary.clone());
            std::thread::spawn(move || {
                let mut s = Session::new(primary);
                let mut n = 0u64;
                while !stop.load(Ordering::SeqCst) {
                    exec(&mut s, &format!("update t set v = v + 1 where id = {}", w * 16 + n % 16));
                    n += 1;
                }
                n
            })
        })
        .collect();
    let start = Instant::now();
    // (before the gate, a run like this saw a checkpoint only when the
    // writers happened to pause together)
    while load.checkpoints.load(Ordering::SeqCst) < before + 2 && start.elapsed() < Duration::from_secs(60) {
        std::thread::sleep(Duration::from_millis(20));
    }
    stop.store(true, Ordering::SeqCst);
    let commits: u64 = writers.into_iter().map(|w| w.join().unwrap()).sum();
    assert!(load.checkpoints.load(Ordering::SeqCst) >= before + 2, "no checkpoint under load ({commits} commits)");
    assert!(commits > 500);
    assert_eq!(val(&mut s, "select sum(v) from t"), commits.to_string());
    drop(s);
    drop(primary);
    let reopened = Engine::open_store(store).unwrap();
    let mut s = Session::new(reopened);
    assert_eq!(val(&mut s, "select sum(v) from t"), commits.to_string());
}

/// A session idle in a transaction keeps a checkpoint from starting; the
/// others wait for it at most briefly, once, and the checkpoint runs as
/// soon as that transaction ends.
#[test]
fn idle_transaction_does_not_stall_commits() {
    let load = LoadStore::new(Duration::ZERO);
    let store: Arc<dyn BlobStore> = load.clone();
    let primary = Engine::open_store(store).unwrap();
    let mut s = Session::new(primary.clone());
    exec(&mut s, "create table t (id int primary key, v int)");
    exec(&mut s, "insert into t values (1, 0), (2, 0)");
    primary.checkpoint().unwrap();
    let before = load.checkpoints.load(Ordering::SeqCst);
    let mut idle = Session::new(primary.clone());
    exec(&mut idle, "begin; update t set v = 100 where id = 2");
    let mut slow = 0;
    let mut slowest = Duration::ZERO;
    for _ in 0..700 {
        let t0 = Instant::now();
        exec(&mut s, "update t set v = v + 1 where id = 1");
        let took = t0.elapsed();
        slowest = slowest.max(took);
        if took > Duration::from_millis(300) {
            slow += 1;
        }
    }
    assert!(slow <= 2, "{slow} commits waited for the idle transaction");
    assert!(slowest < Duration::from_secs(3), "{slowest:?}");
    assert_eq!(load.checkpoints.load(Ordering::SeqCst), before, "a checkpoint ran inside a transaction");
    exec(&mut idle, "commit");
    assert_eq!(load.checkpoints.load(Ordering::SeqCst), before + 1, "the checkpoint runs once it ends");
    assert_eq!(flat(&mut s, "select v from t order by id"), vec!["700", "100"]);
}

/// The deletes after a checkpoint (old WAL, control records, heap objects)
/// run in the background: commits go on while they are slow, and they do
/// get done.
#[test]
fn checkpoint_cleanup_does_not_block_commits() {
    let load = LoadStore::new(Duration::ZERO);
    let store: Arc<dyn BlobStore> = load.clone();
    let primary = Engine::open_store(store.clone()).unwrap();
    let mut s = Session::new(primary.clone());
    exec(&mut s, "create table t (id int primary key, v int)");
    exec(&mut s, "insert into t values (1, 0)");
    primary.checkpoint().unwrap();
    let first = load.checkpoints.load(Ordering::SeqCst);
    load.hold_deletes.store(true, Ordering::SeqCst);
    // let the cleanup finish even if an assertion fails, so the test ends
    struct Release(Arc<LoadStore>);
    impl Drop for Release {
        fn drop(&mut self) {
            self.0.hold_deletes.store(false, Ordering::SeqCst);
        }
    }
    let release = Release(load.clone());
    let deleted = load.deletes.load(Ordering::SeqCst);
    let mut n = 0;
    while load.checkpoints.load(Ordering::SeqCst) == first {
        exec(&mut s, "update t set v = v + 1 where id = 1");
        n += 1;
        assert!(n < 2000, "no automatic checkpoint");
    }
    // its cleanup is stuck on a delete; commits are not
    let t0 = Instant::now();
    for _ in 0..50 {
        exec(&mut s, "update t set v = v + 1 where id = 1");
    }
    assert!(t0.elapsed() < Duration::from_secs(5), "{:?}", t0.elapsed());
    assert_eq!(load.deletes.load(Ordering::SeqCst), deleted);
    assert_eq!(keys(&store, "control/").len(), 2, "the old control record waits for the cleanup");
    drop(release);
    // a second automatic checkpoint deletes the WAL the first one covered
    let second = load.checkpoints.load(Ordering::SeqCst);
    while load.checkpoints.load(Ordering::SeqCst) == second {
        exec(&mut s, "update t set v = v + 1 where id = 1");
        n += 1;
    }
    let total = n + 50;
    drop(s);
    drop(primary); // waits for the cleanups
    assert_eq!(keys(&store, "control/").len(), 1);
    let wal = keys(&store, "wal/").len();
    assert!(wal < total * 2 / 3, "{wal} WAL objects left of {total}");
    let reopened = Engine::open_store(store).unwrap();
    let mut s = Session::new(reopened);
    assert_eq!(val(&mut s, "select v from t"), total.to_string());
}

/// Password logins are verified against a SCRAM secret derived once per
/// server (as PostgreSQL's pg_authid), not by running PBKDF2 on every
/// login: a reconnect storm after scaling the application out must not
/// saturate the server's CPU. Every login sees the same salt, right
/// passwords get in, wrong ones get 28P01, and a few hundred logins take
/// far less CPU than one PBKDF2 per login would.
#[test]
fn password_logins_do_not_rerun_pbkdf2() {
    use pgrs::scram::{b64_decode, b64_encode, pbkdf2_sha256};
    use pgrs::sha256::{hmac_sha256, sha256};
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};

    fn read_msg(s: &mut TcpStream) -> (u8, Vec<u8>) {
        let mut head = [0u8; 5];
        s.read_exact(&mut head).unwrap();
        let len = i32::from_be_bytes(head[1..5].try_into().unwrap()) as usize - 4;
        let mut body = vec![0u8; len];
        s.read_exact(&mut body).unwrap();
        (head[0], body)
    }
    fn send(s: &mut TcpStream, tag: u8, body: &[u8]) {
        let mut m = vec![tag];
        m.extend_from_slice(&((body.len() + 4) as i32).to_be_bytes());
        m.extend_from_slice(body);
        s.write_all(&m).unwrap();
    }
    /// Log in; returns the salt the server offered and whether it let us in.
    fn login(addr: std::net::SocketAddr, password: &str, salted: &mut Option<(Vec<u8>, [u8; 32])>) -> (Vec<u8>, bool) {
        let mut s = TcpStream::connect(addr).unwrap();
        let mut body = 196608i32.to_be_bytes().to_vec();
        body.extend_from_slice(b"user\0alice\0\0");
        let mut pkt = ((body.len() + 4) as i32).to_be_bytes().to_vec();
        pkt.extend_from_slice(&body);
        s.write_all(&pkt).unwrap();
        let (t, b) = read_msg(&mut s);
        assert!(t == b'R' && b[..4] == 10i32.to_be_bytes());
        let first_bare = "n=alice,r=clientnonce123";
        let first = format!("n,,{first_bare}");
        let mut m = b"SCRAM-SHA-256\0".to_vec();
        m.extend_from_slice(&(first.len() as i32).to_be_bytes());
        m.extend_from_slice(first.as_bytes());
        send(&mut s, b'p', &m);
        let (t, b) = read_msg(&mut s);
        assert_eq!(t, b'R');
        let server_first = String::from_utf8(b[4..].to_vec()).unwrap();
        let field = |k: &str| server_first.split(',').find_map(|p| p.strip_prefix(k)).unwrap().to_string();
        let (nonce, salt) = (field("r="), b64_decode(&field("s=")).unwrap());
        assert!(nonce.starts_with("clientnonce123") && nonce.len() > 20);
        let key = match salted {
            Some((s, k)) if *s == salt => *k,
            _ => {
                let k = pbkdf2_sha256(password.as_bytes(), &salt, field("i=").parse().unwrap());
                *salted = Some((salt.clone(), k));
                k
            }
        };
        let without = format!("c=biws,r={nonce}");
        let auth = format!("{first_bare},{server_first},{without}");
        let ck = hmac_sha256(&key, b"Client Key");
        let sig = hmac_sha256(&sha256(&ck), auth.as_bytes());
        let proof: Vec<u8> = ck.iter().zip(sig).map(|(a, b)| a ^ b).collect();
        send(&mut s, b'p', format!("{without},p={}", b64_encode(&proof)).as_bytes());
        let (t, b) = read_msg(&mut s);
        if t == b'E' {
            let text = String::from_utf8_lossy(&b);
            assert!(text.contains("28P01") && text.contains("password authentication failed for user \"alice\""), "{text}");
            return (salt, false);
        }
        assert!(t == b'R' && b[..4] == 12i32.to_be_bytes());
        let sk = hmac_sha256(&key, b"Server Key");
        assert_eq!(String::from_utf8_lossy(&b[4..]), format!("v={}", b64_encode(&hmac_sha256(&sk, auth.as_bytes()))));
        let (t, b) = read_msg(&mut s);
        assert!(t == b'R' && b[..4] == 0i32.to_be_bytes());
        loop {
            if read_msg(&mut s).0 == b'Z' {
                break;
            }
        }
        send(&mut s, b'Q', b"select 41 + 1\0");
        let mut saw = false;
        loop {
            let (t, b) = read_msg(&mut s);
            saw |= t == b'D' && b.ends_with(b"42");
            if t == b'Z' {
                break;
            }
        }
        assert!(saw);
        (salt, true)
    }

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let engine = Engine::in_memory();
    std::thread::spawn(move || {
        let opts = pgrs::protocol::ServeOptions { password: Some("s3cret".into()), ..Default::default() };
        pgrs::protocol::serve_listener(engine, listener, opts).unwrap();
    });
    let mut cache = None;
    let (salt, ok) = login(addr, "s3cret", &mut cache);
    assert!(ok);
    let mut wrong = None;
    assert_eq!(login(addr, "S3cret", &mut wrong), (salt.clone(), false));
    // one PBKDF2 here costs about as much as all the logins below together
    // should on the server; with a per-login PBKDF2 they take 200x that
    let t = Instant::now();
    pbkdf2_sha256(b"s3cret", &salt, 4096);
    let one = t.elapsed();
    let t = Instant::now();
    for _ in 0..200 {
        assert_eq!(login(addr, "s3cret", &mut cache), (salt.clone(), true));
    }
    let logins = t.elapsed();
    assert!(logins < one * 60, "200 logins took {logins:?}; one PBKDF2 takes {one:?}");
}
