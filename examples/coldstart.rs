//! Replica cold start: how long a new replica takes to become ready.
//! usage: cargo run --release --example coldstart [ROWS] [TABLES] [s3]
//! With `s3`, every request to the store takes 20 ms plus the transfer at
//! 100 MB/s per stream, roughly what one S3 GET gets within a region.
//! It then measures what an existing replica does when the primary writes
//! a checkpoint: how long its refresh takes and how many bytes it fetches,
//! and how long the primary's checkpoints take and how much they write.
use pgrs::engine::{Engine, Session};
use pgrs::storage::blob::{BlobStore, MemStore};
use std::sync::Arc;
use std::time::Instant;

struct SlowStore(MemStore, bool);

static FETCHED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static WRITTEN: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

impl SlowStore {
    fn wait(&self, bytes: usize) {
        if !self.1 {
            return;
        }
        std::thread::sleep(std::time::Duration::from_micros(20_000 + bytes as u64 / 100));
    }
}

impl BlobStore for SlowStore {
    fn get(&self, key: &str) -> pgrs::error::Result<Option<Vec<u8>>> {
        let r = self.0.get(key)?;
        let n = r.as_ref().map_or(0, |d| d.len());
        FETCHED.fetch_add(n, std::sync::atomic::Ordering::Relaxed);
        self.wait(n);
        Ok(r)
    }
    fn put(&self, key: &str, data: &[u8]) -> pgrs::error::Result<()> {
        if key.starts_with("base/") {
            WRITTEN.fetch_add(data.len(), std::sync::atomic::Ordering::Relaxed);
        }
        self.wait(data.len());
        self.0.put(key, data)
    }
    fn put_new(&self, key: &str, data: &[u8]) -> pgrs::error::Result<bool> {
        self.wait(data.len());
        self.0.put_new(key, data)
    }
    fn delete(&self, key: &str) -> pgrs::error::Result<()> {
        self.0.delete(key)
    }
    fn list(&self, prefix: &str) -> pgrs::error::Result<Vec<String>> {
        self.wait(0);
        self.0.list(prefix)
    }
    fn describe(&self) -> String {
        "slow://".into()
    }
}

fn main() {
    let rows: usize = std::env::args().nth(1).and_then(|v| v.parse().ok()).unwrap_or(1_000_000);
    let tables: usize = std::env::args().nth(2).and_then(|v| v.parse().ok()).unwrap_or(4);
    let slow = std::env::args().nth(3).as_deref() == Some("s3");
    let store: Arc<dyn BlobStore> = Arc::new(SlowStore(MemStore::default(), slow));
    let primary = Engine::open_store(store.clone()).unwrap();
    let mut s = Session::new(primary.clone());
    for t in 0..tables {
        let n = rows / tables;
        for r in s.execute(&format!("create table t{t} (id int primary key, k int, v text); create index t{t}_k on t{t} (k)")) {
            r.unwrap();
        }
        for chunk in (1..=n).collect::<Vec<_>>().chunks(10_000) {
            let vals: Vec<String> = chunk.iter().map(|g| format!("({g}, {}, 'value {g}')", g % 1000)).collect();
            for r in s.execute(&format!("insert into t{t} values {}", vals.join(","))) {
                r.unwrap();
            }
        }
    }
    drop(s);
    let t0 = Instant::now();
    primary.checkpoint().unwrap();
    println!("checkpoint in {:?} ({} heap objects)", t0.elapsed(), store.list("base/").unwrap().len());
    for _ in 0..3 {
        let t0 = Instant::now();
        let r = Engine::open_replica(store.clone(), None).unwrap();
        println!("replica ready in {:?}", t0.elapsed());
        drop(r);
    }
    // an existing replica follows the primary through a checkpoint
    let replica = Engine::open_replica(store.clone(), None).unwrap();
    let mut s = Session::new(primary.clone());
    for round in 0..3 {
        for r in s.execute(&format!("update t0 set k = k + 1 where id % 1000 = {round}; insert into t0 values ({}, 1, 'new')", rows + 1 + round)) {
            r.unwrap();
        }
        WRITTEN.store(0, std::sync::atomic::Ordering::Relaxed);
        let t0 = Instant::now();
        primary.checkpoint().unwrap();
        println!("checkpoint in {:?}, writing {} KB of heap", t0.elapsed(), WRITTEN.load(std::sync::atomic::Ordering::Relaxed) / 1024);
        FETCHED.store(0, std::sync::atomic::Ordering::Relaxed);
        let t0 = Instant::now();
        replica.refresh().unwrap();
        println!(
            "replica followed a checkpoint in {:?}, fetching {} KB",
            t0.elapsed(),
            FETCHED.load(std::sync::atomic::Ordering::Relaxed) / 1024
        );
    }
    // a checkpoint after writes to a hot range of ids (recent rows), the
    // usual shape of an OLTP write load
    for round in 0..3 {
        let lo = rows / tables - 2000 + round * 500;
        for r in s.execute(&format!("update t{} set k = k + 1 where id between {lo} and {}", round % tables, lo + 250)) {
            r.unwrap();
        }
        WRITTEN.store(0, std::sync::atomic::Ordering::Relaxed);
        let t0 = Instant::now();
        primary.checkpoint().unwrap();
        println!("checkpoint after 250 hot rows in {:?}, writing {} KB of heap", t0.elapsed(), WRITTEN.load(std::sync::atomic::Ordering::Relaxed) / 1024);
    }
    // a new replica that starts while the primary has written WAL since its
    // last checkpoint (on average half of the 500 objects that trigger one)
    let wal_objects: usize = std::env::var("WAL_OBJECTS").ok().and_then(|v| v.parse().ok()).unwrap_or(250);
    primary.checkpoint().unwrap();
    for i in 0..wal_objects {
        for r in s.execute(&format!("update t{} set k = k + 1 where id % 2000 = {}", i % tables, i % 2000)) {
            r.unwrap();
        }
    }
    println!("wrote {} WAL objects ({} KB) after the checkpoint", store.list("wal/").unwrap().len(), {
        let keys = store.list("wal/").unwrap();
        keys.iter().map(|k| store.get(k).unwrap().map_or(0, |d| d.len())).sum::<usize>() / 1024
    });
    for _ in 0..3 {
        let t0 = Instant::now();
        let r = Engine::open_replica(store.clone(), None).unwrap();
        println!("replica with a WAL tail ready in {:?}", t0.elapsed());
        drop(r);
    }
}
