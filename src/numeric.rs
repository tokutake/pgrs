//! Arbitrary-precision decimal arithmetic (utils/adt/numeric.c).
//!
//! A finite value is `mag * 10^-scale` where `mag` is an unsigned integer
//! kept as little-endian decimal digits. `scale` doubles as PostgreSQL's
//! display scale (dscale), so trailing zeros are significant for output.

use std::cmp::Ordering;
use std::fmt;

use crate::error::{PgError, Result};

pub const MIN_SIG_DIGITS: i64 = 16;
pub const MAX_DISPLAY_SCALE: i64 = 1000;

#[derive(Clone, Debug, PartialEq)]
pub enum Numeric {
    NaN,
    PosInf,
    NegInf,
    Fin(Dec),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Dec {
    neg: bool,
    /// Little-endian decimal digits without high-order zeros (empty = 0).
    mag: Vec<u8>,
    scale: u32,
}

// ------------------------------------------------------------ magnitudes

fn norm(mut m: Vec<u8>) -> Vec<u8> {
    while m.last() == Some(&0) {
        m.pop();
    }
    m
}

fn mag_cmp(a: &[u8], b: &[u8]) -> Ordering {
    if a.len() != b.len() {
        return a.len().cmp(&b.len());
    }
    for i in (0..a.len()).rev() {
        if a[i] != b[i] {
            return a[i].cmp(&b[i]);
        }
    }
    Ordering::Equal
}

fn mag_add(a: &[u8], b: &[u8]) -> Vec<u8> {
    let n = a.len().max(b.len());
    let mut out = Vec::with_capacity(n + 1);
    let mut carry = 0u8;
    for i in 0..n {
        let s = a.get(i).copied().unwrap_or(0) + b.get(i).copied().unwrap_or(0) + carry;
        out.push(s % 10);
        carry = s / 10;
    }
    if carry > 0 {
        out.push(carry);
    }
    out
}

/// a - b, requires a >= b.
fn mag_sub(a: &[u8], b: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(a.len());
    let mut borrow = 0i8;
    for i in 0..a.len() {
        let mut d = a[i] as i8 - b.get(i).copied().unwrap_or(0) as i8 - borrow;
        if d < 0 {
            d += 10;
            borrow = 1;
        } else {
            borrow = 0;
        }
        out.push(d as u8);
    }
    norm(out)
}

fn mag_mul(a: &[u8], b: &[u8]) -> Vec<u8> {
    if a.is_empty() || b.is_empty() {
        return Vec::new();
    }
    let mut acc = vec![0u64; a.len() + b.len() + 1];
    for (i, &x) in a.iter().enumerate() {
        if x == 0 {
            continue;
        }
        for (j, &y) in b.iter().enumerate() {
            acc[i + j] += (x as u64) * (y as u64);
        }
        // keep accumulators small
        if i % 1000 == 999 {
            carry_all(&mut acc);
        }
    }
    carry_all(&mut acc);
    norm(acc.into_iter().map(|d| d as u8).collect())
}

fn carry_all(acc: &mut Vec<u64>) {
    let mut carry = 0u64;
    for d in acc.iter_mut() {
        let v = *d + carry;
        *d = v % 10;
        carry = v / 10;
    }
    while carry > 0 {
        acc.push(carry % 10);
        carry /= 10;
    }
}

fn mag_shift(a: &[u8], k: usize) -> Vec<u8> {
    if a.is_empty() {
        return Vec::new();
    }
    let mut v = vec![0u8; k];
    v.extend_from_slice(a);
    v
}

/// Long division: (quotient, remainder).
fn mag_divmod(a: &[u8], b: &[u8]) -> (Vec<u8>, Vec<u8>) {
    assert!(!b.is_empty(), "division by zero magnitude");
    if mag_cmp(a, b) == Ordering::Less {
        return (Vec::new(), a.to_vec());
    }
    let mut q = vec![0u8; a.len()];
    let mut rem: Vec<u8> = Vec::new();
    for i in (0..a.len()).rev() {
        // rem = rem * 10 + a[i]
        rem.insert(0, a[i]);
        rem = norm(rem);
        let mut d = 0u8;
        while mag_cmp(&rem, b) != Ordering::Less {
            rem = mag_sub(&rem, b);
            d += 1;
        }
        q[i] = d;
    }
    (norm(q), rem)
}

fn pow10(k: usize) -> Vec<u8> {
    let mut v = vec![0u8; k];
    v.push(1);
    v
}

fn mag_from_u128(mut v: u128) -> Vec<u8> {
    let mut buf = [0u8; 40];
    let mut n = 0;
    if v <= u64::MAX as u128 {
        let mut w = v as u64;
        while w > 0 {
            buf[n] = (w % 10) as u8;
            w /= 10;
            n += 1;
        }
    } else {
        while v > 0 {
            buf[n] = (v % 10) as u8;
            v /= 10;
            n += 1;
        }
    }
    buf[..n].to_vec()
}

// ------------------------------------------------------------ Dec

/// Values with at most this many digits take the i128 fast paths.
const SMALL_DIGITS: usize = 36;

fn pow10_i128(k: u32) -> Option<i128> {
    10i128.checked_pow(k)
}

impl Dec {
    /// The signed magnitude as an integer (value * 10^scale), if small.
    #[inline]
    fn small(&self) -> Option<i128> {
        if self.mag.len() > SMALL_DIGITS {
            return None;
        }
        let mut v: i128 = 0;
        for &d in self.mag.iter().rev() {
            v = v * 10 + d as i128;
        }
        Some(if self.neg { -v } else { v })
    }

    #[inline]
    fn from_small(v: i128, scale: u32) -> Dec {
        Dec { neg: v < 0, mag: mag_from_u128(v.unsigned_abs()), scale }
    }

    /// Both operands as integers at the common scale, if they fit.
    #[inline]
    fn small_pair(&self, o: &Dec) -> Option<(i128, i128, u32)> {
        let (a, b) = (self.small()?, o.small()?);
        let s = self.scale.max(o.scale);
        let a = a.checked_mul(pow10_i128(s - self.scale)?)?;
        let b = b.checked_mul(pow10_i128(s - o.scale)?)?;
        Some((a, b, s))
    }

    fn new(neg: bool, mag: Vec<u8>, scale: u32) -> Dec {
        let mag = norm(mag);
        let neg = neg && !mag.is_empty();
        Dec { neg, mag, scale }
    }

    pub fn zero(scale: u32) -> Dec {
        Dec { neg: false, mag: Vec::new(), scale }
    }

    pub fn from_i64(i: i64) -> Dec {
        Dec::new(i < 0, mag_from_u128(i.unsigned_abs() as u128), 0)
    }

    pub fn is_zero(&self) -> bool {
        self.mag.is_empty()
    }

    pub fn scale(&self) -> u32 {
        self.scale
    }

    /// Magnitude scaled to `s` (>= self.scale) decimal places.
    fn mag_at(&self, s: u32) -> Vec<u8> {
        mag_shift(&self.mag, (s - self.scale) as usize)
    }

    fn cmp(&self, o: &Dec) -> Ordering {
        match (self.neg, o.neg) {
            (false, true) => return Ordering::Greater,
            (true, false) => return Ordering::Less,
            _ => {}
        }
        if let Some((a, b, _)) = self.small_pair(o) {
            return a.cmp(&b);
        }
        let s = self.scale.max(o.scale);
        let c = mag_cmp(&self.mag_at(s), &o.mag_at(s));
        if self.neg {
            c.reverse()
        } else {
            c
        }
    }

    fn add(&self, o: &Dec) -> Dec {
        if let Some((a, b, s)) = self.small_pair(o) {
            if let Some(v) = a.checked_add(b) {
                return Dec::from_small(v, s);
            }
        }
        let s = self.scale.max(o.scale);
        let (a, b) = (self.mag_at(s), o.mag_at(s));
        if self.neg == o.neg {
            return Dec::new(self.neg, mag_add(&a, &b), s);
        }
        match mag_cmp(&a, &b) {
            Ordering::Equal => Dec::zero(s),
            Ordering::Greater => Dec::new(self.neg, mag_sub(&a, &b), s),
            Ordering::Less => Dec::new(o.neg, mag_sub(&b, &a), s),
        }
    }

    fn neg(&self) -> Dec {
        Dec::new(!self.neg, self.mag.clone(), self.scale)
    }

    fn abs(&self) -> Dec {
        Dec::new(false, self.mag.clone(), self.scale)
    }

    fn sub(&self, o: &Dec) -> Dec {
        self.add(&o.neg())
    }

    fn mul(&self, o: &Dec) -> Dec {
        if let (Some(a), Some(b)) = (self.small(), o.small()) {
            if let Some(v) = a.checked_mul(b) {
                return Dec::from_small(v, self.scale + o.scale);
            }
        }
        Dec::new(self.neg != o.neg, mag_mul(&self.mag, &o.mag), self.scale + o.scale)
    }

    /// Quotient rounded (half away from zero) or truncated to `rscale` places.
    fn div(&self, o: &Dec, rscale: u32, round: bool) -> Dec {
        // self/o = (A/B) * 10^(sb - sa); want Q = A/B * 10^(sb - sa + rscale)
        let e = o.scale as i64 - self.scale as i64 + rscale as i64;
        let (num, den) = if e >= 0 {
            (mag_shift(&self.mag, e as usize), o.mag.clone())
        } else {
            (self.mag.clone(), mag_shift(&o.mag, (-e) as usize))
        };
        let (mut q, r) = mag_divmod(&num, &den);
        if round && !r.is_empty() {
            let twice = mag_add(&r, &r);
            if mag_cmp(&twice, &den) != Ordering::Less {
                q = mag_add(&q, &[1]);
            }
        }
        Dec::new(self.neg != o.neg, q, rscale)
    }

    /// Round half away from zero to `s` decimal places (s may be negative).
    pub fn round(&self, s: i64) -> Dec {
        self.round_impl(s, true)
    }

    pub fn trunc(&self, s: i64) -> Dec {
        self.round_impl(s, false)
    }

    fn round_impl(&self, s: i64, round: bool) -> Dec {
        let drop = self.scale as i64 - s;
        let out_scale = s.max(0) as u32;
        if drop == 0 {
            return self.clone();
        }
        if let Some(r) = self.round_small(drop, s, out_scale, round) {
            return r;
        }
        if drop <= 0 {
            return Dec::new(self.neg, self.mag_at(out_scale), out_scale);
        }
        let den = pow10(drop as usize);
        let (mut q, r) = mag_divmod(&self.mag, &den);
        if round && !r.is_empty() {
            let twice = mag_add(&r, &r);
            if mag_cmp(&twice, &den) != Ordering::Less {
                q = mag_add(&q, &[1]);
            }
        }
        let q = if s < 0 { mag_shift(&q, (-s) as usize) } else { q };
        Dec::new(self.neg, q, out_scale)
    }

    /// `round_impl` on the i128 representation; None if it does not fit.
    fn round_small(&self, drop: i64, s: i64, out_scale: u32, round: bool) -> Option<Dec> {
        let v = self.small()?;
        if drop < 0 {
            return Some(Dec::from_small(v.checked_mul(pow10_i128(u32::try_from(-drop).ok()?)?)?, out_scale));
        }
        let Some(den) = u32::try_from(drop).ok().and_then(pow10_i128) else {
            // more than 38 digits dropped: |v| < 10^36 rounds to zero
            return Some(Dec::zero(out_scale));
        };
        let m = v.unsigned_abs();
        let den = den as u128;
        let (mut q, r) = (m / den, m % den);
        if round && r != 0 && r >= den - r {
            q += 1;
        }
        let mut q = q as i128;
        if s < 0 {
            q = q.checked_mul(pow10_i128(u32::try_from(-s).ok()?)?)?;
        }
        Some(Dec::from_small(if v < 0 { -q } else { q }, out_scale))
    }

    fn floor_ceil(&self, ceil: bool) -> Dec {
        let t = self.trunc(0);
        if t.cmp(self) == Ordering::Equal {
            return t;
        }
        let one = Dec::from_i64(1);
        if ceil && !self.neg {
            t.add(&one)
        } else if !ceil && self.neg {
            t.sub(&one)
        } else {
            t
        }
    }

    /// Decimal exponent of the most significant digit (None for zero).
    fn msd_exp(&self) -> Option<i64> {
        if self.mag.is_empty() {
            None
        } else {
            Some(self.mag.len() as i64 - 1 - self.scale as i64)
        }
    }

    /// Decimal digit at exponent e (10^e place).
    fn digit_at(&self, e: i64) -> u8 {
        let idx = e + self.scale as i64;
        if idx < 0 {
            0
        } else {
            self.mag.get(idx as usize).copied().unwrap_or(0)
        }
    }

    /// PostgreSQL's (weight, first digit) in base 10000.
    fn nbase_weight(&self) -> (i64, u32) {
        match self.msd_exp() {
            None => (0, 0),
            Some(p) => {
                let w = p.div_euclid(4);
                let mut fd = 0u32;
                for i in (0..4).rev() {
                    fd = fd * 10 + self.digit_at(4 * w + i) as u32;
                }
                (w, fd)
            }
        }
    }

    pub fn to_f64(&self) -> f64 {
        self.to_string().parse().unwrap_or(0.0)
    }

    fn is_integer(&self) -> bool {
        (0..self.scale as usize).all(|i| self.mag.get(i).copied().unwrap_or(0) == 0)
    }

    /// Integer value if it fits in i128.
    fn to_i128(&self) -> Option<i128> {
        let t = self.trunc(0);
        if t.mag.len() > 38 {
            return None;
        }
        let mut v: i128 = 0;
        for &d in t.mag.iter().rev() {
            v = v * 10 + d as i128;
        }
        Some(if t.neg { -v } else { v })
    }

    /// Square root to `rscale` places (Newton's method).
    fn sqrt(&self, rscale: u32) -> Dec {
        if self.is_zero() {
            return Dec::zero(rscale);
        }
        let work = rscale + 4;
        // initial guess from f64, scaled by an even power of ten
        let e = self.msd_exp().unwrap();
        let shift = e - e.rem_euclid(2);
        let m = self.mul_pow10(-shift).to_f64();
        let mut y = Dec::from_f64_digits(m.sqrt(), 17).mul_pow10(shift / 2).round(work as i64);
        let two = Dec::from_i64(2);
        for _ in 0..200 {
            let ny = y.add(&self.div(&y, work, true)).div(&two, work, true);
            if ny.cmp(&y) == Ordering::Equal {
                break;
            }
            y = ny;
        }
        y.round(rscale as i64)
    }

    /// self * 10^k (exact).
    fn mul_pow10(&self, k: i64) -> Dec {
        if k >= 0 {
            if self.scale as i64 >= k {
                Dec::new(self.neg, self.mag.clone(), self.scale - k as u32)
            } else {
                Dec::new(self.neg, mag_shift(&self.mag, (k - self.scale as i64) as usize), 0)
            }
        } else {
            Dec::new(self.neg, self.mag.clone(), self.scale + (-k) as u32)
        }
    }

    fn from_f64_digits(f: f64, digits: usize) -> Dec {
        let s = format!("{:.*e}", digits - 1, f);
        match Numeric::parse(&s) {
            Ok(Numeric::Fin(d)) => d,
            _ => Dec::zero(0),
        }
    }

    /// Natural logarithm (self > 0) to `scale` places.
    fn ln(&self, scale: u32) -> Dec {
        let mut fact = Dec::from_i64(2);
        let mut x = self.clone();
        let lo = Dec::new(false, vec![9], 1); // 0.9
        let hi = Dec::new(false, vec![1, 1], 1); // 1.1
        // extra digits lost to the repeated square roots
        let mut steps = 0u32;
        {
            let mut t = x.to_f64().ln().abs();
            while t > 0.1 {
                t /= 2.0;
                steps += 1;
            }
        }
        let work = scale + 10 + steps;
        while x.cmp(&lo) == Ordering::Less || x.cmp(&hi) == Ordering::Greater {
            x = x.sqrt(work);
            fact = fact.mul(&Dec::from_i64(2));
        }
        let one = Dec::from_i64(1);
        let z = x.sub(&one).div(&x.add(&one), work, true);
        let z2 = z.mul(&z).round(work as i64);
        let mut term = z.clone();
        let mut sum = z;
        let mut k = 1i64;
        loop {
            term = term.mul(&z2).round(work as i64);
            k += 2;
            let t = term.div(&Dec::from_i64(k), work, true);
            if t.is_zero() {
                break;
            }
            sum = sum.add(&t);
        }
        sum.mul(&fact).round(scale as i64)
    }

    /// e^self to `scale` places.
    fn exp(&self, scale: u32) -> Dec {
        if self.neg {
            let p = self.neg().exp(scale + 10 + (self.to_f64().abs() * 0.4343) as u32);
            return Dec::from_i64(1).div(&p, scale, true);
        }
        let f = self.to_f64();
        let int_digits = (f * 0.4343).max(0.0) as u32 + 1;
        let mut k = 0u32;
        let mut t = f;
        while t > 0.01 {
            t /= 2.0;
            k += 1;
        }
        let work = scale + int_digits + k + 15;
        let mut y = self.clone();
        let two = Dec::from_i64(2);
        for _ in 0..k {
            y = y.div(&two, work, true);
        }
        let mut sum = Dec::from_i64(1);
        let mut term = Dec::from_i64(1);
        let mut n = 1i64;
        loop {
            term = term.mul(&y).div(&Dec::from_i64(n), work, true);
            if term.is_zero() {
                break;
            }
            sum = sum.add(&term);
            n += 1;
        }
        for _ in 0..k {
            sum = sum.mul(&sum).round(work as i64);
        }
        sum.round(scale as i64)
    }
}

impl fmt::Display for Dec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = self.scale as usize;
        let mut digits: Vec<u8> = self.mag.clone();
        while digits.len() < s + 1 {
            digits.push(0);
        }
        let mut out = String::with_capacity(digits.len() + 2);
        if self.neg {
            out.push('-');
        }
        for i in (s..digits.len()).rev() {
            out.push((b'0' + digits[i]) as char);
        }
        if s > 0 {
            out.push('.');
            for i in (0..s).rev() {
                out.push((b'0' + digits[i]) as char);
            }
        }
        f.write_str(&out)
    }
}

// ------------------------------------------------------------ Numeric

fn div_by_zero() -> PgError {
    PgError::new("22012", "division by zero")
}

impl Numeric {
    pub fn from_i64(i: i64) -> Numeric {
        Numeric::Fin(Dec::from_i64(i))
    }

    pub fn zero() -> Numeric {
        Numeric::Fin(Dec::zero(0))
    }

    /// (unscaled integer, scale) of a finite value whose digits fit in i128.
    pub fn to_scaled(&self) -> Option<(i128, u32)> {
        match self {
            Numeric::Fin(d) if d.mag.len() <= 36 => {
                let mut m: i128 = 0;
                for &dig in d.mag.iter().rev() {
                    m = m * 10 + dig as i128;
                }
                Some((if d.neg { -m } else { m }, d.scale))
            }
            _ => None,
        }
    }

    /// Inverse of `to_scaled`.
    pub fn from_scaled(m: i128, scale: u32) -> Numeric {
        Numeric::Fin(Dec::new(m < 0, mag_from_u128(m.unsigned_abs()), scale))
    }

    /// numeric_in()
    pub fn parse(input: &str) -> Result<Numeric> {
        let invalid = || PgError::new("22P02", format!("invalid input syntax for type numeric: \"{input}\""));
        let t = input.trim();
        match t.to_ascii_lowercase().as_str() {
            "nan" => return Ok(Numeric::NaN),
            "infinity" | "+infinity" | "inf" | "+inf" => return Ok(Numeric::PosInf),
            "-infinity" | "-inf" => return Ok(Numeric::NegInf),
            _ => {}
        }
        let b = t.as_bytes();
        let mut i = 0;
        let mut neg = false;
        if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
            neg = b[i] == b'-';
            i += 1;
        }
        let mut digits: Vec<u8> = Vec::new(); // big-endian
        let mut frac = 0i64;
        let mut seen_dot = false;
        let mut any = false;
        while i < b.len() {
            let c = b[i];
            if c.is_ascii_digit() {
                digits.push(c - b'0');
                any = true;
                if seen_dot {
                    frac += 1;
                }
            } else if c == b'_' && any && i + 1 < b.len() && b[i + 1].is_ascii_digit() {
                // PG16 allows underscores between digits
            } else if c == b'.' && !seen_dot {
                seen_dot = true;
            } else {
                break;
            }
            i += 1;
        }
        if !any {
            return Err(invalid());
        }
        let mut exp = 0i64;
        if i < b.len() && (b[i] == b'e' || b[i] == b'E') {
            i += 1;
            let mut eneg = false;
            if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
                eneg = b[i] == b'-';
                i += 1;
            }
            let start = i;
            while i < b.len() && b[i].is_ascii_digit() {
                exp = (exp * 10 + (b[i] - b'0') as i64).min(1_000_000_000);
                i += 1;
            }
            if i == start {
                return Err(invalid());
            }
            if eneg {
                exp = -exp;
            }
            if exp.abs() > 1000 * 2 {
                return Err(PgError::new("22003", "value overflows numeric format"));
            }
        }
        if i != b.len() {
            return Err(invalid());
        }
        let mut mag: Vec<u8> = digits.into_iter().rev().collect();
        let mut scale = frac - exp;
        if scale < 0 {
            mag = mag_shift(&norm(mag), (-scale) as usize);
            scale = 0;
        }
        Ok(Numeric::Fin(Dec::new(neg, mag, scale as u32)))
    }

    /// float8_numeric(): 15 significant digits, like "%.15g".
    pub fn from_f64(f: f64) -> Result<Numeric> {
        if f.is_nan() {
            return Ok(Numeric::NaN);
        }
        if f.is_infinite() {
            return Ok(if f > 0.0 { Numeric::PosInf } else { Numeric::NegInf });
        }
        let s = format!("{:.14e}", f);
        let (m, e) = s.split_once('e').unwrap();
        let m = if m.contains('.') { m.trim_end_matches('0').trim_end_matches('.') } else { m };
        Numeric::parse(&format!("{m}e{e}"))
    }

    /// float4_numeric(): 6 significant digits.
    pub fn from_f32(f: f64) -> Result<Numeric> {
        if !f.is_finite() {
            return Numeric::from_f64(f);
        }
        let s = format!("{:.5e}", f as f32);
        let (m, e) = s.split_once('e').unwrap();
        let m = if m.contains('.') { m.trim_end_matches('0').trim_end_matches('.') } else { m };
        Numeric::parse(&format!("{m}e{e}"))
    }

    pub fn to_f64(&self) -> f64 {
        match self {
            Numeric::NaN => f64::NAN,
            Numeric::PosInf => f64::INFINITY,
            Numeric::NegInf => f64::NEG_INFINITY,
            Numeric::Fin(d) => d.to_f64(),
        }
    }

    /// numeric -> integer: round half away from zero.
    pub fn to_i64(&self) -> Option<i64> {
        match self {
            Numeric::Fin(d) => d.round(0).to_i128().and_then(|v| i64::try_from(v).ok()),
            _ => None,
        }
    }

    pub fn is_nan(&self) -> bool {
        matches!(self, Numeric::NaN)
    }

    pub fn dec(&self) -> Option<&Dec> {
        match self {
            Numeric::Fin(d) => Some(d),
            _ => None,
        }
    }

    pub fn scale(&self) -> u32 {
        match self {
            Numeric::Fin(d) => d.scale,
            _ => 0,
        }
    }

    pub fn is_zero(&self) -> bool {
        matches!(self, Numeric::Fin(d) if d.is_zero())
    }

    pub fn is_negative(&self) -> bool {
        match self {
            Numeric::Fin(d) => d.neg,
            Numeric::NegInf => true,
            _ => false,
        }
    }

    /// Total order: NaN sorts above everything (and equals itself).
    pub fn cmp(&self, o: &Numeric) -> Ordering {
        use Numeric::*;
        let rank = |n: &Numeric| match n {
            NegInf => 0,
            Fin(_) => 1,
            PosInf => 2,
            NaN => 3,
        };
        match (self, o) {
            (Fin(a), Fin(b)) => a.cmp(b),
            _ => rank(self).cmp(&rank(o)),
        }
    }

    pub fn neg(&self) -> Numeric {
        match self {
            Numeric::NaN => Numeric::NaN,
            Numeric::PosInf => Numeric::NegInf,
            Numeric::NegInf => Numeric::PosInf,
            Numeric::Fin(d) => Numeric::Fin(d.neg()),
        }
    }

    pub fn abs(&self) -> Numeric {
        match self {
            Numeric::NegInf => Numeric::PosInf,
            Numeric::Fin(d) => Numeric::Fin(d.abs()),
            n => n.clone(),
        }
    }

    pub fn add(&self, o: &Numeric) -> Numeric {
        use Numeric::*;
        match (self, o) {
            (NaN, _) | (_, NaN) => NaN,
            (PosInf, NegInf) | (NegInf, PosInf) => NaN,
            (PosInf, _) | (_, PosInf) => PosInf,
            (NegInf, _) | (_, NegInf) => NegInf,
            (Fin(a), Fin(b)) => Fin(a.add(b)),
        }
    }

    pub fn sub(&self, o: &Numeric) -> Numeric {
        self.add(&o.neg())
    }

    pub fn mul(&self, o: &Numeric) -> Numeric {
        use Numeric::*;
        match (self, o) {
            (NaN, _) | (_, NaN) => NaN,
            (Fin(a), Fin(b)) => Fin(a.mul(b)),
            (a, b) => {
                if a.is_zero() || b.is_zero() {
                    NaN
                } else if a.is_negative() != b.is_negative() {
                    NegInf
                } else {
                    PosInf
                }
            }
        }
    }

    /// select_div_scale()
    pub fn div_scale(a: &Dec, b: &Dec) -> u32 {
        let (w1, f1) = a.nbase_weight();
        let (w2, f2) = b.nbase_weight();
        let mut qweight = w1 - w2;
        if f1 <= f2 {
            qweight -= 1;
        }
        let mut rscale = MIN_SIG_DIGITS - qweight * 4;
        rscale = rscale.max(a.scale as i64).max(b.scale as i64).max(0).min(MAX_DISPLAY_SCALE);
        rscale as u32
    }

    pub fn div(&self, o: &Numeric) -> Result<Numeric> {
        use Numeric::*;
        Ok(match (self, o) {
            (NaN, _) | (_, NaN) => NaN,
            (Fin(a), Fin(b)) => {
                if b.is_zero() {
                    return Err(div_by_zero());
                }
                let rs = Numeric::div_scale(a, b);
                Fin(a.div(b, rs, true))
            }
            (Fin(_), _) => Fin(Dec::zero(0)),
            (_, Fin(b)) => {
                if b.is_zero() {
                    return Err(div_by_zero());
                }
                if self.is_negative() != b.neg {
                    NegInf
                } else {
                    PosInf
                }
            }
            _ => NaN,
        })
    }

    /// Integer quotient (div()).
    pub fn div_trunc(&self, o: &Numeric) -> Result<Numeric> {
        match (self, o) {
            (Numeric::Fin(a), Numeric::Fin(b)) => {
                if b.is_zero() {
                    return Err(div_by_zero());
                }
                Ok(Numeric::Fin(a.div(b, 0, false)))
            }
            _ => Ok(Numeric::NaN),
        }
    }

    pub fn rem(&self, o: &Numeric) -> Result<Numeric> {
        match (self, o) {
            (Numeric::Fin(a), Numeric::Fin(b)) => {
                if b.is_zero() {
                    return Err(div_by_zero());
                }
                let q = a.div(b, 0, false);
                let r = a.sub(&q.mul(b));
                let s = a.scale.max(b.scale);
                Ok(Numeric::Fin(Dec::new(r.neg, r.mag_at(s.max(r.scale)), s.max(r.scale))))
            }
            _ => Ok(Numeric::NaN),
        }
    }

    pub fn round(&self, s: i64) -> Numeric {
        match self {
            Numeric::Fin(d) => Numeric::Fin(d.round(s)),
            n => n.clone(),
        }
    }

    pub fn trunc(&self, s: i64) -> Numeric {
        match self {
            Numeric::Fin(d) => Numeric::Fin(d.trunc(s)),
            n => n.clone(),
        }
    }

    pub fn floor(&self) -> Numeric {
        match self {
            Numeric::Fin(d) => Numeric::Fin(d.floor_ceil(false)),
            n => n.clone(),
        }
    }

    pub fn ceil(&self) -> Numeric {
        match self {
            Numeric::Fin(d) => Numeric::Fin(d.floor_ceil(true)),
            n => n.clone(),
        }
    }

    pub fn sign(&self) -> Numeric {
        match self {
            Numeric::NaN => Numeric::NaN,
            n if n.is_zero() => Numeric::zero(),
            n if n.is_negative() => Numeric::from_i64(-1),
            _ => Numeric::from_i64(1),
        }
    }

    /// Apply a numeric(p, s) type modifier.
    pub fn apply_typmod(&self, p: u16, s: u16) -> Result<Numeric> {
        match self {
            Numeric::Fin(d) => {
                let r = d.round(s as i64);
                let int_digits = match r.msd_exp() {
                    Some(e) if e >= 0 => e + 1,
                    _ => 0,
                };
                if int_digits > (p as i64 - s as i64) {
                    return Err(PgError::new("22003", "numeric field overflow").with_detail(format!(
                        "A field with precision {p}, scale {s} must round to an absolute value less than {}.",
                        if p == s { "1".to_string() } else { format!("10^{}", p - s) }
                    )));
                }
                Ok(Numeric::Fin(r))
            }
            Numeric::NaN => Ok(Numeric::NaN),
            _ => Err(PgError::new("22003", "numeric field overflow").with_detail(format!(
                "A field with precision {p}, scale {s} cannot hold an infinite value."
            ))),
        }
    }

    /// numeric ^ numeric (power_var).
    pub fn pow(&self, o: &Numeric) -> Result<Numeric> {
        let (Numeric::Fin(base), Numeric::Fin(exp)) = (self, o) else {
            if self.is_nan() || o.is_nan() {
                return Ok(Numeric::NaN);
            }
            return Ok(Numeric::NaN);
        };
        if base.is_zero() && exp.neg {
            return Err(PgError::new("2201F", "zero raised to a negative power is undefined"));
        }
        if exp.is_integer() {
            if let Some(e) = exp.to_i128().filter(|e| i32::try_from(*e).is_ok()) {
                return Ok(Numeric::Fin(pow_int(base, e as i64, exp.scale)?));
            }
        }
        if base.neg {
            return Err(PgError::new(
                "2201F",
                "a negative number raised to a non-integer power yields a complex result",
            ));
        }
        if base.is_zero() {
            return Ok(Numeric::Fin(Dec::zero(MIN_SIG_DIGITS as u32)));
        }
        let val = base.to_f64().ln() * exp.to_f64() * 0.434294481903252;
        if val > 1000.0 * 4.0 {
            return Err(PgError::new("22003", "value overflows numeric format"));
        }
        let rscale = (MIN_SIG_DIGITS - val as i64)
            .max(base.scale as i64)
            .max(exp.scale as i64)
            .max(0)
            .min(MAX_DISPLAY_SCALE) as u32;
        let extra = (val.abs() as u32) + 10;
        let ln = base.ln(rscale + extra + 10);
        let prod = ln.mul(exp).round((rscale + extra + 10) as i64);
        Ok(Numeric::Fin(prod.exp(rscale)))
    }

    /// sqrt(numeric)
    pub fn sqrt(&self) -> Result<Numeric> {
        match self {
            Numeric::NaN => Ok(Numeric::NaN),
            Numeric::PosInf => Ok(Numeric::PosInf),
            Numeric::NegInf => Err(PgError::new("2201F", "cannot take square root of a negative number")),
            Numeric::Fin(d) => {
                if d.neg {
                    return Err(PgError::new("2201F", "cannot take square root of a negative number"));
                }
                let (w, _) = d.nbase_weight();
                let sweight = (w + 1) * 4 / 2 - 1;
                let rscale = (MIN_SIG_DIGITS - sweight).max(d.scale as i64).max(0).min(MAX_DISPLAY_SCALE);
                Ok(Numeric::Fin(d.sqrt(rscale as u32)))
            }
        }
    }

    /// ln(numeric)
    pub fn ln(&self) -> Result<Numeric> {
        match self {
            Numeric::NaN => Ok(Numeric::NaN),
            Numeric::PosInf => Ok(Numeric::PosInf),
            Numeric::NegInf => Err(PgError::new("2201E", "cannot take logarithm of a negative number")),
            Numeric::Fin(d) => {
                check_log_arg(d)?;
                let rscale = (MIN_SIG_DIGITS - ln_dweight(d)).max(d.scale as i64).max(0).min(MAX_DISPLAY_SCALE);
                Ok(Numeric::Fin(d.ln(rscale as u32)))
            }
        }
    }

    /// log(base, num)
    pub fn log(base: &Numeric, num: &Numeric) -> Result<Numeric> {
        let (Numeric::Fin(b), Numeric::Fin(x)) = (base, num) else {
            return Ok(Numeric::NaN);
        };
        check_log_arg(b)?;
        check_log_arg(x)?;
        let rd = ln_dweight(x) - ln_dweight(b);
        let rscale = (MIN_SIG_DIGITS - rd).max(b.scale as i64).max(x.scale as i64).max(0).min(MAX_DISPLAY_SCALE) as u32;
        let work = rscale + 20;
        let lb = b.ln(work);
        if lb.is_zero() {
            return Err(div_by_zero());
        }
        let lx = x.ln(work);
        Ok(Numeric::Fin(lx.div(&lb, rscale, true)))
    }

    /// exp(numeric)
    pub fn exp(&self) -> Result<Numeric> {
        match self {
            Numeric::NaN => Ok(Numeric::NaN),
            Numeric::PosInf => Ok(Numeric::PosInf),
            Numeric::NegInf => Ok(Numeric::zero()),
            Numeric::Fin(d) => {
                let val = (d.to_f64() * 0.434294481903252).clamp(-2000.0, 2000.0);
                if val > 1500.0 {
                    return Err(PgError::new("22003", "value overflows numeric format"));
                }
                let rscale = (MIN_SIG_DIGITS - val as i64).max(d.scale as i64).max(0).min(MAX_DISPLAY_SCALE);
                Ok(Numeric::Fin(d.exp(rscale as u32)))
            }
        }
    }

    /// Base-10000 digits for the binary wire format: (weight, sign, dscale, digits).
    pub fn to_nbase(&self) -> (i16, u16, u16, Vec<i16>) {
        match self {
            Numeric::NaN => (0, 0xC000, 0, vec![]),
            Numeric::PosInf => (0, 0xD000, 0, vec![]),
            Numeric::NegInf => (0, 0xF000, 0, vec![]),
            Numeric::Fin(d) => {
                let Some(top) = d.msd_exp() else {
                    return (0, 0, d.scale as u16, vec![]);
                };
                let wtop = top.div_euclid(4);
                let low = -(d.scale as i64);
                let wlow = low.div_euclid(4);
                let mut digits = Vec::new();
                let mut w = wtop;
                while w >= wlow {
                    let mut v = 0i16;
                    for i in (0..4).rev() {
                        v = v * 10 + d.digit_at(4 * w + i) as i16;
                    }
                    digits.push(v);
                    w -= 1;
                }
                while digits.last() == Some(&0) {
                    digits.pop();
                }
                (wtop as i16, if d.neg { 0x4000 } else { 0 }, d.scale as u16, digits)
            }
        }
    }

    pub fn from_nbase(weight: i16, sign: u16, dscale: u16, digits: &[i16]) -> Result<Numeric> {
        match sign {
            0xC000 => return Ok(Numeric::NaN),
            0xD000 => return Ok(Numeric::PosInf),
            0xF000 => return Ok(Numeric::NegInf),
            0 | 0x4000 => {}
            _ => return Err(PgError::new("22P03", "invalid sign in external \"numeric\" value")),
        }
        let mut s = String::new();
        if sign == 0x4000 {
            s.push('-');
        }
        s.push('0');
        let mut text = String::new();
        for d in digits {
            text.push_str(&format!("{:04}", d));
        }
        // value = 0.text * 10^(4*(weight+1))
        let num = format!("{s}.{text}e{}", 4 * (weight as i64 + 1));
        let n = Numeric::parse(&num)?;
        Ok(match n {
            Numeric::Fin(d) => {
                let r = d.round(dscale as i64);
                Numeric::Fin(Dec::new(r.neg, r.mag_at(dscale as u32), dscale as u32))
            }
            n => n,
        })
    }
}

fn check_log_arg(d: &Dec) -> Result<()> {
    if d.is_zero() {
        return Err(PgError::new("2201E", "cannot take logarithm of zero"));
    }
    if d.neg {
        return Err(PgError::new("2201E", "cannot take logarithm of a negative number"));
    }
    Ok(())
}

/// estimate_ln_dweight()
fn ln_dweight(d: &Dec) -> i64 {
    if d.neg || d.is_zero() {
        return 0;
    }
    let lo = Dec::new(false, vec![9], 1);
    let hi = Dec::new(false, vec![1, 1], 1);
    if d.cmp(&lo) != Ordering::Less && d.cmp(&hi) != Ordering::Greater {
        let x = d.sub(&Dec::from_i64(1));
        x.msd_exp().unwrap_or(0)
    } else {
        let l = d.to_f64().ln();
        l.abs().log10() as i64
    }
}

/// power_var_int()
fn pow_int(base: &Dec, exp: i64, exp_dscale: u32) -> Result<Dec> {
    let f = if base.is_zero() { 0.0 } else { exp as f64 * base.abs().to_f64().log10() };
    if f > 4.0 * 1000.0 * 2.0 {
        return Err(PgError::new("22003", "value overflows numeric format"));
    }
    let rscale = (MIN_SIG_DIGITS - f as i64)
        .max(base.scale as i64)
        .max(exp_dscale as i64)
        .max(0)
        .min(MAX_DISPLAY_SCALE) as u32;
    if exp == 0 {
        return Ok(Dec::new(false, vec![1], 0).round(rscale as i64));
    }
    let n = exp.unsigned_abs();
    // exact power by squaring
    let mut result = Dec::from_i64(1);
    let mut b = base.clone();
    let mut k = n;
    while k > 0 {
        if k & 1 == 1 {
            result = result.mul(&b);
        }
        k >>= 1;
        if k > 0 {
            b = b.mul(&b);
        }
        if result.mag.len() > 200_000 {
            return Err(PgError::new("22003", "value overflows numeric format"));
        }
    }
    if exp < 0 {
        Ok(Dec::from_i64(1).div(&result, rscale, true))
    } else {
        Ok(result.round(rscale as i64))
    }
}

impl fmt::Display for Numeric {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Numeric::NaN => f.write_str("NaN"),
            Numeric::PosInf => f.write_str("Infinity"),
            Numeric::NegInf => f.write_str("-Infinity"),
            Numeric::Fin(d) => d.fmt(f),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn n(s: &str) -> Numeric {
        Numeric::parse(s).unwrap()
    }

    // The original digit-by-digit algorithms, as references for the i128
    // fast paths.
    fn ref_add(x: &Dec, o: &Dec) -> Dec {
        let s = x.scale.max(o.scale);
        let (a, b) = (x.mag_at(s), o.mag_at(s));
        if x.neg == o.neg {
            return Dec::new(x.neg, mag_add(&a, &b), s);
        }
        match mag_cmp(&a, &b) {
            Ordering::Equal => Dec::zero(s),
            Ordering::Greater => Dec::new(x.neg, mag_sub(&a, &b), s),
            Ordering::Less => Dec::new(o.neg, mag_sub(&b, &a), s),
        }
    }

    fn ref_cmp(x: &Dec, o: &Dec) -> Ordering {
        match (x.neg, o.neg) {
            (false, true) => return Ordering::Greater,
            (true, false) => return Ordering::Less,
            _ => {}
        }
        let s = x.scale.max(o.scale);
        let c = mag_cmp(&x.mag_at(s), &o.mag_at(s));
        if x.neg { c.reverse() } else { c }
    }

    fn ref_round(x: &Dec, s: i64, round: bool) -> Dec {
        let drop = x.scale as i64 - s;
        let out_scale = s.max(0) as u32;
        if drop <= 0 {
            return Dec::new(x.neg, x.mag_at(out_scale), out_scale);
        }
        let den = pow10(drop as usize);
        let (mut q, r) = mag_divmod(&x.mag, &den);
        if round && !r.is_empty() {
            let twice = mag_add(&r, &r);
            if mag_cmp(&twice, &den) != Ordering::Less {
                q = mag_add(&q, &[1]);
            }
        }
        let q = if s < 0 { mag_shift(&q, (-s) as usize) } else { q };
        Dec::new(x.neg, q, out_scale)
    }

    #[test]
    fn small_fast_paths_match_digit_algorithms() {
        let mut seed: u64 = 7;
        let mut rnd = |m: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % m
        };
        let mut vals = Vec::new();
        for _ in 0..400 {
            let digits = 1 + rnd(42) as usize;
            let mut mag: Vec<u8> = (0..digits).map(|_| rnd(10) as u8).collect();
            if rnd(4) == 0 {
                mag.iter_mut().for_each(|d| *d = 9);
            }
            vals.push(Dec::new(rnd(2) == 0, mag, rnd(12) as u32));
        }
        vals.push(Dec::zero(0));
        vals.push(Dec::zero(3));
        for (i, a) in vals.iter().enumerate() {
            for s in -3..14 {
                assert_eq!(a.round(s), ref_round(a, s, true), "round {a:?} {s}");
                assert_eq!(a.trunc(s), ref_round(a, s, false), "trunc {a:?} {s}");
            }
            for b in vals.iter().skip(i % 7).step_by(7) {
                assert_eq!(a.add(b), ref_add(a, b), "add {a:?} {b:?}");
                assert_eq!(a.cmp(b), ref_cmp(a, b), "cmp {a:?} {b:?}");
                assert_eq!(a.mul(b), Dec::new(a.neg != b.neg, mag_mul(&a.mag, &b.mag), a.scale + b.scale), "mul {a:?} {b:?}");
            }
        }
    }

    #[test]
    fn parse_and_print() {
        assert_eq!(n("1.50").to_string(), "1.50");
        assert_eq!(n("1e3").to_string(), "1000");
        assert_eq!(n("1.5e-3").to_string(), "0.0015");
        assert_eq!(n("-0.0").to_string(), "0.0");
        assert_eq!(n(".5").to_string(), "0.5");
        assert_eq!(n("12345678901234567890").to_string(), "12345678901234567890");
        assert!(Numeric::parse("abc").is_err());
    }

    #[test]
    fn arithmetic() {
        assert_eq!(n("0.1").add(&n("0.2")).to_string(), "0.3");
        assert_eq!(n("1").div(&n("3.0")).unwrap().to_string(), "0.33333333333333333333");
        assert_eq!(n("1").div(&n("7")).unwrap().to_string(), "0.14285714285714285714");
        assert_eq!(n("22").div(&n("7")).unwrap().mul(&n("7")).to_string(), "22.0000000000000003");
        assert_eq!(n("100000").div(&n("3")).unwrap().to_string(), "33333.333333333333");
        assert_eq!(n("7.0").div(&n("2")).unwrap().to_string(), "3.5000000000000000");
        assert_eq!(n("2").pow(&n("0.5")).unwrap().to_string(), "1.4142135623730950");
        assert_eq!(n("2.0").sqrt().unwrap().to_string(), "1.414213562373095");
        assert_eq!(n("5.5").rem(&n("2")).unwrap().to_string(), "1.5");
        assert_eq!(n("2.5").round(0).to_string(), "3");
        assert_eq!(n("-2.5").round(0).to_string(), "-3");
        assert_eq!(n("1234.5").round(-2).to_string(), "1200");
    }

    #[test]
    fn nbase_roundtrip() {
        for s in ["0", "1.5", "-12345.6789", "0.0001", "10000", "123456789.123456789"] {
            let v = n(s);
            let (w, sg, ds, d) = v.to_nbase();
            assert_eq!(Numeric::from_nbase(w, sg, ds, &d).unwrap().to_string(), v.to_string(), "{s}");
        }
    }
}
