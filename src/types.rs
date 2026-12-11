//! Data types and runtime values (roughly corresponds to PostgreSQL's
//! `utils/adt` and `catalog/pg_type`).

use std::cmp::Ordering;
use std::fmt;

pub use crate::numeric::Numeric;

use crate::error::{PgError, Result};

pub const NUMERIC: DataType = DataType::Numeric(None);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DataType {
    Bool,
    Int2,
    Int4,
    Int8,
    Float4,
    Float8,
    /// numeric(precision, scale); None = unconstrained
    Numeric(Option<(u16, u16)>),
    Text,
    Varchar(Option<u32>),
    Char(Option<u32>),
    Uuid,
    Unknown,
}

impl DataType {
    /// The same type with any length/precision modifier removed.
    pub fn without_typmod(self) -> DataType {
        match self {
            DataType::Varchar(_) => DataType::Varchar(None),
            DataType::Char(_) => DataType::Char(None),
            DataType::Numeric(_) => DataType::Numeric(None),
            t => t,
        }
    }

    /// PostgreSQL type OID (as defined in pg_type.dat).
    pub fn oid(&self) -> u32 {
        match self {
            DataType::Bool => 16,
            DataType::Int2 => 21,
            DataType::Int4 => 23,
            DataType::Int8 => 20,
            DataType::Float4 => 700,
            DataType::Float8 => 701,
            DataType::Numeric(_) => 1700,
            DataType::Text => 25,
            DataType::Varchar(_) => 1043,
            DataType::Char(_) => 1042,
            DataType::Uuid => 2950,
            DataType::Unknown => 705,
        }
    }

    pub fn typlen(&self) -> i16 {
        match self {
            DataType::Bool => 1,
            DataType::Int2 => 2,
            DataType::Int4 | DataType::Float4 => 4,
            DataType::Int8 | DataType::Float8 => 8,
            _ => -1,
        }
    }

    pub fn name(&self) -> String {
        match self {
            DataType::Bool => "boolean".into(),
            DataType::Int2 => "smallint".into(),
            DataType::Int4 => "integer".into(),
            DataType::Int8 => "bigint".into(),
            DataType::Float4 => "real".into(),
            DataType::Float8 => "double precision".into(),
            DataType::Numeric(None) => "numeric".into(),
            DataType::Numeric(Some((p, s))) => format!("numeric({p},{s})"),
            DataType::Text => "text".into(),
            DataType::Varchar(None) => "character varying".into(),
            DataType::Varchar(Some(n)) => format!("character varying({n})"),
            DataType::Char(None) => "bpchar".into(),
            DataType::Char(Some(n)) => format!("character({n})"),
            DataType::Uuid => "uuid".into(),
            DataType::Unknown => "unknown".into(),
        }
    }

    pub fn from_name(name: &str, len: Option<u32>) -> Result<DataType> {
        Ok(match name.to_ascii_lowercase().as_str() {
            "bool" | "boolean" => DataType::Bool,
            "int2" | "smallint" => DataType::Int2,
            "int" | "int4" | "integer" | "serial" => DataType::Int4,
            "int8" | "bigint" | "bigserial" => DataType::Int8,
            "float4" | "real" => DataType::Float4,
            "float8" | "float" | "double precision" => DataType::Float8,
            "numeric" | "decimal" => DataType::Numeric(None),
            "text" => DataType::Text,
            "varchar" | "character varying" => DataType::Varchar(len),
            "char" | "character" => DataType::Char(Some(len.unwrap_or(1))),
            "bpchar" => DataType::Char(len),
            "uuid" => DataType::Uuid,
            other => {
                return Err(PgError::new(
                    "42704",
                    format!("type \"{other}\" does not exist"),
                ))
            }
        })
    }

    pub fn is_numeric(&self) -> bool {
        matches!(
            self,
            DataType::Int2
                | DataType::Int4
                | DataType::Int8
                | DataType::Float4
                | DataType::Float8
                | DataType::Numeric(_)
        )
    }

    pub fn is_string(&self) -> bool {
        matches!(self, DataType::Text | DataType::Varchar(_) | DataType::Char(_))
    }

    fn numeric_rank(&self) -> u8 {
        match self {
            DataType::Int2 => 1,
            DataType::Int4 => 2,
            DataType::Int8 => 3,
            DataType::Numeric(_) => 4,
            DataType::Float4 => 5,
            DataType::Float8 => 6,
            _ => 0,
        }
    }

    /// Common type for binary arithmetic / comparison / UNION etc.
    pub fn common(a: DataType, b: DataType) -> Option<DataType> {
        if a == b {
            return Some(a);
        }
        match (a, b) {
            (DataType::Unknown, x) | (x, DataType::Unknown) => Some(x),
            (x, y) if x.is_numeric() && y.is_numeric() => {
                Some(if x.numeric_rank() >= y.numeric_rank() { x } else { y })
            }
            (x, y) if x.is_string() && y.is_string() => Some(DataType::Text),
            _ => None,
        }
    }
}

/// One component of a hash key (see `Value::key_part`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum KeyPart {
    Null,
    Num(i64),
    /// Non-integral or out-of-range number, in canonical text form.
    NumStr(String),
    Bool(bool),
    Text(String),
}

pub type HKey = Vec<KeyPart>;

/// A runtime value (PostgreSQL's Datum + isnull).
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    /// Arbitrary-precision decimal.
    Numeric(Numeric),
    Text(String),
}

impl Value {
    pub fn is_null(&self) -> bool {
        matches!(self, Value::Null)
    }

    pub fn as_bool(&self) -> Result<Option<bool>> {
        match self {
            Value::Null => Ok(None),
            Value::Bool(b) => Ok(Some(*b)),
            Value::Text(s) => parse_bool(s).map(Some),
            other => Err(PgError::new(
                "42804",
                format!("argument must be type boolean, not {}", other.type_name()),
            )),
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Value::Int(i) => Some(*i as f64),
            Value::Float(f) => Some(*f),
            Value::Numeric(n) => Some(n.to_f64()),
            Value::Text(s) => s.trim().parse().ok(),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Value::Int(i) => Some(*i),
            Value::Float(f) => Some(f.round_ties_even() as i64),
            Value::Numeric(n) => n.to_i64(),
            Value::Text(s) => s.trim().parse().ok(),
            _ => None,
        }
    }

    pub fn type_name(&self) -> &'static str {
        match self {
            Value::Null => "unknown",
            Value::Bool(_) => "boolean",
            Value::Int(_) => "integer",
            Value::Float(_) => "double precision",
            Value::Numeric(..) => "numeric",
            Value::Text(_) => "text",
        }
    }

    /// Explicit cast (CAST / ::). Over-long strings are truncated.
    pub fn cast(&self, ty: DataType) -> Result<Value> {
        self.cast_impl(ty, true)
    }

    /// Assignment cast (INSERT/UPDATE): over-long strings are an error.
    pub fn assign(&self, ty: DataType) -> Result<Value> {
        self.cast_impl(ty, false)
    }

    fn cast_impl(&self, ty: DataType, explicit: bool) -> Result<Value> {
        if self.is_null() {
            return Ok(Value::Null);
        }
        let invalid = |v: &Value| {
            PgError::new(
                "22P02",
                format!(
                    "invalid input syntax for type {}: \"{}\"",
                    ty.name(),
                    v.to_text()
                ),
            )
        };
        match ty {
            DataType::Unknown => Ok(self.clone()),
            DataType::Bool => match self {
                Value::Bool(_) => Ok(self.clone()),
                Value::Int(i) => Ok(Value::Bool(*i != 0)),
                Value::Text(s) => parse_bool(s).map(Value::Bool),
                _ => Err(cannot_cast(self, ty)),
            },
            DataType::Int2 | DataType::Int4 | DataType::Int8 => {
                let v = match self {
                    Value::Int(i) => *i,
                    Value::Float(f) => {
                        // rint(): round half to even
                        let r = f.round_ties_even();
                        if r.is_nan() || r.is_infinite() || r.abs() >= 9.3e18 {
                            return Err(out_of_range(ty));
                        }
                        r as i64
                    }
                    Value::Numeric(n) => {
                        if n.is_nan() {
                            return Err(PgError::new("0A000", format!("cannot convert NaN to {}", ty.name())));
                        }
                        if !matches!(n, Numeric::Fin(_)) {
                            return Err(PgError::new("0A000", format!("cannot convert infinity to {}", ty.name())));
                        }
                        n.to_i64().ok_or_else(|| out_of_range(ty))?
                    }
                    Value::Bool(b) if ty == DataType::Int4 => *b as i64,
                    Value::Text(s) => parse_int_text(s).map_err(|over| {
                        if over {
                            PgError::new("22003", format!("value \"{}\" is out of range for type {}", s, ty.name()))
                        } else {
                            invalid(self)
                        }
                    })?,
                    _ => return Err(cannot_cast(self, ty)),
                };
                if matches!(self, Value::Text(_)) && check_int_range(v, ty).is_err() {
                    return Err(PgError::new("22003", format!("value \"{}\" is out of range for type {}", self.to_text(), ty.name())));
                }
                check_int_range(v, ty)?;
                Ok(Value::Int(v))
            }
            DataType::Float4 | DataType::Float8 => {
                let f = match self {
                    Value::Text(s) => parse_float(s).ok_or_else(|| invalid(self))?,
                    v => v.as_f64().ok_or_else(|| cannot_cast(v, ty))?,
                };
                Ok(Value::Float(if ty == DataType::Float4 {
                    f as f32 as f64
                } else {
                    f
                }))
            }
            DataType::Numeric(typmod) => {
                let n = match self {
                    Value::Numeric(n) => n.clone(),
                    Value::Int(i) => Numeric::from_i64(*i),
                    Value::Float(f) => Numeric::from_f64(*f)?,
                    Value::Text(s) => Numeric::parse(s)?,
                    _ => return Err(cannot_cast(self, ty)),
                };
                match typmod {
                    Some((p, s)) => Ok(Value::Numeric(n.apply_typmod(p, s)?)),
                    None => Ok(Value::Numeric(n)),
                }
            }
            DataType::Text => Ok(Value::Text(self.text_for_cast())),
            DataType::Uuid => match self {
                Value::Text(s) => parse_uuid(s).map(Value::Text).ok_or_else(|| invalid(self)),
                _ => Err(cannot_cast(self, ty)),
            },
            DataType::Varchar(len) => {
                let s = self.text_for_cast();
                if let Some(n) = len {
                    if s.chars().count() > n as usize {
                        let trimmed: String = s.chars().skip(n as usize).collect();
                        if explicit || trimmed.trim_end_matches(' ').is_empty() {
                            return Ok(Value::Text(s.chars().take(n as usize).collect()));
                        }
                        return Err(PgError::new(
                            "22001",
                            format!("value too long for type character varying({n})"),
                        ));
                    }
                }
                Ok(Value::Text(s))
            }
            DataType::Char(len) => {
                let s = self.text_for_cast();
                let Some(n) = len else {
                    return Ok(Value::Text(s));
                };
                let n = n as usize;
                let count = s.chars().count();
                if count > n {
                    let rest: String = s.chars().skip(n).collect();
                    if !explicit && !rest.trim_end_matches(' ').is_empty() {
                        return Err(PgError::new(
                            "22001",
                            format!("value too long for type character({n})"),
                        ));
                    }
                    return Ok(Value::Text(s.chars().take(n).collect()));
                }
                Ok(Value::Text(format!("{s}{}", " ".repeat(n - count))))
            }
        }
    }

    /// Text produced by a cast to a string type (bool casts spell out
    /// true/false, unlike boolout).
    fn text_for_cast(&self) -> String {
        match self {
            Value::Bool(b) => if *b { "true".into() } else { "false".into() },
            v => v.to_text(),
        }
    }

    /// Text output representation (PostgreSQL's typoutput).
    pub fn to_text(&self) -> String {
        match self {
            Value::Null => String::new(),
            Value::Bool(true) => "t".into(),
            Value::Bool(false) => "f".into(),
            Value::Int(i) => i.to_string(),
            Value::Float(f) => format_float(*f),
            Value::Numeric(n) => n.to_string(),
            Value::Text(s) => s.clone(),
        }
    }

    /// Append the output representation for a column of type `ty` to `out`
    /// (the same bytes as `to_text_typed`, without building a String for
    /// the common kinds).
    pub fn write_text_typed(&self, ty: DataType, out: &mut Vec<u8>) {
        match self {
            Value::Null => {}
            Value::Bool(b) => out.push(if *b { b't' } else { b'f' }),
            Value::Int(i) => write_i64(*i, out),
            Value::Text(s) => out.extend_from_slice(s.as_bytes()),
            _ => out.extend_from_slice(self.to_text_typed(ty).as_bytes()),
        }
    }

    /// Output representation for a value of a known column type.
    pub fn to_text_typed(&self, ty: DataType) -> String {
        match (self, ty) {
            (Value::Float(f), DataType::Float4) => format_float4(*f),
            _ => self.to_text(),
        }
    }

    /// SQL comparison. Returns None if either side is NULL.
    pub fn sql_cmp(&self, other: &Value) -> Result<Option<Ordering>> {
        Ok(match (self, other) {
            (Value::Null, _) | (_, Value::Null) => None,
            (Value::Bool(a), Value::Bool(b)) => Some(a.cmp(b)),
            (Value::Int(a), Value::Int(b)) => Some(a.cmp(b)),
            (Value::Text(a), Value::Text(b)) => Some(a.cmp(b)),
            (Value::Numeric(a), Value::Numeric(b)) => Some(a.cmp(b)),
            (Value::Numeric(a), Value::Int(b)) => Some(a.cmp(&Numeric::from_i64(*b))),
            (Value::Int(a), Value::Numeric(b)) => Some(Numeric::from_i64(*a).cmp(b)),
            (Value::Text(s), Value::Bool(b)) => Some(parse_bool(s)?.cmp(b)),
            (Value::Bool(b), Value::Text(s)) => Some(b.cmp(&parse_bool(s)?)),
            (a, b) => {
                let (x, y) = match (a.as_f64(), b.as_f64()) {
                    (Some(x), Some(y)) => (x, y),
                    _ => {
                        return Err(PgError::new(
                            "42883",
                            format!(
                                "operator does not exist: {} = {}",
                                a.type_name(),
                                b.type_name()
                            ),
                        ))
                    }
                };
                Some(float_cmp(x, y))
            }
        })
    }

    /// Total order used for sorting / grouping (NULLs sort last, like PG default).
    #[inline]
    pub fn sort_cmp(&self, other: &Value) -> Ordering {
        match (self, other) {
            (Value::Int(a), Value::Int(b)) => a.cmp(b),
            (Value::Text(a), Value::Text(b)) => a.cmp(b),
            (Value::Numeric(a), Value::Numeric(b)) => a.cmp(b),
            (Value::Null, Value::Null) => Ordering::Equal,
            (Value::Null, _) => Ordering::Greater,
            (_, Value::Null) => Ordering::Less,
            _ => self.sql_cmp(other).ok().flatten().unwrap_or_else(|| {
                self.to_text().cmp(&other.to_text())
            }),
        }
    }

    /// Typed hash key for GROUP BY / DISTINCT / hash joins. Two values get
    /// equal keys exactly when their `group_key` strings are equal.
    pub fn key_part(&self) -> KeyPart {
        match self {
            Value::Null => KeyPart::Null,
            Value::Int(i) => KeyPart::Num(*i),
            Value::Bool(b) => KeyPart::Bool(*b),
            Value::Text(s) => KeyPart::Text(s.clone()),
            Value::Float(f) if f.fract() == 0.0 && f.abs() < 9.0e15 => KeyPart::Num(*f as i64),
            _ => {
                let s = self.group_key();
                let n = &s[1..];
                match n.parse::<i64>() {
                    Ok(i) if !n.starts_with('+') => KeyPart::Num(i),
                    _ => KeyPart::NumStr(n.to_string()),
                }
            }
        }
    }

    /// Key used for hashing in GROUP BY / DISTINCT.
    pub fn group_key(&self) -> String {
        match self {
            Value::Null => "\0N".into(),
            Value::Int(i) => format!("n{i}"),
            Value::Float(f) => {
                if *f == 0.0 {
                    "n0".into()
                } else {
                    format!("n{f}")
                }
            }
            Value::Numeric(n) => {
                let s = n.to_string();
                let s = if s.contains('.') { s.trim_end_matches('0').trim_end_matches('.').to_string() } else { s };
                if s == "-0" { "n0".into() } else { format!("n{s}") }
            }
            Value::Bool(b) => format!("b{b}"),
            Value::Text(s) => format!("s{s}"),
        }
    }
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_null() {
            write!(f, "NULL")
        } else {
            write!(f, "{}", self.to_text())
        }
    }
}

fn float_cmp(x: f64, y: f64) -> Ordering {
    // PostgreSQL treats NaN as larger than all other values and equal to itself.
    match (x.is_nan(), y.is_nan()) {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Greater,
        (false, true) => Ordering::Less,
        _ => x.partial_cmp(&y).unwrap(),
    }
}

/// Append the decimal digits of `i` to `out` (same as `i.to_string()`).
pub fn write_i64(i: i64, out: &mut Vec<u8>) {
    let mut tmp = [0u8; 20];
    let mut p = tmp.len();
    let mut u = i.unsigned_abs();
    loop {
        p -= 1;
        tmp[p] = b'0' + (u % 10) as u8;
        u /= 10;
        if u == 0 {
            break;
        }
    }
    if i < 0 {
        out.push(b'-');
    }
    out.extend_from_slice(&tmp[p..]);
}

pub fn format_float(f: f64) -> String {
    format_float_generic(f, 15, format!("{:e}", f), format!("{}", f))
}

pub fn format_float4(f: f64) -> String {
    let g = f as f32;
    format_float_generic(f, 6, format!("{:e}", g), format!("{}", g))
}

/// Shortest round-trip output in PostgreSQL's style: scientific notation
/// when the decimal exponent is < -4 or >= `max_exp`.
fn format_float_generic(f: f64, max_exp: i32, sci: String, plain: String) -> String {
    if f.is_nan() {
        return "NaN".into();
    }
    if f.is_infinite() {
        return if f > 0.0 { "Infinity".into() } else { "-Infinity".into() };
    }
    if f == 0.0 {
        return if f.is_sign_negative() { "-0".into() } else { "0".into() };
    }
    let (mant, exp) = sci.split_once('e').unwrap();
    let exp: i32 = exp.parse().unwrap();
    if exp < -4 || exp >= max_exp {
        let sign = if exp < 0 { '-' } else { '+' };
        format!("{mant}e{sign}{:02}", exp.abs())
    } else {
        plain
    }
}

/// Round half away from zero to `scale` decimal places and format.
pub fn format_numeric(f: f64, scale: u32) -> String {
    if f.is_nan() {
        return "NaN".into();
    }
    let s = scale.min(1000) as usize;
    // Rust formats the exact binary value; only exact ties need PostgreSQL's
    // round-half-away-from-zero treatment.
    let m = 10f64.powi(s.min(300) as i32);
    let scaled = f * m;
    let out = if s <= 15 && scaled.abs() < 4.5e15 && (scaled - scaled.trunc()).abs() == 0.5 {
        format!("{:.*}", s, scaled.round() / m)
    } else {
        format!("{:.*}", s, f)
    };
    if out.starts_with('-') && out[1..].chars().all(|c| c == '0' || c == '.') {
        out[1..].to_string()
    } else {
        out
    }
}

fn parse_float(s: &str) -> Option<f64> {
    let t = s.trim();
    match t.to_ascii_lowercase().as_str() {
        "nan" => Some(f64::NAN),
        "infinity" | "inf" | "+infinity" => Some(f64::INFINITY),
        "-infinity" | "-inf" => Some(f64::NEG_INFINITY),
        _ => t.parse().ok(),
    }
}

pub fn parse_bool(s: &str) -> Result<bool> {
    let t = s.trim().to_ascii_lowercase();
    match t.as_str() {
        "t" | "true" | "y" | "yes" | "on" | "1" => Ok(true),
        "f" | "false" | "n" | "no" | "off" | "0" => Ok(false),
        _ => Err(PgError::new(
            "22P02",
            format!("invalid input syntax for type boolean: \"{s}\""),
        )),
    }
}

fn cannot_cast(v: &Value, ty: DataType) -> PgError {
    PgError::new(
        "42846",
        format!("cannot cast type {} to {}", v.type_name(), ty.name()),
    )
}

fn out_of_range(ty: DataType) -> PgError {
    PgError::new("22003", format!("{} out of range", ty.name()))
}

pub fn check_int_range(v: i64, ty: DataType) -> Result<()> {
    let ok = match ty {
        DataType::Int2 => i16::try_from(v).is_ok(),
        DataType::Int4 => i32::try_from(v).is_ok(),
        _ => true,
    };
    if ok {
        Ok(())
    } else {
        Err(out_of_range(ty))
    }
}

/// Negate a numeric literal value (used when folding `-<literal>`).
pub fn negate_numeric(v: &Value) -> Value {
    match v {
        Value::Numeric(n) => Value::Numeric(n.neg()),
        Value::Int(i) => Value::Int(-i),
        Value::Float(f) => Value::Float(-f),
        o => o.clone(),
    }
}

/// Parse a decimal literal token (e.g. `1.50`, `1e10`) to a numeric value.
pub fn parse_numeric_literal(s: &str) -> Option<Value> {
    Numeric::parse(s).ok().map(Value::Numeric)
}

/// int4in/int8in: Err(true) when the text is a valid integer out of range.
fn parse_int_text(s: &str) -> std::result::Result<i64, bool> {
    let t = s.trim();
    let (neg, digits) = match t.as_bytes().first() {
        Some(b'-') => (true, &t[1..]),
        Some(b'+') => (false, &t[1..]),
        _ => (false, t),
    };
    let digits: String = digits.chars().filter(|c| *c != '_').collect();
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(false);
    }
    let mut v: i128 = 0;
    for b in digits.bytes() {
        v = v * 10 + (b - b'0') as i128;
        if v > (i64::MAX as i128) + 1 {
            return Err(true);
        }
    }
    let v = if neg { -v } else { v };
    i64::try_from(v).map_err(|_| true)
}

/// uuid_in(): accepts hex digits with optional hyphens/braces; returns the
/// canonical lower-case 8-4-4-4-12 form.
fn parse_uuid(s: &str) -> Option<String> {
    let t = s.trim();
    let t = t.strip_prefix('{').and_then(|x| x.strip_suffix('}')).unwrap_or(t);
    let hex: String = t.chars().filter(|c| *c != '-').collect();
    if hex.len() != 32 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let h = hex.to_ascii_lowercase();
    Some(format!("{}-{}-{}-{}-{}", &h[0..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32]))
}
