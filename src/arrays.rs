//! Array literal parsing and output (utils/adt/arrayfuncs.c).

use crate::error::{PgError, Result};

/// A parsed array literal: nested lists of optional element texts.
#[derive(Debug, Clone, PartialEq)]
pub enum Item {
    Elem(Option<String>),
    List(Vec<Item>),
}

fn malformed(s: &str, detail: &str) -> PgError {
    PgError::new("22P02", format!("malformed array literal: \"{s}\"")).with_detail(detail.to_string())
}

pub fn parse_literal(s: &str) -> Result<Item> {
    let t = s.trim();
    // optional dimension decoration: [1:3]={1,2,3}
    let t = if t.starts_with('[') {
        match t.find('=') {
            Some(i) => t[i + 1..].trim(),
            None => return Err(malformed(s, "Missing \"=\" after array dimensions.")),
        }
    } else {
        t
    };
    let b: Vec<char> = t.chars().collect();
    if b.first() != Some(&'{') {
        return Err(malformed(s, "Array value must start with \"{\" or dimension information."));
    }
    let mut i = 0;
    let item = list(&b, &mut i, s)?;
    while i < b.len() && b[i].is_whitespace() {
        i += 1;
    }
    if i < b.len() {
        return Err(malformed(s, "Junk after closing right brace."));
    }
    Ok(item)
}

fn list(b: &[char], i: &mut usize, whole: &str) -> Result<Item> {
    *i += 1; // {
    let mut out = Vec::new();
    loop {
        while *i < b.len() && b[*i].is_whitespace() {
            *i += 1;
        }
        match b.get(*i) {
            None => return Err(malformed(whole, "Unexpected end of input.")),
            Some('}') => {
                *i += 1;
                return Ok(Item::List(out));
            }
            Some('{') => out.push(list(b, i, whole)?),
            Some('"') => {
                *i += 1;
                let mut e = String::new();
                loop {
                    match b.get(*i) {
                        None => return Err(malformed(whole, "Unexpected end of input.")),
                        Some('"') => {
                            *i += 1;
                            break;
                        }
                        Some('\\') => {
                            *i += 1;
                            if let Some(c) = b.get(*i) {
                                e.push(*c);
                                *i += 1;
                            }
                        }
                        Some(c) => {
                            e.push(*c);
                            *i += 1;
                        }
                    }
                }
                out.push(Item::Elem(Some(e)));
            }
            Some(_) => {
                let mut e = String::new();
                while let Some(&c) = b.get(*i) {
                    if c == ',' || c == '}' {
                        break;
                    }
                    if c == '\\' {
                        *i += 1;
                        if let Some(&n) = b.get(*i) {
                            e.push(n);
                            *i += 1;
                        }
                        continue;
                    }
                    if c == '{' || c == '"' {
                        return Err(malformed(whole, "Unexpected array element."));
                    }
                    e.push(c);
                    *i += 1;
                }
                let e = e.trim_end().to_string();
                if e.eq_ignore_ascii_case("null") {
                    out.push(Item::Elem(None));
                } else {
                    out.push(Item::Elem(Some(e)));
                }
            }
        }
        while *i < b.len() && b[*i].is_whitespace() {
            *i += 1;
        }
        match b.get(*i) {
            Some(',') => *i += 1,
            Some('}') => {}
            None => return Err(malformed(whole, "Unexpected end of input.")),
            _ => return Err(malformed(whole, "Unexpected array element.")),
        }
    }
}

/// Quote an element for array output when needed.
pub fn quote_elem(s: &str) -> String {
    let needs = s.is_empty()
        || s.eq_ignore_ascii_case("null")
        || s.chars().any(|c| matches!(c, '"' | '\\' | '{' | '}' | ',') || c.is_whitespace());
    if !needs {
        return s.to_string();
    }
    let mut o = String::from("\"");
    for c in s.chars() {
        if c == '"' || c == '\\' {
            o.push('\\');
        }
        o.push(c);
    }
    o.push('"');
    o
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse() {
        let it = parse_literal("{1,\"a b\",NULL,{2,3}}").unwrap();
        let Item::List(v) = it else { panic!() };
        assert_eq!(v.len(), 4);
        assert_eq!(v[2], Item::Elem(None));
        assert!(parse_literal("{1,2").is_err());
        assert!(parse_literal("1,2").is_err());
    }
}
