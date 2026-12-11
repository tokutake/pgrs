//! Binary encoding helpers used by the heap file format, WAL and catalog.

use crate::error::{PgError, Result};
use crate::types::{DataType, Value};

#[derive(Default)]
pub struct Enc {
    pub buf: Vec<u8>,
}

impl Enc {
    pub fn new() -> Self {
        Enc { buf: Vec::new() }
    }
    pub fn u8(&mut self, v: u8) {
        self.buf.push(v);
    }
    pub fn u16(&mut self, v: u16) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    pub fn u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    pub fn u64(&mut self, v: u64) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    pub fn i64(&mut self, v: i64) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    pub fn f64(&mut self, v: f64) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    pub fn str(&mut self, s: &str) {
        self.u32(s.len() as u32);
        self.buf.extend_from_slice(s.as_bytes());
    }
    pub fn opt_str(&mut self, s: Option<&str>) {
        match s {
            Some(s) => {
                self.u8(1);
                self.str(s);
            }
            None => self.u8(0),
        }
    }
    pub fn datatype(&mut self, t: DataType) {
        let (tag, len) = match t {
            DataType::Bool => (1, 0),
            DataType::Int2 => (2, 0),
            DataType::Int4 => (3, 0),
            DataType::Int8 => (4, 0),
            DataType::Float4 => (5, 0),
            DataType::Float8 => (6, 0),
            DataType::Numeric(None) => (7, 0),
            DataType::Numeric(Some((p, s))) => (7, ((p as u32) << 16 | s as u32) + 1),
            DataType::Text => (8, 0),
            DataType::Varchar(n) => (9, n.map(|n| n + 1).unwrap_or(0)),
            DataType::Char(n) => (10, n.map(|n| n + 1).unwrap_or(0)),
            DataType::Unknown => (11, 0),
            DataType::Uuid => (12, 0),
            DataType::Date => (13, 0),
            DataType::Time => (14, 0),
            DataType::Timestamp => (15, 0),
            DataType::Timestamptz => (16, 0),
            DataType::Interval => (17, 0),
            DataType::Bytea => (18, 0),
            DataType::Json => (19, 0),
            DataType::Jsonb => (20, 0),
            DataType::Array(e) => (21, e.code() + 1),
        };
        self.u8(tag);
        self.u32(len);
    }
    /// Self-describing value encoding.
    pub fn value(&mut self, v: &Value) {
        match v {
            Value::Null => self.u8(0),
            Value::Bool(b) => {
                self.u8(1);
                self.u8(*b as u8);
            }
            Value::Int(i) => {
                self.u8(2);
                self.i64(*i);
            }
            Value::Float(f) => {
                self.u8(3);
                self.f64(*f);
            }
            Value::Numeric(n) => {
                self.u8(4);
                self.str(&n.to_string());
            }
            Value::Text(s) => {
                self.u8(5);
                self.str(s);
            }
            Value::Interval(iv) => {
                self.u8(6);
                self.u32(iv.months as u32);
                self.u32(iv.days as u32);
                self.i64(iv.micros);
            }
            Value::Bytes(b) => {
                self.u8(7);
                self.u32(b.len() as u32);
                for x in b {
                    self.u8(*x);
                }
            }
            Value::Array(items) => {
                self.u8(8);
                self.u32(items.len() as u32);
                for v in items {
                    self.value(v);
                }
            }
        }
    }
    pub fn values(&mut self, vs: &[Value]) {
        self.u16(vs.len() as u16);
        for v in vs {
            self.value(v);
        }
    }
}

pub struct Dec<'a> {
    buf: &'a [u8],
    pos: usize,
}

fn corrupt() -> PgError {
    PgError::new("XX001", "invalid data in storage file")
}

impl<'a> Dec<'a> {
    pub fn new(buf: &'a [u8]) -> Self {
        Dec { buf, pos: 0 }
    }
    pub fn remaining(&self) -> usize {
        self.buf.len() - self.pos
    }
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        if self.pos + n > self.buf.len() {
            return Err(corrupt());
        }
        let s = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Ok(s)
    }
    pub fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }
    pub fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into().unwrap()))
    }
    pub fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    pub fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
    pub fn i64(&mut self) -> Result<i64> {
        Ok(i64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
    pub fn f64(&mut self) -> Result<f64> {
        Ok(f64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
    pub fn str(&mut self) -> Result<String> {
        let n = self.u32()? as usize;
        String::from_utf8(self.take(n)?.to_vec()).map_err(|_| corrupt())
    }
    pub fn opt_str(&mut self) -> Result<Option<String>> {
        Ok(if self.u8()? == 1 { Some(self.str()?) } else { None })
    }
    pub fn datatype(&mut self) -> Result<DataType> {
        let tag = self.u8()?;
        let len = self.u32()?;
        let n = if len == 0 { None } else { Some(len - 1) };
        Ok(match tag {
            1 => DataType::Bool,
            2 => DataType::Int2,
            3 => DataType::Int4,
            4 => DataType::Int8,
            5 => DataType::Float4,
            6 => DataType::Float8,
            7 => DataType::Numeric(n.map(|v| ((v >> 16) as u16, (v & 0xffff) as u16))),
            8 => DataType::Text,
            9 => DataType::Varchar(n),
            10 => DataType::Char(n),
            12 => DataType::Uuid,
            13 => DataType::Date,
            14 => DataType::Time,
            15 => DataType::Timestamp,
            16 => DataType::Timestamptz,
            17 => DataType::Interval,
            18 => DataType::Bytea,
            19 => DataType::Json,
            20 => DataType::Jsonb,
            21 => DataType::Array(crate::types::ArrElem::from_code(n.ok_or_else(corrupt)?).ok_or_else(corrupt)?),
            11 => DataType::Unknown,
            _ => return Err(corrupt()),
        })
    }
    pub fn value(&mut self) -> Result<Value> {
        Ok(match self.u8()? {
            0 => Value::Null,
            1 => Value::Bool(self.u8()? != 0),
            2 => Value::Int(self.i64()?),
            3 => Value::Float(self.f64()?),
            4 => Value::Numeric(crate::numeric::Numeric::parse(&self.str()?).map_err(|_| corrupt())?),
            5 => Value::Text(self.str()?),
            6 => {
                let months = self.u32()? as i32;
                let days = self.u32()? as i32;
                let micros = self.i64()?;
                Value::Interval(crate::datetime::Interval { months, days, micros })
            }
            7 => {
                let n = self.u32()? as usize;
                let mut b = Vec::with_capacity(n);
                for _ in 0..n {
                    b.push(self.u8()?);
                }
                Value::Bytes(b)
            }
            8 => {
                let n = self.u32()? as usize;
                let mut v = Vec::with_capacity(n.min(1 << 20));
                for _ in 0..n {
                    v.push(self.value()?);
                }
                Value::Array(v)
            }
            _ => return Err(corrupt()),
        })
    }
    pub fn values(&mut self) -> Result<Vec<Value>> {
        let n = self.u16()? as usize;
        let mut v = Vec::with_capacity(n);
        for _ in 0..n {
            v.push(self.value()?);
        }
        Ok(v)
    }
}

/// CRC-32 (IEEE), used to validate WAL records.
pub fn crc32(data: &[u8]) -> u32 {
    static TABLE: std::sync::OnceLock<[u32; 256]> = std::sync::OnceLock::new();
    let table = TABLE.get_or_init(|| {
        let mut t = [0u32; 256];
        for (i, e) in t.iter_mut().enumerate() {
            let mut c = i as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 { 0xEDB88320 ^ (c >> 1) } else { c >> 1 };
            }
            *e = c;
        }
        t
    });
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc = table[((crc ^ b as u32) & 0xFF) as usize] ^ (crc >> 8);
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let vals = vec![
            Value::Null,
            Value::Bool(true),
            Value::Int(-5),
            Value::Float(1.5),
            Value::Numeric(crate::numeric::Numeric::parse("2.25").unwrap()),
            Value::Text("héllo".into()),
        ];
        let mut e = Enc::new();
        e.values(&vals);
        let mut d = Dec::new(&e.buf);
        assert_eq!(d.values().unwrap(), vals);
    }

    #[test]
    fn crc() {
        assert_eq!(crc32(b"123456789"), 0xCBF43926);
    }
}
