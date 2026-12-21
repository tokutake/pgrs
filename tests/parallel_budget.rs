//! Parallel query steps share one budget of worker threads across sessions:
//! many concurrent queries get the same results as a single-threaded run,
//! never hold more threads than the budget, and give every thread back.

mod common;
use common::*;
use pgrs::engine::{Engine, Session};
use pgrs::executor::{set_parallel_workers, PARALLEL_MIN_SLOTS};
use pgrs::storage::par::{query_steps, query_worker_limit, query_workers_busy};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

const QUERIES: &[&str] = &[
    "select g, count(*), sum(v), min(note), max(note) from t group by g",
    "select count(*), sum(v) from t where v % 7 = 3",
    "select id, v from t where g < 3 order by v desc, id",
    "select distinct v % 97 from t",
    "select v % 5000, count(*) from t group by 1",
];

#[test]
fn concurrent_parallel_queries_share_the_budget() {
    let engine = Engine::in_memory();
    let mut s = Session::new(engine.clone());
    exec(&mut s, "create table t (id int primary key, g int, v int, note text)");
    let n = PARALLEL_MIN_SLOTS * 2;
    for c in 0..n.div_ceil(5000) {
        let rows: Vec<String> = (c * 5000..((c + 1) * 5000).min(n)).map(|i| format!("({i}, {}, {}, 'n{}')", i % 101, (i * 37) % 5003, i % 977)).collect();
        exec(&mut s, &format!("insert into t values {}", rows.join(",")));
    }
    set_parallel_workers(Some(1));
    let want: Vec<Vec<String>> = QUERIES.iter().map(|q| flat(&mut s, q)).collect();
    set_parallel_workers(None);
    let want = Arc::new(want);

    let stop = Arc::new(AtomicBool::new(false));
    let peak = Arc::new(AtomicUsize::new(0));
    let watcher = {
        let (stop, peak) = (stop.clone(), peak.clone());
        std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                peak.fetch_max(query_workers_busy(), Ordering::Relaxed);
                std::thread::yield_now();
            }
        })
    };
    let sessions: Vec<_> = (0..12)
        .map(|k| {
            let (engine, want) = (engine.clone(), want.clone());
            std::thread::spawn(move || {
                // ask for more workers than there are CPUs: the budget decides
                set_parallel_workers(Some(8));
                let mut s = Session::new(engine);
                for round in 0..3 {
                    for (i, q) in QUERIES.iter().enumerate().cycle().skip(k + round).take(QUERIES.len()) {
                        assert_eq!(flat(&mut s, q), want[i], "{q}");
                    }
                }
                query_steps()
            })
        })
        .collect();
    let mut steps = 0;
    for h in sessions {
        let (n, _extra) = h.join().unwrap();
        steps += n;
    }
    stop.store(true, Ordering::Relaxed);
    watcher.join().unwrap();
    assert!(steps > 0, "no query ran in parallel steps");
    assert!(peak.load(Ordering::Relaxed) <= query_worker_limit());
    assert_eq!(query_workers_busy(), 0, "worker threads not given back");
}
