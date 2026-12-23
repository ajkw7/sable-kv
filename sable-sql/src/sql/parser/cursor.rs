//! `DECLARE CURSOR`, `FETCH`, `MOVE` and `CLOSE`.

use super::Parser;
use crate::error::{Result, SqlError};
use crate::sql::ast::{CursorMove, Statement};
use crate::sql::lexer::TokenKind;

impl Parser {
    /// Parses what follows the word `DECLARE`.
    pub(super) fn parse_declare(&mut self) -> Result<Statement> {
        let name = self.parse_cursor_name()?;
        let mut scroll = None;
        loop {
            if self.at_word("NO") || self.at_word("SCROLL") {
                let wanted = !self.eat_word("NO");
                self.expect_word("SCROLL")?;
                if scroll.is_some_and(|scroll| scroll != wanted) {
                    return Err(SqlError::Other {
                        sqlstate: "42P11",
                        msg: "cannot specify both SCROLL and NO SCROLL".into(),
                    });
                }
                scroll = Some(wanted);
            } else if self.eat_word("BINARY") {
                return Err(SqlError::Unsupported(
                    "BINARY cursors are not supported".into(),
                ));
            } else if !self.eat_word("INSENSITIVE") && !self.eat_word("ASENSITIVE") {
                break;
            }
        }
        self.expect_word("CURSOR")?;
        let hold = self.eat_word("WITH");
        if hold || self.eat_word("WITHOUT") {
            self.expect_word("HOLD")?;
        }
        self.expect_word("FOR")?;
        Ok(Statement::DeclareCursor {
            name,
            scroll,
            hold,
            query: Box::new(self.parse_query()?),
        })
    }

    /// Parses what follows the word `FETCH` or `MOVE`.
    pub(super) fn parse_fetch(&mut self, is_move: bool) -> Result<Statement> {
        let is_name = matches!(self.peek_next_kind(), TokenKind::Eof | TokenKind::Semicolon);
        let to = if is_name {
            CursorMove::Forward(1)
        } else {
            self.parse_direction()?
        };
        if !self.eat(&TokenKind::From) {
            let _ = self.eat(&TokenKind::In);
        }
        Ok(Statement::FetchCursor {
            name: self.parse_cursor_name()?,
            to,
            is_move,
        })
    }

    fn parse_direction(&mut self) -> Result<CursorMove> {
        if self.eat_word("NEXT") {
            return Ok(CursorMove::Forward(1));
        }
        if self.eat_word("PRIOR") {
            return Ok(CursorMove::Backward(1));
        }
        if self.eat(&TokenKind::First) {
            return Ok(CursorMove::Absolute(1));
        }
        if self.eat(&TokenKind::Last) {
            return Ok(CursorMove::Absolute(-1));
        }
        for (word, to) in [
            ("ABSOLUTE", CursorMove::Absolute as fn(i64) -> CursorMove),
            ("RELATIVE", CursorMove::Relative),
        ] {
            if self.eat_word(word) {
                let count = self.parse_signed()?;
                return count
                    .map(to)
                    .ok_or_else(|| SqlError::Parse(format!("expected a number after {word}")));
            }
        }
        let is_backward = self.eat_word("BACKWARD");
        if !is_backward {
            let _ = self.eat_word("FORWARD");
        }
        if self.eat_word("ALL") {
            return Ok(if is_backward {
                CursorMove::BackwardAll
            } else {
                CursorMove::ForwardAll
            });
        }
        let count = self.parse_signed()?.unwrap_or(1);
        // A negative count goes the other way.
        Ok(if is_backward == (count < 0) {
            CursorMove::Forward(count.unsigned_abs())
        } else {
            CursorMove::Backward(count.unsigned_abs())
        })
    }

    /// Parses a number that can have a sign, if one follows.
    fn parse_signed(&mut self) -> Result<Option<i64>> {
        let is_negative = self.eat(&TokenKind::Minus);
        let has_sign = is_negative || self.eat(&TokenKind::Plus);
        match *self.peek_kind() {
            TokenKind::IntLit(n) => {
                self.advance();
                Ok(Some(if is_negative { -n } else { n }))
            }
            _ if has_sign => Err(SqlError::Parse("expected a number after the sign".into())),
            _ => Ok(None),
        }
    }

    /// Parses what follows the word `CLOSE`.
    pub(super) fn parse_close(&mut self) -> Result<Statement> {
        if self.at_word("ALL") && !self.tokens.get(self.pos).is_some_and(|t| t.is_quoted) {
            self.advance();
            return Ok(Statement::CloseCursor(None));
        }
        Ok(Statement::CloseCursor(Some(self.parse_cursor_name()?)))
    }

    /// Parses a name in which upper case only matters in quotes, since portals of the protocol
    /// have names of the same kind.
    fn parse_cursor_name(&mut self) -> Result<String> {
        let is_quoted = self.tokens.get(self.pos).is_some_and(|t| t.is_quoted);
        let name = self.expect_ident()?;
        if name.is_empty() {
            return Err(SqlError::Other {
                sqlstate: "34000",
                msg: "invalid cursor name: must not be empty".into(),
            });
        }
        Ok(if is_quoted {
            name
        } else {
            name.to_ascii_lowercase()
        })
    }
}
