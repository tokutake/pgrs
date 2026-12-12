//! Turn expression trees back into SQL text (utils/adt/ruleutils.c).

use crate::ast::*;
use crate::types::{DataType, Value};

pub fn quote_ident(s: &str) -> String {
    let simple = !s.is_empty()
        && s.chars().next().is_some_and(|c| c.is_ascii_lowercase() || c == '_')
        && s.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    if simple {
        s.to_string()
    } else {
        format!("\"{}\"", s.replace('"', "\"\""))
    }
}

fn literal(v: &Value) -> String {
    match v {
        Value::Null => "NULL".into(),
        Value::Bool(b) => if *b { "true".into() } else { "false".into() },
        Value::Int(i) => i.to_string(),
        Value::Float(_) | Value::Numeric(..) => v.to_text(),
        Value::Text(s) => format!("'{}'", s.replace('\'', "''")),
        v => format!("'{}'", v.to_text().replace('\'', "''")),
    }
}

fn type_sql(t: DataType) -> String {
    t.name()
}

pub fn expr_to_sql(e: &Expr) -> String {
    match e {
        Expr::Literal(v, _) => literal(v),
        Expr::Column { table: Some(t), name, .. } => format!("{}.{}", quote_ident(t), quote_ident(name)),
        Expr::Column { table: None, name, .. } => quote_ident(name),
        Expr::Param(n) => format!("${n}"),
        Expr::Window { func, .. } => format!("{} OVER ()", expr_to_sql(func)),
        Expr::Unary { op, expr, .. } => match op {
            UnaryOp::Not => format!("(NOT {})", expr_to_sql(expr)),
            UnaryOp::Neg => format!("(- {})", expr_to_sql(expr)),
            UnaryOp::Plus => format!("(+ {})", expr_to_sql(expr)),
        },
        Expr::Binary { op, left, right, .. } => {
            format!("({} {} {})", expr_to_sql(left), op.symbol(), expr_to_sql(right))
        }
        Expr::IsNull { expr, negated } => {
            format!("({} IS {}NULL)", expr_to_sql(expr), if *negated { "NOT " } else { "" })
        }
        Expr::IsBool { expr, value, negated } => format!(
            "({} IS {}{})",
            expr_to_sql(expr),
            if *negated { "NOT " } else { "" },
            match value {
                Some(true) => "TRUE",
                Some(false) => "FALSE",
                None => "UNKNOWN",
            }
        ),
        Expr::IsDistinctFrom { left, right, negated } => format!(
            "({} IS {}DISTINCT FROM {})",
            expr_to_sql(left),
            if *negated { "NOT " } else { "" },
            expr_to_sql(right)
        ),
        Expr::Between { expr, low, high, negated } => format!(
            "({} {}BETWEEN {} AND {})",
            expr_to_sql(expr),
            if *negated { "NOT " } else { "" },
            expr_to_sql(low),
            expr_to_sql(high)
        ),
        Expr::InList { expr, list, negated } => format!(
            "({} {}IN ({}))",
            expr_to_sql(expr),
            if *negated { "NOT " } else { "" },
            list.iter().map(expr_to_sql).collect::<Vec<_>>().join(", ")
        ),
        Expr::Like { expr, pattern, negated, case_insensitive } => format!(
            "({} {}{} {})",
            expr_to_sql(expr),
            if *negated { "NOT " } else { "" },
            if *case_insensitive { "ILIKE" } else { "LIKE" },
            expr_to_sql(pattern)
        ),
        Expr::Case { operand, whens, else_expr } => {
            let mut s = String::from("CASE");
            if let Some(o) = operand {
                s.push(' ');
                s.push_str(&expr_to_sql(o));
            }
            for (c, r) in whens {
                s.push_str(&format!(" WHEN {} THEN {}", expr_to_sql(c), expr_to_sql(r)));
            }
            if let Some(e) = else_expr {
                s.push_str(&format!(" ELSE {}", expr_to_sql(e)));
            }
            s.push_str(" END");
            s
        }
        Expr::Cast { expr, ty: DataType::Unknown, .. } => expr_to_sql(expr),
        Expr::Cast { expr, ty, .. } => format!("CAST({} AS {})", expr_to_sql(expr), type_sql(*ty)),
        Expr::Function { name, args, distinct, star, .. } => {
            if *star {
                return format!("{name}(*)");
            }
            format!(
                "{}({}{})",
                name,
                if *distinct { "DISTINCT " } else { "" },
                args.iter().map(expr_to_sql).collect::<Vec<_>>().join(", ")
            )
        }
        // Subqueries are rejected in DEFAULT expressions before we get here.
        Expr::InSubquery { .. } | Expr::Exists { .. } | Expr::ScalarSubquery(..) => "NULL".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::parse_sql;

    #[test]
    fn roundtrip_through_parser() {
        for src in ["1 + 2 * 3", "'it''s' || x", "CASE WHEN a > 1 THEN 'x' ELSE NULL END", "CAST(5 AS bigint)", "lower(\"Mixed\")"] {
            let stmts = parse_sql(&format!("select {src}")).unwrap();
            let Statement::Select(q) = &stmts[0] else { panic!() };
            let SetExpr::Select(s) = &q.body else { panic!() };
            let SelectItem::Expr { expr, .. } = &s.projection[0] else { panic!() };
            let text = expr_to_sql(expr);
            let again = parse_sql(&format!("select {text}")).unwrap();
            let Statement::Select(q2) = &again[0] else { panic!() };
            let SetExpr::Select(s2) = &q2.body else { panic!() };
            let SelectItem::Expr { expr: e2, .. } = &s2.projection[0] else { panic!() };
            assert_eq!(expr, e2, "{src} -> {text}");
        }
    }
}
