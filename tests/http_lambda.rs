//! SQL over HTTP, health endpoints and the AWS Lambda runtime.

mod common;
use common::*;
use pgrs::engine::{Engine, Session};
use pgrs::json::{parse, Json};
use pgrs::storage::blob::{BlobStore, MemStore};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

fn serve(engine: Arc<Engine>, max: usize) -> SocketAddr {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    std::thread::spawn(move || pgrs::http::serve_listener(engine, l, max).unwrap());
    addr
}

/// Send one request on `conn` and read the response.
fn send(conn: &mut BufReader<TcpStream>, method: &str, path: &str, ctype: &str, body: &str) -> (u16, String) {
    let req = format!("{method} {path} HTTP/1.1\r\nHost: x\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\n\r\n{body}", body.len());
    conn.get_mut().write_all(req.as_bytes()).unwrap();
    let mut line = String::new();
    conn.read_line(&mut line).unwrap();
    let status: u16 = line.split_whitespace().nth(1).unwrap().parse().unwrap();
    let mut len = 0;
    loop {
        let mut h = String::new();
        conn.read_line(&mut h).unwrap();
        if h.trim().is_empty() {
            break;
        }
        if let Some(v) = h.to_ascii_lowercase().strip_prefix("content-length:") {
            len = v.trim().parse().unwrap();
        }
    }
    let mut b = vec![0u8; len];
    conn.read_exact(&mut b).unwrap();
    (status, String::from_utf8(b).unwrap())
}

fn http(addr: SocketAddr, method: &str, path: &str, ctype: &str, body: &str) -> (u16, Json) {
    let mut c = BufReader::new(TcpStream::connect(addr).unwrap());
    let (s, b) = send(&mut c, method, path, ctype, body);
    (s, parse(&b).unwrap_or_else(|e| panic!("{e}: {b}")))
}

fn sql(addr: SocketAddr, body: &str) -> (u16, Json) {
    let ctype = if body.starts_with('{') { "application/json" } else { "text/plain" };
    http(addr, "POST", "/sql", ctype, body)
}

fn rows_of(j: &Json, i: usize) -> String {
    match j.get("results").unwrap() {
        Json::Arr(r) => r[i].get("rows").unwrap().to_json(),
        _ => unreachable!(),
    }
}

fn s(j: &Json, path: &[&str]) -> String {
    j.path(path).unwrap_or_else(|| panic!("{path:?} missing in {}", j.to_json())).to_json()
}

#[test]
fn sql_over_http() {
    let store: Arc<dyn BlobStore> = Arc::new(MemStore::default());
    let primary = Engine::open_store(store.clone()).unwrap();
    let addr = serve(primary.clone(), 100);

    let (st, j) = sql(addr, "create table t (id int primary key, v text, ok boolean, n numeric(6,2)); insert into t values (1, 'a', true, 1.5), (2, null, false, -2)");
    assert_eq!(st, 200, "{}", j.to_json());
    assert_eq!(j.get("results").unwrap().to_json(), r#"[{"command":"CREATE TABLE","rowCount":"0"},{"command":"INSERT 0 2","rowCount":"2"}]"#.replace("\"0\"", "0").replace("\"2\"", "2"));

    // parameters, column types, NULLs
    let (st, j) = sql(addr, r#"{"query": "select id, v, ok, n from t where id >= $1 order by id", "params": [1]}"#);
    assert_eq!(st, 200);
    assert_eq!(rows_of(&j, 0), r#"[[1,"a",true,"1.50"],[2,null,false,"-2.00"]]"#);
    assert_eq!(
        s(&j, &["results"]).contains(r#"{"name":"id","type":"integer"}"#) && s(&j, &["results"]).contains(r#""type":"numeric(6,2)""#),
        true
    );
    let (_, j) = sql(addr, r#"{"query": "select $1::text || '!', $2::int + 1", "params": ["q\"uote", 41]}"#);
    assert_eq!(rows_of(&j, 0), r#"[["q\"uote!",42]]"#);

    // one request is one implicit transaction: an error undoes it all
    let (st, j) = sql(addr, "insert into t values (3, 'c', true, 0); insert into t values (1, 'dup', true, 0)");
    assert_eq!(st, 400);
    assert_eq!(s(&j, &["error", "code"]), "\"23505\"");
    assert_eq!(s(&j, &["results"]), "[]");
    let (_, j) = sql(addr, "select count(*) from t");
    assert_eq!(rows_of(&j, 0), "[[2]]");
    sql(addr, "insert into t values (3, 'c', true, 0)");
    let (st, j) = sql(addr, "selec 1");
    assert_eq!((st, s(&j, &["error", "code"]), s(&j, &["error", "position"])), (400, "\"42601\"".into(), "1".into()));

    // "transaction": all or nothing
    let (st, _) = sql(addr, r#"{"query": "insert into t values (4, 'd', true, 0); insert into t values (1, 'dup', true, 0)", "transaction": true}"#);
    assert_eq!(st, 400);
    let (_, j) = sql(addr, "select count(*) from t");
    assert_eq!(rows_of(&j, 0), "[[3]]");
    let (st, _) = sql(addr, r#"{"query": "insert into t values (4, 'd', true, 0); update t set v = 'D' where id = 4", "transaction": true}"#);
    assert_eq!(st, 200);
    let (_, j) = sql(addr, "select v from t where id = 4");
    assert_eq!(rows_of(&j, 0), r#"[["D"]]"#);

    // bad requests
    for (body, ct) in [("{\"query\": 1}", "application/json"), ("{nope", "application/json"), ("{\"query\":\"select 1\",\"params\":[{}]}", "application/json")] {
        let (st, j) = http(addr, "POST", "/sql", ct, body);
        assert_eq!((st, s(&j, &["error", "code"])), (400, "\"08P01\"".to_string()), "{body}");
    }
    assert_eq!(http(addr, "GET", "/sql", "", "").0, 405);
    assert_eq!(http(addr, "GET", "/nope", "", "").0, 404);

    // health and role endpoints
    assert_eq!(http(addr, "GET", "/healthz", "", "").0, 200);
    assert_eq!(http(addr, "GET", "/primary", "", "").0, 200);
    assert_eq!(http(addr, "GET", "/replica", "", "").0, 503);
    let (_, j) = http(addr, "GET", "/status?verbose=1", "", "");
    assert_eq!(s(&j, &["role"]), "\"primary\"");
    assert_eq!(s(&j, &["storage"]), "\"memory://\"");

    // a replica serves reads and refuses writes with 409
    let replica = Engine::open_replica(store, None).unwrap();
    let raddr = serve(replica.clone(), 100);
    let (_, j) = sql(raddr, "select count(*) from t");
    assert_eq!(rows_of(&j, 0), "[[4]]");
    let (st, j) = sql(raddr, "delete from t");
    assert_eq!((st, s(&j, &["error", "code"])), (409, "\"25006\"".into()));
    assert_eq!(http(raddr, "GET", "/primary", "", "").0, 503);
    assert_eq!(http(raddr, "GET", "/replica", "", "").0, 200);

    // keep-alive: several requests on one connection
    let mut c = BufReader::new(TcpStream::connect(addr).unwrap());
    for i in 0..3 {
        let (st, b) = send(&mut c, "POST", "/sql", "text/plain", &format!("select {i}"));
        assert_eq!(st, 200);
        assert!(b.contains(&format!("[[{i}]]")), "{b}");
    }
}

#[test]
fn http_connection_limit() {
    let addr = serve(Engine::in_memory(), 1);
    let mut held = BufReader::new(TcpStream::connect(addr).unwrap());
    assert_eq!(send(&mut held, "GET", "/healthz", "", "").0, 200);
    let (st, j) = http(addr, "GET", "/healthz", "", "");
    assert_eq!((st, s(&j, &["error", "code"])), (503, "\"53300\"".into()));
}

// ---------------------------------------------------------------- Lambda

/// Imitation of the Lambda runtime API: hands out queued events and
/// reports every response.
struct FakeRuntime {
    events: Mutex<Vec<(String, String)>>,
    responses: Mutex<mpsc::Sender<(String, String)>>,
}

fn fake_runtime(events: Vec<String>) -> (String, mpsc::Receiver<(String, String)>) {
    let (tx, rx) = mpsc::channel();
    let rt = Arc::new(FakeRuntime {
        events: Mutex::new(events.into_iter().enumerate().rev().map(|(i, e)| (format!("req-{i}"), e)).collect()),
        responses: Mutex::new(tx),
    });
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap().to_string();
    std::thread::spawn(move || {
        for conn in l.incoming() {
            let rt = rt.clone();
            std::thread::spawn(move || {
                let mut r = BufReader::new(conn.unwrap());
                let mut line = String::new();
                r.read_line(&mut line).unwrap();
                let path = line.split_whitespace().nth(1).unwrap().to_string();
                let mut headers = HashMap::new();
                loop {
                    let mut h = String::new();
                    r.read_line(&mut h).unwrap();
                    if h.trim().is_empty() {
                        break;
                    }
                    let (k, v) = h.split_once(':').unwrap();
                    headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
                }
                let len: usize = headers.get("content-length").map(|v| v.parse().unwrap()).unwrap_or(0);
                let mut body = vec![0u8; len];
                r.read_exact(&mut body).unwrap();
                let mut w = r.into_inner();
                if path.ends_with("/invocation/next") {
                    let next = rt.events.lock().unwrap().pop();
                    let Some((id, ev)) = next else {
                        std::thread::sleep(Duration::from_secs(3600)); // no more work: block like Lambda
                        return;
                    };
                    // chunked, as the real runtime API may answer
                    write!(w, "HTTP/1.1 200 OK\r\nLambda-Runtime-Aws-Request-Id: {id}\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{ev}\r\n0\r\n\r\n", ev.len()).unwrap();
                } else {
                    let what = path.split('/').filter(|s| !s.is_empty()).skip(2).collect::<Vec<_>>().join("/");
                    rt.responses.lock().unwrap().send((what, String::from_utf8(body).unwrap())).unwrap();
                    write!(w, "HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\n\r\n").unwrap();
                }
            });
        }
    });
    (addr, rx)
}

fn b64(data: &[u8]) -> String {
    const A: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            out.push(if i <= c.len() { A[(n >> (18 - 6 * i) & 63) as usize] as char } else { '=' });
        }
    }
    out
}

#[test]
fn lambda_runtime() {
    let function_url = r#"{"version":"2.0","rawPath":"/sql","requestContext":{"http":{"method":"POST"}},"headers":{"content-type":"application/json"},"body":"{\"query\":\"create table t (x int); insert into t values (1), (2)\"}","isBase64Encoded":false}"#;
    let rest_api = format!(
        r#"{{"httpMethod":"POST","path":"/sql","headers":{{"Content-Type":"text/plain"}},"body":"{}","isBase64Encoded":true}}"#,
        b64(b"select sum(x) from t")
    );
    let direct = r#"{"query": "select count(*) from t where x > $1", "params": [1]}"#;
    let health = r#"{"version":"2.0","rawPath":"/replica","requestContext":{"http":{"method":"GET"}}}"#;
    let (api, responses) = fake_runtime(vec![function_url.into(), rest_api, direct.into(), health.into()]);
    let engine = Engine::open_store(Arc::new(MemStore::default())).unwrap();
    std::thread::spawn(move || pgrs::lambda::run(engine, &api));

    let mut got = Vec::new();
    for _ in 0..4 {
        got.push(responses.recv_timeout(Duration::from_secs(10)).expect("a response"));
    }
    let j: Vec<Json> = got.iter().map(|(_, b)| parse(b).unwrap()).collect();
    assert_eq!(got[0].0, "invocation/req-0/response");
    assert_eq!(s(&j[0], &["statusCode"]), "200");
    let inner = parse(j[0].get("body").unwrap().as_str().unwrap()).unwrap();
    assert_eq!(s(&inner, &["results"]), r#"[{"command":"CREATE TABLE","rowCount":0},{"command":"INSERT 0 2","rowCount":2}]"#);
    let inner = parse(j[1].get("body").unwrap().as_str().unwrap()).unwrap();
    assert_eq!(rows_of(&inner, 0), "[[3]]");
    // direct invocation answers with the result itself
    assert_eq!(got[2].0, "invocation/req-2/response");
    assert_eq!(rows_of(&j[2], 0), "[[1]]");
    assert_eq!(s(&j[3], &["statusCode"]), "503", "a primary is not a replica");
}

#[test]
fn lambda_replica_catches_up_per_invocation() {
    let store: Arc<dyn BlobStore> = Arc::new(MemStore::default());
    let primary = Engine::open_store(store.clone()).unwrap();
    let mut p = Session::new(primary.clone());
    exec(&mut p, "create table t (x int)");
    let replica = Engine::open_replica(store, None).unwrap();
    let ask = |engine: &Arc<Engine>| {
        let out = pgrs::lambda::handle_event(engine, br#"{"query": "select count(*) from t"}"#);
        rows_of(&parse(&String::from_utf8(out).unwrap()).unwrap(), 0)
    };
    assert_eq!(ask(&replica), "[[0]]");
    exec(&mut p, "insert into t values (1), (2)");
    assert_eq!(ask(&replica), "[[2]]", "no background thread: the invocation itself catches up");
    exec(&mut p, "insert into t values (3)");
    primary.checkpoint().unwrap();
    assert_eq!(ask(&replica), "[[3]]");
}

#[test]
fn lambda_init_error_is_reported() {
    let (api, responses) = fake_runtime(vec![]);
    pgrs::lambda::report_init_error(&api, "could not open s3://nowhere: denied");
    let (what, body) = responses.recv_timeout(Duration::from_secs(10)).unwrap();
    assert_eq!(what, "init/error");
    assert!(body.contains("could not open s3://nowhere"), "{body}");
}

#[test]
fn lambda_writer_thawed_after_another_took_over() {
    // Lambda can freeze an environment, serve from a new one, then thaw
    // the old one again: it must not answer from its stale copy.
    let store: Arc<dyn BlobStore> = Arc::new(MemStore::default());
    let a = Engine::open_store(store.clone()).unwrap();
    let call = |e: &Arc<Engine>, q: &str| parse(&String::from_utf8(pgrs::lambda::handle_event(e, format!(r#"{{"query": "{q}"}}"#).as_bytes())).unwrap()).unwrap();
    call(&a, "create table t (x int); insert into t values (1)");
    let b = Engine::open_store(store.clone()).unwrap(); // a is frozen meanwhile
    call(&b, "insert into t values (2)");
    assert_eq!(rows_of(&call(&a, "select count(*) from t"), 0), "[[2]]", "a reloads before answering");
    assert!(call(&a, "insert into t values (3)").get("error").is_none());
    // b, thawed in turn, takes over again and sees a's write
    assert_eq!(rows_of(&call(&b, "select count(*) from t"), 0), "[[3]]");

    // also after a checkpoint by the other one
    b.checkpoint().unwrap();
    call(&b, "insert into t values (4)");
    assert_eq!(rows_of(&call(&a, "select count(*) from t"), 0), "[[4]]");

    // and after a was fenced by a failed write
    call(&b, "insert into t values (5)");
    let j = call(&a, "insert into t values (6)");
    assert!(j.get("error").is_none(), "{}", j.to_json());
    assert_eq!(rows_of(&call(&a, "select count(*) from t"), 0), "[[6]]");
}
