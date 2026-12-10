//! In-process timing of the analytic benchmark queries (no network).
//! Usage: cargo run --release --example microbench [rows] [filter]
use std::time::Instant;

use pgrs::engine::{Engine, Session};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let n: usize = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(100_000);
    let filter = args.get(2).cloned().unwrap_or_default();
    // PGRS_BENCH_DIR=<dir> runs against a disk-backed engine (WAL + fsync).
    let engine = match std::env::var("PGRS_BENCH_DIR") {
        Ok(d) => {
            let _ = std::fs::remove_dir_all(&d);
            Engine::open(std::path::Path::new(&d)).expect("open data dir")
        }
        Err(_) => Engine::in_memory(),
    };
    let mut s = Session::new(engine);
    let ok = |s: &mut Session, sql: &str| {
        for r in s.execute(sql) {
            r.unwrap_or_else(|e| panic!("{sql}: {e}"));
        }
    };
    ok(&mut s, "create table bench_dim (id int primary key, label text not null)");
    ok(&mut s, "create table bench_t (id int primary key, cat int not null, val int not null, amount numeric(12,2), note text)");
    let dims: Vec<String> = (0..100).map(|i| format!("({i}, 'cat{i}')")).collect();
    ok(&mut s, &format!("insert into bench_dim values {}", dims.join(",")));
    let mut x: u64 = 42;
    let mut rnd = |m: u64| {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x % m
    };
    let mut i = 0;
    let load = Instant::now();
    while i < n {
        let end = (i + 1000).min(n);
        let rows: Vec<String> = (i..end)
            .map(|id| {
                let val = rnd(1_000_000);
                format!("({id}, {}, {val}, {}.{:02}, 'note {}')", id % 100, rnd(10000), rnd(100), val % 977)
            })
            .collect();
        ok(&mut s, &format!("insert into bench_t values {}", rows.join(",")));
        i = end;
    }
    println!("{:12} {:8.2} ms", "load", load.elapsed().as_secs_f64() * 1000.0);
    for (name, sql) in [
        ("scan_count", "select count(*) from bench_t where val % 7 = 3"),
        ("scan_rows", "select id, val from bench_t where cat = 42"),
        ("like", "select count(*) from bench_t where note like '%99%'"),
        ("join_small", "select d.label, count(*) from bench_t t join bench_dim d on t.cat = d.id group by d.label"),
        ("join_big", "select count(*) from bench_t a join bench_t b on a.id = b.val"),
        ("group100", "select cat, count(*), sum(amount), avg(val) from bench_t group by cat"),
        ("group_many", "select val % 10000, count(*) from bench_t group by 1"),
        ("top10", "select * from bench_t order by val desc limit 10"),
        ("sort_all", "select id, val from bench_t order by val"),
        ("distinct", "select count(*) from (select distinct val % 50000 from bench_t) s"),
        ("exists", "select count(*) from bench_dim d where exists (select 1 from bench_t t where t.cat = d.id and t.val > 999000)"),
        ("update", "update bench_t set amount = amount + 1 where id % 10 = 0"),
        ("in_sub_big", "select count(*) from bench_t a where a.val in (select b.id from bench_t b where b.id < 20000)"),
        ("in_list", "select count(*) from bench_t where id in (1,2,3,4,5,6,7,8,9,10)"),
        ("pk_range", "select count(*) from bench_t where id between 1000 and 1100"),
        ("pk_order_limit", "select * from bench_t order by id limit 10"),
        ("pk_order_desc_limit", "select * from bench_t order by id desc limit 10"),
        ("pk_max", "select max(id) from bench_t"),
        ("pk_min", "select min(id) from bench_t"),
        ("count_all", "select count(*) from bench_t"),
        ("pk_range_order", "select id, val from bench_t where id > 50000 order by id limit 5"),
        ("pk_order_sparse", "select id, val from bench_t where val = 17 order by id limit 3"),
    ] {
        if !filter.is_empty() && !name.contains(&filter) {
            continue;
        }
        ok(&mut s, sql);
        let reps: usize = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(15);
        let mut best = f64::MAX;
        let mut tot = 0.0;
        for _ in 0..reps {
            let t = Instant::now();
            ok(&mut s, sql);
            let e = t.elapsed().as_secs_f64() * 1000.0;
            tot += e;
            best = best.min(e);
        }
        println!("{name:12} {best:9.3} ms  mean {:9.3}", tot / reps as f64);
    }
}
