//! Commits on the primary while its checkpoints run: how long single-row
//! updates take when the store answers every request (GET, PUT, DELETE and
//! LIST alike) in 20 ms, roughly an object store within a region.
//! usage: cargo run --release --example checkpoint_stall [SECONDS] [WRITERS]
//! Checkpoints start by themselves (after 500 WAL objects), as in production.
use pgrs::engine::{Engine, Session};
use pgrs::storage::blob::{BlobStore, MemStore};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

struct SlowStore(Arc<MemStore>);

static CHECKPOINTS: AtomicUsize = AtomicUsize::new(0);
static DELETES: AtomicUsize = AtomicUsize::new(0);

fn wait(bytes: usize) {
    std::thread::sleep(Duration::from_micros(20_000 + bytes as u64 / 100));
}

impl BlobStore for SlowStore {
    fn get(&self, key: &str) -> pgrs::error::Result<Option<Vec<u8>>> {
        let r = self.0.get(key)?;
        wait(r.as_ref().map_or(0, |d| d.len()));
        Ok(r)
    }
    fn put(&self, key: &str, data: &[u8]) -> pgrs::error::Result<()> {
        wait(data.len());
        self.0.put(key, data)
    }
    fn put_new(&self, key: &str, data: &[u8]) -> pgrs::error::Result<bool> {
        if key.starts_with("control/") {
            CHECKPOINTS.fetch_add(1, Ordering::Relaxed);
        }
        wait(data.len());
        self.0.put_new(key, data)
    }
    fn delete(&self, key: &str) -> pgrs::error::Result<()> {
        DELETES.fetch_add(1, Ordering::Relaxed);
        wait(0);
        self.0.delete(key)
    }
    fn list(&self, prefix: &str) -> pgrs::error::Result<Vec<String>> {
        wait(0);
        self.0.list(prefix)
    }
    fn describe(&self) -> String {
        "slow://".into()
    }
}

fn run(s: &mut Session, sql: &str) {
    for r in s.execute(sql) {
        r.unwrap();
    }
}

fn main() {
    let secs: u64 = std::env::args().nth(1).and_then(|a| a.parse().ok()).unwrap_or(30);
    let writers: usize = std::env::args().nth(2).and_then(|a| a.parse().ok()).unwrap_or(8);
    let mem = Arc::new(MemStore::default());
    let store: Arc<dyn BlobStore> = Arc::new(SlowStore(mem.clone()));
    let primary = Engine::open_store(store).unwrap();
    let mut p = Session::new(primary.clone());
    run(&mut p, "create table t (id int primary key, v int)");
    let vals: Vec<String> = (0..100_000).map(|i| format!("({i}, 0)")).collect();
    run(&mut p, &format!("insert into t values {}", vals.join(",")));
    primary.checkpoint().unwrap();
    let start_checkpoints = CHECKPOINTS.load(Ordering::Relaxed);
    let start_deletes = DELETES.load(Ordering::Relaxed);

    let stop = Arc::new(AtomicBool::new(false));
    let threads: Vec<_> = (0..writers)
        .map(|w| {
            let (stop, primary) = (stop.clone(), primary.clone());
            std::thread::spawn(move || {
                let mut s = Session::new(primary);
                let mut took = Vec::new();
                let mut i = w;
                while !stop.load(Ordering::Relaxed) {
                    let t0 = Instant::now();
                    run(&mut s, &format!("update t set v = v + 1 where id = {}", (i * 7919) % 100_000));
                    took.push(t0.elapsed());
                    i += writers;
                }
                took
            })
        })
        .collect();
    std::thread::sleep(Duration::from_secs(secs));
    stop.store(true, Ordering::Relaxed);
    let mut took: Vec<Duration> = threads.into_iter().flat_map(|t| t.join().unwrap()).collect();
    took.sort();
    let q = |f: f64| took[((took.len() as f64 * f) as usize).min(took.len() - 1)];
    let ms = |d: Duration| d.as_secs_f64() * 1000.0;
    // what a new replica would have to replay on top of the checkpoint
    let wal_objects = mem.list("wal/").unwrap().len();
    println!(
        "{secs} s, {writers} writers: {} commits ({:.0}/s), {} checkpoints, {} deletes",
        took.len(),
        took.len() as f64 / secs as f64,
        CHECKPOINTS.load(Ordering::Relaxed) - start_checkpoints,
        DELETES.load(Ordering::Relaxed) - start_deletes
    );
    println!(
        "commit latency ms: p50 {:.0}  p99 {:.0}  p99.9 {:.0}  max {:.0}; WAL objects in the store: {wal_objects}",
        ms(q(0.5)),
        ms(q(0.99)),
        ms(q(0.999)),
        ms(took[took.len() - 1]),
    );
}
