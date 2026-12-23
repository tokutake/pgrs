//! Ten times the query rate on one server: many connections each sending
//! primary-key lookups as fast as they can, the way application drivers
//! send them. Reports queries per second and the server's CPU time per
//! query (the server runs as a separate process pinned to CPUs 0-1, the
//! clients on the others; build it first with `cargo build --release`).
//!
//! Modes (third argument):
//! * `unnamed`: Parse/Bind/Describe/Execute/Sync with an unnamed statement
//!   for every query (node-postgres, pgx's default, psycopg 3, asyncpg's
//!   uncached path)
//! * `prepared`: a named statement prepared once per connection, then
//!   Bind/Execute/Sync (JDBC after `prepareThreshold`, pgx's statement cache)
//! * `literal`: simple query with the key written into the SQL text (every
//!   string is new, but all have one shape: `where id = <constant>`)
//! * `range`: simple query with a range on the key written into the text
//!   (planned from its values every time: the cost of looking for a shape
//!   that is not kept)
//!
//! usage: cargo run --release --example query_storm [SECONDS] [CONNECTIONS] [MODE]
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

struct Client {
    s: TcpStream,
    buf: Vec<u8>,
}

fn msg(out: &mut Vec<u8>, tag: u8, body: &[u8]) {
    out.push(tag);
    out.extend_from_slice(&((body.len() + 4) as i32).to_be_bytes());
    out.extend_from_slice(body);
}

impl Client {
    fn connect(port: u16) -> Client {
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.set_nodelay(true).unwrap();
        let mut body = 196608i32.to_be_bytes().to_vec();
        body.extend_from_slice(b"user\0postgres\0\0");
        let mut pkt = ((body.len() + 4) as i32).to_be_bytes().to_vec();
        pkt.extend_from_slice(&body);
        s.write_all(&pkt).unwrap();
        let mut c = Client { s, buf: Vec::new() };
        c.until_ready();
        c
    }

    fn read_msg(&mut self) -> (u8, usize) {
        let mut head = [0u8; 5];
        self.s.read_exact(&mut head).unwrap();
        let len = i32::from_be_bytes(head[1..5].try_into().unwrap()) as usize - 4;
        self.buf.resize(len, 0);
        self.s.read_exact(&mut self.buf).unwrap();
        (head[0], len)
    }

    /// Read up to ReadyForQuery; returns the number of DataRows.
    fn until_ready(&mut self) -> usize {
        let mut rows = 0;
        loop {
            match self.read_msg().0 {
                b'Z' => return rows,
                b'D' => rows += 1,
                b'E' => panic!("{}", String::from_utf8_lossy(&self.buf)),
                _ => {}
            }
        }
    }

    fn simple(&mut self, sql: &str) -> usize {
        let mut out = Vec::new();
        let mut b = sql.as_bytes().to_vec();
        b.push(0);
        msg(&mut out, b'Q', &b);
        self.s.write_all(&out).unwrap();
        self.until_ready()
    }

    fn parse(&self, out: &mut Vec<u8>, name: &str, sql: &str) {
        let mut b = Vec::new();
        b.extend_from_slice(name.as_bytes());
        b.push(0);
        b.extend_from_slice(sql.as_bytes());
        b.push(0);
        b.extend_from_slice(&0i16.to_be_bytes());
        msg(out, b'P', &b);
    }

    fn bind_execute(&self, out: &mut Vec<u8>, name: &str, param: &str, describe: bool) {
        let mut b = vec![0u8]; // unnamed portal
        b.extend_from_slice(name.as_bytes());
        b.push(0);
        b.extend_from_slice(&0i16.to_be_bytes()); // text parameters
        b.extend_from_slice(&1i16.to_be_bytes());
        b.extend_from_slice(&(param.len() as i32).to_be_bytes());
        b.extend_from_slice(param.as_bytes());
        b.extend_from_slice(&0i16.to_be_bytes()); // text results
        msg(out, b'B', &b);
        if describe {
            msg(out, b'D', b"P\0");
        }
        msg(out, b'E', &[0, 0, 0, 0, 0]);
        msg(out, b'S', &[]);
    }

    fn extended(&mut self, prepared: Option<&str>, sql: &str, param: &str) -> usize {
        let mut out = Vec::new();
        match prepared {
            Some(name) => self.bind_execute(&mut out, name, param, false),
            None => {
                self.parse(&mut out, "", sql);
                self.bind_execute(&mut out, "", param, true);
            }
        }
        self.s.write_all(&out).unwrap();
        self.until_ready()
    }

    fn prepare(&mut self, name: &str, sql: &str) {
        let mut out = Vec::new();
        self.parse(&mut out, name, sql);
        msg(&mut out, b'S', &[]);
        self.s.write_all(&out).unwrap();
        self.until_ready();
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.s.write_all(&[b'X', 0, 0, 0, 4]);
    }
}

/// utime + stime of a process, in seconds.
fn cpu_seconds(pid: u32) -> f64 {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    let rest = &stat[stat.rfind(')').unwrap() + 2..];
    let f: Vec<&str> = rest.split(' ').collect();
    (f[11].parse::<f64>().unwrap() + f[12].parse::<f64>().unwrap()) / 100.0
}

const LOOKUP: &str = "select id, name, balance, updated from accounts where id = $1";
const RANGE: &str = "select id, name, balance, updated from accounts where id between $1 and $1";

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let secs: u64 = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(5);
    let conns: usize = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(16);
    let mode = args.get(3).cloned().unwrap_or_else(|| "unnamed".into());
    let default_bin = concat!(env!("CARGO_MANIFEST_DIR"), "/target/release/pgrs");
    let bin_env = std::env::var("PGRS_BIN").ok();
    let bin = bin_env.as_deref().unwrap_or(default_bin);
    let port = 20000 + (std::process::id() % 20000) as u16;
    let mut child = std::process::Command::new("taskset")
        .args(["-c", "0,1", bin, "--memory", "-p", &port.to_string(), "--max-connections", "10000"])
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("run cargo build --release first");
    let cpus = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
    let mine: Vec<String> = (2..cpus.max(3)).map(|c| c.to_string()).collect();
    let _ = std::process::Command::new("taskset").args(["-a", "-p", "-c", &mine.join(","), &std::process::id().to_string()]).output();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut setup = loop {
        if let Ok(s) = TcpStream::connect(("127.0.0.1", port)) {
            drop(s);
            break Client::connect(port);
        }
        assert!(Instant::now() < deadline, "server did not start");
        std::thread::sleep(Duration::from_millis(20));
    };
    setup.simple("create table accounts (id int primary key, name text not null, balance numeric(12,2), updated timestamp)");
    setup.simple("insert into accounts select g, 'user' || g, g * 1.5, timestamp '2026-01-01' + g * interval '1 minute' from generate_series(1, 100000) g");

    let stop = Arc::new(AtomicBool::new(false));
    let done = Arc::new(AtomicUsize::new(0));
    let ready = Arc::new(std::sync::Barrier::new(conns + 1));
    let threads: Vec<_> = (0..conns)
        .map(|t| {
            let (stop, done, ready, mode) = (stop.clone(), done.clone(), ready.clone(), mode.clone());
            std::thread::spawn(move || {
                let mut c = Client::connect(port);
                if mode == "prepared" {
                    c.prepare("lookup", LOOKUP);
                }
                ready.wait();
                let mut k = t as u64 * 7717;
                let mut n = 0;
                while !stop.load(Ordering::Relaxed) {
                    k = (k * 7919 + 13) % 100000;
                    let id = (k + 1).to_string();
                    let rows = match mode.as_str() {
                        "unnamed" => c.extended(None, LOOKUP, &id),
                        "prepared" => c.extended(Some("lookup"), LOOKUP, &id),
                        "literal" => c.simple(&LOOKUP.replace("$1", &id)),
                        "range" => c.simple(&RANGE.replace("$1", &id)),
                        m => panic!("unknown mode {m}"),
                    };
                    assert_eq!(rows, 1);
                    n += 1;
                }
                done.fetch_add(n, Ordering::Relaxed);
            })
        })
        .collect();
    ready.wait();
    let cpu0 = cpu_seconds(child.id());
    let t0 = Instant::now();
    std::thread::sleep(Duration::from_secs(secs));
    stop.store(true, Ordering::Relaxed);
    let cpu = cpu_seconds(child.id()) - cpu0;
    let elapsed = t0.elapsed().as_secs_f64();
    for t in threads {
        t.join().unwrap();
    }
    let n = done.load(Ordering::Relaxed);
    println!("{mode}: {conns} connections, {secs} s, server on 2 CPUs");
    println!("queries: {n} ({:.0}/s)", n as f64 / elapsed);
    println!("server CPU per query: {:.1} us", cpu * 1e6 / n.max(1) as f64);
    let _ = child.kill();
    let _ = child.wait();
}
