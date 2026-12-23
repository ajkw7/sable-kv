use std::path::Path;

use sable_kv::{Engine, EngineOptions, EngineStats};

use crate::cancel::CancelHandle;
use crate::copy::{CopyIo, NoCopy, execute_copy};
use crate::cursor::{CursorOptions, Cursors};
use crate::error::{Result, SqlError};
use crate::exec::spill::{DEFAULT_WORK_MEM, clamp_work_mem};
use crate::exec::{QueryResult, changes_data, describe_statement, execute_statement, select_rows};
use crate::mvcc::{IsolationLevel, MvccStats, Transaction, TransactionManager, TxModes};
use crate::planner::params::infer_param_types;
use crate::sequence::SessionNumbers;
use crate::spool::{Limits, Space, Spool};
use crate::sql::ast::CursorMove;
use crate::sql::parser::DISCARD_SEQUENCES;
use crate::sql::{SelectStmt, Statement, parse_sql};
use crate::types::{DataType, SchemaColumn, Value};

/// PostgreSQL transaction status indicator byte returned in `ReadyForQuery`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TxStatus {
    /// Not in a transaction block (`'I'`).
    Idle,
    /// Inside an active transaction block (`'T'`).
    InTransaction,
    /// Inside a failed transaction block (`'E'`).
    Failed,
}

impl TxStatus {
    #[must_use]
    pub const fn as_pg_byte(self) -> u8 {
        match self {
            Self::Idle => b'I',
            Self::InTransaction => b'T',
            Self::Failed => b'E',
        }
    }
}

/// Thread-safe handle to a `sable-sql` database backed by `sable-kv` and MVCC.
#[derive(Clone)]
pub struct Database {
    tx_mgr: TransactionManager,
    /// For the rows of cursors, and for queries.
    space: Space,
    /// The `work_mem` that sessions start with, in bytes.
    work_mem: u64,
}

impl Database {
    /// Opens or creates a `sable-sql` database at `dir`.
    pub fn open(dir: impl AsRef<Path>, options: EngineOptions) -> Result<Self> {
        let engine = Engine::open(dir, options)?;
        Ok(Self::from_engine(engine))
    }

    /// Wraps an already-opened [`sable_kv::Engine`].
    #[must_use]
    pub fn from_engine(engine: Engine) -> Self {
        Self {
            space: Space::new(engine.dir(), Limits::default()),
            tx_mgr: TransactionManager::new(engine),
            work_mem: DEFAULT_WORK_MEM,
        }
    }

    /// Sets how many bytes each sort, join, `GROUP BY` and the like may take in memory before it
    /// goes on with temporary files, for new sessions that do not `SET work_mem` (default: 4 MiB).
    /// As in PostgreSQL, the least is 64 kB.
    #[must_use]
    pub fn with_work_mem(mut self, bytes: u64) -> Self {
        self.work_mem = clamp_work_mem(bytes);
        self
    }

    /// Opens a new SQL [`Session`] connected to this database.
    #[must_use]
    pub fn session(&self) -> Session {
        let defaults = TxModes {
            work_mem: self.work_mem,
            ..TxModes::default()
        };
        Session {
            tx_mgr: self.tx_mgr.clone(),
            active_tx: None,
            tx_failed: false,
            implicit: false,
            tx_used: false,
            defaults,
            initial_defaults: defaults,
            defaults_before_tx: None,
            cancel: CancelHandle::default(),
            cursors: Cursors::default(),
            space: self.space.for_session(),
            numbers: SessionNumbers::default(),
        }
    }

    /// Begins a low-level MVCC [`Transaction`].
    pub fn begin(&self, isolation: IsolationLevel) -> Result<Transaction> {
        let mut tx = self.tx_mgr.begin(isolation)?;
        tx.set_space(self.space.for_session());
        tx.set_session_defaults(TxModes {
            work_mem: self.work_mem,
            ..TxModes::default()
        });
        Ok(tx)
    }

    /// Commits a low-level MVCC [`Transaction`].
    pub fn commit(&self, tx: Transaction) -> Result<u64> {
        self.tx_mgr.commit(tx)
    }

    /// Rolls back a low-level MVCC [`Transaction`].
    pub fn rollback(&self, tx: Transaction) {
        self.tx_mgr.rollback(tx);
    }

    /// Convenience helper executing one or more SQL statements in a fresh session.
    pub fn execute(&self, sql: &str) -> Result<Vec<QueryResult>> {
        let mut session = self.session();
        session.execute(sql)
    }

    /// Returns live MVCC transaction telemetry.
    #[must_use]
    pub fn mvcc_stats(&self) -> MvccStats {
        self.tx_mgr.stats()
    }

    /// Returns live `sable-kv` storage engine statistics.
    #[must_use]
    pub fn storage_stats(&self) -> EngineStats {
        self.tx_mgr.engine().stats()
    }

    /// Returns a reference to the underlying [`sable_kv::Engine`].
    #[must_use]
    pub fn engine(&self) -> &Engine {
        self.tx_mgr.engine()
    }
}

/// Stateful SQL session managing auto-commit vs explicit transaction blocks,
/// failed-transaction state (`'E'`), and savepoints.
pub struct Session {
    tx_mgr: TransactionManager,
    active_tx: Option<Transaction>,
    tx_failed: bool,
    /// Whether `active_tx` only holds together statements that were sent together.
    implicit: bool,
    /// Whether `active_tx` has run a statement that sees or changes data.
    tx_used: bool,
    /// The modes of transactions that do not name theirs.
    defaults: TxModes,
    /// The value of `defaults` after a reset.
    initial_defaults: TxModes,
    /// The value of `defaults` to restore if `active_tx` is rolled back.
    defaults_before_tx: Option<TxModes>,
    cancel: CancelHandle,
    cursors: Cursors,
    space: Space,
    /// The numbers taken from sequences.
    numbers: SessionNumbers,
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Some(tx) = self.active_tx.take() {
            self.tx_mgr.rollback(tx);
        }
    }
}

impl Session {
    /// Returns the current [`TxStatus`] (`'I'`, `'T'`, or `'E'`).
    #[must_use]
    pub const fn tx_status(&self) -> TxStatus {
        if self.active_tx.is_some() {
            if self.tx_failed {
                TxStatus::Failed
            } else {
                TxStatus::InTransaction
            }
        } else {
            TxStatus::Idle
        }
    }

    /// Returns whether there is a transaction block, which more than the statements sent
    /// together belong to.
    pub(crate) const fn in_block(&self) -> bool {
        self.active_tx.is_some() && !self.implicit
    }

    /// Returns a handle with which another thread can stop the running statement.
    #[must_use]
    pub fn cancel_handle(&self) -> CancelHandle {
        self.cancel.clone()
    }

    fn begin_tx(&self, isolation: IsolationLevel) -> Result<Transaction> {
        let mut tx = self.tx_mgr.begin(isolation)?;
        tx.set_cancel_handle(self.cancel.clone());
        tx.set_read_only(self.defaults.read_only);
        tx.set_session_defaults(self.defaults);
        tx.set_session_numbers(self.numbers.clone());
        tx.set_space(self.space.clone());
        Ok(tx)
    }

    /// Parses and executes one or more semicolon-separated SQL statements. Outside of a
    /// transaction block they are one transaction: if one fails, those before it are undone.
    /// `BEGIN` makes that transaction a block; `COMMIT` and `ROLLBACK` end it.
    pub fn execute(&mut self, sql: &str) -> Result<Vec<QueryResult>> {
        let _running = self.cancel.start();
        let stmts = parse_sql(sql)?;
        let mut results = Vec::with_capacity(stmts.len());
        for (i, stmt) in stmts.iter().enumerate() {
            results.push(self.execute_in_batch(stmt, i + 1 == stmts.len(), &mut NoCopy)?);
        }
        Ok(results)
    }

    /// Executes one of the statements that were sent together. After an error the rest must not
    /// be executed.
    pub(crate) fn execute_in_batch(
        &mut self,
        stmt: &Statement,
        is_last: bool,
        io: &mut dyn CopyIo,
    ) -> Result<QueryResult> {
        if !is_last {
            self.begin_implicit(stmt)?;
        }
        let result = self.execute_with_io(stmt, &[], io);
        if self.implicit {
            if result.is_err() {
                self.abort_batch();
            } else if is_last {
                self.handle_commit()?;
            }
        }
        result
    }

    /// Begins a transaction for `stmt` and those sent with it, unless there is one.
    fn begin_implicit(&mut self, stmt: &Statement) -> Result<()> {
        if self.active_tx.is_none() && uses_data(stmt) {
            self.active_tx = Some(self.begin_tx(self.defaults.isolation)?);
            self.tx_used = false;
            self.implicit = true;
        }
        Ok(())
    }

    /// Executes a statement of a pipeline. Outside of a transaction block, the statements until
    /// [`Session::end_pipeline`] are one transaction.
    pub(crate) fn execute_in_pipeline(
        &mut self,
        stmt: &Statement,
        params: &[Value],
        io: &mut dyn CopyIo,
    ) -> Result<QueryResult> {
        self.begin_implicit(stmt)?;
        self.execute_with_io(stmt, params, io)
    }

    /// Like [`Session::execute_in_pipeline`] for a query whose rows are not sent at once.
    pub(crate) fn select_in_pipeline(
        &mut self,
        stmt: &Statement,
        query: &SelectStmt,
        params: &[Value],
    ) -> Result<(Vec<SchemaColumn>, Spool)> {
        self.begin_implicit(stmt)?;
        let _running = self.cancel.start();
        let tx = match &mut self.active_tx {
            Some(tx) if !self.tx_failed => tx,
            _ => return Err(SqlError::in_failed_tx()),
        };
        self.tx_used = true;
        let result = select_rows(query, tx, params, &self.space);
        self.tx_failed = result.is_err();
        result
    }

    /// Keeps rows that are not sent at once.
    pub(crate) fn keep_rows(&self, rows: Vec<Vec<Value>>) -> Result<Spool> {
        let mut rows = rows.into_iter();
        Spool::fill(&self.space, || Ok(rows.next()))
    }

    /// Commits the statements of a pipeline, unless they are in a transaction block.
    pub(crate) fn end_pipeline(&mut self) -> Result<()> {
        if self.implicit {
            self.handle_commit()?;
        }
        Ok(())
    }

    /// Returns whether [`Session::end_pipeline`] has changes to commit, which can fail.
    pub(crate) fn has_pipeline_changes(&self) -> bool {
        self.implicit && self.active_tx.as_ref().is_some_and(Transaction::has_writes)
    }

    /// Handles an error anywhere in a pipeline: undoes its statements, or fails the transaction
    /// block that they are in.
    pub(crate) fn fail_pipeline(&mut self) {
        self.abort_batch();
        self.tx_failed = self.active_tx.is_some();
    }

    /// Undoes the statements that were sent together, unless they are in a transaction block.
    pub(crate) fn abort_batch(&mut self) {
        if self.implicit {
            self.end_with_rollback();
        }
    }

    fn end_with_rollback(&mut self) {
        self.cursors.end_transaction(false);
        if let Some(tx) = self.active_tx.take() {
            self.tx_mgr.rollback(tx);
        }
        self.tx_failed = false;
        self.implicit = false;
        if let Some(defaults) = self.defaults_before_tx.take() {
            self.defaults = defaults;
        }
    }

    /// Sets the modes of transactions that do not name theirs and `work_mem`, also for later
    /// resets.
    pub(crate) fn set_initial_defaults(
        &mut self,
        isolation: Option<IsolationLevel>,
        read_only: Option<bool>,
        work_mem: Option<u64>,
    ) {
        self.initial_defaults = TxModes {
            isolation: isolation.unwrap_or(self.initial_defaults.isolation),
            read_only: read_only.unwrap_or(self.initial_defaults.read_only),
            work_mem: work_mem.unwrap_or(self.initial_defaults.work_mem),
        };
        self.defaults = self.initial_defaults;
    }

    /// Changes the defaults. The running transaction keeps its modes, but not its `work_mem`.
    fn change_defaults(&mut self, defaults: TxModes, tag: &str) -> QueryResult {
        if let Some(tx) = &mut self.active_tx {
            self.defaults_before_tx.get_or_insert(self.defaults);
            if defaults.work_mem != self.defaults.work_mem {
                tx.set_local_work_mem(None);
            }
            tx.set_session_defaults(defaults);
        }
        self.defaults = defaults;
        QueryResult::Command {
            tag: tag.into(),
            rows_affected: 0,
        }
    }

    /// Executes a single parsed [`Statement`] with optional positional parameters (`$1..$N`).
    pub fn execute_stmt(&mut self, stmt: &Statement, params: &[Value]) -> Result<QueryResult> {
        self.execute_with_io(stmt, params, &mut NoCopy)
    }

    /// Like [`Session::execute_stmt`], for a client that can take part in a `COPY`.
    fn execute_with_io(
        &mut self,
        stmt: &Statement,
        params: &[Value],
        io: &mut dyn CopyIo,
    ) -> Result<QueryResult> {
        let _running = self.cancel.start();
        // When inside a failed transaction block, only ROLLBACK / ROLLBACK TO SAVEPOINT are accepted.
        if self.tx_failed {
            return match stmt {
                Statement::Rollback => self.handle_rollback(),
                Statement::RollbackTo(name) => self.handle_rollback_to(name),
                Statement::Commit => {
                    let _ = self.handle_rollback();
                    Ok(QueryResult::Command {
                        tag: "ROLLBACK".into(),
                        rows_affected: 0,
                    })
                }
                _ => Err(SqlError::in_failed_tx()),
            };
        }

        match stmt {
            Statement::Begin {
                isolation,
                read_only,
            } => self.handle_begin(*isolation, *read_only),
            Statement::SetTransaction {
                isolation,
                read_only,
            } => self.handle_set_transaction(*isolation, *read_only),
            Statement::SetDefaults {
                isolation,
                read_only,
                work_mem,
            } => {
                let defaults = TxModes {
                    isolation: isolation.unwrap_or(self.defaults.isolation),
                    read_only: read_only.unwrap_or(self.defaults.read_only),
                    work_mem: work_mem.unwrap_or(self.defaults.work_mem),
                };
                Ok(self.change_defaults(defaults, "SET"))
            }
            // As in PostgreSQL, it has no effect outside of a transaction block.
            Statement::SetLocalWorkMem(bytes) => {
                if !self.implicit
                    && let Some(tx) = &mut self.active_tx
                {
                    tx.set_local_work_mem(Some(bytes.unwrap_or(self.initial_defaults.work_mem)));
                }
                Ok(QueryResult::Command {
                    tag: "SET".into(),
                    rows_affected: 0,
                })
            }
            Statement::ResetDefaults {
                isolation,
                read_only,
                work_mem,
                tag,
            } => {
                let mut defaults = self.defaults;
                if *isolation {
                    defaults.isolation = self.initial_defaults.isolation;
                }
                if *read_only {
                    defaults.read_only = self.initial_defaults.read_only;
                }
                if *work_mem {
                    defaults.work_mem = self.initial_defaults.work_mem;
                }
                Ok(self.change_defaults(defaults, tag))
            }
            Statement::DiscardAll => {
                self.cursors.close_all();
                self.numbers.clear();
                Ok(self.change_defaults(self.initial_defaults, "DISCARD ALL"))
            }
            Statement::Nothing(DISCARD_SEQUENCES) => {
                self.numbers.clear();
                Ok(QueryResult::Command {
                    tag: DISCARD_SEQUENCES.into(),
                    rows_affected: 0,
                })
            }
            Statement::Commit => self.handle_commit(),
            Statement::Rollback => self.handle_rollback(),
            Statement::Savepoint(name) => self.handle_savepoint(name),
            Statement::RollbackTo(name) => self.handle_rollback_to(name),
            Statement::ReleaseSavepoint(name) => self.handle_release_savepoint(name),
            Statement::DeclareCursor {
                name,
                scroll,
                hold,
                query,
            } => self.execute_cursor_command(|session| {
                session.declare_cursor(name, *scroll == Some(false), *hold, query, params)
            }),
            Statement::FetchCursor { name, to, is_move } => {
                self.execute_cursor_command(|s| s.fetch_cursor(name, *to, *is_move))
            }
            Statement::CloseCursor(name) => {
                self.execute_cursor_command(|session| session.close_cursor(name.as_deref()))
            }
            _ => {
                if let Some(ref mut tx) = self.active_tx {
                    self.tx_used |= uses_data(stmt);
                    let result = execute_allowed(stmt, tx, params, io);
                    self.tx_failed = result.is_err();
                    result
                } else {
                    let mut tx = self.begin_tx(self.defaults.isolation)?;
                    match execute_allowed(stmt, &mut tx, params, io) {
                        Ok(res) => {
                            self.tx_mgr.commit(tx)?;
                            Ok(res)
                        }
                        Err(e) => {
                            self.tx_mgr.rollback(tx);
                            Err(e)
                        }
                    }
                }
            }
        }
    }

    /// Describes the output columns of `stmt` without executing it (returns `None` for non-row commands).
    pub fn describe_stmt(&mut self, stmt: &Statement) -> Result<Option<Vec<SchemaColumn>>> {
        self.describe_stmt_with_params(stmt, &[])
    }

    /// Like [`Session::describe_stmt`], for a statement with positional parameters. Only the
    /// types of `params` matter, not their values.
    pub fn describe_stmt_with_params(
        &mut self,
        stmt: &Statement,
        params: &[Value],
    ) -> Result<Option<Vec<SchemaColumn>>> {
        if let Statement::FetchCursor {
            name,
            is_move: false,
            ..
        } = stmt
        {
            return self.cursor_columns(name).map(Some);
        }
        self.inspect(|tx| describe_statement(stmt, tx, params))
    }

    /// Determines the types of the positional parameters of `stmt`. `declared` holds those
    /// already chosen, with [`DataType::Null`] for the ones to infer.
    pub fn param_types(
        &mut self,
        stmt: &Statement,
        declared: &[DataType],
    ) -> Result<Vec<DataType>> {
        self.inspect(|tx| infer_param_types(stmt, tx, declared))
    }

    /// Runs a read-only `f` in the active transaction, or else in a temporary one.
    fn inspect<T>(&mut self, f: impl FnOnce(&mut Transaction) -> Result<T>) -> Result<T> {
        if let Some(ref mut tx) = self.active_tx {
            f(tx)
        } else {
            let mut tx = self.begin_tx(self.defaults.isolation)?;
            let res = f(&mut tx);
            self.tx_mgr.rollback(tx);
            res
        }
    }

    fn execute_cursor_command(
        &mut self,
        command: impl FnOnce(&mut Self) -> Result<QueryResult>,
    ) -> Result<QueryResult> {
        let result = command(self);
        if self.active_tx.is_some() && !self.implicit {
            self.tx_failed = result.is_err();
        }
        result
    }

    /// Computes all rows at once, so that later changes in the transaction do not show.
    fn declare_cursor(
        &mut self,
        name: &str,
        forward_only: bool,
        hold: bool,
        query: &SelectStmt,
        params: &[Value],
    ) -> Result<QueryResult> {
        if !hold && (self.active_tx.is_none() || self.implicit) {
            return Err(SqlError::no_active_tx(
                "DECLARE CURSOR can only be used in transaction blocks",
            ));
        }
        self.cursors.check_new(name)?;
        let ((columns, rows), savepoint_depth) = if let Some(tx) = &mut self.active_tx {
            self.tx_used = true;
            let result = select_rows(query, tx, params, &self.space)?;
            (result, tx.savepoint_depth())
        } else {
            let mut tx = self.begin_tx(self.defaults.isolation)?;
            match select_rows(query, &mut tx, params, &self.space) {
                Ok(result) => {
                    self.tx_mgr.commit(tx)?;
                    (result, 0)
                }
                Err(e) => {
                    self.tx_mgr.rollback(tx);
                    return Err(e);
                }
            }
        };
        let options = CursorOptions {
            forward_only,
            hold,
            savepoint_depth,
        };
        self.cursors.declare(name, columns, rows, options);
        if self.active_tx.is_none() {
            self.cursors.end_transaction(true);
        }
        Ok(QueryResult::Command {
            tag: "DECLARE CURSOR".into(),
            rows_affected: 0,
        })
    }

    fn fetch_cursor(&mut self, name: &str, to: CursorMove, is_move: bool) -> Result<QueryResult> {
        (self.cursors.get_mut(name)?).run(to, is_move, &self.cancel)
    }

    pub(crate) fn close_cursor(&mut self, name: Option<&str>) -> Result<QueryResult> {
        let tag = if let Some(name) = name {
            self.cursors.close(name)?;
            "CLOSE CURSOR"
        } else {
            self.cursors.close_all();
            "CLOSE CURSOR ALL"
        };
        Ok(QueryResult::Command {
            tag: tag.into(),
            rows_affected: 0,
        })
    }

    /// Returns how many savepoints the current transaction has.
    pub(crate) fn savepoint_depth(&self) -> usize {
        self.active_tx
            .as_ref()
            .map_or(0, Transaction::savepoint_depth)
    }

    /// Returns the columns of an open cursor.
    pub(crate) fn cursor_columns(&self, name: &str) -> Result<Vec<SchemaColumn>> {
        Ok(self.cursors.get(name)?.columns().to_vec())
    }

    fn handle_begin(
        &mut self,
        isolation: Option<IsolationLevel>,
        read_only: Option<bool>,
    ) -> Result<QueryResult> {
        match &mut self.active_tx {
            Some(_) if !self.implicit => {
                return Err(SqlError::active_tx(
                    "there is already a transaction in progress",
                ));
            }
            // The statements before this one become part of the block.
            Some(tx) => {
                if isolation.is_some_and(|level| level != tx.isolation()) {
                    return Err(SqlError::active_tx(
                        "the isolation level must be set before any query",
                    ));
                }
                tx.set_read_only(read_only.unwrap_or(tx.is_read_only()));
                self.implicit = false;
            }
            None => {
                let mut tx = self.begin_tx(isolation.unwrap_or(self.defaults.isolation))?;
                tx.set_read_only(read_only.unwrap_or(self.defaults.read_only));
                self.active_tx = Some(tx);
                self.tx_used = false;
            }
        }
        self.tx_failed = false;
        Ok(QueryResult::Command {
            tag: "BEGIN".into(),
            rows_affected: 0,
        })
    }

    /// Without a transaction this has no effect, as in PostgreSQL.
    fn handle_set_transaction(
        &mut self,
        isolation: Option<IsolationLevel>,
        read_only: Option<bool>,
    ) -> Result<QueryResult> {
        if self.active_tx.is_some() && !self.implicit {
            if self.tx_used && (isolation.is_some() || read_only == Some(false)) {
                self.tx_failed = true;
                return Err(SqlError::active_tx(
                    "SET TRANSACTION must be called before any query",
                ));
            }
            if isolation.is_some()
                && let Some(unused) = self.active_tx.take()
            {
                let mut tx = self.begin_tx(isolation.unwrap_or(self.defaults.isolation))?;
                tx.set_read_only(unused.is_read_only());
                tx.set_local_work_mem(unused.local_work_mem());
                self.tx_mgr.rollback(unused);
                self.active_tx = Some(tx);
            }
            if let (Some(tx), Some(read_only)) = (&mut self.active_tx, read_only) {
                tx.set_read_only(read_only);
            }
        }
        Ok(QueryResult::Command {
            tag: "SET".into(),
            rows_affected: 0,
        })
    }

    fn handle_commit(&mut self) -> Result<QueryResult> {
        let tx = self
            .active_tx
            .take()
            .ok_or_else(|| SqlError::no_active_tx("there is no transaction in progress"))?;
        self.tx_failed = false;
        self.implicit = false;
        let defaults = self.defaults_before_tx.take();
        let committed = self.tx_mgr.commit(tx);
        self.cursors.end_transaction(committed.is_ok());
        if let Err(e) = committed {
            self.defaults = defaults.unwrap_or(self.defaults);
            return Err(e);
        }
        Ok(QueryResult::Command {
            tag: "COMMIT".into(),
            rows_affected: 0,
        })
    }

    fn handle_rollback(&mut self) -> Result<QueryResult> {
        self.end_with_rollback();
        Ok(QueryResult::Command {
            tag: "ROLLBACK".into(),
            rows_affected: 0,
        })
    }

    fn handle_savepoint(&mut self, name: &str) -> Result<QueryResult> {
        let block = self.active_tx.as_mut().filter(|_| !self.implicit);
        let tx = block.ok_or_else(|| {
            SqlError::no_active_tx("SAVEPOINT can only be used in transaction blocks")
        })?;
        tx.savepoint(name.to_string());
        self.tx_used = true;
        Ok(QueryResult::Command {
            tag: "SAVEPOINT".into(),
            rows_affected: 0,
        })
    }

    fn handle_rollback_to(&mut self, name: &str) -> Result<QueryResult> {
        let block = self.active_tx.as_mut().filter(|_| !self.implicit);
        let tx = block.ok_or_else(|| {
            SqlError::no_active_tx("ROLLBACK TO SAVEPOINT can only be used in transaction blocks")
        })?;
        tx.rollback_to_savepoint(name)?;
        // The savepoint itself stays, and so do the cursors from before it.
        let depth = tx.savepoint_depth();
        self.cursors.roll_back_to(depth);
        self.tx_failed = false;
        Ok(QueryResult::Command {
            tag: "ROLLBACK".into(),
            rows_affected: 0,
        })
    }

    fn handle_release_savepoint(&mut self, name: &str) -> Result<QueryResult> {
        let block = self.active_tx.as_mut().filter(|_| !self.implicit);
        let tx = block.ok_or_else(|| {
            SqlError::no_active_tx("RELEASE SAVEPOINT can only be used in transaction blocks")
        })?;
        tx.release_savepoint(name)?;
        let depth = tx.savepoint_depth();
        self.cursors.release_to(depth);
        Ok(QueryResult::Command {
            tag: "RELEASE".into(),
            rows_affected: 0,
        })
    }
}

/// Returns whether `stmt` sees or changes data, as opposed to controlling the session.
const fn uses_data(stmt: &Statement) -> bool {
    !matches!(
        stmt,
        Statement::Begin { .. }
            | Statement::SetTransaction { .. }
            | Statement::SetDefaults { .. }
            | Statement::SetLocalWorkMem(_)
            | Statement::ResetDefaults { .. }
            | Statement::DiscardAll
            | Statement::Commit
            | Statement::Rollback
            | Statement::Savepoint(_)
            | Statement::RollbackTo(_)
            | Statement::ReleaseSavepoint(_)
            | Statement::ShowParam(_)
            | Statement::SetParam { .. }
            | Statement::Deallocate(_)
            | Statement::FetchCursor { .. }
            | Statement::CloseCursor(_)
            | Statement::Nothing(_)
    )
}

/// Executes `stmt`, unless it changes data in a read-only transaction.
fn execute_allowed(
    stmt: &Statement,
    tx: &mut Transaction,
    params: &[Value],
    io: &mut dyn CopyIo,
) -> Result<QueryResult> {
    if tx.is_read_only() && changes_data(stmt) {
        return Err(SqlError::read_only_tx());
    }
    match stmt {
        Statement::Copy(copy) => execute_copy(copy, tx, params, io),
        _ => execute_statement(stmt, tx, params),
    }
}
