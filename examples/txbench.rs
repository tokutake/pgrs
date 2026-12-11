//! In-process throughput of the read-write transaction from pgrs-bench, with
//! N threads (no network). Usage: cargo run --release --example txbench [rows] [threads,...] [seconds]
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use pgrs::engine::{Engine, Session};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let n: u64 = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(100_000);
    let threads: Vec<usize> = args.get(2).map(|s| s.split(',').map(|x| x.parse().unwrap()).collect()).unwrap_or(vec![1, 2, 4, 8]);
    let secs: u64 = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(2);
    let engine = match std::env::var("PGRS_BENCH_DIR") {
        Ok(d) => {
            let _ = std::fs::remove_dir_all(&d);
            Engine::open(std::path::Path::new(&d)).expect("open data dir")
        }
        Err(_) => Engine::in_memory(),
    };
    let mut s = Session::new(engine.clone());
    let ok = |s: &mut Session, sql: &str| {
        for r in s.execute(sql) {
            r.unwrap_or_else(|e| panic!("{sql}: {e}"));
        }
    };
    ok(&mut s, "create table bench_t (id int primary key, cat int not null, val int not null, amount numeric(12,2), note text)");
    ok(&mut s, "create table bench_hist (tid int, delta int)");
    let mut i = 0;
    while i < n {
        let end = (i + 1000).min(n);
        let rows: Vec<String> = (i..end).map(|id| format!("({id}, {}, {}, 1.00, 'note')", id % 100, id * 7 % 1000)).collect();
        ok(&mut s, &format!("insert into bench_t values {}", rows.join(",")));
        i = end;
    }
    // PRE_UPDATES=n: leave n dead row versions behind first (no vacuum runs
    // while a transaction is open, as during a concurrent benchmark)
    if let Some(k) = std::env::var("PRE_UPDATES").ok().and_then(|v| v.parse::<u64>().ok()) {
        let mut hold = Session::new(engine.clone());
        ok(&mut hold, "begin; select 1");
        let mut x: u64 = 99;
        for _ in 0..k {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            ok(&mut s, &format!("update bench_t set val = val + 1 where id = {}", x % n));
        }
        std::mem::forget(hold);
    }
    for &t in &threads {
        let stop = Arc::new(AtomicBool::new(false));
        let done = Arc::new(AtomicU64::new(0));
        let hs: Vec<_> = (0..t)
            .map(|ci| {
                let (engine, stop, done) = (engine.clone(), stop.clone(), done.clone());
                let tmpl = std::env::var("TXSQL").unwrap_or_else(|_| "begin; update bench_t set val = val - 1 where id = {a}; update bench_t set val = val + 1 where id = {b}; select val from bench_t where id = {a}; insert into bench_hist values ({a}, 1); commit".to_string());
                std::thread::spawn(move || {
                    let mut s = Session::new(engine);
                    let mut x: u64 = 1000 + ci as u64;
                    let mut rnd = || {
                        x ^= x << 13;
                        x ^= x >> 7;
                        x ^= x << 17;
                        x % n
                    };
                    while !stop.load(Ordering::Relaxed) {
                        let (a, b) = (rnd(), rnd());
                        let sql = tmpl.replace("{a}", &a.to_string()).replace("{b}", &b.to_string());
                        if s.execute(&sql).iter().all(|r| r.is_ok()) {
                            done.fetch_add(1, Ordering::Relaxed);
                        } else {
                            let _ = s.execute("rollback");
                        }
                    }
                })
            })
            .collect();
        let t0 = Instant::now();
        std::thread::sleep(Duration::from_secs(secs));
        stop.store(true, Ordering::Relaxed);
        for h in hs {
            h.join().unwrap();
        }
        println!("{t:3} threads: {:8.0} tx/s", done.load(Ordering::Relaxed) as f64 / t0.elapsed().as_secs_f64());
    }
}
