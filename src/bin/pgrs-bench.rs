//! pgrs-bench: compare query throughput of two PostgreSQL-protocol servers
//! (pgrs and PostgreSQL) with the same client and the same workloads.
//!
//! The client speaks protocol v3 directly (trust auth), so client overhead is
//! identical for both servers. Workloads are our own; nothing here comes from
//! PostgreSQL's test suite or pgbench's scripts.
//!
//! Usage:
//!   pgrs-bench --target name=host:port[/db] [--target ...] [--sizes 10000,100000]
//!              [--clients 1,4,16] [--seconds 5] [--out bench/RESULTS.md]

use std::collections::BTreeMap;
use std::io::{BufReader, BufWriter, Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

// ---------------------------------------------------------------- client

struct Conn {
    r: BufReader<TcpStream>,
    w: BufWriter<TcpStream>,
}

#[derive(Debug)]
struct DbError(String);

type Res<T> = Result<T, DbError>;

impl Conn {
    fn connect(addr: &str, db: &str) -> Res<Conn> {
        let s = TcpStream::connect(addr).map_err(|e| DbError(format!("connect {addr}: {e}")))?;
        s.set_nodelay(true).ok();
        let mut c = Conn { r: BufReader::new(s.try_clone().unwrap()), w: BufWriter::new(s) };
        let mut body = Vec::new();
        body.extend_from_slice(&196608i32.to_be_bytes());
        for (k, v) in [("user", "postgres"), ("database", db)] {
            body.extend_from_slice(k.as_bytes());
            body.push(0);
            body.extend_from_slice(v.as_bytes());
            body.push(0);
        }
        body.push(0);
        c.w.write_all(&((body.len() + 4) as i32).to_be_bytes()).unwrap();
        c.w.write_all(&body).unwrap();
        c.w.flush().unwrap();
        c.drain(|_, _| {})?;
        Ok(c)
    }

    fn msg(&mut self, tag: u8, body: &[u8]) {
        self.w.write_all(&[tag]).unwrap();
        self.w.write_all(&((body.len() + 4) as i32).to_be_bytes()).unwrap();
        self.w.write_all(body).unwrap();
    }

    /// Read messages until ReadyForQuery; `row` sees each DataRow body.
    fn drain(&mut self, mut row: impl FnMut(u8, &[u8])) -> Res<()> {
        let mut err = None;
        loop {
            let mut h = [0u8; 5];
            self.r.read_exact(&mut h).map_err(|e| DbError(format!("read: {e}")))?;
            let len = i32::from_be_bytes([h[1], h[2], h[3], h[4]]) as usize - 4;
            let mut b = vec![0u8; len];
            self.r.read_exact(&mut b).map_err(|e| DbError(format!("read: {e}")))?;
            match h[0] {
                b'E' => {
                    let msg = b
                        .split(|c| *c == 0)
                        .find(|f| f.first() == Some(&b'M'))
                        .map(|f| String::from_utf8_lossy(&f[1..]).into_owned())
                        .unwrap_or_default();
                    err = Some(DbError(msg));
                }
                b'Z' => return err.map_or(Ok(()), Err),
                t => row(t, &b),
            }
        }
    }

    /// Simple query; returns the number of rows received.
    fn query(&mut self, sql: &str) -> Res<usize> {
        let mut b = sql.as_bytes().to_vec();
        b.push(0);
        self.msg(b'Q', &b);
        self.w.flush().unwrap();
        let mut n = 0;
        self.drain(|t, _| {
            if t == b'D' {
                n += 1
            }
        })?;
        Ok(n)
    }

    fn prepare(&mut self, name: &str, sql: &str) -> Res<()> {
        let mut b = Vec::new();
        b.extend_from_slice(name.as_bytes());
        b.push(0);
        b.extend_from_slice(sql.as_bytes());
        b.push(0);
        b.extend_from_slice(&0i16.to_be_bytes());
        self.msg(b'P', &b);
        self.msg(b'S', &[]);
        self.w.flush().unwrap();
        self.drain(|_, _| {})
    }

    /// Bind + Execute a prepared statement with text parameters.
    fn exec_prepared(&mut self, name: &str, params: &[&str]) -> Res<usize> {
        let mut b = Vec::new();
        b.push(0); // unnamed portal
        b.extend_from_slice(name.as_bytes());
        b.push(0);
        b.extend_from_slice(&0i16.to_be_bytes());
        b.extend_from_slice(&(params.len() as i16).to_be_bytes());
        for p in params {
            b.extend_from_slice(&(p.len() as i32).to_be_bytes());
            b.extend_from_slice(p.as_bytes());
        }
        b.extend_from_slice(&0i16.to_be_bytes());
        self.msg(b'B', &b);
        self.msg(b'E', &[0, 0, 0, 0, 0]);
        self.msg(b'S', &[]);
        self.w.flush().unwrap();
        let mut n = 0;
        self.drain(|t, _| {
            if t == b'D' {
                n += 1
            }
        })?;
        Ok(n)
    }
}

// ---------------------------------------------------------------- helpers

/// Deterministic xorshift so both servers get identical data and keys.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

#[derive(Clone)]
struct Target {
    name: String,
    addr: String,
    db: String,
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[v.len() / 2]
}

/// Run `f` `reps` times and return the median wall time in milliseconds.
fn timed(reps: usize, mut f: impl FnMut() -> Res<()>) -> Res<f64> {
    let mut v = Vec::new();
    for _ in 0..reps {
        let t = Instant::now();
        f()?;
        v.push(t.elapsed().as_secs_f64() * 1000.0);
    }
    Ok(median(v))
}

// ---------------------------------------------------------------- workloads

/// One measured result: workload name -> (value, unit). Lower is better
/// for "ms", higher is better for "tps"/"qps".
type Results = BTreeMap<(usize, usize), (String, f64, &'static str)>;

fn setup(c: &mut Conn, n: usize) -> Res<f64> {
    c.query("drop table if exists bench_hist")?;
    c.query("drop table if exists bench_t")?;
    c.query("drop table if exists bench_dim")?;
    c.query("create table bench_dim (id int primary key, label text not null)")?;
    c.query("create table bench_t (id int primary key, cat int not null, val int not null, amount numeric(12,2), note text)")?;
    c.query("create table bench_hist (tid int, delta int)")?;
    let dims: Vec<String> = (0..100).map(|i| format!("({i}, 'cat{i}')")).collect();
    c.query(&format!("insert into bench_dim values {}", dims.join(",")))?;
    // bulk load: multi-row INSERTs of 1000 rows, one transaction per statement
    let mut rng = Rng(42);
    let t = Instant::now();
    let mut i = 0;
    while i < n {
        let end = (i + 1000).min(n);
        let rows: Vec<String> = (i..end)
            .map(|id| {
                let val = rng.below(1_000_000);
                format!("({id}, {}, {val}, {}.{:02}, 'note {}')", id % 100, rng.below(10000), rng.below(100), val % 977)
            })
            .collect();
        c.query(&format!("insert into bench_t values {}", rows.join(",")))?;
        i = end;
    }
    Ok(t.elapsed().as_secs_f64() * 1000.0)
}

fn run_target(t: &Target, sizes: &[usize], clients: &[usize], seconds: u64, res: &mut BTreeMap<String, Results>) -> Res<()> {
    let mut c = Conn::connect(&t.addr, &t.db)?;
    let r = res.entry(t.name.clone()).or_default();
    for (si, &n) in sizes.iter().enumerate() {
        eprintln!("[{}] n={n}: loading", t.name);
        let load = setup(&mut c, n)?;
        let mut k = 0;
        let mut put = |name: String, v: f64, unit: &'static str| {
            r.insert((si, k), (name, v, unit));
            k += 1;
        };
        put(format!("一括INSERT ({n}行, 1000行ずつ)"), load, "ms");
        // single-row autocommit inserts: one fsync per commit
        let t0 = Instant::now();
        for j in 0..500 {
            c.query(&format!("insert into bench_hist values ({j}, 1)"))?;
        }
        put("1行INSERT ×500 (自動コミット)".into(), t0.elapsed().as_secs_f64() * 1000.0, "ms");
        let q = 2000;
        let mut rng = Rng(7);
        let t0 = Instant::now();
        for _ in 0..q {
            c.query(&format!("select * from bench_t where id = {}", rng.below(n as u64)))?;
        }
        put(format!("主キー検索 ×{q} (単純クエリ)"), t0.elapsed().as_secs_f64() * 1000.0, "ms");
        let pk = format!("pk{si}");
        c.prepare(&pk, "select * from bench_t where id = $1")?;
        let t0 = Instant::now();
        for _ in 0..q {
            let id = rng.below(n as u64).to_string();
            c.exec_prepared(&pk, &[&id])?;
        }
        put(format!("主キー検索 ×{q} (プリペアド)"), t0.elapsed().as_secs_f64() * 1000.0, "ms");
        let reps = 3;
        let bench = |name: &str, sql: &str, c: &mut Conn| -> Res<f64> {
            let _ = c.query(sql)?; // warm-up
            let _ = name;
            timed(reps, || c.query(sql).map(|_| ()))
        };
        for (name, sql) in [
            ("全件スキャン+条件 (count)", "select count(*) from bench_t where val % 7 = 3"),
            ("全件スキャン+条件 (行を返す)", "select id, val from bench_t where cat = 42"),
            ("LIKE検索", "select count(*) from bench_t where note like '%99%'"),
            ("結合 (大×小、集計)", "select d.label, count(*) from bench_t t join bench_dim d on t.cat = d.id group by d.label"),
            ("結合 (大×大、自己結合)", "select count(*) from bench_t a join bench_t b on a.id = b.val"),
            ("集約 GROUP BY (100グループ)", "select cat, count(*), sum(amount), avg(val) from bench_t group by cat"),
            ("集約 GROUP BY (多グループ)", "select val % 10000, count(*) from bench_t group by 1"),
            ("ソート (上位10件)", "select * from bench_t order by val desc limit 10"),
            ("ソート (全件を返す)", "select id, val from bench_t order by val"),
            ("DISTINCT", "select count(*) from (select distinct val % 50000 from bench_t) s"),
            ("相関サブクエリ (EXISTS)", "select count(*) from bench_dim d where exists (select 1 from bench_t t where t.cat = d.id and t.val > 999000)"),
            ("UPDATE (10%の行)", "update bench_t set amount = amount + 1 where id % 10 = 0"),
        ] {
            let ms = bench(name, sql, &mut c)?;
            put(name.to_string(), ms, "ms");
        }
        // concurrency: transfer-style read-write transactions, and read-only lookups
        for (name, rw) in [("同時実行 読み書きトランザクション", true), ("同時実行 読み取りのみ", false)] {
            for &cl in clients {
                let tps = concurrent(t, n, cl, seconds, rw)?;
                put(format!("{name} ({cl}接続, TPS)"), tps, "tps");
            }
        }
    }
    c.query("drop table if exists bench_hist")?;
    c.query("drop table if exists bench_t")?;
    c.query("drop table if exists bench_dim")?;
    Ok(())
}

fn concurrent(t: &Target, n: usize, clients: usize, seconds: u64, rw: bool) -> Res<f64> {
    let stop = Arc::new(AtomicBool::new(false));
    let done = Arc::new(AtomicU64::new(0));
    let errors = Arc::new(AtomicU64::new(0));
    let mut hs = Vec::new();
    for ci in 0..clients {
        let t = t.clone();
        let stop = stop.clone();
        let done = done.clone();
        let errors = errors.clone();
        hs.push(std::thread::spawn(move || -> Res<()> {
            let mut c = Conn::connect(&t.addr, &t.db)?;
            let mut rng = Rng(1000 + ci as u64);
            while !stop.load(Ordering::Relaxed) {
                let a = rng.below(n as u64);
                let b = rng.below(n as u64);
                let sql = if rw {
                    format!(
                        "begin; update bench_t set val = val - 1 where id = {a}; update bench_t set val = val + 1 where id = {b}; \
                         select val from bench_t where id = {a}; insert into bench_hist values ({a}, 1); commit"
                    )
                } else {
                    format!("select val from bench_t where id = {a}")
                };
                match c.query(&sql) {
                    Ok(_) => {
                        done.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(_) => {
                        // serialization/deadlock style failures: roll back and continue
                        errors.fetch_add(1, Ordering::Relaxed);
                        let _ = c.query("rollback");
                    }
                }
            }
            Ok(())
        }));
    }
    let t0 = Instant::now();
    std::thread::sleep(Duration::from_secs(seconds));
    stop.store(true, Ordering::Relaxed);
    for h in hs {
        h.join().unwrap()?;
    }
    let el = t0.elapsed().as_secs_f64();
    let e = errors.load(Ordering::Relaxed);
    if e > 0 {
        eprintln!("[{}] {} failed transactions (retried)", t.name, e);
    }
    Ok(done.load(Ordering::Relaxed) as f64 / el)
}

// ---------------------------------------------------------------- main

fn main() {
    let mut targets = Vec::new();
    let mut sizes = vec![10_000usize, 100_000];
    let mut clients = vec![4usize];
    let mut seconds = 5;
    let mut out: Option<String> = None;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        let mut v = || args.next().expect("missing value");
        match a.as_str() {
            "--target" => {
                let s = v();
                let (name, rest) = s.split_once('=').expect("--target name=host:port[/db]");
                let (addr, db) = rest.split_once('/').unwrap_or((rest, "postgres"));
                targets.push(Target { name: name.into(), addr: addr.into(), db: db.into() });
            }
            "--sizes" => sizes = v().split(',').map(|x| x.parse().unwrap()).collect(),
            "--clients" => clients = v().split(',').map(|x| x.parse().unwrap()).collect(),
            "--seconds" => seconds = v().parse().unwrap(),
            "--out" => out = Some(v()),
            _ => {
                eprintln!("usage: pgrs-bench --target name=host:port[/db] ... [--sizes 10000,100000] [--clients 1,4,16] [--seconds 5] [--out FILE]");
                std::process::exit(2);
            }
        }
    }
    assert!(!targets.is_empty(), "give at least one --target");
    let mut res = BTreeMap::new();
    for t in &targets {
        if let Err(e) = run_target(t, &sizes, &clients, seconds, &mut res) {
            eprintln!("[{}] error: {}", t.name, e.0);
            std::process::exit(1);
        }
    }
    // report: one table per size, with the ratio of the first target to the others
    let mut md = String::new();
    let base = &targets[0].name;
    for (si, n) in sizes.iter().enumerate() {
        md.push_str(&format!("\n### {n} 行\n\n| ワークロード |"));
        for t in &targets {
            md.push_str(&format!(" {} |", t.name));
        }
        for t in &targets[1..] {
            md.push_str(&format!(" {} / {} |", base, t.name));
        }
        md.push_str("\n|---|");
        for _ in 0..(2 * targets.len() - 1) {
            md.push_str("---:|");
        }
        md.push('\n');
        let keys: Vec<(usize, usize)> = res[base].keys().filter(|k| k.0 == si).copied().collect();
        for k in keys {
            let (name, _, unit) = &res[base][&k];
            md.push_str(&format!("| {name} |"));
            for t in &targets {
                let (_, v, _) = &res[&t.name][&k];
                md.push_str(&format!(" {} |", if *unit == "ms" { format!("{v:.1} ms") } else { format!("{v:.0}") }));
            }
            for t in &targets[1..] {
                let b = res[base][&k].1;
                let o = res[&t.name][&k].1;
                // "how many times slower the base is" (>1 = base is slower)
                let ratio = if *unit == "ms" { b / o } else { o / b };
                md.push_str(&format!(" {ratio:.2}倍 |"));
            }
            md.push('\n');
        }
    }
    println!("{md}");
    if let Some(path) = out {
        std::fs::write(&path, md).expect("write report");
    }
}
