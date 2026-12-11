//! `json` / `jsonb` values: parser, serializer and the common operators
//! (utils/adt/json.c, jsonb.c, jsonfuncs.c in PostgreSQL).

use crate::error::{PgError, Result};
use crate::numeric::Numeric;

#[derive(Debug, Clone, PartialEq)]
pub enum Json {
    Null,
    Bool(bool),
    /// Number kept in its decimal text form.
    Num(Numeric),
    Str(String),
    Arr(Vec<Json>),
    /// Members in insertion order (jsonb sorts them when normalizing).
    Obj(Vec<(String, Json)>),
}

fn syntax(s: &str, detail: String) -> PgError {
    PgError::new("22P02", "invalid input syntax for type json").with_detail(detail).with_context(format!("JSON data, line 1: {}", s.chars().take(40).collect::<String>()))
}

pub fn parse(text: &str) -> Result<Json> {
    let b = text.as_bytes();
    let mut p = P { b, i: 0, text };
    p.ws();
    if p.i >= b.len() {
        return Err(syntax(text, "The input string ended unexpectedly.".into()));
    }
    let v = p.value(0)?;
    p.ws();
    if p.i < b.len() {
        return Err(syntax(text, format!("Expected end of input, but found \"{}\".", &text[p.i..].chars().next().unwrap())));
    }
    Ok(v)
}

struct P<'a> {
    b: &'a [u8],
    i: usize,
    text: &'a str,
}

impl P<'_> {
    fn ws(&mut self) {
        while self.i < self.b.len() && matches!(self.b[self.i], b' ' | b'\t' | b'\n' | b'\r') {
            self.i += 1;
        }
    }
    fn err(&self, d: &str) -> PgError {
        syntax(self.text, d.to_string())
    }
    fn value(&mut self, depth: usize) -> Result<Json> {
        if depth > 1000 {
            return Err(PgError::new("54001", "stack depth limit exceeded"));
        }
        self.ws();
        let Some(&c) = self.b.get(self.i) else {
            return Err(self.err("The input string ended unexpectedly."));
        };
        match c {
            b'{' => {
                self.i += 1;
                let mut out: Vec<(String, Json)> = Vec::new();
                self.ws();
                if self.b.get(self.i) == Some(&b'}') {
                    self.i += 1;
                    return Ok(Json::Obj(out));
                }
                loop {
                    self.ws();
                    if self.b.get(self.i) != Some(&b'"') {
                        return Err(self.err(&format!("Expected string, but found \"{}\".", self.cur())));
                    }
                    let k = self.string()?;
                    self.ws();
                    if self.b.get(self.i) != Some(&b':') {
                        return Err(self.err(&format!("Expected \":\", but found \"{}\".", self.cur())));
                    }
                    self.i += 1;
                    let v = self.value(depth + 1)?;
                    out.push((k, v));
                    self.ws();
                    match self.b.get(self.i) {
                        Some(b',') => self.i += 1,
                        Some(b'}') => {
                            self.i += 1;
                            return Ok(Json::Obj(out));
                        }
                        _ => return Err(self.err(&format!("Expected \",\" or \"}}\", but found \"{}\".", self.cur()))),
                    }
                }
            }
            b'[' => {
                self.i += 1;
                let mut out = Vec::new();
                self.ws();
                if self.b.get(self.i) == Some(&b']') {
                    self.i += 1;
                    return Ok(Json::Arr(out));
                }
                loop {
                    out.push(self.value(depth + 1)?);
                    self.ws();
                    match self.b.get(self.i) {
                        Some(b',') => self.i += 1,
                        Some(b']') => {
                            self.i += 1;
                            return Ok(Json::Arr(out));
                        }
                        _ => return Err(self.err(&format!("Expected \",\" or \"]\", but found \"{}\".", self.cur()))),
                    }
                }
            }
            b'"' => Ok(Json::Str(self.string()?)),
            b't' if self.text[self.i..].starts_with("true") => {
                self.i += 4;
                Ok(Json::Bool(true))
            }
            b'f' if self.text[self.i..].starts_with("false") => {
                self.i += 5;
                Ok(Json::Bool(false))
            }
            b'n' if self.text[self.i..].starts_with("null") => {
                self.i += 4;
                Ok(Json::Null)
            }
            b'-' | b'0'..=b'9' => {
                let start = self.i;
                if self.b[self.i] == b'-' {
                    self.i += 1;
                }
                let ds = self.i;
                while self.i < self.b.len() && self.b[self.i].is_ascii_digit() {
                    self.i += 1;
                }
                if self.i == ds || (self.b[ds] == b'0' && self.i - ds > 1) {
                    self.i = start;
                    return Err(self.err(&format!("Token \"{}\" is invalid.", self.token())));
                }
                if self.b.get(self.i) == Some(&b'.') {
                    self.i += 1;
                    let fs = self.i;
                    while self.i < self.b.len() && self.b[self.i].is_ascii_digit() {
                        self.i += 1;
                    }
                    if self.i == fs {
                        self.i = start;
                        return Err(self.err(&format!("Token \"{}\" is invalid.", self.token())));
                    }
                }
                if matches!(self.b.get(self.i), Some(b'e' | b'E')) {
                    self.i += 1;
                    if matches!(self.b.get(self.i), Some(b'+' | b'-')) {
                        self.i += 1;
                    }
                    let es = self.i;
                    while self.i < self.b.len() && self.b[self.i].is_ascii_digit() {
                        self.i += 1;
                    }
                    if self.i == es {
                        self.i = start;
                        return Err(self.err(&format!("Token \"{}\" is invalid.", self.token())));
                    }
                }
                let n = Numeric::parse(&self.text[start..self.i]).map_err(|_| self.err("Token is invalid."))?;
                Ok(Json::Num(n))
            }
            _ => Err(self.err(&format!("Token \"{}\" is invalid.", self.token()))),
        }
    }
    fn cur(&self) -> String {
        self.text[self.i.min(self.text.len())..].chars().next().map(|c| c.to_string()).unwrap_or_default()
    }
    fn token(&self) -> String {
        let rest = &self.text[self.i..];
        let end = rest.find(|c: char| c.is_whitespace() || ",]}:".contains(c)).unwrap_or(rest.len());
        rest[..end.max(1).min(rest.len())].to_string()
    }
    fn string(&mut self) -> Result<String> {
        self.i += 1;
        let mut out = String::new();
        loop {
            let Some(&c) = self.b.get(self.i) else {
                return Err(self.err("The input string ended unexpectedly."));
            };
            match c {
                b'"' => {
                    self.i += 1;
                    return Ok(out);
                }
                b'\\' => {
                    self.i += 1;
                    let Some(&e) = self.b.get(self.i) else {
                        return Err(self.err("The input string ended unexpectedly."));
                    };
                    self.i += 1;
                    match e {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{8}'),
                        b'f' => out.push('\u{c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let hex = |p: &mut P| -> Result<u32> {
                                let h = p.text.get(p.i..p.i + 4).ok_or_else(|| p.err("\"\\u\" must be followed by four hexadecimal digits."))?;
                                let v = u32::from_str_radix(h, 16).map_err(|_| p.err("\"\\u\" must be followed by four hexadecimal digits."))?;
                                p.i += 4;
                                Ok(v)
                            };
                            let mut cp = hex(self)?;
                            if (0xD800..0xDC00).contains(&cp) && self.text[self.i..].starts_with("\\u") {
                                self.i += 2;
                                let lo = hex(self)?;
                                cp = 0x10000 + ((cp - 0xD800) << 10) + (lo.wrapping_sub(0xDC00) & 0x3ff);
                            }
                            out.push(char::from_u32(cp).ok_or_else(|| self.err("Unicode escape value could not be translated."))?);
                        }
                        _ => return Err(self.err(&format!("Escape sequence \"\\{}\" is invalid.", e as char))),
                    }
                }
                c if c < 0x20 => return Err(self.err("Character with value 0x0a must be escaped.")),
                _ => {
                    let ch = self.text[self.i..].chars().next().unwrap();
                    out.push(ch);
                    self.i += ch.len_utf8();
                }
            }
        }
    }
}

pub fn escape(s: &str, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

impl Json {
    /// jsonb output form: `{"a": 1, "b": [1, 2]}`.
    pub fn to_jsonb_text(&self) -> String {
        let mut s = String::new();
        self.write(&mut s, ": ", ", ");
        s
    }

    /// Compact form, as `to_json` / `json_build_*` style output uses.
    pub fn to_compact(&self) -> String {
        let mut s = String::new();
        self.write(&mut s, ":", ",");
        s
    }

    fn write(&self, out: &mut String, colon: &str, comma: &str) {
        match self {
            Json::Null => out.push_str("null"),
            Json::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Json::Num(n) => out.push_str(&n.to_string()),
            Json::Str(s) => escape(s, out),
            Json::Arr(a) => {
                out.push('[');
                for (i, v) in a.iter().enumerate() {
                    if i > 0 {
                        out.push_str(comma);
                    }
                    v.write(out, colon, comma);
                }
                out.push(']');
            }
            Json::Obj(o) => {
                out.push('{');
                for (i, (k, v)) in o.iter().enumerate() {
                    if i > 0 {
                        out.push_str(comma);
                    }
                    escape(k, out);
                    out.push_str(colon);
                    v.write(out, colon, comma);
                }
                out.push('}');
            }
        }
    }

    /// jsonb normal form: object keys sorted (shorter first), duplicates
    /// resolved to the last value.
    pub fn normalize(self) -> Json {
        match self {
            Json::Arr(a) => Json::Arr(a.into_iter().map(Json::normalize).collect()),
            Json::Obj(o) => {
                let mut v: Vec<(String, Json)> = Vec::new();
                for (k, x) in o {
                    let x = x.normalize();
                    if let Some(e) = v.iter_mut().find(|e| e.0 == k) {
                        e.1 = x;
                    } else {
                        v.push((k, x));
                    }
                }
                v.sort_by(|a, b| a.0.len().cmp(&b.0.len()).then_with(|| a.0.cmp(&b.0)));
                Json::Obj(v)
            }
            x => x,
        }
    }

    pub fn type_name(&self) -> &'static str {
        match self {
            Json::Null => "null",
            Json::Bool(_) => "boolean",
            Json::Num(_) => "number",
            Json::Str(_) => "string",
            Json::Arr(_) => "array",
            Json::Obj(_) => "object",
        }
    }

    /// The text of a scalar for `->>` (strings unquoted); containers as text.
    pub fn as_text(&self) -> Option<String> {
        match self {
            Json::Null => None,
            Json::Str(s) => Some(s.clone()),
            other => Some(other.to_jsonb_text()),
        }
    }

    pub fn get_key(&self, k: &str) -> Option<&Json> {
        match self {
            Json::Obj(o) => o.iter().rev().find(|e| e.0 == k).map(|e| &e.1),
            _ => None,
        }
    }

    pub fn get_index(&self, i: i64) -> Option<&Json> {
        match self {
            Json::Arr(a) => {
                let n = a.len() as i64;
                let i = if i < 0 { n + i } else { i };
                if i < 0 || i >= n {
                    None
                } else {
                    a.get(i as usize)
                }
            }
            _ => None,
        }
    }

    pub fn path(&self, path: &[String]) -> Option<&Json> {
        let mut cur = self;
        for p in path {
            cur = match cur {
                Json::Obj(_) => cur.get_key(p)?,
                Json::Arr(_) => cur.get_index(p.parse().ok()?)?,
                _ => return None,
            };
        }
        Some(cur)
    }

    /// jsonb `@>`: does self contain `other`?
    pub fn contains(&self, other: &Json) -> bool {
        match (self, other) {
            (Json::Obj(a), Json::Obj(b)) => b.iter().all(|(k, v)| a.iter().any(|(k2, v2)| k == k2 && v2.contains(v))),
            (Json::Arr(a), Json::Arr(b)) => b.iter().all(|x| a.iter().any(|y| y.contains(x))),
            (Json::Arr(a), x) if !matches!(x, Json::Arr(_) | Json::Obj(_)) => a.iter().any(|y| y == x),
            (a, b) => a == b,
        }
    }

    /// jsonb `?`: top-level key or string element.
    pub fn has_key(&self, k: &str) -> bool {
        match self {
            Json::Obj(o) => o.iter().any(|e| e.0 == k),
            Json::Arr(a) => a.iter().any(|x| matches!(x, Json::Str(s) if s == k)),
            Json::Str(s) => s == k,
            _ => false,
        }
    }

    /// jsonb `||`.
    pub fn concat(&self, o: &Json) -> Json {
        match (self, o) {
            (Json::Obj(a), Json::Obj(b)) => {
                let mut v = a.clone();
                for (k, x) in b {
                    if let Some(e) = v.iter_mut().find(|e| &e.0 == k) {
                        e.1 = x.clone();
                    } else {
                        v.push((k.clone(), x.clone()));
                    }
                }
                Json::Obj(v).normalize()
            }
            (Json::Arr(a), Json::Arr(b)) => Json::Arr(a.iter().chain(b.iter()).cloned().collect()),
            (Json::Arr(a), x) => {
                let mut v = a.clone();
                v.push(x.clone());
                Json::Arr(v)
            }
            (x, Json::Arr(b)) => {
                let mut v = vec![x.clone()];
                v.extend(b.iter().cloned());
                Json::Arr(v)
            }
            (a, b) => Json::Arr(vec![a.clone(), b.clone()]),
        }
    }

    pub fn delete_key(&self, k: &str) -> Json {
        match self {
            Json::Obj(o) => Json::Obj(o.iter().filter(|e| e.0 != k).cloned().collect()),
            Json::Arr(a) => Json::Arr(a.iter().filter(|x| !matches!(x, Json::Str(s) if s == k)).cloned().collect()),
            x => x.clone(),
        }
    }

    pub fn delete_index(&self, i: i64) -> Json {
        match self {
            Json::Arr(a) => {
                let n = a.len() as i64;
                let i = if i < 0 { n + i } else { i };
                Json::Arr(a.iter().enumerate().filter(|(j, _)| *j as i64 != i).map(|(_, x)| x.clone()).collect())
            }
            x => x.clone(),
        }
    }

    /// Total order of jsonb values (object < array < ... as in PostgreSQL's
    /// btree opclass is complex; this one is deterministic and consistent).
    pub fn cmp_json(&self, o: &Json) -> std::cmp::Ordering {
        use std::cmp::Ordering::*;
        fn rank(j: &Json) -> u8 {
            match j {
                Json::Null => 0,
                Json::Str(_) => 1,
                Json::Num(_) => 2,
                Json::Bool(_) => 3,
                Json::Arr(_) => 4,
                Json::Obj(_) => 5,
            }
        }
        match (self, o) {
            (Json::Bool(a), Json::Bool(b)) => a.cmp(b),
            (Json::Num(a), Json::Num(b)) => a.cmp(b),
            (Json::Str(a), Json::Str(b)) => a.cmp(b),
            (Json::Arr(a), Json::Arr(b)) => a.len().cmp(&b.len()).then_with(|| {
                for (x, y) in a.iter().zip(b) {
                    let c = x.cmp_json(y);
                    if c != Equal {
                        return c;
                    }
                }
                Equal
            }),
            (Json::Obj(a), Json::Obj(b)) => a.len().cmp(&b.len()).then_with(|| {
                for (x, y) in a.iter().zip(b) {
                    let c = x.0.cmp(&y.0).then_with(|| x.1.cmp_json(&y.1));
                    if c != Equal {
                        return c;
                    }
                }
                Equal
            }),
            (a, b) => rank(a).cmp(&rank(b)),
        }
    }
}

/// Validate and normalize the text of a `json` value (kept verbatim).
pub fn check_json(text: &str) -> Result<()> {
    parse(text).map(|_| ())
}

/// Canonical text of a `jsonb` value.
pub fn jsonb_text(text: &str) -> Result<String> {
    Ok(parse(text)?.normalize().to_jsonb_text())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let t = jsonb_text(r#"{"b": [1, 2.50, "x"], "a": null, "a2": true}"#).unwrap();
        assert_eq!(t, r#"{"a": null, "b": [1, 2.50, "x"], "a2": true}"#);
        assert!(parse("{").is_err());
        assert!(parse("[1,]").is_err());
    }

    #[test]
    fn ops() {
        let j = parse(r#"{"a": {"b": [10, 20]}}"#).unwrap();
        assert_eq!(j.path(&["a".into(), "b".into(), "1".into()]).unwrap().to_compact(), "20");
        assert!(j.contains(&parse(r#"{"a": {"b": [20]}}"#).unwrap()));
    }
}
