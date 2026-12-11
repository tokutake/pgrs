//! How many commits per second one primary sustains when many clients
//! write at once, with an object store that takes `LATENCY_MS` per request
//! (S3 / R2 are typically 20-60 ms for a small PUT).
//!
//!   cargo run --release --example write_burst [LATENCY_MS|disk] [CLIENTS...]
//!
//! `disk` uses a local data directory (WAL file + fsync) instead.
use pgrs::engine::{Engine, Session};
use pgrs::error::Result;
use pgrs::storage::blob::{BlobStore, MemStore};
use std::sync::Arc;
use std::time::{Duration, Instant};

struct Slow(MemStore, Duration, std::sync::atomic::AtomicUsize);

impl BlobStore for Slow {
    fn get(&self, k: &str) -> Result<Option<Vec<u8>>> {
        std::thread::sleep(self.1);
        self.0.get(k)
    }
    fn put(&self, k: &str, d: &[u8]) -> Result<()> {
        std::thread::sleep(self.1);
        self.0.put(k, d)
    }
    fn put_new(&self, k: &str, d: &[u8]) -> Result<bool> {
        self.2.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        std::thread::sleep(self.1);
        self.0.put_new(k, d)
    }
    fn delete(&self, k: &str) -> Result<()> {
        std::thread::sleep(self.1);
        self.0.delete(k)
    }
    fn list(&self, p: &str) -> Result<Vec<String>> {
        std::thread::sleep(self.1);
        self.0.list(p)
    }
    fn describe(&self) -> String {
        "slow memory".into()
    }
}

fn main() {
    let mut args = std::env::args().skip(1);
    let first = args.next().unwrap_or_else(|| "30".into());
    let disk = first == "disk";
    let latency: u64 = if disk { 0 } else { first.parse().unwrap() };
    let mut clients: Vec<usize> = args.map(|a| a.parse().unwrap()).collect();
    if clients.is_empty() {
        clients = vec![1, 10, 100, 1000];
    }
    if disk {
        println!("local data directory");
    } else {
        println!("object store latency {latency} ms per request");
    }
    println!("{:>8} {:>12} {:>14} {:>14} {:>10}", "clients", "commits/s", "median ms", "p99 ms", "WAL PUTs");
    for n in clients {
        let store = Arc::new(Slow(MemStore::default(), Duration::from_millis(latency), Default::default()));
        let dir = std::env::temp_dir().join(format!("pgrs-write-burst-{}-{n}", std::process::id()));
        let engine = if disk { Engine::open(&dir).unwrap() } else { Engine::open_store(store.clone()).unwrap() };
        Session::new(engine.clone()).execute("create table t (id int primary key, client int, v text)");
        let per_client = (2000 / n).max(3);
        let start = Instant::now();
        let handles: Vec<_> = (0..n)
            .map(|c| {
                let engine = engine.clone();
                std::thread::spawn(move || {
                    let mut s = Session::new(engine);
                    let mut lat = Vec::new();
                    for i in 0..per_client {
                        let t = Instant::now();
                        for r in s.execute(&format!("insert into t values ({}, {c}, 'x')", c * 100_000 + i)) {
                            r.unwrap();
                        }
                        lat.push(t.elapsed());
                    }
                    lat
                })
            })
            .collect();
        let mut lat: Vec<Duration> = handles.into_iter().flat_map(|h| h.join().unwrap()).collect();
        let secs = start.elapsed().as_secs_f64();
        lat.sort();
        let ms = |d: Duration| d.as_secs_f64() * 1000.0;
        println!(
            "{n:>8} {:>12.0} {:>14.1} {:>14.1} {:>10}",
            lat.len() as f64 / secs,
            ms(lat[lat.len() / 2]),
            ms(lat[lat.len() * 99 / 100]),
            store.2.load(std::sync::atomic::Ordering::Relaxed)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
