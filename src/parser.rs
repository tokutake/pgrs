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
    for tokens in split_statements(sql)? {
        let mut p = Parser { tokens, pos: 0 };
        let stmt = p.parse_statement()?;
        if p.peek() != &Token::Eof {
            return Err(p.unexpected());
        }
        out.push(stmt);
    }
    Ok(out)
}

pub struct Parser {
    tokens: Vec<Token>,
    pos: usize,
}

impl Parser {
    pub fn from_tokens(tokens: Vec<Token>) -> Self {
        Parser { tokens, pos: 0 }
    }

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
        match self.peek() {
            Token::Eof => PgError::syntax("syntax error at end of input"),
            t => PgError::syntax(format!("syntax error at or near \"{}\"", token_text(t))),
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
                self.next();
                self.eat_kw("transaction");
                self.eat_kw("work");
                self.skip_to_end();
                Ok(Statement::Begin)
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
                Ok(Statement::Rollback)
            }
            "set" => {
                self.next();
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
                uniques: vec![],
                as_query: Some(Box::new(q)),
            }));
        }

        self.expect(&Token::LParen)?;
        let mut columns = Vec::new();
        let mut primary_key = None;
        let mut uniques = Vec::new();
        if !self.eat(&Token::RParen) {
            loop {
                if self.eat_kw("constraint") {
                    self.ident()?;
                }
                if self.eat_kws(&["primary", "key"]) {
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
        // array types not supported; accept and reject clearly
        if self.peek() == &Token::LBracket {
            return Err(PgError::new("0A000", "array types are not supported yet"));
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
        };
        loop {
            if self.eat_kw("constraint") {
                self.ident()?;
            }
            if self.eat_kws(&["not", "null"]) {
                col.not_null = true;
            } else if self.eat_kw("null") {
                col.not_null = false;
            } else if self.eat_kws(&["primary", "key"]) {
                col.primary_key = true;
                col.not_null = true;
            } else if self.eat_kw("unique") {
                col.unique = true;
            } else if self.eat_kw("default") {
                col.default = Some(self.parse_expr_prec(PREC_ADD)?);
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
        let table = self.object_name()?;
        if self.eat_kw("as") {
            self.ident()?;
        }
        let mut columns = None;
        if self.peek() == &Token::LParen
            && matches!(self.peek_n(1), Token::Ident(s) if s != "select" && s != "with" && s != "values")
        {
            columns = Some(self.paren_ident_list()?);
        } else if self.peek() == &Token::LParen && matches!(self.peek_n(1), Token::QuotedIdent(_)) {
            columns = Some(self.paren_ident_list()?);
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
            columns,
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
        let table = self.object_name()?;
        let alias = self.parse_opt_alias()?;
        self.expect_kw("set")?;
        let mut assignments = Vec::new();
        loop {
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
                }
            } else {
                self.parse_expr()?
            };
            assignments.push((col, e));
            if !self.eat(&Token::Comma) {
                break;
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
            alias,
            assignments,
            selection,
            returning,
        }))
    }

    fn parse_delete(&mut self) -> Result<Statement> {
        self.expect_kw("delete")?;
        self.expect_kw("from")?;
        self.eat_kw("only");
        let table = self.object_name()?;
        let alias = self.parse_opt_alias()?;
        let selection = if self.eat_kw("where") {
            Some(self.parse_expr()?)
        } else {
            None
        };
        let returning = self.parse_returning()?;
        Ok(Statement::Delete(Delete {
            table,
            alias,
            selection,
            returning,
        }))
    }

    // ---------------------------------------------------------------- queries

    pub fn parse_query(&mut self) -> Result<Query> {
        let mut ctes = Vec::new();
        if self.eat_kw("with") {
            if self.eat_kw("recursive") {
                return Err(PgError::new("0A000", "WITH RECURSIVE is not supported yet"));
            }
            loop {
                let name = self.ident()?;
                self.expect_kw("as")?;
                let _ = self.eat_kws(&["not", "materialized"]) || self.eat_kw("materialized");
                self.expect(&Token::LParen)?;
                let q = self.parse_query()?;
                self.expect(&Token::RParen)?;
                ctes.push((name, q));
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
        loop {
            if self.eat_kw("limit") {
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
                    Expr::Literal(Value::Int(1))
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
            body,
            order_by,
            limit,
            offset,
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
                from: vec![TableRef::Table { name, alias: None }],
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
        if self.eat(&Token::LParen) {
            if self.at_kw("select") || self.at_kw("values") || self.at_kw("with") {
                let q = self.parse_query()?;
                self.expect(&Token::RParen)?;
                let alias = self.parse_opt_alias()?.ok_or_else(|| {
                    PgError::syntax("subquery in FROM must have an alias")
                })?;
                let column_aliases = if self.peek() == &Token::LParen {
                    self.paren_ident_list()?
                } else {
                    vec![]
                };
                return Ok(TableRef::Subquery {
                    query: Box::new(q),
                    alias,
                    column_aliases,
                });
            }
            let t = self.parse_table_ref()?;
            self.expect(&Token::RParen)?;
            return Ok(t);
        }
        self.eat_kw("only");
        let name = self.object_name()?;
        let alias = self.parse_opt_alias()?;
        if alias.is_some() && self.peek() == &Token::LParen {
            // column alias list on a table: not supported yet
            return Err(PgError::new("0A000", "column aliases on tables are not supported yet"));
        }
        Ok(TableRef::Table { name, alias })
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
        if self.eat_kw("not") {
            let e = self.parse_expr_prec(PREC_NOT)?;
            return Ok(Expr::Unary {
                op: UnaryOp::Not,
                expr: Box::new(e),
            });
        }
        if self.eat_op("-") {
            let e = self.parse_expr_prec(PREC_UNARY)?;
            // fold negative literals
            return Ok(match e {
                Expr::Literal(Value::Int(i)) => Expr::Literal(Value::Int(-i)),
                Expr::Literal(Value::Numeric(f, s)) => Expr::Literal(Value::Numeric(-f, s)),
                e => Expr::Unary {
                    op: UnaryOp::Neg,
                    expr: Box::new(e),
                },
            });
        }
        if self.eat_op("+") {
            let e = self.parse_expr_prec(PREC_UNARY)?;
            return Ok(Expr::Unary {
                op: UnaryOp::Plus,
                expr: Box::new(e),
            });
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
            _ => return None,
        })
    }

    fn parse_infix(&mut self, left: Expr, prec: u8, kind: InfixKind) -> Result<Expr> {
        match kind {
            InfixKind::Or | InfixKind::And => {
                self.next();
                let right = self.parse_expr_prec(prec + 1)?;
                Ok(Expr::Binary {
                    op: if kind == InfixKind::Or { BinaryOp::Or } else { BinaryOp::And },
                    left: Box::new(left),
                    right: Box::new(right),
                })
            }
            InfixKind::Cast => {
                self.next();
                let (ty, _) = self.parse_type()?;
                Ok(Expr::Cast {
                    expr: Box::new(left),
                    ty,
                })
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
                } else if self.eat_kw("in") {
                    self.expect(&Token::LParen)?;
                    if self.at_kw("select") || self.at_kw("with") || self.at_kw("values") {
                        let q = self.parse_query()?;
                        self.expect(&Token::RParen)?;
                        return Ok(Expr::InSubquery {
                            expr: Box::new(left),
                            query: Box::new(q),
                            negated,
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
                {
                    let all = self.next().is_keyword("all");
                    self.expect(&Token::LParen)?;
                    let q = self.parse_query()?;
                    self.expect(&Token::RParen)?;
                    return Ok(Expr::Function {
                        name: if all { format!("__all__{op}") } else { format!("__any__{op}") },
                        args: vec![left, Expr::ScalarSubquery(Box::new(q))],
                        distinct: false,
                        star: false,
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
                        return Err(PgError::new(
                            "42883",
                            format!("operator does not exist: {other}"),
                        ))
                    }
                };
                Ok(Expr::Binary {
                    op: bop,
                    left: Box::new(left),
                    right: Box::new(right),
                })
            }
        }
    }

    fn parse_primary(&mut self) -> Result<Expr> {
        let t = self.next();
        match t {
            Token::Integer(i) => Ok(Expr::Literal(Value::Int(i))),
            Token::Number(n) => {
                let scale = n
                    .find('.')
                    .filter(|_| !n.contains(['e', 'E']))
                    .map(|p| (n.len() - p - 1) as u32);
                let f: f64 = n.parse().map_err(|_| PgError::syntax(format!("invalid number {n}")))?;
                Ok(Expr::Literal(Value::Numeric(f, scale.or(Some(0)).filter(|_| !n.contains(['e','E'])))))
            }
            Token::String(s) => Ok(Expr::Literal(Value::Text(s))).map(|e| Expr::Cast {
                expr: Box::new(e),
                ty: DataType::Unknown,
            }),
            Token::Param(n) => Ok(Expr::Param(n)),
            Token::LParen => {
                if self.at_kw("select") || self.at_kw("with") || self.at_kw("values") {
                    let q = self.parse_query()?;
                    self.expect(&Token::RParen)?;
                    return Ok(Expr::ScalarSubquery(Box::new(q)));
                }
                let e = self.parse_expr()?;
                if self.peek() == &Token::Comma {
                    return Err(PgError::new("0A000", "row constructors are not supported yet"));
                }
                self.expect(&Token::RParen)?;
                Ok(e)
            }
            Token::QuotedIdent(name) => self.parse_ident_expr(name),
            Token::Ident(kw) => match kw.as_str() {
                "null" => Ok(Expr::Literal(Value::Null)),
                "true" => Ok(Expr::Literal(Value::Bool(true))),
                "false" => Ok(Expr::Literal(Value::Bool(false))),
                "case" => self.parse_case(),
                "cast" => {
                    self.expect(&Token::LParen)?;
                    let e = self.parse_expr()?;
                    self.expect_kw("as")?;
                    let (ty, _) = self.parse_type()?;
                    self.expect(&Token::RParen)?;
                    Ok(Expr::Cast { expr: Box::new(e), ty })
                }
                "exists" => {
                    self.expect(&Token::LParen)?;
                    let q = self.parse_query()?;
                    self.expect(&Token::RParen)?;
                    Ok(Expr::Exists { query: Box::new(q), negated: false })
                }
                // typed literals: int 'x', text 'x', etc.
                "int" | "integer" | "int4" | "int8" | "bigint" | "smallint" | "text" | "boolean"
                | "bool" | "real" | "float8" | "float4" | "numeric" | "varchar" | "double"
                    if matches!(self.peek(), Token::String(_))
                        || (kw == "double" && self.at_kw("precision")) =>
                {
                    self.pos -= 1;
                    let (ty, _) = self.parse_type()?;
                    let s = match self.next() {
                        Token::String(s) => s,
                        _ => return Err(self.unexpected()),
                    };
                    Ok(Expr::Cast {
                        expr: Box::new(Expr::Literal(Value::Text(s))),
                        ty,
                    })
                }
                "current_date" | "current_timestamp" | "current_user" | "session_user"
                | "current_schema" | "current_catalog" | "localtimestamp" => {
                    Ok(Expr::Function { name: kw, args: vec![], distinct: false, star: false })
                }
                "trim" if self.peek() == &Token::LParen => self.parse_trim(),
                "position" if self.peek() == &Token::LParen => {
                    self.next();
                    let sub = self.parse_expr_prec(PREC_IN + 1)?;
                    self.expect_kw("in")?;
                    let s = self.parse_expr()?;
                    self.expect(&Token::RParen)?;
                    Ok(Expr::Function { name: "strpos".into(), args: vec![s, sub], distinct: false, star: false })
                }
                "substring" if self.peek() == &Token::LParen => self.parse_substring(),
                "extract" if self.peek() == &Token::LParen => {
                    Err(PgError::new("0A000", "date/time types are not supported yet"))
                }
                _ if RESERVED.contains(&kw.as_str()) && self.peek() != &Token::LParen => {
                    self.pos -= 1;
                    Err(self.unexpected())
                }
                _ => self.parse_ident_expr(kw),
            },
            _ => {
                self.pos -= 1;
                Err(self.unexpected())
            }
        }
    }

    fn parse_trim(&mut self) -> Result<Expr> {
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
                return Ok(Expr::Function { name: name.into(), args: vec![e], distinct: false, star: false });
            }
        }
        let s = self.parse_expr()?;
        self.expect(&Token::RParen)?;
        let mut args = vec![s];
        if let Some(c) = chars {
            args.push(c);
        }
        Ok(Expr::Function { name: name.into(), args, distinct: false, star: false })
    }

    fn parse_substring(&mut self) -> Result<Expr> {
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
                args.push(Expr::Literal(Value::Int(1)));
            }
            if self.eat_kw("for") {
                args.push(self.parse_expr()?);
            }
        }
        self.expect(&Token::RParen)?;
        Ok(Expr::Function { name: "substr".into(), args, distinct: false, star: false })
    }

    fn parse_ident_expr(&mut self, first: String) -> Result<Expr> {
        if self.peek() == &Token::LParen {
            self.next();
            let mut name = first;
            // count(*)
            if self.eat_op("*") {
                self.expect(&Token::RParen)?;
                return Ok(Expr::Function { name, args: vec![], distinct: false, star: true });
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
                    return Err(PgError::new("0A000", "ORDER BY in aggregate calls is not supported yet"));
                }
                self.expect(&Token::RParen)?;
            }
            if self.at_kw("filter") || self.at_kw("over") {
                return Err(PgError::new(
                    "0A000",
                    format!("{} clause is not supported yet", token_text(self.peek()).to_uppercase()),
                ));
            }
            name = name.to_lowercase();
            return Ok(Expr::Function { name, args, distinct, star: false });
        }
        if self.eat(&Token::Dot) {
            let mut second = self.ident()?;
            // schema.table.column
            if self.eat(&Token::Dot) {
                let third = self.ident()?;
                return Ok(Expr::Column { table: Some(second), name: third });
            }
            if self.peek() == &Token::LParen {
                // schema-qualified function, e.g. pg_catalog.lower(x)
                return self.parse_ident_expr(std::mem::take(&mut second));
            }
            return Ok(Expr::Column { table: Some(first), name: second });
        }
        Ok(Expr::Column { table: None, name: first })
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
