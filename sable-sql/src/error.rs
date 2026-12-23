use std::fmt;
use std::io;

/// Unified error type for `sable-sql`.
#[derive(Debug)]
pub enum SqlError {
    Storage(sable_kv::Error),
    Io(io::Error),
    Lex(String),
    Parse(String),
    TooComplex(String),
    UndefinedTable(String),
    PermissionDenied(String),
    DuplicateTable(String),
    UndefinedColumn(String),
    DuplicateColumn(String),
    InvalidTableDefinition(String),
    AmbiguousColumn(String),
    InvalidColumnReference(String),
    UndefinedIndex(String),
    DuplicateIndex(String),
    TypeMismatch(String),
    InvalidValue(String),
    InvalidDatetime(String),
    DatetimeOverflow(String),
    InvalidParameter(String),
    UndefinedParameter(String),
    DivisionByZero,
    NotNullViolation(String),
    UniqueViolation(String),
    SerializationConflict(String),
    TransactionState {
        sqlstate: &'static str,
        msg: String,
    },
    InvalidSavepoint(String),
    QueryCanceled,
    CardinalityViolation(String),
    Unsupported(String),
    /// An error with a code that no other variant has.
    Other {
        sqlstate: &'static str,
        msg: String,
    },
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
            Self::TooComplex(_) => "54001",
            Self::UndefinedTable(_) => "42P01",
            Self::PermissionDenied(_) => "42501",
            Self::DuplicateTable(_) | Self::DuplicateIndex(_) => "42P07",
            Self::UndefinedColumn(_) => "42703",
            Self::AmbiguousColumn(_) => "42702",
            Self::DuplicateColumn(_) => "42701",
            Self::InvalidTableDefinition(_) => "42P16",
            Self::InvalidColumnReference(_) => "42P10",
            Self::UndefinedIndex(_) | Self::UndefinedParameter(_) => "42704",
            Self::TypeMismatch(_) => "42804",
            Self::InvalidValue(_) => "22P02",
            Self::InvalidDatetime(_) => "22007",
            Self::DatetimeOverflow(_) => "22008",
            Self::InvalidParameter(_) => "22023",
            Self::DivisionByZero => "22012",
            Self::NotNullViolation(_) => "23502",
            Self::UniqueViolation(_) => "23505",
            Self::SerializationConflict(_) => "40001",
            Self::TransactionState { sqlstate, .. } | Self::Other { sqlstate, .. } => sqlstate,
            Self::InvalidSavepoint(_) => "3B001",
            Self::QueryCanceled => "57014",
            Self::CardinalityViolation(_) => "21000",
            Self::Unsupported(_) => "0A000",
        }
    }

    /// Constructs a `22003` (`numeric_value_out_of_range`) error.
    #[must_use]
    pub fn out_of_range(msg: impl Into<String>) -> Self {
        Self::Other {
            sqlstate: "22003",
            msg: msg.into(),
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

    /// Constructs a `25006` (`read_only_sql_transaction`) error.
    #[must_use]
    pub fn read_only_tx() -> Self {
        Self::TransactionState {
            sqlstate: "25006",
            msg: "cannot change data in a read-only transaction".into(),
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
            Self::TooComplex(m) => write!(f, "statement too complex: {m}"),
            Self::UndefinedTable(t) => write!(f, "relation \"{t}\" does not exist"),
            Self::DuplicateTable(t) => write!(f, "relation \"{t}\" already exists"),
            Self::PermissionDenied(m) => write!(f, "permission denied: {m}"),
            Self::DuplicateColumn(m)
            | Self::InvalidDatetime(m)
            | Self::DatetimeOverflow(m)
            | Self::InvalidParameter(m)
            | Self::UndefinedParameter(m) => write!(f, "{m}"),
            Self::UndefinedColumn(c) => write!(f, "column \"{c}\" does not exist"),
            Self::AmbiguousColumn(c) => write!(f, "column reference \"{c}\" is ambiguous"),
            Self::InvalidColumnReference(m)
            | Self::CardinalityViolation(m)
            | Self::Unsupported(m)
            | Self::InvalidTableDefinition(m) => {
                write!(f, "{m}")
            }
            Self::UndefinedIndex(i) => write!(f, "index \"{i}\" does not exist"),
            Self::DuplicateIndex(i) => write!(f, "index \"{i}\" already exists"),
            Self::TypeMismatch(m) => write!(f, "type mismatch: {m}"),
            Self::InvalidValue(m) => write!(f, "invalid input syntax: {m}"),
            Self::DivisionByZero => write!(f, "division by zero"),
            Self::NotNullViolation(m) => write!(f, "null value violates not-null constraint: {m}"),
            Self::UniqueViolation(m) => write!(f, "duplicate key violates unique constraint: {m}"),
            Self::SerializationConflict(m) => {
                write!(
                    f,
                    "could not serialize access due to concurrent update: {m}"
                )
            }
            Self::TransactionState { msg, .. } | Self::Other { msg, .. } => write!(f, "{msg}"),
            Self::InvalidSavepoint(s) => write!(f, "savepoint \"{s}\" does not exist"),
            Self::QueryCanceled => write!(f, "canceling statement due to user request"),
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
