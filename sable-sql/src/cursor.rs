//! Cursors: rows of a query that are computed at once, and a position among them.

use std::collections::HashMap;

use crate::cancel::CancelHandle;
use crate::error::{Result, SqlError};
use crate::exec::QueryResult;
use crate::spool::Spool;
use crate::sql::ast::CursorMove;
use crate::types::{SchemaColumn, Value};

pub(crate) struct Cursor {
    columns: Vec<SchemaColumn>,
    rows: Spool,
    /// The number of the current row from 1, or 0 before the first and one more than there are
    /// rows after the last.
    position: usize,
    /// Whether it cannot go back.
    forward_only: bool,
    /// How many savepoints there were when it was declared, or `None` if that transaction is
    /// over.
    savepoint_depth: Option<usize>,
    /// Whether it is `WITH HOLD`, so that it stays after its transaction.
    hold: bool,
}

/// The cursors of a session.
#[derive(Default)]
pub(crate) struct Cursors {
    /// By name, in which case matters.
    by_name: HashMap<String, Cursor>,
}

/// How a cursor is declared.
#[derive(Clone, Copy)]
pub(crate) struct CursorOptions {
    pub forward_only: bool,
    pub hold: bool,
    pub savepoint_depth: usize,
}

impl Cursors {
    /// Fails if there is a cursor with this name.
    pub(crate) fn check_new(&self, name: &str) -> Result<()> {
        if self.by_name.contains_key(name) {
            return Err(SqlError::Other {
                sqlstate: "42P03",
                msg: format!("cursor \"{name}\" already exists"),
            });
        }
        Ok(())
    }

    pub(crate) fn declare(
        &mut self,
        name: &str,
        columns: Vec<SchemaColumn>,
        rows: Spool,
        options: CursorOptions,
    ) {
        let cursor = Cursor {
            columns,
            rows,
            position: 0,
            forward_only: options.forward_only,
            savepoint_depth: Some(options.savepoint_depth),
            hold: options.hold,
        };
        self.by_name.insert(name.into(), cursor);
    }

    pub(crate) fn get(&self, name: &str) -> Result<&Cursor> {
        self.by_name.get(name).ok_or_else(|| undefined(name))
    }

    pub(crate) fn get_mut(&mut self, name: &str) -> Result<&mut Cursor> {
        self.by_name.get_mut(name).ok_or_else(|| undefined(name))
    }

    pub(crate) fn close(&mut self, name: &str) -> Result<()> {
        let closed = self.by_name.remove(name);
        closed.map(drop).ok_or_else(|| undefined(name))
    }

    pub(crate) fn close_all(&mut self) {
        self.by_name.clear();
    }

    /// Closes the cursors that end with their transaction, or all of it if that is undone.
    pub(crate) fn end_transaction(&mut self, committed: bool) {
        self.by_name
            .retain(|_, c| c.savepoint_depth.is_none() || (committed && c.hold));
        for cursor in self.by_name.values_mut() {
            cursor.savepoint_depth = None;
        }
    }

    /// Closes the cursors declared since there were `depth` savepoints.
    pub(crate) fn roll_back_to(&mut self, depth: usize) {
        self.by_name
            .retain(|_, c| c.savepoint_depth.is_none_or(|d| d < depth));
    }

    /// Makes the cursors declared since a savepoint belong to what is around it.
    pub(crate) fn release_to(&mut self, depth: usize) {
        for cursor in self.by_name.values_mut() {
            cursor.savepoint_depth = cursor.savepoint_depth.map(|d| d.min(depth));
        }
    }
}

fn undefined(name: &str) -> SqlError {
    SqlError::Other {
        sqlstate: "34000",
        msg: format!("cursor \"{name}\" does not exist"),
    }
}

fn forward_only() -> SqlError {
    SqlError::Other {
        sqlstate: "55000",
        msg: "cursor can only scan forward, declare it with SCROLL to go back".into(),
    }
}

impl Cursor {
    /// Makes the rows of a portal, which cannot go back in PostgreSQL either.
    pub(crate) const fn forward_only(columns: Vec<SchemaColumn>, rows: Spool) -> Self {
        Self {
            columns,
            rows,
            position: 0,
            forward_only: true,
            savepoint_depth: None,
            hold: false,
        }
    }

    /// Executes `FETCH` or `MOVE`.
    pub(crate) fn run(
        &mut self,
        to: CursorMove,
        is_move: bool,
        cancel: &CancelHandle,
    ) -> Result<QueryResult> {
        let (count, rows) = self.fetch(to, is_move, cancel)?;
        if is_move {
            return Ok(QueryResult::Command {
                tag: format!("MOVE {count}"),
                rows_affected: count as u64,
            });
        }
        Ok(QueryResult::Returning {
            tag: format!("FETCH {count}"),
            rows_affected: count as u64,
            columns: self.columns.clone(),
            rows,
        })
    }

    pub(crate) fn columns(&self) -> &[SchemaColumn] {
        &self.columns
    }

    /// Moves the cursor and returns the rows on the way, or only how many there are if
    /// `is_move`. The position afterwards is that of PostgreSQL: on the last row returned, or
    /// before the first or after the last row if there were not enough. After an error it is
    /// where it was.
    pub(crate) fn fetch(
        &mut self,
        to: CursorMove,
        is_move: bool,
        cancel: &CancelHandle,
    ) -> Result<(usize, Vec<Vec<Value>>)> {
        let (from, end) = (self.position, self.rows.len() + 1);
        let on_row = (1..end).contains(&from);
        let count = |n: u64| usize::try_from(n).unwrap_or(usize::MAX);
        // Whether it goes back, where it ends, and whether it returns only that row.
        let (is_back, target, is_single) = match to {
            // The current row again.
            CursorMove::Forward(0) | CursorMove::Backward(0) | CursorMove::Relative(0) => {
                let goes_back = on_row || matches!(to, CursorMove::Backward(_));
                if self.forward_only && goes_back && !is_move {
                    return Err(forward_only());
                }
                (false, from, true)
            }
            CursorMove::Forward(n) => (false, from.saturating_add(count(n)), false),
            CursorMove::ForwardAll => (false, end, false),
            CursorMove::Backward(n) => (true, from.saturating_sub(count(n)), false),
            // `MOVE` only has to go back if the cursor is not at the start.
            CursorMove::BackwardAll => (from > 0 || !is_move, 0, false),
            CursorMove::Relative(n) => {
                let distance = count(n.unsigned_abs());
                let target = if n < 0 {
                    from.saturating_sub(distance)
                } else {
                    from.saturating_add(distance)
                };
                (n < 0, target, true)
            }
            // At the start there is nothing to go back over.
            CursorMove::Absolute(0) => (from > 0, 0, true),
            CursorMove::Absolute(n) if n > 0 => {
                let target = count(n.unsigned_abs());
                (from > 0 && target <= from, target, true)
            }
            CursorMove::Absolute(n) => (true, end.saturating_sub(count(n.unsigned_abs())), true),
        };
        if is_back && self.forward_only {
            return Err(forward_only());
        }
        let position = target.min(end);

        let numbers = if is_single {
            position..position + 1
        } else if target >= from {
            from + 1..position + 1
        } else {
            position..from
        };
        let numbers = numbers.start.max(1)..numbers.end.min(end);
        if is_move {
            self.position = position;
            return Ok((numbers.len(), Vec::new()));
        }
        let numbers = numbers.start - 1..numbers.end.max(numbers.start) - 1;
        let mut rows = self.rows.read(numbers, self.forward_only, cancel)?;
        self.position = position;
        if !is_single && target < from {
            rows.reverse();
        }
        Ok((rows.len(), rows))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// Compares each step with a plain model of the rules in PostgreSQL's `DoPortalRunFetch`.
    #[test]
    fn positions_follow_the_rules_of_postgresql() {
        struct Model {
            size: i64,
            /// From 0 to `size + 1`.
            position: i64,
        }
        impl Model {
            /// Moves one row at a time until `count` were found.
            fn run(&mut self, step: i64, count: i64) -> Vec<i64> {
                let mut found = Vec::new();
                while (found.len() as i64) < count {
                    self.position = (self.position + step).clamp(0, self.size + 1);
                    if !(1..=self.size).contains(&self.position) {
                        break;
                    }
                    found.push(self.position);
                }
                found
            }
            fn fetch(&mut self, to: CursorMove) -> Vec<i64> {
                let back_and_forth = |model: &mut Self, step: i64, n: i64| {
                    model.run(step, n - 1);
                    model.run(step, 1)
                };
                match to {
                    CursorMove::Forward(0) | CursorMove::Backward(0) | CursorMove::Relative(0) => {
                        let on_row = (1..=self.size).contains(&self.position);
                        on_row.then_some(self.position).into_iter().collect()
                    }
                    CursorMove::Forward(n) => self.run(1, n as i64),
                    CursorMove::Backward(n) => self.run(-1, n as i64),
                    CursorMove::ForwardAll => self.run(1, i64::MAX),
                    CursorMove::BackwardAll => self.run(-1, i64::MAX),
                    CursorMove::Relative(n) => back_and_forth(self, n.signum(), n.abs()),
                    CursorMove::Absolute(0) => {
                        self.position = 0;
                        Vec::new()
                    }
                    CursorMove::Absolute(n) => {
                        self.position = if n > 0 { 0 } else { self.size + 1 };
                        back_and_forth(self, n.signum(), n.abs())
                    }
                }
            }
        }

        let mut moves = vec![CursorMove::ForwardAll, CursorMove::BackwardAll];
        for n in 0..=5u64 {
            moves.extend([CursorMove::Forward(n), CursorMove::Backward(n)]);
            for n in [n as i64, -(n as i64)] {
                moves.extend([CursorMove::Relative(n), CursorMove::Absolute(n)]);
            }
        }
        let cancel = CancelHandle::default();
        for size in 0..=3usize {
            for start in 0..=size + 1 {
                for to in &moves {
                    let new = |forward_only| Cursor {
                        columns: Vec::new(),
                        rows: Spool::in_memory(
                            (1..=size as i64).map(|n| vec![Value::Int64(n)]).collect(),
                        ),
                        position: start,
                        forward_only,
                        savepoint_depth: None,
                        hold: false,
                    };
                    let mut model = Model {
                        size: size as i64,
                        position: start as i64,
                    };
                    let expected: Vec<_> = (model.fetch(*to).into_iter())
                        .map(|n| vec![Value::Int64(n)])
                        .collect();
                    let context = format!("{to:?} from {start} of {size}");
                    for is_move in [false, true] {
                        for forward_only in [false, true] {
                            let mut cursor = new(forward_only);
                            let Ok((count, rows)) = cursor.fetch(*to, is_move, &cancel) else {
                                assert!(forward_only, "{context}");
                                assert_eq!(cursor.position, start, "{context}");
                                continue;
                            };
                            assert_eq!(count, expected.len(), "{context}");
                            if !is_move {
                                assert_eq!(rows, expected, "{context}");
                            }
                            assert_eq!(cursor.position as i64, model.position, "{context}");
                            assert!(!forward_only || cursor.position >= start, "{context}");
                        }
                    }
                }
            }
        }
    }
}
