//! AWS Lambda custom runtime (the `bootstrap` of a `provided.al2023`
//! function). Started automatically when `AWS_LAMBDA_RUNTIME_API` is set.
//!
//! Events:
//!  * API Gateway (REST or HTTP API) and function URL requests are served
//!    like the HTTP front end (`POST /sql`, `GET /healthz`, ...).
//!  * Any other event is taken as a SQL request
//!    (`{"query": "...", "params": [...]}`) and answered with the result
//!    object itself.
//!
//! Lambda freezes the process between invocations, so a replica cannot
//! follow the primary in the background: it catches up at the start of
//! every invocation instead. The primary must be a function with reserved
//! concurrency 1 (one writer); replicas can scale freely.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::sync::Arc;

use crate::engine::Engine;
use crate::http::{route, run_sql};
use crate::json::{base64_decode, obj, parse, Json};

const API_VERSION: &str = "2018-06-01";

/// One HTTP/1.1 request to the runtime API.
fn call(api: &str, method: &str, path: &str, body: &[u8]) -> std::io::Result<(u16, HashMap<String, String>, Vec<u8>)> {
    let mut s = TcpStream::connect(api)?;
    write!(
        s,
        "{method} {path} HTTP/1.1\r\nHost: {api}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )?;
    s.write_all(body)?;
    s.flush()?;
    let mut r = BufReader::new(s);
    let mut line = String::new();
    r.read_line(&mut line)?;
    let status: u16 = line.split_whitespace().nth(1).and_then(|c| c.parse().ok()).unwrap_or(0);
    let mut headers = HashMap::new();
    loop {
        let mut h = String::new();
        if r.read_line(&mut h)? == 0 {
            break;
        }
        let h = h.trim_end();
        if h.is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    let mut out = Vec::new();
    if headers.get("transfer-encoding").is_some_and(|v| v.eq_ignore_ascii_case("chunked")) {
        loop {
            let mut size = String::new();
            r.read_line(&mut size)?;
            let n = usize::from_str_radix(size.trim().split(';').next().unwrap_or("0"), 16).unwrap_or(0);
            if n == 0 {
                break;
            }
            let mut chunk = vec![0u8; n + 2];
            r.read_exact(&mut chunk)?;
            out.extend_from_slice(&chunk[..n]);
        }
    } else if let Some(n) = headers.get("content-length").and_then(|v| v.parse::<usize>().ok()) {
        out.resize(n, 0);
        r.read_exact(&mut out)?;
    } else {
        r.read_to_end(&mut out)?;
    }
    Ok((status, headers, out))
}

fn error_payload(kind: &str, msg: &str) -> Vec<u8> {
    obj(vec![("errorType", Json::Str(kind.into())), ("errorMessage", Json::Str(msg.into()))]).to_json().into_bytes()
}

/// Tell Lambda that initialisation failed (e.g. the store is unreachable).
pub fn report_init_error(api: &str, msg: &str) {
    let _ = call(api, "POST", &format!("/{API_VERSION}/runtime/init/error"), &error_payload("pgrs.InitError", msg));
}

/// Header lookup that ignores case (REST API events keep the client's case).
fn header<'a>(event: &'a Json, name: &str) -> Option<&'a str> {
    match event.get("headers")? {
        Json::Obj(fields) => fields.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).and_then(|(_, v)| v.as_str()),
        _ => None,
    }
}

/// Answer one invocation; returns the response payload.
pub fn handle_event(engine: &Arc<Engine>, event: &[u8]) -> Vec<u8> {
    // Lambda may thaw an environment that slept while another one served:
    // a replica catches up, a primary checks that it still is the newest.
    if let Err(e) = engine.refresh().and_then(|_| engine.reclaim_primary()) {
        eprintln!("pgrs: could not catch up with the store: {}", e.message);
    }
    let Ok(ev) = parse(&String::from_utf8_lossy(event)) else {
        return run_sql(engine, Some("application/json"), event).body.into_bytes();
    };
    let method = ev.path(&["requestContext", "http", "method"]).or_else(|| ev.get("httpMethod")).and_then(|m| m.as_str());
    let Some(method) = method else {
        // direct invocation: the event is the SQL request
        return run_sql(engine, Some("application/json"), event).body.into_bytes();
    };
    let path = ev.get("rawPath").or_else(|| ev.get("path")).and_then(|p| p.as_str()).unwrap_or("/");
    let body: Vec<u8> = match ev.get("body").and_then(|b| b.as_str()) {
        None => Vec::new(),
        Some(b) if ev.get("isBase64Encoded").and_then(|v| v.as_bool()).unwrap_or(false) => base64_decode(b).unwrap_or_default(),
        Some(b) => b.as_bytes().to_vec(),
    };
    let r = route(engine, method, path, header(&ev, "content-type"), &body);
    obj(vec![
        ("statusCode", Json::Num(r.status.to_string())),
        ("headers", obj(vec![("content-type", Json::Str(r.content_type.into()))])),
        ("body", Json::Str(r.body)),
        ("isBase64Encoded", Json::Bool(false)),
    ])
    .to_json()
    .into_bytes()
}

/// The runtime loop: fetch an invocation, answer it, repeat.
pub fn run(engine: Arc<Engine>, api: &str) -> std::io::Result<()> {
    eprintln!("pgrs: Lambda runtime ({})", if engine.is_read_only() { "read-only replica" } else { "primary" });
    loop {
        let (status, headers, event) = call(api, "GET", &format!("/{API_VERSION}/runtime/invocation/next"), b"")?;
        if status != 200 {
            return Err(std::io::Error::other(format!("runtime API answered {status} to /invocation/next")));
        }
        let Some(id) = headers.get("lambda-runtime-aws-request-id").cloned() else {
            return Err(std::io::Error::other("invocation without a request id"));
        };
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| handle_event(&engine, &event)));
        match result {
            Ok(payload) => {
                call(api, "POST", &format!("/{API_VERSION}/runtime/invocation/{id}/response"), &payload)?;
            }
            Err(p) => {
                let msg = p.downcast_ref::<String>().cloned().or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string())).unwrap_or_default();
                call(api, "POST", &format!("/{API_VERSION}/runtime/invocation/{id}/error"), &error_payload("pgrs.Panic", &msg))?;
            }
        }
    }
}
