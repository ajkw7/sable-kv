//! `COPY`, with the options in parentheses or in the older style without.

use super::{Parser, empty_select, target_name};
use crate::error::{Result, SqlError};
use crate::sql::ast::{
    CopyFormat, CopyHeader, CopyOptions, CopyStmt, Expr, SelectItem, SelectStmt, Statement,
    TableFactor,
};
use crate::sql::lexer::TokenKind;

/// The options that a statement names.
#[derive(Default)]
struct Given {
    format: Option<CopyFormat>,
    delimiter: Option<String>,
    null: Option<String>,
    header: Option<CopyHeader>,
    quote: Option<String>,
    escape: Option<String>,
}

/// Stores an option that may be given once.
fn set<T>(slot: &mut Option<T>, name: &str, value: T) -> Result<()> {
    if slot.replace(value).is_some() {
        return Err(SqlError::Parse(format!(
            "conflicting or redundant options: \"{name}\""
        )));
    }
    Ok(())
}

impl Parser {
    /// Parses what follows the word `COPY`.
    pub(super) fn parse_copy(&mut self) -> Result<Statement> {
        let mut given = Given::default();
        if self.at_word("BINARY") && *self.peek_next_kind() != TokenKind::From {
            self.advance();
            given.format = Some(CopyFormat::Binary);
        }
        let (query, table, columns) = if self.eat(&TokenKind::LParen) {
            // Only what returns rows, and not another COPY.
            let is_query = match self.peek_kind() {
                TokenKind::Ident(_) => self.at_with(),
                TokenKind::Select
                | TokenKind::LParen
                | TokenKind::Insert
                | TokenKind::Update
                | TokenKind::Delete => true,
                _ => false,
            };
            if !is_query {
                return Err(SqlError::Parse("expected a query after COPY (".into()));
            }
            let query = self.parse_statement()?;
            self.expect(&TokenKind::RParen)?;
            (Some(query), (None, String::new()), None)
        } else {
            let table = self.parse_qualified_name()?;
            let has_columns = *self.peek_kind() == TokenKind::LParen;
            let columns = has_columns.then(|| self.parse_ident_list_parens());
            (None, table, columns.transpose()?)
        };

        let is_from = query.is_none() && self.eat(&TokenKind::From);
        if !is_from {
            self.expect(&TokenKind::To)?;
        }
        self.parse_copy_file()?;
        self.parse_copy_options(&mut given)?;
        if self.eat(&TokenKind::Where) {
            return Err(SqlError::Unsupported(
                "COPY FROM with WHERE is not supported".into(),
            ));
        }
        let options = given.check()?;
        Ok(Statement::Copy(if is_from {
            CopyStmt::From {
                table: target_name(table.0, table.1)?,
                columns,
                options,
            }
        } else {
            CopyStmt::To {
                query: Box::new(query.unwrap_or_else(|| select_table(table, columns))),
                options,
            }
        }))
    }

    fn parse_copy_file(&mut self) -> Result<()> {
        if self.eat_word("STDIN") || self.eat_word("STDOUT") {
            return Ok(());
        }
        if self.at_word("PROGRAM") || matches!(self.peek_kind(), TokenKind::StringLit(_)) {
            return Err(SqlError::Unsupported(
                "COPY with a file or program on the server is not supported, only FROM STDIN and TO STDOUT"
                    .into(),
            ));
        }
        self.expect_word("STDIN or STDOUT")
    }

    fn parse_copy_options(&mut self, given: &mut Given) -> Result<()> {
        // `[USING] DELIMITERS 'x'`, from before PostgreSQL 7.3.
        if self.eat_word("USING") || self.at_word("DELIMITERS") {
            self.expect_word("DELIMITERS")?;
            set(&mut given.delimiter, "delimiter", self.parse_copy_string()?)?;
        }
        let _ = self.eat_word("WITH");
        if self.eat(&TokenKind::LParen) {
            loop {
                self.parse_copy_option(given)?;
                if !self.eat(&TokenKind::Comma) {
                    return self.expect(&TokenKind::RParen);
                }
            }
        }
        while !matches!(
            self.peek_kind(),
            TokenKind::Semicolon | TokenKind::Eof | TokenKind::Where
        ) {
            self.parse_old_copy_option(given)?;
        }
        Ok(())
    }

    /// Parses an option in parentheses.
    fn parse_copy_option(&mut self, given: &mut Given) -> Result<()> {
        let name = self.parse_copy_option_name()?;
        match name.as_str() {
            "format" => {
                let value = self.parse_copy_word()?;
                let format = match value.as_str() {
                    "text" => CopyFormat::Text,
                    "csv" => CopyFormat::Csv,
                    "binary" => CopyFormat::Binary,
                    _ => {
                        return Err(SqlError::InvalidParameter(format!(
                            "COPY format \"{value}\" not recognized"
                        )));
                    }
                };
                set(&mut given.format, &name, format)
            }
            "delimiter" => set(&mut given.delimiter, &name, self.parse_copy_string()?),
            "null" => set(&mut given.null, &name, self.parse_copy_string()?),
            "quote" => set(&mut given.quote, &name, self.parse_copy_string()?),
            "escape" => set(&mut given.escape, &name, self.parse_copy_string()?),
            "header" => {
                let header = match self.peek_kind() {
                    TokenKind::Comma | TokenKind::RParen => CopyHeader::Yes,
                    _ => match self.parse_copy_word()?.as_str() {
                        "true" | "on" | "1" => CopyHeader::Yes,
                        "false" | "off" | "0" => CopyHeader::No,
                        "match" => CopyHeader::Match,
                        _ => {
                            return Err(SqlError::Parse(
                                "header requires a Boolean value or \"match\"".into(),
                            ));
                        }
                    },
                };
                set(&mut given.header, &name, header)
            }
            "encoding" => {
                let encoding = self.parse_copy_string()?;
                let known = ["UTF8", "UTF-8", "UNICODE"];
                if known.iter().any(|k| encoding.eq_ignore_ascii_case(k)) {
                    return Ok(());
                }
                Err(SqlError::Unsupported(format!(
                    "COPY encoding \"{encoding}\" is not supported, only UTF8"
                )))
            }
            _ => Err(unsupported_option(&name)),
        }
    }

    fn parse_old_copy_option(&mut self, given: &mut Given) -> Result<()> {
        let name = self.parse_copy_option_name()?;
        match name.as_str() {
            "binary" => set(&mut given.format, "format", CopyFormat::Binary),
            "csv" => set(&mut given.format, "format", CopyFormat::Csv),
            "header" => set(&mut given.header, &name, CopyHeader::Yes),
            "delimiter" | "null" | "quote" | "escape" => {
                let _ = self.eat(&TokenKind::As);
                let value = self.parse_copy_string()?;
                let slot = match name.as_str() {
                    "delimiter" => &mut given.delimiter,
                    "null" => &mut given.null,
                    "quote" => &mut given.quote,
                    _ => &mut given.escape,
                };
                set(slot, &name, value)
            }
            _ => Err(unsupported_option(&name)),
        }
    }

    fn parse_copy_option_name(&mut self) -> Result<String> {
        match self.peek_kind() {
            TokenKind::Null => {
                self.advance();
                Ok("null".into())
            }
            TokenKind::Default => {
                self.advance();
                Ok("default".into())
            }
            _ => Ok(self.expect_ident()?.to_ascii_lowercase()),
        }
    }

    /// Parses `'...'` or `E'...'`.
    fn parse_copy_string(&mut self) -> Result<String> {
        let escaped =
            matches!(self.peek_next_kind(), TokenKind::StringLit(_)) && self.eat_word("E");
        match self.advance().kind {
            TokenKind::StringLit(s) if escaped => unescape(&s),
            TokenKind::StringLit(s) => Ok(s),
            other => Err(SqlError::Parse(format!(
                "expected a string in the COPY options, got {other:?}"
            ))),
        }
    }

    /// Parses a value that may be a word, in lower case.
    fn parse_copy_word(&mut self) -> Result<String> {
        Ok(match self.advance().kind {
            TokenKind::Ident(s) | TokenKind::StringLit(s) => s.to_ascii_lowercase(),
            TokenKind::Text => "text".into(),
            TokenKind::True => "true".into(),
            TokenKind::False => "false".into(),
            TokenKind::On => "on".into(),
            TokenKind::IntLit(n) => n.to_string(),
            other => {
                return Err(SqlError::Parse(format!(
                    "invalid value in the COPY options: {other:?}"
                )));
            }
        })
    }
}

fn unsupported_option(name: &str) -> SqlError {
    let known = [
        "default",
        "force",
        "force_not_null",
        "force_null",
        "force_quote",
        "freeze",
        "log_verbosity",
        "on_error",
        "reject_limit",
    ];
    if known.contains(&name) {
        SqlError::Unsupported(format!("COPY option \"{name}\" is not supported"))
    } else {
        SqlError::Parse(format!("COPY option \"{name}\" not recognized"))
    }
}

/// The query that `COPY table [(columns)] TO` stands for.
fn select_table(
    (schema, name): (Option<String>, String),
    columns: Option<Vec<String>>,
) -> Statement {
    let column = |name| SelectItem::Expr {
        expr: Expr::Column { table: None, name },
        alias: None,
    };
    Statement::Select(Box::new(SelectStmt {
        projection: match columns {
            Some(names) => names.into_iter().map(column).collect(),
            None => vec![SelectItem::Wildcard],
        },
        from: Some(TableFactor {
            schema,
            name,
            alias: None,
            columns: Vec::new(),
            subquery: None,
        }),
        ..empty_select()
    }))
}

/// Replaces the escapes of `E'...'` that are of use for a delimiter or the like.
fn unescape(text: &str) -> Result<String> {
    let mut out = String::new();
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('t') => out.push('\t'),
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('b') => out.push('\x08'),
            Some('f') => out.push('\x0c'),
            Some('x') => {
                let mut digits = String::new();
                let mut rest = chars.clone();
                while digits.len() < 2
                    && let Some(d) = rest.next().filter(char::is_ascii_hexdigit)
                {
                    digits.push(d);
                    chars = rest.clone();
                }
                match u8::from_str_radix(&digits, 16) {
                    Ok(byte) if byte.is_ascii() => out.push(byte.into()),
                    _ => return Err(SqlError::Parse("invalid hexadecimal escape".into())),
                }
            }
            Some(d) if d.is_ascii_digit() => {
                return Err(SqlError::Unsupported(
                    "octal escapes in the COPY options are not supported".into(),
                ));
            }
            Some(other) => out.push(other),
            None => {}
        }
    }
    Ok(out)
}

impl Given {
    /// Fills in the defaults and refuses what does not fit together, as PostgreSQL does.
    fn check(self) -> Result<CopyOptions> {
        let format = self.format.unwrap_or(CopyFormat::Text);
        let is_csv = format == CopyFormat::Csv;
        let header = self.header.unwrap_or(CopyHeader::No);
        if format == CopyFormat::Binary
            && (self.delimiter.is_some() || self.null.is_some() || header != CopyHeader::No)
        {
            return Err(SqlError::Parse(
                "cannot specify DELIMITER, NULL or HEADER in BINARY mode".into(),
            ));
        }
        if !is_csv && (self.quote.is_some() || self.escape.is_some()) {
            return Err(SqlError::Unsupported(
                "COPY QUOTE and ESCAPE are available only in CSV mode".into(),
            ));
        }

        let byte = |name: &str, value: Option<String>, default: u8| match value {
            None => Ok(default),
            Some(value) => match value.as_bytes() {
                [b] if b.is_ascii() => Ok(*b),
                _ => Err(SqlError::Unsupported(format!(
                    "COPY {name} must be a single one-byte character"
                ))),
            },
        };
        let delimiter = byte(
            "delimiter",
            self.delimiter,
            if is_csv { b',' } else { b'\t' },
        )?;
        let quote = byte("quote", self.quote, b'"')?;
        let escape = byte("escape", self.escape, quote)?;
        let null = (self.null).unwrap_or_else(|| if is_csv { "" } else { "\\N" }.into());

        let invalid = |msg: &str| Err(SqlError::InvalidParameter(msg.into()));
        if matches!(delimiter, b'\r' | b'\n' | 0) {
            return invalid("COPY delimiter cannot be newline or carriage return");
        }
        if !is_csv
            && (matches!(delimiter, b'\\' | b'.')
                || delimiter.is_ascii_lowercase()
                || delimiter.is_ascii_digit())
        {
            return invalid("COPY delimiter cannot be a lower-case letter, digit, \".\" or \"\\\"");
        }
        if null.contains(['\r', '\n']) {
            return invalid("COPY null representation cannot use newline or carriage return");
        }
        if null.as_bytes().contains(&delimiter) {
            return invalid("COPY delimiter must not appear in the NULL specification");
        }
        if is_csv {
            if matches!(quote, b'\r' | b'\n' | 0) || matches!(escape, b'\r' | b'\n' | 0) {
                return invalid("COPY quote and escape cannot be newline or carriage return");
            }
            if quote == delimiter {
                return invalid("COPY delimiter and quote must be different");
            }
            if null.as_bytes().contains(&quote) {
                return invalid("CSV quote character must not appear in the NULL specification");
            }
        }
        Ok(CopyOptions {
            format,
            delimiter,
            null,
            header,
            quote,
            escape,
        })
    }
}
