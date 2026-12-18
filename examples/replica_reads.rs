//! Short queries on a replica while a long query runs and the primary keeps
//! writing: how long the short ones take (the replica applies the WAL every
//! `POLL_MS`, 50 by default).
//! usage: cargo run --release --example replica_reads [SECONDS]
use pgrs::engine::{Engine, Session};
use pgrs::storage::blob::{BlobStore, MemStore};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// A report that takes a few hundred milliseconds.
const REPORT: &str = "select sum(length(md5(md5(md5(id::text))))) from big";

fn run(s: &mut Session, sql: &str) {
    for r in s.execute(sql) {
        r.unwrap();
    }
}

fn main() {
    let secs: u64 = std::env::args().nth(1).and_then(|a| a.parse().ok()).unwrap_or(5);
    let poll = Duration::from_millis(std::env::var("POLL_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(50));
    let store: Arc<dyn BlobStore> = Arc::new(MemStore::default());
    let primary = Engine::open_store(store.clone()).unwrap();
    let mut p = Session::new(primary.clone());
    run(&mut p, "create table big (id int primary key, k int)");
    run(&mut p, "create table orders (id int primary key, v int)");
    for chunk in 0..20 {
        let vals: Vec<String> = (0..10_000).map(|i| format!("({}, {})", chunk * 10_000 + i, i % 97)).collect();
        run(&mut p, &format!("insert into big values {}", vals.join(",")));
    }
    let vals: Vec<String> = (0..10_000).map(|i| format!("({i}, 0)")).collect();
    run(&mut p, &format!("insert into orders values {}", vals.join(",")));
    primary.checkpoint().unwrap();
    let replica = Engine::open_replica(store.clone(), Some(poll)).unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let mut threads = Vec::new();
    let mut reports = Vec::new();
    // the primary writes to "orders" all the time
    {
        let (stop, primary) = (stop.clone(), primary.clone());
        threads.push(std::thread::spawn(move || {
            let mut s = Session::new(primary);
            let mut i = 0;
            while !stop.load(Ordering::Relaxed) {
                run(&mut s, &format!("update orders set v = v + 1 where id = {}", i % 10_000));
                i += 1;
                std::thread::sleep(Duration::from_millis(2));
            }
        }));
    }
    // a report on "big" (a few hundred ms each), over and over
    reports.push({
        let (stop, replica) = (stop.clone(), replica.clone());
        std::thread::spawn(move || {
            let mut s = Session::new(replica);
            let mut took = Vec::new();
            while !stop.load(Ordering::Relaxed) {
                let t0 = Instant::now();
                run(&mut s, REPORT);
                took.push(t0.elapsed());
            }
            took
        })
    });
    // short lookups on "orders"
    let readers: Vec<_> = (0..4)
        .map(|t| {
            let (stop, replica) = (stop.clone(), replica.clone());
            std::thread::spawn(move || {
                let mut s = Session::new(replica);
                let mut lat = Vec::new();
                let mut i = t;
                while !stop.load(Ordering::Relaxed) {
                    let t0 = Instant::now();
                    run(&mut s, &format!("select v from orders where id = {}", i % 10_000));
                    lat.push(t0.elapsed());
                    i += 7;
                    std::thread::sleep(Duration::from_micros(200));
                }
                lat
            })
        })
        .collect();
    std::thread::sleep(Duration::from_secs(secs));
    stop.store(true, Ordering::Relaxed);
    let mut lat: Vec<Duration> = readers.into_iter().flat_map(|h| h.join().unwrap()).collect();
    for t in threads {
        t.join().unwrap();
    }
    let took: Vec<Duration> = reports.into_iter().flat_map(|h| h.join().unwrap()).collect();
    println!("report on the replica: {} runs, {:?} on average", took.len(), took.iter().sum::<Duration>() / took.len().max(1) as u32);
    lat.sort();
    let pct = |q: f64| lat[((lat.len() as f64 * q) as usize).min(lat.len() - 1)];
    println!(
        "short queries on the replica: {} done, p50 {:?}, p99 {:?}, p99.9 {:?}, max {:?}",
        lat.len(),
        pct(0.5),
        pct(0.99),
        pct(0.999),
        lat[lat.len() - 1]
    );
}
