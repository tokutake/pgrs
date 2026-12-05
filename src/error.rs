//! Error reporting (corresponds to PostgreSQL's `elog.c` / ereport).

use std::fmt;

#[derive(Debug, Clone, PartialEq)]
pub struct PgError {
    /// SQLSTATE code, e.g. "42601".
    pub code: String,
    pub message: String,
    pub severity: &'static str,
    pub detail: Option<String>,
    pub hint: Option<String>,
    /// Byte offset into the query string (reported as a character position).
    pub position: Option<usize>,
}

impl PgError {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        PgError {
            code: code.to_string(),
            message: message.into(),
            severity: "ERROR",
            detail: None,
            hint: None,
            position: None,
        }
    }

    pub fn with_detail(mut self, d: impl Into<String>) -> Self {
        self.detail = Some(d.into());
        self
    }

    /// Attach a byte position unless one is already set.
    pub fn at(mut self, pos: usize) -> Self {
        if self.position.is_none() {
            self.position = Some(pos);
        }
        self
    }

    pub fn at_loc(self, loc: crate::ast::Loc) -> Self {
        match loc.0 {
            Some(p) => self.at(p),
            None => self,
        }
    }

    pub fn with_hint(mut self, h: impl Into<String>) -> Self {
        self.hint = Some(h.into());
        self
    }

    /// Internal signal: the statement must wait for transaction `xid`.
    pub fn wait_for(xid: u64) -> Self {
        Self::new(WAIT_CODE, xid.to_string())
    }

    /// Internal signal: re-run the statement with a fresh snapshot.
    pub fn retry() -> Self {
        Self::new(RETRY_CODE, "concurrent update, retrying")
    }

    pub fn syntax(message: impl Into<String>) -> Self {
        Self::new("42601", message)
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new("XX000", message)
    }
}

impl fmt::Display for PgError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:  {}", self.severity, self.message)
    }
}

impl std::error::Error for PgError {}

impl From<std::io::Error> for PgError {
    fn from(e: std::io::Error) -> Self {
        PgError::new("58030", format!("I/O error: {e}"))
    }
}

pub const WAIT_CODE: &str = "!WAIT";
pub const RETRY_CODE: &str = "!RETRY";

pub type Result<T> = std::result::Result<T, PgError>;
