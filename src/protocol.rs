//! PostgreSQL frontend/backend protocol version 3 (libpq/pqcomm.c,
//! tcop/postgres.c). Supports the simple and extended query protocols.

use std::collections::HashMap;
use std::io::{BufReader, BufWriter, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::Arc;

use crate::ast::Statement;
use crate::engine::{Engine, QueryResult, Session, TxState};
use crate::error::PgError;
use crate::types::{DataType, Value};

const PROTOCOL_V3: i32 = 196608;
const SSL_REQUEST: i32 = 80877103;
const GSSENC_REQUEST: i32 = 80877104;
const CANCEL_REQUEST: i32 = 80877102;

/// TLS settings for SSLRequest (needs the `tls` build feature).
#[derive(Clone)]
pub struct TlsAcceptor {
    #[cfg(feature = "tls")]
    config: Arc<rustls::ServerConfig>,
}

impl std::fmt::Debug for TlsAcceptor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TlsAcceptor")
    }
}

impl TlsAcceptor {
    /// Load a PEM certificate chain and private key.
    #[cfg(feature = "tls")]
    pub fn from_pem_files(cert: &str, key: &str) -> Result<TlsAcceptor, String> {
        let certs = rustls_pemfile::certs(&mut std::io::BufReader::new(std::fs::File::open(cert).map_err(|e| format!("{cert}: {e}"))?))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("{cert}: {e}"))?;
        let key = rustls_pemfile::private_key(&mut std::io::BufReader::new(std::fs::File::open(key).map_err(|e| format!("{key}: {e}"))?))
            .map_err(|e| format!("{key}: {e}"))?
            .ok_or_else(|| format!("{key}: no private key found"))?;
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let config = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| e.to_string())?
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .map_err(|e| e.to_string())?;
        Ok(TlsAcceptor { config: Arc::new(config) })
    }

    #[cfg(not(feature = "tls"))]
    pub fn from_pem_files(_cert: &str, _key: &str) -> Result<TlsAcceptor, String> {
        Err("this build has no TLS support (build with --features tls)".into())
    }
}

/// A client connection: plain TCP, or TLS after an accepted SSLRequest.
enum Conn {
    Plain(TcpStream),
    #[cfg(feature = "tls")]
    Tls(Arc<std::sync::Mutex<rustls::StreamOwned<rustls::ServerConnection, TcpStream>>>),
}

impl Read for Conn {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Conn::Plain(s) => s.read(buf),
            #[cfg(feature = "tls")]
            Conn::Tls(s) => s.lock().unwrap().read(buf),
        }
    }
}

impl Write for Conn {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Conn::Plain(s) => s.write(buf),
            #[cfg(feature = "tls")]
            Conn::Tls(s) => s.lock().unwrap().write(buf),
        }
    }
    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Conn::Plain(s) => s.flush(),
            #[cfg(feature = "tls")]
            Conn::Tls(s) => s.lock().unwrap().flush(),
        }
    }
}

static NEXT_PID: AtomicU32 = AtomicU32::new(10000);

/// Server settings.
#[derive(Debug, Clone)]
pub struct ServeOptions {
    /// Connections beyond this are refused with SQLSTATE 53300 (as
    /// PostgreSQL's max_connections), so a burst of clients cannot exhaust
    /// threads and memory and take the server down for everyone.
    pub max_connections: usize,
    /// Require SCRAM-SHA-256 password authentication with this password
    /// (any user name). None: trust authentication.
    pub password: Option<String>,
    /// Accept SSLRequest and encrypt the connection.
    pub tls: Option<TlsAcceptor>,
}

impl Default for ServeOptions {
    fn default() -> Self {
        ServeOptions { max_connections: 1000, password: None, tls: None }
    }
}

pub fn serve(engine: Arc<Engine>, addr: &str) -> std::io::Result<()> {
    serve_with(engine, addr, ServeOptions::default())
}

/// Counts a connection while it is open.
struct Slot(Arc<AtomicUsize>);

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

pub fn serve_with(engine: Arc<Engine>, addr: &str, opts: ServeOptions) -> std::io::Result<()> {
    let listener = TcpListener::bind(addr)?;
    serve_listener(engine, listener, opts)
}

/// Accept connections on an already bound listener.
pub fn serve_listener(engine: Arc<Engine>, listener: TcpListener, opts: ServeOptions) -> std::io::Result<()> {
    let role = if engine.is_read_only() { "read-only replica" } else { "primary" };
    eprintln!("pgrs: listening on {} as {role} (max_connections {})", listener.local_addr()?, opts.max_connections);
    let open = Arc::new(AtomicUsize::new(0));
    // derive the SCRAM secret once, not per login (see ScramSecret)
    let secret = opts.password.as_deref().map(|p| Arc::new(crate::scram::ScramSecret::new(p)));
    for stream in listener.incoming() {
        let stream = match stream {
            Ok(s) => s,
            Err(e) => {
                eprintln!("pgrs: accept failed: {e}");
                continue;
            }
        };
        let slot = Slot(open.clone());
        let over_limit = open.fetch_add(1, Ordering::SeqCst) >= opts.max_connections;
        let engine = engine.clone();
        let password = secret.clone();
        let tls = opts.tls.clone();
        std::thread::spawn(move || {
            let _slot = slot;
            let peer = stream.peer_addr().map(|a| a.to_string()).unwrap_or_default();
            if over_limit {
                // don't let a refused client hold the thread
                let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));
            }
            let password = password.clone();
            let r = Connection::new(engine, stream).and_then(|mut c| {
                c.over_limit = over_limit;
                c.password = password;
                c.tls = tls;
                c.run()
            });
            if let Err(e) = r {
                if e.kind() != std::io::ErrorKind::UnexpectedEof {
                    eprintln!("pgrs: connection {peer} ended: {e}");
                }
            }
        });
    }
    Ok(())
}

/// Bytes of DataRow messages gathered before they are passed to the writer.
const DATA_ROW_CHUNK: usize = 64 * 1024;

/// Append one DataRow ('D') message for `row` to `out`.
fn encode_data_row(out: &mut Vec<u8>, row: &[Value], types: &[DataType], binary: &[bool]) {
    let start = out.len();
    out.push(b'D');
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(&(row.len() as i16).to_be_bytes());
    for (i, v) in row.iter().enumerate() {
        if v.is_null() {
            out.extend_from_slice(&(-1i32).to_be_bytes());
            continue;
        }
        let ty = types.get(i).copied().unwrap_or(DataType::Text);
        if binary.get(i).copied().unwrap_or(false) {
            let bytes = encode_binary(v, ty);
            out.extend_from_slice(&(bytes.len() as i32).to_be_bytes());
            out.extend_from_slice(&bytes);
            continue;
        }
        let at = out.len();
        out.extend_from_slice(&[0; 4]);
        v.write_text_typed(ty, out);
        let n = (out.len() - at - 4) as i32;
        out[at..at + 4].copy_from_slice(&n.to_be_bytes());
    }
    let len = (out.len() - start - 1) as i32;
    out[start + 1..start + 5].copy_from_slice(&len.to_be_bytes());
}

/// Outgoing message builder.
struct Msg {
    tag: u8,
    body: Vec<u8>,
}

impl Msg {
    fn new(tag: u8) -> Self {
        Msg { tag, body: Vec::new() }
    }
    fn i16(&mut self, v: i16) -> &mut Self {
        self.body.extend_from_slice(&v.to_be_bytes());
        self
    }
    fn i32(&mut self, v: i32) -> &mut Self {
        self.body.extend_from_slice(&v.to_be_bytes());
        self
    }
    fn u8(&mut self, v: u8) -> &mut Self {
        self.body.push(v);
        self
    }
    fn cstr(&mut self, s: &str) -> &mut Self {
        self.body.extend_from_slice(s.as_bytes());
        self.body.push(0);
        self
    }
}

/// Incoming message reader.
struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

fn proto_err(msg: &str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, msg.to_string())
}

impl<'a> Reader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Reader { buf, pos: 0 }
    }
    fn take(&mut self, n: usize) -> std::io::Result<&'a [u8]> {
        if self.pos + n > self.buf.len() {
            return Err(proto_err("message too short"));
        }
        let s = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Ok(s)
    }
    fn u8(&mut self) -> std::io::Result<u8> {
        Ok(self.take(1)?[0])
    }
    fn i16(&mut self) -> std::io::Result<i16> {
        Ok(i16::from_be_bytes(self.take(2)?.try_into().unwrap()))
    }
    fn i32(&mut self) -> std::io::Result<i32> {
        Ok(i32::from_be_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn cstr(&mut self) -> std::io::Result<String> {
        let rest = &self.buf[self.pos..];
        let end = rest.iter().position(|b| *b == 0).ok_or_else(|| proto_err("unterminated string"))?;
        let s = String::from_utf8_lossy(&rest[..end]).into_owned();
        self.pos += end + 1;
        Ok(s)
    }
}

struct Prepared {
    sql: String,
    stmt: std::sync::Arc<Statement>,
    param_types: Vec<u32>,
}

struct Portal {
    sql: String,
    stmt: std::sync::Arc<Statement>,
    params: Vec<Value>,
    result_formats: Vec<i16>,
    /// Results computed early (by Describe) are not re-executed.
    described_cols: Option<Vec<(String, DataType)>>,
}

struct Connection {
    reader: BufReader<Conn>,
    writer: BufWriter<Conn>,
    tls: Option<TlsAcceptor>,
    raw: TcpStream,
    session: Session,
    prepared: HashMap<String, Prepared>,
    portals: HashMap<String, Portal>,
    pid: u32,
    /// Query text that error positions refer to.
    cur_sql: String,
    /// Refuse the connection after the startup packet (too many clients).
    over_limit: bool,
    password: Option<Arc<crate::scram::ScramSecret>>,
}

impl Connection {
    fn new(engine: Arc<Engine>, stream: TcpStream) -> std::io::Result<Self> {
        stream.set_nodelay(true)?;
        let reader = BufReader::new(Conn::Plain(stream.try_clone()?));
        let raw = stream.try_clone()?;
        let writer = BufWriter::with_capacity(DATA_ROW_CHUNK, Conn::Plain(stream));
        Ok(Connection {
            reader,
            writer,
            tls: None,
            raw,
            session: Session::new(engine),
            prepared: HashMap::new(),
            portals: HashMap::new(),
            cur_sql: String::new(),
            pid: NEXT_PID.fetch_add(1, Ordering::Relaxed),
            over_limit: false,
            password: None,
        })
    }

    fn send(&mut self, m: &Msg) -> std::io::Result<()> {
        self.writer.write_all(&[m.tag])?;
        self.writer.write_all(&((m.body.len() + 4) as i32).to_be_bytes())?;
        self.writer.write_all(&m.body)
    }

    fn read_exact_vec(&mut self, n: usize) -> std::io::Result<Vec<u8>> {
        let mut b = vec![0u8; n];
        self.reader.read_exact(&mut b)?;
        Ok(b)
    }

    /// Switch both directions to TLS (the client waits for our 'S' first,
    /// so nothing is buffered yet).
    #[cfg(feature = "tls")]
    fn upgrade_tls(&mut self) -> std::io::Result<()> {
        let acceptor = self.tls.clone().unwrap();
        let conn = rustls::ServerConnection::new(acceptor.config.clone()).map_err(|e| proto_err(&e.to_string()))?;
        let shared = Arc::new(std::sync::Mutex::new(rustls::StreamOwned::new(conn, self.raw.try_clone()?)));
        self.reader = BufReader::new(Conn::Tls(shared.clone()));
        self.writer = BufWriter::with_capacity(DATA_ROW_CHUNK, Conn::Tls(shared));
        Ok(())
    }

    #[cfg(not(feature = "tls"))]
    fn upgrade_tls(&mut self) -> std::io::Result<()> {
        let _ = &self.raw;
        Err(proto_err("TLS is not available in this build"))
    }

    /// Read one password-phase message ('p'); returns its body.
    fn read_password_message(&mut self) -> std::io::Result<Vec<u8>> {
        let mut tag = [0u8; 1];
        self.reader.read_exact(&mut tag)?;
        let mut lenb = [0u8; 4];
        self.reader.read_exact(&mut lenb)?;
        let len = i32::from_be_bytes(lenb);
        if tag[0] != b'p' || !(4..=65536).contains(&len) {
            return Err(proto_err("expected a password message"));
        }
        self.read_exact_vec(len as usize - 4)
    }

    /// SCRAM-SHA-256 exchange; the outer Result is the connection, the inner the login.
    fn scram_auth(&mut self, secret: &crate::scram::ScramSecret, user: &str) -> std::io::Result<Result<(), PgError>> {
        let fail = || {
            let mut e = PgError::new("28P01", format!("password authentication failed for user \"{user}\""));
            e.severity = "FATAL";
            e
        };
        let mut m = Msg::new(b'R');
        m.i32(10).cstr("SCRAM-SHA-256").u8(0);
        self.send(&m)?;
        self.writer.flush()?;
        let body = self.read_password_message()?;
        let mut r = Reader::new(&body);
        let mech = r.cstr()?;
        let n = r.i32()?;
        if mech != "SCRAM-SHA-256" || n < 0 || n as usize > body.len() {
            return Ok(Err(fail()));
        }
        let rest = &body[body.len() - n as usize..];
        let client_first = String::from_utf8_lossy(rest).into_owned();
        let Some((sc, server_first)) = crate::scram::Scram::start(secret, &client_first) else { return Ok(Err(fail())) };
        let mut m = Msg::new(b'R');
        m.i32(11);
        m.body.extend_from_slice(server_first.as_bytes());
        self.send(&m)?;
        self.writer.flush()?;
        let body = self.read_password_message()?;
        let Some(server_final) = sc.finish(&String::from_utf8_lossy(&body)) else { return Ok(Err(fail())) };
        let mut m = Msg::new(b'R');
        m.i32(12);
        m.body.extend_from_slice(server_final.as_bytes());
        self.send(&m)?;
        Ok(Ok(()))
    }

    fn startup(&mut self) -> std::io::Result<bool> {
        loop {
            let mut lenb = [0u8; 4];
            self.reader.read_exact(&mut lenb)?;
            let len = i32::from_be_bytes(lenb);
            if !(8..=10000).contains(&len) {
                return Err(proto_err("invalid startup packet length"));
            }
            let body = self.read_exact_vec(len as usize - 4)?;
            let mut r = Reader::new(&body);
            let code = r.i32()?;
            match code {
                SSL_REQUEST if self.tls.is_some() => {
                    self.writer.write_all(b"S")?;
                    self.writer.flush()?;
                    self.upgrade_tls()?;
                }
                SSL_REQUEST | GSSENC_REQUEST => {
                    self.writer.write_all(b"N")?;
                    self.writer.flush()?;
                }
                CANCEL_REQUEST => return Ok(false),
                PROTOCOL_V3 => {
                    let mut params = HashMap::new();
                    loop {
                        let k = r.cstr()?;
                        if k.is_empty() {
                            break;
                        }
                        let v = r.cstr()?;
                        params.insert(k, v);
                    }
                    if self.over_limit {
                        let mut e = PgError::new("53300", "sorry, too many clients already");
                        e.severity = "FATAL";
                        self.send_error(&e)?;
                        self.writer.flush()?;
                        return Ok(false);
                    }
                    let user = params.get("user").cloned().unwrap_or_else(|| "postgres".into());
                    if let Some(app) = params.get("application_name") {
                        self.session.set_setting("application_name", app);
                    }
                    if let Some(pw) = self.password.clone() {
                        if let Err(e) = self.scram_auth(&pw, &user)? {
                            self.send_error(&e)?;
                            self.writer.flush()?;
                            return Ok(false);
                        }
                    }
                    // AuthenticationOk
                    let mut m = Msg::new(b'R');
                    m.i32(0);
                    self.send(&m)?;
                    let app = self.session.setting("application_name").unwrap_or("").to_string();
                    let read_only = self.session.setting("in_hot_standby").unwrap_or("off").to_string();
                    for (k, v) in [
                        ("in_hot_standby", read_only.as_str()),
                        ("default_transaction_read_only", read_only.as_str()),
                        ("server_version", "16.0"),
                        ("server_encoding", "UTF8"),
                        ("client_encoding", "UTF8"),
                        ("DateStyle", "ISO, MDY"),
                        ("IntervalStyle", "postgres"),
                        ("TimeZone", "UTC"),
                        ("integer_datetimes", "on"),
                        ("standard_conforming_strings", "on"),
                        ("is_superuser", "on"),
                        ("session_authorization", user.as_str()),
                        ("application_name", app.as_str()),
                    ] {
                        let mut m = Msg::new(b'S');
                        m.cstr(k).cstr(v);
                        self.send(&m)?;
                    }
                    let mut m = Msg::new(b'K');
                    m.i32(self.pid as i32).i32(0x5eed);
                    self.send(&m)?;
                    return Ok(true);
                }
                other => {
                    let e = PgError::new("0A000", format!("unsupported frontend protocol {}.{}", other >> 16, other & 0xffff));
                    self.send_error(&e)?;
                    self.writer.flush()?;
                    return Ok(false);
                }
            }
        }
    }

    fn run(&mut self) -> std::io::Result<()> {
        if !self.startup()? {
            return Ok(());
        }
        self.ready()?;
        let mut skip_until_sync = false;
        loop {
            let mut tag = [0u8; 1];
            if self.reader.read(&mut tag)? == 0 {
                return Ok(());
            }
            let mut lenb = [0u8; 4];
            self.reader.read_exact(&mut lenb)?;
            let len = i32::from_be_bytes(lenb);
            if len < 4 {
                return Err(proto_err("invalid message length"));
            }
            let body = self.read_exact_vec(len as usize - 4)?;
            let tag = tag[0];
            if skip_until_sync && tag != b'S' && tag != b'X' {
                continue;
            }
            let result: std::result::Result<(), PgError> = match tag {
                b'Q' => {
                    let sql = Reader::new(&body).cstr()?;
                    self.simple_query(&sql)?;
                    self.ready()?;
                    Ok(())
                }
                b'P' => self.parse_msg(&body)?,
                b'B' => self.bind_msg(&body)?,
                b'D' => self.describe_msg(&body)?,
                b'E' => self.execute_msg(&body)?,
                b'C' => {
                    let mut r = Reader::new(&body);
                    let kind = r.u8()?;
                    let name = r.cstr()?;
                    if kind == b'S' {
                        self.prepared.remove(&name);
                    } else {
                        self.portals.remove(&name);
                    }
                    self.send(&Msg::new(b'3'))?;
                    Ok(())
                }
                b'S' => {
                    skip_until_sync = false;
                    self.portals.remove("");
                    self.ready()?;
                    Ok(())
                }
                b'H' => {
                    self.writer.flush()?;
                    Ok(())
                }
                b'X' => return Ok(()),
                b'd' | b'c' | b'f' => Err(PgError::new("0A000", "COPY is not supported yet")),
                b'F' => Err(PgError::new("0A000", "function call protocol is not supported")),
                other => Err(PgError::new("08P01", format!("invalid frontend message type {}", other))),
            };
            if let Err(e) = result {
                self.send_error(&e)?;
                skip_until_sync = true;
            }
        }
    }

    fn ready(&mut self) -> std::io::Result<()> {
        let status = match self.session.tx_state() {
            TxState::Idle => b'I',
            TxState::InBlock => b'T',
            TxState::Failed => b'E',
        };
        let mut m = Msg::new(b'Z');
        m.u8(status);
        self.send(&m)?;
        self.writer.flush()
    }

    fn send_error(&mut self, e: &PgError) -> std::io::Result<()> {
        // The protocol reports 1-based character positions.
        let pos = e.position.map(|b| {
            let b = b.min(self.cur_sql.len());
            let mut b = b;
            while !self.cur_sql.is_char_boundary(b) {
                b -= 1;
            }
            self.cur_sql[..b].chars().count() + 1
        });
        self.send_notice_or_error_pos(b'E', e.severity, &e.code, &e.message, e.detail.as_deref(), e.hint.as_deref(), pos, e.context.as_deref())
    }

    fn send_notice_or_error(&mut self, tag: u8, severity: &str, code: &str, msg: &str, detail: Option<&str>, hint: Option<&str>) -> std::io::Result<()> {
        self.send_notice_or_error_pos(tag, severity, code, msg, detail, hint, None, None)
    }

    #[allow(clippy::too_many_arguments)]
    fn send_notice_or_error_pos(&mut self, tag: u8, severity: &str, code: &str, msg: &str, detail: Option<&str>, hint: Option<&str>, pos: Option<usize>, context: Option<&str>) -> std::io::Result<()> {
        let mut m = Msg::new(tag);
        m.u8(b'S').cstr(severity);
        m.u8(b'V').cstr(severity);
        m.u8(b'C').cstr(code);
        m.u8(b'M').cstr(msg);
        if let Some(d) = detail {
            m.u8(b'D').cstr(d);
        }
        if let Some(h) = hint {
            m.u8(b'H').cstr(h);
        }
        if let Some(p) = pos {
            m.u8(b'P').cstr(&p.to_string());
        }
        if let Some(c) = context {
            m.u8(b'W').cstr(c);
        }
        m.u8(0);
        self.send(&m)
    }

    fn send_notices(&mut self) -> std::io::Result<()> {
        let notices = std::mem::take(&mut self.session.notices);
        for (sev, msg) in notices {
            let code = if sev == "WARNING" { "25001" } else { "00000" };
            self.send_notice_or_error(b'N', &sev, code, &msg, None, None)?;
        }
        Ok(())
    }

    fn row_description(&mut self, cols: &[(String, DataType)], formats: &[i16]) -> std::io::Result<()> {
        let mut m = Msg::new(b'T');
        m.i16(cols.len() as i16);
        for (i, (name, ty)) in cols.iter().enumerate() {
            let typmod = match ty {
                DataType::Varchar(Some(n)) | DataType::Char(Some(n)) => *n as i32 + 4,
                DataType::Numeric(Some((p, s))) => (((*p as i32) << 16) | *s as i32) + 4,
                _ => -1,
            };
            m.cstr(name).i32(0).i16(0).i32(ty.oid() as i32).i16(ty.typlen()).i32(typmod).i16(format_for(formats, i));
        }
        self.send(&m)
    }

    fn data_rows(&mut self, res: &QueryResult, formats: &[i16]) -> std::io::Result<()> {
        let types: Vec<DataType> = res.columns.as_ref().map(|c| c.iter().map(|x| x.1).collect()).unwrap_or_default();
        // DataRow messages are encoded straight into one buffer (no message
        // or text value is allocated per row), which is handed to the socket
        // writer in large pieces.
        let binary: Vec<bool> = (0..types.len().max(res.rows.first().map_or(0, |r| r.len()))).map(|i| format_for(formats, i) == 1).collect();
        let mut buf: Vec<u8> = Vec::with_capacity(DATA_ROW_CHUNK + 1024);
        for row in &res.rows {
            encode_data_row(&mut buf, row, &types, &binary);
            if buf.len() >= DATA_ROW_CHUNK {
                self.writer.write_all(&buf)?;
                buf.clear();
            }
        }
        self.writer.write_all(&buf)
    }

    fn command_complete(&mut self, tag: &str) -> std::io::Result<()> {
        let mut m = Msg::new(b'C');
        m.cstr(tag);
        self.send(&m)
    }

    fn simple_query(&mut self, sql: &str) -> std::io::Result<()> {
        if sql.trim().trim_matches(';').trim().is_empty() {
            return self.send(&Msg::new(b'I'));
        }
        self.cur_sql = sql.to_string();
        let results = self.session.execute(sql);
        for r in results {
            match r {
                Ok(res) => {
                    self.send_notices()?;
                    if res.tag.is_empty() && res.columns.is_none() {
                        continue;
                    }
                    if let Some(cols) = &res.columns {
                        match cols.first().map(|c| c.0.as_str()) {
                            Some("__copy_out__") => {
                                self.copy_out(&res)?;
                                continue;
                            }
                            Some("__copy_in__") => {
                                if let Err(e) = self.copy_in(cols.len() - 1)? {
                                    self.send_error(&e)?;
                                    break;
                                }
                                continue;
                            }
                            _ => {}
                        }
                        self.row_description(cols, &[])?;
                        self.data_rows(&res, &[])?;
                    }
                    self.command_complete(&res.tag)?;
                }
                Err(e) => {
                    self.send_error(&e)?;
                    break;
                }
            }
        }
        Ok(())
    }

    /// COPY ... TO STDOUT: CopyOutResponse, CopyData per line, CopyDone.
    fn copy_out(&mut self, res: &QueryResult) -> std::io::Result<()> {
        let ncols = res.columns.as_ref().map(|c| c.len() - 1).unwrap_or(0);
        let mut m = Msg::new(b'H');
        m.u8(0).i16(ncols as i16);
        for _ in 0..ncols {
            m.i16(0);
        }
        self.send(&m)?;
        for row in &res.rows {
            let mut d = Msg::new(b'd');
            d.body.extend_from_slice(row[0].to_text().as_bytes());
            self.send(&d)?;
        }
        self.send(&Msg::new(b'c'))?;
        self.command_complete(&res.tag)
    }

    /// COPY ... FROM STDIN: ask for data, collect it, run the insert.
    fn copy_in(&mut self, ncols: usize) -> std::io::Result<Result<(), PgError>> {
        let mut m = Msg::new(b'G');
        m.u8(0).i16(ncols as i16);
        for _ in 0..ncols {
            m.i16(0);
        }
        self.send(&m)?;
        self.writer.flush()?;
        let mut data = Vec::new();
        loop {
            let mut tag = [0u8; 1];
            self.reader.read_exact(&mut tag)?;
            let mut lenb = [0u8; 4];
            self.reader.read_exact(&mut lenb)?;
            let len = i32::from_be_bytes(lenb);
            if len < 4 {
                return Err(proto_err("invalid message length"));
            }
            let body = self.read_exact_vec(len as usize - 4)?;
            match tag[0] {
                b'd' => data.extend_from_slice(&body),
                b'c' => break,
                b'f' => {
                    self.session.abort_copy();
                    let msg = Reader::new(&body).cstr().unwrap_or_default();
                    return Ok(Err(PgError::new("57014", format!("COPY from stdin failed: {msg}"))));
                }
                b'H' | b'S' => {}
                b'X' => {
                    self.session.abort_copy();
                    return Err(proto_err("connection closed during COPY"));
                }
                _ => return Err(proto_err("unexpected message during COPY")),
            }
        }
        match self.session.finish_copy(&data) {
            Ok(res) => {
                self.send_notices()?;
                self.command_complete(&res.tag)?;
                Ok(Ok(()))
            }
            Err(e) => Ok(Err(e)),
        }
    }

    fn parse_msg(&mut self, body: &[u8]) -> std::io::Result<Result<(), PgError>> {
        let mut r = Reader::new(body);
        let name = r.cstr()?;
        let sql = r.cstr()?;
        let n = r.i16()?;
        let mut param_types = Vec::new();
        for _ in 0..n {
            param_types.push(r.i32()? as u32);
        }
        self.cur_sql = sql.clone();
        let stmt = match self.session.prepare(&sql, !name.is_empty()) {
            Ok(s) => s,
            Err(e) => return Ok(Err(e)),
        };
        if !name.is_empty() && self.prepared.contains_key(&name) {
            return Ok(Err(PgError::new("42P05", format!("prepared statement \"{name}\" already exists"))));
        }
        self.prepared.insert(name, Prepared { sql, stmt, param_types });
        self.send(&Msg::new(b'1'))?;
        Ok(Ok(()))
    }

    fn bind_msg(&mut self, body: &[u8]) -> std::io::Result<Result<(), PgError>> {
        let mut r = Reader::new(body);
        let portal = r.cstr()?;
        let stmt_name = r.cstr()?;
        let nfmt = r.i16()?;
        let mut pfmts = Vec::new();
        for _ in 0..nfmt {
            pfmts.push(r.i16()?);
        }
        let nparams = r.i16()? as usize;
        let Some(prep) = self.prepared.get(&stmt_name) else {
            return Ok(Err(PgError::new("26000", format!("prepared statement \"{stmt_name}\" does not exist"))));
        };
        let mut params = Vec::with_capacity(nparams);
        for i in 0..nparams {
            let len = r.i32()?;
            if len < 0 {
                params.push(Value::Null);
                continue;
            }
            let data = r.take(len as usize)?;
            let fmt = format_for(&pfmts, i);
            let oid = prep.param_types.get(i).copied().unwrap_or(0);
            let v = if fmt == 1 {
                match decode_binary(data, oid) {
                    Ok(v) => v,
                    Err(e) => return Ok(Err(e)),
                }
            } else {
                Value::Text(String::from_utf8_lossy(data).into_owned())
            };
            params.push(v);
        }
        let nres = r.i16()?;
        let mut result_formats = Vec::new();
        for _ in 0..nres {
            result_formats.push(r.i16()?);
        }
        let stmt = prep.stmt.clone();
        let sql = prep.sql.clone();
        self.cur_sql = sql.clone();
        self.portals.insert(portal, Portal { sql, stmt, params, result_formats, described_cols: None });
        self.send(&Msg::new(b'2'))?;
        Ok(Ok(()))
    }

    fn describe_msg(&mut self, body: &[u8]) -> std::io::Result<Result<(), PgError>> {
        let mut r = Reader::new(body);
        let kind = r.u8()?;
        let name = r.cstr()?;
        if kind == b'S' {
            let Some(prep) = self.prepared.get(&name) else {
                return Ok(Err(PgError::new("26000", format!("prepared statement \"{name}\" does not exist"))));
            };
            let stmt = prep.stmt.clone();
            self.cur_sql = prep.sql.clone();
            let declared = prep.param_types.clone();
            let (ptypes, cols) = match self.session.describe(&stmt) {
                Ok(d) => d,
                Err(e) => return Ok(Err(e)),
            };
            let nparams = count_params(&stmt).max(declared.len()).max(ptypes.len());
            let mut m = Msg::new(b't');
            m.i16(nparams as i16);
            for i in 0..nparams {
                let oid = match declared.get(i) {
                    Some(o) if *o != 0 => *o,
                    _ => match ptypes.get(i) {
                        Some(t) if *t != DataType::Unknown => t.oid(),
                        _ => DataType::Text.oid(),
                    },
                };
                m.i32(oid as i32);
            }
            self.send(&m)?;
            match cols {
                Some(c) => self.row_description(&c, &[])?,
                None => self.send(&Msg::new(b'n'))?,
            }
        } else {
            let Some(portal) = self.portals.get(&name) else {
                return Ok(Err(PgError::new("34000", format!("portal \"{name}\" does not exist"))));
            };
            let stmt = portal.stmt.clone();
            self.cur_sql = portal.sql.clone();
            let formats = portal.result_formats.clone();
            let nparams = portal.params.len();
            let cols = match self.session.describe_prepared(&portal.sql.clone(), &stmt, nparams) {
                Ok(c) => c,
                Err(e) => return Ok(Err(e)),
            };
            if let Some(p) = self.portals.get_mut(&name) {
                p.described_cols = cols.clone();
            }
            match cols {
                Some(c) => self.row_description(&c, &formats)?,
                None => self.send(&Msg::new(b'n'))?,
            }
        }
        Ok(Ok(()))
    }

    fn execute_msg(&mut self, body: &[u8]) -> std::io::Result<Result<(), PgError>> {
        let mut r = Reader::new(body);
        let name = r.cstr()?;
        let _max_rows = r.i32()?;
        let Some(portal) = self.portals.get(&name) else {
            return Ok(Err(PgError::new("34000", format!("portal \"{name}\" does not exist"))));
        };
        if matches!(*portal.stmt, Statement::Empty) {
            self.send(&Msg::new(b'I'))?;
            return Ok(Ok(()));
        }
        let stmt = portal.stmt.clone();
        self.cur_sql = portal.sql.clone();
        let params = portal.params.clone();
        let formats = portal.result_formats.clone();
        match self.session.run_prepared(&portal.sql.clone(), &stmt, &params) {
            Ok(res) => {
                self.send_notices()?;
                if res.columns.is_some() {
                    self.data_rows(&res, &formats)?;
                }
                self.command_complete(&res.tag)?;
                Ok(Ok(()))
            }
            Err(e) => Ok(Err(e)),
        }
    }
}

fn format_for(formats: &[i16], i: usize) -> i16 {
    match formats.len() {
        0 => 0,
        1 => formats[0],
        _ => formats.get(i).copied().unwrap_or(0),
    }
}

/// Highest $n referenced in a statement (by scanning its debug form).
fn count_params(stmt: &Statement) -> usize {
    let s = format!("{stmt:?}");
    let mut max = 0;
    let mut rest = s.as_str();
    while let Some(p) = rest.find("Param(") {
        rest = &rest[p + 6..];
        let end = rest.find(')').unwrap_or(0);
        if let Ok(n) = rest[..end].parse::<usize>() {
            max = max.max(n);
        }
    }
    max
}

fn decode_binary(data: &[u8], oid: u32) -> Result<Value, PgError> {
    let bad = || PgError::new("22P03", "incorrect binary data format in bind parameter");
    Ok(match oid {
        16 => Value::Bool(*data.first().ok_or_else(bad)? != 0),
        21 => Value::Int(i16::from_be_bytes(data.try_into().map_err(|_| bad())?) as i64),
        23 => Value::Int(i32::from_be_bytes(data.try_into().map_err(|_| bad())?) as i64),
        20 => Value::Int(i64::from_be_bytes(data.try_into().map_err(|_| bad())?)),
        700 => Value::Float(f32::from_be_bytes(data.try_into().map_err(|_| bad())?) as f64),
        701 => Value::Float(f64::from_be_bytes(data.try_into().map_err(|_| bad())?)),
        1700 => Value::Text(decode_numeric(data).ok_or_else(bad)?),
        _ => Value::Text(String::from_utf8(data.to_vec()).map_err(|_| bad())?),
    })
}

fn encode_binary(v: &Value, ty: DataType) -> Vec<u8> {
    match ty {
        DataType::Bool => vec![matches!(v, Value::Bool(true)) as u8],
        DataType::Int2 => (v.as_i64().unwrap_or(0) as i16).to_be_bytes().to_vec(),
        DataType::Int4 => (v.as_i64().unwrap_or(0) as i32).to_be_bytes().to_vec(),
        DataType::Int8 => v.as_i64().unwrap_or(0).to_be_bytes().to_vec(),
        DataType::Float4 => (v.as_f64().unwrap_or(0.0) as f32).to_be_bytes().to_vec(),
        DataType::Float8 => v.as_f64().unwrap_or(0.0).to_be_bytes().to_vec(),
        DataType::Numeric(_) => encode_numeric(&v.to_text()),
        _ => v.to_text().into_bytes(),
    }
}

/// Encode a decimal string in PostgreSQL's binary numeric format
/// (base-10000 digits, weight, sign, display scale).
fn encode_numeric(s: &str) -> Vec<u8> {
    let mut out = Vec::new();
    if s == "NaN" {
        for v in [0i16, 0, 0xC000u16 as i16, 0] {
            out.extend_from_slice(&v.to_be_bytes());
        }
        return out;
    }
    let (neg, s) = match s.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, s),
    };
    let (int_part, frac_part) = s.split_once('.').unwrap_or((s, ""));
    let dscale = frac_part.len();
    // pad integer part to a multiple of 4 on the left, fraction on the right
    let ipad = (4 - int_part.len() % 4) % 4;
    let int_digits = format!("{}{}", "0".repeat(ipad), int_part);
    let fpad = (4 - frac_part.len() % 4) % 4;
    let frac_digits = format!("{}{}", frac_part, "0".repeat(fpad));
    let mut groups: Vec<i16> = Vec::new();
    for c in int_digits.as_bytes().chunks(4).chain(frac_digits.as_bytes().chunks(4)) {
        groups.push(std::str::from_utf8(c).unwrap().parse().unwrap_or(0));
    }
    let mut weight = (int_digits.len() / 4) as i16 - 1;
    // strip leading zero groups
    while groups.len() > 1 && groups[0] == 0 && weight >= 0 {
        groups.remove(0);
        weight -= 1;
    }
    while groups.first() == Some(&0) && !groups.is_empty() {
        groups.remove(0);
        weight -= 1;
    }
    while groups.last() == Some(&0) {
        groups.pop();
    }
    if groups.is_empty() {
        weight = 0;
    }
    out.extend_from_slice(&(groups.len() as i16).to_be_bytes());
    out.extend_from_slice(&weight.to_be_bytes());
    out.extend_from_slice(&(if neg && !groups.is_empty() { 0x4000u16 } else { 0 }).to_be_bytes());
    out.extend_from_slice(&(dscale as i16).to_be_bytes());
    for g in groups {
        out.extend_from_slice(&g.to_be_bytes());
    }
    out
}

fn decode_numeric(data: &[u8]) -> Option<String> {
    if data.len() < 8 {
        return None;
    }
    let rd = |i: usize| i16::from_be_bytes([data[i], data[i + 1]]);
    let ndigits = rd(0) as usize;
    let weight = rd(2) as i32;
    let sign = rd(4) as u16;
    let dscale = rd(6) as usize;
    if sign == 0xC000 {
        return Some("NaN".into());
    }
    if data.len() < 8 + ndigits * 2 {
        return None;
    }
    let digits: Vec<i16> = (0..ndigits).map(|i| rd(8 + i * 2)).collect();
    let mut int_part = String::new();
    let mut frac_part = String::new();
    for (i, d) in digits.iter().enumerate() {
        let pos = weight - i as i32;
        if pos >= 0 {
            int_part.push_str(&if int_part.is_empty() { d.to_string() } else { format!("{d:04}") });
        } else {
            frac_part.push_str(&format!("{d:04}"));
        }
    }
    // zero groups between last digit and the decimal point
    let last_pos = weight - ndigits as i32 + 1;
    if last_pos > 0 && ndigits > 0 {
        for _ in 0..last_pos {
            int_part.push_str("0000");
        }
    }
    if weight < -1 {
        frac_part = format!("{}{}", "0000".repeat((-weight - 1) as usize), frac_part);
    }
    if int_part.is_empty() {
        int_part.push('0');
    }
    while frac_part.len() < dscale {
        frac_part.push('0');
    }
    frac_part.truncate(dscale);
    let mut s = String::new();
    if sign == 0x4000 {
        s.push('-');
    }
    s.push_str(&int_part);
    if dscale > 0 {
        s.push('.');
        s.push_str(&frac_part);
    }
    Some(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numeric_binary_roundtrip() {
        for s in ["0", "1", "12345.678", "-0.0001", "10000", "123456789.5", "0.5"] {
            let enc = encode_numeric(s);
            assert_eq!(decode_numeric(&enc).unwrap(), s, "roundtrip {s}");
        }
    }

    /// The DataRow bytes as they were built before rows were encoded into a
    /// shared buffer (one message and one String per value).
    fn reference_data_row(row: &[Value], types: &[DataType], formats: &[i16]) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(&(row.len() as i16).to_be_bytes());
        for (i, v) in row.iter().enumerate() {
            if v.is_null() {
                body.extend_from_slice(&(-1i32).to_be_bytes());
                continue;
            }
            let ty = types.get(i).copied().unwrap_or(DataType::Text);
            let bytes = if format_for(formats, i) == 1 { encode_binary(v, ty) } else { v.to_text_typed(ty).into_bytes() };
            body.extend_from_slice(&(bytes.len() as i32).to_be_bytes());
            body.extend_from_slice(&bytes);
        }
        let mut out = vec![b'D'];
        out.extend_from_slice(&((body.len() + 4) as i32).to_be_bytes());
        out.extend_from_slice(&body);
        out
    }

    #[test]
    fn data_row_bytes_unchanged() {
        let num = |s: &str| Value::Numeric(crate::numeric::Numeric::parse(s).unwrap());
        let types = [
            DataType::Int4,
            DataType::Int8,
            DataType::Text,
            DataType::Bool,
            DataType::Numeric(None),
            DataType::Float8,
            DataType::Float4,
            DataType::Int2,
        ];
        let rows: Vec<Vec<Value>> = vec![
            vec![Value::Int(0), Value::Int(i64::MIN), Value::Text("ä日本 'x'".into()), Value::Bool(true), num("-12.50"), Value::Float(1.0 / 3.0), Value::Float(0.1), Value::Int(-7)],
            vec![Value::Int(-1), Value::Int(i64::MAX), Value::Text(String::new()), Value::Bool(false), num("0"), Value::Float(f64::NAN), Value::Float(-2.5e30), Value::Int(32767)],
            vec![Value::Null, Value::Int(1_000_000_007), Value::Null, Value::Null, Value::Null, Value::Float(f64::INFINITY), Value::Null, Value::Null],
            vec![Value::Int(9), Value::Int(10), Value::Text("a\0b".into())], // fewer columns than types
            vec![],
        ];
        for formats in [vec![], vec![0], vec![1], vec![0, 1, 0, 1, 0, 1, 0, 1]] {
            let binary: Vec<bool> = (0..types.len()).map(|i| format_for(&formats, i) == 1).collect();
            let mut buf = Vec::new();
            let mut want = Vec::new();
            for r in &rows {
                encode_data_row(&mut buf, r, &types, &binary);
                want.extend(reference_data_row(r, &types, &formats));
            }
            assert_eq!(buf, want, "formats {formats:?}");
        }
        for i in [0i64, 1, -1, 9, 10, -10, 99, 100, 123456789, i64::MIN, i64::MIN + 1, i64::MAX] {
            let mut b = Vec::new();
            crate::types::write_i64(i, &mut b);
            assert_eq!(String::from_utf8(b).unwrap(), i.to_string());
        }
    }
}
