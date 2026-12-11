//! SQL lexer (corresponds to PostgreSQL's `parser/scan.l`).

use crate::error::{PgError, Result};

#[derive(Debug, Clone, PartialEq)]
pub enum Token {
    /// Unquoted identifier or keyword, lowercased.
    Ident(String),
    /// "Quoted identifier", case preserved.
    QuotedIdent(String),
    Integer(i64),
    Number(String),
    String(String),
    Param(u32),
    Op(String),
    LParen,
    RParen,
    LBracket,
    RBracket,
    Comma,
    Semicolon,
    Dot,
    DoubleColon,
    Colon,
    Eof,
}

impl Token {
    pub fn is_keyword(&self, kw: &str) -> bool {
        matches!(self, Token::Ident(s) if s == kw)
    }
}

pub struct Lexer<'a> {
    src: &'a [u8],
    pos: usize,
}

const OP_CHARS: &[u8] = b"+-*/<>=~!@#%^&|`?";

impl<'a> Lexer<'a> {
    pub fn new(src: &'a str) -> Self {
        Lexer {
            src: src.as_bytes(),
            pos: 0,
        }
    }

    pub fn tokenize(src: &str) -> Result<Vec<Token>> {
        Ok(Self::tokenize_pos(src)?.into_iter().map(|(t, _)| t).collect())
    }

    /// Tokens with the byte offset where each starts.
    pub fn tokenize_pos(src: &str) -> Result<Vec<(Token, usize)>> {
        let mut lx = Lexer::new(src);
        let mut out = Vec::new();
        loop {
            lx.skip_ws_and_comments()?;
            let start = lx.pos;
            let t = lx.next_token().map_err(|e| if e.position.is_none() { e.at(start) } else { e })?;
            let eof = t == Token::Eof;
            out.push((t, start));
            if eof {
                break;
            }
        }
        Ok(rewrite_operator_syntax(out))
    }

    fn peek(&self) -> Option<u8> {
        self.src.get(self.pos).copied()
    }

    fn peek_at(&self, off: usize) -> Option<u8> {
        self.src.get(self.pos + off).copied()
    }

    fn skip_ws_and_comments(&mut self) -> Result<()> {
        loop {
            match self.peek() {
                Some(c) if c.is_ascii_whitespace() => self.pos += 1,
                Some(b'-') if self.peek_at(1) == Some(b'-') => {
                    while let Some(c) = self.peek() {
                        if c == b'\n' {
                            break;
                        }
                        self.pos += 1;
                    }
                }
                Some(b'/') if self.peek_at(1) == Some(b'*') => {
                    // Nested block comments, as in PostgreSQL.
                    self.pos += 2;
                    let mut depth = 1;
                    while depth > 0 {
                        match (self.peek(), self.peek_at(1)) {
                            (Some(b'*'), Some(b'/')) => {
                                depth -= 1;
                                self.pos += 2;
                            }
                            (Some(b'/'), Some(b'*')) => {
                                depth += 1;
                                self.pos += 2;
                            }
                            (Some(_), _) => self.pos += 1,
                            (None, _) => {
                                return Err(PgError::syntax("unterminated /* comment"))
                            }
                        }
                    }
                }
                _ => return Ok(()),
            }
        }
    }

    fn text(&self, start: usize) -> String {
        String::from_utf8_lossy(&self.src[start..self.pos]).into_owned()
    }

    fn next_token(&mut self) -> Result<Token> {
        self.skip_ws_and_comments()?;
        let start = self.pos;
        let c = match self.peek() {
            None => return Ok(Token::Eof),
            Some(c) => c,
        };
        // E'...' escape strings
        if (c == b'e' || c == b'E') && self.peek_at(1) == Some(b'\'') {
            self.pos += 1;
            return self.string_literal(true);
        }
        if c.is_ascii_alphabetic() || c == b'_' || c >= 0x80 {
            while let Some(c) = self.peek() {
                if c.is_ascii_alphanumeric() || c == b'_' || c == b'$' || c >= 0x80 {
                    self.pos += 1;
                } else {
                    break;
                }
            }
            return Ok(Token::Ident(self.text(start).to_lowercase()));
        }
        if c.is_ascii_digit() || (c == b'.' && self.peek_at(1).is_some_and(|d| d.is_ascii_digit())) {
            return self.number();
        }
        match c {
            b'\'' => self.string_literal(false),
            b'"' => {
                self.pos += 1;
                let mut s = Vec::new();
                loop {
                    match self.peek() {
                        None => return Err(PgError::syntax("unterminated quoted identifier")),
                        Some(b'"') if self.peek_at(1) == Some(b'"') => {
                            s.push(b'"');
                            self.pos += 2;
                        }
                        Some(b'"') => {
                            self.pos += 1;
                            break;
                        }
                        Some(c) => {
                            s.push(c);
                            self.pos += 1;
                        }
                    }
                }
                if s.is_empty() {
                    return Err(PgError::syntax("zero-length delimited identifier"));
                }
                Ok(Token::QuotedIdent(String::from_utf8_lossy(&s).into_owned()))
            }
            b'$' if self.peek_at(1).is_some_and(|d| d.is_ascii_digit()) => {
                self.pos += 1;
                let s = self.pos;
                while self.peek().is_some_and(|d| d.is_ascii_digit()) {
                    self.pos += 1;
                }
                let n = self.text(s).parse().map_err(|_| PgError::syntax("bad parameter"))?;
                Ok(Token::Param(n))
            }
            b'$' => self.dollar_string(),
            b'(' => {
                self.pos += 1;
                Ok(Token::LParen)
            }
            b')' => {
                self.pos += 1;
                Ok(Token::RParen)
            }
            b'[' => {
                self.pos += 1;
                Ok(Token::LBracket)
            }
            b']' => {
                self.pos += 1;
                Ok(Token::RBracket)
            }
            b',' => {
                self.pos += 1;
                Ok(Token::Comma)
            }
            b';' => {
                self.pos += 1;
                Ok(Token::Semicolon)
            }
            b'.' => {
                self.pos += 1;
                Ok(Token::Dot)
            }
            b':' if self.peek_at(1) == Some(b':') => {
                self.pos += 2;
                Ok(Token::DoubleColon)
            }
            b':' => {
                self.pos += 1;
                Ok(Token::Colon)
            }
            c if OP_CHARS.contains(&c) => {
                while let Some(c) = self.peek() {
                    if !OP_CHARS.contains(&c) {
                        break;
                    }
                    // stop before a comment start
                    if (c == b'-' && self.peek_at(1) == Some(b'-'))
                        || (c == b'/' && self.peek_at(1) == Some(b'*'))
                    {
                        if self.pos > start {
                            break;
                        }
                    }
                    self.pos += 1;
                }
                let mut op = self.text(start);
                // As in scan.l: a multi-char operator may not end in + or -
                // unless it contains ~ ! @ # % ^ & | ` ?
                if op.len() > 1 && !op.chars().any(|c| "~!@#%^&|`?".contains(c)) {
                    while op.len() > 1 && (op.ends_with('+') || op.ends_with('-')) {
                        op.pop();
                        self.pos -= 1;
                    }
                }
                Ok(Token::Op(op))
            }
            _ => Err(PgError::syntax(format!(
                "syntax error at or near \"{}\"",
                c as char
            ))),
        }
    }

    fn number(&mut self) -> Result<Token> {
        let start = self.pos;
        let mut is_float = false;
        while self.peek().is_some_and(|d| d.is_ascii_digit() || d == b'_') {
            self.pos += 1;
        }
        if self.peek() == Some(b'.') && self.peek_at(1) != Some(b'.') {
            is_float = true;
            self.pos += 1;
            while self.peek().is_some_and(|d| d.is_ascii_digit()) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e') | Some(b'E')) {
            let save = self.pos;
            self.pos += 1;
            if matches!(self.peek(), Some(b'+') | Some(b'-')) {
                self.pos += 1;
            }
            if self.peek().is_some_and(|d| d.is_ascii_digit()) {
                is_float = true;
                while self.peek().is_some_and(|d| d.is_ascii_digit()) {
                    self.pos += 1;
                }
            } else {
                self.pos = save;
            }
        }
        let raw = &self.src[start..self.pos];
        if !is_float && raw.len() <= 18 && raw.iter().all(|d| d.is_ascii_digit()) {
            // plain digits that fit in an i64: no string to build
            return Ok(Token::Integer(raw.iter().fold(0i64, |n, d| n * 10 + (d - b'0') as i64)));
        }
        let text = self.text(start).replace('_', "");
        if !is_float {
            if let Ok(i) = text.parse::<i64>() {
                return Ok(Token::Integer(i));
            }
        }
        Ok(Token::Number(text))
    }

    fn string_literal(&mut self, escape: bool) -> Result<Token> {
        // at opening quote
        self.pos += 1;
        let mut s: Vec<u8> = Vec::new();
        loop {
            match self.peek() {
                None => return Err(PgError::syntax("unterminated quoted string")),
                Some(b'\'') if self.peek_at(1) == Some(b'\'') => {
                    s.push(b'\'');
                    self.pos += 2;
                }
                Some(b'\'') => {
                    self.pos += 1;
                    // String continuation: 'a'\n'b' == 'ab'
                    let save = self.pos;
                    let mut saw_newline = false;
                    while let Some(c) = self.peek() {
                        if c.is_ascii_whitespace() {
                            if c == b'\n' {
                                saw_newline = true;
                            }
                            self.pos += 1;
                        } else {
                            break;
                        }
                    }
                    if saw_newline && self.peek() == Some(b'\'') {
                        self.pos += 1;
                        continue;
                    }
                    self.pos = save;
                    break;
                }
                Some(b'\\') if escape => {
                    self.pos += 1;
                    let c = self.peek().ok_or_else(|| PgError::syntax("unterminated quoted string"))?;
                    self.pos += 1;
                    match c {
                        b'n' => s.push(b'\n'),
                        b't' => s.push(b'\t'),
                        b'r' => s.push(b'\r'),
                        b'b' => s.push(8),
                        b'f' => s.push(12),
                        other => s.push(other),
                    }
                }
                Some(c) => {
                    s.push(c);
                    self.pos += 1;
                }
            }
        }
        Ok(Token::String(String::from_utf8_lossy(&s).into_owned()))
    }

    fn dollar_string(&mut self) -> Result<Token> {
        // $tag$ ... $tag$
        let start = self.pos;
        self.pos += 1;
        while self.peek().is_some_and(|c| c.is_ascii_alphanumeric() || c == b'_') {
            self.pos += 1;
        }
        if self.peek() != Some(b'$') {
            return Err(PgError::syntax("syntax error at or near \"$\""));
        }
        self.pos += 1;
        let tag = self.src[start..self.pos].to_vec();
        let body_start = self.pos;
        while self.pos + tag.len() <= self.src.len() {
            if self.src[self.pos..self.pos + tag.len()] == tag[..] {
                let body = String::from_utf8_lossy(&self.src[body_start..self.pos]).into_owned();
                self.pos += tag.len();
                return Ok(Token::String(body));
            }
            self.pos += 1;
        }
        Err(PgError::syntax("unterminated dollar-quoted string"))
    }
}

/// The tokens of one statement, with positions.
pub struct StmtTokens {
    pub tokens: Vec<Token>,
    pub pos: Vec<usize>,
    /// Whether the statement was terminated by a semicolon (at `pos` of the
    /// final Eof token).
    pub semicolon: bool,
}

/// Split a query string into individual statements on top-level semicolons.
pub fn split_statements(sql: &str) -> Result<Vec<StmtTokens>> {
    let tokens = Lexer::tokenize_pos(sql)?;
    let mut out = Vec::new();
    let mut cur: Vec<(Token, usize)> = Vec::new();
    for (t, p) in tokens {
        match t {
            Token::Semicolon | Token::Eof => {
                if !cur.is_empty() {
                    let semicolon = t == Token::Semicolon;
                    cur.push((Token::Eof, p));
                    let (tokens, pos) = std::mem::take(&mut cur).into_iter().unzip();
                    out.push(StmtTokens { tokens, pos, semicolon });
                }
            }
            t => cur.push((t, p)),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basic_tokens() {
        let t = Lexer::tokenize("SELECT a, 'it''s', 1.5, 42 FROM \"T\" -- c\n;").unwrap();
        assert_eq!(
            t,
            vec![
                Token::Ident("select".into()),
                Token::Ident("a".into()),
                Token::Comma,
                Token::String("it's".into()),
                Token::Comma,
                Token::Number("1.5".into()),
                Token::Comma,
                Token::Integer(42),
                Token::Ident("from".into()),
                Token::QuotedIdent("T".into()),
                Token::Semicolon,
                Token::Eof
            ]
        );
    }

    #[test]
    fn operators_and_casts() {
        let t = Lexer::tokenize("a<>b::int >= -1 $$x$$ /* nested /* c */ */ E'a\\nb'").unwrap();
        assert_eq!(t[1], Token::Op("<>".into()));
        assert_eq!(t[3], Token::DoubleColon);
        assert_eq!(t[5], Token::Op(">=".into()));
        assert_eq!(t[6], Token::Op("-".into()));
        assert_eq!(t[8], Token::String("x".into()));
        assert_eq!(t[9], Token::String("a\nb".into()));
    }

    #[test]
    fn split() {
        let s = split_statements("select 1; select ';'; ;").unwrap();
        assert_eq!(s.len(), 2);
    }
}

/// `OPERATOR(pg_catalog.~)` is the operator itself, and `COLLATE name`
/// (collation names are accepted and ignored; the collation is always "C").
fn rewrite_operator_syntax(toks: Vec<(Token, usize)>) -> Vec<(Token, usize)> {
    let mut out: Vec<(Token, usize)> = Vec::with_capacity(toks.len());
    let mut i = 0;
    while i < toks.len() {
        if toks[i].0.is_keyword("operator") && matches!(toks.get(i + 1), Some((Token::LParen, _))) {
            // operator ( [schema .] op )
            let mut j = i + 2;
            while matches!((toks.get(j), toks.get(j + 1)), (Some((Token::Ident(_) | Token::QuotedIdent(_), _)), Some((Token::Dot, _)))) {
                j += 2;
            }
            if let (Some((Token::Op(op), _)), Some((Token::RParen, _))) = (toks.get(j), toks.get(j + 1)) {
                out.push((Token::Op(op.clone()), toks[i].1));
                i = j + 2;
                continue;
            }
        }
        if toks[i].0.is_keyword("collate") && matches!(toks.get(i + 1), Some((Token::Ident(_) | Token::QuotedIdent(_), _))) {
            let mut j = i + 2;
            while matches!((toks.get(j), toks.get(j + 1)), (Some((Token::Dot, _)), Some((Token::Ident(_) | Token::QuotedIdent(_), _)))) {
                j += 2;
            }
            i = j;
            continue;
        }
        out.push(toks[i].clone());
        i += 1;
    }
    out
}
