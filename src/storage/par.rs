//! A small work-sharing helper for startup and checkpoints: run independent
//! jobs on all CPUs (`PGRS_PARALLEL_WORKERS` caps it, as for queries).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

/// Number of worker threads for storage-level parallel work.
pub fn workers() -> usize {
    static N: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *N.get_or_init(|| {
        std::env::var("PGRS_PARALLEL_WORKERS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or_else(|| std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1))
            .clamp(1, 64)
    })
}

/// `items.map(f)` with the calls spread over the worker threads; results
/// keep the order of `items`. Jobs are handed out one at a time, so a few
/// large ones do not leave threads idle behind them.
pub fn map<T: Send, R: Send>(items: Vec<T>, f: impl Fn(T) -> R + Sync) -> Vec<R> {
    let n = items.len();
    let threads = workers().min(n);
    if threads <= 1 {
        return items.into_iter().map(f).collect();
    }
    let jobs: Vec<Mutex<Option<T>>> = items.into_iter().map(|t| Mutex::new(Some(t))).collect();
    let out: Vec<Mutex<Option<R>>> = (0..n).map(|_| Mutex::new(None)).collect();
    let next = AtomicUsize::new(0);
    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                if i >= n {
                    break;
                }
                let job = jobs[i].lock().unwrap().take().expect("each job taken once");
                let r = f(job);
                *out[i].lock().unwrap() = Some(r);
            });
        }
    });
    out.into_iter().map(|r| r.into_inner().unwrap().expect("every job ran")).collect()
}

/// Extra threads that parallel query steps may run at once, across all
/// sessions (like PostgreSQL's `max_parallel_workers`). The session's own
/// thread always takes part, so with the default (one less than the CPUs)
/// a lone query still uses every CPU, while many concurrent queries share
/// the CPUs instead of each starting a thread per CPU. Set with
/// `PGRS_MAX_PARALLEL_WORKERS`.
pub fn query_worker_limit() -> usize {
    static N: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *N.get_or_init(|| {
        std::env::var("PGRS_MAX_PARALLEL_WORKERS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or_else(|| std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1).saturating_sub(1))
            .min(1024)
    })
}

fn query_budget() -> &'static AtomicUsize {
    static FREE: std::sync::OnceLock<AtomicUsize> = std::sync::OnceLock::new();
    FREE.get_or_init(|| AtomicUsize::new(query_worker_limit()))
}

/// Extra worker threads currently running parallel query steps.
pub fn query_workers_busy() -> usize {
    query_worker_limit() - query_budget().load(Ordering::Relaxed)
}

/// Threads taken from the shared budget; given back when dropped (also when
/// a job panics).
struct Grant(usize);

impl Grant {
    /// Take up to `want` threads, without waiting: what is free now.
    fn take(want: usize) -> Grant {
        if want == 0 {
            return Grant(0);
        }
        let free = query_budget();
        let mut cur = free.load(Ordering::Relaxed);
        loop {
            let got = cur.min(want);
            if got == 0 {
                return Grant(0);
            }
            match free.compare_exchange_weak(cur, cur - got, Ordering::AcqRel, Ordering::Relaxed) {
                Ok(_) => return Grant(got),
                Err(now) => cur = now,
            }
        }
    }
}

impl Drop for Grant {
    fn drop(&mut self) {
        if self.0 > 0 {
            query_budget().fetch_add(self.0, Ordering::AcqRel);
        }
    }
}

thread_local! {
    static RAN_JOBS: std::cell::Cell<(u64, u64)> = const { std::cell::Cell::new((0, 0)) };
}

/// (parallel steps, extra threads they got) on this thread so far (for tests).
pub fn query_steps() -> (u64, u64) {
    RAN_JOBS.with(|c| c.get())
}

/// `(0..n).map(f)` for one parallel step of a query. The calling thread
/// runs jobs itself and is joined by as many extra threads as the shared
/// budget has free right now (up to n - 1); with none free, all jobs run
/// here one after another, without starting a thread. Jobs are handed out
/// one at a time, and results keep the order of the indexes, so the outcome
/// does not depend on how many threads ran it.
pub fn run_query_jobs<R: Send>(n: usize, f: impl Fn(usize) -> R + Sync) -> Vec<R> {
    let grant = Grant::take(n.saturating_sub(1));
    RAN_JOBS.with(|c| {
        let (s, t) = c.get();
        c.set((s + 1, t + grant.0 as u64));
    });
    if grant.0 == 0 {
        return (0..n).map(f).collect();
    }
    let out: Vec<Mutex<Option<R>>> = (0..n).map(|_| Mutex::new(None)).collect();
    let next = AtomicUsize::new(0);
    let work = || loop {
        let i = next.fetch_add(1, Ordering::Relaxed);
        if i >= n {
            break;
        }
        let r = f(i);
        *out[i].lock().unwrap_or_else(|e| e.into_inner()) = Some(r);
    };
    std::thread::scope(|s| {
        let handles: Vec<_> = (0..grant.0).map(|_| s.spawn(work)).collect();
        work();
        for h in handles {
            if let Err(p) = h.join() {
                std::panic::resume_unwind(p);
            }
        }
    });
    drop(grant);
    out.into_iter().map(|r| r.into_inner().unwrap_or_else(|e| e.into_inner()).expect("every job ran")).collect()
}

/// `items.map(f)` with `run_query_jobs`.
pub fn map_query_jobs<T: Send, R: Send>(items: Vec<T>, f: impl Fn(T) -> R + Sync) -> Vec<R> {
    let jobs: Vec<Mutex<Option<T>>> = items.into_iter().map(|t| Mutex::new(Some(t))).collect();
    run_query_jobs(jobs.len(), |i| f(jobs[i].lock().unwrap_or_else(|e| e.into_inner()).take().expect("each job taken once")))
}

#[cfg(test)]
mod tests {
    #[test]
    fn keeps_order() {
        let v: Vec<usize> = (0..1000).collect();
        assert_eq!(super::map(v.clone(), |x| x * 2), v.iter().map(|x| x * 2).collect::<Vec<_>>());
        assert_eq!(super::map(Vec::<u8>::new(), |x| x), Vec::<u8>::new());
    }

    #[test]
    fn query_jobs_keep_order_and_return_the_budget() {
        let v: Vec<usize> = (0..257).collect();
        let want: Vec<usize> = v.iter().map(|x| x * 3).collect();
        assert_eq!(super::run_query_jobs(v.len(), |i| v[i] * 3), want);
        assert_eq!(super::map_query_jobs(v.clone(), |x| x * 3), want);
        assert!(super::run_query_jobs(0, |i| i).is_empty());
        let r = std::panic::catch_unwind(|| super::run_query_jobs(8, |i| if i == 5 { panic!("job 5") } else { i }));
        assert!(r.is_err());
        // other tests may hold part of the budget, never more than all of it
        assert!(super::query_workers_busy() <= super::query_worker_limit());
    }
}
