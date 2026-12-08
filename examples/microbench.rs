//! In-process executor micro benchmark (no network, no fsync).
//!
//! Runs the same read queries as `pgrs-bench` against an in-memory engine, so
//! executor changes can be measured without a PostgreSQL server:
//!
//!     cargo run --release --example microbench [rows]

use std::time::Instant;

use pgrs::engine::{Engine, Session};

struct Rng(u64);
impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

fn exec(s: &mut Session, sql: &str) -> usize {
    let mut n = 0;
    for r in s.execute(sql) {
        match r {
            Ok(r) => n += r.rows.len(),
            Err(e) => panic!("{sql}: {e}"),
        }
    }
    n
}

fn main() {
    let n: usize = std::env::args().nth(1).and_then(|a| a.parse().ok()).unwrap_or(100_000);
    let mut s = Session::new(Engine::in_memory());
    exec(&mut s, "create table bench_dim (id int primary key, label text not null)");
    exec(&mut s, "create table bench_t (id int primary key, cat int not null, val int not null, amount numeric(12,2), note text)");
    let dims: Vec<String> = (0..100).map(|i| format!("({i}, 'cat{i}')")).collect();
    exec(&mut s, &format!("insert into bench_dim values {}", dims.join(",")));
    let mut rng = Rng(42);
    let mut i = 0;
    while i < n {
        let end = (i + 1000).min(n);
        let rows: Vec<String> = (i..end)
            .map(|id| {
                let val = rng.below(1_000_000);
                format!("({id}, {}, {val}, {}.{:02}, 'note {}')", id % 100, rng.below(10000), rng.below(100), val % 977)
            })
            .collect();
        exec(&mut s, &format!("insert into bench_t values {}", rows.join(",")));
        i = end;
    }
    println!("rows = {n}");
    let only = std::env::var("ONLY").ok();
    for (name, sql) in [
        ("scan+filter count", "select count(*) from bench_t where val % 7 = 3"),
        ("scan+filter rows", "select id, val from bench_t where cat = 42"),
        ("LIKE", "select count(*) from bench_t where note like '%99%'"),
        ("join big x small", "select d.label, count(*) from bench_t t join bench_dim d on t.cat = d.id group by d.label"),
        ("join big x big", "select count(*) from bench_t a join bench_t b on a.id = b.val"),
        ("group by 100", "select cat, count(*), sum(amount), avg(val) from bench_t group by cat"),
        ("group by many", "select val % 10000, count(*) from bench_t group by 1"),
        ("sort top 10", "select * from bench_t order by val desc limit 10"),
        ("sort all", "select id, val from bench_t order by val"),
        ("distinct", "select count(*) from (select distinct val % 50000 from bench_t) s"),
        ("exists", "select count(*) from bench_dim d where exists (select 1 from bench_t t where t.cat = d.id and t.val > 999000)"),
    ] {
        if only.as_deref().is_some_and(|o| !name.contains(o)) {
            continue;
        }
        exec(&mut s, sql); // warm-up
        let mut times: Vec<f64> = (0..5)
            .map(|_| {
                let t = Instant::now();
                exec(&mut s, sql);
                t.elapsed().as_secs_f64() * 1000.0
            })
            .collect();
        times.sort_by(|a, b| a.partial_cmp(b).unwrap());
        println!("{name:<20} {:>8.2} ms", times[2]);
    }
    let t = Instant::now();
    exec(&mut s, "update bench_t set amount = amount + 1 where id % 10 = 0");
    println!("{:<20} {:>8.2} ms", "update 10%", t.elapsed().as_secs_f64() * 1000.0);
}
