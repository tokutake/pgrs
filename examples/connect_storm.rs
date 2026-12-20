//! A reconnect storm against a server with password (SCRAM-SHA-256)
//! authentication, as after scaling the application tier out 10x: every
//! new instance opens its connection pool at the same moment.
//!
//! The server runs as a separate process (build it first with
//! `cargo build --release`) pinned to CPUs 0-1, the clients to the others,
//! so the clients' own PBKDF2 does not take the server's CPU. Reports the
//! server's CPU time per login, logins per second, and the latency of a
//! primary-key lookup on a connection that was already open.
//!
//! usage: cargo run --release --example connect_storm [SECONDS] [STORM_THREADS]
use pgrs::scram::{b64_decode, b64_encode, pbkdf2_sha256};
use pgrs::sha256::{hmac_sha256, sha256};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const PASSWORD: &str = "storm-secret";

struct Client {
    s: TcpStream,
}

fn read_msg(s: &mut TcpStream) -> (u8, Vec<u8>) {
    let mut head = [0u8; 5];
    s.read_exact(&mut head).unwrap();
    let len = i32::from_be_bytes(head[1..5].try_into().unwrap()) as usize - 4;
    let mut body = vec![0u8; len];
    s.read_exact(&mut body).unwrap();
    (head[0], body)
}

fn send(s: &mut TcpStream, tag: u8, body: &[u8]) {
    let mut m = vec![tag];
    m.extend_from_slice(&((body.len() + 4) as i32).to_be_bytes());
    m.extend_from_slice(body);
    s.write_all(&m).unwrap();
}

/// Salted passwords by salt: a client derives it once per salt it sees.
type SaltCache = Mutex<HashMap<Vec<u8>, [u8; 32]>>;

impl Client {
    fn connect(port: u16, cache: &SaltCache) -> Client {
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.set_nodelay(true).unwrap();
        let mut body = 196608i32.to_be_bytes().to_vec();
        body.extend_from_slice(b"user\0postgres\0\0");
        let mut pkt = ((body.len() + 4) as i32).to_be_bytes().to_vec();
        pkt.extend_from_slice(&body);
        s.write_all(&pkt).unwrap();
        let (t, b) = read_msg(&mut s);
        assert!(t == b'R' && b[..4] == 10i32.to_be_bytes(), "expected SASL, got {}", t as char);
        let cnonce = b64_encode(&pgrs::scram::random_bytes(18));
        let first_bare = format!("n=postgres,r={cnonce}");
        let first = format!("n,,{first_bare}");
        let mut m = b"SCRAM-SHA-256\0".to_vec();
        m.extend_from_slice(&(first.len() as i32).to_be_bytes());
        m.extend_from_slice(first.as_bytes());
        send(&mut s, b'p', &m);
        let (t, b) = read_msg(&mut s);
        assert_eq!(t, b'R');
        let server_first = String::from_utf8(b[4..].to_vec()).unwrap();
        let field = |k: &str| server_first.split(',').find_map(|p| p.strip_prefix(k)).unwrap().to_string();
        let (nonce, salt, iters) = (field("r="), b64_decode(&field("s=")).unwrap(), field("i=").parse::<u32>().unwrap());
        let cached = cache.lock().unwrap().get(&salt).copied();
        let salted = cached.unwrap_or_else(|| {
            let v = pbkdf2_sha256(PASSWORD.as_bytes(), &salt, iters);
            cache.lock().unwrap().insert(salt.clone(), v);
            v
        });
        let without = format!("c=biws,r={nonce}");
        let auth = format!("{first_bare},{server_first},{without}");
        let ck = hmac_sha256(&salted, b"Client Key");
        let sig = hmac_sha256(&sha256(&ck), auth.as_bytes());
        let proof: Vec<u8> = ck.iter().zip(sig).map(|(a, b)| a ^ b).collect();
        send(&mut s, b'p', format!("{without},p={}", b64_encode(&proof)).as_bytes());
        loop {
            let (t, b) = read_msg(&mut s);
            match t {
                b'Z' => break,
                b'E' => panic!("login failed: {}", String::from_utf8_lossy(&b)),
                _ => {}
            }
        }
        Client { s }
    }

    fn query(&mut self, sql: &str) {
        let mut b = sql.as_bytes().to_vec();
        b.push(0);
        send(&mut self.s, b'Q', &b);
        loop {
            let (t, b) = read_msg(&mut self.s);
            match t {
                b'Z' => return,
                b'E' => panic!("{}", String::from_utf8_lossy(&b)),
                _ => {}
            }
        }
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
    // fields 14 and 15 of stat; rest starts at field 3
    (f[11].parse::<f64>().unwrap() + f[12].parse::<f64>().unwrap()) / 100.0
}

fn pct(v: &[Duration], p: f64) -> Duration {
    v[((v.len() as f64 * p) as usize).min(v.len() - 1)]
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let secs: u64 = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(10);
    let storm: usize = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(16);
    let bin = concat!(env!("CARGO_MANIFEST_DIR"), "/target/release/pgrs");
    let port = 20000 + (std::process::id() % 20000) as u16;
    let mut child = std::process::Command::new("taskset")
        .args(["-c", "0,1", bin, "--memory", "--password", PASSWORD, "-p", &port.to_string(), "--max-connections", "10000"])
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("run cargo build --release first");
    let cpus = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
    let mine: Vec<String> = (2..cpus.max(3)).map(|c| c.to_string()).collect();
    let _ = std::process::Command::new("taskset").args(["-a", "-p", "-c", &mine.join(","), &std::process::id().to_string()]).output();
    let cache = Arc::new(SaltCache::default());
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut setup = loop {
        if let Ok(s) = TcpStream::connect(("127.0.0.1", port)) {
            drop(s);
            break Client::connect(port, &cache);
        }
        assert!(Instant::now() < deadline, "server did not start");
        std::thread::sleep(Duration::from_millis(20));
    };
    setup.query("create table t (id int primary key, v int)");
    setup.query("insert into t select g, g * 2 from generate_series(1, 100000) g");

    let stop = Arc::new(AtomicBool::new(false));
    let logins = Arc::new(AtomicUsize::new(0));
    // the steady client: a connection opened before the storm
    let fg = {
        let (stop, cache) = (stop.clone(), cache.clone());
        std::thread::spawn(move || {
            let mut c = Client::connect(port, &cache);
            let mut lat = Vec::new();
            let mut k = 0u64;
            while !stop.load(Ordering::Relaxed) {
                k = (k * 7919 + 13) % 100000;
                let t = Instant::now();
                c.query(&format!("select v from t where id = {}", k + 1));
                lat.push(t.elapsed());
                std::thread::sleep(Duration::from_millis(1));
            }
            lat
        })
    };
    std::thread::sleep(Duration::from_millis(300));
    let cpu0 = cpu_seconds(child.id());
    let t0 = Instant::now();
    let storm_threads: Vec<_> = (0..storm)
        .map(|_| {
            let (stop, cache, logins) = (stop.clone(), cache.clone(), logins.clone());
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    let mut c = Client::connect(port, &cache);
                    c.query("select 1");
                    logins.fetch_add(1, Ordering::Relaxed);
                }
            })
        })
        .collect();
    std::thread::sleep(Duration::from_secs(secs));
    stop.store(true, Ordering::Relaxed);
    for t in storm_threads {
        t.join().unwrap();
    }
    let elapsed = t0.elapsed().as_secs_f64();
    let cpu = cpu_seconds(child.id()) - cpu0;
    let mut lat = fg.join().unwrap();
    lat.sort();
    let n = logins.load(Ordering::Relaxed);
    println!("storm threads {storm}, {secs} s, server on 2 CPUs");
    println!("logins: {n} ({:.0}/s)", n as f64 / elapsed);
    println!("server CPU per login: {:.2} ms", cpu * 1000.0 / n.max(1) as f64);
    println!(
        "lookup on an open connection: {} queries, p50 {:?} p99 {:?} p99.9 {:?} max {:?}",
        lat.len(),
        pct(&lat, 0.5),
        pct(&lat, 0.99),
        pct(&lat, 0.999),
        lat[lat.len() - 1]
    );
    let _ = child.kill();
    let _ = child.wait();
}
