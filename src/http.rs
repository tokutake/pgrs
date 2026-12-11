//! HTTP front end: SQL over HTTP plus health endpoints.
//!
//! Platforms that only route HTTP (Cloud Run, AWS Lambda function URLs,
//! API gateways, Kubernetes ingresses) can reach the database through this
//! interface; load balancers use the health endpoints to find the primary
//! and the replicas.
//!
//! * `POST /sql` — body is SQL text, or JSON
//!   `{"query": "...", "params": [...], "transaction": false}`.
//!   `params` needs a single statement (`$1`, `$2`, ...); values are passed
//!   like untyped text parameters of the extended protocol. With
//!   `"transaction": true` the statements run in one transaction.
//!   Answer: `{"results": [{"command", "rowCount", "fields", "rows"}]}` and,
//!   if a statement failed, `"error": {"code", "message", ...}` (status 400;
//!   409 on a read-only server, 503 when busy).
//! * `GET /healthz` — 200 while the process serves requests.
//! * `GET /primary` — 200 on the server that accepts writes, else 503.
//! * `GET /replica` — 200 on a read-only server, else 503.
//! * `GET /status` — role, last WAL position and storage location.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use crate::engine::{Engine, QueryResult, Session};
use crate::error::PgError;
use crate::json::{obj, parse, Json};
use crate::types::{DataType, Value};

const MAX_BODY: usize = 64 * 1024 * 1024;

pub struct Response {
    pub status: u16,
    pub content_type: &'static str,
    pub body: String,
}

impl Response {
    fn json(status: u16, v: Json) -> Response {
        Response { status, content_type: "application/json", body: v.to_json() }
    }
}

fn error_json(e: &PgError) -> Json {
    let mut f = vec![("code", Json::Str(e.code.clone())), ("message", Json::Str(e.message.clone()))];
    if let Some(d) = &e.detail {
        f.push(("detail", Json::Str(d.clone())));
    }
    if let Some(h) = &e.hint {
        f.push(("hint", Json::Str(h.clone())));
    }
    if let Some(p) = e.position {
        f.push(("position", Json::Num((p + 1).to_string())));
    }
    obj(f)
}

fn status_for(e: &PgError) -> u16 {
    match e.code.as_str() {
        "25006" => 409, // read-only server: send writes to the primary
        "53300" => 503,
        _ => 400,
    }
}

fn value_json(v: &Value, ty: DataType) -> Json {
    if v.is_null() {
        return Json::Null;
    }
    let text = v.to_text_typed(ty);
    match ty {
        DataType::Bool => Json::Bool(text == "t"),
        DataType::Int2 | DataType::Int4 | DataType::Int8 => Json::Num(text),
        _ => Json::Str(text),
    }
}

fn result_json(r: &QueryResult) -> Json {
    let row_count = match &r.columns {
        Some(_) => r.rows.len().to_string(),
        None => r.tag.rsplit(' ').next().filter(|n| n.parse::<u64>().is_ok()).unwrap_or("0").to_string(),
    };
    let mut f = vec![("command", Json::Str(r.tag.clone())), ("rowCount", Json::Num(row_count))];
    if let Some(cols) = &r.columns {
        f.push((
            "fields",
            Json::Arr(cols.iter().map(|(n, t)| obj(vec![("name", Json::Str(n.clone())), ("type", Json::Str(t.name()))])).collect()),
        ));
        f.push((
            "rows",
            Json::Arr(r.rows.iter().map(|row| Json::Arr(row.iter().zip(cols).map(|(v, (_, t))| value_json(v, *t)).collect())).collect()),
        ));
    }
    obj(f)
}

fn param_value(j: &Json) -> Result<Value, String> {
    Ok(match j {
        Json::Null => Value::Null,
        Json::Bool(b) => Value::Text(if *b { "true" } else { "false" }.into()),
        Json::Num(n) => Value::Text(n.clone()),
        Json::Str(s) => Value::Text(s.clone()),
        _ => return Err("parameters must be strings, numbers, booleans or null".into()),
    })
}

fn bad_request(msg: impl Into<String>) -> Response {
    Response::json(400, obj(vec![("error", error_json(&PgError::new("08P01", msg)))]))
}

/// Run a `POST /sql` request.
pub fn run_sql(engine: &Arc<Engine>, content_type: Option<&str>, body: &[u8]) -> Response {
    let Ok(text) = std::str::from_utf8(body) else { return bad_request("request body is not valid UTF-8") };
    let is_json = content_type.is_some_and(|c| c.to_ascii_lowercase().starts_with("application/json")) || text.trim_start().starts_with('{');
    let (query, params, transaction) = if is_json {
        let req = match parse(text) {
            Ok(j) => j,
            Err(e) => return bad_request(format!("invalid JSON: {e}")),
        };
        let Some(q) = req.get("query").or_else(|| req.get("sql")).and_then(|q| q.as_str()) else {
            return bad_request("\"query\" (a string) is required");
        };
        let params = match req.get("params") {
            None | Some(Json::Null) => None,
            Some(Json::Arr(items)) => match items.iter().map(param_value).collect::<Result<Vec<_>, _>>() {
                Ok(p) => Some(p),
                Err(e) => return bad_request(e),
            },
            Some(_) => return bad_request("\"params\" must be an array"),
        };
        (q.to_string(), params, req.get("transaction").and_then(|t| t.as_bool()).unwrap_or(false))
    } else {
        (text.to_string(), None, false)
    };

    let mut session = Session::new(engine.clone());
    let mut results = Vec::new();
    let mut error: Option<PgError> = None;
    if transaction {
        if let Some(Err(e)) = session.execute("BEGIN").pop() {
            error = Some(e);
        }
    }
    if error.is_none() {
        match params {
            Some(params) => match Session::parse(&query).and_then(|stmt| session.run_statement(&stmt, &params)) {
                Ok(r) => results.push(r),
                Err(e) => error = Some(e),
            },
            None => {
                for r in session.execute(&query) {
                    match r {
                        Ok(r) => results.push(r),
                        Err(e) => {
                            error = Some(e);
                            break;
                        }
                    }
                }
            }
        }
    }
    if transaction {
        let end = if error.is_none() { "COMMIT" } else { "ROLLBACK" };
        if let Some(Err(e)) = session.execute(end).pop() {
            error.get_or_insert(e);
        }
    }
    if error.is_some() {
        // Like a PostgreSQL simple query, the statements of one request
        // form one implicit transaction: an error rolls back the ones
        // before it, so their results are not reported.
        results.clear();
    }
    let mut f = vec![("results", Json::Arr(results.iter().map(result_json).collect()))];
    let status = match &error {
        Some(e) => {
            f.push(("error", error_json(e)));
            status_for(e)
        }
        None => 200,
    };
    Response::json(status, obj(f))
}

fn role(engine: &Engine) -> &'static str {
    if engine.is_read_only() { "replica" } else { "primary" }
}

/// Answer one request.
pub fn route(engine: &Arc<Engine>, method: &str, path: &str, content_type: Option<&str>, body: &[u8]) -> Response {
    let path = path.split('?').next().unwrap_or("");
    let ok = |b: bool| if b { 200 } else { 503 };
    match (method, path) {
        ("POST", "/sql") => run_sql(engine, content_type, body),
        ("GET" | "HEAD", "/healthz") => Response::json(200, obj(vec![("status", Json::Str("ok".into()))])),
        ("GET" | "HEAD", "/primary") => Response::json(ok(!engine.is_read_only()), obj(vec![("role", Json::Str(role(engine).into()))])),
        ("GET" | "HEAD", "/replica") => Response::json(ok(engine.is_read_only()), obj(vec![("role", Json::Str(role(engine).into()))])),
        ("GET" | "HEAD", "/status") => {
            let (lsn, location) = {
                let st = engine.read();
                (st.last_lsn(), st.location())
            };
            Response::json(
                200,
                obj(vec![("role", Json::Str(role(engine).into())), ("lsn", Json::Num(lsn.to_string())), ("storage", Json::Str(location))]),
            )
        }
        (_, "/sql" | "/healthz" | "/primary" | "/replica" | "/status") => Response::json(405, obj(vec![("error", Json::Str("method not allowed".into()))])),
        _ => Response::json(404, obj(vec![("error", Json::Str("not found".into()))])),
    }
}

// ---------------------------------------------------------------- server

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        411 => "Length Required",
        413 => "Payload Too Large",
        503 => "Service Unavailable",
        _ => "Status",
    }
}

fn write_response(w: &mut impl Write, r: &Response, head_only: bool, close: bool) -> std::io::Result<()> {
    write!(
        w,
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\n{}\r\n",
        r.status,
        reason(r.status),
        r.content_type,
        r.body.len(),
        if close { "Connection: close\r\n" } else { "" }
    )?;
    if !head_only {
        w.write_all(r.body.as_bytes())?;
    }
    w.flush()
}

/// Serve HTTP on a bound listener (one thread per connection, at most
/// `max_connections` at a time; more get 503).
pub fn serve_listener(engine: Arc<Engine>, listener: TcpListener, max_connections: usize) -> std::io::Result<()> {
    eprintln!("pgrs: HTTP on {}", listener.local_addr()?);
    let open = Arc::new(AtomicUsize::new(0));
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        let over = open.fetch_add(1, Ordering::SeqCst) >= max_connections;
        let (engine, open) = (engine.clone(), open.clone());
        std::thread::spawn(move || {
            let _ = handle_connection(&engine, stream, over);
            open.fetch_sub(1, Ordering::SeqCst);
        });
    }
    Ok(())
}

fn handle_connection(engine: &Arc<Engine>, stream: TcpStream, over_limit: bool) -> std::io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(if over_limit { 5 } else { 120 })))?;
    let _ = stream.set_nodelay(true);
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut writer = std::io::BufWriter::new(stream);
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            return Ok(());
        }
        let mut parts = line.split_whitespace();
        let (Some(method), Some(target), version) = (parts.next(), parts.next(), parts.next().unwrap_or("HTTP/1.0")) else {
            return Ok(());
        };
        let (method, target) = (method.to_string(), target.to_string());
        let mut headers: HashMap<String, String> = HashMap::new();
        loop {
            let mut h = String::new();
            if reader.read_line(&mut h)? == 0 {
                return Ok(());
            }
            let h = h.trim_end();
            if h.is_empty() {
                break;
            }
            if let Some((k, v)) = h.split_once(':') {
                headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
            }
        }
        let close = headers.get("connection").is_some_and(|c| c.eq_ignore_ascii_case("close"))
            || (version == "HTTP/1.0" && !headers.get("connection").is_some_and(|c| c.eq_ignore_ascii_case("keep-alive")));
        if headers.get("transfer-encoding").is_some() {
            let r = Response::json(411, obj(vec![("error", Json::Str("send the body with Content-Length".into()))]));
            return write_response(&mut writer, &r, false, true);
        }
        let len: usize = match headers.get("content-length").map(|v| v.parse()) {
            None => 0,
            Some(Ok(n)) => n,
            Some(Err(_)) => return write_response(&mut writer, &bad_request("invalid Content-Length"), false, true),
        };
        if len > MAX_BODY {
            let r = Response::json(413, obj(vec![("error", Json::Str("request body too large".into()))]));
            return write_response(&mut writer, &r, false, true);
        }
        let mut body = vec![0u8; len];
        reader.read_exact(&mut body)?;
        let resp = if over_limit {
            Response::json(503, obj(vec![("error", error_json(&PgError::new("53300", "sorry, too many clients already")))]))
        } else {
            route(engine, &method, &target, headers.get("content-type").map(|s| s.as_str()), &body)
        };
        write_response(&mut writer, &resp, method == "HEAD", close || over_limit)?;
        if close || over_limit {
            return Ok(());
        }
    }
}
