//! Recursive-descent SQL parser (corresponds to PostgreSQL's `parser/gram.y`).

use crate::ast::*;
use crate::error::{PgError, Result};
use crate::lexer::{split_statements, Token};
use crate::types::{DataType, Value};

/// Keywords that cannot be used as bare column aliases / table aliases.
const RESERVED: &[&str] = &[
    "all", "and", "any", "as", "asc", "both", "case", "cast", "check", "collate", "column",
    "constraint", "create", "cross", "default", "desc", "distinct", "do", "else", "end",
    "except", "false", "fetch", "for", "foreign", "from", "full", "group", "having", "in",
    "inner", "intersect", "into", "is", "join", "left", "limit", "natural", "not", "null",
    "offset", "on", "only", "or", "order", "primary", "references", "returning", "right",
    "select", "some", "table", "then", "to", "true", "union", "unique", "user", "using",
    "values", "when", "where", "with", "window", "outer", "like", "ilike", "between",
    "isnull", "notnull",
];

pub fn parse_sql(sql: &str) -> Result<Vec<Statement>> {
    let mut out = Vec::new();
    for st in split_statements(sql)? {
        let mut p = Parser { tokens: st.tokens, positions: st.pos, semicolon: st.semicolon, pos: 0 };
        let stmt = p.parse_statement()?;
        if p.peek() != &Token::Eof {
            return Err(p.unexpected());
        }
        out.push(stmt);
    }
    Ok(out)
}

/// Parse one statement from its tokens (ending in Eof) and their byte
/// offsets in the query text.
pub fn parse_tokens(tokens: Vec<Token>, positions: Vec<usize>, semicolon: bool) -> Result<Statement> {
    let mut p = Parser { tokens, positions, semicolon, pos: 0 };
    let stmt = p.parse_statement()?;
    if p.peek() != &Token::Eof {
        return Err(p.unexpected());
    }
    Ok(stmt)
}

pub struct Parser {
    tokens: Vec<Token>,
    positions: Vec<usize>,
    semicolon: bool,
    pos: usize,
}

impl Parser {
    pub fn from_tokens(tokens: Vec<Token>) -> Self {
        let n = tokens.len();
        Parser { tokens, positions: vec![0; n], semicolon: false, pos: 0 }
    }

    /// Byte offset of the current token.
    fn here(&self) -> Loc {
        Loc::at(self.positions[self.pos.min(self.positions.len() - 1)])
    }

    /// Byte offset of the previous token.

    fn peek(&self) -> &Token {
        &self.tokens[self.pos.min(self.tokens.len() - 1)]
    }

    fn peek_n(&self, n: usize) -> &Token {
        &self.tokens[(self.pos + n).min(self.tokens.len() - 1)]
    }

    fn next(&mut self) -> Token {
        let t = self.peek().clone();
        if self.pos < self.tokens.len() {
            self.pos += 1;
        }
        t
    }

    fn unexpected(&self) -> PgError {
        let p = self.positions[self.pos.min(self.positions.len() - 1)];
        match self.peek() {
            Token::Eof if self.semicolon => PgError::syntax("syntax error at or near \";\"").at(p),
            Token::Eof => PgError::syntax("syntax error at end of input").at(p),
            t => PgError::syntax(format!("syntax error at or near \"{}\"", token_text(t))).at(p),
        }
    }

    fn at_kw(&self, kw: &str) -> bool {
        self.peek().is_keyword(kw)
    }

    fn eat_kw(&mut self, kw: &str) -> bool {
        if self.at_kw(kw) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn eat_kws(&mut self, kws: &[&str]) -> bool {
        for (i, k) in kws.iter().enumerate() {
            if !self.peek_n(i).is_keyword(k) {
                return false;
            }
        }
        self.pos += kws.len();
        true
    }

    fn expect_kw(&mut self, kw: &str) -> Result<()> {
        if self.eat_kw(kw) {
            Ok(())
        } else {
            Err(self.unexpected())
        }
    }

    fn eat(&mut self, t: &Token) -> bool {
        if self.peek() == t {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn expect(&mut self, t: &Token) -> Result<()> {
        if self.eat(t) {
            Ok(())
        } else {
            Err(self.unexpected())
        }
    }

    fn eat_op(&mut self, op: &str) -> bool {
        if matches!(self.peek(), Token::Op(o) if o == op) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn ident(&mut self) -> Result<String> {
        match self.next() {
            Token::Ident(s) | Token::QuotedIdent(s) => Ok(s),
            _ => {
                self.pos -= 1;
                Err(self.unexpected())
            }
        }
    }

    /// Possibly schema-qualified name; the schema is dropped (public only).
    fn object_name(&mut self) -> Result<String> {
        if matches!(self.peek(), Token::Ident(s) if RESERVED.contains(&s.as_str())) {
            return Err(self.unexpected());
        }
        let mut name = self.ident()?;
        while self.eat(&Token::Dot) {
            name = self.ident()?;
        }
        Ok(name)
    }

    fn ident_list(&mut self) -> Result<Vec<String>> {
        let mut v = vec![self.ident()?];
        while self.eat(&Token::Comma) {
            v.push(self.ident()?);
        }
        Ok(v)
    }

    fn paren_ident_list_locs(&mut self) -> Result<(Vec<String>, Vec<Loc>)> {
        self.expect(&Token::LParen)?;
        let mut names = Vec::new();
        let mut locs = Vec::new();
        loop {
            locs.push(self.here());
            names.push(self.ident()?);
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        self.expect(&Token::RParen)?;
        Ok((names, locs))
    }

    fn paren_ident_list(&mut self) -> Result<Vec<String>> {
        self.expect(&Token::LParen)?;
        let v = self.ident_list()?;
        self.expect(&Token::RParen)?;
        Ok(v)
    }

    pub fn parse_statement(&mut self) -> Result<Statement> {
        let t = self.peek().clone();
        let kw = match &t {
            Token::Ident(s) => s.as_str(),
            Token::LParen => return Ok(Statement::Select(Box::new(self.parse_query()?))),
            Token::Eof => return Ok(Statement::Empty),
            _ => return Err(self.unexpected()),
        };
        match kw {
            "select" | "with" | "values" | "table" => {
                Ok(Statement::Select(Box::new(self.parse_query()?)))
            }
            "insert" => self.parse_insert(),
            "update" => self.parse_update(),
            "delete" => self.parse_delete(),
            "create" => self.parse_create(),
            "drop" => self.parse_drop(),
            "alter" => self.parse_alter(),
            "truncate" => {
                self.next();
                self.eat_kw("table");
                let mut tables = vec![self.object_name()?];
                while self.eat(&Token::Comma) {
                    tables.push(self.object_name()?);
                }
                Ok(Statement::Truncate { tables })
            }
            "begin" | "start" => {
                let start = kw == "start";
                self.next();
                if start {
                    self.expect_kw("transaction")?;
                } else {
                    let _ = self.eat_kw("transaction") || self.eat_kw("work");
                }
                let level = self.parse_tx_modes()?;
                Ok(match level {
                    Some(level) => Statement::BeginIso { start, level },
                    None if start => Statement::StartTransaction,
                    None => Statement::Begin,
                })
            }
            "commit" | "end" => {
                self.next();
                self.eat_kw("transaction");
                self.eat_kw("work");
                Ok(Statement::Commit)
            }
            "rollback" | "abort" => {
                self.next();
                self.eat_kw("transaction");
                self.eat_kw("work");
                if self.eat_kw("to") {
                    self.eat_kw("savepoint");
                    return Ok(Statement::RollbackTo(self.ident()?));
                }
                Ok(Statement::Rollback)
            }
            "copy" => self.parse_copy(),
            "savepoint" => {
                self.next();
                Ok(Statement::Savepoint(self.ident()?))
            }
            "release" => {
                self.next();
                self.eat_kw("savepoint");
                Ok(Statement::ReleaseSavepoint(self.ident()?))
            }
            "set" => {
                self.next();
                if self.at_kw("transaction") {
                    self.next();
                    return match self.parse_tx_modes()? {
                        Some(level) => Ok(Statement::SetTransaction { level }),
                        None => Ok(Statement::Empty),
                    };
                }
                if self.eat_kws(&["session", "characteristics", "as", "transaction"]) {
                    return Ok(match self.parse_tx_modes()? {
                        Some(level) => Statement::Set { name: "default_transaction_isolation".into(), value: level },
                        None => Statement::Empty,
                    });
                }
                self.eat_kw("session");
                self.eat_kw("local");
                let name = self.object_name()?;
                if !self.eat_kw("to") && !self.eat_op("=") {
                    return Err(self.unexpected());
                }
                let mut parts = Vec::new();
                while self.peek() != &Token::Eof {
                    parts.push(token_text(&self.next()));
                }
                Ok(Statement::Set {
                    name,
                    value: parts.join(""),
                })
            }
            "show" => {
                self.next();
                let mut name = self.ident()?;
                if name == "transaction" && self.eat_kws(&["isolation", "level"]) {
                    name = "transaction_isolation".into();
                }
                Ok(Statement::Show { name })
            }
            "explain" => {
                self.next();
                self.eat_kw("analyze");
                self.eat_kw("verbose");
                Ok(Statement::Explain(Box::new(self.parse_statement()?)))
            }
            _ => Err(self.unexpected()),
        }
    }

    fn parse_copy(&mut self) -> Result<Statement> {
        self.expect_kw("copy")?;
        let (table, columns, query) = if self.eat(&Token::LParen) {
            let q = self.parse_query()?;
            self.expect(&Token::RParen)?;
            (String::new(), None, Some(Box::new(q)))
        } else {
            let t = self.object_name()?;
            let cols = if self.peek() == &Token::LParen { Some(self.paren_ident_list()?) } else { None };
            (t, cols, None)
        };
        let from = if self.eat_kw("from") {
            true
        } else if self.eat_kw("to") {
            false
        } else {
            return Err(self.unexpected());
        };
        if from && query.is_some() {
            return Err(self.unexpected());
        }
        if !(self.eat_kw("stdin") && from || self.eat_kw("stdout") && !from) {
            if matches!(self.peek(), Token::String(_)) || self.at_kw("program") {
                return Err(PgError::new("0A000", "COPY from/to a server file or program is not supported; use STDIN / STDOUT"));
            }
            return Err(self.unexpected());
        }
        let mut c = CopyStmt { table, columns, query, from, csv: false, header: false, delimiter: '\t', null: "\\N".into(), quote: '"' };
        let mut delim_set = false;
        let mut null_set = false;
        let str_arg = |p: &mut Self| -> Result<String> {
            p.eat_kw("as");
            match p.next() {
                Token::String(s) => Ok(s),
                _ => Err(p.unexpected()),
            }
        };
        let paren = self.peek() == &Token::LParen || (self.at_kw("with") && matches!(self.peek_n(1), Token::LParen));
        if paren {
            self.eat_kw("with");
            self.expect(&Token::LParen)?;
        }
        loop {
            if !paren {
                self.eat_kw("with");
            }
            if self.peek() == &Token::Eof || self.peek() == &Token::Semicolon || self.peek() == &Token::RParen {
                break;
            }
            let opt = self.ident()?;
            match opt.as_str() {
                "format" => {
                    let f = self.ident()?;
                    match f.as_str() {
                        "csv" => c.csv = true,
                        "text" => {}
                        _ => return Err(PgError::new("0A000", format!("COPY format \"{f}\" is not supported"))),
                    }
                }
                "csv" => c.csv = true,
                "header" => {
                    c.header = true;
                    if let Token::Ident(v) = self.peek().clone() {
                        if matches!(v.as_str(), "true" | "false" | "on" | "off") {
                            self.next();
                            c.header = v == "true" || v == "on";
                        }
                    }
                }
                "delimiter" => {
                    let s = str_arg(self)?;
                    c.delimiter = s.chars().next().ok_or_else(|| self.unexpected())?;
                    delim_set = true;
                }
                "null" => {
                    c.null = str_arg(self)?;
                    null_set = true;
                }
                "quote" => {
                    c.quote = str_arg(self)?.chars().next().unwrap_or('"');
                }
                "escape" | "encoding" => {
                    str_arg(self)?;
                }
                _ => return Err(PgError::new("42601", format!("option \"{opt}\" not recognized"))),
            }
            if paren && !self.eat(&Token::Comma) {
                break;
            }
        }
        if paren {
            self.expect(&Token::RParen)?;
        }
        if c.csv && !delim_set {
            c.delimiter = ',';
        }
        if c.csv && !null_set {
            c.null = String::new();
        }
        Ok(Statement::Copy(Box::new(c)))
    }

    /// Transaction modes after BEGIN / SET TRANSACTION; returns the isolation level if given.
    fn parse_tx_modes(&mut self) -> Result<Option<String>> {
        let mut level = None;
        loop {
            if self.eat_kws(&["isolation", "level"]) {
                let l = if self.eat_kws(&["read", "committed"]) {
                    "read committed"
                } else if self.eat_kws(&["read", "uncommitted"]) {
                    "read uncommitted"
                } else if self.eat_kws(&["repeatable", "read"]) {
                    "repeatable read"
                } else if self.eat_kw("serializable") {
                    "serializable"
                } else {
                    return Err(self.unexpected());
                };
                level = Some(l.to_string());
            } else if self.eat_kws(&["read", "only"]) || self.eat_kws(&["read", "write"]) || self.eat_kws(&["not", "deferrable"]) || self.eat_kw("deferrable") {
            } else {
                break;
            }
            self.eat(&Token::Comma);
        }
        if self.peek() != &Token::Eof && self.peek() != &Token::Semicolon {
            return Err(self.unexpected());
        }
        Ok(level)
    }

    fn skip_to_end(&mut self) {
        while self.peek() != &Token::Eof {
            self.next();
        }
    }

    // ---------------------------------------------------------------- DDL

    fn parse_create(&mut self) -> Result<Statement> {
        self.expect_kw("create")?;
        if self.eat_kw("unique") {
            self.expect_kw("index")?;
            return self.parse_create_index(true);
        }
        if self.eat_kw("index") {
            return self.parse_create_index(false);
        }
        // CREATE [TEMP] TABLE
        let _ = self.eat_kw("temp") || self.eat_kw("temporary") || self.eat_kw("unlogged");
        self.expect_kw("table")?;
        let if_not_exists = self.eat_kws(&["if", "not", "exists"]);
        let name = self.object_name()?;

        if self.eat_kw("as") {
            let q = self.parse_query()?;
            return Ok(Statement::CreateTable(CreateTable {
                name,
                if_not_exists,
                columns: vec![],
                primary_key: None,
                pk_loc: Loc::none(),
                uniques: vec![],
                as_query: Some(Box::new(q)),
            }));
        }

        self.expect(&Token::LParen)?;
        let mut columns = Vec::new();
        let mut primary_key = None;
        let mut pk_loc = Loc::none();
        let mut uniques = Vec::new();
        if !self.eat(&Token::RParen) {
            loop {
                if self.eat_kw("constraint") {
                    self.ident()?;
                }
                if self.at_kw("primary") {
                    pk_loc = self.here();
                    self.expect_kw("primary")?;
                    self.expect_kw("key")?;
                    primary_key = Some(self.paren_ident_list()?);
                } else if self.eat_kw("unique") {
                    uniques.push(self.paren_ident_list()?);
                } else if self.eat_kw("check") {
                    self.skip_parens()?;
                } else if self.eat_kws(&["foreign", "key"]) {
                    self.paren_ident_list()?;
                    self.expect_kw("references")?;
                    self.object_name()?;
                    if self.peek() == &Token::LParen {
                        self.paren_ident_list()?;
                    }
                    self.skip_fk_actions()?;
                } else {
                    columns.push(self.parse_column_def()?);
                }
                if self.eat(&Token::Comma) {
                    continue;
                }
                self.expect(&Token::RParen)?;
                break;
            }
        }
        Ok(Statement::CreateTable(CreateTable {
            name,
            if_not_exists,
            columns,
            primary_key,
            pk_loc,
            uniques,
            as_query: None,
        }))
    }

    fn skip_parens(&mut self) -> Result<()> {
        self.expect(&Token::LParen)?;
        let mut depth = 1;
        while depth > 0 {
            match self.next() {
                Token::LParen => depth += 1,
                Token::RParen => depth -= 1,
                Token::Eof => return Err(self.unexpected()),
                _ => {}
            }
        }
        Ok(())
    }

    fn skip_fk_actions(&mut self) -> Result<()> {
        while self.eat_kw("on") {
            if !(self.eat_kw("delete") || self.eat_kw("update")) {
                return Err(self.unexpected());
            }
            if !(self.eat_kw("cascade")
                || self.eat_kw("restrict")
                || self.eat_kws(&["no", "action"])
                || self.eat_kws(&["set", "null"])
                || self.eat_kws(&["set", "default"]))
            {
                return Err(self.unexpected());
            }
        }
        Ok(())
    }

    pub fn parse_type(&mut self) -> Result<(DataType, bool)> {
        let mut name = self.ident()?;
        while self.peek() == &Token::Dot && matches!(self.peek_n(1), Token::Ident(_) | Token::QuotedIdent(_)) {
            // schema-qualified type name: the schema is dropped
            self.next();
            name = self.ident()?;
        }
        if name == "double" {
            self.expect_kw("precision")?;
            name = "double precision".into();
        } else if name == "character" && self.eat_kw("varying") {
            name = "varchar".into();
        }
        let mut len = None;
        let mut scale = None;
        if self.eat(&Token::LParen) {
            match self.next() {
                Token::Integer(n) => len = Some(n as u32),
                _ => return Err(self.unexpected()),
            }
            if self.eat(&Token::Comma) {
                match self.next() {
                    Token::Integer(n) => scale = Some(n as u32),
                    _ => return Err(self.unexpected()),
                }
            }
            self.expect(&Token::RParen)?;
        }
        if name == "timestamp" || name == "time" {
            if self.eat_kws(&["with", "time", "zone"]) {
                name = format!("{name}tz");
            } else if self.eat_kws(&["without", "time", "zone"]) {
                // plain
            }
            if name == "timetz" {
                name = "time".into();
            }
        }
        let serial = name == "serial" || name == "bigserial" || name == "smallserial";
        let mut ty = if name == "smallserial" {
            DataType::Int2
        } else {
            DataType::from_name(&name, len)?
        };
        if let DataType::Numeric(_) = ty {
            if let Some(p) = len {
                let s = scale.unwrap_or(0);
                if !(1..=1000).contains(&p) {
                    return Err(PgError::new("22023", format!("NUMERIC precision {p} must be between 1 and 1000")));
                }
                if s > p {
                    return Err(PgError::new("22023", format!("NUMERIC scale {s} must be between 0 and precision {p}")));
                }
                ty = DataType::Numeric(Some((p as u16, s as u16)));
            }
        }
        // array suffix: int[], int[3][], int ARRAY
        let mut is_array = false;
        while self.peek() == &Token::LBracket {
            self.next();
            if let Token::Integer(_) = self.peek() {
                self.next();
            }
            self.expect(&Token::RBracket)?;
            is_array = true;
        }
        if self.at_kw("array") && matches!(self.peek_n(1), Token::LBracket) {
            self.next();
            self.next();
            if let Token::Integer(_) = self.peek() {
                self.next();
            }
            self.expect(&Token::RBracket)?;
            is_array = true;
        }
        if is_array {
            let e = crate::types::ArrElem::from_data_type(ty)
                .ok_or_else(|| PgError::new("0A000", format!("arrays of {} are not supported", ty.name())))?;
            ty = DataType::Array(e);
        }
        Ok((ty, serial))
    }

    fn parse_column_def(&mut self) -> Result<ColumnDef> {
        let name = self.ident()?;
        let (ty, serial) = self.parse_type()?;
        let mut col = ColumnDef {
            name,
            ty,
            not_null: serial,
            primary_key: false,
            unique: false,
            default: None,
            serial,
            pk_loc: Loc::none(),
        };
        loop {
            if self.eat_kw("constraint") {
                self.ident()?;
            }
            if self.eat_kws(&["not", "null"]) {
                col.not_null = true;
            } else if self.eat_kw("null") {
                col.not_null = false;
            } else if self.at_kw("primary") {
                col.pk_loc = self.here();
                self.expect_kw("primary")?;
                self.expect_kw("key")?;
                col.primary_key = true;
                col.not_null = true;
            } else if self.eat_kw("unique") {
                col.unique = true;
            } else if self.eat_kw("default") {
                col.default = Some(self.parse_expr_prec(PREC_OTHER)?);
            } else if self.eat_kw("check") {
                self.skip_parens()?;
            } else if self.eat_kw("references") {
                self.object_name()?;
                if self.peek() == &Token::LParen {
                    self.paren_ident_list()?;
                }
                self.skip_fk_actions()?;
            } else {
                break;
            }
        }
        Ok(col)
    }

    fn parse_create_index(&mut self, unique: bool) -> Result<Statement> {
        let _ = self.eat_kw("concurrently");
        let if_not_exists = self.eat_kws(&["if", "not", "exists"]);
        let name = if self.at_kw("on") {
            None
        } else {
            Some(self.ident()?)
        };
        self.expect_kw("on")?;
        let table = self.object_name()?;
        if self.eat_kw("using") {
            self.ident()?;
        }
        self.expect(&Token::LParen)?;
        let mut columns = Vec::new();
        loop {
            columns.push(self.ident()?);
            let _ = self.eat_kw("asc") || self.eat_kw("desc");
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        self.expect(&Token::RParen)?;
        Ok(Statement::CreateIndex(CreateIndex {
            name,
            table,
            columns,
            unique,
            if_not_exists,
        }))
    }

    fn parse_drop(&mut self) -> Result<Statement> {
        self.expect_kw("drop")?;
        let is_index = if self.eat_kw("table") {
            false
        } else if self.eat_kw("index") {
            true
        } else {
            return Err(self.unexpected());
        };
        let if_exists = self.eat_kws(&["if", "exists"]);
        let mut names = vec![self.object_name()?];
        while self.eat(&Token::Comma) {
            names.push(self.object_name()?);
        }
        let _ = self.eat_kw("cascade") || self.eat_kw("restrict");
        Ok(if is_index {
            Statement::DropIndex { names, if_exists }
        } else {
            Statement::DropTable { names, if_exists }
        })
    }

    fn parse_alter(&mut self) -> Result<Statement> {
        self.expect_kw("alter")?;
        self.expect_kw("table")?;
        let _ = self.eat_kws(&["if", "exists"]);
        let table = self.object_name()?;
        let action = if self.eat_kw("add") {
            self.eat_kw("column");
            AlterAction::AddColumn(self.parse_column_def()?)
        } else if self.eat_kw("drop") {
            self.eat_kw("column");
            let if_exists = self.eat_kws(&["if", "exists"]);
            AlterAction::DropColumn {
                name: self.ident()?,
                if_exists,
            }
        } else if self.eat_kw("rename") {
            if self.eat_kw("to") {
                AlterAction::RenameTable { to: self.ident()? }
            } else {
                self.eat_kw("column");
                let from = self.ident()?;
                self.expect_kw("to")?;
                AlterAction::RenameColumn {
                    from,
                    to: self.ident()?,
                }
            }
        } else {
            return Err(self.unexpected());
        };
        Ok(Statement::AlterTable { table, action })
    }

    // ---------------------------------------------------------------- DML

    fn parse_returning(&mut self) -> Result<Vec<SelectItem>> {
        if self.eat_kw("returning") {
            self.parse_select_list()
        } else {
            Ok(vec![])
        }
    }

    fn parse_insert(&mut self) -> Result<Statement> {
        self.expect_kw("insert")?;
        self.expect_kw("into")?;
        let table_loc = self.here();
        let table = self.object_name()?;
        if self.eat_kw("as") {
            self.ident()?;
        }
        let mut columns = None;
        let mut column_locs = Vec::new();
        if (self.peek() == &Token::LParen
            && matches!(self.peek_n(1), Token::Ident(s) if s != "select" && s != "with" && s != "values"))
            || (self.peek() == &Token::LParen && matches!(self.peek_n(1), Token::QuotedIdent(_)))
        {
            let (c, l) = self.paren_ident_list_locs()?;
            columns = Some(c);
            column_locs = l;
        }
        let source = if self.eat_kws(&["default", "values"]) {
            InsertSource::DefaultValues
        } else if self.at_kw("values") {
            // Parse as a query to support VALUES ... ORDER BY etc., but keep simple form
            let q = self.parse_query()?;
            match q {
                Query {
                    ctes,
                    body: SetExpr::Values(rows),
                    order_by,
                    limit: None,
                    offset: None,
                    ..
                } if ctes.is_empty() && order_by.is_empty() => InsertSource::Values(rows),
                q => InsertSource::Query(Box::new(q)),
            }
        } else {
            InsertSource::Query(Box::new(self.parse_query()?))
        };
        let mut on_conflict_do_nothing = false;
        if self.eat_kws(&["on", "conflict"]) {
            if self.peek() == &Token::LParen {
                self.paren_ident_list()?;
            }
            self.expect_kw("do")?;
            self.expect_kw("nothing")?;
            on_conflict_do_nothing = true;
        }
        let returning = self.parse_returning()?;
        Ok(Statement::Insert(Insert {
            table,
            table_loc,
            columns,
            column_locs,
            source,
            on_conflict_do_nothing,
            returning,
        }))
    }

    fn parse_opt_alias(&mut self) -> Result<Option<String>> {
        if self.eat_kw("as") {
            return Ok(Some(self.ident()?));
        }
        match self.peek() {
            Token::Ident(s) if !RESERVED.contains(&s.as_str()) && s != "set" => {
                Ok(Some(self.ident()?))
            }
            Token::QuotedIdent(_) => Ok(Some(self.ident()?)),
            _ => Ok(None),
        }
    }

    fn parse_update(&mut self) -> Result<Statement> {
        self.expect_kw("update")?;
        self.eat_kw("only");
        let table_loc = self.here();
        let table = self.object_name()?;
        let alias = self.parse_opt_alias()?;
        self.expect_kw("set")?;
        let mut assignments = Vec::new();
        let mut assignment_locs = Vec::new();
        loop {
            assignment_locs.push(self.here());
            let col = self.ident()?;
            if !self.eat_op("=") {
                return Err(self.unexpected());
            }
            let e = if self.eat_kw("default") {
                Expr::Function {
                    name: "__default__".into(),
                    args: vec![],
                    distinct: false,
                    star: false,
                    loc: Loc::none(),
                }
            } else {
                self.parse_expr()?
            };
            assignments.push((col, e));
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        let mut from = Vec::new();
        if self.eat_kw("from") {
            loop {
                from.push(self.parse_table_ref()?);
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
        }
        let selection = if self.eat_kw("where") {
            Some(self.parse_expr()?)
        } else {
            None
        };
        let returning = self.parse_returning()?;
        Ok(Statement::Update(Update {
            table,
            table_loc,
            alias,
            assignments,
            assignment_locs,
            selection,
            returning,
            from,
        }))
    }

    fn parse_delete(&mut self) -> Result<Statement> {
        self.expect_kw("delete")?;
        self.expect_kw("from")?;
        self.eat_kw("only");
        let table_loc = self.here();
        let table = self.object_name()?;
        let alias = self.parse_opt_alias()?;
        let mut using = Vec::new();
        if self.eat_kw("using") {
            loop {
                using.push(self.parse_table_ref()?);
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
        }
        let selection = if self.eat_kw("where") {
            Some(self.parse_expr()?)
        } else {
            None
        };
        let returning = self.parse_returning()?;
        Ok(Statement::Delete(Delete {
            table,
            table_loc,
            alias,
            selection,
            returning,
            using,
        }))
    }

    // ---------------------------------------------------------------- queries

    pub fn parse_query(&mut self) -> Result<Query> {
        let mut ctes = Vec::new();
        let mut recursive = false;
        if self.eat_kw("with") {
            recursive = self.eat_kw("recursive");
            loop {
                let loc = self.here();
                let name = self.ident()?;
                let columns = if self.peek() == &Token::LParen { self.paren_ident_list()? } else { vec![] };
                self.expect_kw("as")?;
                let _ = self.eat_kws(&["not", "materialized"]) || self.eat_kw("materialized");
                self.expect(&Token::LParen)?;
                let q = self.parse_query()?;
                self.expect(&Token::RParen)?;
                ctes.push(Cte { name, columns, query: q, loc });
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
        }
        let body = self.parse_set_expr(0)?;
        let mut order_by = Vec::new();
        if self.eat_kws(&["order", "by"]) {
            loop {
                let expr = self.parse_expr()?;
                let asc = if self.eat_kw("desc") {
                    false
                } else {
                    self.eat_kw("asc");
                    true
                };
                let nulls_first = if self.eat_kws(&["nulls", "first"]) {
                    Some(true)
                } else if self.eat_kws(&["nulls", "last"]) {
                    Some(false)
                } else {
                    None
                };
                order_by.push(OrderByItem {
                    expr,
                    asc,
                    nulls_first,
                });
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
        }
        let mut limit = None;
        let mut offset = None;
        let mut lock = false;
        loop {
            if self.at_kw("for") {
                self.next();
                if self.eat_kws(&["no", "key"]) {
                    self.expect_kw("update")?;
                } else if self.eat_kw("key") {
                    self.expect_kw("share")?;
                } else if !(self.eat_kw("update") || self.eat_kw("share")) {
                    return Err(self.unexpected());
                }
                if self.eat_kw("of") {
                    self.object_name()?;
                    while self.eat(&Token::Comma) {
                        self.object_name()?;
                    }
                }
                if self.at_kw("nowait") || self.at_kw("skip") {
                    return Err(PgError::new("0A000", "NOWAIT / SKIP LOCKED is not supported"));
                }
                lock = true;
            } else if self.eat_kw("limit") {
                if self.eat_kw("all") {
                    limit = None;
                } else {
                    limit = Some(self.parse_expr()?);
                }
            } else if self.eat_kw("offset") {
                offset = Some(self.parse_expr()?);
                let _ = self.eat_kw("rows") || self.eat_kw("row");
            } else if self.eat_kw("fetch") {
                let _ = self.eat_kw("first") || self.eat_kw("next");
                limit = Some(if self.at_kw("row") || self.at_kw("rows") {
                    Expr::Literal(Value::Int(1), Loc::none())
                } else {
                    self.parse_expr_prec(PREC_UNARY)?
                });
                let _ = self.eat_kw("rows") || self.eat_kw("row");
                self.expect_kw("only")?;
            } else {
                break;
            }
        }
        Ok(Query {
            ctes,
            recursive,
            body,
            order_by,
            limit,
            offset,
            lock,
        })
    }

    /// UNION/EXCEPT bind looser than INTERSECT.
    fn parse_set_expr(&mut self, min_prec: u8) -> Result<SetExpr> {
        let mut left = self.parse_set_primary()?;
        loop {
            let (op, prec) = if self.at_kw("union") {
                (SetOp::Union, 1)
            } else if self.at_kw("except") {
                (SetOp::Except, 1)
            } else if self.at_kw("intersect") {
                (SetOp::Intersect, 2)
            } else {
                break;
            };
            if prec < min_prec {
                break;
            }
            self.next();
            let all = if self.eat_kw("all") {
                true
            } else {
                self.eat_kw("distinct");
                false
            };
            let right = self.parse_set_expr(prec + 1)?;
            left = SetExpr::SetOp {
                op,
                all,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_set_primary(&mut self) -> Result<SetExpr> {
        if self.eat(&Token::LParen) {
            let q = self.parse_query()?;
            self.expect(&Token::RParen)?;
            return Ok(SetExpr::Query(Box::new(q)));
        }
        if self.eat_kw("values") {
            let mut rows = Vec::new();
            loop {
                self.expect(&Token::LParen)?;
                let mut row = Vec::new();
                loop {
                    if self.eat_kw("default") {
                        row.push(Expr::Function {
                            name: "__default__".into(),
                            args: vec![],
                            distinct: false,
                            star: false,
                            loc: Loc::none(),
                        });
                    } else {
                        row.push(self.parse_expr()?);
                    }
                    if !self.eat(&Token::Comma) {
                        break;
                    }
                }
                self.expect(&Token::RParen)?;
                rows.push(row);
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
            return Ok(SetExpr::Values(rows));
        }
        if self.eat_kw("table") {
            let name = self.object_name()?;
            return Ok(SetExpr::Select(Box::new(Select {
                distinct: Distinct::None,
                projection: vec![SelectItem::Wildcard],
                from: vec![TableRef::Table { name, alias: None, loc: Loc::none() }],
                selection: None,
                group_by: vec![],
                having: None,
            })));
        }
        self.expect_kw("select")?;
        Ok(SetExpr::Select(Box::new(self.parse_select_body()?)))
    }

    fn parse_select_body(&mut self) -> Result<Select> {
        let distinct = if self.eat_kw("distinct") {
            if self.eat_kw("on") {
                self.expect(&Token::LParen)?;
                let mut v = vec![self.parse_expr()?];
                while self.eat(&Token::Comma) {
                    v.push(self.parse_expr()?);
                }
                self.expect(&Token::RParen)?;
                Distinct::On(v)
            } else {
                Distinct::All
            }
        } else {
            self.eat_kw("all");
            Distinct::None
        };
        let projection = if self.at_select_list_end() {
            vec![]
        } else {
            self.parse_select_list()?
        };
        let mut from = Vec::new();
        if self.eat_kw("from") {
            loop {
                from.push(self.parse_table_ref()?);
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
        }
        let selection = if self.eat_kw("where") {
            Some(self.parse_expr()?)
        } else {
            None
        };
        let mut group_by = Vec::new();
        if self.eat_kws(&["group", "by"]) {
            loop {
                group_by.push(self.parse_expr()?);
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
        }
        let having = if self.eat_kw("having") {
            Some(self.parse_expr()?)
        } else {
            None
        };
        Ok(Select {
            distinct,
            projection,
            from,
            selection,
            group_by,
            having,
        })
    }

    fn at_select_list_end(&self) -> bool {
        matches!(self.peek(), Token::Eof | Token::RParen)
            || ["from", "where", "group", "having", "order", "limit", "union", "except", "intersect"]
                .iter()
                .any(|k| self.at_kw(k))
    }

    fn parse_select_list(&mut self) -> Result<Vec<SelectItem>> {
        let mut items = Vec::new();
        loop {
            if self.eat_op("*") {
                items.push(SelectItem::Wildcard);
            } else if matches!(self.peek(), Token::Ident(_) | Token::QuotedIdent(_))
                && self.peek_n(1) == &Token::Dot
                && matches!(self.peek_n(2), Token::Op(o) if o == "*")
            {
                let t = self.ident()?;
                self.pos += 2;
                items.push(SelectItem::QualifiedWildcard(t));
            } else {
                let expr = self.parse_expr()?;
                let alias = if self.eat_kw("as") {
                    Some(self.ident()?)
                } else {
                    match self.peek() {
                        Token::Ident(s) if !RESERVED.contains(&s.as_str()) => Some(self.ident()?),
                        Token::QuotedIdent(_) => Some(self.ident()?),
                        _ => None,
                    }
                };
                items.push(SelectItem::Expr { expr, alias });
            }
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        Ok(items)
    }

    fn parse_table_ref(&mut self) -> Result<TableRef> {
        let mut left = self.parse_table_primary()?;
        loop {
            let natural = self.eat_kw("natural");
            let kind = if self.eat_kw("cross") {
                self.expect_kw("join")?;
                JoinKind::Cross
            } else if self.eat_kw("join") {
                JoinKind::Inner
            } else if self.eat_kw("inner") {
                self.expect_kw("join")?;
                JoinKind::Inner
            } else if self.eat_kw("left") {
                self.eat_kw("outer");
                self.expect_kw("join")?;
                JoinKind::Left
            } else if self.eat_kw("right") {
                self.eat_kw("outer");
                self.expect_kw("join")?;
                JoinKind::Right
            } else if self.eat_kw("full") {
                self.eat_kw("outer");
                self.expect_kw("join")?;
                JoinKind::Full
            } else {
                if natural {
                    return Err(self.unexpected());
                }
                break;
            };
            let right = self.parse_table_primary()?;
            let constraint = if natural {
                JoinConstraint::Natural
            } else if kind == JoinKind::Cross {
                JoinConstraint::None
            } else if self.eat_kw("on") {
                JoinConstraint::On(self.parse_expr()?)
            } else if self.eat_kw("using") {
                JoinConstraint::Using(self.paren_ident_list()?)
            } else {
                return Err(self.unexpected());
            };
            left = TableRef::Join {
                left: Box::new(left),
                right: Box::new(right),
                kind,
                constraint,
            };
        }
        Ok(left)
    }

    fn parse_table_primary(&mut self) -> Result<TableRef> {
        let lateral = self.eat_kw("lateral");
        if self.eat(&Token::LParen) {
            if self.at_kw("select") || self.at_kw("values") || self.at_kw("with") {
                let q = self.parse_query()?;
                self.expect(&Token::RParen)?;
                // PostgreSQL 16 allows omitting the alias (empty = unnamed)
                let alias = self.parse_opt_alias()?.unwrap_or_default();
                let column_aliases = if self.peek() == &Token::LParen {
                    self.paren_ident_list()?
                } else {
                    vec![]
                };
                return Ok(TableRef::Subquery {
                    query: Box::new(q),
                    alias,
                    column_aliases,
                    lateral,
                });
            }
            let t = self.parse_table_ref()?;
            self.expect(&Token::RParen)?;
            return Ok(t);
        }
        self.eat_kw("only");
        let loc = self.here();
        let name = self.object_name()?;
        if self.peek() == &Token::LParen {
            // set-returning function in FROM
            self.next();
            let mut args = Vec::new();
            if !self.eat(&Token::RParen) {
                loop {
                    args.push(self.parse_expr()?);
                    if !self.eat(&Token::Comma) {
                        break;
                    }
                }
                self.expect(&Token::RParen)?;
            }
            let alias = self.parse_opt_alias()?;
            let column_aliases = if alias.is_some() && self.peek() == &Token::LParen {
                self.paren_ident_list()?
            } else {
                vec![]
            };
            return Ok(TableRef::Function { name: name.to_lowercase(), args, alias, column_aliases, lateral, loc });
        }
        let alias = self.parse_opt_alias()?;
        let column_aliases = if alias.is_some() && self.peek() == &Token::LParen {
            self.paren_ident_list()?
        } else {
            vec![]
        };
        if !column_aliases.is_empty() {
            // `t AS x(a, b)`: wrap in a subquery that renames the columns
            let q = Query {
                ctes: vec![],
                recursive: false,
                body: SetExpr::Select(Box::new(Select {
                    distinct: Distinct::None,
                    projection: vec![SelectItem::Wildcard],
                    from: vec![TableRef::Table { name, alias: None, loc }],
                    selection: None,
                    group_by: vec![],
                    having: None,
                })),
                order_by: vec![],
                limit: None,
                offset: None,
                lock: false,
            };
            return Ok(TableRef::Subquery { query: Box::new(q), alias: alias.unwrap(), column_aliases, lateral: false });
        }
        Ok(TableRef::Table { name, alias, loc })
    }

    // ---------------------------------------------------------------- expressions

    pub fn parse_expr(&mut self) -> Result<Expr> {
        self.parse_expr_prec(PREC_OR)
    }

    fn parse_expr_prec(&mut self, min: u8) -> Result<Expr> {
        let mut left = self.parse_prefix(min)?;
        loop {
            let Some((prec, kind)) = self.infix_info() else {
                break;
            };
            if prec < min {
                break;
            }
            left = self.parse_infix(left, prec, kind)?;
        }
        Ok(left)
    }

    fn parse_prefix(&mut self, _min: u8) -> Result<Expr> {
        let loc = self.here();
        if self.eat_kw("not") {
            let e = self.parse_expr_prec(PREC_NOT)?;
            return Ok(Expr::Unary { op: UnaryOp::Not, expr: Box::new(e), loc });
        }
        if self.eat_op("-") {
            let e = self.parse_expr_prec(PREC_UNARY)?;
            // fold negative numeric literals (gram.y doNegate)
            return Ok(match e {
                Expr::Literal(Value::Int(i), _) if i != i64::MIN => Expr::Literal(Value::Int(-i), loc),
                Expr::Literal(v @ Value::Numeric(..), _) => Expr::Literal(crate::types::negate_numeric(&v), loc),
                e => Expr::Unary { op: UnaryOp::Neg, expr: Box::new(e), loc },
            });
        }
        if self.eat_op("+") {
            let e = self.parse_expr_prec(PREC_UNARY)?;
            return Ok(Expr::Unary { op: UnaryOp::Plus, expr: Box::new(e), loc });
        }
        self.parse_primary()
    }

    fn infix_info(&self) -> Option<(u8, InfixKind)> {
        Some(match self.peek() {
            Token::Ident(k) => match k.as_str() {
                "or" => (PREC_OR, InfixKind::Or),
                "and" => (PREC_AND, InfixKind::And),
                "is" | "isnull" | "notnull" => (PREC_IS, InfixKind::Is),
                "between" | "in" | "like" | "ilike" | "similar" => (PREC_IN, InfixKind::Keyword),
                "at" if self.peek_n(1).is_keyword("time") && self.peek_n(2).is_keyword("zone") => (PREC_OTHER, InfixKind::AtTimeZone),
                "not"
                    if matches!(self.peek_n(1), Token::Ident(s) if ["between","in","like","ilike"].contains(&s.as_str())) =>
                {
                    (PREC_IN, InfixKind::Keyword)
                }
                _ => return None,
            },
            Token::Op(o) => match o.as_str() {
                "=" | "<>" | "!=" | "<" | ">" | "<=" | ">=" => (PREC_CMP, InfixKind::Binary),
                "+" | "-" => (PREC_ADD, InfixKind::Binary),
                "*" | "/" | "%" => (PREC_MUL, InfixKind::Binary),
                "^" => (PREC_POW, InfixKind::Binary),
                "~~" | "!~~" | "~~*" | "!~~*" => (PREC_IN, InfixKind::Binary),
                _ => (PREC_OTHER, InfixKind::Binary),
            },
            Token::DoubleColon => (PREC_CAST, InfixKind::Cast),
            Token::LBracket => (PREC_CAST, InfixKind::Subscript),
            _ => return None,
        })
    }

    fn parse_infix(&mut self, left: Expr, prec: u8, kind: InfixKind) -> Result<Expr> {
        match kind {
            InfixKind::Or | InfixKind::And => {
                let loc = self.here();
                self.next();
                let right = self.parse_expr_prec(prec + 1)?;
                Ok(Expr::Binary {
                    op: if kind == InfixKind::Or { BinaryOp::Or } else { BinaryOp::And },
                    left: Box::new(left),
                    right: Box::new(right),
                    loc,
                })
            }
            InfixKind::AtTimeZone => {
                let loc = self.here();
                self.next();
                self.next();
                self.next();
                let z = self.parse_expr_prec(PREC_OTHER + 1)?;
                Ok(Expr::Function { name: "__at_time_zone__".into(), args: vec![left, z], distinct: false, star: false, loc })
            }
            InfixKind::Subscript => {
                let loc = self.here();
                self.next();
                let lo = if self.peek() == &Token::Colon { None } else { Some(self.parse_expr()?) };
                if self.eat(&Token::Colon) {
                    let hi = if self.peek() == &Token::RBracket { None } else { Some(self.parse_expr()?) };
                    self.expect(&Token::RBracket)?;
                    let big = Expr::Literal(Value::Int(i32::MAX as i64), loc);
                    return Ok(Expr::Function {
                        name: "__array_slice__".into(),
                        args: vec![left, lo.unwrap_or(Expr::Literal(Value::Int(1), loc)), hi.unwrap_or(big)],
                        distinct: false,
                        star: false,
                        loc,
                    });
                }
                self.expect(&Token::RBracket)?;
                let idx = lo.ok_or_else(|| self.unexpected())?;
                // consecutive subscripts a[1][2] collapse into one call
                if let Expr::Function { name, mut args, distinct, star, loc: l } = left {
                    if name == "__array_subscript__" {
                        args.push(idx);
                        return Ok(Expr::Function { name, args, distinct, star, loc: l });
                    }
                    let left = Expr::Function { name, args, distinct, star, loc: l };
                    return Ok(Expr::Function { name: "__array_subscript__".into(), args: vec![left, idx], distinct: false, star: false, loc });
                }
                Ok(Expr::Function { name: "__array_subscript__".into(), args: vec![left, idx], distinct: false, star: false, loc })
            }
            InfixKind::Cast => {
                let loc = self.here();
                self.next();
                let (ty, _) = self.parse_type()?;
                Ok(Expr::Cast { expr: Box::new(left), ty, loc })
            }
            InfixKind::Is => {
                if self.eat_kw("isnull") {
                    return Ok(Expr::IsNull { expr: Box::new(left), negated: false });
                }
                if self.eat_kw("notnull") {
                    return Ok(Expr::IsNull { expr: Box::new(left), negated: true });
                }
                self.expect_kw("is")?;
                let negated = self.eat_kw("not");
                if self.eat_kw("null") {
                    Ok(Expr::IsNull { expr: Box::new(left), negated })
                } else if self.eat_kw("true") {
                    Ok(Expr::IsBool { expr: Box::new(left), value: Some(true), negated })
                } else if self.eat_kw("false") {
                    Ok(Expr::IsBool { expr: Box::new(left), value: Some(false), negated })
                } else if self.eat_kw("unknown") {
                    Ok(Expr::IsBool { expr: Box::new(left), value: None, negated })
                } else if self.eat_kws(&["distinct", "from"]) {
                    let right = self.parse_expr_prec(PREC_IS + 1)?;
                    Ok(Expr::IsDistinctFrom {
                        left: Box::new(left),
                        right: Box::new(right),
                        negated,
                    })
                } else {
                    Err(self.unexpected())
                }
            }
            InfixKind::Keyword => {
                let negated = self.eat_kw("not");
                if self.eat_kw("between") {
                    self.eat_kw("symmetric");
                    let low = self.parse_expr_prec(PREC_IN + 1)?;
                    self.expect_kw("and")?;
                    let high = self.parse_expr_prec(PREC_IN + 1)?;
                    Ok(Expr::Between {
                        expr: Box::new(left),
                        low: Box::new(low),
                        high: Box::new(high),
                        negated,
                    })
                } else if self.at_kw("in") {
                    let loc = self.here();
                    self.next();
                    self.expect(&Token::LParen)?;
                    if self.at_kw("select") || self.at_kw("with") || self.at_kw("values") {
                        let q = self.parse_query()?;
                        self.expect(&Token::RParen)?;
                        return Ok(Expr::InSubquery {
                            expr: Box::new(left),
                            query: Box::new(q),
                            negated,
                            loc,
                        });
                    }
                    let mut list = vec![self.parse_expr()?];
                    while self.eat(&Token::Comma) {
                        list.push(self.parse_expr()?);
                    }
                    self.expect(&Token::RParen)?;
                    Ok(Expr::InList {
                        expr: Box::new(left),
                        list,
                        negated,
                    })
                } else if self.at_kw("like") || self.at_kw("ilike") {
                    let ci = self.next().is_keyword("ilike");
                    let pattern = self.parse_expr_prec(PREC_IN + 1)?;
                    if self.eat_kw("escape") {
                        return Err(PgError::new("0A000", "LIKE ... ESCAPE is not supported yet"));
                    }
                    Ok(Expr::Like {
                        expr: Box::new(left),
                        pattern: Box::new(pattern),
                        negated,
                        case_insensitive: ci,
                    })
                } else {
                    Err(self.unexpected())
                }
            }
            InfixKind::Binary => {
                let loc = self.here();
                let op = match self.next() {
                    Token::Op(o) => o,
                    _ => unreachable!(),
                };
                // comparison operators are non-associative in PG; we parse left-assoc
                let rprec = if op == "^" { prec + 1 } else { prec + 1 };
                // ANY/ALL (subquery)
                if ["=", "<>", "!=", "<", ">", "<=", ">="].contains(&op.as_str())
                    && (self.at_kw("any") || self.at_kw("all") || self.at_kw("some"))
                    && self.peek_n(1) == &Token::LParen
                    && !(self.peek_n(2).is_keyword("select") || self.peek_n(2).is_keyword("with") || self.peek_n(2).is_keyword("values"))
                {
                    let all = self.next().is_keyword("all");
                    self.expect(&Token::LParen)?;
                    let arr = self.parse_expr()?;
                    self.expect(&Token::RParen)?;
                    return Ok(Expr::Function {
                        name: if all { "__all_array__".into() } else { "__any_array__".into() },
                        args: vec![left, arr, Expr::Literal(Value::Text(op.clone()), loc)],
                        distinct: false,
                        star: false,
                        loc,
                    });
                }
                if ["=", "<>", "!=", "<", ">", "<=", ">="].contains(&op.as_str())
                    && (self.at_kw("any") || self.at_kw("all") || self.at_kw("some"))
                    && self.peek_n(1) == &Token::LParen
                {
                    let all = self.next().is_keyword("all");
                    let qloc = self.here();
                    self.expect(&Token::LParen)?;
                    let q = self.parse_query()?;
                    self.expect(&Token::RParen)?;
                    return Ok(Expr::Function {
                        name: if all { format!("__all__{op}") } else { format!("__any__{op}") },
                        args: vec![left, Expr::ScalarSubquery(Box::new(q), qloc)],
                        distinct: false,
                        star: false,
                        loc,
                    });
                }
                let right = self.parse_expr_prec(rprec)?;
                let bop = match op.as_str() {
                    "+" => BinaryOp::Add,
                    "-" => BinaryOp::Sub,
                    "*" => BinaryOp::Mul,
                    "/" => BinaryOp::Div,
                    "%" => BinaryOp::Mod,
                    "^" => BinaryOp::Pow,
                    "||" => BinaryOp::Concat,
                    "=" => BinaryOp::Eq,
                    "<>" | "!=" => BinaryOp::NotEq,
                    "<" => BinaryOp::Lt,
                    "<=" => BinaryOp::LtEq,
                    ">" => BinaryOp::Gt,
                    ">=" => BinaryOp::GtEq,
                    "~~" | "!~~" | "~~*" | "!~~*" => {
                        return Ok(Expr::Like {
                            expr: Box::new(left),
                            pattern: Box::new(right),
                            negated: op.starts_with('!'),
                            case_insensitive: op.ends_with('*'),
                        })
                    }
                    other => {
                        return Ok(Expr::Function {
                            name: format!("__op__{other}"),
                            args: vec![left, right],
                            distinct: false,
                            star: false,
                            loc,
                        })
                    }
                };
                Ok(Expr::Binary { op: bop, left: Box::new(left), right: Box::new(right), loc })
            }
        }
    }

    fn parse_primary(&mut self) -> Result<Expr> {
        let loc = self.here();
        let t = self.next();
        match t {
            Token::Integer(i) => Ok(Expr::Literal(Value::Int(i), loc)),
            Token::Number(n) => {
                let v = crate::types::parse_numeric_literal(&n)
                    .ok_or_else(|| PgError::syntax(format!("invalid number {n}")).at_loc(loc))?;
                Ok(Expr::Literal(v, loc))
            }
            Token::String(s) => Ok(Expr::Cast {
                expr: Box::new(Expr::Literal(Value::Text(s), loc)),
                ty: DataType::Unknown,
                loc,
            }),
            Token::Param(n) => Ok(Expr::Param(n)),
            Token::LBracket => self.parse_array_items(loc),
            Token::LParen => {
                if self.at_kw("select") || self.at_kw("with") || self.at_kw("values") {
                    let q = self.parse_query()?;
                    self.expect(&Token::RParen)?;
                    return Ok(Expr::ScalarSubquery(Box::new(q), loc));
                }
                let e = self.parse_expr()?;
                if self.peek() == &Token::Comma {
                    let mut args = vec![e];
                    while self.eat(&Token::Comma) {
                        args.push(self.parse_expr()?);
                    }
                    self.expect(&Token::RParen)?;
                    return Ok(Expr::Function { name: "__row__".into(), args, distinct: false, star: false, loc });
                }
                self.expect(&Token::RParen)?;
                Ok(e)
            }
            Token::QuotedIdent(name) => self.parse_ident_expr(name, loc),
            Token::Ident(kw) => match kw.as_str() {
                "null" => Ok(Expr::Literal(Value::Null, loc)),
                "true" => Ok(Expr::Literal(Value::Bool(true), loc)),
                "false" => Ok(Expr::Literal(Value::Bool(false), loc)),
                "case" => self.parse_case(),
                "cast" => {
                    self.expect(&Token::LParen)?;
                    let e = self.parse_expr()?;
                    self.expect_kw("as")?;
                    let (ty, _) = self.parse_type()?;
                    self.expect(&Token::RParen)?;
                    Ok(Expr::Cast { expr: Box::new(e), ty, loc })
                }
                "exists" => {
                    self.expect(&Token::LParen)?;
                    let q = self.parse_query()?;
                    self.expect(&Token::RParen)?;
                    Ok(Expr::Exists { query: Box::new(q), negated: false, loc })
                }
                // typed literals: int 'x', text 'x', etc.
                "int" | "integer" | "int4" | "int8" | "int2" | "bigint" | "smallint" | "text" | "boolean"
                | "bool" | "real" | "float8" | "float4" | "numeric" | "decimal" | "varchar" | "double" | "char"
                | "character" | "uuid" | "date" | "time" | "timestamp" | "timestamptz" | "interval" | "bytea" | "json" | "jsonb"
                    if matches!(self.peek(), Token::String(_))
                        || (kw == "double" && self.at_kw("precision"))
                        || ((kw == "timestamp" || kw == "time") && (self.at_kw("with") || self.at_kw("without")) && self.peek_n(1).is_keyword("time")) =>
                {
                    self.pos -= 1;
                    let (ty, _) = self.parse_type()?;
                    let sloc = self.here();
                    let s = match self.next() {
                        Token::String(s) => s,
                        _ => return Err(self.unexpected()),
                    };
                    Ok(Expr::Cast {
                        expr: Box::new(Expr::Cast {
                            expr: Box::new(Expr::Literal(Value::Text(s), sloc)),
                            ty: DataType::Unknown,
                            loc: sloc,
                        }),
                        ty,
                        loc,
                    })
                }
                "current_date" | "current_timestamp" | "current_user" | "session_user" | "current_catalog"
                | "localtimestamp" | "user" => {
                    Ok(Expr::Function { name: kw, args: vec![], distinct: false, star: false, loc })
                }
                "current_schema" if self.peek() != &Token::LParen => {
                    Ok(Expr::Function { name: kw, args: vec![], distinct: false, star: false, loc })
                }
                "trim" if self.peek() == &Token::LParen => self.parse_trim(loc),
                "position" if self.peek() == &Token::LParen => {
                    self.next();
                    let sub = self.parse_expr_prec(PREC_IN + 1)?;
                    self.expect_kw("in")?;
                    let s = self.parse_expr()?;
                    self.expect(&Token::RParen)?;
                    Ok(Expr::Function { name: "position".into(), args: vec![s, sub], distinct: false, star: false, loc })
                }
                "substring" if self.peek() == &Token::LParen => self.parse_substring(loc),
                "extract" if self.peek() == &Token::LParen => {
                    self.next();
                    let field = match self.next() {
                        Token::Ident(f) | Token::QuotedIdent(f) | Token::String(f) => f,
                        _ => {
                            self.pos -= 1;
                            return Err(self.unexpected());
                        }
                    };
                    self.expect_kw("from")?;
                    let e = self.parse_expr()?;
                    self.expect(&Token::RParen)?;
                    Ok(Expr::Function {
                        name: "extract".into(),
                        args: vec![Expr::Literal(Value::Text(field.to_lowercase()), loc), e],
                        distinct: false,
                        star: false,
                        loc,
                    })
                }
                "array" if self.peek() == &Token::LBracket => {
                    self.next();
                    let e = self.parse_array_items(loc)?;
                    Ok(e)
                }
                "array" if self.peek() == &Token::LParen && (self.peek_n(1).is_keyword("select") || self.peek_n(1).is_keyword("with")) => {
                    self.next();
                    let q = self.parse_query()?;
                    self.expect(&Token::RParen)?;
                    Ok(Expr::Function { name: "__array_subquery__".into(), args: vec![Expr::ScalarSubquery(Box::new(q), loc)], distinct: false, star: false, loc })
                }
                "row" if self.peek() == &Token::LParen => {
                    self.next();
                    let mut args = Vec::new();
                    if !self.eat(&Token::RParen) {
                        loop {
                            args.push(self.parse_expr()?);
                            if !self.eat(&Token::Comma) {
                                break;
                            }
                        }
                        self.expect(&Token::RParen)?;
                    }
                    Ok(Expr::Function { name: "__row__".into(), args, distinct: false, star: false, loc })
                }
                _ if RESERVED.contains(&kw.as_str()) && self.peek() != &Token::LParen => {
                    self.pos -= 1;
                    Err(self.unexpected())
                }
                _ => self.parse_ident_expr(kw, loc),
            },
            _ => {
                self.pos -= 1;
                Err(self.unexpected())
            }
        }
    }

    /// After `ARRAY[` (or a nested `[`): items up to `]`.
    fn parse_array_items(&mut self, loc: Loc) -> Result<Expr> {
        let mut args = Vec::new();
        if !self.eat(&Token::RBracket) {
            loop {
                args.push(self.parse_expr()?);
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
            self.expect(&Token::RBracket)?;
        }
        Ok(Expr::Function { name: "__array_ctor__".into(), args, distinct: false, star: false, loc })
    }

    fn parse_trim(&mut self, loc: Loc) -> Result<Expr> {
        self.expect(&Token::LParen)?;
        let name = if self.eat_kw("leading") {
            "ltrim"
        } else if self.eat_kw("trailing") {
            "rtrim"
        } else {
            self.eat_kw("both");
            "btrim"
        };
        let mut chars = None;
        if !self.eat_kw("from") {
            let e = self.parse_expr()?;
            if self.eat_kw("from") {
                chars = Some(e);
            } else {
                self.expect(&Token::RParen)?;
                return Ok(Expr::Function { name: name.into(), args: vec![e], distinct: false, star: false, loc });
            }
        }
        let s = self.parse_expr()?;
        self.expect(&Token::RParen)?;
        let mut args = vec![s];
        if let Some(c) = chars {
            args.push(c);
        }
        Ok(Expr::Function { name: name.into(), args, distinct: false, star: false, loc })
    }

    fn parse_substring(&mut self, loc: Loc) -> Result<Expr> {
        self.expect(&Token::LParen)?;
        let s = self.parse_expr()?;
        let mut args = vec![s];
        if self.eat(&Token::Comma) {
            args.push(self.parse_expr()?);
            if self.eat(&Token::Comma) {
                args.push(self.parse_expr()?);
            }
        } else {
            if self.eat_kw("from") {
                args.push(self.parse_expr()?);
            } else {
                args.push(Expr::Literal(Value::Int(1), Loc::none()));
            }
            if self.eat_kw("for") {
                args.push(self.parse_expr()?);
            }
        }
        self.expect(&Token::RParen)?;
        Ok(Expr::Function { name: "substring".into(), args, distinct: false, star: false, loc })
    }

    fn parse_ident_expr(&mut self, first: String, loc: Loc) -> Result<Expr> {
        if self.peek() == &Token::LParen {
            self.next();
            let name = first.to_lowercase();
            // count(*)
            if self.eat_op("*") {
                self.expect(&Token::RParen)?;
                let f = Expr::Function { name, args: vec![], distinct: false, star: true, loc };
                return self.parse_agg_suffix(f);
            }
            let distinct = self.eat_kw("distinct");
            if !distinct {
                self.eat_kw("all");
            }
            let mut args = Vec::new();
            if !self.eat(&Token::RParen) {
                loop {
                    args.push(self.parse_expr()?);
                    if !self.eat(&Token::Comma) {
                        break;
                    }
                }
                if self.at_kws_order_by() {
                    return Err(PgError::new("0A000", "ORDER BY in aggregate calls is not supported yet").at_loc(loc));
                }
                self.expect(&Token::RParen)?;
            }
            let f = Expr::Function { name, args, distinct, star: false, loc };
            return self.parse_agg_suffix(f);
        }
        if self.eat(&Token::Dot) {
            let mut second = self.ident()?;
            // schema.table.column
            if self.eat(&Token::Dot) {
                let third = self.ident()?;
                return Ok(Expr::Column { table: Some(second), name: third, loc });
            }
            if self.peek() == &Token::LParen {
                // schema-qualified function, e.g. pg_catalog.lower(x)
                return self.parse_ident_expr(std::mem::take(&mut second), loc);
            }
            return Ok(Expr::Column { table: Some(first), name: second, loc });
        }
        Ok(Expr::Column { table: None, name: first, loc })
    }

    /// FILTER (WHERE ...) after an aggregate call; OVER is not supported yet.
    fn parse_agg_suffix(&mut self, f: Expr) -> Result<Expr> {
        if self.at_kw("filter") && self.peek_n(1) == &Token::LParen {
            self.next();
            self.next();
            self.expect_kw("where")?;
            let cond = self.parse_expr()?;
            self.expect(&Token::RParen)?;
            let Expr::Function { name, mut args, distinct, star, loc } = f else { unreachable!() };
            // encoded as an extra trailing argument of a "__filter__" wrapper
            args.push(cond);
            return Ok(Expr::Function { name: format!("__filter__{name}"), args, distinct, star, loc });
        }
        if self.at_kw("over") {
            let loc = match &f {
                Expr::Function { loc, .. } => *loc,
                _ => Loc::none(),
            };
            self.next();
            let over = self.parse_window_spec()?;
            return Ok(Expr::Window { func: Box::new(f), over, loc });
        }
        Ok(f)
    }

    fn parse_window_spec(&mut self) -> Result<WindowSpec> {
        self.expect(&Token::LParen)?;
        let mut spec = WindowSpec::default();
        if self.eat_kws(&["partition", "by"]) {
            loop {
                spec.partition_by.push(self.parse_expr()?);
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
        }
        if self.eat_kws(&["order", "by"]) {
            loop {
                let expr = self.parse_expr()?;
                let asc = if self.eat_kw("desc") {
                    false
                } else {
                    self.eat_kw("asc");
                    true
                };
                let nulls_first = if self.eat_kws(&["nulls", "first"]) {
                    Some(true)
                } else if self.eat_kws(&["nulls", "last"]) {
                    Some(false)
                } else {
                    None
                };
                spec.order_by.push(OrderByItem { expr, asc, nulls_first });
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
        }
        if self.at_kw("rows") || self.at_kw("range") || self.at_kw("groups") {
            let rows = self.at_kw("rows");
            self.next();
            let (start, end) = if self.eat_kw("between") {
                let a = self.parse_frame_bound()?;
                self.expect_kw("and")?;
                let b = self.parse_frame_bound()?;
                (a, b)
            } else {
                (self.parse_frame_bound()?, FrameBound::CurrentRow)
            };
            spec.frame = Some(WindowFrame { rows, start, end });
            if self.eat_kw("exclude") {
                return Err(PgError::new("0A000", "frame exclusion is not supported yet"));
            }
        }
        self.expect(&Token::RParen)?;
        Ok(spec)
    }

    fn parse_frame_bound(&mut self) -> Result<FrameBound> {
        if self.eat_kw("unbounded") {
            if self.eat_kw("preceding") {
                return Ok(FrameBound::UnboundedPreceding);
            }
            self.expect_kw("following")?;
            return Ok(FrameBound::UnboundedFollowing);
        }
        if self.eat_kw("current") {
            self.expect_kw("row")?;
            return Ok(FrameBound::CurrentRow);
        }
        let n = match self.next() {
            Token::Integer(i) => i,
            _ => return Err(self.unexpected()),
        };
        if self.eat_kw("preceding") {
            Ok(FrameBound::Preceding(n))
        } else {
            self.expect_kw("following")?;
            Ok(FrameBound::Following(n))
        }
    }

    fn at_kws_order_by(&self) -> bool {
        self.at_kw("order") && self.peek_n(1).is_keyword("by")
    }

    fn parse_case(&mut self) -> Result<Expr> {
        let operand = if self.at_kw("when") {
            None
        } else {
            Some(Box::new(self.parse_expr()?))
        };
        let mut whens = Vec::new();
        while self.eat_kw("when") {
            let c = self.parse_expr()?;
            self.expect_kw("then")?;
            let r = self.parse_expr()?;
            whens.push((c, r));
        }
        if whens.is_empty() {
            return Err(self.unexpected());
        }
        let else_expr = if self.eat_kw("else") {
            Some(Box::new(self.parse_expr()?))
        } else {
            None
        };
        self.expect_kw("end")?;
        Ok(Expr::Case { operand, whens, else_expr })
    }
}

#[derive(Clone, Copy, PartialEq)]
enum InfixKind {
    Or,
    And,
    Is,
    Keyword,
    Binary,
    Cast,
    AtTimeZone,
    Subscript,
}

// Operator precedence, following gram.y (low -> high).
const PREC_OR: u8 = 1;
const PREC_AND: u8 = 2;
const PREC_NOT: u8 = 3;
const PREC_IS: u8 = 4;
const PREC_CMP: u8 = 5;
const PREC_IN: u8 = 6;
const PREC_OTHER: u8 = 7;
const PREC_ADD: u8 = 8;
const PREC_MUL: u8 = 9;
const PREC_POW: u8 = 10;
const PREC_UNARY: u8 = 11;
const PREC_CAST: u8 = 12;

fn token_text(t: &Token) -> String {
    match t {
        Token::Ident(s) => s.clone(),
        Token::QuotedIdent(s) => s.clone(),
        Token::Integer(i) => i.to_string(),
        Token::Number(n) => n.clone(),
        Token::String(s) => format!("'{s}'"),
        Token::Param(n) => format!("${n}"),
        Token::Op(o) => o.clone(),
        Token::LParen => "(".into(),
        Token::RParen => ")".into(),
        Token::LBracket => "[".into(),
        Token::RBracket => "]".into(),
        Token::Comma => ",".into(),
        Token::Semicolon => ";".into(),
        Token::Dot => ".".into(),
        Token::DoubleColon => "::".into(),
        Token::Colon => ":".into(),
        Token::Eof => "".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one(sql: &str) -> Statement {
        let mut v = parse_sql(sql).unwrap();
        assert_eq!(v.len(), 1);
        v.remove(0)
    }

    #[test]
    fn precedence() {
        let Statement::Select(q) = one("select 1 + 2 * 3") else { panic!() };
        let SetExpr::Select(s) = q.body else { panic!() };
        let SelectItem::Expr { expr, .. } = &s.projection[0] else { panic!() };
        match expr {
            Expr::Binary { op: BinaryOp::Add, right, .. } => {
                assert!(matches!(**right, Expr::Binary { op: BinaryOp::Mul, .. }))
            }
            _ => panic!("{expr:?}"),
        }
    }

    #[test]
    fn statements_parse() {
        for sql in [
            "create table t (id serial primary key, name varchar(20) not null default 'x', v double precision)",
            "insert into t (a, b) values (1, 'x'), (2, null) returning *",
            "update t set a = a + 1 where b is not null",
            "delete from t where a in (1, 2, 3)",
            "select distinct a, count(*) as c from t group by a having count(*) > 1 order by c desc limit 10 offset 2",
            "select * from a join b on a.id = b.id left join c using (id)",
            "select a from t union all select b from u except select 1",
            "select case when a between 1 and 2 then 'x' else 'y' end from t",
            "select x::int, cast(y as text), 'a' || 'b' from t where c not like 'a%'",
            "with c as (select 1 as x) select * from c",
            "select * from (select 1) as s(x)",
            "begin; commit; rollback",
            "select exists (select 1), (select max(a) from t), a = any (select 1)",
        ] {
            parse_sql(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
        }
    }

    #[test]
    fn syntax_errors() {
        let e = parse_sql("select from where").unwrap_err();
        assert_eq!(e.code, "42601");
        let e = parse_sql("select 1 +").unwrap_err();
        assert_eq!(e.message, "syntax error at end of input");
    }
}
