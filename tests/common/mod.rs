#![allow(dead_code)]

use pgrs::engine::{Engine, QueryResult, Session};
use pgrs::error::PgError;

pub fn session() -> Session {
    Session::new(Engine::in_memory())
}

/// Run SQL and return the last result, panicking on error.
pub fn run(s: &mut Session, sql: &str) -> QueryResult {
    let mut res = s.execute(sql);
    match res.pop() {
        Some(Ok(r)) => {
            for (i, r) in res.iter().enumerate() {
                if let Err(e) = r {
                    panic!("statement {i} of {sql:?} failed: {e}");
                }
            }
            r
        }
        Some(Err(e)) => panic!("{sql:?} failed: {e} ({})", e.code),
        None => panic!("no result for {sql:?}"),
    }
}

/// Run a query and return its rows as text (NULL as "NULL").
pub fn rows(s: &mut Session, sql: &str) -> Vec<Vec<String>> {
    let r = run(s, sql);
    let types: Vec<_> = r.columns.clone().unwrap_or_default().into_iter().map(|c| c.1).collect();
    r.rows
        .iter()
        .map(|row| {
            row.iter()
                .enumerate()
                .map(|(i, v)| if v.is_null() { "NULL".to_string() } else { v.to_text_typed(types[i]) })
                .collect()
        })
        .collect()
}

/// Rows joined as "a|b" strings for compact assertions.
pub fn flat(s: &mut Session, sql: &str) -> Vec<String> {
    rows(s, sql).into_iter().map(|r| r.join("|")).collect()
}

/// Single value.
pub fn val(s: &mut Session, sql: &str) -> String {
    let r = rows(s, sql);
    assert_eq!(r.len(), 1, "expected one row from {sql:?}, got {r:?}");
    r[0][0].clone()
}

pub fn err(s: &mut Session, sql: &str) -> PgError {
    for r in s.execute(sql) {
        if let Err(e) = r {
            return e;
        }
    }
    panic!("{sql:?} unexpectedly succeeded")
}

pub fn exec(s: &mut Session, sql: &str) {
    for r in s.execute(sql) {
        if let Err(e) = r {
            panic!("{sql:?} failed: {e} ({})", e.code);
        }
    }
}
