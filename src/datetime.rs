//! Date/time support: `date`, `time`, `timestamp[tz]` and `interval`
//! (utils/adt/datetime.c, timestamp.c, formatting.c in PostgreSQL).
//!
//! Dates are days and timestamps microseconds since 2000-01-01 (the
//! PostgreSQL epoch); `time` is microseconds since midnight. The session
//! time zone is always UTC.

use crate::error::{PgError, Result};

pub const USECS_PER_SEC: i64 = 1_000_000;
pub const USECS_PER_MIN: i64 = 60 * USECS_PER_SEC;
pub const USECS_PER_HOUR: i64 = 3600 * USECS_PER_SEC;
pub const USECS_PER_DAY: i64 = 86_400 * USECS_PER_SEC;
/// Days from 1970-01-01 to 2000-01-01.
const EPOCH_SHIFT: i64 = 10957;

pub const DATE_INF: i64 = i32::MAX as i64;
pub const DATE_NEG_INF: i64 = i32::MIN as i64;
pub const TS_INF: i64 = i64::MAX;
pub const TS_NEG_INF: i64 = i64::MIN;

/// An interval: months and days are kept apart from the time part.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Interval {
    pub months: i32,
    pub days: i32,
    pub micros: i64,
}

impl Interval {
    /// Total order key (a month counts as 30 days, a day as 24 hours).
    pub fn key(&self) -> i128 {
        (self.months as i128 * 30 + self.days as i128) * USECS_PER_DAY as i128 + self.micros as i128
    }
    pub fn neg(&self) -> Interval {
        Interval { months: -self.months, days: -self.days, micros: -self.micros }
    }
    pub fn add(&self, o: &Interval) -> Result<Interval> {
        Ok(Interval {
            months: self.months.checked_add(o.months).ok_or_else(ts_range)?,
            days: self.days.checked_add(o.days).ok_or_else(ts_range)?,
            micros: self.micros.checked_add(o.micros).ok_or_else(ts_range)?,
        })
    }
    pub fn mul(&self, f: f64) -> Result<Interval> {
        let m = self.months as f64 * f;
        let d = self.days as f64 * f;
        let months = m.trunc();
        let mut days = d.trunc() + (m - months) * 30.0;
        let day_frac = days - days.trunc();
        days = days.trunc();
        let micros = (self.micros as f64 * f + (d - d.trunc() + day_frac) * USECS_PER_DAY as f64).round();
        if months.abs() > i32::MAX as f64 || days.abs() > i32::MAX as f64 {
            return Err(PgError::new("22008", "interval out of range"));
        }
        Ok(Interval { months: months as i32, days: days as i32, micros: micros as i64 })
    }
}

fn ts_range() -> PgError {
    PgError::new("22008", "timestamp out of range")
}

// ------------------------------------------------------------ calendar

/// Days since 1970-01-01 for a proleptic Gregorian date.
pub fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

pub fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

pub fn is_leap(y: i64) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
}

pub fn days_in_month(y: i64, m: i64) -> i64 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ => {
            if is_leap(y) {
                29
            } else {
                28
            }
        }
    }
}

/// PostgreSQL date (days since 2000-01-01) from y-m-d.
pub fn date_from_ymd(y: i64, m: i64, d: i64) -> Result<i64> {
    if !(1..=12).contains(&m) || d < 1 || d > days_in_month(y, m) {
        return Err(PgError::new("22008", format!("date/time field value out of range: \"{y:04}-{m:02}-{d:02}\"")));
    }
    if y == 0 || y.abs() > 5_874_897 {
        return Err(PgError::new("22008", "date out of range"));
    }
    // PostgreSQL has no year 0: year -1 is 1 BC
    let yy = if y < 0 { y + 1 } else { y };
    Ok(days_from_civil(yy, m, d) - EPOCH_SHIFT)
}

pub fn ymd_from_date(d: i64) -> (i64, i64, i64) {
    let (y, m, dd) = civil_from_days(d + EPOCH_SHIFT);
    (if y <= 0 { y - 1 } else { y }, m, dd)
}

/// Day of week, 0 = Sunday.
pub fn dow(date: i64) -> i64 {
    (date + 6).rem_euclid(7)
}

/// ISO year and week of a date.
pub fn iso_week(date: i64) -> (i64, i64) {
    let (y, _, _) = ymd_from_date(date);
    let wd = (dow(date) + 6) % 7; // Monday = 0
    // Thursday of this week decides the ISO year
    let thursday = date - wd + 3;
    let (ty, _, _) = ymd_from_date(thursday);
    let jan1 = date_from_ymd(ty, 1, 1).unwrap_or(0);
    let _ = y;
    (ty, (thursday - jan1) / 7 + 1)
}

pub fn doy(date: i64) -> i64 {
    let (y, _, _) = ymd_from_date(date);
    date - date_from_ymd(y, 1, 1).unwrap_or(0) + 1
}

// ------------------------------------------------------------ formatting

fn year_str(y: i64) -> String {
    if y <= 0 {
        format!("{:04} BC", 1 - y)
    } else {
        format!("{y:04}")
    }
}

pub fn format_date(d: i64) -> String {
    if d == DATE_INF {
        return "infinity".into();
    }
    if d == DATE_NEG_INF {
        return "-infinity".into();
    }
    let (y, m, dd) = ymd_from_date(d);
    if y <= 0 {
        format!("{:04}-{m:02}-{dd:02} BC", 1 - y)
    } else {
        format!("{y:04}-{m:02}-{dd:02}")
    }
}

pub fn format_time(t: i64) -> String {
    let h = t / USECS_PER_HOUR;
    let mi = (t / USECS_PER_MIN) % 60;
    let s = (t / USECS_PER_SEC) % 60;
    let us = t % USECS_PER_SEC;
    let mut out = format!("{h:02}:{mi:02}:{s:02}");
    if us != 0 {
        out.push_str(format!(".{us:06}").trim_end_matches('0'));
    }
    out
}

pub fn format_timestamp(ts: i64, tz: bool) -> String {
    if ts == TS_INF {
        return "infinity".into();
    }
    if ts == TS_NEG_INF {
        return "-infinity".into();
    }
    let days = ts.div_euclid(USECS_PER_DAY);
    let t = ts.rem_euclid(USECS_PER_DAY);
    let (y, m, d) = ymd_from_date(days);
    let mut out = if y <= 0 {
        format!("{:04}-{m:02}-{d:02} {} BC", 1 - y, format_time(t))
    } else {
        format!("{y:04}-{m:02}-{d:02} {}", format_time(t))
    };
    if tz {
        out.insert_str(out.find(" BC").unwrap_or(out.len()), "+00");
    }
    out
}

pub fn format_interval(iv: &Interval) -> String {
    let mut out = String::new();
    let mut is_zero = true;
    let mut is_before = false;
    let mut part = |out: &mut String, v: i64, unit: &str, is_zero: &mut bool, is_before: &mut bool| {
        if v == 0 {
            return;
        }
        if !*is_zero {
            out.push(' ');
        }
        if *is_before && v > 0 {
            out.push('+');
        }
        out.push_str(&format!("{v} {unit}{}", if v != 1 { "s" } else { "" }));
        *is_before = v < 0;
        *is_zero = false;
    };
    let years = (iv.months / 12) as i64;
    let mons = (iv.months % 12) as i64;
    part(&mut out, years, "year", &mut is_zero, &mut is_before);
    part(&mut out, mons, "mon", &mut is_zero, &mut is_before);
    part(&mut out, iv.days as i64, "day", &mut is_zero, &mut is_before);
    if iv.micros != 0 || is_zero {
        if !is_zero {
            out.push(' ');
        }
        let t = iv.micros;
        let neg = t < 0;
        if neg {
            out.push('-');
        } else if is_before {
            out.push('+');
        }
        let a = t.unsigned_abs() as i64;
        let h = a / USECS_PER_HOUR;
        let mi = (a / USECS_PER_MIN) % 60;
        let s = (a / USECS_PER_SEC) % 60;
        let us = a % USECS_PER_SEC;
        out.push_str(&format!("{h:02}:{mi:02}:{s:02}"));
        if us != 0 {
            out.push_str(format!(".{us:06}").trim_end_matches('0'));
        }
    }
    out
}

// ------------------------------------------------------------ parsing

fn bad_input(ty: &str, s: &str) -> PgError {
    PgError::new("22007", format!("invalid input syntax for type {ty}: \"{s}\""))
}

fn field_range(ty: &str, s: &str) -> PgError {
    PgError::new("22008", format!("date/time field value out of range: \"{s}\"")).with_hint(if ty.is_empty() { String::new() } else { String::new() })
}

const MONTHS: [&str; 12] = ["january", "february", "march", "april", "may", "june", "july", "august", "september", "october", "november", "december"];

fn month_from_name(w: &str) -> Option<i64> {
    let w = w.to_ascii_lowercase();
    if w.len() < 3 {
        return None;
    }
    MONTHS.iter().position(|m| m == &w || (w.len() == 3 && m.starts_with(&w)) || (w == "sept" && *m == "september")).map(|i| i as i64 + 1)
}

/// Parse a date. Accepts ISO (`2024-01-15`), `2024/01/15`, `20240115`,
/// `Jan 15, 2024`, `15 Jan 2024` and the special words.
pub fn parse_date(s: &str) -> Result<i64> {
    let t = s.trim();
    let lower = t.to_ascii_lowercase();
    match lower.as_str() {
        "infinity" | "+infinity" => return Ok(DATE_INF),
        "-infinity" => return Ok(DATE_NEG_INF),
        "epoch" => return Ok(-EPOCH_SHIFT),
        "today" | "now" => return Ok(today()),
        "tomorrow" => return Ok(today() + 1),
        "yesterday" => return Ok(today() - 1),
        _ => {}
    }
    // a timestamp is accepted too; the time part is dropped
    let (d, _) = parse_date_time_parts(t, "date")?;
    Ok(d)
}

pub fn today() -> i64 {
    now_micros().div_euclid(USECS_PER_DAY)
}

/// Microseconds since 2000-01-01 00:00:00 UTC.
pub fn now_micros() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    let d = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_micros() as i64).unwrap_or(0);
    d - EPOCH_SHIFT * USECS_PER_DAY
}

/// Split a date/time string into its date and time-of-day parts.
fn parse_date_time_parts(t: &str, ty: &str) -> Result<(i64, i64)> {
    let err = || bad_input(ty, t);
    // tokens split on whitespace / 'T'
    let mut date_tok: Option<String> = None;
    let mut time_tok: Option<String> = None;
    let mut words: Vec<String> = Vec::new();
    let mut tz_tok: Option<String> = None;
    let mut bc = false;
    let mut pm: Option<bool> = None;
    let norm = t.replace(',', " ");
    for raw in norm.split_whitespace() {
        let lower = raw.to_ascii_lowercase();
        if lower == "bc" {
            bc = true;
            continue;
        }
        if lower == "ad" {
            continue;
        }
        if lower == "am" || lower == "pm" {
            pm = Some(lower == "pm");
            continue;
        }
        // ISO "2024-01-15T10:30:00"
        let parts: Vec<&str> = if raw.len() > 10 && raw.as_bytes().get(10) == Some(&b'T') && raw.as_bytes()[0].is_ascii_digit() {
            vec![&raw[..10], &raw[11..]]
        } else {
            vec![raw]
        };
        for p in parts {
            if p.contains(':') {
                // time with optional zone: 10:30:00+02, 10:30:00Z
                let end = p.find(['+', 'Z', 'z']).or_else(|| p[1..].find('-').map(|i| i + 1));
                match end {
                    Some(e) if p[..e].contains(':') => {
                        time_tok = Some(p[..e].to_string());
                        tz_tok = Some(p[e..].to_string());
                    }
                    _ => time_tok = Some(p.to_string()),
                }
            } else if p.chars().next().is_some_and(|c| c.is_ascii_digit() || c == '-') && (p.contains('-') || p.contains('/') || p.contains('.') || p.len() == 8 || p.len() == 6) && date_tok.is_none() && !p.starts_with('+') {
                date_tok = Some(p.to_string());
            } else {
                words.push(p.to_string());
            }
        }
    }
    let _ = tz_tok;
    let (mut y, mut m, mut d);
    if let Some(dt) = &date_tok {
        let sep = if dt.contains('/') { '/' } else { '-' };
        let nums: Vec<&str> = if dt.contains('/') || dt[1..].contains('-') { dt.splitn(3, sep).collect() } else { vec![] };
        if nums.len() == 3 {
            let p: Vec<i64> = nums.iter().map(|x| x.parse::<i64>()).collect::<std::result::Result<_, _>>().map_err(|_| err())?;
            if nums[0].len() >= 3 || p[0] > 31 {
                (y, m, d) = (p[0], p[1], p[2]);
            } else {
                // MDY (the default DateStyle)
                (m, d, y) = (p[0], p[1], if nums[2].len() <= 2 { if p[2] < 70 { 2000 + p[2] } else { 1900 + p[2] } } else { p[2] });
            }
        } else if dt.len() == 8 && dt.bytes().all(|b| b.is_ascii_digit()) {
            y = dt[0..4].parse().map_err(|_| err())?;
            m = dt[4..6].parse().map_err(|_| err())?;
            d = dt[6..8].parse().map_err(|_| err())?;
        } else if dt.len() == 6 && dt.bytes().all(|b| b.is_ascii_digit()) {
            let yy: i64 = dt[0..2].parse().map_err(|_| err())?;
            y = if yy < 70 { 2000 + yy } else { 1900 + yy };
            m = dt[2..4].parse().map_err(|_| err())?;
            d = dt[4..6].parse().map_err(|_| err())?;
        } else {
            return Err(err());
        }
    } else if !words.is_empty() {
        // "Jan 15 2024", "15 January 2024", "January 15, 2024"
        let mut nums: Vec<i64> = Vec::new();
        let mut month = None;
        for w in &words {
            if let Some(mm) = month_from_name(w) {
                month = Some(mm);
            } else if let Ok(n) = w.parse::<i64>() {
                nums.push(n);
            } else {
                return Err(err());
            }
        }
        let Some(mm) = month else { return Err(err()) };
        m = mm;
        match nums.as_slice() {
            [a, b] if *a > 31 => (y, d) = (*a, *b),
            [a, b] => (d, y) = (*a, *b),
            _ => return Err(err()),
        }
    } else {
        return Err(err());
    }
    if bc {
        y = 1 - y;
    }
    let days = match date_from_ymd(y, m, d) {
        Ok(x) => x,
        Err(_) => {
            return Err(PgError::new("22008", format!("date/time field value out of range: \"{t}\"")));
        }
    };
    let mut time = 0;
    if let Some(tt) = time_tok {
        time = parse_time_only(&tt, ty, t)?;
        if let Some(p) = pm {
            let h = time / USECS_PER_HOUR;
            if !(1..=12).contains(&h) {
                return Err(field_range(ty, t));
            }
            time = time % USECS_PER_HOUR + ((h % 12) + if p { 12 } else { 0 }) * USECS_PER_HOUR;
        }
    }
    Ok((days, time))
}

fn parse_time_only(tt: &str, ty: &str, whole: &str) -> Result<i64> {
    let err = || bad_input(ty, whole);
    let parts: Vec<&str> = tt.split(':').collect();
    if parts.len() < 2 || parts.len() > 3 {
        return Err(err());
    }
    let h: i64 = parts[0].parse().map_err(|_| err())?;
    let mi: i64 = parts[1].parse().map_err(|_| err())?;
    let mut s = 0i64;
    let mut us = 0i64;
    if parts.len() == 3 {
        let (si, fr) = match parts[2].split_once('.') {
            Some((a, b)) => (a, Some(b)),
            None => (parts[2], None),
        };
        s = si.parse().map_err(|_| err())?;
        if let Some(f) = fr {
            if f.is_empty() || !f.bytes().all(|b| b.is_ascii_digit()) {
                return Err(err());
            }
            let mut f6 = f.to_string();
            let round_up = f6.len() > 6 && f6.as_bytes()[6] >= b'5';
            f6.truncate(6);
            while f6.len() < 6 {
                f6.push('0');
            }
            us = f6.parse().map_err(|_| err())?;
            if round_up {
                us += 1;
            }
        }
    }
    if mi > 59 || s > 60 || h > 24 || (h == 24 && (mi > 0 || s > 0 || us > 0)) {
        return Err(field_range(ty, whole));
    }
    Ok(h * USECS_PER_HOUR + mi * USECS_PER_MIN + s * USECS_PER_SEC + us)
}

/// A UTC offset in seconds from text like `+02`, `-05:30`, `Z`, `UTC`.
pub fn parse_tz_offset(z: &str) -> Option<i64> {
    let z = z.trim();
    let l = z.to_ascii_lowercase();
    match l.as_str() {
        "z" | "utc" | "gmt" | "zulu" | "ut" => return Some(0),
        "est" => return Some(-5 * 3600),
        "edt" => return Some(-4 * 3600),
        "cst" => return Some(-6 * 3600),
        "cdt" => return Some(-5 * 3600),
        "mst" => return Some(-7 * 3600),
        "mdt" => return Some(-6 * 3600),
        "pst" => return Some(-8 * 3600),
        "pdt" => return Some(-7 * 3600),
        "jst" => return Some(9 * 3600),
        "cet" => return Some(3600),
        "cest" => return Some(2 * 3600),
        _ => {}
    }
    let (sign, rest) = match z.as_bytes().first()? {
        b'+' => (1, &z[1..]),
        b'-' => (-1, &z[1..]),
        _ => return None,
    };
    let nums: Vec<&str> = rest.split(':').collect();
    let h: i64 = nums.first()?.parse().ok()?;
    let (h, m) = if nums.len() == 1 && nums[0].len() == 4 {
        (h / 100, h % 100)
    } else {
        (h, nums.get(1).map(|x| x.parse().ok()).unwrap_or(Some(0))?)
    };
    let s: i64 = nums.get(2).map(|x| x.parse().ok()).unwrap_or(Some(0))?;
    Some(sign * (h * 3600 + m * 60 + s))
}

/// Parse a timestamp; with `tz`, a zone offset in the text is applied.
pub fn parse_timestamp(s: &str, tz: bool) -> Result<i64> {
    let t = s.trim();
    let ty = if tz { "timestamp with time zone" } else { "timestamp" };
    match t.to_ascii_lowercase().as_str() {
        "infinity" | "+infinity" => return Ok(TS_INF),
        "-infinity" => return Ok(TS_NEG_INF),
        "epoch" => return Ok(-EPOCH_SHIFT * USECS_PER_DAY),
        "now" => return Ok(now_micros()),
        "today" => return Ok(today() * USECS_PER_DAY),
        "tomorrow" => return Ok((today() + 1) * USECS_PER_DAY),
        "yesterday" => return Ok((today() - 1) * USECS_PER_DAY),
        _ => {}
    }
    // zone suffix: find it before the generic parse
    let mut body = t.to_string();
    let mut offset = 0i64;
    if let Some(z) = split_zone(&body) {
        offset = z.1;
        body = z.0;
    }
    let (days, time) = parse_date_time_parts(&body, ty)?;
    let base = days.checked_mul(USECS_PER_DAY).and_then(|x| x.checked_add(time)).ok_or_else(ts_range)?;
    if tz {
        base.checked_sub(offset * USECS_PER_SEC).ok_or_else(ts_range)
    } else {
        Ok(base)
    }
}

/// Split a trailing zone designation (`+02:00`, `Z`, `UTC`, `PST`) off a timestamp string.
fn split_zone(t: &str) -> Option<(String, i64)> {
    let trimmed = t.trim_end();
    // last whitespace-separated word that is a zone
    if let Some((head, last)) = trimmed.rsplit_once(' ') {
        if !last.contains(':') && !last.starts_with(|c: char| c.is_ascii_digit()) || (last.starts_with(['+', '-']) && last.len() > 1) {
            if let Some(off) = parse_tz_offset(last) {
                if head.contains(':') || head.contains('-') {
                    return Some((head.to_string(), off));
                }
            }
        }
    }
    // attached to the time: 10:30:00+02, 10:30:00Z, 10:30:00-05:30
    if let Some(ci) = trimmed.rfind(':') {
        let tail = &trimmed[ci..];
        if let Some(zi) = tail.find(['+', 'Z', 'z']).or_else(|| tail.find('-')) {
            let zpos = ci + zi;
            let (head, z) = trimmed.split_at(zpos);
            if let Some(off) = parse_tz_offset(z) {
                return Some((head.to_string(), off));
            }
        }
    }
    // zone attached to hh:mm without seconds handled above; "+02" after "10:30:00" has no further ':'
    if let Some(zi) = trimmed.rfind(['+', 'Z', 'z']) {
        let head = &trimmed[..zi];
        if head.contains(':') && !head.ends_with(['-', ' ']) {
            if let Some(off) = parse_tz_offset(&trimmed[zi..]) {
                return Some((head.to_string(), off));
            }
        }
    }
    None
}

pub fn parse_time(s: &str) -> Result<i64> {
    let t = s.trim();
    match t.to_ascii_lowercase().as_str() {
        "now" | "allballs" => return Ok(now_micros().rem_euclid(USECS_PER_DAY)),
        _ => {}
    }
    let mut body = t.to_string();
    if let Some(z) = split_zone(&body) {
        body = z.0;
    }
    // "10:30" "10:30:15.5" "10:30 PM" "1030"
    let mut pm = None;
    let low = body.to_ascii_lowercase();
    let core = if let Some(x) = low.strip_suffix("pm") {
        pm = Some(true);
        x.trim().to_string()
    } else if let Some(x) = low.strip_suffix("am") {
        pm = Some(false);
        x.trim().to_string()
    } else {
        low.clone()
    };
    // a full timestamp is accepted too
    let core_s = if core.contains(':') && (core.contains(' ') || core.contains('T')) && core.contains('-') {
        let (_, tm) = parse_date_time_parts(&core, "time")?;
        return Ok(tm);
    } else {
        core
    };
    let mut v = parse_time_only(&core_s, "time", s)?;
    if let Some(p) = pm {
        let h = v / USECS_PER_HOUR;
        if !(1..=12).contains(&h) {
            return Err(field_range("time", s));
        }
        v = v % USECS_PER_HOUR + ((h % 12) + if p { 12 } else { 0 }) * USECS_PER_HOUR;
    }
    Ok(v)
}

pub fn parse_interval(s: &str) -> Result<Interval> {
    let err = || bad_input("interval", s);
    let t = s.trim();
    if t.is_empty() {
        return Err(err());
    }
    let mut lower = t.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix('@') {
        lower = rest.trim().to_string();
    }
    if lower.starts_with('p') && lower.len() > 1 {
        return parse_iso_interval(&lower).ok_or_else(err);
    }
    let ago = lower.ends_with(" ago") || lower == "ago";
    if ago {
        lower = lower[..lower.len() - 3].trim().to_string();
    }
    let mut iv = Interval::default();
    let toks: Vec<String> = split_interval_tokens(&lower);
    let mut i = 0;
    let mut sign_pending: Option<i64> = None;
    while i < toks.len() {
        let tk = &toks[i];
        if tk == "+" || tk == "-" {
            sign_pending = Some(if tk == "-" { -1 } else { 1 });
            i += 1;
            continue;
        }
        if tk.contains(':') {
            // [-]HH:MM[:SS[.ffffff]]
            let (neg, body) = match tk.strip_prefix('-') {
                Some(b) => (true, b),
                None => (false, tk.strip_prefix('+').unwrap_or(tk)),
            };
            let neg = neg ^ (sign_pending == Some(-1));
            let parts: Vec<&str> = body.split(':').collect();
            let h: i64 = parts[0].parse().map_err(|_| err())?;
            let mi: i64 = parts.get(1).ok_or_else(err)?.parse().map_err(|_| err())?;
            let mut micros = h * USECS_PER_HOUR + mi * USECS_PER_MIN;
            if let Some(sp) = parts.get(2) {
                micros += parse_seconds(sp).ok_or_else(err)?;
            }
            iv.micros = iv.micros.checked_add(if neg { -micros } else { micros }).ok_or_else(err)?;
            sign_pending = None;
            i += 1;
            continue;
        }
        // number [unit]
        let num: f64 = tk.parse().map_err(|_| err())?;
        let num = num * sign_pending.take().unwrap_or(1) as f64;
        let unit = toks.get(i + 1).filter(|u| u.chars().next().is_some_and(|c| c.is_ascii_alphabetic()));
        match unit {
            Some(u) => {
                add_interval_unit(&mut iv, num, u).ok_or_else(err)?;
                i += 2;
            }
            None => {
                // bare number: seconds
                iv.micros += (num * USECS_PER_SEC as f64).round() as i64;
                i += 1;
            }
        }
    }
    if ago {
        iv = iv.neg();
    }
    Ok(iv)
}

fn parse_seconds(s: &str) -> Option<i64> {
    let (si, fr) = match s.split_once('.') {
        Some((a, b)) => (a, Some(b)),
        None => (s, None),
    };
    let sec: i64 = si.parse().ok()?;
    let mut us = 0;
    if let Some(f) = fr {
        let mut f6 = f.to_string();
        f6.truncate(6);
        while f6.len() < 6 {
            f6.push('0');
        }
        us = f6.parse::<i64>().ok()?;
    }
    Some(sec * USECS_PER_SEC + us)
}

fn split_interval_tokens(s: &str) -> Vec<String> {
    // split on whitespace, and between a number and a unit ("1day")
    let mut out = Vec::new();
    for w in s.split_whitespace() {
        let b = w.as_bytes();
        let mut start = 0;
        let mut i = 0;
        while i < b.len() {
            let numeric = b[i].is_ascii_digit() || b[i] == b'.' || ((b[i] == b'-' || b[i] == b'+') && (i == 0 || b[i - 1] == b':' ) ) || b[i] == b':';
            let was_num = i > start && (b[i - 1].is_ascii_digit() || b[i - 1] == b'.' || b[i - 1] == b':');
            if !numeric && was_num && b[i].is_ascii_alphabetic() {
                out.push(w[start..i].to_string());
                start = i;
            } else if numeric && i > start && b[start].is_ascii_alphabetic() {
                out.push(w[start..i].to_string());
                start = i;
            }
            i += 1;
        }
        out.push(w[start..].to_string());
    }
    out.retain(|x| !x.is_empty());
    out
}

fn add_interval_unit(iv: &mut Interval, n: f64, unit: &str) -> Option<()> {
    let u = unit.trim_end_matches('s');
    let (months, days, micros): (f64, f64, f64) = match u {
        "microsecond" | "usec" | "us" | "microsec" => (0.0, 0.0, n),
        "millisecond" | "msec" | "ms" | "millisec" => (0.0, 0.0, n * 1000.0),
        "second" | "sec" | "s" => (0.0, 0.0, n * USECS_PER_SEC as f64),
        "minute" | "min" | "m" if !matches!(unit, "mons") => (0.0, 0.0, n * USECS_PER_MIN as f64),
        "hour" | "hr" | "h" => (0.0, 0.0, n * USECS_PER_HOUR as f64),
        "day" | "d" => (0.0, n, 0.0),
        "week" | "w" => (0.0, n * 7.0, 0.0),
        "mon" | "month" => (n, 0.0, 0.0),
        "year" | "yr" | "y" => (n * 12.0, 0.0, 0.0),
        "decade" | "dec" => (n * 120.0, 0.0, 0.0),
        "century" | "cent" | "c" => (n * 1200.0, 0.0, 0.0),
        "millennium" | "mil" | "millennia" => (n * 12000.0, 0.0, 0.0),
        _ => return None,
    };
    // fractional months/days spill into the smaller units (30 days / 24 hours)
    let m_whole = months.trunc();
    let d_extra = (months - m_whole) * 30.0;
    let d_total = days + d_extra;
    let d_whole = d_total.trunc();
    let us_extra = (d_total - d_whole) * USECS_PER_DAY as f64;
    iv.months = iv.months.checked_add(m_whole as i32)?;
    iv.days = iv.days.checked_add(d_whole as i32)?;
    iv.micros = iv.micros.checked_add((micros + us_extra).round() as i64)?;
    Some(())
}

fn parse_iso_interval(s: &str) -> Option<Interval> {
    // P1Y2M3DT4H5M6S
    let body = s.strip_prefix('p')?;
    let mut iv = Interval::default();
    let mut in_time = false;
    let mut num = String::new();
    for c in body.chars() {
        match c {
            't' => in_time = true,
            '0'..='9' | '.' | '-' | '+' => num.push(c),
            u => {
                let n: f64 = num.parse().ok()?;
                num.clear();
                let unit = match (u, in_time) {
                    ('y', false) => "year",
                    ('m', false) => "mon",
                    ('w', false) => "week",
                    ('d', false) => "day",
                    ('h', true) => "hour",
                    ('m', true) => "minute",
                    ('s', true) => "second",
                    _ => return None,
                };
                add_interval_unit(&mut iv, n, unit)?;
            }
        }
    }
    if !num.is_empty() {
        return None;
    }
    Some(iv)
}

// ------------------------------------------------------------ arithmetic

pub fn add_months(date: i64, months: i64) -> Result<i64> {
    let (y, m, d) = ymd_from_date(date);
    let ya = if y < 0 { y + 1 } else { y }; // astronomical year
    let total = ya * 12 + (m - 1) + months;
    let nya = total.div_euclid(12);
    let nm = total.rem_euclid(12) + 1;
    let dd = d.min(days_in_month(nya, nm));
    let ny = if nya <= 0 { nya - 1 } else { nya };
    date_from_ymd(ny, nm, dd)
}

/// timestamp + interval
pub fn ts_add_interval(ts: i64, iv: &Interval) -> Result<i64> {
    if ts == TS_INF || ts == TS_NEG_INF {
        return Ok(ts);
    }
    let mut days = ts.div_euclid(USECS_PER_DAY);
    let time = ts.rem_euclid(USECS_PER_DAY);
    if iv.months != 0 {
        days = add_months(days, iv.months as i64)?;
    }
    days += iv.days as i64;
    days.checked_mul(USECS_PER_DAY)
        .and_then(|x| x.checked_add(time))
        .and_then(|x| x.checked_add(iv.micros))
        .ok_or_else(ts_range)
}

/// timestamp - timestamp (days and time kept as one micros amount, like
/// `timestamp_mi`, but PostgreSQL splits whole days out).
pub fn ts_diff(a: i64, b: i64) -> Result<Interval> {
    let d = a.checked_sub(b).ok_or_else(ts_range)?;
    // timestamp subtraction yields days + time of day
    let days = d / USECS_PER_DAY;
    Ok(Interval { months: 0, days: days as i32, micros: d % USECS_PER_DAY })
}

/// age(a, b) in years/months/days (symbolic), like PostgreSQL's `timestamp_age`.
pub fn age(a: i64, b: i64) -> Result<Interval> {
    let (neg, a, b) = if a < b { (true, b, a) } else { (false, a, b) };
    let (ad, at) = (a.div_euclid(USECS_PER_DAY), a.rem_euclid(USECS_PER_DAY));
    let (bd, bt) = (b.div_euclid(USECS_PER_DAY), b.rem_euclid(USECS_PER_DAY));
    let (ay, am, adom) = ymd_from_date(ad);
    let (by, bm, bdom) = ymd_from_date(bd);
    let mut micros = at - bt;
    let mut days = adom - bdom;
    let mut months = am - bm;
    let mut years = ay - by;
    if micros < 0 {
        micros += USECS_PER_DAY;
        days -= 1;
    }
    if days < 0 {
        // borrow the days of the month before `a`'s month
        let (py, pm) = if am == 1 { (ay - 1, 12) } else { (ay, am - 1) };
        days += days_in_month(py, pm);
        months -= 1;
    }
    if months < 0 {
        months += 12;
        years -= 1;
    }
    let iv = Interval { months: (years * 12 + months) as i32, days: days as i32, micros };
    Ok(if neg { iv.neg() } else { iv })
}

pub fn date_trunc(field: &str, ts: i64) -> Result<i64> {
    if ts == TS_INF || ts == TS_NEG_INF {
        return Ok(ts);
    }
    let days = ts.div_euclid(USECS_PER_DAY);
    let time = ts.rem_euclid(USECS_PER_DAY);
    let (y, m, _) = ymd_from_date(days);
    let f = field.to_ascii_lowercase();
    let r = match f.as_str() {
        "microsecond" | "microseconds" => ts,
        "millisecond" | "milliseconds" => days * USECS_PER_DAY + time / 1000 * 1000,
        "second" | "seconds" => days * USECS_PER_DAY + time / USECS_PER_SEC * USECS_PER_SEC,
        "minute" | "minutes" => days * USECS_PER_DAY + time / USECS_PER_MIN * USECS_PER_MIN,
        "hour" | "hours" => days * USECS_PER_DAY + time / USECS_PER_HOUR * USECS_PER_HOUR,
        "day" | "days" => days * USECS_PER_DAY,
        "week" | "weeks" => (days - (dow(days) + 6) % 7) * USECS_PER_DAY,
        "month" | "months" => date_from_ymd(y, m, 1)? * USECS_PER_DAY,
        "quarter" | "quarters" => date_from_ymd(y, (m - 1) / 3 * 3 + 1, 1)? * USECS_PER_DAY,
        "year" | "years" => date_from_ymd(y, 1, 1)? * USECS_PER_DAY,
        "decade" | "decades" => date_from_ymd(y.div_euclid(10) * 10, 1, 1)? * USECS_PER_DAY,
        "century" | "centuries" => date_from_ymd((y - 1).div_euclid(100) * 100 + 1, 1, 1)? * USECS_PER_DAY,
        "millennium" | "millennia" => date_from_ymd((y - 1).div_euclid(1000) * 1000 + 1, 1, 1)? * USECS_PER_DAY,
        _ => {
            return Err(PgError::new("22023", format!("unit \"{field}\" not recognized for type timestamp")));
        }
    };
    Ok(r)
}

/// EXTRACT from a timestamp: (integer part scaled by 10^scale, scale).
pub fn extract_ts(field: &str, ts: i64, tz: bool) -> Result<(i128, u32)> {
    let f = field.to_ascii_lowercase();
    if ts == TS_INF || ts == TS_NEG_INF {
        return Err(PgError::new("0A000", "extract of infinite timestamp is not supported"));
    }
    let days = ts.div_euclid(USECS_PER_DAY);
    let time = ts.rem_euclid(USECS_PER_DAY);
    let (y, m, d) = ymd_from_date(days);
    let sec_us = (time % USECS_PER_MIN) as i128;
    Ok(match f.as_str() {
        "year" | "years" | "y" => (y as i128, 0),
        "month" | "months" | "mon" => (m as i128, 0),
        "day" | "days" | "d" => (d as i128, 0),
        "hour" | "hours" | "h" => ((time / USECS_PER_HOUR) as i128, 0),
        "minute" | "minutes" | "min" => (((time / USECS_PER_MIN) % 60) as i128, 0),
        "second" | "seconds" | "sec" | "s" => (sec_us, 6),
        "millisecond" | "milliseconds" | "ms" => (sec_us, 3),
        "microsecond" | "microseconds" | "us" => (sec_us, 0),
        "quarter" => (((m - 1) / 3 + 1) as i128, 0),
        "dow" => (dow(days) as i128, 0),
        "isodow" => (if dow(days) == 0 { 7 } else { dow(days) } as i128, 0),
        "doy" => (doy(days) as i128, 0),
        "week" => (iso_week(days).1 as i128, 0),
        "isoyear" => (iso_week(days).0 as i128, 0),
        "decade" => (y.div_euclid(10) as i128, 0),
        "century" => (if y > 0 { (y + 99) / 100 } else { -((-y) / 100 + 1) } as i128, 0),
        "millennium" => (if y > 0 { (y + 999) / 1000 } else { -((-y) / 1000 + 1) } as i128, 0),
        "julian" => ((days + 2451545) as i128 * USECS_PER_DAY as i128 + time as i128, 6),
        "epoch" => ((ts as i128) + EPOCH_SHIFT as i128 * USECS_PER_DAY as i128, 6),
        "timezone" | "timezone_hour" | "timezone_minute" if tz => (0, 0),
        _ => {
            return Err(PgError::new(
                "22023",
                format!("unit \"{field}\" not recognized for type {}", if tz { "timestamp with time zone" } else { "timestamp without time zone" }),
            ))
        }
    })
}

/// EXTRACT from an interval.
pub fn extract_interval(field: &str, iv: &Interval) -> Result<(i128, u32)> {
    let f = field.to_ascii_lowercase();
    let t = iv.micros;
    Ok(match f.as_str() {
        "year" | "years" => ((iv.months / 12) as i128, 0),
        "month" | "months" => ((iv.months % 12) as i128, 0),
        "day" | "days" => (iv.days as i128, 0),
        "hour" | "hours" => ((t / USECS_PER_HOUR) as i128, 0),
        "minute" | "minutes" => (((t / USECS_PER_MIN) % 60) as i128, 0),
        "second" | "seconds" => ((t % USECS_PER_MIN) as i128, 6),
        "millisecond" | "milliseconds" => ((t % USECS_PER_MIN) as i128, 3),
        "microsecond" | "microseconds" => ((t % USECS_PER_MIN) as i128, 0),
        "quarter" => ((iv.months % 12 / 3 + 1) as i128, 0),
        "decade" => ((iv.months / 120) as i128, 0),
        "century" => ((iv.months / 1200) as i128, 0),
        "millennium" => ((iv.months / 12000) as i128, 0),
        "epoch" => {
            // 365.25 days per year, 30 days per month
            let secs_us = (iv.months as i128 / 12) * 31_557_600 * 1_000_000 + (iv.months as i128 % 12) * 30 * 86400 * 1_000_000 + iv.days as i128 * 86400 * 1_000_000 + t as i128;
            (secs_us, 6)
        }
        _ => return Err(PgError::new("22023", format!("unit \"{field}\" not recognized for type interval"))),
    })
}

pub fn parse_tz_arg(z: &str) -> Result<i64> {
    parse_tz_offset(z).ok_or_else(|| PgError::new("22023", format!("time zone \"{z}\" not recognized")))
}

// ------------------------------------------------------------ to_char

/// `to_char(timestamp, format)` (a practical subset of formatting.c).
pub fn to_char_ts(ts: i64, fmt: &str) -> Result<String> {
    if ts == TS_INF || ts == TS_NEG_INF {
        return Ok(String::new());
    }
    let days = ts.div_euclid(USECS_PER_DAY);
    let time = ts.rem_euclid(USECS_PER_DAY);
    let (y, m, d) = ymd_from_date(days);
    let hh = time / USECS_PER_HOUR;
    let mi = (time / USECS_PER_MIN) % 60;
    let ss = (time / USECS_PER_SEC) % 60;
    let us = time % USECS_PER_SEC;
    let wd = dow(days);
    const DAYS: [&str; 7] = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];
    let mut out = String::new();
    let b: Vec<char> = fmt.chars().collect();
    let mut i = 0;
    let starts = |i: usize, p: &str| -> bool {
        let pc: Vec<char> = p.chars().collect();
        b.len() >= i + pc.len() && b[i..i + pc.len()].iter().zip(&pc).all(|(a, c)| a.eq_ignore_ascii_case(c))
    };
    let cased = |i: usize, upper: &str, title: &str, lower: &str, val_title: &str| -> String {
        let c = &b[i..i + upper.chars().count()].iter().collect::<String>();
        if *c == upper {
            val_title.to_uppercase()
        } else if *c == title {
            val_title.to_string()
        } else {
            let _ = lower;
            val_title.to_lowercase()
        }
    };
    let h12 = if hh % 12 == 0 { 12 } else { hh % 12 };
    while i < b.len() {
        if b[i] == '"' {
            i += 1;
            while i < b.len() && b[i] != '"' {
                out.push(b[i]);
                i += 1;
            }
            i += 1;
            continue;
        }
        let mut matched = true;
        if starts(i, "YYYY") {
            out.push_str(&format!("{:04}", y.abs()));
            i += 4;
        } else if starts(i, "YYY") {
            out.push_str(&format!("{:03}", y.rem_euclid(1000)));
            i += 3;
        } else if starts(i, "YY") {
            out.push_str(&format!("{:02}", y.rem_euclid(100)));
            i += 2;
        } else if starts(i, "Y") && !starts(i, "YY") {
            out.push_str(&format!("{}", y.rem_euclid(10)));
            i += 1;
        } else if starts(i, "IYYY") {
            out.push_str(&format!("{:04}", iso_week(days).0));
            i += 4;
        } else if starts(i, "MONTH") {
            let nm = MONTHS[(m - 1) as usize];
            let t = format!("{}{}", nm[..1].to_uppercase(), &nm[1..]);
            out.push_str(&format!("{:<9}", cased(i, "MONTH", "Month", "month", &t)));
            i += 5;
        } else if starts(i, "MON") {
            let nm = MONTHS[(m - 1) as usize];
            let t = format!("{}{}", nm[..1].to_uppercase(), &nm[1..3]);
            out.push_str(&cased(i, "MON", "Mon", "mon", &t));
            i += 3;
        } else if starts(i, "MM") {
            out.push_str(&format!("{m:02}"));
            i += 2;
        } else if starts(i, "DAY") {
            out.push_str(&format!("{:<9}", cased(i, "DAY", "Day", "day", DAYS[wd as usize])));
            i += 3;
        } else if starts(i, "DY") {
            out.push_str(&cased(i, "DY", "Dy", "dy", &DAYS[wd as usize][..3]));
            i += 2;
        } else if starts(i, "DDD") {
            out.push_str(&format!("{:03}", doy(days)));
            i += 3;
        } else if starts(i, "DD") {
            out.push_str(&format!("{d:02}"));
            i += 2;
        } else if starts(i, "D") {
            out.push_str(&format!("{}", wd + 1));
            i += 1;
        } else if starts(i, "HH24") {
            out.push_str(&format!("{hh:02}"));
            i += 4;
        } else if starts(i, "HH12") {
            out.push_str(&format!("{h12:02}"));
            i += 4;
        } else if starts(i, "HH") {
            out.push_str(&format!("{h12:02}"));
            i += 2;
        } else if starts(i, "MI") {
            out.push_str(&format!("{mi:02}"));
            i += 2;
        } else if starts(i, "SSSS") {
            out.push_str(&format!("{}", time / USECS_PER_SEC));
            i += 4;
        } else if starts(i, "SS") {
            out.push_str(&format!("{ss:02}"));
            i += 2;
        } else if starts(i, "MS") {
            out.push_str(&format!("{:03}", us / 1000));
            i += 2;
        } else if starts(i, "US") {
            out.push_str(&format!("{us:06}"));
            i += 2;
        } else if starts(i, "FF") && i + 2 < b.len() && b[i + 2].is_ascii_digit() {
            let n = b[i + 2].to_digit(10).unwrap() as usize;
            out.push_str(&format!("{us:06}")[..n.min(6)]);
            i += 3;
        } else if starts(i, "A.M.") || starts(i, "P.M.") {
            let s = if hh >= 12 { "P.M." } else { "A.M." };
            out.push_str(&if b[i].is_lowercase() { s.to_lowercase() } else { s.to_string() });
            i += 4;
        } else if starts(i, "AM") || starts(i, "PM") {
            let s = if hh >= 12 { "PM" } else { "AM" };
            out.push_str(&if b[i].is_lowercase() { s.to_lowercase() } else { s.to_string() });
            i += 2;
        } else if starts(i, "WW") {
            out.push_str(&format!("{:02}", (doy(days) - 1) / 7 + 1));
            i += 2;
        } else if starts(i, "IW") {
            out.push_str(&format!("{:02}", iso_week(days).1));
            i += 2;
        } else if starts(i, "W") {
            out.push_str(&format!("{}", (d - 1) / 7 + 1));
            i += 1;
        } else if starts(i, "Q") {
            out.push_str(&format!("{}", (m - 1) / 3 + 1));
            i += 1;
        } else if starts(i, "CC") {
            out.push_str(&format!("{:02}", (y + 99) / 100));
            i += 2;
        } else if starts(i, "J") {
            out.push_str(&format!("{}", days + 2451545));
            i += 1;
        } else if starts(i, "TZ") {
            out.push_str("UTC");
            i += 2;
        } else if starts(i, "OF") {
            out.push_str("+00");
            i += 2;
        } else if starts(i, "RM") {
            const RM: [&str; 12] = ["I", "II", "III", "IV", "V", "VI", "VII", "VIII", "IX", "X", "XI", "XII"];
            out.push_str(&format!("{:>4}", RM[(m - 1) as usize]));
            i += 2;
        } else {
            matched = false;
        }
        if !matched {
            if b[i] == '\\' && i + 1 < b.len() {
                out.push(b[i + 1]);
                i += 2;
            } else {
                out.push(b[i]);
                i += 1;
            }
        }
    }
    let _ = year_str;
    Ok(out)
}

/// make_interval-style helper used by `justify_*`.
pub fn justify_hours(iv: &Interval) -> Interval {
    let extra = iv.micros / USECS_PER_DAY;
    Interval { months: iv.months, days: iv.days + extra as i32, micros: iv.micros % USECS_PER_DAY }
}

pub fn justify_days(iv: &Interval) -> Interval {
    let extra = iv.days / 30;
    Interval { months: iv.months + extra, days: iv.days % 30, micros: iv.micros }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_roundtrip() {
        for s in ["2024-01-15", "1999-12-31", "2000-01-01", "2024-02-29"] {
            assert_eq!(format_date(parse_date(s).unwrap()), s);
        }
        assert_eq!(parse_date("2000-01-01").unwrap(), 0);
        assert!(parse_date("2023-02-29").is_err());
        assert_eq!(format_date(parse_date("Jan 15, 2024").unwrap()), "2024-01-15");
    }

    #[test]
    fn timestamps() {
        let t = parse_timestamp("2024-01-15 10:30:00.5", false).unwrap();
        assert_eq!(format_timestamp(t, false), "2024-01-15 10:30:00.5");
        let t = parse_timestamp("2024-01-15 10:30:00+02", true).unwrap();
        assert_eq!(format_timestamp(t, true), "2024-01-15 08:30:00+00");
    }

    #[test]
    fn intervals() {
        let iv = parse_interval("1 year 2 mons 3 days 04:05:06").unwrap();
        assert_eq!(format_interval(&iv), "1 year 2 mons 3 days 04:05:06");
        assert_eq!(format_interval(&parse_interval("1 day").unwrap()), "1 day");
        assert_eq!(format_interval(&parse_interval("-1 days 2 hours").unwrap()), "-1 days +02:00:00");
        assert_eq!(format_interval(&Interval::default()), "00:00:00");
        assert_eq!(format_interval(&parse_interval("90 minutes").unwrap()), "01:30:00");
    }

    #[test]
    fn months() {
        let d = date_from_ymd(2024, 1, 31).unwrap();
        assert_eq!(format_date(add_months(d, 1).unwrap()), "2024-02-29");
        assert_eq!(format_date(add_months(d, -2).unwrap()), "2023-11-30");
    }
}
