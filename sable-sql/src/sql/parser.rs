use crate::error::{Result, SqlError};
use crate::mvcc::IsolationLevel;
use crate::sql::ast::{
    BinaryOp, ColumnSpec, CreateIndexStmt, CreateTableStmt, DeleteStmt, Expr, InsertStmt,
    JoinClause, JoinType, OrderByItem, SelectItem, SelectStmt, Statement, TableFactor, UnaryOp,
    UpdateStmt,
};
use crate::sql::lexer::{Span, Token, TokenKind, tokenize};
use crate::types::{DataType, Value};

/// Parses one or more semicolon-separated SQL statements.
pub fn parse_sql(input: &str) -> Result<Vec<Statement>> {
    let tokens = tokenize(input)?;
    let mut parser = Parser { tokens, pos: 0 };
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

struct Parser {
    tokens: Vec<Token>,
    pos: usize,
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

    fn parse_statement(&mut self) -> Result<Statement> {
        match self.peek_kind() {
            TokenKind::Select => Ok(Statement::Select(Box::new(self.parse_select()?))),
            TokenKind::Insert => Ok(Statement::Insert(self.parse_insert()?)),
            TokenKind::Update => Ok(Statement::Update(self.parse_update()?)),
            TokenKind::Delete => Ok(Statement::Delete(self.parse_delete()?)),
            TokenKind::Create => self.parse_create(),
            TokenKind::Drop => self.parse_drop(),
            TokenKind::Begin => self.parse_begin(),
            TokenKind::Commit => {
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
                let inner = self.parse_statement()?;
                Ok(Statement::Explain {
                    analyze,
                    inner: Box::new(inner),
                })
            }
            TokenKind::Show => {
                self.advance();
                self.expect(&TokenKind::Tables)?;
                Ok(Statement::ShowTables)
            }
            TokenKind::Set => {
                self.advance();
                let name = self.expect_ident()?;
                let _ = self.eat(&TokenKind::To) || self.eat(&TokenKind::Eq);
                let value = match self.advance().kind {
                    TokenKind::Ident(s) | TokenKind::StringLit(s) => s,
                    TokenKind::IntLit(n) => n.to_string(),
                    TokenKind::True => "true".into(),
                    TokenKind::False => "false".into(),
                    TokenKind::Default => "default".into(),
                    other => {
                        return Err(SqlError::Parse(format!(
                            "invalid value in SET statement: {other:?}"
                        )));
                    }
                };
                Ok(Statement::SetParam { name, value })
            }
            other => {
                let span = self.peek_span();
                Err(SqlError::Parse(format!(
                    "unexpected token {other:?} at line {}, col {}",
                    span.line, span.col
                )))
            }
        }
    }

    fn parse_begin(&mut self) -> Result<Statement> {
        self.advance();
        let _ = self.eat(&TokenKind::Transaction) || self.eat(&TokenKind::Work);
        let mut isolation = None;
        if self.eat(&TokenKind::Isolation) {
            self.expect(&TokenKind::Level)?;
            isolation = Some(self.parse_isolation_level()?);
        }
        Ok(Statement::Begin { isolation })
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
                self.expect(&TokenKind::Committed)?;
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
        let unique = self.eat(&TokenKind::Unique);
        if self.eat(&TokenKind::Index) {
            return Ok(Statement::CreateIndex(self.parse_create_index(unique)?));
        }
        let span = self.peek_span();
        Err(SqlError::Parse(format!(
            "expected TABLE or INDEX after CREATE at line {}, col {}",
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
        let name = self.expect_ident()?;
        self.expect(&TokenKind::LParen)?;

        let mut columns = Vec::new();
        let mut primary_key = Vec::new();
        let mut unique_constraints = Vec::new();

        loop {
            if self.eat(&TokenKind::Primary) {
                self.expect(&TokenKind::Key)?;
                let cols = self.parse_ident_list_parens()?;
                if !primary_key.is_empty() {
                    return Err(SqlError::Parse("multiple PRIMARY KEY constraints".into()));
                }
                primary_key = cols;
            } else if self.eat(&TokenKind::Unique) {
                unique_constraints.push(self.parse_ident_list_parens()?);
            } else {
                let col = self.parse_column_spec()?;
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
        })
    }

    fn parse_column_spec(&mut self) -> Result<ColumnSpec> {
        let name = self.expect_ident()?;
        let data_type = self.parse_data_type()?;
        let mut nullable = true;
        let mut primary_key = false;
        let mut unique = false;
        let mut default = None;

        loop {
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
                    self.expect(&TokenKind::Key)?;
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
                _ => break,
            }
        }

        Ok(ColumnSpec {
            name,
            data_type,
            nullable,
            primary_key,
            unique,
            default,
        })
    }

    fn parse_data_type(&mut self) -> Result<DataType> {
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
            other => Err(SqlError::Parse(format!(
                "expected data type, got {other:?} at line {}, col {}",
                tok.span.line, tok.span.col
            ))),
        }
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
        let table = self.expect_ident()?;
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
            let name = self.expect_ident()?;
            return Ok(Statement::DropTable { if_exists, name });
        }
        if self.eat(&TokenKind::Index) {
            let mut if_exists = false;
            if self.eat(&TokenKind::If) {
                self.expect(&TokenKind::Exists)?;
                if_exists = true;
            }
            let name = self.expect_ident()?;
            return Ok(Statement::DropIndex { if_exists, name });
        }
        Err(SqlError::Parse("expected TABLE or INDEX after DROP".into()))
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

    fn parse_insert(&mut self) -> Result<InsertStmt> {
        self.advance();
        self.expect(&TokenKind::Into)?;
        let table = self.expect_ident()?;
        let columns = if matches!(self.peek_kind(), TokenKind::LParen) {
            Some(self.parse_ident_list_parens()?)
        } else {
            None
        };
        self.expect(&TokenKind::Values)?;
        let mut values = Vec::new();
        loop {
            self.expect(&TokenKind::LParen)?;
            let mut row = Vec::new();
            loop {
                row.push(self.parse_expr_bp(0)?);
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
        Ok(InsertStmt {
            table,
            columns,
            values,
        })
    }

    fn parse_update(&mut self) -> Result<UpdateStmt> {
        self.advance();
        let table = self.expect_ident()?;
        let alias = self.parse_optional_alias();
        self.expect(&TokenKind::Set)?;
        let mut assignments = Vec::new();
        loop {
            let col = self.expect_ident()?;
            self.expect(&TokenKind::Eq)?;
            let expr = self.parse_expr_bp(0)?;
            assignments.push((col, expr));
            if !self.eat(&TokenKind::Comma) {
                break;
            }
        }
        let selection = if self.eat(&TokenKind::Where) {
            Some(self.parse_expr_bp(0)?)
        } else {
            None
        };
        Ok(UpdateStmt {
            table,
            alias,
            assignments,
            selection,
        })
    }

    fn parse_delete(&mut self) -> Result<DeleteStmt> {
        self.advance();
        self.expect(&TokenKind::From)?;
        let table = self.expect_ident()?;
        let alias = self.parse_optional_alias();
        let selection = if self.eat(&TokenKind::Where) {
            Some(self.parse_expr_bp(0)?)
        } else {
            None
        };
        Ok(DeleteStmt {
            table,
            alias,
            selection,
        })
    }

    fn parse_select(&mut self) -> Result<SelectStmt> {
        self.advance();
        let distinct = self.eat(&TokenKind::Distinct);

        let mut projection = Vec::new();
        loop {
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
                    _ => break,
                };
                let table = self.parse_table_factor()?;
                let on = if join_type == JoinType::Cross {
                    None
                } else {
                    self.expect(&TokenKind::On)?;
                    Some(self.parse_expr_bp(0)?)
                };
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

        let selection = if self.eat(&TokenKind::Where) {
            Some(self.parse_expr_bp(0)?)
        } else {
            None
        };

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

        let mut order_by = Vec::new();
        if self.eat(&TokenKind::Order) {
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
                order_by.push(OrderByItem {
                    expr,
                    asc,
                    nulls_first,
                });
                if !self.eat(&TokenKind::Comma) {
                    break;
                }
            }
        }

        let limit = if self.eat(&TokenKind::Limit) {
            Some(self.parse_expr_bp(0)?)
        } else {
            None
        };
        let offset = if self.eat(&TokenKind::Offset) {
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
            order_by,
            limit,
            offset,
        })
    }

    fn parse_table_factor(&mut self) -> Result<TableFactor> {
        let name = self.expect_ident()?;
        let alias = self.parse_optional_alias();
        Ok(TableFactor { name, alias })
    }

    fn parse_optional_alias(&mut self) -> Option<String> {
        if self.eat(&TokenKind::As) {
            return self.expect_ident().ok();
        }
        if let TokenKind::Ident(s) = self.peek_kind() {
            let s = s.clone();
            self.advance();
            Some(s)
        } else {
            None
        }
    }

    // Pratt precedence-climbing expression parser.
    fn parse_expr_bp(&mut self, min_bp: u8) -> Result<Expr> {
        let mut lhs = self.parse_prefix()?;

        loop {
            // Postfix cast: expr::type
            if matches!(self.peek_kind(), TokenKind::ColonCol) {
                if 13 < min_bp {
                    break;
                }
                self.advance();
                let data_type = self.parse_data_type()?;
                lhs = Expr::Cast {
                    expr: Box::new(lhs),
                    data_type,
                };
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
                match self.advance().kind {
                    TokenKind::In => {
                        self.expect(&TokenKind::LParen)?;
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
                        lhs = Expr::InList {
                            expr: Box::new(lhs),
                            list,
                            negated,
                        };
                    }
                    TokenKind::Between => {
                        let low = self.parse_expr_bp(6)?;
                        self.expect(&TokenKind::And)?;
                        let high = self.parse_expr_bp(6)?;
                        lhs = Expr::Between {
                            expr: Box::new(lhs),
                            low: Box::new(low),
                            high: Box::new(high),
                            negated,
                        };
                    }
                    TokenKind::Like => {
                        let pattern = self.parse_expr_bp(6)?;
                        lhs = Expr::Like {
                            expr: Box::new(lhs),
                            pattern: Box::new(pattern),
                            negated,
                        };
                    }
                    _ => {}
                }
                continue;
            }

            let Some((op, l_bp, r_bp)) = infix_bp(self.peek_kind()) else {
                break;
            };
            if l_bp < min_bp {
                break;
            }
            self.advance();
            let rhs = self.parse_expr_bp(r_bp)?;
            lhs = Expr::BinaryOp {
                left: Box::new(lhs),
                op,
                right: Box::new(rhs),
            };
        }

        Ok(lhs)
    }

    fn parse_prefix(&mut self) -> Result<Expr> {
        let tok = self.advance();
        match tok.kind {
            TokenKind::Null => Ok(Expr::Literal(Value::Null)),
            TokenKind::True => Ok(Expr::Literal(Value::Boolean(true))),
            TokenKind::False => Ok(Expr::Literal(Value::Boolean(false))),
            TokenKind::IntLit(n) => Ok(Expr::Literal(Value::Int64(n))),
            TokenKind::FloatLit(f) => Ok(Expr::Literal(Value::Float64(f))),
            TokenKind::StringLit(s) => Ok(Expr::Literal(Value::Text(s))),
            TokenKind::Param(n) => Ok(Expr::Param(n)),
            TokenKind::Minus => Ok(Expr::UnaryOp {
                op: UnaryOp::Neg,
                expr: Box::new(self.parse_expr_bp(11)?),
            }),
            TokenKind::Plus => Ok(Expr::UnaryOp {
                op: UnaryOp::Pos,
                expr: Box::new(self.parse_expr_bp(11)?),
            }),
            TokenKind::Not => Ok(Expr::UnaryOp {
                op: UnaryOp::Not,
                expr: Box::new(self.parse_expr_bp(4)?),
            }),
            TokenKind::LParen => {
                let expr = self.parse_expr_bp(0)?;
                self.expect(&TokenKind::RParen)?;
                Ok(expr)
            }
            TokenKind::Cast => {
                self.expect(&TokenKind::LParen)?;
                let expr = self.parse_expr_bp(0)?;
                self.expect(&TokenKind::As)?;
                let data_type = self.parse_data_type()?;
                self.expect(&TokenKind::RParen)?;
                Ok(Expr::Cast {
                    expr: Box::new(expr),
                    data_type,
                })
            }
            TokenKind::Case => self.parse_case(),
            TokenKind::Ident(name) => {
                if self.eat(&TokenKind::LParen) {
                    let mut args = Vec::new();
                    let mut distinct = false;
                    let mut wildcard = false;
                    if self.eat(&TokenKind::RParen) {
                        return Ok(Expr::Function {
                            name,
                            args,
                            distinct,
                            wildcard,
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
                        self.expect(&TokenKind::RParen)?;
                    }
                    Ok(Expr::Function {
                        name,
                        args,
                        distinct,
                        wildcard,
                    })
                } else if self.eat(&TokenKind::Dot) {
                    let col = self.expect_ident()?;
                    Ok(Expr::Column {
                        table: Some(name),
                        name: col,
                    })
                } else {
                    Ok(Expr::Column { table: None, name })
                }
            }
            other => Err(SqlError::Parse(format!(
                "unexpected token {other:?} in expression at line {}, col {}",
                tok.span.line, tok.span.col
            ))),
        }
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
        TokenKind::Plus => Some((BinaryOp::Add, 7, 8)),
        TokenKind::Minus => Some((BinaryOp::Sub, 7, 8)),
        TokenKind::Concat => Some((BinaryOp::Concat, 7, 8)),
        TokenKind::Star => Some((BinaryOp::Mul, 9, 10)),
        TokenKind::Slash => Some((BinaryOp::Div, 9, 10)),
        TokenKind::Percent => Some((BinaryOp::Rem, 9, 10)),
        _ => None,
    }
}
