//! The shape of a query string: its tokens with the constants taken out.
//!
//! Many drivers write the values into the SQL text instead of sending them
//! as parameters (psycopg2, PHP PDO's default emulated prepares, Go's
//! simple protocol, JDBC `Statement`, hand-written scripts), so under load
//! nearly every query string is new, and the per-session cache of query
//! strings (`engine::SqlCache`) never hits. Two such queries that differ
//! only in their constants have the same shape: `where id = 42` and
//! `where id = 7` both become `where id = $1`, with 42 or 7 as the value.
//! The engine plans a shape once with the constants as typed parameters,
//! after checking that the plan is the one the query's own text gets, and
//! runs later queries of the same shape with their constants as the
//! parameter values.

use crate::lexer::{Lexer, Token};
use crate::types::{DataType, Value};

/// A constant taken out of the query text.
#[derive(Debug, Clone, PartialEq)]
pub enum Lit {
    /// An integer literal: int4 if it fits, else int8 (as the planner types
    /// an integer literal; the two are different shapes).
    Int(i64),
    /// A string literal, typed text.
    Text(String),
}

impl Lit {
    pub fn ty(&self) -> DataType {
        match self {
            Lit::Int(i) if i32::try_from(*i).is_ok() => DataType::Int4,
            Lit::Int(_) => DataType::Int8,
            Lit::Text(_) => DataType::Text,
        }
    }

    pub fn into_value(self) -> Value {
        match self {
            Lit::Int(i) => Value::Int(i),
            Lit::Text(s) => Value::Text(s),
        }
    }
}

pub struct Shape {
    /// The tokens with each lifted constant written as a marker of its
    /// type: equal keys mean the same statement up to those constants.
    pub key: String,
    pub lits: Vec<Lit>,
    /// The tokens with the constants replaced by `$1`, `$2`, ... (ending in
    /// Eof) and their offsets in the query text, and whether a semicolon
    /// ended the statement.
    toks: Vec<(Token, usize)>,
    semicolon: bool,
}

impl Shape {
    /// The statement with the constants as parameters.
    pub fn parse(toks: Vec<(Token, usize)>, semicolon: bool) -> crate::error::Result<crate::ast::Statement> {
        let (tokens, pos) = toks.into_iter().unzip();
        crate::parser::parse_tokens(tokens, pos, semicolon)
    }

    /// (key, constants, tokens, semicolon): the tokens and flag are what
    /// `Shape::parse` takes.
    pub fn into_parts(self) -> (String, Vec<Lit>, Vec<(Token, usize)>, bool) {
        (self.key, self.lits, self.toks, self.semicolon)
    }
}

/// Keywords that end an ORDER BY / GROUP BY list (an integer there is a
/// column position, not a value, and stays in the key as written).
const ENDS_BY_LIST: &[&str] = &[
    "having", "limit", "offset", "fetch", "window", "union", "intersect", "except", "for", "from", "where", "select", "on", "using",
    "rows", "range", "groups", "returning", "join", "values",
];

/// Types whose modifiers are integers in parentheses: those integers are
/// part of the type, not values, and stay in the key.
const TYPMOD_TYPES: &[&str] =
    &["numeric", "decimal", "varchar", "char", "character", "varying", "bpchar", "bit", "varbit", "time", "timestamp", "timestamptz", "interval", "float"];

/// The shape of a single SELECT-like statement with at least one constant
/// to take out, or None (several statements, parameters already in the
/// text, a lexical error, nothing to take out).
pub fn shape(sql: &str) -> Option<Shape> {
    let toks = Lexer::tokenize_pos(sql).ok()?;
    match toks.first() {
        Some((Token::Ident(w), _)) if w == "select" || w == "with" => {}
        Some((Token::LParen, _)) => {}
        _ => return None,
    }
    let mut key = String::with_capacity(sql.len());
    // indexes of the tokens taken out, and how they are typed
    let mut lifted: Vec<(usize, char)> = Vec::new();
    let mut semicolon = false;
    let mut depth = 0usize;
    // paren depth of the ORDER BY / GROUP BY list being read, if any
    let mut by_list: Option<usize> = None;
    // paren depth of a type modifier list (numeric(10,2), varchar(20))
    let mut typmod: Option<usize> = None;
    let mut prev: Option<&Token> = None;
    let n = toks.len();
    for (i, (t, _)) in toks.iter().enumerate() {
        if semicolon && *t != Token::Eof {
            return None;
        }
        let marker = match t {
            Token::Integer(v) => {
                let position = typmod == Some(depth)
                    || match prev {
                        Some(Token::Ident(w)) if w == "by" => true,
                        Some(Token::Comma) => by_list == Some(depth),
                        _ => false,
                    };
                match i32::try_from(*v) {
                    _ if position => None,
                    Ok(_) => Some('\u{1}'),
                    Err(_) => Some('\u{2}'),
                }
            }
            Token::String(_) => Some('\u{3}'),
            _ => None,
        };
        match t {
            Token::Param(_) => return None,
            Token::Semicolon => {
                // only a final one
                if i + 2 != n {
                    return None;
                }
                semicolon = true;
                prev = Some(t);
                continue;
            }
            Token::LParen => {
                depth += 1;
                if matches!(prev, Some(Token::Ident(w)) if TYPMOD_TYPES.contains(&w.as_str())) {
                    typmod = Some(depth);
                }
            }
            Token::RParen => {
                if typmod == Some(depth) {
                    typmod = None;
                }
                depth = depth.saturating_sub(1);
                if by_list.is_some_and(|d| d > depth) {
                    by_list = None;
                }
            }
            Token::Ident(w) if w == "by" => by_list = Some(depth),
            Token::Ident(w) if by_list == Some(depth) && ENDS_BY_LIST.contains(&w.as_str()) => by_list = None,
            _ => {}
        }
        match marker {
            Some(m) => {
                key.push(m);
                lifted.push((i, m));
            }
            None => push_token(&mut key, t),
        }
        key.push('\0');
        prev = Some(t);
    }
    if lifted.is_empty() {
        return None;
    }
    let mut toks = toks;
    let mut lits = Vec::with_capacity(lifted.len());
    for (k, (i, _)) in lifted.into_iter().enumerate() {
        match std::mem::replace(&mut toks[i].0, Token::Param(k as u32 + 1)) {
            Token::Integer(v) => lits.push(Lit::Int(v)),
            Token::String(s) => lits.push(Lit::Text(s)),
            _ => unreachable!(),
        }
    }
    if semicolon {
        toks.remove(n - 2);
    }
    Some(Shape { key, lits, toks, semicolon })
}

fn push_token(key: &mut String, t: &Token) {
    use std::fmt::Write;
    match t {
        Token::Ident(s) => key.push_str(s),
        Token::QuotedIdent(s) => {
            key.push('"');
            key.push_str(s);
        }
        Token::Integer(v) => {
            let _ = write!(key, "#{v}");
        }
        Token::Number(s) => {
            key.push('#');
            key.push_str(s);
        }
        Token::String(s) => {
            key.push('\'');
            key.push_str(s);
        }
        Token::Param(v) => {
            let _ = write!(key, "${v}");
        }
        Token::Op(s) => {
            key.push('~');
            key.push_str(s);
        }
        Token::LParen => key.push('('),
        Token::RParen => key.push(')'),
        Token::LBracket => key.push('['),
        Token::RBracket => key.push(']'),
        Token::Comma => key.push(','),
        Token::Semicolon => key.push(';'),
        Token::Dot => key.push('.'),
        Token::DoubleColon => key.push_str("::"),
        Token::Colon => key.push(':'),
        Token::Eof => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constants_are_taken_out() {
        let a = shape("select * from t where id = 42 and name = 'x'").unwrap();
        let b = shape("SELECT *\n  FROM t WHERE id = 7 AND name = 'it''s'").unwrap();
        assert_eq!(a.key, b.key);
        assert_eq!(a.lits, vec![Lit::Int(42), Lit::Text("x".into())]);
        assert_eq!(b.lits, vec![Lit::Int(7), Lit::Text("it's".into())]);
        // int8 constants are a different shape
        let c = shape("select * from t where id = 5000000000 and name = 'x'").unwrap();
        assert_ne!(a.key, c.key);
    }

    #[test]
    fn positions_stay_in_the_key() {
        let a = shape("select a, b from t where a = 1 order by 1, 2").unwrap();
        let b = shape("select a, b from t where a = 1 order by 2, 1").unwrap();
        assert_ne!(a.key, b.key);
        assert_eq!(a.lits, vec![Lit::Int(1)]);
        let g = shape("select a, count(*) from t where b > 3 group by 1 having count(*) > 2 limit 10").unwrap();
        assert_eq!(g.lits, vec![Lit::Int(3), Lit::Int(2), Lit::Int(10)]);
        // type modifiers stay
        let t = shape("select x::numeric(10,2), y::varchar(20) from t where z = 3").unwrap();
        assert_eq!(t.lits, vec![Lit::Int(3)]);
        let f = shape("select round(x, 2) from t").unwrap();
        assert_eq!(f.lits, vec![Lit::Int(2)]);
        // decimals stay too
        let d = shape("select * from t where x = 1.5 and y = 2").unwrap();
        assert_ne!(d.key, shape("select * from t where x = 2.5 and y = 2").unwrap().key);
    }

    #[test]
    fn not_shaped() {
        assert!(shape("select 1; select 2").is_none());
        assert!(shape("select * from t where id = $1").is_none());
        assert!(shape("select * from t").is_none());
        assert!(shape("insert into t values (1)").is_none());
        assert!(shape("select 1;").is_some());
        assert!(shape("select 'unterminated").is_none());
    }
}
