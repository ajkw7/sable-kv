mod copy;
mod cursor;
mod sequence;

use crate::array;
use crate::catalog::RefAction;
use crate::error::{Result, SqlError};
use crate::exec::spill::{WORK_MEM, parse_work_mem};
use crate::mvcc::IsolationLevel;
use crate::pattern;
use crate::sequence::SequenceKind;
use crate::sql::ast::{
    AlterAction, AlterTableStmt, BinaryOp, ColumnSpec, ConflictTarget, ConflictUpdate,
    CreateIndexStmt, CreateTableStmt, Cte, DeleteStmt, Expr, ForeignKeySpec, InsertStmt,
    JoinClause, JoinType, OnConflict, OrderByItem, Overriding, SelectItem, SelectStmt,
    SequenceSpec, Statement, TableFactor, UnaryOp, UnionArm, UpdateStmt, With,
};
use crate::sql::lexer::{Span, Token, TokenKind, tokenize};
use crate::types::{DataType, RegKind, Value};

/// Maximum height of an expression tree, and maximum number of joined tables.
///
/// Binding, optimizing, evaluating and dropping a statement all recurse over these, so
/// this is what keeps a hostile query from overflowing a connection thread's stack.
const MAX_DEPTH: usize = 100;

/// How many levels a query inside another one counts for, since it takes more stack than an
/// expression.
const QUERY_DEPTH: usize = 5;

/// Words that are no keywords, so that they still work as names, but that end a clause
/// instead of being an alias without `AS`.
const NOT_AN_ALIAS: [&str; 2] = ["RETURNING", "UNION"];

/// The tag of the command that forgets the numbers for `currval`.
pub(crate) const DISCARD_SEQUENCES: &str = "DISCARD SEQUENCES";

/// Parses one or more semicolon-separated SQL statements.
pub fn parse_sql(input: &str) -> Result<Vec<Statement>> {
    let tokens = tokenize(input)?;
    let mut parser = Parser {
        tokens,
        pos: 0,
        depth: 0,
        height: 0,
    };
    let mut stmts = Vec::new();

    while !parser.at_eof() {
        while parser.eat(&TokenKind::Semicolon) {}
        if parser.at_eof() {
            break;
        }
        stmts.push(parser.parse_statement()?);
        if !parser.at_eof() {
            parser.expect(&TokenKind::Semicolon)?;
        }
    }
    Ok(stmts)
}

pub(crate) const DEFAULT_ISOLATION: &str = "default_transaction_isolation";
pub(crate) const DEFAULT_READ_ONLY: &str = "default_transaction_read_only";

/// Returns the statement that gives the setting `name` this value, if it is `work_mem` or one of
/// the modes that later transactions start with.
pub(crate) fn default_mode(name: &str, value: &str) -> Result<Option<Statement>> {
    if name.eq_ignore_ascii_case(WORK_MEM) {
        return Ok(Some(if value.eq_ignore_ascii_case("default") {
            Statement::ResetDefaults {
                isolation: false,
                read_only: false,
                work_mem: true,
                tag: "SET",
            }
        } else {
            Statement::SetDefaults {
                isolation: None,
                read_only: None,
                work_mem: Some(parse_work_mem(value)?),
            }
        }));
    }
    let is_isolation = name.eq_ignore_ascii_case(DEFAULT_ISOLATION);
    if !is_isolation && !name.eq_ignore_ascii_case(DEFAULT_READ_ONLY) {
        return Ok(None);
    }
    let value = value.to_ascii_lowercase();
    if value == "default" {
        return Ok(Some(Statement::ResetDefaults {
            isolation: is_isolation,
            read_only: !is_isolation,
            work_mem: false,
            tag: "SET",
        }));
    }
    let isolation = match value.as_str() {
        "serializable" => Some(IsolationLevel::Serializable),
        "repeatable read" | "read committed" | "read uncommitted" => {
            Some(IsolationLevel::SnapshotIsolation)
        }
        _ => None,
    };
    let read_only = match value.as_str() {
        "on" | "true" | "yes" | "1" => Some(true),
        "off" | "false" | "no" | "0" => Some(false),
        _ => None,
    };
    let (isolation, read_only) = if is_isolation {
        (isolation, None)
    } else {
        (None, read_only)
    };
    if isolation.is_none() && read_only.is_none() {
        return Err(SqlError::InvalidParameter(format!(
            "invalid value for parameter \"{name}\": \"{value}\""
        )));
    }
    Ok(Some(Statement::SetDefaults {
        isolation,
        read_only,
        work_mem: None,
    }))
}

struct Parser {
    tokens: Vec<Token>,
    pos: usize,
    /// Current recursion depth of the parser.
    depth: usize,
    /// Height of the expression tree being built, as the maximum over its parts so far.
    height: usize,
}

/// Returns two bounds for each of the `subscripts`, if one of them is a slice.
fn slice_bounds(subscripts: &[(Expr, Option<Expr>)]) -> Option<Vec<Expr>> {
    if subscripts.iter().all(|(_, to)| to.is_none()) {
        return None;
    }
    // With a slice anywhere, `[n]` stands for `[1:n]`.
    let bounds = subscripts.iter().flat_map(|(from, to)| match to {
        Some(to) => [from.clone(), to.clone()],
        None => [Expr::Literal(Value::Int64(1)), from.clone()],
    });
    Some(bounds.collect())
}

fn check_depth(depth: usize) -> Result<()> {
    if depth > MAX_DEPTH {
        return Err(SqlError::TooComplex(format!(
            "nesting exceeds the limit of {MAX_DEPTH}"
        )));
    }
    Ok(())
}

impl Parser {
    fn peek_kind(&self) -> &TokenKind {
        self.tokens
            .get(self.pos)
            .map(|t| &t.kind)
            .unwrap_or(&TokenKind::Eof)
    }

    fn peek_span(&self) -> Span {
        self.tokens
            .get(self.pos)
            .map(|t| t.span)
            .unwrap_or(Span { line: 1, col: 1 })
    }

    fn peek_next_kind(&self) -> &TokenKind {
        self.tokens
            .get(self.pos + 1)
            .map(|t| &t.kind)
            .unwrap_or(&TokenKind::Eof)
    }

    fn at_eof(&self) -> bool {
        matches!(self.peek_kind(), TokenKind::Eof)
    }

    fn advance(&mut self) -> Token {
        let tok = self.tokens.get(self.pos).cloned().unwrap_or(Token {
            kind: TokenKind::Eof,
            span: Span { line: 1, col: 1 },
            is_quoted: false,
        });
        if self.pos < self.tokens.len() {
            self.pos += 1;
        }
        tok
    }

    fn eat(&mut self, expected: &TokenKind) -> bool {
        if self.peek_kind() == expected {
            self.advance();
            true
        } else {
            false
        }
    }

    fn expect(&mut self, expected: &TokenKind) -> Result<()> {
        if self.peek_kind() == expected {
            self.advance();
            Ok(())
        } else {
            let span = self.peek_span();
            Err(SqlError::Parse(format!(
                "expected {expected:?}, got {:?} at line {}, col {}",
                self.peek_kind(),
                span.line,
                span.col
            )))
        }
    }

    /// Returns whether the next token is `word`, which is not a reserved keyword.
    fn at_word(&self, word: &str) -> bool {
        matches!(self.peek_kind(), TokenKind::Ident(s) if s.eq_ignore_ascii_case(word))
    }

    fn eat_word(&mut self, word: &str) -> bool {
        let found = self.at_word(word);
        if found {
            self.advance();
        }
        found
    }

    fn expect_word(&mut self, word: &str) -> Result<()> {
        if self.eat_word(word) {
            return Ok(());
        }
        let span = self.peek_span();
        Err(SqlError::Parse(format!(
            "expected {word}, got {:?} at line {}, col {}",
            self.peek_kind(),
            span.line,
            span.col
        )))
    }

    fn expect_ident(&mut self) -> Result<String> {
        let tok = self.advance();
        match tok.kind {
            TokenKind::Ident(s) => Ok(s),
            other => Err(SqlError::Parse(format!(
                "expected identifier, got {other:?} at line {}, col {}",
                tok.span.line, tok.span.col
            ))),
        }
    }

    /// Parses the name of a table or index that a statement changes. Only those in the schema
    /// `public` can be.
    fn parse_target_name(&mut self) -> Result<String> {
        let (schema, name) = self.parse_qualified_name()?;
        target_name(schema, name)
    }

    /// Parses `[schema.]name`.
    fn parse_qualified_name(&mut self) -> Result<(Option<String>, String)> {
        let name = self.expect_ident()?;
        if !self.eat(&TokenKind::Dot) {
            return Ok((None, name));
        }
        // The only keyword that is the name of a relation, in `information_schema`.
        let relation = if self.eat(&TokenKind::Tables) {
            "tables".into()
        } else {
            self.expect_ident()?
        };
        Ok((Some(name), relation))
    }

    /// Skips the schema in `schema.table.column` and `schema.table.*`.
    fn eat_schema_of_column(&mut self) {
        let kind = |offset: usize| self.tokens.get(self.pos + offset).map(|t| &t.kind);
        if matches!(
            (kind(0), kind(1), kind(2), kind(3)),
            (Some(TokenKind::Ident(schema)), Some(TokenKind::Dot), Some(TokenKind::Ident(_)), Some(TokenKind::Dot))
                if is_schema(schema)
        ) {
            self.pos += 2;
        }
    }

    fn parse_statement(&mut self) -> Result<Statement> {
        if self.at_with() {
            let with = self.parse_with()?;
            return match self.peek_kind() {
                TokenKind::Insert => Ok(Statement::Insert(self.parse_insert(with)?)),
                TokenKind::Update => Ok(Statement::Update(self.parse_update(with)?)),
                TokenKind::Delete => Ok(Statement::Delete(self.parse_delete(with)?)),
                _ => Ok(Statement::Select(Box::new(self.parse_query_after(with)?))),
            };
        }
        if self.eat_word("ALTER") {
            if self.eat_word("SEQUENCE") {
                return self.parse_alter_sequence();
            }
            return Ok(Statement::AlterTable(self.parse_alter_table()?));
        }
        if let TokenKind::Ident(word) = self.peek_kind() {
            let word = word.to_ascii_uppercase();
            if let Some(statement) = self.parse_session_command(&word)? {
                return Ok(statement);
            }
        }
        match self.peek_kind() {
            TokenKind::Select | TokenKind::Values | TokenKind::LParen => {
                Ok(Statement::Select(Box::new(self.parse_query()?)))
            }
            TokenKind::Insert => Ok(Statement::Insert(self.parse_insert(With::default())?)),
            TokenKind::Update => Ok(Statement::Update(self.parse_update(With::default())?)),
            TokenKind::Delete => Ok(Statement::Delete(self.parse_delete(With::default())?)),
            TokenKind::Create => self.parse_create(),
            TokenKind::Drop => self.parse_drop(),
            TokenKind::Begin => self.parse_begin(),
            TokenKind::Commit | TokenKind::End => {
                self.advance();
                let _ = self.eat(&TokenKind::Transaction) || self.eat(&TokenKind::Work);
                Ok(Statement::Commit)
            }
            TokenKind::Rollback => self.parse_rollback(),
            TokenKind::Savepoint => {
                self.advance();
                Ok(Statement::Savepoint(self.expect_ident()?))
            }
            TokenKind::Release => {
                self.advance();
                let _ = self.eat(&TokenKind::Savepoint);
                Ok(Statement::ReleaseSavepoint(self.expect_ident()?))
            }
            TokenKind::Explain => {
                self.advance();
                let analyze = self.eat(&TokenKind::Analyze);
                self.depth += 1;
                check_depth(self.depth)?;
                let inner = self.parse_statement()?;
                self.depth -= 1;
                Ok(Statement::Explain {
                    analyze,
                    inner: Box::new(inner),
                })
            }
            TokenKind::Show => {
                self.advance();
                self.parse_show()
            }
            TokenKind::Set => self.parse_set(),
            other => {
                let span = self.peek_span();
                Err(SqlError::Parse(format!(
                    "unexpected token {other:?} at line {}, col {}",
                    span.line, span.col
                )))
            }
        }
    }

    /// Not part of `parse_statement`, whose stack frame counts for every nested `EXPLAIN`.
    fn parse_set(&mut self) -> Result<Statement> {
        self.advance();
        if self.eat(&TokenKind::Transaction) {
            let (isolation, read_only) = self.parse_transaction_modes()?;
            return Ok(Statement::SetTransaction {
                isolation,
                read_only,
            });
        }
        // `SET SESSION x` and `SET LOCAL x`
        let mut name = self.expect_ident()?;
        if name.eq_ignore_ascii_case("CONSTRAINTS") {
            if !self.eat_word("ALL") {
                return Err(SqlError::Unsupported(
                    "SET CONSTRAINTS is only supported with ALL".into(),
                ));
            }
            let deferred = self.eat_word("DEFERRED");
            if !deferred {
                self.expect_word("IMMEDIATE")?;
            }
            return Ok(Statement::SetConstraints { deferred });
        }
        let is_local = name.eq_ignore_ascii_case("LOCAL");
        let is_scope = is_local || name.eq_ignore_ascii_case("SESSION");
        if is_scope && matches!(self.peek_kind(), TokenKind::Ident(_)) {
            name = self.expect_ident()?;
        }
        if name.eq_ignore_ascii_case("CHARACTERISTICS") && !is_local {
            self.expect(&TokenKind::As)?;
            self.expect(&TokenKind::Transaction)?;
            let (isolation, read_only) = self.parse_transaction_modes()?;
            return Ok(Statement::SetDefaults {
                isolation,
                read_only,
                work_mem: None,
            });
        }
        if name.eq_ignore_ascii_case("TIME") && self.eat_word("ZONE") {
            name = "timezone".into();
        } else {
            let _ = self.eat(&TokenKind::To) || self.eat(&TokenKind::Eq);
        }
        let value = match self.advance().kind {
            TokenKind::Ident(s) | TokenKind::StringLit(s) => s,
            TokenKind::IntLit(n) => n.to_string(),
            TokenKind::True => "true".into(),
            TokenKind::False => "false".into(),
            TokenKind::Default => "default".into(),
            TokenKind::On => "on".into(),
            TokenKind::Serializable => "serializable".into(),
            other => {
                return Err(SqlError::Parse(format!(
                    "invalid value in SET statement: {other:?}"
                )));
            }
        };
        match default_mode(&name, &value)? {
            Some(Statement::SetDefaults {
                work_mem: work_mem @ Some(_),
                ..
            }) if is_local => Ok(Statement::SetLocalWorkMem(work_mem)),
            Some(Statement::ResetDefaults { work_mem: true, .. }) if is_local => {
                Ok(Statement::SetLocalWorkMem(None))
            }
            // It would only last until the end of the transaction, before it matters.
            Some(_) if is_local => Ok(Statement::Nothing("SET")),
            Some(statement) => Ok(statement),
            None => Ok(Statement::SetParam { name, value }),
        }
    }

    fn parse_begin(&mut self) -> Result<Statement> {
        self.advance();
        let _ = self.eat(&TokenKind::Transaction) || self.eat(&TokenKind::Work);
        let (isolation, read_only) = self.parse_transaction_modes()?;
        Ok(Statement::Begin {
            isolation,
            read_only,
        })
    }

    /// Parses `ISOLATION LEVEL ...`, `READ ONLY`, `READ WRITE` and `[NOT] DEFERRABLE`, with or
    /// without commas. Returns the isolation level and whether to refuse writes.
    fn parse_transaction_modes(&mut self) -> Result<(Option<IsolationLevel>, Option<bool>)> {
        let (mut isolation, mut read_only) = (None, None);
        loop {
            if self.eat(&TokenKind::Isolation) {
                self.expect(&TokenKind::Level)?;
                isolation = Some(self.parse_isolation_level()?);
            } else if self.eat(&TokenKind::Read) {
                let is_only = self.eat_word("ONLY");
                if !is_only {
                    self.expect_word("WRITE")?;
                }
                read_only = Some(is_only);
            } else if self.eat(&TokenKind::Not) {
                self.expect_word("DEFERRABLE")?;
            } else if !self.eat_word("DEFERRABLE") {
                return Ok((isolation, read_only));
            }
            let _ = self.eat(&TokenKind::Comma);
        }
    }

    /// Parses the commands that start with `word`, which is not a keyword. Returns `None` if
    /// there is none.
    fn parse_session_command(&mut self, word: &str) -> Result<Option<Statement>> {
        let start = self.pos;
        self.advance();
        let statement = match word {
            "START" => {
                self.pos = start;
                if !matches!(self.tokens.get(start + 1), Some(t) if t.kind == TokenKind::Transaction)
                {
                    return Ok(None);
                }
                self.parse_begin()?
            }
            "ABORT" => {
                let _ = self.eat(&TokenKind::Transaction) || self.eat(&TokenKind::Work);
                Statement::Rollback
            }
            "COPY" => self.parse_copy()?,
            "DECLARE" => self.parse_declare()?,
            "FETCH" => self.parse_fetch(false)?,
            "MOVE" => self.parse_fetch(true)?,
            "CLOSE" => self.parse_close()?,
            "DEALLOCATE" => {
                let _ = self.eat_word("PREPARE");
                let name = self.expect_ident()?;
                Statement::Deallocate((!name.eq_ignore_ascii_case("ALL")).then_some(name))
            }
            "DISCARD" => {
                let parts = ["PLANS", "TEMP", "TEMPORARY"];
                if self.eat_word("SEQUENCES") {
                    Statement::Nothing(DISCARD_SEQUENCES)
                } else if parts.iter().any(|part| self.eat_word(part)) {
                    Statement::Nothing("DISCARD")
                } else {
                    self.expect_word("ALL")?;
                    Statement::DiscardAll
                }
            }
            "UNLISTEN" => {
                if !self.eat(&TokenKind::Star) {
                    self.expect_ident()?;
                }
                Statement::Nothing("UNLISTEN")
            }
            "RESET" => {
                let name = if self.eat(&TokenKind::Transaction) {
                    self.expect(&TokenKind::Isolation)?;
                    self.expect(&TokenKind::Level)?;
                    String::new()
                } else {
                    self.expect_ident()?
                };
                if name.eq_ignore_ascii_case("TIME") {
                    let _ = self.eat_word("ZONE");
                }
                let all = name.eq_ignore_ascii_case("ALL");
                let isolation = all || name.eq_ignore_ascii_case(DEFAULT_ISOLATION);
                let read_only = all || name.eq_ignore_ascii_case(DEFAULT_READ_ONLY);
                let work_mem = all || name.eq_ignore_ascii_case(WORK_MEM);
                if isolation || read_only || work_mem {
                    Statement::ResetDefaults {
                        isolation,
                        read_only,
                        work_mem,
                        tag: "RESET",
                    }
                } else {
                    // The other settings always have their default.
                    Statement::Nothing("RESET")
                }
            }
            _ => {
                self.pos = start;
                return Ok(None);
            }
        };
        Ok(Some(statement))
    }

    fn parse_show(&mut self) -> Result<Statement> {
        if self.eat(&TokenKind::Tables) {
            return Ok(Statement::ShowTables);
        }
        if self.eat(&TokenKind::Transaction) {
            self.expect(&TokenKind::Isolation)?;
            self.expect(&TokenKind::Level)?;
            return Ok(Statement::ShowParam("transaction_isolation".into()));
        }
        let name = self.expect_ident()?;
        if name.eq_ignore_ascii_case("TIME") && self.eat_word("ZONE") {
            return Ok(Statement::ShowParam("TimeZone".into()));
        }
        Ok(Statement::ShowParam(name))
    }

    fn parse_isolation_level(&mut self) -> Result<IsolationLevel> {
        match self.peek_kind() {
            TokenKind::Serializable => {
                self.advance();
                Ok(IsolationLevel::Serializable)
            }
            TokenKind::Snapshot => {
                self.advance();
                let _ = self.eat(&TokenKind::Isolation);
                Ok(IsolationLevel::SnapshotIsolation)
            }
            TokenKind::Repeatable => {
                self.advance();
                self.expect(&TokenKind::Read)?;
                Ok(IsolationLevel::SnapshotIsolation)
            }
            TokenKind::Read => {
                self.advance();
                if !self.eat_word("UNCOMMITTED") {
                    self.expect(&TokenKind::Committed)?;
                }
                Ok(IsolationLevel::SnapshotIsolation)
            }
            other => Err(SqlError::Parse(format!(
                "unsupported isolation level: {other:?}"
            ))),
        }
    }

    fn parse_rollback(&mut self) -> Result<Statement> {
        self.advance();
        let _ = self.eat(&TokenKind::Transaction) || self.eat(&TokenKind::Work);
        if self.eat(&TokenKind::To) {
            let _ = self.eat(&TokenKind::Savepoint);
            return Ok(Statement::RollbackTo(self.expect_ident()?));
        }
        Ok(Statement::Rollback)
    }

    fn parse_create(&mut self) -> Result<Statement> {
        self.advance();
        if self.eat(&TokenKind::Table) {
            return Ok(Statement::CreateTable(self.parse_create_table()?));
        }
        if let Some(statement) = self.parse_create_sequence()? {
            return Ok(statement);
        }
        let unique = self.eat(&TokenKind::Unique);
        if self.eat(&TokenKind::Index) {
            return Ok(Statement::CreateIndex(self.parse_create_index(unique)?));
        }
        let span = self.peek_span();
        Err(SqlError::Parse(format!(
            "expected TABLE, INDEX or SEQUENCE after CREATE at line {}, col {}",
            span.line, span.col
        )))
    }

    fn parse_create_table(&mut self) -> Result<CreateTableStmt> {
        let mut if_not_exists = false;
        if self.eat(&TokenKind::If) {
            self.expect(&TokenKind::Not)?;
            self.expect(&TokenKind::Exists)?;
            if_not_exists = true;
        }
        let name = self.parse_target_name()?;
        self.expect(&TokenKind::LParen)?;

        let mut columns = Vec::new();
        let mut primary_key = Vec::new();
        let mut unique_constraints = Vec::new();
        let mut foreign_keys = Vec::new();

        loop {
            let constraint = self.parse_constraint_name()?;
            if self.eat(&TokenKind::Primary) {
                self.expect_word("KEY")?;
                let cols = self.parse_ident_list_parens()?;
                if !primary_key.is_empty() {
                    return Err(SqlError::Parse("multiple PRIMARY KEY constraints".into()));
                }
                primary_key = cols;
            } else if self.eat(&TokenKind::Unique) {
                unique_constraints.push((constraint, self.parse_ident_list_parens()?));
            } else if self.at_foreign_key() {
                foreign_keys.push(self.parse_foreign_key(constraint)?);
            } else if constraint.is_some() || self.at_check() {
                return Err(unsupported_constraint());
            } else {
                let mut col = self.parse_column_spec()?;
                foreign_keys.append(&mut col.references);
                if col.primary_key {
                    if !primary_key.is_empty() {
                        return Err(SqlError::Parse("multiple PRIMARY KEY constraints".into()));
                    }
                    primary_key.push(col.name.clone());
                }
                columns.push(col);
            }
            if !self.eat(&TokenKind::Comma) {
                break;
            }
        }
        self.expect(&TokenKind::RParen)?;

        Ok(CreateTableStmt {
            if_not_exists,
            name,
            columns,
            primary_key,
            unique_constraints,
            foreign_keys,
        })
    }

    /// Parses `CONSTRAINT name` in front of a constraint.
    fn parse_constraint_name(&mut self) -> Result<Option<String>> {
        if !self.at_word("CONSTRAINT") || !matches!(self.peek_next_kind(), TokenKind::Ident(_)) {
            return Ok(None);
        }
        self.advance();
        self.expect_ident().map(Some)
    }

    fn at_foreign_key(&self) -> bool {
        self.at_word("FOREIGN")
            && matches!(self.peek_next_kind(), TokenKind::Ident(s) if s.eq_ignore_ascii_case("KEY"))
    }

    fn at_check(&self) -> bool {
        self.at_word("CHECK") && self.peek_next_kind() == &TokenKind::LParen
    }

    fn parse_foreign_key(&mut self, name: Option<String>) -> Result<ForeignKeySpec> {
        self.expect_word("FOREIGN")?;
        self.expect_word("KEY")?;
        let columns = self.parse_ident_list_parens()?;
        self.expect_word("REFERENCES")?;
        self.parse_references(name, columns)
    }

    /// Parses what follows `REFERENCES`.
    fn parse_references(
        &mut self,
        name: Option<String>,
        columns: Vec<String>,
    ) -> Result<ForeignKeySpec> {
        let mut spec = ForeignKeySpec {
            name,
            columns,
            parent: self.parse_target_name()?,
            parent_columns: Vec::new(),
            on_delete: RefAction::NoAction,
            on_update: RefAction::NoAction,
            deferrable: false,
            deferred: false,
        };
        if matches!(self.peek_kind(), TokenKind::LParen) {
            spec.parent_columns = self.parse_ident_list_parens()?;
        }
        if self.eat_word("MATCH") && !self.eat_word("SIMPLE") {
            return Err(SqlError::Unsupported(
                "foreign keys are only supported with MATCH SIMPLE".into(),
            ));
        }
        while self.eat(&TokenKind::On) {
            if self.eat(&TokenKind::Delete) {
                spec.on_delete = self.parse_ref_action()?;
            } else {
                self.expect(&TokenKind::Update)?;
                spec.on_update = self.parse_ref_action()?;
            }
        }
        let mut immediate = false;
        loop {
            if self.at_word("DEFERRABLE") {
                self.advance();
                spec.deferrable = true;
            } else if self.eat_word("INITIALLY") {
                spec.deferred = self.eat_word("DEFERRED");
                if !spec.deferred {
                    self.expect_word("IMMEDIATE")?;
                }
            } else if matches!(self.peek_kind(), TokenKind::Not)
                && matches!(self.peek_next_kind(), TokenKind::Ident(w) if w.eq_ignore_ascii_case("DEFERRABLE"))
            {
                self.advance();
                self.advance();
                immediate = true;
            } else {
                break;
            }
        }
        if immediate && (spec.deferrable || spec.deferred) {
            return Err(SqlError::Parse(
                "constraint declared INITIALLY DEFERRED must be DEFERRABLE".into(),
            ));
        }
        spec.deferrable |= spec.deferred;
        Ok(spec)
    }

    fn parse_ref_action(&mut self) -> Result<RefAction> {
        if self.eat(&TokenKind::Set) {
            if self.eat(&TokenKind::Default) {
                return Ok(RefAction::SetDefault);
            }
            self.expect(&TokenKind::Null)?;
            return Ok(RefAction::SetNull);
        }
        if self.eat_word("CASCADE") {
            return Ok(RefAction::Cascade);
        }
        if self.eat_word("RESTRICT") {
            return Ok(RefAction::Restrict);
        }
        self.expect_word("NO")?;
        self.expect_word("ACTION")?;
        Ok(RefAction::NoAction)
    }

    fn parse_if_exists(&mut self) -> Result<bool> {
        if !self.eat(&TokenKind::If) {
            return Ok(false);
        }
        self.expect(&TokenKind::Exists)?;
        Ok(true)
    }

    fn parse_alter_table(&mut self) -> Result<AlterTableStmt> {
        self.expect(&TokenKind::Table)?;
        let if_exists = self.parse_if_exists()?;
        let name = self.parse_target_name()?;
        let mut actions = vec![self.parse_alter_action()?];
        while self.eat(&TokenKind::Comma) {
            actions.push(self.parse_alter_action()?);
        }
        let renames = (actions.iter()).any(|a| {
            matches!(
                a,
                AlterAction::RenameTable(_) | AlterAction::RenameColumn { .. }
            )
        });
        if renames && actions.len() > 1 {
            return Err(SqlError::Parse(
                "RENAME cannot be combined with other actions".into(),
            ));
        }
        Ok(AlterTableStmt {
            if_exists,
            name,
            actions,
        })
    }

    /// Skips the word `COLUMN`, unless it is the name of a column itself.
    fn eat_column_word(&mut self) {
        if self.at_word("COLUMN")
            && matches!(self.peek_next_kind(), TokenKind::Ident(_) | TokenKind::If)
        {
            self.advance();
        }
    }

    fn parse_alter_action(&mut self) -> Result<AlterAction> {
        if self.eat_word("ADD") {
            let constraint = self.parse_constraint_name()?;
            if self.at_foreign_key() {
                return Ok(AlterAction::AddForeignKey(
                    self.parse_foreign_key(constraint)?,
                ));
            }
            if self.eat(&TokenKind::Unique) {
                return Ok(AlterAction::AddUnique {
                    name: constraint,
                    columns: self.parse_ident_list_parens()?,
                });
            }
            if constraint.is_some() || self.at_check() {
                return Err(unsupported_constraint());
            }
            self.eat_column_word();
            let mut if_not_exists = false;
            if self.eat(&TokenKind::If) {
                self.expect(&TokenKind::Not)?;
                self.expect(&TokenKind::Exists)?;
                if_not_exists = true;
            }
            let column = Box::new(self.parse_column_spec()?);
            return Ok(AlterAction::AddColumn {
                if_not_exists,
                column,
            });
        }
        if self.eat(&TokenKind::Drop) {
            if self.at_word("CONSTRAINT")
                && matches!(self.peek_next_kind(), TokenKind::Ident(_) | TokenKind::If)
            {
                self.advance();
                let if_exists = self.parse_if_exists()?;
                let name = self.expect_ident()?;
                let _ = self.eat_word("RESTRICT") || self.eat_word("CASCADE");
                return Ok(AlterAction::DropConstraint { if_exists, name });
            }
            self.eat_column_word();
            let if_exists = self.parse_if_exists()?;
            let name = self.expect_ident()?;
            // Indexes and foreign keys of the table go with the column either way.
            let cascade = self.eat_word("CASCADE");
            let _ = !cascade && self.eat_word("RESTRICT");
            return Ok(AlterAction::DropColumn {
                if_exists,
                name,
                cascade,
            });
        }
        if self.eat_word("RENAME") {
            if self.eat(&TokenKind::To) {
                return Ok(AlterAction::RenameTable(self.expect_ident()?));
            }
            self.eat_column_word();
            let from = self.expect_ident()?;
            self.expect(&TokenKind::To)?;
            let to = self.expect_ident()?;
            return Ok(AlterAction::RenameColumn { from, to });
        }
        if self.eat_word("ALTER") {
            self.eat_column_word();
            let column = self.expect_ident()?;
            let set = self.eat(&TokenKind::Set);
            if !set && !self.eat(&TokenKind::Drop) {
                return Err(SqlError::Unsupported(
                    "ALTER COLUMN supports only SET and DROP of DEFAULT and NOT NULL".into(),
                ));
            }
            if self.eat(&TokenKind::Default) {
                let default = if set {
                    Some(self.parse_expr_bp(0)?)
                } else {
                    None
                };
                return Ok(AlterAction::SetDefault { column, default });
            }
            self.expect(&TokenKind::Not)?;
            self.expect(&TokenKind::Null)?;
            return Ok(AlterAction::SetNullable {
                column,
                nullable: !set,
            });
        }
        Err(SqlError::Parse(
            "expected ADD, DROP, RENAME or ALTER in ALTER TABLE".into(),
        ))
    }

    fn parse_column_spec(&mut self) -> Result<ColumnSpec> {
        let name = self.expect_ident()?;
        let is_serial = [
            "SERIAL",
            "BIGSERIAL",
            "SMALLSERIAL",
            "SERIAL2",
            "SERIAL4",
            "SERIAL8",
        ]
        .iter()
        .any(|word| self.eat_word(word));
        let mut sequence = is_serial.then(|| (SequenceKind::Serial, SequenceSpec::default()));
        let data_type = match is_serial {
            true => DataType::Int64,
            false => self.parse_data_type()?,
        };
        let mut references = Vec::new();
        let mut nullable = !is_serial;
        let mut primary_key = false;
        let mut unique = false;
        let mut default = None;

        loop {
            let constraint = self.parse_constraint_name()?;
            if self.eat_word("REFERENCES") {
                references.push(self.parse_references(constraint, vec![name.clone()])?);
                continue;
            }
            if self.eat_word("GENERATED") {
                if sequence.is_some() {
                    return Err(SqlError::Parse(format!(
                        "multiple default values specified for column \"{name}\""
                    )));
                }
                sequence = Some(self.parse_identity(&name, data_type)?);
                nullable = false;
                continue;
            }
            match self.peek_kind() {
                TokenKind::Not => {
                    self.advance();
                    self.expect(&TokenKind::Null)?;
                    nullable = false;
                }
                TokenKind::Null => {
                    self.advance();
                    nullable = true;
                }
                TokenKind::Primary => {
                    self.advance();
                    self.expect_word("KEY")?;
                    primary_key = true;
                    nullable = false;
                }
                TokenKind::Unique => {
                    self.advance();
                    unique = true;
                }
                TokenKind::Default => {
                    self.advance();
                    default = Some(self.parse_expr_bp(0)?);
                }
                _ if constraint.is_some() || self.at_check() => {
                    return Err(unsupported_constraint());
                }
                _ => break,
            }
        }
        if sequence.is_some() && default.is_some() {
            return Err(SqlError::Parse(format!(
                "multiple default values specified for column \"{name}\""
            )));
        }

        Ok(ColumnSpec {
            name,
            data_type,
            nullable,
            primary_key,
            unique,
            default,
            sequence,
            references,
        })
    }

    /// Parses the rest of `GENERATED { ALWAYS | BY DEFAULT } AS IDENTITY [(options)]`.
    fn parse_identity(
        &mut self,
        column: &str,
        data_type: DataType,
    ) -> Result<(SequenceKind, SequenceSpec)> {
        let kind = if self.eat_word("ALWAYS") {
            SequenceKind::Always
        } else {
            self.expect(&TokenKind::By)?;
            self.expect(&TokenKind::Default)?;
            SequenceKind::ByDefault
        };
        self.expect(&TokenKind::As)?;
        if !self.eat_word("IDENTITY") {
            return Err(SqlError::Unsupported(
                "generated columns are only supported as IDENTITY".into(),
            ));
        }
        let options = self.parse_identity_options()?;
        if data_type != DataType::Int64 {
            return Err(SqlError::InvalidParameter(format!(
                "identity column \"{column}\" must be an integer"
            )));
        }
        Ok((kind, options))
    }

    /// Parses a type, which is an array if brackets follow.
    fn parse_data_type(&mut self) -> Result<DataType> {
        let element = self.parse_element_type()?;
        let mut is_array = false;
        // The lengths and the number of dimensions have no effect, as in PostgreSQL.
        while self.eat(&TokenKind::LBracket) {
            if matches!(self.peek_kind(), TokenKind::IntLit(_)) {
                self.advance();
            }
            self.expect(&TokenKind::RBracket)?;
            is_array = true;
        }
        if !is_array {
            return Ok(element);
        }
        element
            .array_of()
            .ok_or_else(|| SqlError::Unsupported(format!("arrays of {element} are not supported")))
    }

    fn parse_element_type(&mut self) -> Result<DataType> {
        let tok = self.advance();
        match tok.kind {
            TokenKind::Int | TokenKind::BigInt => Ok(DataType::Int64),
            TokenKind::Float => {
                // Consume optional (p, s)
                if self.eat(&TokenKind::LParen) {
                    while !self.eat(&TokenKind::RParen) && !self.at_eof() {
                        self.advance();
                    }
                }
                Ok(DataType::Float64)
            }
            TokenKind::Double => {
                let _ = self.eat(&TokenKind::Precision);
                Ok(DataType::Float64)
            }
            TokenKind::Text => {
                // Consume optional (len)
                if self.eat(&TokenKind::LParen) {
                    while !self.eat(&TokenKind::RParen) && !self.at_eof() {
                        self.advance();
                    }
                }
                Ok(DataType::Text)
            }
            TokenKind::Boolean => Ok(DataType::Boolean),
            TokenKind::Ident(word)
                if word.eq_ignore_ascii_case("pg_catalog") && self.eat(&TokenKind::Dot) =>
            {
                self.parse_element_type()
            }
            TokenKind::Ident(word) => match catalog_type(&word) {
                Some(data_type) => Ok(data_type),
                None => self.parse_datetime_type(&word),
            },
            other => Err(SqlError::Parse(format!(
                "expected data type, got {other:?} at line {}, col {}",
                tok.span.line, tok.span.col
            ))),
        }
    }

    /// Parses the rest of a date or time type, whose first word was `word`. These words are no
    /// keywords, so that they still work as names.
    fn parse_datetime_type(&mut self, word: &str) -> Result<DataType> {
        let data_type = match word.to_ascii_uppercase().as_str() {
            "DATE" => return Ok(DataType::Date),
            "INTERVAL" => return Ok(DataType::Interval),
            "TIMESTAMPTZ" => DataType::TimestampTz,
            "TIMESTAMP" => DataType::Timestamp,
            "TIME" => DataType::Time,
            "TIMETZ" => return Err(time_with_zone()),
            _ => {
                return Err(SqlError::Parse(format!(
                    "expected data type, got \"{word}\""
                )));
            }
        };
        // The precision is accepted like the length of a text, without an effect.
        if self.eat(&TokenKind::LParen) {
            match self.advance().kind {
                TokenKind::IntLit(0..=6) => self.expect(&TokenKind::RParen)?,
                _ => {
                    return Err(SqlError::Parse(
                        "the precision of a time must be from 0 to 6".into(),
                    ));
                }
            }
        }
        if data_type == DataType::TimestampTz || !self.at_zone_clause(0) {
            return Ok(data_type);
        }
        let has_zone = self.at_word("WITH");
        for _ in 0..3 {
            self.advance();
        }
        match (has_zone, data_type) {
            (true, DataType::Time) => Err(time_with_zone()),
            (true, _) => Ok(DataType::TimestampTz),
            (false, _) => Ok(data_type),
        }
    }

    /// Whether `WITH TIME ZONE` or `WITHOUT TIME ZONE` follows after `skip` tokens.
    fn at_zone_clause(&self, skip: usize) -> bool {
        let is_word = |offset: usize, word: &str| {
            let token = self.tokens.get(self.pos + skip + offset).map(|t| &t.kind);
            matches!(token, Some(TokenKind::Ident(s)) if s.eq_ignore_ascii_case(word))
        };
        (is_word(0, "WITH") || is_word(0, "WITHOUT")) && is_word(1, "TIME") && is_word(2, "ZONE")
    }

    /// Whether a literal such as `DATE '2024-01-31'` goes on after its first word.
    fn at_datetime_literal(&self, word: &str) -> bool {
        const TYPES: [&str; 5] = ["DATE", "TIME", "TIMESTAMP", "TIMESTAMPTZ", "INTERVAL"];
        if !TYPES.iter().any(|ty| word.eq_ignore_ascii_case(ty)) {
            return false;
        }
        let kind = |offset: usize| self.tokens.get(self.pos + offset).map(|t| &t.kind);
        let has_precision = matches!(
            (kind(0), kind(1), kind(2)),
            (
                Some(TokenKind::LParen),
                Some(TokenKind::IntLit(_)),
                Some(TokenKind::RParen)
            )
        );
        let precision = if has_precision { 3 } else { 0 };
        let zone = if self.at_zone_clause(precision) { 3 } else { 0 };
        matches!(kind(precision + zone), Some(TokenKind::StringLit(_)))
    }

    fn parse_datetime_literal(&mut self, word: &str) -> Result<Expr> {
        const UNITS: [&str; 6] = ["YEAR", "MONTH", "DAY", "HOUR", "MINUTE", "SECOND"];
        let data_type = self.parse_datetime_type(word)?;
        let TokenKind::StringLit(mut text) = self.advance().kind else {
            return Err(SqlError::Parse(format!("expected a string after {word}")));
        };
        // `INTERVAL '3' DAY`
        if data_type == DataType::Interval && text.trim().parse::<f64>().is_ok() {
            for unit in UNITS {
                if self.eat_word(unit) {
                    text = format!("{text} {unit}");
                    break;
                }
            }
        }
        Ok(Expr::Cast {
            expr: Box::new(Expr::Literal(Value::Text(text))),
            data_type,
        })
    }

    /// Parses `field FROM expr)`.
    fn parse_extract(&mut self) -> Result<Expr> {
        let field = match self.advance().kind {
            TokenKind::Ident(field) | TokenKind::StringLit(field) => field,
            other => {
                return Err(SqlError::Parse(format!(
                    "expected a field in EXTRACT, got {other:?}"
                )));
            }
        };
        self.expect(&TokenKind::From)?;
        let value = self.parse_expr_bp(0)?;
        self.expect(&TokenKind::RParen)?;
        Ok(Expr::Function {
            name: "extract".into(),
            args: vec![Expr::Literal(Value::Text(field)), value],
            distinct: false,
            wildcard: false,
            order_by: Vec::new(),
        })
    }

    fn parse_create_index(&mut self, unique: bool) -> Result<CreateIndexStmt> {
        let mut if_not_exists = false;
        if self.eat(&TokenKind::If) {
            self.expect(&TokenKind::Not)?;
            self.expect(&TokenKind::Exists)?;
            if_not_exists = true;
        }
        let name = self.expect_ident()?;
        self.expect(&TokenKind::On)?;
        let table = self.parse_target_name()?;
        let columns = self.parse_ident_list_parens()?;
        if columns.is_empty() {
            return Err(SqlError::Parse(
                "index must specify at least one column".into(),
            ));
        }
        Ok(CreateIndexStmt {
            if_not_exists,
            unique,
            name,
            table,
            columns,
        })
    }

    fn parse_drop(&mut self) -> Result<Statement> {
        self.advance();
        if self.eat(&TokenKind::Table) {
            let mut if_exists = false;
            if self.eat(&TokenKind::If) {
                self.expect(&TokenKind::Exists)?;
                if_exists = true;
            }
            let mut names = vec![self.parse_target_name()?];
            while self.eat(&TokenKind::Comma) {
                names.push(self.parse_target_name()?);
            }
            let cascade = self.eat_word("CASCADE");
            let _ = !cascade && self.eat_word("RESTRICT");
            return Ok(Statement::DropTable {
                if_exists,
                names,
                cascade,
            });
        }
        if self.eat(&TokenKind::Index) {
            let mut if_exists = false;
            if self.eat(&TokenKind::If) {
                self.expect(&TokenKind::Exists)?;
                if_exists = true;
            }
            let name = self.parse_target_name()?;
            return Ok(Statement::DropIndex { if_exists, name });
        }
        if self.eat_word("SEQUENCE") {
            return self.parse_drop_sequence();
        }
        Err(SqlError::Parse(
            "expected TABLE, INDEX or SEQUENCE after DROP".into(),
        ))
    }

    fn parse_ident_list_parens(&mut self) -> Result<Vec<String>> {
        self.expect(&TokenKind::LParen)?;
        let mut list = Vec::new();
        loop {
            list.push(self.expect_ident()?);
            if !self.eat(&TokenKind::Comma) {
                break;
            }
        }
        self.expect(&TokenKind::RParen)?;
        Ok(list)
    }

    fn parse_insert(&mut self, with: With) -> Result<InsertStmt> {
        self.advance();
        self.expect(&TokenKind::Into)?;
        let table = self.parse_target_name()?;
        let alias = if self.eat(&TokenKind::As) {
            Some(self.expect_ident()?)
        } else {
            None
        };
        let columns = if matches!(self.peek_kind(), TokenKind::LParen)
            && !matches!(
                self.peek_next_kind(),
                TokenKind::Select | TokenKind::Values | TokenKind::LParen
            )
            && !self.at_parenthesized_with()
        {
            Some(self.parse_ident_list_parens()?)
        } else {
            None
        };
        let mut overriding = None;
        if self.eat_word("OVERRIDING") {
            overriding = Some(if self.eat_word("USER") {
                Overriding::User
            } else {
                self.expect_word("SYSTEM")?;
                Overriding::System
            });
            self.expect_word("VALUE")?;
        }
        let mut values = Vec::new();
        let mut query = None;
        if matches!(self.peek_kind(), TokenKind::Default) && columns.is_none() {
            self.advance();
            self.expect(&TokenKind::Values)?;
            // As without a column list, all columns that are left out have their default.
            values.push(Vec::new());
        } else if self.eat(&TokenKind::Values) {
            loop {
                self.expect(&TokenKind::LParen)?;
                let mut row = Vec::new();
                loop {
                    row.push(self.parse_value()?);
                    if !self.eat(&TokenKind::Comma) {
                        break;
                    }
                }
                self.expect(&TokenKind::RParen)?;
                values.push(row);
                if !self.eat(&TokenKind::Comma) {
                    break;
                }
            }
        } else if self.at_query() || matches!(self.peek_kind(), TokenKind::LParen) {
            query = Some(Box::new(self.parse_query()?));
        } else {
            return Err(SqlError::Parse(
                "expected VALUES or a query in INSERT".into(),
            ));
        }
        let on_conflict = if self.eat(&TokenKind::On) {
            Some(self.parse_on_conflict(alias.as_ref().unwrap_or(&table))?)
        } else {
            None
        };
        Ok(InsertStmt {
            with,
            table,
            alias,
            columns,
            overriding,
            values,
            query,
            on_conflict,
            returning: self.parse_returning()?,
        })
    }

    fn parse_on_conflict(&mut self, table: &str) -> Result<OnConflict> {
        self.expect_word("CONFLICT")?;
        let target = if matches!(self.peek_kind(), TokenKind::LParen) {
            ConflictTarget::Columns(self.parse_ident_list_parens()?)
        } else if self.eat(&TokenKind::On) {
            self.expect_word("CONSTRAINT")?;
            ConflictTarget::Constraint(self.expect_ident()?)
        } else {
            ConflictTarget::Any
        };
        self.expect_word("DO")?;
        if self.eat_word("NOTHING") {
            return Ok(OnConflict {
                target,
                update: None,
            });
        }
        self.expect(&TokenKind::Update)?;
        if target == ConflictTarget::Any {
            return Err(SqlError::Parse(
                "ON CONFLICT DO UPDATE requires a conflict target, such as (column)".into(),
            ));
        }
        self.expect(&TokenKind::Set)?;
        Ok(OnConflict {
            target,
            update: Some(ConflictUpdate {
                assignments: self.parse_assignments(table)?,
                selection: self.parse_where()?,
            }),
        })
    }

    fn parse_returning(&mut self) -> Result<Vec<SelectItem>> {
        if self.eat_word("RETURNING") {
            self.parse_select_items()
        } else {
            Ok(Vec::new())
        }
    }

    /// Parses an expression, or `DEFAULT` in its place.
    fn parse_value(&mut self) -> Result<Expr> {
        if self.eat(&TokenKind::Default) {
            return Ok(Expr::Default);
        }
        self.parse_expr_bp(0)
    }

    /// Parses `column = expr, ...` for the table that goes by the name `table`.
    fn parse_assignments(&mut self, table: &str) -> Result<Vec<(String, Expr)>> {
        let mut assignments: Vec<(String, Expr)> = Vec::new();
        // The columns of which only elements are assigned.
        let mut partly: Vec<String> = Vec::new();
        loop {
            let col = self.expect_ident()?;
            let subscripts = self.parse_subscripts()?;
            self.expect(&TokenKind::Eq)?;
            if subscripts.is_empty() {
                let value = self.parse_value()?;
                assignments.push((col, value));
            } else {
                // `a[1] = x` is `a = assign(a, x, 1)`, and a second one applies to its result.
                let (function, numbers) = match slice_bounds(&subscripts) {
                    Some(bounds) => (array::ASSIGN_SLICE, bounds),
                    None => (
                        array::ASSIGN,
                        subscripts.into_iter().map(|(index, _)| index).collect(),
                    ),
                };
                let value = self.parse_expr_bp(0)?;
                let column = col.to_ascii_lowercase();
                let earlier = match partly.contains(&column) {
                    true => assignments
                        .iter_mut()
                        .find(|(name, _)| name.eq_ignore_ascii_case(&col)),
                    false => None,
                };
                let assign = |array| {
                    let args = [array, value].into_iter().chain(numbers).collect();
                    operator(function, args)
                };
                if let Some((_, array)) = earlier {
                    let old = std::mem::replace(array, Expr::Default);
                    *array = assign(old);
                    self.height += 1;
                    check_depth(self.height)?;
                } else {
                    partly.push(column);
                    let old = Expr::Column {
                        table: Some(table.into()),
                        name: col.clone(),
                    };
                    assignments.push((col, assign(old)));
                }
            }
            if !self.eat(&TokenKind::Comma) {
                return Ok(assignments);
            }
        }
    }

    fn parse_where(&mut self) -> Result<Option<Expr>> {
        if self.eat(&TokenKind::Where) {
            Ok(Some(self.parse_expr_bp(0)?))
        } else {
            Ok(None)
        }
    }

    fn parse_update(&mut self, with: With) -> Result<UpdateStmt> {
        self.advance();
        let table = self.parse_target_name()?;
        let alias = self.parse_optional_alias();
        self.expect(&TokenKind::Set)?;
        let assignments = self.parse_assignments(alias.as_ref().unwrap_or(&table))?;
        let selection = self.parse_where()?;
        Ok(UpdateStmt {
            with,
            table,
            alias,
            assignments,
            selection,
            returning: self.parse_returning()?,
        })
    }

    fn parse_delete(&mut self, with: With) -> Result<DeleteStmt> {
        self.advance();
        self.expect(&TokenKind::From)?;
        let table = self.parse_target_name()?;
        let alias = self.parse_optional_alias();
        let selection = self.parse_where()?;
        Ok(DeleteStmt {
            with,
            table,
            alias,
            selection,
            returning: self.parse_returning()?,
        })
    }

    fn parse_select_items(&mut self) -> Result<Vec<SelectItem>> {
        let mut projection = Vec::new();
        loop {
            self.eat_schema_of_column();
            if self.eat(&TokenKind::Star) {
                projection.push(SelectItem::Wildcard);
            } else if matches!(self.peek_kind(), TokenKind::Ident(_))
                && matches!(self.peek_next_kind(), TokenKind::Dot)
                && matches!(
                    self.tokens.get(self.pos + 2).map(|t| &t.kind),
                    Some(TokenKind::Star)
                )
            {
                let tbl = self.expect_ident()?;
                self.advance(); // .
                self.advance(); // *
                projection.push(SelectItem::QualifiedWildcard(tbl));
            } else {
                let expr = self.parse_expr_bp(0)?;
                let alias = self.parse_optional_alias();
                projection.push(SelectItem::Expr { expr, alias });
            }
            if !self.eat(&TokenKind::Comma) {
                break;
            }
        }
        Ok(projection)
    }

    /// `WITH` is no keyword, so that it still works as a name.
    fn at_with(&self) -> bool {
        self.at_word("WITH") && matches!(self.peek_next_kind(), TokenKind::Ident(_))
    }

    /// Whether a query with a `WITH` clause follows after an opening parenthesis.
    fn at_parenthesized_with(&self) -> bool {
        let is_with = matches!(self.peek_next_kind(), TokenKind::Ident(word) if word.eq_ignore_ascii_case("WITH"));
        let after = self.tokens.get(self.pos + 2).map(|t| &t.kind);
        is_with && matches!(after, Some(TokenKind::Ident(_)))
    }

    fn at_query(&self) -> bool {
        self.at_query_after(0)
    }

    /// Whether a query follows after `skip` tokens.
    fn at_query_after(&self, skip: usize) -> bool {
        let kind = |offset: usize| self.tokens.get(self.pos + skip + offset).map(|t| &t.kind);
        match kind(0) {
            Some(TokenKind::Select | TokenKind::Values) => true,
            Some(TokenKind::Ident(word)) if word.eq_ignore_ascii_case("WITH") => {
                matches!(kind(1), Some(TokenKind::Ident(_)))
            }
            _ => false,
        }
    }

    fn parse_with(&mut self) -> Result<With> {
        self.expect_word("WITH")?;
        let mut with = With::default();
        // `recursive` may also be the name of the first query.
        if self.at_word("RECURSIVE") && matches!(self.peek_next_kind(), TokenKind::Ident(_)) {
            self.advance();
            with.recursive = true;
        }
        loop {
            let name = self.expect_ident()?;
            let columns = self.parse_column_aliases()?;
            self.expect(&TokenKind::As)?;
            self.expect(&TokenKind::LParen)?;
            let query = self.parse_nested_query()?;
            self.expect(&TokenKind::RParen)?;
            with.ctes.push(Cte {
                name,
                columns,
                query,
            });
            if !self.eat(&TokenKind::Comma) {
                return Ok(with);
            }
        }
    }

    fn parse_column_aliases(&mut self) -> Result<Vec<String>> {
        if matches!(self.peek_kind(), TokenKind::LParen) {
            self.parse_ident_list_parens()
        } else {
            Ok(Vec::new())
        }
    }

    /// Parses a query inside another statement, without the parentheses around it.
    fn parse_nested_query(&mut self) -> Result<SelectStmt> {
        self.depth += QUERY_DEPTH;
        check_depth(self.depth)?;
        let siblings_height = std::mem::take(&mut self.height);
        let query = self.parse_query()?;
        self.height += QUERY_DEPTH + query_size(&query);
        check_depth(self.height)?;
        self.height = self.height.max(siblings_height);
        self.depth -= QUERY_DEPTH;
        Ok(query)
    }

    /// Parses a query and the parenthesis after it. Separate from the parser of expressions,
    /// whose recursion must not take more stack for it.
    fn parse_subquery(&mut self) -> Result<Box<SelectStmt>> {
        let query = Box::new(self.parse_nested_query()?);
        self.expect(&TokenKind::RParen)?;
        Ok(query)
    }

    fn parse_query(&mut self) -> Result<SelectStmt> {
        let with = if self.at_with() {
            self.parse_with()?
        } else {
            With::default()
        };
        self.parse_query_after(with)
    }

    /// Parses `SELECT ... [UNION ...] [ORDER BY ...] [LIMIT ...] [OFFSET ...]`.
    fn parse_query_after(&mut self, with: With) -> Result<SelectStmt> {
        let mut query = self.parse_union_operand()?;
        let mut unions = Vec::new();
        while self.eat_word("UNION") {
            let all = self.eat_word("ALL");
            if !all {
                let _ = self.eat(&TokenKind::Distinct);
            }
            unions.push(UnionArm {
                all,
                query: self.parse_union_operand()?,
            });
        }
        let is_plain = query.unions.is_empty()
            && query.with.ctes.is_empty()
            && query.order_by.is_empty()
            && query.limit.is_none()
            && query.offset.is_none();
        if !is_plain {
            // Parenthesized with clauses of its own, which must not mix with those outside.
            query = SelectStmt {
                projection: vec![SelectItem::Wildcard],
                from: Some(TableFactor {
                    schema: None,
                    name: String::new(),
                    alias: None,
                    columns: Vec::new(),
                    subquery: Some(Box::new(query)),
                }),
                ..empty_select()
            };
        }
        query.with = with;
        query.unions = unions;
        self.parse_order_and_limit(&mut query)?;
        Ok(query)
    }

    fn parse_union_operand(&mut self) -> Result<SelectStmt> {
        if self.eat(&TokenKind::LParen) {
            let query = self.parse_nested_query()?;
            self.expect(&TokenKind::RParen)?;
            return Ok(query);
        }
        if self.eat(&TokenKind::Values) {
            return self.parse_values();
        }
        self.parse_select()
    }

    /// Parses the rows after `VALUES`, each of which becomes a `SELECT` without a table.
    fn parse_values(&mut self) -> Result<SelectStmt> {
        let mut rows = Vec::new();
        loop {
            self.expect(&TokenKind::LParen)?;
            let mut projection = Vec::new();
            loop {
                let name = format!("column{}", projection.len() + 1);
                projection.push(SelectItem::Expr {
                    expr: self.parse_expr_bp(0)?,
                    alias: Some(name),
                });
                if !self.eat(&TokenKind::Comma) {
                    break;
                }
            }
            self.expect(&TokenKind::RParen)?;
            rows.push(SelectStmt {
                projection,
                ..empty_select()
            });
            if !self.eat(&TokenKind::Comma) {
                break;
            }
        }
        let mut rows = rows.into_iter();
        let mut first = rows.next().unwrap_or_else(empty_select);
        for query in rows {
            if query.projection.len() != first.projection.len() {
                return Err(SqlError::Parse(
                    "VALUES lists must all be the same length".into(),
                ));
            }
            first.unions.push(UnionArm { all: true, query });
        }
        Ok(first)
    }

    fn parse_select(&mut self) -> Result<SelectStmt> {
        self.expect(&TokenKind::Select)?;
        let distinct = self.eat(&TokenKind::Distinct);

        let projection = self.parse_select_items()?;

        let (from, joins) = if self.eat(&TokenKind::From) {
            let first = self.parse_table_factor()?;
            let mut joins = Vec::new();
            loop {
                let join_type = match self.peek_kind() {
                    TokenKind::Join => {
                        self.advance();
                        JoinType::Inner
                    }
                    TokenKind::Inner => {
                        self.advance();
                        self.expect(&TokenKind::Join)?;
                        JoinType::Inner
                    }
                    TokenKind::Left => {
                        self.advance();
                        let _ = self.eat(&TokenKind::Outer);
                        self.expect(&TokenKind::Join)?;
                        JoinType::Left
                    }
                    TokenKind::Right => {
                        self.advance();
                        let _ = self.eat(&TokenKind::Outer);
                        self.expect(&TokenKind::Join)?;
                        JoinType::Right
                    }
                    TokenKind::Cross => {
                        self.advance();
                        self.expect(&TokenKind::Join)?;
                        JoinType::Cross
                    }
                    TokenKind::Comma => {
                        self.advance();
                        JoinType::Cross
                    }
                    _ if self.at_full_join() => {
                        self.advance();
                        let _ = self.eat(&TokenKind::Outer);
                        self.expect(&TokenKind::Join)?;
                        JoinType::Full
                    }
                    _ => break,
                };
                let table = self.parse_table_factor()?;
                let on = if join_type == JoinType::Cross {
                    None
                } else {
                    self.expect(&TokenKind::On)?;
                    Some(self.parse_expr_bp(0)?)
                };
                check_depth(joins.len() + 1)?;
                joins.push(JoinClause {
                    join_type,
                    table,
                    on,
                });
            }
            (Some(first), joins)
        } else {
            (None, Vec::new())
        };

        let selection = self.parse_where()?;

        let mut group_by = Vec::new();
        if self.eat(&TokenKind::Group) {
            self.expect(&TokenKind::By)?;
            loop {
                group_by.push(self.parse_expr_bp(0)?);
                if !self.eat(&TokenKind::Comma) {
                    break;
                }
            }
        }

        let having = if self.eat(&TokenKind::Having) {
            Some(self.parse_expr_bp(0)?)
        } else {
            None
        };

        Ok(SelectStmt {
            distinct,
            projection,
            from,
            joins,
            selection,
            group_by,
            having,
            ..empty_select()
        })
    }

    fn parse_order_and_limit(&mut self, query: &mut SelectStmt) -> Result<()> {
        query.order_by = self.parse_order_by()?;
        if self.eat(&TokenKind::Limit) {
            query.limit = Some(self.parse_expr_bp(0)?);
        }
        if self.eat(&TokenKind::Offset) {
            query.offset = Some(self.parse_expr_bp(0)?);
        }
        Ok(())
    }

    /// Parses `ORDER BY ...`, if it follows.
    fn parse_order_by(&mut self) -> Result<Vec<OrderByItem>> {
        let mut items = Vec::new();
        if !self.eat(&TokenKind::Order) {
            return Ok(items);
        }
        self.expect(&TokenKind::By)?;
        loop {
            let expr = self.parse_expr_bp(0)?;
            let asc = if self.eat(&TokenKind::Desc) {
                false
            } else {
                let _ = self.eat(&TokenKind::Asc);
                true
            };
            let nulls_first = if self.eat(&TokenKind::Nulls) {
                if self.eat(&TokenKind::First) {
                    Some(true)
                } else if self.eat(&TokenKind::Last) {
                    Some(false)
                } else {
                    return Err(SqlError::Parse("expected FIRST or LAST after NULLS".into()));
                }
            } else {
                None
            };
            items.push(OrderByItem {
                expr,
                asc,
                nulls_first,
            });
            if !self.eat(&TokenKind::Comma) {
                return Ok(items);
            }
        }
    }

    fn parse_table_factor(&mut self) -> Result<TableFactor> {
        let (schema, name, subquery) = if self.eat(&TokenKind::LParen) {
            let query = self.parse_nested_query()?;
            self.expect(&TokenKind::RParen)?;
            (None, String::new(), Some(Box::new(query)))
        } else if self.at_table_function() {
            return self.parse_table_function();
        } else {
            let (schema, name) = self.parse_qualified_name()?;
            (schema, name, None)
        };
        let alias = self.parse_optional_alias();
        let columns = if alias.is_some() {
            self.parse_column_aliases()?
        } else {
            Vec::new()
        };
        Ok(TableFactor {
            schema,
            name,
            alias,
            columns,
            subquery,
        })
    }

    /// Whether `name(` or `pg_catalog.name(` comes next.
    fn at_table_function(&self) -> bool {
        let is_open = |offset: usize| {
            let token = self.tokens.get(self.pos + offset);
            token.is_some_and(|t| t.kind == TokenKind::LParen)
        };
        is_open(1) || (self.at_word("pg_catalog") && is_open(3))
    }

    /// Parses `unnest(...)` in `FROM`, which stands for `(SELECT unnest(...))`.
    fn parse_table_function(&mut self) -> Result<TableFactor> {
        let call = self.parse_expr_bp(0)?;
        let Expr::Function { name, .. } = &call else {
            return Err(SqlError::Parse(
                "expected a table or function in FROM".into(),
            ));
        };
        if !["unnest", "generate_subscripts", "generate_series"]
            .iter()
            .any(|f| name.eq_ignore_ascii_case(f))
        {
            return Err(SqlError::Unsupported(format!(
                "the function {name} is not supported in FROM"
            )));
        }
        let name = name.to_ascii_lowercase();
        let alias = self.parse_optional_alias();
        let mut columns = if alias.is_some() {
            self.parse_column_aliases()?
        } else {
            Vec::new()
        };
        // An alias also names the only column.
        let alias = alias.unwrap_or(name);
        if columns.is_empty() {
            columns.push(alias.clone());
        }
        Ok(TableFactor {
            schema: None,
            name: String::new(),
            alias: Some(alias),
            columns,
            subquery: Some(Box::new(SelectStmt {
                projection: vec![SelectItem::Expr {
                    expr: call,
                    alias: None,
                }],
                ..empty_select()
            })),
        })
    }

    /// Whether `FULL [OUTER] JOIN` comes next, where `FULL` is not a quoted name.
    fn at_full_join(&self) -> bool {
        let is_quoted = self.tokens.get(self.pos).is_some_and(|t| t.is_quoted);
        let next = self.tokens.get(self.pos + 1).map(|t| &t.kind);
        self.at_word("FULL")
            && !is_quoted
            && matches!(next, Some(TokenKind::Join | TokenKind::Outer))
    }

    fn parse_optional_alias(&mut self) -> Option<String> {
        if self.eat(&TokenKind::As) {
            return self.expect_ident().ok();
        }
        if let TokenKind::Ident(s) = self.peek_kind()
            && !NOT_AN_ALIAS.iter().any(|w| s.eq_ignore_ascii_case(w))
            && !self.at_full_join()
        {
            let s = s.clone();
            self.advance();
            Some(s)
        } else {
            None
        }
    }

    // Pratt precedence-climbing expression parser.
    fn parse_expr_bp(&mut self, min_bp: u8) -> Result<Expr> {
        self.depth += 1;
        check_depth(self.depth)?;
        let siblings_height = std::mem::take(&mut self.height);
        let expr = self.parse_expr_tree(min_bp)?;
        self.height = self.height.max(siblings_height);
        self.depth -= 1;
        Ok(expr)
    }

    fn parse_expr_tree(&mut self, min_bp: u8) -> Result<Expr> {
        let mut lhs = self.parse_prefix()?;

        loop {
            // `lhs` just became a node above everything parsed so far. Operator chains such
            // as `a + b + c` nest without recursing here, so they need counting too.
            self.height += 1;
            check_depth(self.height)?;

            // Postfix cast: expr::type
            if matches!(self.peek_kind(), TokenKind::ColonCol) {
                if 14 < min_bp {
                    break;
                }
                self.advance();
                let data_type = self.parse_data_type()?;
                lhs = cast_expr(lhs, data_type);
                continue;
            }

            if matches!(self.peek_kind(), TokenKind::LBracket) {
                lhs = self.parse_subscript(lhs)?;
                continue;
            }

            // Postfix IS [NOT] NULL
            if matches!(self.peek_kind(), TokenKind::Is) {
                if 5 < min_bp {
                    break;
                }
                self.advance();
                let negated = self.eat(&TokenKind::Not);
                self.expect(&TokenKind::Null)?;
                lhs = Expr::IsNull {
                    expr: Box::new(lhs),
                    negated,
                };
                continue;
            }

            // Postfix [NOT] IN / BETWEEN / LIKE
            let is_negated_pred = matches!(self.peek_kind(), TokenKind::Not)
                && matches!(
                    self.peek_next_kind(),
                    TokenKind::In | TokenKind::Between | TokenKind::Like
                );
            if is_negated_pred
                || matches!(
                    self.peek_kind(),
                    TokenKind::In | TokenKind::Between | TokenKind::Like
                )
            {
                if 5 < min_bp {
                    break;
                }
                let negated = self.eat(&TokenKind::Not);
                lhs = self.parse_predicate(lhs, negated)?;
                continue;
            }

            if let Some(l_bp) = self.rare_operator_bp() {
                if l_bp < min_bp {
                    break;
                }
                lhs = self.parse_rare_operator(lhs)?;
                continue;
            }

            let Some((op, l_bp, r_bp)) = infix_bp(self.peek_kind()) else {
                break;
            };
            if l_bp < min_bp {
                break;
            }
            self.advance();
            if self.at_quantifier() {
                lhs = self.parse_quantified(lhs, op)?;
                continue;
            }
            let rhs = self.parse_expr_bp(r_bp)?;
            if matches!(op, BinaryOp::And | BinaryOp::Or) {
                lhs = self.parse_operands(lhs, rhs, op, r_bp)?;
                continue;
            }
            lhs = Expr::BinaryOp {
                left: Box::new(lhs),
                op,
                right: Box::new(rhs),
            };
        }

        Ok(lhs)
    }

    /// Parses `IN`, `BETWEEN` or `LIKE` and what follows it.
    ///
    /// Separate from the recursion over expressions to keep its stack use low.
    #[inline(never)]
    fn parse_predicate(&mut self, lhs: Expr, negated: bool) -> Result<Expr> {
        match self.advance().kind {
            TokenKind::In => {
                self.expect(&TokenKind::LParen)?;
                if self.at_query() {
                    return Ok(Expr::InSubquery {
                        expr: Box::new(lhs),
                        query: self.parse_subquery()?,
                        negated,
                    });
                }
                let mut list = Vec::new();
                if !matches!(self.peek_kind(), TokenKind::RParen) {
                    loop {
                        list.push(self.parse_expr_bp(0)?);
                        if !self.eat(&TokenKind::Comma) {
                            break;
                        }
                    }
                }
                self.expect(&TokenKind::RParen)?;
                Ok(Expr::InList {
                    expr: Box::new(lhs),
                    list,
                    negated,
                })
            }
            TokenKind::Between => {
                let low = self.parse_expr_bp(6)?;
                self.expect(&TokenKind::And)?;
                let high = self.parse_expr_bp(6)?;
                Ok(Expr::Between {
                    expr: Box::new(lhs),
                    low: Box::new(low),
                    high: Box::new(high),
                    negated,
                })
            }
            TokenKind::Like if self.at_quantifier() => {
                self.parse_quantified_pattern(lhs, if negated { "!~~" } else { "~~" })
            }
            TokenKind::Like => {
                let pattern = self.parse_like_pattern()?;
                Ok(Expr::Like {
                    expr: Box::new(lhs),
                    pattern: Box::new(pattern),
                    negated,
                })
            }
            other => Err(SqlError::Internal(format!("{other:?} is no predicate"))),
        }
    }

    /// Parses `pattern [ESCAPE 'x']`.
    fn parse_like_pattern(&mut self) -> Result<Expr> {
        let pattern = self.parse_expr_bp(6)?;
        if !self.eat_word("ESCAPE") {
            return Ok(pattern);
        }
        let escape = self.parse_expr_bp(6)?;
        self.height += 1;
        Ok(operator(pattern::ESCAPE, vec![pattern, escape]))
    }

    /// Returns how strongly the operator that comes next binds, if it is one of those that
    /// [`Self::parse_rare_operator`] parses.
    fn rare_operator_bp(&self) -> Option<u8> {
        let is_ilike = |kind: &TokenKind| matches!(kind, TokenKind::Ident(word) if word.eq_ignore_ascii_case("ILIKE"));
        match self.peek_kind() {
            TokenKind::Not if is_ilike(self.peek_next_kind()) => Some(5),
            TokenKind::Operator(_) => Some(OTHER_BP),
            kind if is_ilike(kind) => Some(5),
            TokenKind::Ident(word)
                if word.eq_ignore_ascii_case("OPERATOR")
                    && self.peek_next_kind() == &TokenKind::LParen =>
            {
                Some(OTHER_BP)
            }
            TokenKind::Ident(word)
                if word.eq_ignore_ascii_case("COLLATE")
                    && matches!(
                        self.peek_next_kind(),
                        TokenKind::Ident(_) | TokenKind::Default
                    ) =>
            {
                Some(13)
            }
            _ => None,
        }
    }

    /// Parses an operator that stands for a function here, and what follows it.
    ///
    /// Separate from the recursion over expressions to keep its stack use low.
    #[inline(never)]
    fn parse_rare_operator(&mut self, lhs: Expr) -> Result<Expr> {
        if let TokenKind::Operator(op) = *self.peek_kind() {
            self.advance();
            return self.parse_operator(lhs, op);
        }
        if self.eat_word("COLLATE") {
            return self.parse_collation(lhs);
        }
        if self.eat_word("OPERATOR") {
            return self.parse_named_operator(lhs);
        }
        let negated = self.eat(&TokenKind::Not);
        self.expect_word("ILIKE")?;
        if self.at_quantifier() {
            return self.parse_quantified_pattern(lhs, if negated { "!~~*" } else { "~~*" });
        }
        let pattern = self.parse_like_pattern()?;
        Ok(self.negated_if(negated, operator(pattern::ILIKE, vec![lhs, pattern])))
    }

    /// Parses the right side of the operator `op`.
    fn parse_operator(&mut self, lhs: Expr, op: &'static str) -> Result<Expr> {
        if self.at_quantifier() {
            return self.parse_quantified_pattern(lhs, op);
        }
        let rhs = self.parse_expr_bp(OTHER_BP + 1)?;
        let negated = op.starts_with('!');
        Ok(match op.trim_start_matches('!') {
            "<@" => operator(array::CONTAINS, vec![rhs, lhs]),
            "~~" => Expr::Like {
                expr: Box::new(lhs),
                pattern: Box::new(rhs),
                negated,
            },
            op => self.negated_if(negated, operator(op, vec![lhs, rhs])),
        })
    }

    /// Parses the rest of `OPERATOR(pg_catalog.~) rhs`. It binds like `~` for any operator.
    fn parse_named_operator(&mut self, lhs: Expr) -> Result<Expr> {
        self.expect(&TokenKind::LParen)?;
        if matches!(self.peek_kind(), TokenKind::Ident(_)) {
            self.expect_word("pg_catalog")?;
            self.expect(&TokenKind::Dot)?;
        }
        let op = self.advance().kind;
        self.expect(&TokenKind::RParen)?;
        if let TokenKind::Operator(op) = op {
            return self.parse_operator(lhs, op);
        }
        let Some((op, ..)) = infix_bp(&op).filter(|(_, bp, _)| *bp >= 5) else {
            return Err(SqlError::Parse("expected an operator in OPERATOR()".into()));
        };
        if self.at_quantifier() {
            return self.parse_quantified(lhs, op);
        }
        let rhs = self.parse_expr_bp(OTHER_BP + 1)?;
        Ok(Expr::BinaryOp {
            left: Box::new(lhs),
            op,
            right: Box::new(rhs),
        })
    }

    /// Parses the name after `COLLATE`. All text is ordered by its bytes, so the collations
    /// that say so change nothing, and there are no others.
    fn parse_collation(&mut self, expr: Expr) -> Result<Expr> {
        let mut name = self.parse_collation_word()?;
        if name.eq_ignore_ascii_case("pg_catalog") && self.eat(&TokenKind::Dot) {
            name = self.parse_collation_word()?;
        }
        if ["default", "C", "POSIX", "ucs_basic"]
            .iter()
            .any(|known| name.eq_ignore_ascii_case(known))
        {
            return Ok(expr);
        }
        Err(SqlError::UndefinedParameter(format!(
            "collation \"{name}\" does not exist"
        )))
    }

    fn parse_collation_word(&mut self) -> Result<String> {
        if self.eat(&TokenKind::Default) {
            return Ok("default".into());
        }
        self.expect_ident()
    }

    /// Returns `NOT expr` if `negated`, and `expr` otherwise.
    fn negated_if(&mut self, negated: bool, expr: Expr) -> Expr {
        if !negated {
            return expr;
        }
        self.height += 1;
        Expr::UnaryOp {
            op: UnaryOp::Not,
            expr: Box::new(expr),
        }
    }

    /// Parses the rest of a list of operands of `AND` or `OR`, after the first two.
    ///
    /// Separate from the recursion over expressions to keep its stack use low.
    #[inline(never)]
    fn parse_operands(&mut self, lhs: Expr, rhs: Expr, op: BinaryOp, r_bp: u8) -> Result<Expr> {
        // Long generated `OR`/`AND` lists are normal, so build them balanced.
        let mut operands = vec![lhs, rhs];
        while matches!(infix_bp(self.peek_kind()), Some((next, ..)) if next == op) {
            self.advance();
            operands.push(self.parse_expr_bp(r_bp)?);
        }
        self.height += operands.len().ilog2() as usize;
        balanced_tree(operands, &|l, r| Expr::BinaryOp {
            left: Box::new(l),
            op,
            right: Box::new(r),
        })
        .ok_or_else(|| SqlError::Internal("empty operand list".into()))
    }

    /// Returns whether `ANY (`, `SOME (` or `ALL (` comes next.
    fn at_quantifier(&self) -> bool {
        matches!(self.peek_next_kind(), TokenKind::LParen)
            && ["ANY", "SOME", "ALL"].iter().any(|w| self.at_word(w))
    }

    /// Parses the right side of `lhs op ANY (...)`.
    ///
    /// Separate from the recursion over expressions to keep its stack use low.
    #[inline(never)]
    fn parse_quantified(&mut self, lhs: Expr, op: BinaryOp) -> Result<Expr> {
        let is_all = self.at_word("ALL");
        let negated = match op {
            BinaryOp::Eq if !is_all => false,
            BinaryOp::NotEq if is_all => true,
            _ => return self.parse_quantified_call(lhs, op, is_all),
        };
        self.advance();
        self.expect(&TokenKind::LParen)?;
        let expr = Box::new(lhs);
        if self.at_query() {
            let query = self.parse_subquery()?;
            return Ok(Expr::InSubquery {
                expr,
                query,
                negated,
            });
        }

        let mut array = self.parse_expr_bp(0)?;
        self.expect(&TokenKind::RParen)?;
        if let Expr::Cast {
            expr: inner,
            data_type: DataType::Array(_),
        } = &mut array
            && let Expr::Array(items) = inner.as_mut()
            && !has_arrays(items)
        {
            array = Expr::Array(std::mem::take(items));
        }
        match array {
            Expr::Array(list) if !has_arrays(&list) => {
                return Ok(Expr::InList {
                    expr,
                    list,
                    negated,
                });
            }
            other => array = other,
        }
        // Casts of a literal or parameter tell how to read its elements.
        let mut element = None;
        let mut inner = &array;
        while let Expr::Cast {
            expr,
            data_type: DataType::Array(ty),
        } = inner
        {
            element = element.or(Some(**ty));
            inner = expr;
        }
        let is_value = matches!(
            inner,
            Expr::Param(_) | Expr::Literal(Value::Text(_) | Value::Null)
        );
        match &array {
            _ if is_value => array = inner.clone(),
            Expr::Literal(_) => {
                return Err(SqlError::Unsupported("ANY and ALL need an array".into()));
            }
            Expr::Cast { data_type, .. } if data_type.element().is_none() => {
                return Err(SqlError::Parse(format!(
                    "ANY and ALL need an array, not {data_type}"
                )));
            }
            _ => element = None,
        }
        Ok(Expr::InArray {
            expr,
            array: Box::new(array),
            element,
            negated,
        })
    }

    /// Parses the right side of a comparison with `ANY` or `ALL` that is no kind of `IN`.
    fn parse_quantified_call(&mut self, lhs: Expr, op: BinaryOp, is_all: bool) -> Result<Expr> {
        let name = array::quantified(op, is_all).ok_or_else(|| {
            SqlError::Unsupported(format!(
                "the operator {} is not supported with ANY and ALL",
                op.as_str()
            ))
        })?;
        self.parse_quantified_array(lhs, name)
    }

    /// Parses the right side of a pattern operator such as `~~`, which is `LIKE`, with `ANY` or
    /// `ALL`.
    fn parse_quantified_pattern(&mut self, lhs: Expr, op: &str) -> Result<Expr> {
        let name = array::quantified_pattern(op, self.at_word("ALL")).ok_or_else(|| {
            SqlError::Unsupported(format!(
                "the operator {op} is not supported with ANY and ALL"
            ))
        })?;
        self.parse_quantified_array(lhs, name)
    }

    fn parse_quantified_array(&mut self, lhs: Expr, name: &str) -> Result<Expr> {
        self.advance();
        self.expect(&TokenKind::LParen)?;
        let array = if self.at_query() {
            Expr::ArraySubquery(self.parse_subquery()?)
        } else {
            let array = self.parse_expr_bp(0)?;
            self.expect(&TokenKind::RParen)?;
            array
        };
        Ok(operator(name, vec![lhs, array]))
    }

    /// Parses the elements of `ARRAY[...]` after the opening bracket.
    #[inline(never)]
    fn parse_array_items(&mut self) -> Result<Expr> {
        let mut items = Vec::new();
        while !self.eat(&TokenKind::RBracket) {
            if !items.is_empty() {
                self.expect(&TokenKind::Comma)?;
            }
            // Inside of `ARRAY[...]`, the word is not needed for the inner arrays.
            items.push(if self.eat(&TokenKind::LBracket) {
                self.depth += 1;
                check_depth(self.depth)?;
                let inner = self.parse_array_items()?;
                self.depth -= 1;
                inner
            } else {
                self.parse_expr_bp(0)?
            });
        }
        // Counts a cast of each element, which the parser may add.
        self.height += 1;
        Ok(Expr::Array(items))
    }

    /// Parses `[index]` or `[from:to]` after an array, and any others that follow directly.
    #[inline(never)]
    fn parse_subscript(&mut self, array: Expr) -> Result<Expr> {
        let subscripts = self.parse_subscripts()?;
        if let Some(bounds) = slice_bounds(&subscripts) {
            let args = [array].into_iter().chain(bounds).collect();
            return Ok(operator(array::SLICE, args));
        }
        self.height += subscripts.len().saturating_sub(1);
        Ok(subscripts
            .into_iter()
            .fold(array, |array, (index, _)| Expr::Subscript {
                array: Box::new(array),
                index: Box::new(index),
            }))
    }

    /// Parses any number of `[index]` and `[from:to]`. Those without a colon have no second part.
    fn parse_subscripts(&mut self) -> Result<Vec<(Expr, Option<Expr>)>> {
        let bound = |n| Expr::Literal(Value::Int64(n));
        let mut subscripts = Vec::new();
        while self.eat(&TokenKind::LBracket) {
            let from = match self.peek_kind() {
                TokenKind::Colon => bound(i64::MIN),
                _ => self.parse_expr_bp(0)?,
            };
            let mut to = None;
            if self.eat(&TokenKind::Colon) {
                to = Some(match self.peek_kind() {
                    TokenKind::RBracket => bound(i64::MAX),
                    _ => self.parse_expr_bp(0)?,
                });
            }
            self.expect(&TokenKind::RBracket)?;
            subscripts.push((from, to));
        }
        if subscripts.len() > array::MAX_DIMENSIONS {
            return Err(SqlError::Other {
                sqlstate: "54000",
                msg: format!(
                    "number of array dimensions ({}) exceeds the maximum allowed ({})",
                    subscripts.len(),
                    array::MAX_DIMENSIONS
                ),
            });
        }
        Ok(subscripts)
    }

    fn parse_prefix(&mut self) -> Result<Expr> {
        let tok = self.advance();
        match tok.kind {
            TokenKind::Null => Ok(Expr::Literal(Value::Null)),
            TokenKind::True => Ok(Expr::Literal(Value::Boolean(true))),
            TokenKind::False => Ok(Expr::Literal(Value::Boolean(false))),
            TokenKind::IntLit(n) => Ok(Expr::Literal(Value::Int64(n))),
            TokenKind::FloatLit(f) => Ok(Expr::Literal(Value::Float64(f))),
            TokenKind::MinIntLit => Ok(Expr::Literal(Value::Float64(-(i64::MIN as f64)))),
            TokenKind::StringLit(s) => Ok(Expr::Literal(Value::Text(s))),
            TokenKind::Param(n) => Ok(Expr::Param(n)),
            TokenKind::Minus => self.parse_unary(UnaryOp::Neg, 14),
            TokenKind::Plus => self.parse_unary(UnaryOp::Pos, 14),
            TokenKind::Not => self.parse_unary(UnaryOp::Not, 4),
            TokenKind::Exists => {
                self.expect(&TokenKind::LParen)?;
                Ok(Expr::Exists(self.parse_subquery()?))
            }
            TokenKind::LParen if self.at_query() => Ok(Expr::Subquery(self.parse_subquery()?)),
            TokenKind::LParen => {
                let expr = self.parse_expr_bp(0)?;
                self.expect(&TokenKind::RParen)?;
                Ok(expr)
            }
            TokenKind::Cast => self.parse_cast(),
            TokenKind::Case => self.parse_case(),
            TokenKind::Ident(name) if self.at_datetime_literal(&name) => {
                self.parse_datetime_literal(&name)
            }
            TokenKind::Ident(word)
                if word.eq_ignore_ascii_case("ARRAY") && self.eat(&TokenKind::LBracket) =>
            {
                self.parse_array_items()
            }
            TokenKind::Ident(word)
                if word.eq_ignore_ascii_case("ARRAY")
                    && self.peek_kind() == &TokenKind::LParen
                    && self.at_query_after(1) =>
            {
                self.advance();
                Ok(Expr::ArraySubquery(self.parse_subquery()?))
            }
            TokenKind::Ident(name) => self.parse_name(name),
            other => Err(SqlError::Parse(format!(
                "unexpected token {other:?} in expression at line {}, col {}",
                tok.span.line, tok.span.col
            ))),
        }
    }

    /// Parses the operand of a prefix operator.
    ///
    /// Separate from the recursion over expressions to keep its stack use low.
    #[inline(never)]
    fn parse_unary(&mut self, op: UnaryOp, bp: u8) -> Result<Expr> {
        let start = self.pos;
        let expr = self.parse_expr_bp(bp)?;
        if op == UnaryOp::Neg {
            // As in PostgreSQL, the minus belongs to a literal, even to one in parentheses.
            match expr {
                Expr::Literal(Value::Float64(_)) if self.is_min_int(start) => {
                    return Ok(Expr::Literal(Value::Int64(i64::MIN)));
                }
                // Only from another minus, which leaves the number that does not fit.
                Expr::Literal(Value::Int64(i64::MIN)) => {
                    return Ok(Expr::Literal(Value::Float64(-(i64::MIN as f64))));
                }
                _ => {}
            }
        }
        Ok(Expr::UnaryOp {
            op,
            expr: Box::new(expr),
        })
    }

    /// Whether the literal that was parsed since `start` is [`TokenKind::MinIntLit`].
    fn is_min_int(&self, start: usize) -> bool {
        let tokens = self.tokens.get(start..self.pos).unwrap_or(&[]);
        tokens.iter().any(|t| t.kind == TokenKind::MinIntLit)
    }

    /// Parses what follows the word `CAST`.
    ///
    /// Separate from the recursion over expressions to keep its stack use low.
    #[inline(never)]
    fn parse_cast(&mut self) -> Result<Expr> {
        self.expect(&TokenKind::LParen)?;
        let expr = self.parse_expr_bp(0)?;
        self.expect(&TokenKind::As)?;
        let data_type = self.parse_data_type()?;
        self.expect(&TokenKind::RParen)?;
        Ok(cast_expr(expr, data_type))
    }

    /// Parses the rest of a function call or column that begins with `name`.
    ///
    /// Separate from the recursion over expressions to keep its stack use low.
    #[inline(never)]
    fn parse_name(&mut self, mut name: String) -> Result<Expr> {
        // `pg_catalog.version()`
        if name.eq_ignore_ascii_case("pg_catalog")
            && self.peek_kind() == &TokenKind::Dot
            && matches!(self.tokens.get(self.pos + 2), Some(t) if t.kind == TokenKind::LParen)
        {
            self.advance();
            name = self.expect_ident()?;
        }
        if self.eat(&TokenKind::LParen) {
            // Such a name in quotes could be that of a function for an operator.
            if !is_function_name(&name) {
                return Err(SqlError::Parse(format!("unknown function: {name}")));
            }
            if name.eq_ignore_ascii_case("EXTRACT") {
                return self.parse_extract();
            }
            let mut args = Vec::new();
            let mut distinct = false;
            let mut wildcard = false;
            let mut order_by = Vec::new();
            if self.eat(&TokenKind::RParen) {
                return Ok(Expr::Function {
                    name,
                    args,
                    distinct,
                    wildcard,
                    order_by,
                });
            }
            if self.eat(&TokenKind::Star) {
                wildcard = true;
                self.expect(&TokenKind::RParen)?;
            } else {
                distinct = self.eat(&TokenKind::Distinct);
                loop {
                    args.push(self.parse_expr_bp(0)?);
                    if !self.eat(&TokenKind::Comma) {
                        break;
                    }
                }
                order_by = self.parse_order_by()?;
                self.expect(&TokenKind::RParen)?;
            }
            if name.eq_ignore_ascii_case(array::STRING_AGG) {
                return self.string_agg(args, distinct, order_by);
            }
            Ok(Expr::Function {
                name,
                args,
                distinct,
                wildcard,
                order_by,
            })
        } else if self.eat(&TokenKind::Dot) {
            let mut col = self.expect_ident()?;
            if is_schema(&name) && self.eat(&TokenKind::Dot) {
                name = std::mem::replace(&mut col, self.expect_ident()?);
            }
            Ok(Expr::Column {
                table: Some(name),
                name: col,
            })
        } else {
            Ok(Expr::Column { table: None, name })
        }
    }

    /// Makes `string_agg(value, separator)`, which joins the texts that `array_agg` collects.
    fn string_agg(
        &mut self,
        mut args: Vec<Expr>,
        distinct: bool,
        order_by: Vec<OrderByItem>,
    ) -> Result<Expr> {
        let (2, Some(separator)) = (args.len(), args.pop()) else {
            return Err(SqlError::Parse("string_agg takes 2 arguments".into()));
        };
        self.height += 1;
        let collected = Expr::Function {
            name: "array_agg".into(),
            args,
            distinct,
            wildcard: false,
            order_by,
        };
        Ok(operator(array::STRING_AGG, vec![collected, separator]))
    }

    fn parse_case(&mut self) -> Result<Expr> {
        let operand = if !matches!(self.peek_kind(), TokenKind::When) {
            Some(Box::new(self.parse_expr_bp(0)?))
        } else {
            None
        };
        let mut when_then = Vec::new();
        while self.eat(&TokenKind::When) {
            let cond = self.parse_expr_bp(0)?;
            self.expect(&TokenKind::Then)?;
            let val = self.parse_expr_bp(0)?;
            when_then.push((cond, val));
        }
        let else_expr = if self.eat(&TokenKind::Else) {
            Some(Box::new(self.parse_expr_bp(0)?))
        } else {
            None
        };
        self.expect(&TokenKind::End)?;
        Ok(Expr::Case {
            operand,
            when_then,
            else_expr,
        })
    }
}

/// Whether an array of these has more than one dimension.
fn has_arrays(items: &[Expr]) -> bool {
    items.iter().any(|item| {
        matches!(
            item,
            Expr::Array(_)
                | Expr::ArraySubquery(_)
                | Expr::Cast {
                    data_type: DataType::Array(_),
                    ..
                }
        )
    })
}

fn unsupported_constraint() -> SqlError {
    SqlError::Unsupported("CHECK constraints are not supported".into())
}

/// Whether this is one of the schemas, of which there are no others.
fn is_schema(name: &str) -> bool {
    ["public", "pg_catalog", "information_schema"]
        .iter()
        .any(|schema| name.eq_ignore_ascii_case(schema))
}

/// Returns the type of the system catalogs with this name. `"char"` only comes here with quotes,
/// since `CHAR` is a keyword.
fn catalog_type(word: &str) -> Option<DataType> {
    Some(match word.to_ascii_lowercase().as_str() {
        "oid" => DataType::Oid,
        "name" => DataType::Name,
        "char" => DataType::Char,
        "int2" | "smallint" => DataType::Int64,
        "float4" => DataType::Float64,
        "regclass" => DataType::Reg(RegKind::Class),
        "regtype" => DataType::Reg(RegKind::Type),
        "regnamespace" => DataType::Reg(RegKind::Namespace),
        _ => return None,
    })
}

/// Makes `expr::data_type`. A cast of `ARRAY[...]` applies to each element, as in PostgreSQL,
/// where `ARRAY[1, 'a']::TEXT[]` is no error.
fn cast_expr(expr: Expr, data_type: DataType) -> Expr {
    let expr = match (expr, data_type) {
        (Expr::Array(items), DataType::Array(element)) => {
            // Inner arrays have the same type, and so do their elements.
            let item_type = match has_arrays(&items) {
                true => data_type,
                false => *element,
            };
            let items = items.into_iter().map(|item| cast_expr(item, item_type));
            Expr::Array(items.collect())
        }
        (expr, _) => expr,
    };
    Expr::Cast {
        expr: Box::new(expr),
        data_type,
    }
}

fn time_with_zone() -> SqlError {
    SqlError::Unsupported("TIME WITH TIME ZONE is not supported".into())
}

/// Returns the name of a table or index that a statement changes, if it can.
fn target_name(schema: Option<String>, name: String) -> Result<String> {
    match schema.map(|s| s.to_ascii_lowercase()).as_deref() {
        None | Some("public") => Ok(name),
        Some(schema @ ("pg_catalog" | "information_schema")) => Err(SqlError::PermissionDenied(
            format!("the schema \"{schema}\" cannot be changed"),
        )),
        Some(schema) => Err(SqlError::UndefinedTable(format!("{schema}.{name}"))),
    }
}

pub(crate) fn empty_select() -> SelectStmt {
    SelectStmt {
        with: With::default(),
        distinct: false,
        projection: Vec::new(),
        from: None,
        joins: Vec::new(),
        selection: None,
        group_by: Vec::new(),
        having: None,
        unions: Vec::new(),
        order_by: Vec::new(),
        limit: None,
        offset: None,
    }
}

/// Number of joins that nest in the plan of `query`.
fn query_size(query: &SelectStmt) -> usize {
    let arms = query.unions.iter().map(|u| query_size(&u.query)).max();
    query.joins.len().max(arms.unwrap_or(0))
}

/// Joins `items` pairwise, keeping their order, into a tree of logarithmic height.
pub(crate) fn balanced_tree<T>(mut items: Vec<T>, join: &dyn Fn(T, T) -> T) -> Option<T> {
    while items.len() > 1 {
        let mut iter = items.into_iter();
        let mut next = Vec::new();
        while let Some(left) = iter.next() {
            next.push(match iter.next() {
                Some(right) => join(left, right),
                None => left,
            });
        }
        items = next;
    }
    items.pop()
}

/// Whether this is no name of a function that stands for an operator.
pub(crate) fn is_function_name(name: &str) -> bool {
    name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Makes a call of the function that stands for an operator.
fn operator(name: &str, args: Vec<Expr>) -> Expr {
    Expr::Function {
        name: name.into(),
        args,
        distinct: false,
        wildcard: false,
        order_by: Vec::new(),
    }
}

/// How strongly the operators bind that are neither arithmetic nor comparisons. As in
/// PostgreSQL, `a || 1 + 2` is `a || (1 + 2)`.
const OTHER_BP: u8 = 7;

fn infix_bp(kind: &TokenKind) -> Option<(BinaryOp, u8, u8)> {
    match kind {
        TokenKind::Or => Some((BinaryOp::Or, 1, 2)),
        TokenKind::And => Some((BinaryOp::And, 3, 4)),
        TokenKind::Eq => Some((BinaryOp::Eq, 5, 6)),
        TokenKind::NotEq => Some((BinaryOp::NotEq, 5, 6)),
        TokenKind::Lt => Some((BinaryOp::Lt, 5, 6)),
        TokenKind::LtEq => Some((BinaryOp::LtEq, 5, 6)),
        TokenKind::Gt => Some((BinaryOp::Gt, 5, 6)),
        TokenKind::GtEq => Some((BinaryOp::GtEq, 5, 6)),
        TokenKind::Concat => Some((BinaryOp::Concat, OTHER_BP, OTHER_BP + 1)),
        TokenKind::Plus => Some((BinaryOp::Add, 9, 10)),
        TokenKind::Minus => Some((BinaryOp::Sub, 9, 10)),
        TokenKind::Star => Some((BinaryOp::Mul, 11, 12)),
        TokenKind::Slash => Some((BinaryOp::Div, 11, 12)),
        TokenKind::Percent => Some((BinaryOp::Rem, 11, 12)),
        _ => None,
    }
}
