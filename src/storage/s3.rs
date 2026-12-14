//! S3-compatible object storage (AWS S3, Cloudflare R2, MinIO, GCS XML API).
//!
//! Requests are signed with AWS Signature Version 4. Create-only writes use
//! `If-None-Match: *` (conditional PUT), which S3, R2 and MinIO honour.
//!
//! Configuration (environment):
//!  * `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `AWS_SESSION_TOKEN` (optional)
//!  * `AWS_REGION` / `AWS_DEFAULT_REGION` (default `us-east-1`; R2 uses `auto`)
//!  * `PGRS_S3_ENDPOINT` / `AWS_ENDPOINT_URL_S3` / `AWS_ENDPOINT_URL`
//!    (default `https://s3.<region>.amazonaws.com`)
//!  * `PGRS_S3_PATH_STYLE=1` forces path-style URLs (default for custom endpoints)

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::blob::{io_error, BlobStore};
use crate::error::Result;
use crate::sha256::{hex, hmac_sha256, sha256};

pub struct S3Config {
    /// scheme://host[:port]
    pub endpoint: String,
    pub bucket: String,
    /// Key prefix inside the bucket ("" or ending in '/').
    pub prefix: String,
    pub region: String,
    pub access_key: String,
    pub secret_key: String,
    pub session_token: Option<String>,
    /// Address the bucket as a path (`endpoint/bucket/key`) rather than a
    /// host name (`bucket.endpoint/key`).
    pub path_style: bool,
    /// Honour HTTP(S)_PROXY / NO_PROXY from the environment.
    pub use_env_proxy: bool,
}

pub struct S3Store {
    agent: ureq::Agent,
    cfg: S3Config,
    /// "https://host[:port]" requests go to, and the Host header value.
    base: String,
    host: String,
}

const MAX_ATTEMPTS: u32 = 5;

impl S3Store {
    /// `rest` is "bucket[/prefix]" from an `s3://bucket/prefix` location.
    pub fn from_env(rest: &str) -> Result<S3Store> {
        let (bucket, prefix) = match rest.split_once('/') {
            Some((b, p)) => (b, p),
            None => (rest, ""),
        };
        if bucket.is_empty() {
            return Err(io_error("object store location must be s3://BUCKET[/PREFIX]"));
        }
        let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        let region = env("AWS_REGION").or_else(|| env("AWS_DEFAULT_REGION")).unwrap_or_else(|| "us-east-1".into());
        let custom = env("PGRS_S3_ENDPOINT").or_else(|| env("AWS_ENDPOINT_URL_S3")).or_else(|| env("AWS_ENDPOINT_URL"));
        let path_style = env("PGRS_S3_PATH_STYLE").map(|v| v == "1" || v == "true").unwrap_or(custom.is_some() || bucket.contains('.'));
        let endpoint = custom.unwrap_or_else(|| format!("https://s3.{region}.amazonaws.com"));
        let access_key = env("AWS_ACCESS_KEY_ID").ok_or_else(|| io_error("AWS_ACCESS_KEY_ID is not set"))?;
        let secret_key = env("AWS_SECRET_ACCESS_KEY").ok_or_else(|| io_error("AWS_SECRET_ACCESS_KEY is not set"))?;
        S3Store::new(S3Config {
            endpoint,
            bucket: bucket.to_string(),
            prefix: prefix.to_string(),
            region,
            access_key,
            secret_key,
            session_token: env("AWS_SESSION_TOKEN"),
            path_style,
            use_env_proxy: true,
        })
    }

    pub fn new(mut cfg: S3Config) -> Result<S3Store> {
        let endpoint = cfg.endpoint.trim_end_matches('/').to_string();
        let (scheme, authority) = endpoint
            .split_once("://")
            .ok_or_else(|| io_error(format!("invalid object store endpoint \"{endpoint}\"")))?;
        let authority = match (scheme, authority.rsplit_once(':')) {
            ("https", Some((h, "443"))) | ("http", Some((h, "80"))) => h.to_string(),
            _ => authority.to_string(),
        };
        let host = if cfg.path_style { authority } else { format!("{}.{authority}", cfg.bucket) };
        if !cfg.prefix.is_empty() && !cfg.prefix.ends_with('/') {
            cfg.prefix.push('/');
        }
        let mut b = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(60)));
        if !cfg.use_env_proxy {
            b = b.proxy(None);
        }
        let agent = ureq::Agent::new_with_config(b.build());
        Ok(S3Store { agent, base: format!("{scheme}://{host}"), host, cfg })
    }

    fn path_for(&self, key: Option<&str>) -> String {
        let mut p = String::new();
        if self.cfg.path_style {
            p.push('/');
            p.push_str(&uri_encode(&self.cfg.bucket, false));
        }
        match key {
            Some(k) => {
                p.push('/');
                p.push_str(&uri_encode(&format!("{}{k}", self.cfg.prefix), true));
            }
            None if p.is_empty() => p.push('/'),
            None => {}
        }
        p
    }

    /// Send one signed request, retrying transient failures. Returns the
    /// final status and body.
    fn request(&self, method: &str, key: Option<&str>, query: &[(&str, String)], body: &[u8], if_none_match: bool) -> Result<(u16, Vec<u8>)> {
        let path = self.path_for(key);
        let qs = canonical_query(query);
        let url = if qs.is_empty() { format!("{}{path}", self.base) } else { format!("{}{path}?{qs}", self.base) };
        let payload_hash = hex(&sha256(body));
        let mut last_err = String::new();
        for attempt in 0..MAX_ATTEMPTS {
            if attempt > 0 {
                std::thread::sleep(Duration::from_millis(50 << attempt));
            }
            let amz_date = amz_date(SystemTime::now());
            let mut headers = vec![
                ("host".to_string(), self.host.clone()),
                ("x-amz-content-sha256".to_string(), payload_hash.clone()),
                ("x-amz-date".to_string(), amz_date.clone()),
            ];
            if let Some(t) = &self.cfg.session_token {
                headers.push(("x-amz-security-token".to_string(), t.clone()));
            }
            let auth = sign(&SignInput {
                method,
                canonical_uri: &path,
                canonical_query: &qs,
                headers: &headers,
                payload_hash: &payload_hash,
                amz_date: &amz_date,
                region: &self.cfg.region,
                service: "s3",
                access_key: &self.cfg.access_key,
                secret_key: &self.cfg.secret_key,
            });
            let result = match method {
                "PUT" => {
                    let mut rb = self.agent.put(&url).header("authorization", &auth);
                    for (k, v) in headers.iter().filter(|(k, _)| k != "host") {
                        rb = rb.header(k, v);
                    }
                    if if_none_match {
                        rb = rb.header("if-none-match", "*");
                    }
                    rb.send(body)
                }
                _ => {
                    let mut rb = match method {
                        "GET" => self.agent.get(&url),
                        "DELETE" => self.agent.delete(&url),
                        _ => unreachable!("unsupported method {method}"),
                    }
                    .header("authorization", &auth);
                    for (k, v) in headers.iter().filter(|(k, _)| k != "host") {
                        rb = rb.header(k, v);
                    }
                    rb.call()
                }
            };
            match result {
                Ok(mut resp) => {
                    let status = resp.status().as_u16();
                    let data = resp.body_mut().with_config().limit(u64::MAX).read_to_vec();
                    match data {
                        Ok(data) => {
                            // 409: a concurrent conditional write is in flight; retry
                            if matches!(status, 409 | 429 | 500 | 502 | 503 | 504) {
                                last_err = format!("HTTP {status}: {}", snippet(&data));
                                continue;
                            }
                            return Ok((status, data));
                        }
                        Err(e) => last_err = e.to_string(),
                    }
                }
                Err(e) => last_err = e.to_string(),
            }
        }
        Err(io_error(format!("object store {method} {}: {last_err}", self.describe_key(key))))
    }

    fn describe_key(&self, key: Option<&str>) -> String {
        format!("s3://{}/{}{}", self.cfg.bucket, self.cfg.prefix, key.unwrap_or(""))
    }

    fn unexpected(&self, method: &str, key: Option<&str>, status: u16, body: &[u8]) -> crate::error::PgError {
        io_error(format!("object store {method} {}: HTTP {status}: {}", self.describe_key(key), snippet(body)))
    }
}

impl BlobStore for S3Store {
    fn get(&self, key: &str) -> Result<Option<Vec<u8>>> {
        match self.request("GET", Some(key), &[], b"", false)? {
            (200, body) => Ok(Some(body)),
            (404, _) => Ok(None),
            (s, body) => Err(self.unexpected("GET", Some(key), s, &body)),
        }
    }

    fn put(&self, key: &str, data: &[u8]) -> Result<()> {
        match self.request("PUT", Some(key), &[], data, false)? {
            (200 | 201 | 204, _) => Ok(()),
            (s, body) => Err(self.unexpected("PUT", Some(key), s, &body)),
        }
    }

    fn put_new(&self, key: &str, data: &[u8]) -> Result<bool> {
        match self.request("PUT", Some(key), &[], data, true)? {
            (200 | 201 | 204, _) => Ok(true),
            (412, _) => Ok(false),
            (s, body) => Err(self.unexpected("PUT", Some(key), s, &body)),
        }
    }

    fn delete(&self, key: &str) -> Result<()> {
        match self.request("DELETE", Some(key), &[], b"", false)? {
            (200 | 204 | 404, _) => Ok(()),
            (s, body) => Err(self.unexpected("DELETE", Some(key), s, &body)),
        }
    }

    fn list(&self, prefix: &str) -> Result<Vec<String>> {
        self.list_from(prefix, None)
    }

    fn list_after(&self, prefix: &str, start_after: &str) -> Result<Vec<String>> {
        self.list_from(prefix, Some(start_after))
    }

    fn describe(&self) -> String {
        self.describe_key(None)
    }
}

impl S3Store {
    /// ListObjectsV2 of `prefix`, optionally only the keys after
    /// `start_after` (one short page for a replica that is up to date).
    fn list_from(&self, prefix: &str, start_after: Option<&str>) -> Result<Vec<String>> {
        let full = format!("{}{prefix}", self.cfg.prefix);
        let mut out = Vec::new();
        let mut token: Option<String> = None;
        loop {
            let mut q = vec![("list-type", "2".to_string()), ("prefix", full.clone())];
            if let Some(a) = start_after {
                q.push(("start-after", format!("{}{a}", self.cfg.prefix)));
            }
            if let Some(t) = &token {
                q.push(("continuation-token", t.clone()));
            }
            let (status, body) = self.request("GET", None, &q, b"", false)?;
            if status != 200 {
                return Err(self.unexpected("LIST", Some(prefix), status, &body));
            }
            let xml = String::from_utf8_lossy(&body);
            for k in xml_values(&xml, "Key") {
                if let Some(rel) = k.strip_prefix(&self.cfg.prefix) {
                    out.push(rel.to_string());
                }
            }
            let truncated = xml_values(&xml, "IsTruncated").first().map(|v| v == "true").unwrap_or(false);
            token = xml_values(&xml, "NextContinuationToken").into_iter().next();
            if !truncated || token.is_none() {
                break;
            }
        }
        out.sort();
        Ok(out)
    }
}

fn snippet(body: &[u8]) -> String {
    let s = String::from_utf8_lossy(body);
    let s = s.trim();
    if s.len() > 300 { format!("{}...", &s[..s.floor_char_boundary(300)]) } else { s.to_string() }
}

/// Text of every `<tag>...</tag>` element, with XML entities decoded.
fn xml_values(xml: &str, tag: &str) -> Vec<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(i) = rest.find(&open) {
        let after = &rest[i + open.len()..];
        let Some(j) = after.find(&close) else { break };
        out.push(xml_unescape(&after[..j]));
        rest = &after[j + close.len()..];
    }
    out
}

fn xml_unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        let after = &rest[i..];
        let Some(j) = after.find(';') else {
            out.push_str(after);
            return out;
        };
        let ent = &after[1..j];
        let ch = match ent {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            _ if ent.starts_with("#x") => u32::from_str_radix(&ent[2..], 16).ok().and_then(char::from_u32),
            _ if ent.starts_with('#') => ent[1..].parse().ok().and_then(char::from_u32),
            _ => None,
        };
        match ch {
            Some(c) => out.push(c),
            None => out.push_str(&after[..=j]),
        }
        rest = &after[j + 1..];
    }
    out.push_str(rest);
    out
}

// ---------------------------------------------------------------- SigV4

/// RFC 3986 percent-encoding as SigV4 wants it (unreserved characters kept;
/// '/' kept only in object key paths).
pub fn uri_encode(s: &str, keep_slash: bool) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') || (keep_slash && b == b'/') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Sorted, encoded `k=v&...` (also used as the request's query string).
pub fn canonical_query(params: &[(&str, String)]) -> String {
    let mut v: Vec<(String, String)> = params.iter().map(|(k, val)| (uri_encode(k, false), uri_encode(val, false))).collect();
    v.sort();
    v.iter().map(|(k, val)| format!("{k}={val}")).collect::<Vec<_>>().join("&")
}

pub struct SignInput<'a> {
    pub method: &'a str,
    pub canonical_uri: &'a str,
    pub canonical_query: &'a str,
    /// Lower-case header names and values; all of them are signed.
    pub headers: &'a [(String, String)],
    pub payload_hash: &'a str,
    /// YYYYMMDD'T'HHMMSS'Z'
    pub amz_date: &'a str,
    pub region: &'a str,
    pub service: &'a str,
    pub access_key: &'a str,
    pub secret_key: &'a str,
}

/// The `Authorization` header value for a request.
pub fn sign(i: &SignInput) -> String {
    let mut headers: Vec<(String, String)> = i
        .headers
        .iter()
        .map(|(k, v)| (k.to_ascii_lowercase(), v.split_whitespace().collect::<Vec<_>>().join(" ")))
        .collect();
    headers.sort();
    let canonical_headers: String = headers.iter().map(|(k, v)| format!("{k}:{v}\n")).collect();
    let signed_headers = headers.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>().join(";");
    let canonical_request = format!(
        "{}\n{}\n{}\n{canonical_headers}\n{signed_headers}\n{}",
        i.method, i.canonical_uri, i.canonical_query, i.payload_hash
    );
    let date = &i.amz_date[..8];
    let scope = format!("{date}/{}/{}/aws4_request", i.region, i.service);
    let string_to_sign = format!("AWS4-HMAC-SHA256\n{}\n{scope}\n{}", i.amz_date, hex(&sha256(canonical_request.as_bytes())));
    let k_date = hmac_sha256(format!("AWS4{}", i.secret_key).as_bytes(), date.as_bytes());
    let k_region = hmac_sha256(&k_date, i.region.as_bytes());
    let k_service = hmac_sha256(&k_region, i.service.as_bytes());
    let k_signing = hmac_sha256(&k_service, b"aws4_request");
    let signature = hex(&hmac_sha256(&k_signing, string_to_sign.as_bytes()));
    format!(
        "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed_headers}, Signature={signature}",
        i.access_key
    )
}

/// UTC time as YYYYMMDD'T'HHMMSS'Z'.
pub fn amz_date(t: SystemTime) -> String {
    let secs = t.duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let (days, rem) = (secs / 86400, secs % 86400);
    // civil-from-days (H. Hinnant)
    let z = days as i64 + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    format!("{y:04}{m:02}{d:02}T{:02}{:02}{:02}Z", rem / 3600, rem % 3600 / 60, rem % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    const AK: &str = "AKIAIOSFODNN7EXAMPLE";
    const SK: &str = "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY";
    const EMPTY: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

    fn h(k: &str, v: &str) -> (String, String) {
        (k.to_string(), v.to_string())
    }

    /// "Example: GET Object" from the S3 SigV4 documentation.
    #[test]
    fn sigv4_get_object_example() {
        let headers = [
            h("host", "examplebucket.s3.amazonaws.com"),
            h("range", "bytes=0-9"),
            h("x-amz-content-sha256", EMPTY),
            h("x-amz-date", "20130524T000000Z"),
        ];
        let auth = sign(&SignInput {
            method: "GET",
            canonical_uri: "/test.txt",
            canonical_query: "",
            headers: &headers,
            payload_hash: EMPTY,
            amz_date: "20130524T000000Z",
            region: "us-east-1",
            service: "s3",
            access_key: AK,
            secret_key: SK,
        });
        assert_eq!(
            auth,
            "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request, \
             SignedHeaders=host;range;x-amz-content-sha256;x-amz-date, \
             Signature=f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"
        );
    }

    /// "Example: GET Bucket (List Objects)" from the same documentation.
    #[test]
    fn sigv4_list_objects_example() {
        let headers = [
            h("host", "examplebucket.s3.amazonaws.com"),
            h("x-amz-content-sha256", EMPTY),
            h("x-amz-date", "20130524T000000Z"),
        ];
        let qs = canonical_query(&[("prefix", "J".into()), ("max-keys", "2".into())]);
        assert_eq!(qs, "max-keys=2&prefix=J");
        let auth = sign(&SignInput {
            method: "GET",
            canonical_uri: "/",
            canonical_query: &qs,
            headers: &headers,
            payload_hash: EMPTY,
            amz_date: "20130524T000000Z",
            region: "us-east-1",
            service: "s3",
            access_key: AK,
            secret_key: SK,
        });
        assert!(auth.ends_with("Signature=34b48302e7b5fa45bde8084f4b7868a86f0a534bc59db6670ed5711ef69dc6f7"), "{auth}");
    }

    #[test]
    fn dates_and_encoding() {
        assert_eq!(amz_date(UNIX_EPOCH + Duration::from_secs(1369353600)), "20130524T000000Z");
        assert_eq!(amz_date(UNIX_EPOCH + Duration::from_secs(951782400 + 86399)), "20000229T235959Z");
        assert_eq!(uri_encode("a b/c~d*", true), "a%20b/c~d%2A");
        assert_eq!(uri_encode("x/y", false), "x%2Fy");
        assert_eq!(
            xml_values("<a><Key>w&amp;1</Key><Key>b</Key></a>", "Key"),
            vec!["w&1".to_string(), "b".to_string()]
        );
    }
}
