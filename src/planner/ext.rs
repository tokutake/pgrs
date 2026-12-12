//! Binding of operators and functions for the date/time, interval, bytea,
//! json, array and regular-expression types.

use super::*;
use crate::types::ArrElem;

fn dt_special(t: DataType) -> bool {
    t.is_datetime() || matches!(t, DataType::Interval)
}

pub(super) fn is_special(t: DataType) -> bool {
    dt_special(t) || t.is_array() || t.is_json() || t == DataType::Bytea
}

fn func(name: &str, args: Vec<BExpr>, ty: DataType) -> (BExpr, DataType) {
    (BExpr::Func { name: name.into(), args, ty }, ty)
}

fn opfail(op: &str, l: DataType, r: DataType) -> PgError {
    type_mismatch(op, l, r)
}

impl<'a> Planner<'a> {
    /// Cast with the source type known (date/time values are plain integers
    /// at run time, so their conversions are separate functions).
    pub(super) fn cast_expr(&mut self, b: BExpr, from: DataType, to: DataType) -> Result<BExpr> {
        if from == to {
            return Ok(b);
        }
        if from == DataType::Unknown {
            let c = self.cast_unknown(b, to)?;
            return Ok(if to.without_typmod() != to { BExpr::Cast { expr: Box::new(c), ty: to } } else { c });
        }
        let to_str = to.is_string();
        if (from.is_datetime() && (to.is_datetime() || to_str)) || (from == DataType::Interval && to == DataType::Time) || (from == DataType::Time && to == DataType::Interval) {
            let name = format!("__cast_{}_{}__", from.short_name(), if to_str { "text" } else { to.short_name() });
            let f = BExpr::Func { name, args: vec![b], ty: if to_str { DataType::Text } else { to } };
            return Ok(if to_str && to != DataType::Text { BExpr::Cast { expr: Box::new(f), ty: to } } else { f });
        }
        super::check_castable(from, to)?;
        Ok(BExpr::Cast { expr: Box::new(b), ty: to })
    }

    /// Arithmetic / comparison / concatenation where an operand is of a
    /// date/time, interval, array, json or bytea type.
    pub(super) fn ext_binop(&mut self, op: &str, l: BExpr, lt: DataType, r: BExpr, rt: DataType) -> Result<(BExpr, DataType)> {
        use DataType::*;
        // resolve unknown literals against the other side
        let (l, lt, r, rt) = match (lt, rt) {
            (Unknown, t) if t != Unknown => {
                let want = match (op, t) {
                    ("+" | "-", Date) => Int4,
                    ("+" | "-", Timestamp | Timestamptz | Time) => Interval,
                    ("*" | "/", Interval) => Float8,
                    (_, Array(_)) if op == "||" => t,
                    _ => t,
                };
                (self.cast_unknown(l, want)?, want, r, rt)
            }
            (t, Unknown) if t != Unknown => {
                let want = match (op, t) {
                    ("+" | "-", Date) => Int4,
                    ("+" | "-", Timestamp | Timestamptz | Time) => Interval,
                    ("*" | "/", Interval) => Float8,
                    ("-", Jsonb) => Text,
                    _ => t,
                };
                (l, lt, self.cast_unknown(r, want)?, want)
            }
            _ => (l, lt, r, rt),
        };
        let is_int = |t: DataType| matches!(t, Int2 | Int4 | Int8);
        let ts_like = |t: DataType| matches!(t, Timestamp | Timestamptz);
        match op {
            "+" => match (lt, rt) {
                (Date, t) if is_int(t) => Ok(func("__date_add_int__", vec![l, r], Date)),
                (t, Date) if is_int(t) => Ok(func("__date_add_int__", vec![r, l], Date)),
                (Date, Interval) => {
                    let l = self.cast_expr(l, Date, Timestamp)?;
                    Ok(func("__ts_add_iv__", vec![l, r], Timestamp))
                }
                (Interval, Date) => {
                    let r = self.cast_expr(r, Date, Timestamp)?;
                    Ok(func("__ts_add_iv__", vec![r, l], Timestamp))
                }
                (t, Interval) if ts_like(t) => Ok(func("__ts_add_iv__", vec![l, r], t)),
                (Interval, t) if ts_like(t) => Ok(func("__ts_add_iv__", vec![r, l], t)),
                (Date, Time) => Ok(func("__date_add_time__", vec![l, r], Timestamp)),
                (Time, Date) => Ok(func("__date_add_time__", vec![r, l], Timestamp)),
                (Time, Interval) => Ok(func("__time_add_iv__", vec![l, r], Time)),
                (Interval, Time) => Ok(func("__time_add_iv__", vec![r, l], Time)),
                (Interval, Interval) => Ok(func("__iv_add__", vec![l, r], Interval)),
                _ => Err(opfail(op, lt, rt)),
            },
            "-" => match (lt, rt) {
                (Date, Date) => Ok(func("__date_diff__", vec![l, r], Int4)),
                (Date, t) if is_int(t) => Ok(func("__date_sub_int__", vec![l, r], Date)),
                (Date, Interval) => {
                    let l = self.cast_expr(l, Date, Timestamp)?;
                    Ok(func("__ts_sub_iv__", vec![l, r], Timestamp))
                }
                (t, Interval) if ts_like(t) => Ok(func("__ts_sub_iv__", vec![l, r], t)),
                (a, b) if ts_like(a) && ts_like(b) => Ok(func("__ts_diff__", vec![l, r], Interval)),
                (a, Date) if ts_like(a) => {
                    let r = self.cast_expr(r, Date, a)?;
                    Ok(func("__ts_diff__", vec![l, r], Interval))
                }
                (Date, b) if ts_like(b) => {
                    let l = self.cast_expr(l, Date, b)?;
                    Ok(func("__ts_diff__", vec![l, r], Interval))
                }
                (Time, Time) => Ok(func("__time_diff__", vec![l, r], Interval)),
                (Time, Interval) => Ok(func("__time_sub_iv__", vec![l, r], Time)),
                (Interval, Interval) => Ok(func("__iv_sub__", vec![l, r], Interval)),
                (Jsonb, Text) => Ok(func("__jsonb_delete__", vec![l, r], Jsonb)),
                (Jsonb, t) if is_int(t) => Ok(func("__jsonb_delete__", vec![l, r], Jsonb)),
                _ => Err(opfail(op, lt, rt)),
            },
            "*" => match (lt, rt) {
                (Interval, t) if t.is_numeric() => {
                    let r = self.cast_expr(r, t, Float8)?;
                    Ok(func("__iv_mul__", vec![l, r], Interval))
                }
                (t, Interval) if t.is_numeric() => {
                    let l = self.cast_expr(l, t, Float8)?;
                    Ok(func("__iv_mul__", vec![r, l], Interval))
                }
                _ => Err(opfail(op, lt, rt)),
            },
            "/" => match (lt, rt) {
                (Interval, t) if t.is_numeric() => {
                    let r = self.cast_expr(r, t, Float8)?;
                    Ok(func("__iv_div__", vec![l, r], Interval))
                }
                _ => Err(opfail(op, lt, rt)),
            },
            "||" => match (lt, rt) {
                (Array(a), Array(b)) if a == b => Ok(func("__array_cat__", vec![l, r], lt)),
                (Array(e), t) => {
                    let r = self.cast_expr(r, t, e.data_type())?;
                    Ok(func("__array_append__", vec![l, r], lt))
                }
                (t, Array(e)) => {
                    let l = self.cast_expr(l, t, e.data_type())?;
                    Ok(func("__array_prepend__", vec![l, r], rt))
                }
                (Bytea, Bytea) => Ok(func("__bytea_cat__", vec![l, r], Bytea)),
                (Jsonb, Jsonb) => Ok(func("__jsonb_concat__", vec![l, r], Jsonb)),
                _ => {
                    // text || something: render the other side as text
                    let l = if lt.is_string() { l } else { self.cast_expr(l, lt, Text)? };
                    let r = if rt.is_string() { r } else { self.cast_expr(r, rt, Text)? };
                    Ok((BExpr::Binary { op: BinaryOp::Concat, left: Box::new(l), right: Box::new(r), ty: Text }, Text))
                }
            },
            _ => Err(opfail(op, lt, rt)),
        }
    }

    /// `a OP b` for operators the parser did not know (json, array, regex ...).
    pub(super) fn bind_custom_op(&mut self, op: &str, left: &Expr, right: &Expr) -> Result<(BExpr, DataType)> {
        use DataType::*;
        let (l, lt) = self.bind_expr(left)?;
        let (r, rt) = self.bind_expr(right)?;
        let txt_arr = Array(ArrElem::Text);
        match op {
            "->" | "->>" => {
                if !lt.is_json() && lt != Unknown {
                    return Err(opfail(op, lt, rt));
                }
                let l = if lt == Unknown { self.cast_unknown(l, Jsonb)? } else { l };
                let jt = if lt == Json { Json } else { Jsonb };
                let (r, rt2) = if rt == Unknown { (self.cast_unknown(r, Text)?, Text) } else { (r, rt) };
                if !(rt2.is_string() || matches!(rt2, Int2 | Int4 | Int8)) {
                    return Err(opfail(op, lt, rt));
                }
                let r = if rt2.is_string() { r } else { self.cast_expr(r, rt2, Int8)? };
                if op == "->>" {
                    Ok(func("__json_get_text__", vec![l, r], Text))
                } else {
                    Ok(func(if jt == Json { "__json_get__" } else { "__jsonb_get__" }, vec![l, r], jt))
                }
            }
            "#>" | "#>>" => {
                if !lt.is_json() && lt != Unknown {
                    return Err(opfail(op, lt, rt));
                }
                let l = if lt == Unknown { self.cast_unknown(l, Jsonb)? } else { l };
                let jt = if lt == Json { Json } else { Jsonb };
                let r = self.cast_expr(r, rt, txt_arr)?;
                if op == "#>>" {
                    Ok(func("__json_path_text__", vec![l, r], Text))
                } else {
                    Ok(func(if jt == Json { "__json_path__" } else { "__jsonb_path__" }, vec![l, r], jt))
                }
            }
            "@>" | "<@" => match (lt, rt) {
                (Array(_), _) | (_, Array(_)) => {
                    let t = if let Array(_) = lt { lt } else { rt };
                    let l = self.cast_expr(l, lt, t)?;
                    let r = self.cast_expr(r, rt, t)?;
                    Ok(func(if op == "@>" { "__array_contains__" } else { "__array_contained__" }, vec![l, r], Bool))
                }
                _ => {
                    let l = self.cast_expr(l, lt, Jsonb)?;
                    let r = self.cast_expr(r, rt, Jsonb)?;
                    Ok(func(if op == "@>" { "__jsonb_contains__" } else { "__jsonb_contained__" }, vec![l, r], Bool))
                }
            },
            "&&" => {
                let t = if let Array(_) = lt { lt } else { rt };
                let l = self.cast_expr(l, lt, t)?;
                let r = self.cast_expr(r, rt, t)?;
                Ok(func("__array_overlap__", vec![l, r], Bool))
            }
            "?" => {
                let l = self.cast_expr(l, lt, Jsonb)?;
                let r = self.cast_expr(r, rt, Text)?;
                Ok(func("__jsonb_has_key__", vec![l, r], Bool))
            }
            "?|" | "?&" => {
                let l = self.cast_expr(l, lt, Jsonb)?;
                let r = self.cast_expr(r, rt, txt_arr)?;
                Ok(func(if op == "?|" { "__jsonb_has_any__" } else { "__jsonb_has_all__" }, vec![l, r], Bool))
            }
            "~" | "~*" | "!~" | "!~*" => {
                let l = self.coerce(l, lt, Text, op)?;
                let r = self.coerce(r, rt, Text, op)?;
                let n = match op {
                    "~" => "__regex_match__",
                    "~*" => "__regex_imatch__",
                    "!~" => "__regex_nmatch__",
                    _ => "__regex_inmatch__",
                };
                Ok(func(n, vec![l, r], Bool))
            }
            "#-" => {
                let l = self.cast_expr(l, lt, Jsonb)?;
                let r = self.cast_expr(r, rt, Text)?;
                Ok(func("__jsonb_delete__", vec![l, r], Jsonb))
            }
            _ => Err(PgError::new("42883", format!("operator does not exist: {} {} {}", lt.name(), op, rt.name()))
                .with_hint("No operator matches the given name and argument types. You might need to add explicit type casts.")),
        }
    }

    /// Functions of the extended types. `Ok(None)` when `name` is not one of them.
    pub(super) fn bind_ext_function(&mut self, name: &str, args: &[Expr]) -> Result<Option<(BExpr, DataType)>> {
        use DataType::*;
        let known = matches!(
            name,
            "__row__" | "__array_ctor__" | "__array_subscript__" | "__array_slice__" | "__at_time_zone__" | "__any_array__" | "__all_array__"
                | "now" | "current_timestamp" | "transaction_timestamp" | "statement_timestamp" | "clock_timestamp" | "localtimestamp" | "current_date"
                | "current_time" | "localtime" | "timeofday" | "extract" | "date_part" | "date_trunc" | "age" | "make_date" | "make_time" | "make_timestamp"
                | "make_interval" | "justify_hours" | "justify_days" | "justify_interval" | "isfinite" | "to_char" | "to_date" | "to_timestamp"
                | "regexp_replace" | "regexp_match" | "regexp_matches" | "regexp_split_to_array" | "regexp_count" | "regexp_like" | "format" | "overlay"
                | "bit_length" | "quote_nullable" | "encode" | "decode" | "sha256" | "get_byte" | "gcd" | "lcm" | "factorial" | "sinh" | "cosh" | "tanh"
                | "asin" | "acos" | "atan" | "cot" | "num_nonnulls" | "num_nulls" | "width_bucket" | "pg_sleep" | "set_config" | "current_setting"
                | "pg_backend_pid" | "txid_current" | "pg_size_pretty" | "pg_get_userbyid" | "obj_description" | "col_description" | "pg_get_expr"
                | "pg_table_is_visible" | "has_table_privilege" | "has_schema_privilege" | "pg_relation_is_publishable" | "pg_relation_size" | "pg_total_relation_size" | "pg_table_size" | "pg_indexes_size" | "pg_get_statisticsobjdef_columns" | "pg_encoding_to_char"
                | "format_type" | "to_regclass" | "pg_get_viewdef" | "pg_get_indexdef" | "pg_get_constraintdef"
                | "array_length" | "array_dims" | "array_upper" | "array_lower" | "cardinality" | "array_to_string" | "string_to_array" | "array_position"
                | "array_positions" | "array_remove" | "array_replace" | "array_cat" | "array_append" | "array_prepend" | "array_fill"
                | "json_typeof" | "jsonb_typeof" | "json_array_length" | "jsonb_array_length" | "jsonb_pretty" | "jsonb_set" | "jsonb_insert"
                | "jsonb_strip_nulls" | "json_strip_nulls" | "json_extract_path" | "jsonb_extract_path" | "json_extract_path_text" | "jsonb_extract_path_text"
                | "to_json" | "to_jsonb" | "row_to_json" | "json_build_object" | "jsonb_build_object" | "json_build_array" | "jsonb_build_array"
        ) || (name == "length" && args.len() == 1)
            || (matches!(name, "substr" | "substring") && args.len() == 2);
        if !known {
            return Ok(None);
        }
        let mut b = Vec::new();
        for a in args {
            b.push(self.bind_expr(a)?);
        }
        let types: Vec<DataType> = b.iter().map(|x| x.1).collect();
        let n = b.len();
        let bad = || {
            let names: Vec<String> = types.iter().map(|t| t.name()).collect();
            PgError::new("42883", format!("function {name}({}) does not exist", names.join(", ")))
                .with_hint("No function matches the given name and argument types. You might need to add explicit type casts.")
        };
        // length(bytea), substring(text from regex) fall through to the old code otherwise
        if name == "length" {
            if types[0] != Bytea {
                return Ok(None);
            }
            return Ok(Some(func("__bytea_len__", vec![b.remove(0).0], Int4)));
        }
        if matches!(name, "substr" | "substring") {
            if !types[1].is_string() && types[1] != Unknown || types[0] == Unknown && false {
                return Ok(None);
            }
            if types[1] == Unknown || types[1].is_string() {
                // text second argument: regular expression substring
                if matches!(b[1].0, BExpr::UnknownLit(..)) || types[1].is_string() {
                    let (x, xt) = b.remove(0);
                    let (p, pt) = b.remove(0);
                    let x = self.coerce(x, xt, Text, name)?;
                    let p = self.coerce(p, pt, Text, name)?;
                    return Ok(Some(func("__regex_substr__", vec![x, p], Text)));
                }
            }
            return Ok(None);
        }
        // helper: coerce arg i to a target type
        macro_rules! to {
            ($i:expr, $t:expr) => {{
                let (e, t) = std::mem::replace(&mut b[$i], (BExpr::Const(Value::Null), Unknown));
                let t2: DataType = $t;
                if t == t2 { e } else if t == Unknown { self.cast_unknown(e, t2)? } else { self.cast_expr(e, t, t2).map_err(|_| bad())? }
            }};
        }
        let res = match (name, n) {
            ("__row__", _) => {
                let a: Vec<BExpr> = b.into_iter().map(|x| x.0).collect();
                func("__row__", a, Text)
            }
            ("__array_ctor__", _) => {
                let mut et = Unknown;
                for (_, t) in &b {
                    let inner = if let Array(e) = t { e.data_type() } else { *t };
                    et = DataType::common(et, inner).ok_or_else(|| PgError::new("42804", format!("ARRAY types {} and {} cannot be matched", et.name(), inner.name())))?;
                }
                if et == Unknown {
                    et = Text;
                }
                let ae = ArrElem::from_data_type(et).ok_or_else(bad)?;
                let mut out = Vec::new();
                for (e, t) in b {
                    let target = if t.is_array() { t } else { et };
                    out.push(if t == target {
                        e
                    } else if t == Unknown {
                        self.cast_unknown(e, target)?
                    } else {
                        self.cast_expr(e, t, target)?
                    });
                }
                func("__array_ctor__", out, Array(ae))
            }
            ("__array_subscript__", _) => {
                let (a, at) = b.remove(0);
                let Array(e) = at else {
                    return Err(PgError::new("42804", format!("cannot subscript type {} because it does not support subscripting", at.name())));
                };
                let mut v = vec![a];
                for (i, (x, t)) in b.into_iter().enumerate() {
                    let _ = i;
                    v.push(if t == Int4 { x } else if t == Unknown { self.cast_unknown(x, Int4)? } else { self.cast_expr(x, t, Int4)? });
                }
                func("__array_subscript__", v, e.data_type())
            }
            ("__array_slice__", 3) => {
                let (a, at) = b.remove(0);
                if !at.is_array() {
                    return Err(PgError::new("42804", format!("cannot subscript type {} because it does not support subscripting", at.name())));
                }
                let lo = to!(0, Int4);
                let hi = to!(1, Int4);
                func("__array_slice__", vec![a, lo, hi], at)
            }
            ("__at_time_zone__", 2) => {
                let z = to!(1, Text);
                let (a, at) = b.remove(0);
                let (a, at) = if at == Date { (self.cast_expr(a, Date, Timestamp)?, Timestamp) } else { (a, at) };
                let ret = match at {
                    Timestamp => Timestamptz,
                    Timestamptz => Timestamp,
                    _ => return Err(bad()),
                };
                func("__at_time_zone__", vec![a, z], ret)
            }
            ("__any_array__" | "__all_array__", 3) => {
                let (x, xt) = b.remove(0);
                let (arr, at) = b.remove(0);
                let op = b.remove(0).0;
                let (x, arr) = match at {
                    Array(e) => {
                        let et = e.data_type();
                        let x = if xt == Unknown { self.cast_unknown(x, et)? } else if xt != et && !(xt.is_numeric() && et.is_numeric()) && !(xt.is_string() && et.is_string()) { self.cast_expr(x, xt, et)? } else { x };
                        (x, arr)
                    }
                    Unknown => {
                        let t = if xt == Unknown { Text } else { xt };
                        let ae = ArrElem::from_data_type(t).ok_or_else(bad)?;
                        let arr = self.cast_unknown(arr, Array(ae))?;
                        (x, arr)
                    }
                    _ => return Err(PgError::new("42809", "op ANY/ALL (array) requires array on right side")),
                };
                func(name, vec![x, arr, op], Bool)
            }
            ("now" | "current_timestamp" | "transaction_timestamp" | "statement_timestamp" | "clock_timestamp", 0) => func(name, vec![], Timestamptz),
            ("localtimestamp", 0) => func(name, vec![], Timestamp),
            ("current_date", 0) => func(name, vec![], Date),
            ("current_time" | "localtime", 0) => func(name, vec![], Time),
            ("timeofday", 0) => func(name, vec![], Text),
            ("extract" | "date_part", 2) => {
                // first argument is a literal field name
                let field = match &args[0] {
                    Expr::Literal(Value::Text(t), _) => t.to_lowercase(),
                    Expr::Cast { expr, .. } if matches!(expr.as_ref(), Expr::Literal(Value::Text(_), _)) => match expr.as_ref() {
                        Expr::Literal(Value::Text(t), _) => t.to_lowercase(),
                        _ => unreachable!(),
                    },
                    _ => return Err(bad()),
                };
                let (x, xt) = b.remove(1);
                let xt2 = if xt == Unknown { Timestamp } else { xt };
                let x = if xt == Unknown { self.cast_unknown(x, xt2)? } else { x };
                if !(xt2.is_datetime() || xt2 == Interval) {
                    return Err(bad());
                }
                let kind = if name == "extract" { "__extract" } else { "__datepart" };
                let f = BExpr::Const(Value::Text(field));
                let ret = if name == "extract" { NUMERIC } else { Float8 };
                func(&format!("{kind}_{}__", xt2.short_name()), vec![f, x], ret)
            }
            _ => return self.bind_ext_function2(name, b, types, args),
        };
        Ok(Some(res))
    }
}

impl<'a> Planner<'a> {
    /// Plain functions: coerce each argument to a fixed type and return a fixed type.
    fn bind_ext_function2(&mut self, name: &str, b: Vec<(BExpr, DataType)>, types: Vec<DataType>, _args: &[Expr]) -> Result<Option<(BExpr, DataType)>> {
        use DataType::*;
        let n = b.len();
        let txt = Text;
        let arr = |t: DataType| if t.is_array() { t } else { Array(ArrElem::Text) };
        let a0 = types.first().copied().unwrap_or(Unknown);
        // (targets, return); None target = keep as is
        let (targets, ret): (Vec<Option<DataType>>, DataType) = match (name, n) {
            ("date_trunc", 2) => {
                let t = if types[1] == Interval { Interval } else if types[1] == Date || types[1] == Unknown { Timestamp } else { types[1] };
                (vec![Some(txt), Some(t)], t)
            }
            ("age", 1) => (vec![Some(Timestamp)], Interval),
            ("age", 2) => (vec![Some(Timestamp), Some(Timestamp)], Interval),
            ("make_date", 3) => (vec![Some(Int4); 3], Date),
            ("make_time", 3) => (vec![Some(Int4), Some(Int4), Some(Float8)], Time),
            ("make_timestamp", 6) => (vec![Some(Int4), Some(Int4), Some(Int4), Some(Int4), Some(Int4), Some(Float8)], Timestamp),
            ("make_interval", _) => (vec![Some(Float8); n], Interval),
            ("justify_hours" | "justify_days" | "justify_interval", 1) => (vec![Some(Interval)], Interval),
            ("isfinite", 1) => (vec![None], Bool),
            ("to_char", 2) => {
                let t = a0;
                let (name2, first) = match t {
                    Date => ("__to_char_date__", Some(Date)),
                    Timestamp | Timestamptz => ("__to_char_ts__", Some(t)),
                    t if t.is_numeric() => ("to_char", None),
                    Unknown => ("to_char", Some(Numeric(None))),
                    _ => return Err(PgError::new("42883", format!("function to_char({}, text) does not exist", t.name()))),
                };
                let mut args = Vec::new();
                for (i, (e, ty)) in b.into_iter().enumerate() {
                    let e = if i == 1 {
                        if ty == Unknown { self.cast_unknown(e, txt)? } else { e }
                    } else if let (Some(f), true) = (first, ty == Unknown) {
                        self.cast_unknown(e, f)?
                    } else {
                        e
                    };
                    args.push(e);
                }
                return Ok(Some(func(name2, args, Text)));
            }
            ("to_date", 2) => (vec![Some(txt), Some(txt)], Date),
            ("to_timestamp", 2) => (vec![Some(txt), Some(txt)], Timestamptz),
            ("to_timestamp", 1) => (vec![Some(Float8)], Timestamptz),
            ("regexp_replace", 3 | 4) => (vec![Some(txt); n], txt),
            ("regexp_match", 2 | 3) => (vec![Some(txt); n], Array(ArrElem::Text)),
            ("regexp_split_to_array", 2 | 3) => (vec![Some(txt); n], Array(ArrElem::Text)),
            ("regexp_count", 2..=4) => {
                let mut v = vec![Some(txt), Some(txt), Some(Int4)];
                v.push(Some(txt));
                v.truncate(n);
                (v, Int4)
            }
            ("regexp_like", 2 | 3) => (vec![Some(txt); n], Bool),
            ("format", n) if n >= 1 => (types.iter().enumerate().map(|(i, t)| if i == 0 || *t == Unknown { Some(txt) } else { None }).collect(), txt),
            ("overlay", 3 | 4) => (vec![Some(txt), Some(txt), Some(Int4), Some(Int4)][..n].to_vec(), txt),
            ("bit_length", 1) => (vec![Some(txt)], Int4),
            ("quote_nullable", 1) => (vec![None], txt),
            ("encode", 2) => (vec![Some(Bytea), Some(txt)], txt),
            ("decode", 2) => (vec![Some(txt), Some(txt)], Bytea),
            ("sha256", 1) => (vec![Some(Bytea)], Bytea),
            ("get_byte", 2) => (vec![Some(Bytea), Some(Int4)], Int4),
            ("gcd" | "lcm", 2) => (vec![Some(Int8); 2], Int8),
            ("factorial", 1) => (vec![Some(Int8)], NUMERIC),
            ("sinh" | "cosh" | "tanh" | "asin" | "acos" | "atan" | "cot", 1) => (vec![Some(Float8)], Float8),
            ("num_nonnulls" | "num_nulls", _) => (vec![None; n], Int4),
            ("width_bucket", 4) => (vec![Some(Float8), Some(Float8), Some(Float8), Some(Int4)], Int4),
            ("pg_sleep", 1) => (vec![Some(Float8)], Text),
            ("set_config", 3) => (vec![Some(txt), Some(txt), Some(Bool)], txt),
            ("current_setting", 1 | 2) => (vec![Some(txt); n], txt),
            ("pg_backend_pid", 0) => (vec![], Int4),
            ("txid_current", 0) => (vec![], Int8),
            ("pg_size_pretty", 1) => (vec![Some(Int8)], txt),
            ("pg_get_userbyid", 1) => (vec![Some(Int8)], txt),
            ("obj_description" | "col_description" | "pg_get_expr" | "pg_get_viewdef" | "pg_get_indexdef" | "pg_get_constraintdef", _) => (vec![None; n], txt),
            ("pg_table_is_visible", 1) | ("has_schema_privilege", 2 | 3) | ("has_table_privilege", 2 | 3) => (vec![None; n], Bool),
            ("pg_relation_size" | "pg_total_relation_size" | "pg_table_size" | "pg_indexes_size", 1) => (vec![None], Int8),
            ("pg_get_statisticsobjdef_columns", 1) => (vec![None], txt),
            ("pg_relation_is_publishable", 1) => (vec![None], Bool),
            ("pg_encoding_to_char", 1) => (vec![Some(Int4)], txt),
            ("format_type", 2) => (vec![None, None], txt),
            ("to_regclass", 1) => (vec![Some(txt)], txt),
            ("array_length" | "array_upper" | "array_lower", 2) => (vec![Some(arr(a0)), Some(Int4)], Int4),
            ("cardinality", 1) => (vec![Some(arr(a0))], Int4),
            ("array_dims", 1) => (vec![Some(arr(a0))], txt),
            ("array_to_string", 2 | 3) => (vec![Some(arr(a0)), Some(txt), Some(txt)][..n].to_vec(), txt),
            ("string_to_array", 2 | 3) => (vec![Some(txt); n], Array(ArrElem::Text)),
            ("array_position", 2 | 3) | ("array_positions", 2) => {
                let at = arr(a0);
                let et = if let Array(e) = at { e.data_type() } else { txt };
                let ret = if name == "array_positions" { Array(ArrElem::Int4) } else { Int4 };
                (vec![Some(at), Some(et), Some(Int4)][..n].to_vec(), ret)
            }
            ("array_remove", 2) | ("array_replace", 3) | ("array_append", 2) => {
                let at = arr(a0);
                let et = if let Array(e) = at { e.data_type() } else { txt };
                (vec![Some(at), Some(et), Some(et)][..n].to_vec(), at)
            }
            ("array_prepend", 2) => {
                let at = arr(types[1]);
                let et = if let Array(e) = at { e.data_type() } else { txt };
                (vec![Some(et), Some(at)], at)
            }
            ("array_cat", 2) => (vec![Some(arr(a0)); 2], arr(a0)),
            ("array_fill", 2) => {
                let et = if types[0] == Unknown { Text } else { types[0] };
                let ae = ArrElem::from_data_type(et).ok_or_else(|| PgError::new("42883", "function array_fill does not exist"))?;
                (vec![Some(et), Some(Array(ArrElem::Int4))], Array(ae))
            }
            ("json_typeof" | "jsonb_typeof", 1) => (vec![Some(if name == "json_typeof" { Json } else { Jsonb })], txt),
            ("json_array_length" | "jsonb_array_length", 1) => (vec![Some(if name.starts_with("jsonb") { Jsonb } else { Json })], Int4),
            ("jsonb_pretty", 1) => (vec![Some(Jsonb)], txt),
            ("jsonb_set", 3 | 4) => (vec![Some(Jsonb), Some(Array(ArrElem::Text)), Some(Jsonb), Some(Bool)][..n].to_vec(), Jsonb),
            ("jsonb_insert", 3 | 4) => (vec![Some(Jsonb), Some(Array(ArrElem::Text)), Some(Jsonb), Some(Bool)][..n].to_vec(), Jsonb),
            ("jsonb_strip_nulls", 1) => (vec![Some(Jsonb)], Jsonb),
            ("json_strip_nulls", 1) => (vec![Some(Json)], Json),
            ("json_extract_path" | "jsonb_extract_path" | "json_extract_path_text" | "jsonb_extract_path_text", n) if n >= 1 => {
                let jt = if name.starts_with("jsonb") { Jsonb } else { Json };
                let mut v = vec![Some(jt)];
                v.extend(std::iter::repeat(Some(txt)).take(n - 1));
                (v, if name.ends_with("_text") { txt } else { jt })
            }
            ("to_json" | "row_to_json", 1) => (vec![None], Json),
            ("to_jsonb", 1) => (vec![None], Jsonb),
            ("json_build_object" | "json_build_array", _) => (vec![None; n], Json),
            ("jsonb_build_object" | "jsonb_build_array", _) => (vec![None; n], Jsonb),
            ("timeofday", 0) => (vec![], txt),
            _ => return Ok(None),
        };
        let mut args = Vec::new();
        for ((e, t), tgt) in b.into_iter().zip(targets) {
            args.push(match tgt {
                None => {
                    if t == Unknown { self.cast_unknown(e, txt)? } else { e }
                }
                Some(tt) if tt == t => e,
                Some(tt) if t == Unknown => self.cast_unknown(e, tt)?,
                Some(tt) => {
                    if (t.is_numeric() && tt.is_numeric()) || (t.is_string() && tt.is_string()) {
                        BExpr::Cast { expr: Box::new(e), ty: tt }
                    } else {
                        self.cast_expr(e, t, tt).map_err(|_| {
                            let names: Vec<String> = types.iter().map(|t| t.name()).collect();
                            PgError::new("42883", format!("function {name}({}) does not exist", names.join(", ")))
                                .with_hint("No function matches the given name and argument types. You might need to add explicit type casts.")
                        })?
                    }
                }
            });
        }
        Ok(Some(func(name, args, ret)))
    }
}
