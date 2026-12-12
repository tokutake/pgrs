//! Replica cold start: how long a new replica takes to become ready.
//! usage: cargo run --release --example coldstart [ROWS] [TABLES] [s3]
//! With `s3`, every request to the store takes 20 ms plus the transfer at
//! 100 MB/s per stream, roughly what one S3 GET gets within a region.
use pgrs::engine::{Engine, Session};
use pgrs::storage::blob::{BlobStore, MemStore};
use std::sync::Arc;
use std::time::Instant;

struct SlowStore(MemStore);

impl SlowStore {
    fn wait(bytes: usize) {
        std::thread::sleep(std::time::Duration::from_micros(20_000 + bytes as u64 / 100));
    }
}

impl BlobStore for SlowStore {
    fn get(&self, key: &str) -> pgrs::error::Result<Option<Vec<u8>>> {
        let r = self.0.get(key)?;
        Self::wait(r.as_ref().map_or(0, |d| d.len()));
        Ok(r)
    }
    fn put(&self, key: &str, data: &[u8]) -> pgrs::error::Result<()> {
        Self::wait(data.len());
        self.0.put(key, data)
    }
    fn put_new(&self, key: &str, data: &[u8]) -> pgrs::error::Result<bool> {
        Self::wait(data.len());
        self.0.put_new(key, data)
    }
    fn delete(&self, key: &str) -> pgrs::error::Result<()> {
        self.0.delete(key)
    }
    fn list(&self, prefix: &str) -> pgrs::error::Result<Vec<String>> {
        Self::wait(0);
        self.0.list(prefix)
    }
    fn describe(&self) -> String {
        "slow://".into()
    }
}

fn main() {
    let rows: usize = std::env::args().nth(1).and_then(|v| v.parse().ok()).unwrap_or(1_000_000);
    let tables: usize = std::env::args().nth(2).and_then(|v| v.parse().ok()).unwrap_or(4);
    let store: Arc<dyn BlobStore> = if std::env::args().nth(3).as_deref() == Some("s3") {
        Arc::new(SlowStore(MemStore::default()))
    } else {
        Arc::new(MemStore::default())
    };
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
}
