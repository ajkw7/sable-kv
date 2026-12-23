//! `CREATE`, `ALTER` and `DROP SEQUENCE`, and the options of sequences.

use super::Parser;
use crate::error::{Result, SqlError};
use crate::sequence::SequenceType;
use crate::sql::ast::{AlterSequence, SequenceSpec, Statement};
use crate::sql::lexer::TokenKind;

/// Sets an option, which may be given only once.
fn set<T>(slot: &mut Option<T>, value: T) -> Result<()> {
    if slot.replace(value).is_some() {
        return Err(SqlError::Parse("conflicting or redundant options".into()));
    }
    Ok(())
}

impl Parser {
    /// Parses what follows the word `CREATE`, unless it is no sequence.
    pub(super) fn parse_create_sequence(&mut self) -> Result<Option<Statement>> {
        let kinds = ["TEMP", "TEMPORARY", "UNLOGGED"];
        if let Some(kind) = kinds.iter().find(|kind| self.at_word(kind))
            && matches!(self.peek_next_kind(), TokenKind::Ident(w) if w.eq_ignore_ascii_case("SEQUENCE"))
        {
            return Err(SqlError::Unsupported(format!(
                "{kind} sequences are not supported"
            )));
        }
        if !self.eat_word("SEQUENCE") {
            return Ok(None);
        }
        let if_not_exists = self.eat(&TokenKind::If);
        if if_not_exists {
            self.expect(&TokenKind::Not)?;
            self.expect(&TokenKind::Exists)?;
        }
        let name = self.parse_target_name()?;
        let options = self.parse_sequence_options()?;
        if options.restart.is_some() {
            return Err(SqlError::Parse(
                "RESTART is not allowed in CREATE SEQUENCE".into(),
            ));
        }
        Ok(Some(Statement::CreateSequence {
            if_not_exists,
            name,
            options,
        }))
    }

    /// Parses what follows `ALTER SEQUENCE`.
    pub(super) fn parse_alter_sequence(&mut self) -> Result<Statement> {
        let if_exists = self.parse_if_exists()?;
        let name = self.parse_target_name()?;
        let action = if self.eat_word("RENAME") {
            self.expect(&TokenKind::To)?;
            AlterSequence::Rename(self.expect_ident()?)
        } else if self.eat(&TokenKind::Set) || self.eat_word("OWNER") {
            return Err(SqlError::Unsupported(
                "ALTER SEQUENCE does not support OWNER TO and SET".into(),
            ));
        } else {
            let options = self.parse_sequence_options()?;
            if options == SequenceSpec::default() {
                return Err(SqlError::Parse(
                    "expected an option or RENAME TO in ALTER SEQUENCE".into(),
                ));
            }
            AlterSequence::Change(options)
        };
        Ok(Statement::AlterSequence {
            if_exists,
            name,
            action,
        })
    }

    /// Parses what follows `DROP SEQUENCE`.
    pub(super) fn parse_drop_sequence(&mut self) -> Result<Statement> {
        let if_exists = self.parse_if_exists()?;
        let mut names = vec![self.parse_target_name()?];
        while self.eat(&TokenKind::Comma) {
            names.push(self.parse_target_name()?);
        }
        let cascade = self.eat_word("CASCADE");
        let _ = !cascade && self.eat_word("RESTRICT");
        Ok(Statement::DropSequence {
            if_exists,
            names,
            cascade,
        })
    }

    /// Parses the options of an identity column in parentheses, if there are any.
    pub(super) fn parse_identity_options(&mut self) -> Result<SequenceSpec> {
        if !self.eat(&TokenKind::LParen) {
            return Ok(SequenceSpec::default());
        }
        if self.at_word("SEQUENCE") || self.at_word("LOGGED") || self.at_word("UNLOGGED") {
            return Err(SqlError::Unsupported(
                "SEQUENCE NAME and LOGGED are not supported for IDENTITY columns".into(),
            ));
        }
        let options = self.parse_sequence_options()?;
        // The type is the one of the column, and so is the owner.
        if options == SequenceSpec::default()
            || options.data_type.is_some()
            || options.restart.is_some()
            || options.owner.is_some()
        {
            return Err(SqlError::Parse(
                "invalid options for an IDENTITY column".into(),
            ));
        }
        self.expect(&TokenKind::RParen)?;
        Ok(options)
    }

    fn parse_sequence_options(&mut self) -> Result<SequenceSpec> {
        let mut spec = SequenceSpec::default();
        loop {
            if self.eat(&TokenKind::As) {
                set(&mut spec.data_type, self.parse_sequence_type()?)?;
            } else if self.eat_word("INCREMENT") {
                let _ = self.eat(&TokenKind::By);
                set(&mut spec.increment, self.parse_sequence_number()?)?;
            } else if self.eat_word("MINVALUE") {
                set(&mut spec.min, Some(self.parse_sequence_number()?))?;
            } else if self.eat_word("MAXVALUE") {
                set(&mut spec.max, Some(self.parse_sequence_number()?))?;
            } else if self.eat_word("START") {
                let _ = self.eat_word("WITH");
                set(&mut spec.start, self.parse_sequence_number()?)?;
            } else if self.eat_word("RESTART") {
                let has_number = self.eat_word("WITH") || self.at_sequence_number();
                let number = match has_number {
                    true => Some(self.parse_sequence_number()?),
                    false => None,
                };
                set(&mut spec.restart, number)?;
            } else if self.eat_word("CACHE") {
                set(&mut spec.cache, self.parse_sequence_number()?)?;
            } else if self.eat_word("CYCLE") {
                set(&mut spec.cycle, true)?;
            } else if self.eat_word("NO") {
                if self.eat_word("MINVALUE") {
                    set(&mut spec.min, None)?;
                } else if self.eat_word("MAXVALUE") {
                    set(&mut spec.max, None)?;
                } else {
                    self.expect_word("CYCLE")?;
                    set(&mut spec.cycle, false)?;
                }
            } else if self.eat_word("OWNED") {
                self.expect(&TokenKind::By)?;
                let owner = self.parse_sequence_owner()?;
                set(&mut spec.owner, owner)?;
            } else {
                return Ok(spec);
            }
        }
    }

    fn parse_sequence_type(&mut self) -> Result<SequenceType> {
        if let TokenKind::Ident(word) = self.peek_kind()
            && word.eq_ignore_ascii_case("pg_catalog")
        {
            self.advance();
            self.expect(&TokenKind::Dot)?;
        }
        if self.eat(&TokenKind::Int) {
            return Ok(SequenceType::Integer);
        }
        if self.eat(&TokenKind::BigInt) {
            return Ok(SequenceType::BigInt);
        }
        if self.eat_word("SMALLINT") || self.eat_word("INT2") {
            return Ok(SequenceType::SmallInt);
        }
        self.parse_data_type()?;
        Err(SqlError::InvalidParameter(
            "sequence type must be smallint, integer, or bigint".into(),
        ))
    }

    fn at_sequence_number(&self) -> bool {
        matches!(
            self.peek_kind(),
            TokenKind::Minus
                | TokenKind::Plus
                | TokenKind::IntLit(_)
                | TokenKind::MinIntLit
                | TokenKind::FloatLit(_)
        )
    }

    fn parse_sequence_number(&mut self) -> Result<i64> {
        let is_negative = self.eat(&TokenKind::Minus);
        let _ = !is_negative && self.eat(&TokenKind::Plus);
        match (self.advance().kind, is_negative) {
            (TokenKind::IntLit(n), false) => Ok(n),
            (TokenKind::IntLit(n), true) => Ok(-n),
            (TokenKind::MinIntLit, true) => Ok(i64::MIN),
            (TokenKind::MinIntLit | TokenKind::FloatLit(_), _) => Err(SqlError::out_of_range(
                "the number of a sequence option is not in the range of type bigint",
            )),
            (other, _) => Err(SqlError::Parse(format!(
                "expected a number for a sequence, got {other:?}"
            ))),
        }
    }

    /// Parses `[schema.]table.column` or `NONE`.
    fn parse_sequence_owner(&mut self) -> Result<Option<(String, String)>> {
        let (schema, name) = self.parse_qualified_name()?;
        let Some(first) = schema else {
            if name.eq_ignore_ascii_case("NONE") {
                return Ok(None);
            }
            return Err(SqlError::Parse(
                "invalid OWNED BY option, specify OWNED BY table.column or OWNED BY NONE".into(),
            ));
        };
        if self.eat(&TokenKind::Dot) {
            let column = self.expect_ident()?;
            return Ok(Some((super::target_name(Some(first), name)?, column)));
        }
        Ok(Some((first, name)))
    }
}
