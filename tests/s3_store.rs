//! The S3 client against a small in-process S3 imitation that checks every
//! request's SigV4 signature. Run with `cargo test --features s3`.
#![cfg(feature = "s3")]

mod common;
use common::*;
use pgrs::engine::{Engine, Session};
use pgrs::sha256::{hex, sha256};
use pgrs::storage::blob::BlobStore;
use pgrs::storage::s3::{sign, S3Config, S3Store, SignInput};
use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

const AK: &str = "AKIDTEST";
const SK: &str = "secret/key+test";
const BUCKET: &str = "bkt";

#[derive(Default)]
struct FakeS3 {
    objects: Mutex<BTreeMap<String, Vec<u8>>>,
    /// Answer this many requests with 503 first.
    fail_next: AtomicUsize,
    requests: AtomicUsize,
}

fn pct_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            out.push(u8::from_str_radix(&s[i + 1..i + 3], 16).unwrap());
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).unwrap()
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

impl FakeS3 {
    fn start() -> (Arc<FakeS3>, SocketAddr) {
        let fake = Arc::new(FakeS3::default());
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let f = fake.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let f = f.clone();
                std::thread::spawn(move || f.serve(stream.unwrap()));
            }
        });
        (fake, addr)
    }

    fn serve(&self, stream: TcpStream) {
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut writer = stream;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                return;
            }
            let mut parts = line.split_whitespace();
            let (method, target) = (parts.next().unwrap().to_string(), parts.next().unwrap().to_string());
            let mut headers = HashMap::new();
            loop {
                let mut h = String::new();
                reader.read_line(&mut h).unwrap();
                let h = h.trim_end();
                if h.is_empty() {
                    break;
                }
                let (k, v) = h.split_once(':').unwrap();
                headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
            }
            let len: usize = headers.get("content-length").map(|v| v.parse().unwrap()).unwrap_or(0);
            let mut body = vec![0u8; len];
            reader.read_exact(&mut body).unwrap();
            let (status, resp) = self.handle(&method, &target, &headers, &body);
            let reason = if status < 300 { "OK" } else { "ERR" };
            write!(writer, "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\n\r\n", resp.len()).unwrap();
            writer.write_all(&resp).unwrap();
            writer.flush().unwrap();
        }
    }

    fn handle(&self, method: &str, target: &str, headers: &HashMap<String, String>, body: &[u8]) -> (u16, Vec<u8>) {
        self.requests.fetch_add(1, Ordering::SeqCst);
        if self.fail_next.load(Ordering::SeqCst) > 0 {
            self.fail_next.fetch_sub(1, Ordering::SeqCst);
            return (503, b"<Error><Code>SlowDown</Code></Error>".to_vec());
        }
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        // --- verify the signature
        let auth = headers.get("authorization").expect("signed request");
        let signed: Vec<&str> = auth.split("SignedHeaders=").nth(1).unwrap().split(',').next().unwrap().split(';').collect();
        assert!(signed.contains(&"host") && signed.contains(&"x-amz-date") && signed.contains(&"x-amz-content-sha256"));
        assert!(signed.contains(&"x-amz-security-token"), "session token is signed");
        let payload_hash = headers["x-amz-content-sha256"].clone();
        assert_eq!(payload_hash, hex(&sha256(body)), "payload hash");
        let hs: Vec<(String, String)> = signed.iter().map(|k| (k.to_string(), headers[*k].clone())).collect();
        let expect = sign(&SignInput {
            method,
            canonical_uri: path,
            canonical_query: query,
            headers: &hs,
            payload_hash: &payload_hash,
            amz_date: &headers["x-amz-date"],
            region: "us-east-1",
            service: "s3",
            access_key: AK,
            secret_key: SK,
        });
        if &expect != auth {
            return (403, b"<Error><Code>SignatureDoesNotMatch</Code></Error>".to_vec());
        }
        // --- the operation
        let rest = path.strip_prefix(&format!("/{BUCKET}")).expect("path-style bucket");
        let mut objects = self.objects.lock().unwrap();
        if rest.is_empty() || rest == "/" {
            assert_eq!(method, "GET");
            let q: HashMap<String, String> = query
                .split('&')
                .filter(|s| !s.is_empty())
                .map(|kv| {
                    let (k, v) = kv.split_once('=').unwrap();
                    (pct_decode(k), pct_decode(v))
                })
                .collect();
            assert_eq!(q["list-type"], "2");
            let prefix = q.get("prefix").cloned().unwrap_or_default();
            // continue after the token, or else after start-after
            let after = q.get("continuation-token").or(q.get("start-after")).cloned();
            // two keys per page, to exercise continuation
            let page: Vec<&String> = objects
                .keys()
                .filter(|k| k.starts_with(&prefix) && after.as_ref().is_none_or(|a| *k > a))
                .take(3)
                .collect();
            let more = page.len() > 2;
            let page = &page[..page.len().min(2)];
            let mut xml = String::from("<ListBucketResult>");
            for k in page {
                xml.push_str(&format!("<Contents><Key>{}</Key></Contents>", xml_escape(k)));
            }
            xml.push_str(&format!("<IsTruncated>{more}</IsTruncated>"));
            if more {
                xml.push_str(&format!("<NextContinuationToken>{}</NextContinuationToken>", xml_escape(page[1])));
            }
            xml.push_str("</ListBucketResult>");
            return (200, xml.into_bytes());
        }
        let key = pct_decode(&rest[1..]);
        match method {
            "GET" => match objects.get(&key) {
                Some(v) => (200, v.clone()),
                None => (404, b"<Error><Code>NoSuchKey</Code></Error>".to_vec()),
            },
            "PUT" => {
                if headers.get("if-none-match").map(|v| v.as_str()) == Some("*") && objects.contains_key(&key) {
                    return (412, b"<Error><Code>PreconditionFailed</Code></Error>".to_vec());
                }
                objects.insert(key, body.to_vec());
                (200, vec![])
            }
            "DELETE" => {
                objects.remove(&key);
                (204, vec![])
            }
            _ => (405, vec![]),
        }
    }
}

fn client(addr: SocketAddr, prefix: &str) -> S3Store {
    S3Store::new(S3Config {
        endpoint: format!("http://{addr}"),
        bucket: BUCKET.into(),
        prefix: prefix.into(),
        region: "us-east-1".into(),
        access_key: AK.into(),
        secret_key: SK.into(),
        session_token: Some("session-token".into()),
        path_style: true,
        use_env_proxy: false,
    })
    .unwrap()
}

#[test]
fn blob_operations() {
    let (fake, addr) = FakeS3::start();
    let s = client(addr, "db1");
    assert_eq!(s.get("control/1").unwrap(), None);
    s.put("base/1-ab/16384", b"heap").unwrap();
    assert_eq!(s.get("base/1-ab/16384").unwrap().as_deref(), Some(&b"heap"[..]));
    assert!(s.put_new("wal/001", b"one").unwrap());
    assert!(!s.put_new("wal/001", b"two").unwrap());
    for i in 2..=6 {
        s.put(&format!("wal/{i:03}"), b"x").unwrap();
    }
    s.put("odd key & more", b"").unwrap();
    // pages of two
    assert_eq!(s.list("wal/").unwrap(), vec!["wal/001", "wal/002", "wal/003", "wal/004", "wal/005", "wal/006"]);
    // start-after, across pages
    assert_eq!(s.list_after("wal/", "wal/002").unwrap(), vec!["wal/003", "wal/004", "wal/005", "wal/006"]);
    assert_eq!(s.list_after("wal/", "wal/006").unwrap(), Vec::<String>::new());
    assert_eq!(s.list("odd").unwrap(), vec!["odd key & more"]);
    assert_eq!(s.get("odd key & more").unwrap().as_deref(), Some(&b""[..]));
    s.delete("wal/001").unwrap();
    s.delete("wal/001").unwrap();
    assert_eq!(s.list("wal/").unwrap().len(), 5);
    // the prefix isolates databases sharing a bucket
    assert!(fake.objects.lock().unwrap().keys().all(|k| k.starts_with("db1/")));
    assert_eq!(client(addr, "db2").list("").unwrap(), Vec::<String>::new());

    // transient errors are retried
    fake.fail_next.store(2, Ordering::SeqCst);
    s.put("retry", b"ok").unwrap();
    assert_eq!(s.get("retry").unwrap().as_deref(), Some(&b"ok"[..]));
    fake.fail_next.store(100, Ordering::SeqCst);
    assert_eq!(s.get("retry").unwrap_err().code, "58030");
    fake.fail_next.store(0, Ordering::SeqCst);

    // a wrong secret is rejected by the server, not silently accepted
    let bad = S3Store::new(S3Config {
        endpoint: format!("http://{addr}"),
        bucket: BUCKET.into(),
        prefix: "db1".into(),
        region: "us-east-1".into(),
        access_key: AK.into(),
        secret_key: "wrong".into(),
        session_token: Some("session-token".into()),
        path_style: true,
        use_env_proxy: false,
    })
    .unwrap();
    let e = bad.get("retry").unwrap_err();
    assert!(e.message.contains("403"), "{}", e.message);
}

#[test]
fn database_on_s3() {
    let (fake, addr) = FakeS3::start();
    let store: Arc<dyn BlobStore> = Arc::new(client(addr, "prod"));
    let primary = Engine::open_store(store.clone()).unwrap();
    let mut p = Session::new(primary.clone());
    exec(&mut p, "create table t (id serial primary key, v text)");
    for i in 0..20 {
        exec(&mut p, &format!("insert into t (v) values ('row {i}')"));
    }
    let replica = Engine::open_replica(Arc::new(client(addr, "prod")), None).unwrap();
    let mut r = Session::new(replica.clone());
    assert_eq!(val(&mut r, "select count(*) from t"), "20");
    exec(&mut p, "delete from t where id <= 10");
    primary.checkpoint().unwrap();
    exec(&mut p, "insert into t (v) values ('after')");
    replica.refresh().unwrap();
    assert_eq!(val(&mut r, "select count(*) from t"), "11");
    assert!(fake.requests.load(Ordering::SeqCst) > 20);
    // a cold start elsewhere sees everything
    drop((p, primary));
    let engine = Engine::open_store(Arc::new(client(addr, "prod"))).unwrap();
    let mut s = Session::new(engine);
    assert_eq!(val(&mut s, "select max(v) from t"), "row 19");
    assert_eq!(val(&mut s, "select count(*) from t"), "11");
}
