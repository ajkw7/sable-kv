use std::path::Path;

use sable_kv::{Engine, EngineOptions, EngineStats};

use crate::error::{Result, SqlError};
use crate::exec::{QueryResult, describe_select, execute_statement};
use crate::mvcc::{IsolationLevel, MvccStats, Transaction, TransactionManager};
use crate::sql::{Statement, parse_sql};
use crate::types::{SchemaColumn, Value};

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
            tx_mgr: TransactionManager::new(engine),
        }
    }

    /// Opens a new SQL [`Session`] connected to this database.
    #[must_use]
    pub fn session(&self) -> Session {
        Session {
            tx_mgr: self.tx_mgr.clone(),
            active_tx: None,
            tx_failed: false,
            default_isolation: IsolationLevel::SnapshotIsolation,
        }
    }

    /// Begins a low-level MVCC [`Transaction`].
    pub fn begin(&self, isolation: IsolationLevel) -> Result<Transaction> {
        self.tx_mgr.begin(isolation)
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
    default_isolation: IsolationLevel,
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

    /// Parses and executes one or more semicolon-separated SQL statements.
    pub fn execute(&mut self, sql: &str) -> Result<Vec<QueryResult>> {
        let stmts = parse_sql(sql)?;
        let mut results = Vec::with_capacity(stmts.len());
        for stmt in &stmts {
            results.push(self.execute_stmt(stmt, &[])?);
        }
        Ok(results)
    }

    /// Executes a single parsed [`Statement`] with optional positional parameters (`$1..$N`).
    pub fn execute_stmt(&mut self, stmt: &Statement, params: &[Value]) -> Result<QueryResult> {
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
            Statement::Begin { isolation } => self.handle_begin(*isolation),
            Statement::Commit => self.handle_commit(),
            Statement::Rollback => self.handle_rollback(),
            Statement::Savepoint(name) => self.handle_savepoint(name),
            Statement::RollbackTo(name) => self.handle_rollback_to(name),
            Statement::ReleaseSavepoint(name) => self.handle_release_savepoint(name),
            _ => {
                if let Some(ref mut tx) = self.active_tx {
                    match execute_statement(stmt, tx, params) {
                        Ok(res) => Ok(res),
                        Err(e) => {
                            self.tx_failed = true;
                            Err(e)
                        }
                    }
                } else {
                    let mut tx = self.tx_mgr.begin(self.default_isolation)?;
                    match execute_statement(stmt, &mut tx, params) {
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
        let Statement::Select(sel) = stmt else {
            return Ok(None);
        };
        if let Some(ref mut tx) = self.active_tx {
            describe_select(sel, tx).map(Some)
        } else {
            let mut tx = self.tx_mgr.begin(self.default_isolation)?;
            let res = describe_select(sel, &mut tx);
            self.tx_mgr.rollback(tx);
            res.map(Some)
        }
    }

    fn handle_begin(&mut self, isolation: Option<IsolationLevel>) -> Result<QueryResult> {
        if self.active_tx.is_some() {
            return Err(SqlError::active_tx(
                "there is already a transaction in progress",
            ));
        }
        let iso = isolation.unwrap_or(self.default_isolation);
        let tx = self.tx_mgr.begin(iso)?;
        self.active_tx = Some(tx);
        self.tx_failed = false;
        Ok(QueryResult::Command {
            tag: "BEGIN".into(),
            rows_affected: 0,
        })
    }

    fn handle_commit(&mut self) -> Result<QueryResult> {
        let tx = self
            .active_tx
            .take()
            .ok_or_else(|| SqlError::no_active_tx("there is no transaction in progress"))?;
        self.tx_failed = false;
        self.tx_mgr.commit(tx)?;
        Ok(QueryResult::Command {
            tag: "COMMIT".into(),
            rows_affected: 0,
        })
    }

    fn handle_rollback(&mut self) -> Result<QueryResult> {
        if let Some(tx) = self.active_tx.take() {
            self.tx_mgr.rollback(tx);
        }
        self.tx_failed = false;
        Ok(QueryResult::Command {
            tag: "ROLLBACK".into(),
            rows_affected: 0,
        })
    }

    fn handle_savepoint(&mut self, name: &str) -> Result<QueryResult> {
        let tx = self
            .active_tx
            .as_mut()
            .ok_or_else(|| SqlError::no_active_tx("SAVEPOINT can only be used in transaction blocks"))?;
        tx.savepoint(name.to_string());
        Ok(QueryResult::Command {
            tag: "SAVEPOINT".into(),
            rows_affected: 0,
        })
    }

    fn handle_rollback_to(&mut self, name: &str) -> Result<QueryResult> {
        let tx = self
            .active_tx
            .as_mut()
            .ok_or_else(|| SqlError::no_active_tx("ROLLBACK TO SAVEPOINT can only be used in transaction blocks"))?;
        tx.rollback_to_savepoint(name)?;
        self.tx_failed = false;
        Ok(QueryResult::Command {
            tag: "ROLLBACK".into(),
            rows_affected: 0,
        })
    }

    fn handle_release_savepoint(&mut self, name: &str) -> Result<QueryResult> {
        let tx = self
            .active_tx
            .as_mut()
            .ok_or_else(|| SqlError::no_active_tx("RELEASE SAVEPOINT can only be used in transaction blocks"))?;
        tx.release_savepoint(name)?;
        Ok(QueryResult::Command {
            tag: "RELEASE".into(),
            rows_affected: 0,
        })
    }
}

