//! Scalar and set-returning functions for the newer types (date/time,
//! interval, bytea, json, arrays, regular expressions) and misc helpers.

use crate::datetime as dt;
use crate::error::{PgError, Result};
use crate::json::{self, Json};
use crate::numeric::Numeric;
use crate::plan::Row;
use crate::types::{DataType, Value};

fn num_scaled(v: i128, scale: u32) -> Value {
    Value::Numeric(Numeric::from_scaled(v, scale))
}

fn txt(v: &Value) -> String {
    v.to_text()
}

fn iv(v: &Value) -> dt::Interval {
    match v {
        Value::Interval(i) => *i,
        _ => dt::Interval::default(),
    }
}

fn int(v: &Value) -> i64 {
    v.as_i64().unwrap_or(0)
}

const MAX_ROWS: usize = 50_000_000;

pub fn set_returning(name: &str, a: &[Value]) -> Result<Vec<Row>> {
    let strict_null = a.iter().any(|v| v.is_null());
    match name {
        "generate_series" => {
            if strict_null {
                return Ok(vec![]);
            }
            let mut out = Vec::new();
            match (&a[0], &a[1]) {
                (Value::Int(s), Value::Int(e)) if !matches!(a.get(2), Some(Value::Interval(_))) => {
                    let step = a.get(2).map(int).unwrap_or(1);
                    if step == 0 {
                        return Err(PgError::new("22023", "step size cannot equal zero"));
                    }
                    let mut x = *s;
                    while (step > 0 && x <= *e) || (step < 0 && x >= *e) {
                        if out.len() >= MAX_ROWS {
                            return Err(PgError::new("54000", "generate_series result too large"));
                        }
                        out.push(vec![Value::Int(x)]);
                        match x.checked_add(step) {
                            Some(n) => x = n,
                            None => break,
                        }
                    }
                }
                (Value::Numeric(_), _) | (_, Value::Numeric(_)) => {
                    let s = crate::executor::to_numeric(&a[0])?;
                    let e = crate::executor::to_numeric(&a[1])?;
                    let step = match a.get(2) {
                        Some(v) => crate::executor::to_numeric(v)?,
                        None => Numeric::from_i64(1),
                    };
                    if step.is_zero() {
                        return Err(PgError::new("22023", "step size cannot equal zero"));
                    }
                    let neg = step.is_negative();
                    let mut x = s;
                    loop {
                        let c = x.cmp(&e);
                        if (!neg && c == std::cmp::Ordering::Greater) || (neg && c == std::cmp::Ordering::Less) {
                            break;
                        }
                        if out.len() >= MAX_ROWS {
                            return Err(PgError::new("54000", "generate_series result too large"));
                        }
                        out.push(vec![Value::Numeric(x.clone())]);
                        x = x.add(&step);
                    }
                }
                (Value::Int(s), Value::Int(e)) => {
                    // timestamp series with an interval step
                    let step = iv(&a[2]);
                    if step.key() == 0 {
                        return Err(PgError::new("22023", "step size cannot equal zero"));
                    }
                    let mut x = *s;
                    let fwd = step.key() > 0;
                    while (fwd && x <= *e) || (!fwd && x >= *e) {
                        if out.len() >= MAX_ROWS {
                            return Err(PgError::new("54000", "generate_series result too large"));
                        }
                        out.push(vec![Value::Int(x)]);
                        x = dt::ts_add_interval(x, &step)?;
                    }
                }
                _ => return Err(PgError::new("42883", "function generate_series does not exist")),
            }
            Ok(out)
        }
        "generate_subscripts" => {
            if strict_null {
                return Ok(vec![]);
            }
            let Value::Array(items) = &a[0] else { return Ok(vec![]) };
            Ok((1..=items.len() as i64).map(|i| vec![Value::Int(i)]).collect())
        }
        "unnest" => {
            fn flat(v: &Value, out: &mut Vec<Row>) {
                match v {
                    Value::Array(items) => items.iter().for_each(|x| flat(x, out)),
                    x => out.push(vec![x.clone()]),
                }
            }
            let mut out = Vec::new();
            if !strict_null {
                flat(&a[0], &mut out);
            }
            Ok(out)
        }
        "string_to_table" => {
            if a[0].is_null() {
                return Ok(vec![]);
            }
            let s = txt(&a[0]);
            let parts: Vec<Value> = if a[1].is_null() {
                s.chars().map(|c| Value::Text(c.to_string())).collect()
            } else {
                let d = txt(&a[1]);
                if d.is_empty() { vec![Value::Text(s)] } else { s.split(d.as_str()).map(|p| Value::Text(p.to_string())).collect() }
            };
            Ok(parts.into_iter().map(|v| vec![v]).collect())
        }
        "regexp_split_to_table" => {
            if strict_null {
                return Ok(vec![]);
            }
            let flags = a.get(2).map(txt).unwrap_or_default();
            Ok(regexp_split(&txt(&a[0]), &txt(&a[1]), &flags)?.into_iter().map(|p| vec![Value::Text(p)]).collect())
        }
        "json_array_elements" | "jsonb_array_elements" | "json_array_elements_text" | "jsonb_array_elements_text" => {
            if strict_null {
                return Ok(vec![]);
            }
            let j = json::parse(&txt(&a[0]))?;
            let Json::Arr(items) = j else {
                return Err(PgError::new("22023", "cannot extract elements from a non-array"));
            };
            let jb = name.starts_with("jsonb");
            let as_text = name.ends_with("_text");
            Ok(items
                .into_iter()
                .map(|x| {
                    vec![if as_text {
                        x.as_text().map(Value::Text).unwrap_or(Value::Null)
                    } else {
                        Value::Text(if jb { x.to_jsonb_text() } else { x.to_compact() })
                    }]
                })
                .collect())
        }
        "json_each" | "jsonb_each" | "json_each_text" | "jsonb_each_text" => {
            if strict_null {
                return Ok(vec![]);
            }
            let j = json::parse(&txt(&a[0]))?;
            let Json::Obj(o) = j else {
                return Err(PgError::new("22023", "cannot call json_each on a non-object"));
            };
            let jb = name.starts_with("jsonb");
            let as_text = name.ends_with("_text");
            Ok(o
                .into_iter()
                .map(|(k, x)| {
                    vec![
                        Value::Text(k),
                        if as_text {
                            x.as_text().map(Value::Text).unwrap_or(Value::Null)
                        } else {
                            Value::Text(if jb { x.to_jsonb_text() } else { x.to_compact() })
                        },
                    ]
                })
                .collect())
        }
        _ => Err(PgError::new("42883", format!("function {name} does not exist"))),
    }
}

fn regexp_split(s: &str, pat: &str, flags: &str) -> Result<Vec<String>> {
    let re = crate::regex::Regex::new(pat, flags.contains('i'))?;
    let cs: Vec<char> = s.chars().collect();
    let mut out = Vec::new();
    let mut last = 0;
    let mut pos = 0;
    while pos <= cs.len() {
        match re.find_at(&cs, pos) {
            Some(c) => {
                let (a, b) = c[0].unwrap();
                if b == a {
                    // empty match: split between characters
                    if a >= cs.len() {
                        break;
                    }
                    out.push(cs[last..a + 1].iter().collect());
                    last = a + 1;
                    pos = a + 1;
                    continue;
                }
                out.push(cs[last..a].iter().collect());
                last = b;
                pos = b;
            }
            None => break,
        }
    }
    out.push(cs[last..].iter().collect());
    Ok(out)
}

fn to_ts(v: &Value) -> i64 {
    int(v)
}

fn extract_value(field: &str, src: &Value, from: &str) -> Result<Value> {
    let (v, scale) = match from {
        "interval" => dt::extract_interval(field, &iv(src))?,
        "date" => {
            let d = int(src);
            if d == dt::DATE_INF || d == dt::DATE_NEG_INF {
                return Ok(Value::Null);
            }
            dt::extract_ts(field, d * dt::USECS_PER_DAY, false)?
        }
        "time" => {
            let f = field.to_ascii_lowercase();
            let t = int(src);
            match f.as_str() {
                "hour" => ((t / dt::USECS_PER_HOUR) as i128, 0),
                "minute" => (((t / dt::USECS_PER_MIN) % 60) as i128, 0),
                "second" => ((t % dt::USECS_PER_MIN) as i128, 6),
                "milliseconds" | "millisecond" => ((t % dt::USECS_PER_MIN) as i128, 3),
                "microseconds" | "microsecond" => ((t % dt::USECS_PER_MIN) as i128, 0),
                "epoch" => (t as i128, 6),
                _ => return Err(PgError::new("22023", format!("unit \"{field}\" not recognized for type time without time zone"))),
            }
        }
        other => dt::extract_ts(field, to_ts(src), other == "timestamptz")?,
    };
    Ok(num_scaled(v, scale))
}

fn parse_json_arg(v: &Value) -> Result<Json> {
    json::parse(&v.to_text())
}

fn json_out(j: &Json, jsonb: bool) -> Value {
    Value::Text(if jsonb { j.clone().normalize().to_jsonb_text() } else { j.to_compact() })
}

fn path_arg(v: &Value) -> Vec<String> {
    match v {
        Value::Array(items) => items.iter().map(|x| x.to_text()).collect(),
        other => crate::arrays::parse_literal(&other.to_text())
            .map(|i| match i {
                crate::arrays::Item::List(l) => l.into_iter().filter_map(|x| if let crate::arrays::Item::Elem(Some(s)) = x { Some(s) } else { None }).collect(),
                _ => vec![],
            })
            .unwrap_or_default(),
    }
}

/// Convert a SQL value to JSON (to_json / json_build_*).
fn to_json_value(v: &Value, ty: &str) -> Json {
    match v {
        Value::Null => Json::Null,
        Value::Bool(b) => Json::Bool(*b),
        Value::Int(i) if ty == "int" => Json::Num(Numeric::from_i64(*i)),
        Value::Float(f) => Numeric::from_f64(*f).map(Json::Num).unwrap_or_else(|_| Json::Str(v.to_text())),
        Value::Numeric(n) => Json::Num(n.clone()),
        Value::Array(items) => Json::Arr(items.iter().map(|x| to_json_value(x, ty)).collect()),
        Value::Text(s) if ty == "json" => json::parse(s).unwrap_or(Json::Str(s.clone())),
        other => Json::Str(other.to_text()),
    }
}

/// Call a function implemented here. `None` = not one of ours.
pub fn call(name: &str, a: &[Value], ty: DataType) -> Option<Result<Value>> {
    // internal helpers that deal with NULL themselves
    match name {
        "__array_ctor__" => return Some(Ok(Value::Array(a.to_vec()))),
        "__bytea_cat__" => {
            return Some(Ok(match (&a[0], &a[1]) {
                (Value::Bytes(x), Value::Bytes(y)) => Value::Bytes([x.as_slice(), y.as_slice()].concat()),
                _ => Value::Null,
            }))
        }
        "__bytea_len__" => {
            return Some(Ok(match &a[0] {
                Value::Bytes(x) => Value::Int(x.len() as i64),
                _ => Value::Null,
            }))
        }
        "__array_cat__" => {
            return Some(Ok(match (&a[0], &a[1]) {
                (Value::Null, x) | (x, Value::Null) if !matches!(x, Value::Array(_)) => Value::Array(vec![Value::Null]),
                (Value::Null, x) | (x, Value::Null) => x.clone(),
                (Value::Array(x), Value::Array(y)) => Value::Array(x.iter().chain(y).cloned().collect()),
                (Value::Array(x), e) => Value::Array(x.iter().cloned().chain([e.clone()]).collect()),
                (e, Value::Array(y)) => Value::Array([e.clone()].into_iter().chain(y.iter().cloned()).collect()),
                _ => Value::Null,
            }))
        }
        "__array_append__" => {
            return Some(Ok(match &a[0] {
                Value::Array(x) => Value::Array(x.iter().cloned().chain([a[1].clone()]).collect()),
                Value::Null => Value::Array(vec![a[1].clone()]),
                _ => Value::Null,
            }))
        }
        "__array_prepend__" => {
            return Some(Ok(match &a[1] {
                Value::Array(x) => Value::Array([a[0].clone()].into_iter().chain(x.iter().cloned()).collect()),
                Value::Null => Value::Array(vec![a[0].clone()]),
                _ => Value::Null,
            }))
        }
        "__row__" => {
            // record output: (1,"a b",)
            let mut out = String::from("(");
            for (i, v) in a.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                if v.is_null() {
                    continue;
                }
                let s = v.to_text();
                if s.is_empty() || s.chars().any(|c| matches!(c, ',' | '(' | ')' | '"' | '\\') || c.is_whitespace()) {
                    out.push('"');
                    out.push_str(&s.replace('\\', "\\\\").replace('"', "\"\""));
                    out.push('"');
                } else {
                    out.push_str(&s);
                }
            }
            out.push(')');
            return Some(Ok(Value::Text(out)));
        }
        "now" | "current_timestamp" | "transaction_timestamp" | "statement_timestamp" | "clock_timestamp" => {
            return Some(Ok(Value::Int(dt::now_micros())))
        }
        "localtimestamp" => return Some(Ok(Value::Int(dt::now_micros()))),
        "current_date" => return Some(Ok(Value::Int(dt::today()))),
        "current_time" | "localtime" => return Some(Ok(Value::Int(dt::now_micros().rem_euclid(dt::USECS_PER_DAY)))),
        "timeofday" => return Some(Ok(Value::Text(dt::format_timestamp(dt::now_micros(), true)))),
        _ => {}
    }
    if is_internal(name) || is_ext(name) {
        // strict: NULL in, NULL out (except a few handled above)
        let nullable = matches!(name, "json_build_array" | "json_build_object" | "jsonb_build_array" | "jsonb_build_object" | "array_to_string" | "array_position" | "array_remove" | "array_replace" | "format" | "__jsonb_set__");
        if !nullable && a.iter().any(|v| v.is_null()) {
            return Some(Ok(Value::Null));
        }
        return Some(call_strict(name, a, ty));
    }
    None
}

fn is_internal(name: &str) -> bool {
    ["__cast_", "__date_", "__ts_", "__time_", "__iv_", "__at_", "__extract_", "__datepart_", "__to_char_", "__regex_", "__array_contain", "__array_overlap", "__array_subscript", "__array_slice", "__any_array", "__all_array", "__json", "__jsonb"]
        .iter()
        .any(|p| name.starts_with(p))
}

fn is_ext(name: &str) -> bool {
    matches!(
        name,
        "date_trunc" | "date_part" | "extract" | "age" | "make_date" | "make_time" | "make_timestamp" | "make_interval" | "to_char" | "to_date" | "to_timestamp"
            | "justify_hours" | "justify_days" | "justify_interval" | "isfinite" | "date" | "regexp_replace" | "regexp_match" | "regexp_matches" | "regexp_split_to_array"
            | "regexp_count" | "regexp_like" | "format" | "array_length" | "array_dims" | "array_upper" | "array_lower" | "cardinality" | "array_to_string" | "string_to_array"
            | "array_position" | "array_positions" | "array_remove" | "array_replace" | "array_cat" | "array_append" | "array_prepend" | "array_fill"
            | "json_build_object" | "jsonb_build_object" | "json_build_array" | "jsonb_build_array" | "to_json" | "to_jsonb" | "json_typeof" | "jsonb_typeof"
            | "json_array_length" | "jsonb_array_length" | "jsonb_set" | "jsonb_pretty" | "json_extract_path" | "jsonb_extract_path" | "json_extract_path_text"
            | "jsonb_extract_path_text" | "json_object_keys" | "jsonb_object_keys" | "jsonb_strip_nulls" | "json_strip_nulls" | "row_to_json" | "jsonb_insert"
            | "encode" | "decode" | "bit_length" | "overlay" | "lpad_" | "sha256" | "sha224" | "gcd" | "lcm" | "factorial" | "trim_scale" | "min_scale" | "scale"
            | "unnest_" | "to_number" | "initcap_" | "quote_nullable" | "left_" | "right_" | "pg_sleep" | "set_config" | "current_setting" | "pg_backend_pid"
            | "txid_current" | "pg_get_userbyid" | "obj_description" | "col_description" | "pg_table_is_visible" | "format_type" | "pg_encoding_to_char" | "pg_get_expr" | "has_table_privilege"
            | "has_schema_privilege" | "pg_relation_is_publishable" | "pg_relation_size" | "pg_total_relation_size" | "pg_table_size" | "pg_indexes_size" | "pg_get_statisticsobjdef_columns" | "pg_size_pretty" | "pg_get_viewdef" | "pg_get_indexdef" | "pg_get_constraintdef" | "to_regclass"
            | "char_length_" | "get_byte" | "set_byte" | "length_" | "bytea_length" | "uuid_generate_v4" | "num_nonnulls" | "num_nulls" | "ceil_" | "trunc_" | "sinh" | "cosh" | "tanh"
            | "asin" | "acos" | "atan" | "cot" | "float8_" | "bool_" | "width_bucket" | "pg_typeof_" | "starts_with_" | "string_agg_" | "sum_"
    )
}

fn interval_scalar(f: f64) -> Value {
    Value::Float(f)
}

fn call_strict(name: &str, a: &[Value], ty: DataType) -> Result<Value> {
    let s = |i: usize| a[i].to_text();
    Ok(match name {
        // ---- casts between date/time kinds (from-type known at plan time)
        n if n.starts_with("__cast_") => {
            let body = n.trim_start_matches("__cast_").trim_end_matches("__");
            let (from, to) = body.split_once('_').unwrap_or((body, ""));
            cast_dt(&a[0], from, to)?
        }
        "__date_add_int__" => {
            let d = int(&a[0]);
            if d == dt::DATE_INF || d == dt::DATE_NEG_INF { a[0].clone() } else { Value::Int(d.checked_add(int(&a[1])).ok_or_else(|| PgError::new("22008", "date out of range"))?) }
        }
        "__date_sub_int__" => Value::Int(int(&a[0]) - int(&a[1])),
        "__date_diff__" => Value::Int(int(&a[0]) - int(&a[1])),
        "__ts_add_iv__" => Value::Int(dt::ts_add_interval(int(&a[0]), &iv(&a[1]))?),
        "__ts_sub_iv__" => Value::Int(dt::ts_add_interval(int(&a[0]), &iv(&a[1]).neg())?),
        "__ts_diff__" => Value::Interval(dt::ts_diff(int(&a[0]), int(&a[1]))?),
        "__time_add_iv__" => Value::Int((int(&a[0]) + iv(&a[1]).micros).rem_euclid(dt::USECS_PER_DAY)),
        "__time_sub_iv__" => Value::Int((int(&a[0]) - iv(&a[1]).micros).rem_euclid(dt::USECS_PER_DAY)),
        "__time_diff__" => Value::Interval(dt::Interval { months: 0, days: 0, micros: int(&a[0]) - int(&a[1]) }),
        "__date_add_time__" => Value::Int(int(&a[0]) * dt::USECS_PER_DAY + int(&a[1])),
        "__iv_add__" => Value::Interval(iv(&a[0]).add(&iv(&a[1]))?),
        "__iv_sub__" => Value::Interval(iv(&a[0]).add(&iv(&a[1]).neg())?),
        "__iv_mul__" => Value::Interval(iv(&a[0]).mul(a[1].as_f64().unwrap_or(0.0))?),
        "__iv_div__" => {
            let d = a[1].as_f64().unwrap_or(0.0);
            if d == 0.0 {
                return Err(PgError::new("22012", "division by zero"));
            }
            Value::Interval(iv(&a[0]).mul(1.0 / d)?)
        }
        "__iv_neg__" => Value::Interval(iv(&a[0]).neg()),
        "__at_time_zone__" => {
            // a[0] = timestamp(tz) micros, a[1] = zone text; ty decides direction
            let off = dt::parse_tz_arg(&s(1))? * dt::USECS_PER_SEC;
            Value::Int(if ty == DataType::Timestamp { int(&a[0]) + off } else { int(&a[0]) - off })
        }
        "date_trunc" => {
            let src = &a[1];
            Value::Int(dt::date_trunc(&s(0), int(src))?)
        }
        "__date_trunc_iv__" => Value::Interval(iv(&a[1])),
        n if n.starts_with("__extract_") => {
            let from = n.trim_start_matches("__extract_").trim_end_matches("__");
            extract_value(&s(0), &a[1], from)?
        }
        n if n.starts_with("__datepart_") => {
            let from = n.trim_start_matches("__datepart_").trim_end_matches("__");
            match extract_value(&s(0), &a[1], from)? {
                Value::Numeric(nu) => Value::Float(nu.to_f64()),
                v => v,
            }
        }
        "age" => {
            if a.len() == 2 {
                Value::Interval(dt::age(int(&a[0]), int(&a[1]))?)
            } else {
                Value::Interval(dt::age(dt::today() * dt::USECS_PER_DAY, int(&a[0]))?)
            }
        }
        "make_date" => Value::Int(dt::date_from_ymd(int(&a[0]), int(&a[1]), int(&a[2]))?),
        "make_time" => Value::Int(int(&a[0]) * dt::USECS_PER_HOUR + int(&a[1]) * dt::USECS_PER_MIN + (a[2].as_f64().unwrap_or(0.0) * 1e6).round() as i64),
        "make_timestamp" => Value::Int(
            dt::date_from_ymd(int(&a[0]), int(&a[1]), int(&a[2]))? * dt::USECS_PER_DAY
                + int(&a[3]) * dt::USECS_PER_HOUR
                + int(&a[4]) * dt::USECS_PER_MIN
                + (a[5].as_f64().unwrap_or(0.0) * 1e6).round() as i64,
        ),
        "make_interval" => {
            let g = |i: usize| a.get(i).map(|v| v.as_f64().unwrap_or(0.0)).unwrap_or(0.0);
            Value::Interval(dt::Interval {
                months: (g(0) * 12.0 + g(1)) as i32,
                days: (g(2) * 7.0 + g(3)) as i32,
                micros: ((g(4) * 3600.0 + g(5) * 60.0 + g(6)) * 1e6).round() as i64,
            })
        }
        "justify_hours" => Value::Interval(dt::justify_hours(&iv(&a[0]))),
        "justify_days" => Value::Interval(dt::justify_days(&iv(&a[0]))),
        "justify_interval" => Value::Interval(dt::justify_days(&dt::justify_hours(&iv(&a[0])))),
        "isfinite" => Value::Bool(int(&a[0]) != dt::TS_INF && int(&a[0]) != dt::TS_NEG_INF),
        "__to_char_ts__" => Value::Text(dt::to_char_ts(int(&a[0]), &s(1))?),
        "__to_char_date__" => Value::Text(dt::to_char_ts(int(&a[0]) * dt::USECS_PER_DAY, &s(1))?),
        "to_char" => Value::Text(to_char_num(&a[0], &s(1))?),
        "to_date" => {
            let t = parse_with_format(&s(0), &s(1))?;
            Value::Int(t.div_euclid(dt::USECS_PER_DAY))
        }
        "to_timestamp" => {
            if a.len() == 1 {
                let secs = a[0].as_f64().unwrap_or(0.0);
                Value::Int((secs * 1e6).round() as i64 - 946_684_800 * 1_000_000)
            } else {
                Value::Int(parse_with_format(&s(0), &s(1))?)
            }
        }
        // ---- regular expressions
        "__regex_match__" | "__regex_imatch__" | "__regex_nmatch__" | "__regex_inmatch__" => {
            let ci = name.contains('i');
            let re = crate::regex::Regex::new(&s(1), ci)?;
            let m = re.is_match(&s(0));
            Value::Bool(if name.contains('n') { !m } else { m })
        }
        "regexp_like" => {
            let re = crate::regex::Regex::new(&s(1), a.get(2).is_some_and(|f| f.to_text().contains('i')))?;
            Value::Bool(re.is_match(&s(0)))
        }
        "regexp_count" => {
            let re = crate::regex::Regex::new(&s(1), false)?;
            let cs: Vec<char> = s(0).chars().collect();
            let (mut pos, mut n) = (0, 0);
            while let Some(c) = re.find_at(&cs, pos) {
                let (x, y) = c[0].unwrap();
                n += 1;
                pos = if y == x { y + 1 } else { y };
                if pos > cs.len() {
                    break;
                }
            }
            Value::Int(n)
        }
        "regexp_replace" => {
            let flags = a.get(3).map(|v| v.to_text()).unwrap_or_default();
            let re = crate::regex::Regex::new(&s(1), flags.contains('i'))?;
            let global = flags.contains('g');
            let cs: Vec<char> = s(0).chars().collect();
            let mut out = String::new();
            let mut pos = 0;
            let mut last = 0;
            while pos <= cs.len() {
                let Some(c) = re.find_at(&cs, pos) else { break };
                let (x, y) = c[0].unwrap();
                out.extend(&cs[last..x]);
                out.push_str(&crate::regex::expand_replacement(&s(2), &cs, &c));
                last = y;
                if y == x {
                    if x < cs.len() {
                        out.push(cs[x]);
                    }
                    last = x + 1;
                    pos = x + 1;
                } else {
                    pos = y;
                }
                if !global {
                    break;
                }
            }
            if last < cs.len() {
                out.extend(&cs[last..]);
            }
            Value::Text(out)
        }
        "regexp_match" | "regexp_matches" => {
            let flags = a.get(2).map(|v| v.to_text()).unwrap_or_default();
            let re = crate::regex::Regex::new(&s(1), flags.contains('i'))?;
            let cs: Vec<char> = s(0).chars().collect();
            match re.find_at(&cs, 0) {
                None => Value::Null,
                Some(c) => {
                    let start = if re.ngroups() == 0 { 0 } else { 1 };
                    Value::Array(
                        c[start..]
                            .iter()
                            .map(|g| g.map(|(x, y)| Value::Text(cs[x..y].iter().collect())).unwrap_or(Value::Null))
                            .collect(),
                    )
                }
            }
        }
        "regexp_split_to_array" => Value::Array(regexp_split(&s(0), &s(1), &a.get(2).map(|v| v.to_text()).unwrap_or_default())?.into_iter().map(Value::Text).collect()),
        "__regex_substr__" => {
            let re = crate::regex::Regex::new(&s(1), false)?;
            let cs: Vec<char> = s(0).chars().collect();
            match re.find_at(&cs, 0) {
                None => Value::Null,
                Some(c) => {
                    let g = if re.ngroups() > 0 { c[1] } else { c[0] };
                    g.map(|(x, y)| Value::Text(cs[x..y].iter().collect())).unwrap_or(Value::Null)
                }
            }
        }
        // ---- text
        "format" => {
            let Some(f) = a.first() else { return Ok(Value::Null) };
            if f.is_null() {
                return Ok(Value::Null);
            }
            Value::Text(format_fn(&f.to_text(), &a[1..])?)
        }
        "overlay" => {
            let t: Vec<char> = s(0).chars().collect();
            let n: Vec<char> = s(1).chars().collect();
            let from = (int(&a[2]) - 1).max(0) as usize;
            let len = a.get(3).map(int).unwrap_or(n.len() as i64).max(0) as usize;
            let mut out: String = t[..from.min(t.len())].iter().collect();
            out.extend(&n);
            if from + len < t.len() {
                out.extend(&t[from + len..]);
            }
            Value::Text(out)
        }
        "bit_length" => Value::Int(s(0).len() as i64 * 8),
        "quote_nullable" => Value::Text(format!("'{}'", s(0).replace('\'', "''"))),
        "encode" => {
            let Value::Bytes(b) = &a[0] else { return Err(PgError::new("42883", "encode requires bytea")) };
            match s(1).as_str() {
                "hex" => Value::Text(b.iter().map(|x| format!("{x:02x}")).collect()),
                "base64" => Value::Text(b64_encode(b)),
                "escape" => Value::Text(b.iter().map(|&x| if x == b'\\' { "\\\\".to_string() } else if (32..127).contains(&x) { (x as char).to_string() } else { format!("\\{x:03o}") }).collect()),
                f => return Err(PgError::new("22023", format!("unrecognized encoding: \"{f}\""))),
            }
        }
        "decode" => match s(1).as_str() {
            "hex" => Value::Bytes(crate::types::parse_bytea(&format!("\\x{}", s(0)))?),
            "base64" => Value::Bytes(b64_decode(&s(0))?),
            "escape" => Value::Bytes(crate::types::parse_bytea(&s(0))?),
            f => return Err(PgError::new("22023", format!("unrecognized encoding: \"{f}\""))),
        },
        "sha256" => match &a[0] {
            Value::Bytes(b) => Value::Bytes(crate::sha256::sha256(b).to_vec()),
            v => Value::Bytes(crate::sha256::sha256(v.to_text().as_bytes()).to_vec()),
        },
        "get_byte" => match &a[0] {
            Value::Bytes(b) => Value::Int(*b.get(int(&a[1]) as usize).ok_or_else(|| PgError::new("2202E", "index out of range"))? as i64),
            _ => Value::Null,
        },
        "gcd" | "lcm" => {
            let (mut x, mut y) = (int(&a[0]).abs(), int(&a[1]).abs());
            let (ox, oy) = (x, y);
            while y != 0 {
                (x, y) = (y, x % y);
            }
            Value::Int(if name == "gcd" { x } else if x == 0 { 0 } else { ox / x * oy })
        }
        "factorial" => {
            let n = int(&a[0]);
            if n < 0 {
                return Err(PgError::new("2201F", "factorial of a negative number is undefined"));
            }
            let mut r = Numeric::from_i64(1);
            for i in 2..=n {
                r = r.mul(&Numeric::from_i64(i));
            }
            Value::Numeric(r)
        }
        "sinh" => Value::Float(a[0].as_f64().unwrap_or(0.0).sinh()),
        "cosh" => Value::Float(a[0].as_f64().unwrap_or(0.0).cosh()),
        "tanh" => Value::Float(a[0].as_f64().unwrap_or(0.0).tanh()),
        "asin" => Value::Float(a[0].as_f64().unwrap_or(0.0).asin()),
        "acos" => Value::Float(a[0].as_f64().unwrap_or(0.0).acos()),
        "atan" => Value::Float(a[0].as_f64().unwrap_or(0.0).atan()),
        "cot" => Value::Float(1.0 / a[0].as_f64().unwrap_or(0.0).tan()),
        "num_nonnulls" => Value::Int(a.iter().filter(|v| !v.is_null()).count() as i64),
        "num_nulls" => Value::Int(a.iter().filter(|v| v.is_null()).count() as i64),
        "width_bucket" => {
            let (x, lo, hi, n) = (a[0].as_f64().unwrap_or(0.0), a[1].as_f64().unwrap_or(0.0), a[2].as_f64().unwrap_or(0.0), int(&a[3]));
            Value::Int(if x < lo { 0 } else if x >= hi { n + 1 } else { ((x - lo) / (hi - lo) * n as f64) as i64 + 1 })
        }
        "pg_sleep" => Value::Null,
        "set_config" => a[1].clone(),
        "current_setting" => Value::Text(match s(0).to_lowercase().as_str() {
            "timezone" => "UTC".into(),
            "server_version" => "16.0".into(),
            "search_path" => "\"$user\", public".into(),
            _ => String::new(),
        }),
        "pg_backend_pid" => Value::Int(std::process::id() as i64),
        "txid_current" => Value::Int(1),
        "pg_size_pretty" => {
            let n = int(&a[0]);
            Value::Text(if n < 10240 { format!("{n} bytes") } else if n < 10240 * 1024 { format!("{} kB", (n + 512) / 1024) } else if n < 10240 * 1024 * 1024 { format!("{} MB", (n + 524288) / 1048576) } else { format!("{} GB", (n + 536870912) / 1073741824) })
        }
        "pg_get_userbyid" => Value::Text("postgres".into()),
        "pg_get_expr" => match &a[0] {
            Value::Text(s) => Value::Text(s.clone()),
            _ => Value::Null,
        },
        "pg_get_indexdef" => match crate::catalog_views::lookup_def(int(&a[0])) {
            Some(d) => Value::Text(d),
            None => Value::Null,
        },
        "pg_get_constraintdef" => match crate::catalog_views::lookup_def(int(&a[0])) {
            Some(d) => Value::Text(d),
            None => Value::Null,
        },
        "obj_description" | "col_description" | "pg_get_viewdef" | "to_regclass" => Value::Null,
        "pg_table_is_visible" | "has_table_privilege" | "has_schema_privilege" => Value::Bool(true),
        "pg_relation_size" | "pg_total_relation_size" | "pg_table_size" | "pg_indexes_size" => Value::Int(0),
        "pg_get_statisticsobjdef_columns" => Value::Null,
        "pg_relation_is_publishable" => Value::Bool(false),
        "pg_encoding_to_char" => Value::Text("UTF8".into()),
        "format_type" => Value::Text(crate::catalog_views::format_type(int(&a[0]), a.get(1).map(int).unwrap_or(-1))),
        "__format_type_old__" => Value::Text(match int(&a[0]) {
            16 => "boolean",
            20 => "bigint",
            21 => "smallint",
            23 => "integer",
            25 => "text",
            700 => "real",
            701 => "double precision",
            1042 => "character",
            1043 => "character varying",
            1082 => "date",
            1114 => "timestamp without time zone",
            1184 => "timestamp with time zone",
            1186 => "interval",
            1700 => "numeric",
            2950 => "uuid",
            114 => "json",
            3802 => "jsonb",
            17 => "bytea",
            _ => "unknown",
        }
        .into()),
        "__interval_float__" => interval_scalar(0.0),
        // ---- arrays
        "array_length" | "array_upper" | "array_lower" | "cardinality" | "array_dims" => {
            let Value::Array(items) = &a[0] else { return Ok(Value::Null) };
            fn count(v: &[Value]) -> i64 {
                v.iter().map(|x| if let Value::Array(i) = x { count(i) } else { 1 }).sum()
            }
            match name {
                "cardinality" => Value::Int(count(items)),
                "array_dims" => Value::Text(if items.is_empty() { return Ok(Value::Null) } else {
                    let mut d = String::new();
                    let mut cur: &[Value] = items;
                    loop {
                        d.push_str(&format!("[1:{}]", cur.len()));
                        match cur.first() {
                            Some(Value::Array(i)) => cur = i,
                            _ => break,
                        }
                    }
                    d
                }),
                "array_lower" => Value::Int(if items.is_empty() { return Ok(Value::Null) } else { 1 }),
                _ => {
                    let dim = a.get(1).map(int).unwrap_or(1);
                    let mut cur: &[Value] = items;
                    for _ in 1..dim {
                        match cur.first() {
                            Some(Value::Array(i)) => cur = i,
                            _ => return Ok(Value::Null),
                        }
                    }
                    if cur.is_empty() { Value::Null } else { Value::Int(cur.len() as i64) }
                }
            }
        }
        "array_to_string" => {
            let Value::Array(items) = &a[0] else { return Ok(Value::Null) };
            if a[1].is_null() {
                return Ok(Value::Null);
            }
            let sep = s(1);
            let nul = a.get(2).filter(|v| !v.is_null()).map(|v| v.to_text());
            fn flat(v: &[Value], out: &mut Vec<Value>) {
                for x in v {
                    match x {
                        Value::Array(i) => flat(i, out),
                        o => out.push(o.clone()),
                    }
                }
            }
            let mut f = Vec::new();
            flat(items, &mut f);
            let parts: Vec<String> = f.iter().filter_map(|v| if v.is_null() { nul.clone() } else { Some(v.to_text()) }).collect();
            Value::Text(parts.join(&sep))
        }
        "string_to_array" => {
            if a[0].is_null() {
                return Ok(Value::Null);
            }
            let t = s(0);
            let nul = a.get(2).filter(|v| !v.is_null()).map(|v| v.to_text());
            let parts: Vec<String> = if a[1].is_null() {
                t.chars().map(|c| c.to_string()).collect()
            } else {
                let d = s(1);
                if t.is_empty() { vec![] } else if d.is_empty() { vec![t] } else { t.split(d.as_str()).map(|x| x.to_string()).collect() }
            };
            Value::Array(parts.into_iter().map(|p| if Some(&p) == nul.as_ref() { Value::Null } else { Value::Text(p) }).collect())
        }
        "array_position" | "array_positions" => {
            let Value::Array(items) = &a[0] else { return Ok(Value::Null) };
            let pos: Vec<i64> = items
                .iter()
                .enumerate()
                .filter(|(_, v)| if a[1].is_null() { v.is_null() } else { !v.is_null() && v.sql_cmp(&a[1]).ok().flatten() == Some(std::cmp::Ordering::Equal) })
                .map(|(i, _)| i as i64 + 1)
                .collect();
            if name == "array_positions" {
                Value::Array(pos.into_iter().map(Value::Int).collect())
            } else {
                pos.first().map(|p| Value::Int(*p)).unwrap_or(Value::Null)
            }
        }
        "array_remove" | "array_replace" => {
            let Value::Array(items) = &a[0] else { return Ok(Value::Null) };
            let eq = |v: &Value| if a[1].is_null() { v.is_null() } else { !v.is_null() && v.sql_cmp(&a[1]).ok().flatten() == Some(std::cmp::Ordering::Equal) };
            if name == "array_remove" {
                Value::Array(items.iter().filter(|v| !eq(v)).cloned().collect())
            } else {
                Value::Array(items.iter().map(|v| if eq(v) { a[2].clone() } else { v.clone() }).collect())
            }
        }
        "array_cat" => return call("__array_cat__", a, ty).unwrap(),
        "array_append" => return call("__array_append__", a, ty).unwrap(),
        "array_prepend" => return call("__array_prepend__", a, ty).unwrap(),
        "array_fill" => {
            let n = match &a[1] {
                Value::Array(d) => d.first().map(int).unwrap_or(0),
                v => int(v),
            };
            Value::Array(vec![a[0].clone(); n.max(0) as usize])
        }
        "__array_contains__" | "__array_contained__" | "__array_overlap__" => {
            let (Value::Array(x), Value::Array(y)) = (&a[0], &a[1]) else { return Ok(Value::Null) };
            fn flat(v: &[Value], out: &mut Vec<Value>) {
                for e in v {
                    match e {
                        Value::Array(i) => flat(i, out),
                        o => out.push(o.clone()),
                    }
                }
            }
            let (mut fx, mut fy) = (Vec::new(), Vec::new());
            flat(x, &mut fx);
            flat(y, &mut fy);
            let has = |h: &[Value], n: &Value| h.iter().any(|v| !v.is_null() && !n.is_null() && v.sql_cmp(n).ok().flatten() == Some(std::cmp::Ordering::Equal));
            Value::Bool(match name {
                "__array_contains__" => fy.iter().all(|n| has(&fx, n)),
                "__array_contained__" => fx.iter().all(|n| has(&fy, n)),
                _ => fx.iter().any(|n| has(&fy, n)),
            })
        }
        "__array_subscript__" => {
            let mut cur = &a[0];
            for i in &a[1..] {
                let Value::Array(items) = cur else { return Ok(Value::Null) };
                let k = int(i);
                if k < 1 || k as usize > items.len() {
                    return Ok(Value::Null);
                }
                cur = &items[k as usize - 1];
            }
            cur.clone()
        }
        "__array_slice__" => {
            let Value::Array(items) = &a[0] else { return Ok(Value::Null) };
            let lo = (int(&a[1]).max(1) - 1) as usize;
            let hi = (int(&a[2]).max(0) as usize).min(items.len());
            Value::Array(if lo < hi { items[lo..hi].to_vec() } else { vec![] })
        }
        "__any_array__" | "__all_array__" => {
            // a[0] op ANY(a[1]); the operator name is carried in a[2]
            let Value::Array(items) = &a[1] else { return Ok(Value::Null) };
            let op = a[2].to_text();
            let all = name == "__all_array__";
            let mut saw_null = false;
            for it in items {
                if it.is_null() || a[0].is_null() {
                    saw_null = true;
                    continue;
                }
                let o = a[0].sql_cmp(it)?.unwrap_or(std::cmp::Ordering::Equal);
                let hit = match op.as_str() {
                    "=" => o.is_eq(),
                    "<>" | "!=" => o.is_ne(),
                    "<" => o.is_lt(),
                    "<=" => o.is_le(),
                    ">" => o.is_gt(),
                    _ => o.is_ge(),
                };
                if hit && !all {
                    return Ok(Value::Bool(true));
                }
                if !hit && all {
                    return Ok(Value::Bool(false));
                }
            }
            if saw_null { Value::Null } else { Value::Bool(all) }
        }
        // ---- json
        "__json_get__" | "__jsonb_get__" | "__json_get_text__" => {
            let j = parse_json_arg(&a[0])?;
            let r = match &a[1] {
                Value::Int(i) => j.get_index(*i).cloned(),
                k => j.get_key(&k.to_text()).cloned(),
            };
            match r {
                None => Value::Null,
                Some(x) if name == "__json_get_text__" => x.as_text().map(Value::Text).unwrap_or(Value::Null),
                Some(x) => json_out(&x, name == "__jsonb_get__"),
            }
        }
        "__json_path__" | "__jsonb_path__" | "__json_path_text__" => {
            let j = parse_json_arg(&a[0])?;
            match j.path(&path_arg(&a[1])) {
                None => Value::Null,
                Some(x) if name == "__json_path_text__" => x.as_text().map(Value::Text).unwrap_or(Value::Null),
                Some(x) => json_out(x, name == "__jsonb_path__"),
            }
        }
        "__jsonb_contains__" => Value::Bool(parse_json_arg(&a[0])?.contains(&parse_json_arg(&a[1])?)),
        "__jsonb_contained__" => Value::Bool(parse_json_arg(&a[1])?.contains(&parse_json_arg(&a[0])?)),
        "__jsonb_has_key__" => Value::Bool(parse_json_arg(&a[0])?.has_key(&s(1))),
        "__jsonb_has_any__" | "__jsonb_has_all__" => {
            let j = parse_json_arg(&a[0])?;
            let keys = path_arg(&a[1]);
            Value::Bool(if name == "__jsonb_has_any__" { keys.iter().any(|k| j.has_key(k)) } else { keys.iter().all(|k| j.has_key(k)) })
        }
        "__jsonb_concat__" => json_out(&parse_json_arg(&a[0])?.concat(&parse_json_arg(&a[1])?), true),
        "__jsonb_delete__" => {
            let j = parse_json_arg(&a[0])?;
            json_out(&match &a[1] {
                Value::Int(i) => j.delete_index(*i),
                k => j.delete_key(&k.to_text()),
            }, true)
        }
        "json_typeof" | "jsonb_typeof" => Value::Text(parse_json_arg(&a[0])?.type_name().into()),
        "json_array_length" | "jsonb_array_length" => match parse_json_arg(&a[0])? {
            Json::Arr(x) => Value::Int(x.len() as i64),
            _ => return Err(PgError::new("22023", "cannot get array length of a non-array")),
        },
        "jsonb_pretty" => {
            fn pretty(j: &Json, ind: usize, out: &mut String) {
                let pad = "    ".repeat(ind + 1);
                match j {
                    Json::Arr(v) if !v.is_empty() => {
                        out.push_str("[\n");
                        for (i, x) in v.iter().enumerate() {
                            out.push_str(&pad);
                            pretty(x, ind + 1, out);
                            out.push_str(if i + 1 < v.len() { ",\n" } else { "\n" });
                        }
                        out.push_str(&"    ".repeat(ind));
                        out.push(']');
                    }
                    Json::Obj(v) if !v.is_empty() => {
                        out.push_str("{\n");
                        for (i, (k, x)) in v.iter().enumerate() {
                            out.push_str(&pad);
                            json::escape(k, out);
                            out.push_str(": ");
                            pretty(x, ind + 1, out);
                            out.push_str(if i + 1 < v.len() { ",\n" } else { "\n" });
                        }
                        out.push_str(&"    ".repeat(ind));
                        out.push('}');
                    }
                    x => out.push_str(&x.to_jsonb_text()),
                }
            }
            let mut o = String::new();
            pretty(&parse_json_arg(&a[0])?, 0, &mut o);
            Value::Text(o)
        }
        "json_extract_path" | "jsonb_extract_path" | "json_extract_path_text" | "jsonb_extract_path_text" => {
            let j = parse_json_arg(&a[0])?;
            let path: Vec<String> = a[1..].iter().map(|v| v.to_text()).collect();
            match j.path(&path) {
                None => Value::Null,
                Some(x) if name.ends_with("_text") => x.as_text().map(Value::Text).unwrap_or(Value::Null),
                Some(x) => json_out(x, name.starts_with("jsonb")),
            }
        }
        "jsonb_set" | "jsonb_insert" => {
            let j = parse_json_arg(&a[0])?;
            let path = path_arg(&a[1]);
            let nv = parse_json_arg(&a[2])?;
            let create = a.get(3).map(|v| v.as_bool().ok().flatten().unwrap_or(true)).unwrap_or(name == "jsonb_set");
            fn set(j: &Json, path: &[String], nv: &Json, create: bool) -> Json {
                let Some((k, rest)) = path.split_first() else { return nv.clone() };
                match j {
                    Json::Obj(o) => {
                        let mut v = o.clone();
                        if let Some(e) = v.iter_mut().find(|e| &e.0 == k) {
                            e.1 = set(&e.1, rest, nv, create);
                        } else if create && rest.is_empty() {
                            v.push((k.clone(), nv.clone()));
                        }
                        Json::Obj(v)
                    }
                    Json::Arr(arr) => {
                        let mut v = arr.clone();
                        if let Ok(i) = k.parse::<i64>() {
                            let n = v.len() as i64;
                            let i = if i < 0 { n + i } else { i };
                            if i >= 0 && i < n {
                                v[i as usize] = set(&v[i as usize], rest, nv, create);
                            } else if create && rest.is_empty() {
                                v.push(nv.clone());
                            }
                        }
                        Json::Arr(v)
                    }
                    x => x.clone(),
                }
            }
            json_out(&set(&j, &path, &nv, create), true)
        }
        "jsonb_strip_nulls" | "json_strip_nulls" => {
            fn strip(j: Json) -> Json {
                match j {
                    Json::Obj(o) => Json::Obj(o.into_iter().filter(|(_, v)| *v != Json::Null).map(|(k, v)| (k, strip(v))).collect()),
                    Json::Arr(a) => Json::Arr(a.into_iter().map(strip).collect()),
                    x => x,
                }
            }
            json_out(&strip(parse_json_arg(&a[0])?), name.starts_with("jsonb"))
        }
        "to_json" | "to_jsonb" | "row_to_json" => {
            let j = to_json_value(&a[0], "int");
            json_out(&j, name == "to_jsonb")
        }
        "json_build_object" | "jsonb_build_object" => {
            if a.len() % 2 != 0 {
                return Err(PgError::new("22023", "argument list must have even number of elements"));
            }
            let mut o = Vec::new();
            for p in a.chunks(2) {
                o.push((p[0].to_text(), to_json_value(&p[1], "int")));
            }
            let j = Json::Obj(o);
            if name.starts_with("jsonb") {
                json_out(&j, true)
            } else {
                // json_build_object prints "key" : value
                let mut out = String::from("{");
                if let Json::Obj(o) = &j {
                    for (i, (k, v)) in o.iter().enumerate() {
                        if i > 0 {
                            out.push_str(", ");
                        }
                        json::escape(k, &mut out);
                        out.push_str(" : ");
                        out.push_str(&v.to_compact());
                    }
                }
                out.push('}');
                Value::Text(out)
            }
        }
        "json_build_array" | "jsonb_build_array" => {
            let j = Json::Arr(a.iter().map(|v| to_json_value(v, "int")).collect());
            if name.starts_with("jsonb") {
                json_out(&j, true)
            } else {
                Value::Text(format!("[{}]", a.iter().map(|v| to_json_value(v, "int").to_compact()).collect::<Vec<_>>().join(", ")))
            }
        }
        "__jsonb_set__" => Value::Null,
        n => return Err(PgError::new("42883", format!("function {n} does not exist"))),
    })
}

/// Cast between date/time kinds; `from`/`to` are `DataType::short_name`s.
fn cast_dt(v: &Value, from: &str, to: &str) -> Result<Value> {
    let x = int(v);
    Ok(match (from, to) {
        ("date", "timestamp" | "timestamptz") => Value::Int(if x == dt::DATE_INF { dt::TS_INF } else if x == dt::DATE_NEG_INF { dt::TS_NEG_INF } else { x * dt::USECS_PER_DAY }),
        ("timestamp" | "timestamptz", "date") => Value::Int(if x == dt::TS_INF { dt::DATE_INF } else if x == dt::TS_NEG_INF { dt::DATE_NEG_INF } else { x.div_euclid(dt::USECS_PER_DAY) }),
        ("timestamp" | "timestamptz", "time") => Value::Int(x.rem_euclid(dt::USECS_PER_DAY)),
        ("timestamp", "timestamptz") | ("timestamptz", "timestamp") => v.clone(),
        ("time", "interval") => Value::Interval(dt::Interval { months: 0, days: 0, micros: x }),
        ("interval", "time") => Value::Int(iv(v).micros.rem_euclid(dt::USECS_PER_DAY)),
        ("date", "text") => Value::Text(dt::format_date(x)),
        ("time", "text") => Value::Text(dt::format_time(x)),
        ("timestamp", "text") => Value::Text(dt::format_timestamp(x, false)),
        ("timestamptz", "text") => Value::Text(dt::format_timestamp(x, true)),
        ("int", _) | ("float", _) | ("numeric", _) if to == "date" || to == "timestamp" || to == "timestamptz" || to == "time" => {
            return Err(PgError::new("42846", format!("cannot cast type {from} to {to}")))
        }
        (f, t) if f == t => v.clone(),
        (f, t) => return Err(PgError::new("42846", format!("cannot cast type {f} to {t}"))),
    })
}

fn b64_encode(b: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for (n, c) in b.chunks(3).enumerate() {
        let v = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        out.push(T[(v >> 18) as usize & 63] as char);
        out.push(T[(v >> 12) as usize & 63] as char);
        out.push(if c.len() > 1 { T[(v >> 6) as usize & 63] as char } else { '=' });
        out.push(if c.len() > 2 { T[v as usize & 63] as char } else { '=' });
        if (n + 1) % 19 == 0 && (n + 1) * 3 < b.len() {
            out.push('\n');
        }
    }
    out
}

fn b64_decode(s: &str) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut buf = 0u32;
    let mut bits = 0;
    for c in s.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' | b'\n' | b'\r' | b' ' => continue,
            _ => return Err(PgError::new("22023", format!("invalid symbol \"{}\" found while decoding base64 sequence", c as char))),
        };
        buf = buf << 6 | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
            buf &= (1 << bits) - 1;
        }
    }
    Ok(out)
}

/// `format('%s %I %L %%', ...)`
fn format_fn(f: &str, args: &[Value]) -> Result<String> {
    let mut out = String::new();
    let cs: Vec<char> = f.chars().collect();
    let mut i = 0;
    let mut argi = 0;
    while i < cs.len() {
        if cs[i] != '%' {
            out.push(cs[i]);
            i += 1;
            continue;
        }
        i += 1;
        let Some(&c) = cs.get(i) else {
            return Err(PgError::new("22023", "unterminated format() type specifier").with_hint("For a single \"%\" use \"%%\"."));
        };
        i += 1;
        if c == '%' {
            out.push('%');
            continue;
        }
        // optional width / '-' flag (only a plain number is supported)
        let mut left = false;
        let mut width = String::new();
        let mut spec = c;
        if spec == '-' {
            left = true;
            spec = *cs.get(i).unwrap_or(&'s');
            i += 1;
        }
        while spec.is_ascii_digit() {
            width.push(spec);
            spec = *cs.get(i).unwrap_or(&'s');
            i += 1;
        }
        let arg = args.get(argi).ok_or_else(|| PgError::new("22023", "too few arguments for format()"))?;
        argi += 1;
        let t = match spec {
            's' => if arg.is_null() { String::new() } else { arg.to_text() },
            'I' => {
                if arg.is_null() {
                    return Err(PgError::new("22004", "null values cannot be formatted as an SQL identifier"));
                }
                let t = arg.to_text();
                if !t.is_empty() && t.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_') && !t.starts_with(|c: char| c.is_ascii_digit()) {
                    t
                } else {
                    format!("\"{}\"", t.replace('"', "\"\""))
                }
            }
            'L' => if arg.is_null() { "NULL".into() } else { format!("'{}'", arg.to_text().replace('\'', "''")) },
            c => return Err(PgError::new("22023", format!("unrecognized format() type specifier \"{c}\""))),
        };
        if let Ok(w) = width.parse::<usize>() {
            let n = t.chars().count();
            if n < w {
                let pad = " ".repeat(w - n);
                out.push_str(&if left { format!("{t}{pad}") } else { format!("{pad}{t}") });
                continue;
            }
        }
        out.push_str(&t);
    }
    Ok(out)
}

/// `to_char(number, format)` for the common patterns (9, 0, ., ',', FM, PR, S, $).
fn to_char_num(v: &Value, fmt: &str) -> Result<String> {
    let n = crate::executor::to_numeric(v)?;
    let fm = fmt.to_uppercase().starts_with("FM");
    let f = if fm { &fmt[2..] } else { fmt };
    let (int_part, frac_part) = match f.split_once('.') {
        Some((a, b)) => (a, Some(b)),
        None => (f, None),
    };
    let frac_digits = frac_part.map(|p| p.chars().filter(|c| *c == '9' || *c == '0').count()).unwrap_or(0);
    let r = n.round(frac_digits as i64);
    let s = r.abs().to_string();
    let (ip, fp) = match s.split_once('.') {
        Some((a, b)) => (a.to_string(), b.to_string()),
        None => (s.clone(), String::new()),
    };
    let slots = int_part.chars().filter(|c| *c == '9' || *c == '0').count();
    if ip.len() > slots {
        return Ok(format!("{}{}", " ", "#".repeat(f.len())));
    }
    let mut out = String::new();
    let mut di = ip.len() as isize - slots as isize; // digit index (negative = leading pad)
    let mut started = false;
    for c in int_part.chars() {
        match c {
            '9' | '0' => {
                if di < 0 {
                    if c == '0' {
                        out.push('0');
                        started = true;
                    } else if !fm {
                        out.push(' ');
                    }
                } else {
                    let d = ip.as_bytes()[di as usize] as char;
                    if d != '0' || started || c == '0' || di as usize == ip.len() - 1 && frac_digits == 0 && false {
                        out.push(d);
                        started = true;
                    } else if !fm {
                        out.push(' ');
                    }
                }
                di += 1;
            }
            ',' => {
                if started {
                    out.push(',');
                } else if !fm {
                    out.push(' ');
                }
            }
            '$' => out.push('$'),
            'S' | 's' => out.push(if r.is_negative() { '-' } else { '+' }),
            'P' | 'p' | 'R' | 'r' => {}
            c => out.push(c),
        }
    }
    if !started && !fm && !out.trim().is_empty() {
        // all digits were zero-suppressed: keep a single 0 before the point
    }
    if let Some(p) = frac_part {
        out.push('.');
        let mut k = 0;
        for c in p.chars() {
            if c == '9' || c == '0' {
                out.push(fp.as_bytes().get(k).map(|b| *b as char).unwrap_or('0'));
                k += 1;
            }
        }
    }
    if !f.contains('S') && !f.contains('s') {
        if r.is_negative() {
            if f.to_uppercase().contains("PR") {
                out = format!("<{}>", out.trim_start());
            } else {
                let t = out.trim_start().to_string();
                let lead = out.len() - t.len();
                out = format!("{}-{}", " ".repeat(lead.saturating_sub(1)), t);
                if lead == 0 {
                    out = format!("-{t}");
                }
            }
        } else if !fm {
            out = format!(" {out}");
        }
    }
    if fm {
        out = out.trim_start().to_string();
        if out.contains('.') {
            out = out.trim_end_matches('0').trim_end_matches('.').to_string();
        }
    }
    Ok(out)
}

/// Parse a date/time with a `to_date`/`to_timestamp` style format.
fn parse_with_format(s: &str, fmt: &str) -> Result<i64> {
    let sc: Vec<char> = s.chars().collect();
    let fc: Vec<char> = fmt.chars().collect();
    let (mut y, mut m, mut d, mut hh, mut mi, mut ss) = (1i64, 1i64, 1i64, 0i64, 0i64, 0i64);
    let mut pm: Option<bool> = None;
    let (mut i, mut j) = (0, 0);
    let bad = || PgError::new("22007", format!("invalid value \"{s}\" for \"{fmt}\""));
    let num = |sc: &[char], i: &mut usize, max: usize| -> Option<i64> {
        while *i < sc.len() && sc[*i] == ' ' {
            *i += 1;
        }
        let st = *i;
        while *i < sc.len() && *i - st < max && sc[*i].is_ascii_digit() {
            *i += 1;
        }
        if st == *i { None } else { sc[st..*i].iter().collect::<String>().parse().ok() }
    };
    while j < fc.len() {
        let rest: String = fc[j..].iter().collect::<String>().to_uppercase();
        let mut take = |tok: &str| -> bool {
            if rest.starts_with(tok) {
                j += tok.len();
                true
            } else {
                false
            }
        };
        if take("YYYY") {
            y = num(&sc, &mut i, 4).ok_or_else(bad)?;
        } else if take("YY") {
            let v = num(&sc, &mut i, 2).ok_or_else(bad)?;
            y = if v < 70 { 2000 + v } else { 1900 + v };
        } else if take("MONTH") || take("MON") {
            let st = i;
            while i < sc.len() && sc[i].is_alphabetic() {
                i += 1;
            }
            let w: String = sc[st..i].iter().collect();
            let names = ["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"];
            m = names.iter().position(|n| w.to_lowercase().starts_with(n)).ok_or_else(bad)? as i64 + 1;
        } else if take("MM") {
            m = num(&sc, &mut i, 2).ok_or_else(bad)?;
        } else if take("DD") {
            d = num(&sc, &mut i, 2).ok_or_else(bad)?;
        } else if take("HH24") || take("HH12") || take("HH") {
            hh = num(&sc, &mut i, 2).ok_or_else(bad)?;
        } else if take("MI") {
            mi = num(&sc, &mut i, 2).ok_or_else(bad)?;
        } else if take("SS") {
            ss = num(&sc, &mut i, 2).ok_or_else(bad)?;
        } else if take("AM") || take("PM") {
            let w: String = sc[i..(i + 2).min(sc.len())].iter().collect();
            pm = Some(w.eq_ignore_ascii_case("pm"));
            i += 2;
        } else {
            // literal separator
            if i < sc.len() && (sc[i] == fc[j] || !fc[j].is_alphanumeric()) {
                i += 1;
            }
            j += 1;
        }
    }
    if let Some(p) = pm {
        hh = hh % 12 + if p { 12 } else { 0 };
    }
    Ok(dt::date_from_ymd(y, m, d)? * dt::USECS_PER_DAY + hh * dt::USECS_PER_HOUR + mi * dt::USECS_PER_MIN + ss * dt::USECS_PER_SEC)
}
