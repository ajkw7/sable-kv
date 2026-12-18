use std::fmt;
use std::io;

/// Unified error type for `sable-sql`.
#[derive(Debug)]
pub enum SqlError {
    Storage(sable_kv::Error),
    Io(io::Error),
    Lex(String),
    Parse(String),
    UndefinedTable(String),
    DuplicateTable(String),
    UndefinedColumn(String),
    AmbiguousColumn(String),
    UndefinedIndex(String),
    DuplicateIndex(String),
    TypeMismatch(String),
    InvalidValue(String),
    DivisionByZero,
    NotNullViolation(String),
    UniqueViolation(String),
    SerializationConflict(String),
    TransactionState { sqlstate: &'static str, msg: String },
    InvalidSavepoint(String),
    Internal(String),
}

impl SqlError {
    /// Returns the PostgreSQL 5-character SQLSTATE code for this error.
    #[must_use]
    pub const fn sqlstate(&self) -> &'static str {
        match self {
            Self::Storage(_) | Self::Internal(_) => "XX000",
            Self::Io(_) => "08006",
            Self::Lex(_) | Self::Parse(_) => "42601",
            Self::UndefinedTable(_) => "42P01",
            Self::DuplicateTable(_) | Self::DuplicateIndex(_) => "42P07",
            Self::UndefinedColumn(_) => "42703",
            Self::AmbiguousColumn(_) => "42702",
            Self::UndefinedIndex(_) => "42704",
            Self::TypeMismatch(_) => "42804",
            Self::InvalidValue(_) => "22P02",
            Self::DivisionByZero => "22012",
            Self::NotNullViolation(_) => "23502",
            Self::UniqueViolation(_) => "23505",
            Self::SerializationConflict(_) => "40001",
            Self::TransactionState { sqlstate, .. } => sqlstate,
            Self::InvalidSavepoint(_) => "3B001",
        }
    }

    /// Constructs a `25P02` (`in_failed_sql_transaction`) error.
    #[must_use]
    pub fn in_failed_tx() -> Self {
        Self::TransactionState {
            sqlstate: "25P02",
            msg: "current transaction is aborted, commands ignored until end of transaction block"
                .into(),
        }
    }

    /// Constructs a `25001` (`active_sql_transaction`) error.
    #[must_use]
    pub fn active_tx(msg: impl Into<String>) -> Self {
        Self::TransactionState {
            sqlstate: "25001",
            msg: msg.into(),
        }
    }

    /// Constructs a `25P01` (`no_active_sql_transaction`) error.
    #[must_use]
    pub fn no_active_tx(msg: impl Into<String>) -> Self {
        Self::TransactionState {
            sqlstate: "25P01",
            msg: msg.into(),
        }
    }
}

impl fmt::Display for SqlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Storage(e) => write!(f, "storage error: {e}"),
            Self::Io(e) => write!(f, "I/O error: {e}"),
            Self::Lex(m) => write!(f, "syntax error: {m}"),
            Self::Parse(m) => write!(f, "syntax error: {m}"),
            Self::UndefinedTable(t) => write!(f, "relation \"{t}\" does not exist"),
            Self::DuplicateTable(t) => write!(f, "relation \"{t}\" already exists"),
            Self::UndefinedColumn(c) => write!(f, "column \"{c}\" does not exist"),
            Self::AmbiguousColumn(c) => write!(f, "column reference \"{c}\" is ambiguous"),
            Self::UndefinedIndex(i) => write!(f, "index \"{i}\" does not exist"),
            Self::DuplicateIndex(i) => write!(f, "index \"{i}\" already exists"),
            Self::TypeMismatch(m) => write!(f, "type mismatch: {m}"),
            Self::InvalidValue(m) => write!(f, "invalid input syntax: {m}"),
            Self::DivisionByZero => write!(f, "division by zero"),
            Self::NotNullViolation(m) => write!(f, "null value violates not-null constraint: {m}"),
            Self::UniqueViolation(m) => write!(f, "duplicate key violates unique constraint: {m}"),
            Self::SerializationConflict(m) => {
                write!(f, "could not serialize access due to concurrent update: {m}")
            }
            Self::TransactionState { msg, .. } => write!(f, "{msg}"),
            Self::InvalidSavepoint(s) => write!(f, "savepoint \"{s}\" does not exist"),
            Self::Internal(m) => write!(f, "internal error: {m}"),
        }
    }
}

impl std::error::Error for SqlError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Storage(e) => Some(e),
            Self::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<sable_kv::Error> for SqlError {
    fn from(err: sable_kv::Error) -> Self {
        Self::Storage(err)
    }
}

impl From<io::Error> for SqlError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

/// Convenience result alias for `sable-sql`.
pub type Result<T> = std::result::Result<T, SqlError>;

