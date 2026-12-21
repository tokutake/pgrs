//! Many reports at once next to short lookups: how many reports finish and
//! how long the lookups take when the number of concurrent reports grows
//! (each report is big enough to be split among parallel workers).
//! usage: cargo run --release --example parallel_storm [SECONDS] [REPORT_CLIENTS] [ROWS]
use pgrs::engine::{Engine, Session};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

fn report() -> String {
    std::env::var("REPORT").unwrap_or_else(|_| "select k, count(*), sum(v) from big where v % 7 <> 3 group by k".into())
}

fn run(s: &mut Session, sql: &str) {
    for r in s.execute(sql) {
        r.unwrap();
    }
}

fn pct(v: &[u64], p: f64) -> f64 {
    v[((v.len() as f64 * p) as usize).min(v.len() - 1)] as f64 / 1000.0
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let secs: u64 = a.get(1).and_then(|v| v.parse().ok()).unwrap_or(5);
    let reporters: usize = a.get(2).and_then(|v| v.parse().ok()).unwrap_or(10);
    let rows: usize = a.get(3).and_then(|v| v.parse().ok()).unwrap_or(400_000);
    let engine = Engine::in_memory();
    let mut s = Session::new(engine.clone());
    run(&mut s, "create table big (id int primary key, k int, v int)");
    run(&mut s, "create table acct (id int primary key, bal int)");
    for c in 0..rows.div_ceil(10_000) {
        let vals: Vec<String> = (c * 10_000..((c + 1) * 10_000).min(rows)).map(|i| format!("({i}, {}, {})", i % 101, i * 7 % 1000)).collect();
        run(&mut s, &format!("insert into big values {}", vals.join(",")));
    }
    let vals: Vec<String> = (0..10_000).map(|i| format!("({i}, {i})")).collect();
    run(&mut s, &format!("insert into acct values {}", vals.join(",")));
    // one report alone, for reference
    let t = Instant::now();
    run(&mut s, &report());
    let alone = t.elapsed();

    let stop = Arc::new(AtomicBool::new(false));
    let done = Arc::new(AtomicU64::new(0));
    let mut reps = Vec::new();
    for _ in 0..reporters {
        let (engine, stop, done) = (engine.clone(), stop.clone(), done.clone());
        reps.push(std::thread::spawn(move || {
            let mut s = Session::new(engine);
            let mut lat = Vec::new();
            while !stop.load(Ordering::Relaxed) {
                let t = Instant::now();
                run(&mut s, &report());
                lat.push(t.elapsed().as_micros() as u64);
                done.fetch_add(1, Ordering::Relaxed);
            }
            lat
        }));
    }
    let mut lookups = Vec::new();
    for w in 0..4u64 {
        let (engine, stop) = (engine.clone(), stop.clone());
        lookups.push(std::thread::spawn(move || {
            let mut s = Session::new(engine);
            let mut lat = Vec::new();
            let mut i = w;
            while !stop.load(Ordering::Relaxed) {
                let sql = format!("select bal from acct where id = {}", i * 7919 % 10_000);
                let t = Instant::now();
                run(&mut s, &sql);
                lat.push(t.elapsed().as_micros() as u64);
                i += 1;
                std::thread::sleep(Duration::from_millis(1));
            }
            lat
        }));
    }
    std::thread::sleep(Duration::from_secs(secs));
    stop.store(true, Ordering::Relaxed);
    let mut rl: Vec<u64> = reps.into_iter().flat_map(|h| h.join().unwrap()).collect();
    let mut ll: Vec<u64> = lookups.into_iter().flat_map(|h| h.join().unwrap()).collect();
    rl.sort_unstable();
    ll.sort_unstable();
    println!("cpus {}, rows {rows}, report alone {:.1} ms", std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1), alone.as_secs_f64() * 1000.0);
    println!(
        "report clients {reporters}: {} reports in {secs} s ({:.1}/s), report p50 {:.1} ms p99 {:.1} ms",
        done.load(Ordering::Relaxed),
        done.load(Ordering::Relaxed) as f64 / secs as f64,
        pct(&rl, 0.5),
        pct(&rl, 0.99)
    );
    println!(
        "lookups {}: p50 {:.3} ms p99 {:.3} ms p99.9 {:.3} ms max {:.3} ms",
        ll.len(),
        pct(&ll, 0.5),
        pct(&ll, 0.99),
        pct(&ll, 0.999),
        *ll.last().unwrap() as f64 / 1000.0
    );
}
