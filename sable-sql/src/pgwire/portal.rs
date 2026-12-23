//! Portals of the extended protocol, and SQL statements that use them as cursors.

use std::collections::HashMap;

use super::{WireError, WireResult};
use crate::copy::NoCopy;
use crate::cursor::Cursor;
use crate::db::{Session, TxStatus};
use crate::exec::QueryResult;
use crate::spool::Spool;
use crate::sql::Statement;
use crate::sql::ast::CursorMove;
use crate::types::{SchemaColumn, Value};

/// By name, in which case matters.
pub(super) type Portals = HashMap<String, Portal>;

pub(super) enum PortalRun {
    /// Rows that are sent in parts if `Execute` limits their number.
    Rows {
        cursor: Box<Cursor>,
        /// `None` for `SELECT`, whose tag has the number of rows sent.
        tag: Option<String>,
    },
    /// The statement returns no rows.
    Done,
}

pub(super) struct Portal {
    pub stmt: Option<Statement>,
    pub params: Vec<Value>,
    /// Typed stand-ins for `params`, so that a NULL does not change the described types.
    pub sample_params: Vec<Value>,
    /// Result format codes from `Bind`: none (all text), one for all columns, or one each.
    pub result_formats: Vec<i16>,
    /// The result, once the portal has been executed.
    pub run: Option<PortalRun>,
    /// Described columns, which fix the types of binary results.
    pub columns: Option<Vec<SchemaColumn>>,
    /// How many savepoints there were at `Bind`.
    pub savepoint_depth: usize,
}

impl Portal {
    /// Keeps the rows of its statement, or returns the tag if there are none. They stay in
    /// memory if `sends_all`, since all of them are sent now.
    pub(super) fn start(
        &mut self,
        result: QueryResult,
        sends_all: bool,
        session: &Session,
    ) -> WireResult<Option<String>> {
        let (columns, rows, tag) = match result {
            QueryResult::Rows { columns, rows } => (columns, rows, None),
            QueryResult::Returning {
                tag, columns, rows, ..
            } => (columns, rows, Some(tag)),
            QueryResult::Command { tag, .. } => {
                self.run = Some(PortalRun::Done);
                return Ok(Some(tag));
            }
        };
        let rows = match sends_all {
            true => Spool::in_memory(rows),
            false => session.keep_rows(rows)?,
        };
        self.keep(columns, rows, tag);
        Ok(None)
    }

    fn keep(&mut self, columns: Vec<SchemaColumn>, rows: Spool, tag: Option<String>) {
        let columns = self.columns.clone().unwrap_or(columns);
        self.run = Some(PortalRun::Rows {
            cursor: Box::new(Cursor::forward_only(columns, rows)),
            tag,
        });
    }

    /// Executes its statement if that is a query, without all rows in memory. Returns whether it
    /// is one.
    pub(super) fn start_query(&mut self, session: &mut Session) -> WireResult<bool> {
        let Some(stmt @ Statement::Select(query)) = &self.stmt else {
            return Ok(false);
        };
        let (columns, rows) = session.select_in_pipeline(stmt, query, &self.params)?;
        self.keep(columns, rows, None);
        Ok(true)
    }

    /// Does the same as `FETCH` or `MOVE` for a cursor, after executing the statement if this
    /// is the first time. One that returns no rows is not executed.
    fn fetch(
        &mut self,
        name: &str,
        to: CursorMove,
        is_move: bool,
        session: &mut Session,
    ) -> WireResult<QueryResult> {
        if self.run.is_none()
            && let Some(stmt) = &self.stmt
        {
            if matches!(stmt, Statement::FetchCursor { .. }) {
                return Err(unexecuted_fetch(name));
            }
            if session
                .describe_stmt_with_params(stmt, &self.sample_params)?
                .is_none()
            {
                return Err(cannot_run(name));
            }
            if !self.start_query(session)?
                && let Some(stmt) = &self.stmt
            {
                let result = session.execute_in_pipeline(stmt, &self.params, &mut NoCopy)?;
                self.start(result, false, session)?;
            }
        }
        match &mut self.run {
            Some(PortalRun::Rows { cursor, .. }) => {
                Ok(cursor.run(to, is_move, &session.cancel_handle())?)
            }
            _ => Err(cannot_run(name)),
        }
    }
}

fn cannot_run(name: &str) -> WireError {
    WireError::new("55000", format!("portal \"{name}\" cannot be run"))
}

/// Portals could otherwise fetch from each other in long chains.
fn unexecuted_fetch(name: &str) -> WireError {
    let msg = format!("portal \"{name}\" is itself a FETCH that has not been executed");
    WireError::new("0A000", msg)
}

pub(super) fn already_exists(name: &str) -> WireError {
    WireError::new("42P03", format!("cursor \"{name}\" already exists"))
}

/// Executes `stmt` if it uses a portal as a cursor. Otherwise the session has to execute it.
/// `running` is the name of the portal that `stmt` is in, which is not among `portals`.
pub(super) fn execute_on_portals(
    stmt: &Statement,
    portals: &mut Portals,
    running: Option<&str>,
    session: &mut Session,
) -> Option<WireResult<QueryResult>> {
    if session.tx_status() == TxStatus::Failed {
        return None;
    }
    match stmt {
        Statement::DeclareCursor { name, hold, .. } => {
            let is_taken = running == Some(name) || portals.contains_key(name);
            // Without a transaction block, that is the error.
            (is_taken && (*hold || session.in_block())).then(|| Err(already_exists(name)))
        }
        Statement::FetchCursor { name, .. } if running == Some(name) => Some(Err(cannot_run(name))),
        Statement::FetchCursor { name, to, is_move } => {
            let portal = portals.get_mut(name)?;
            Some(portal.fetch(name, *to, *is_move, session))
        }
        Statement::CloseCursor(Some(name)) if running == Some(name) => {
            let msg = format!("cannot drop active portal \"{name}\"");
            Some(Err(WireError::new("55000", msg)))
        }
        Statement::CloseCursor(Some(name)) => portals.remove(name).map(|_| {
            Ok(QueryResult::Command {
                tag: "CLOSE CURSOR".into(),
                rows_affected: 0,
            })
        }),
        // The session closes the cursors too.
        Statement::CloseCursor(None) | Statement::DiscardAll => {
            portals.clear();
            None
        }
        _ => None,
    }
}

/// Drops the portals that end with `stmt`, which has been executed: all at the end of a
/// transaction, and those opened since the savepoint of a `ROLLBACK TO`.
pub(super) fn end_portals_after(stmt: &Statement, portals: &mut Portals, session: &Session) {
    let depth = session.savepoint_depth();
    match stmt {
        Statement::Commit | Statement::Rollback => portals.clear(),
        // The savepoint itself stays.
        Statement::RollbackTo(_) => portals.retain(|_, p| p.savepoint_depth < depth),
        // What was opened since then belongs to what is around the savepoint.
        Statement::ReleaseSavepoint(_) => {
            for portal in portals.values_mut() {
                portal.savepoint_depth = portal.savepoint_depth.min(depth);
            }
        }
        _ => {}
    }
}

/// Like [`Session::describe_stmt_with_params`], also for `FETCH` from a portal.
pub(super) fn describe_columns(
    stmt: &Statement,
    params: &[Value],
    portals: &Portals,
    session: &mut Session,
) -> WireResult<Option<Vec<SchemaColumn>>> {
    if let Statement::FetchCursor {
        name,
        is_move: false,
        ..
    } = stmt
        && let Some(portal) = portals.get(name)
    {
        return match (&portal.run, &portal.columns, &portal.stmt) {
            (Some(PortalRun::Rows { cursor, .. }), _, _) => Ok(Some(cursor.columns().to_vec())),
            (_, Some(columns), _) => Ok(Some(columns.clone())),
            (_, _, Some(Statement::FetchCursor { .. })) => Err(unexecuted_fetch(name)),
            (_, _, Some(stmt)) => {
                Ok(session.describe_stmt_with_params(stmt, &portal.sample_params)?)
            }
            _ => Ok(None),
        };
    }
    Ok(session.describe_stmt_with_params(stmt, params)?)
}
