use std::cmp::Ordering;
use std::fmt;
use std::hash::{Hash, Hasher};

use crate::error::{Result, SqlError};

/// Canonical quiet NaN bit pattern for deterministic hashing/ordering.
pub const CANONICAL_NAN_BITS: u64 = 0x7ff8_0000_0000_0000;

/// Supported SQL column and expression data types.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DataType {
    Boolean,
    Int64,
    Float64,
    Text,
    Null,
}

impl DataType {
    /// Returns the PostgreSQL type OID used in `RowDescription` messages.
    #[must_use]
    pub const fn pg_oid(self) -> i32 {
        match self {
            Self::Boolean => 16,
            Self::Int64 => 20,
            Self::Float64 => 701,
            Self::Text | Self::Null => 25,
        }
    }

    /// Returns the PostgreSQL `typlen` (`-1` for variable-length types).
    #[must_use]
    pub const fn pg_type_len(self) -> i16 {
        match self {
            Self::Boolean => 1,
            Self::Int64 | Self::Float64 => 8,
            Self::Text | Self::Null => -1,
        }
    }

    /// Returns the byte tag used in binary encoding.
    #[must_use]
    pub const fn tag(self) -> u8 {
        match self {
            Self::Null => 0,
            Self::Boolean => 1,
            Self::Int64 => 2,
            Self::Float64 => 3,
            Self::Text => 4,
        }
    }

    /// Parses a byte tag back into a [`DataType`].
    pub fn from_tag(tag: u8) -> Result<Self> {
        match tag {
            0 => Ok(Self::Null),
            1 => Ok(Self::Boolean),
            2 => Ok(Self::Int64),
            3 => Ok(Self::Float64),
            4 => Ok(Self::Text),
            _ => Err(SqlError::Internal(format!("invalid data type tag: {tag}"))),
        }
    }
}

impl fmt::Display for DataType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Boolean => write!(f, "BOOLEAN"),
            Self::Int64 => write!(f, "BIGINT"),
            Self::Float64 => write!(f, "DOUBLE PRECISION"),
            Self::Text => write!(f, "TEXT"),
            Self::Null => write!(f, "NULL"),
        }
    }
}

/// Canonicalizes `f64` bits so `-0.0 == +0.0` and all NaNs share one representation.
#[must_use]
pub fn canonical_f64_bits(f: f64) -> u64 {
    if f.is_nan() {
        CANONICAL_NAN_BITS
    } else if f == 0.0 {
        0.0f64.to_bits()
    } else {
        f.to_bits()
    }
}

/// Runtime SQL scalar value.
#[derive(Debug, Clone)]
pub enum Value {
    Null,
    Boolean(bool),
    Int64(i64),
    Float64(f64),
    Text(String),
}

impl Value {
    /// Returns the runtime [`DataType`] of this value.
    #[must_use]
    pub const fn data_type(&self) -> DataType {
        match self {
            Self::Null => DataType::Null,
            Self::Boolean(_) => DataType::Boolean,
            Self::Int64(_) => DataType::Int64,
            Self::Float64(_) => DataType::Float64,
            Self::Text(_) => DataType::Text,
        }
    }

    /// Returns `true` if this value is `NULL`.
    #[must_use]
    pub const fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }

    /// SQL 3-valued comparison: returns `Ok(None)` if either side is `NULL`.
    pub fn sql_cmp(&self, other: &Self) -> Result<Option<Ordering>> {
        match (self, other) {
            (Self::Null, _) | (_, Self::Null) => Ok(None),
            (Self::Boolean(a), Self::Boolean(b)) => Ok(Some(a.cmp(b))),
            (Self::Int64(a), Self::Int64(b)) => Ok(Some(a.cmp(b))),
            (Self::Float64(a), Self::Float64(b)) => {
                Ok(Some(canonical_f64_cmp(*a, *b)))
            }
            (Self::Int64(a), Self::Float64(b)) => {
                Ok(Some(cmp_i64_f64(*a, *b)))
            }
            (Self::Float64(a), Self::Int64(b)) => {
                Ok(Some(cmp_i64_f64(*b, *a).reverse()))
            }
            (Self::Text(a), Self::Text(b)) => Ok(Some(a.cmp(b))),
            _ => Err(SqlError::TypeMismatch(format!(
                "cannot compare {} and {}",
                self.data_type(),
                other.data_type()
            ))),
        }
    }

    /// SQL 3-valued equality: returns `Ok(None)` if either side is `NULL`.
    pub fn sql_eq(&self, other: &Self) -> Result<Option<bool>> {
        Ok(self.sql_cmp(other)?.map(|ord| ord == Ordering::Equal))
    }

    /// Converts a value to `Option<bool>` for SQL predicates (`WHERE`, `ON`, `HAVING`).
    pub fn as_bool_opt(&self) -> Result<Option<bool>> {
        match self {
            Self::Null => Ok(None),
            Self::Boolean(b) => Ok(Some(*b)),
            _ => Err(SqlError::TypeMismatch(format!(
                "argument of predicate must be boolean, not {}",
                self.data_type()
            ))),
        }
    }

    /// Casts this value to `target`.
    pub fn cast_to(&self, target: DataType) -> Result<Self> {
        if matches!(self, Self::Null) || target == DataType::Null {
            return Ok(Self::Null);
        }
        match (self, target) {
            (Self::Boolean(b), DataType::Boolean) => Ok(Self::Boolean(*b)),
            (Self::Boolean(b), DataType::Int64) => Ok(Self::Int64(i64::from(*b))),
            (Self::Boolean(b), DataType::Float64) => Ok(Self::Float64(if *b { 1.0 } else { 0.0 })),
            (Self::Boolean(b), DataType::Text) => {
                Ok(Self::Text(if *b { "true" } else { "false" }.into()))
            }

            (Self::Int64(n), DataType::Int64) => Ok(Self::Int64(*n)),
            (Self::Int64(n), DataType::Float64) => Ok(Self::Float64(*n as f64)),
            (Self::Int64(n), DataType::Boolean) => Ok(Self::Boolean(*n != 0)),
            (Self::Int64(n), DataType::Text) => Ok(Self::Text(n.to_string())),

            (Self::Float64(f), DataType::Float64) => Ok(Self::Float64(*f)),
            (Self::Float64(f), DataType::Int64) => {
                if !f.is_finite() {
                    return Err(SqlError::InvalidValue(format!(
                        "cannot cast non-finite float {f} to BIGINT"
                    )));
                }
                Ok(Self::Int64(f.trunc() as i64))
            }
            (Self::Float64(f), DataType::Boolean) => Ok(Self::Boolean(*f != 0.0)),
            (Self::Float64(f), DataType::Text) => Ok(Self::Text(format_float(*f))),

            (Self::Text(s), DataType::Text) => Ok(Self::Text(s.clone())),
            (Self::Text(s), DataType::Boolean) => parse_bool_text(s).map(Self::Boolean),
            (Self::Text(s), DataType::Int64) => s
                .trim()
                .parse::<i64>()
                .map(Self::Int64)
                .map_err(|_| SqlError::InvalidValue(format!("invalid input syntax for BIGINT: \"{s}\""))),
            (Self::Text(s), DataType::Float64) => s
                .trim()
                .parse::<f64>()
                .map(Self::Float64)
                .map_err(|_| SqlError::InvalidValue(format!("invalid input syntax for DOUBLE: \"{s}\""))),
            _ => Err(SqlError::TypeMismatch(format!(
                "cannot cast {} to {target}",
                self.data_type()
            ))),
        }
    }

    /// Parses a PostgreSQL text-format parameter into `target`.
    pub fn parse_pg_text(raw: &str, target: DataType) -> Result<Self> {
        Self::Text(raw.to_string()).cast_to(target)
    }

    /// Formats this value in PostgreSQL text wire format (`None` = SQL `NULL`).
    #[must_use]
    pub fn to_pg_text(&self) -> Option<String> {
        match self {
            Self::Null => None,
            Self::Boolean(b) => Some(if *b { "t" } else { "f" }.into()),
            Self::Int64(n) => Some(n.to_string()),
            Self::Float64(f) => Some(format_float(*f)),
            Self::Text(s) => Some(s.clone()),
        }
    }

    /// Unary negation.
    pub fn neg(&self) -> Result<Self> {
        match self {
            Self::Null => Ok(Self::Null),
            Self::Int64(n) => n
                .checked_neg()
                .map(Self::Int64)
                .ok_or_else(|| SqlError::InvalidValue("bigint negation overflow".into())),
            Self::Float64(f) => Ok(Self::Float64(-f)),
            _ => Err(SqlError::TypeMismatch(format!(
                "operator - does not exist for {}",
                self.data_type()
            ))),
        }
    }

    /// Addition (`+`).
    pub fn add(&self, other: &Self) -> Result<Self> {
        match (self, other) {
            (Self::Null, _) | (_, Self::Null) => Ok(Self::Null),
            (Self::Int64(a), Self::Int64(b)) => a
                .checked_add(*b)
                .map(Self::Int64)
                .ok_or_else(|| SqlError::InvalidValue("bigint out of range".into())),
            (Self::Float64(a), Self::Float64(b)) => Ok(Self::Float64(a + b)),
            (Self::Int64(a), Self::Float64(b)) => Ok(Self::Float64(*a as f64 + b)),
            (Self::Float64(a), Self::Int64(b)) => Ok(Self::Float64(a + *b as f64)),
            _ => Err(SqlError::TypeMismatch(format!(
                "operator + does not exist for {} and {}",
                self.data_type(),
                other.data_type()
            ))),
        }
    }

    /// Subtraction (`-`).
    pub fn sub(&self, other: &Self) -> Result<Self> {
        match (self, other) {
            (Self::Null, _) | (_, Self::Null) => Ok(Self::Null),
            (Self::Int64(a), Self::Int64(b)) => a
                .checked_sub(*b)
                .map(Self::Int64)
                .ok_or_else(|| SqlError::InvalidValue("bigint out of range".into())),
            (Self::Float64(a), Self::Float64(b)) => Ok(Self::Float64(a - b)),
            (Self::Int64(a), Self::Float64(b)) => Ok(Self::Float64(*a as f64 - b)),
            (Self::Float64(a), Self::Int64(b)) => Ok(Self::Float64(a - *b as f64)),
            _ => Err(SqlError::TypeMismatch(format!(
                "operator - does not exist for {} and {}",
                self.data_type(),
                other.data_type()
            ))),
        }
    }

    /// Multiplication (`*`).
    pub fn mul(&self, other: &Self) -> Result<Self> {
        match (self, other) {
            (Self::Null, _) | (_, Self::Null) => Ok(Self::Null),
            (Self::Int64(a), Self::Int64(b)) => a
                .checked_mul(*b)
                .map(Self::Int64)
                .ok_or_else(|| SqlError::InvalidValue("bigint out of range".into())),
            (Self::Float64(a), Self::Float64(b)) => Ok(Self::Float64(a * b)),
            (Self::Int64(a), Self::Float64(b)) => Ok(Self::Float64(*a as f64 * b)),
            (Self::Float64(a), Self::Int64(b)) => Ok(Self::Float64(a * *b as f64)),
            _ => Err(SqlError::TypeMismatch(format!(
                "operator * does not exist for {} and {}",
                self.data_type(),
                other.data_type()
            ))),
        }
    }

    /// Division (`/`).
    pub fn div(&self, other: &Self) -> Result<Self> {
        match (self, other) {
            (Self::Null, _) | (_, Self::Null) => Ok(Self::Null),
            (Self::Int64(a), Self::Int64(b)) => {
                if *b == 0 {
                    return Err(SqlError::DivisionByZero);
                }
                a.checked_div(*b)
                    .map(Self::Int64)
                    .ok_or_else(|| SqlError::InvalidValue("bigint out of range".into()))
            }
            (Self::Float64(a), Self::Float64(b)) => {
                if *b == 0.0 {
                    return Err(SqlError::DivisionByZero);
                }
                Ok(Self::Float64(a / b))
            }
            (Self::Int64(a), Self::Float64(b)) => {
                if *b == 0.0 {
                    return Err(SqlError::DivisionByZero);
                }
                Ok(Self::Float64(*a as f64 / b))
            }
            (Self::Float64(a), Self::Int64(b)) => {
                if *b == 0 {
                    return Err(SqlError::DivisionByZero);
                }
                Ok(Self::Float64(a / *b as f64))
            }
            _ => Err(SqlError::TypeMismatch(format!(
                "operator / does not exist for {} and {}",
                self.data_type(),
                other.data_type()
            ))),
        }
    }

    /// Remainder (`%`).
    pub fn rem(&self, other: &Self) -> Result<Self> {
        match (self, other) {
            (Self::Null, _) | (_, Self::Null) => Ok(Self::Null),
            (Self::Int64(a), Self::Int64(b)) => {
                if *b == 0 {
                    return Err(SqlError::DivisionByZero);
                }
                a.checked_rem(*b)
                    .map(Self::Int64)
                    .ok_or_else(|| SqlError::InvalidValue("bigint out of range".into()))
            }
            (Self::Float64(a), Self::Float64(b)) => {
                if *b == 0.0 {
                    return Err(SqlError::DivisionByZero);
                }
                Ok(Self::Float64(a % b))
            }
            (Self::Int64(a), Self::Float64(b)) => {
                if *b == 0.0 {
                    return Err(SqlError::DivisionByZero);
                }
                Ok(Self::Float64(*a as f64 % b))
            }
            (Self::Float64(a), Self::Int64(b)) => {
                if *b == 0 {
                    return Err(SqlError::DivisionByZero);
                }
                Ok(Self::Float64(a % *b as f64))
            }
            _ => Err(SqlError::TypeMismatch(format!(
                "operator % does not exist for {} and {}",
                self.data_type(),
                other.data_type()
            ))),
        }
    }
}

impl PartialEq for Value {
    fn eq(&self, other: &Self) -> bool {
        KeyValue(self.clone()) == KeyValue(other.clone())
    }
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Null => write!(f, "NULL"),
            Self::Boolean(b) => write!(f, "{b}"),
            Self::Int64(n) => write!(f, "{n}"),
            Self::Float64(v) => write!(f, "{}", format_float(*v)),
            Self::Text(s) => write!(f, "{s}"),
        }
    }
}

/// Wrapper providing total deterministic `Eq`, `Ord`, and `Hash` over [`Value`]
/// for `GROUP BY`, `DISTINCT`, `HashJoin`, and `ORDER BY`.
#[derive(Debug, Clone)]
pub struct KeyValue(pub Value);

impl KeyValue {
    const fn rank(&self) -> u8 {
        match self.0 {
            Value::Null => 0,
            Value::Boolean(_) => 1,
            Value::Int64(_) | Value::Float64(_) => 2,
            Value::Text(_) => 3,
        }
    }
}

impl PartialEq for KeyValue {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for KeyValue {}

impl PartialOrd for KeyValue {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for KeyValue {
    fn cmp(&self, other: &Self) -> Ordering {
        match (&self.0, &other.0) {
            (Value::Null, Value::Null) => Ordering::Equal,
            (Value::Boolean(a), Value::Boolean(b)) => a.cmp(b),
            (Value::Int64(a), Value::Int64(b)) => a.cmp(b),
            (Value::Float64(a), Value::Float64(b)) => canonical_f64_cmp(*a, *b),
            (Value::Int64(a), Value::Float64(b)) => cmp_i64_f64(*a, *b),
            (Value::Float64(a), Value::Int64(b)) => cmp_i64_f64(*b, *a).reverse(),
            (Value::Text(a), Value::Text(b)) => a.cmp(b),
            _ => self.rank().cmp(&other.rank()),
        }
    }
}

impl Hash for KeyValue {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.rank().hash(state);
        match &self.0 {
            Value::Null => {}
            Value::Boolean(b) => b.hash(state),
            Value::Int64(n) => {
                // Hash numeric values identically whether Int64 or Float64 when equal.
                canonical_f64_bits(*n as f64).hash(state);
            }
            Value::Float64(f) => {
                canonical_f64_bits(*f).hash(state);
            }
            Value::Text(s) => s.hash(state),
        }
    }
}

fn canonical_f64_cmp(a: f64, b: f64) -> Ordering {
    let a = if a == 0.0 { 0.0 } else { a };
    let b = if b == 0.0 { 0.0 } else { b };
    match (a.is_nan(), b.is_nan()) {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Greater,
        (false, true) => Ordering::Less,
        (false, false) => a.total_cmp(&b),
    }
}

fn cmp_i64_f64(a: i64, b: f64) -> Ordering {
    if b.is_nan() {
        return Ordering::Less;
    }
    if b == f64::NEG_INFINITY {
        return Ordering::Greater;
    }
    if b == f64::INFINITY {
        return Ordering::Less;
    }
    // Exact comparison via f64 when integer fits, or exact integer bounds otherwise.
    const TWO_POW_63: f64 = 9_223_372_036_854_775_808.0;
    if b < i64::MIN as f64 {
        return Ordering::Greater;
    }
    if b >= TWO_POW_63 {
        return Ordering::Less;
    }
    let trunc = b.trunc();
    let bi = trunc as i64;
    match a.cmp(&bi) {
        Ordering::Equal => {
            if b > trunc {
                Ordering::Less
            } else if b < trunc {
                Ordering::Greater
            } else {
                Ordering::Equal
            }
        }
        ord => ord,
    }
}

fn parse_bool_text(s: &str) -> Result<bool> {
    match s.trim().to_ascii_lowercase().as_str() {
        "true" | "t" | "1" | "yes" | "y" | "on" => Ok(true),
        "false" | "f" | "0" | "no" | "n" | "off" => Ok(false),
        _ => Err(SqlError::InvalidValue(format!(
            "invalid input syntax for BOOLEAN: \"{s}\""
        ))),
    }
}

fn format_float(f: f64) -> String {
    if f == 0.0 {
        "0".into()
    } else if f.is_nan() {
        "NaN".into()
    } else if f.is_infinite() {
        if f.is_sign_positive() {
            "Infinity".into()
        } else {
            "-Infinity".into()
        }
    } else {
        format!("{f}")
    }
}

/// Column definition stored in a table catalog entry.
#[derive(Debug, Clone, PartialEq)]
pub struct ColumnDef {
    pub name: String,
    pub data_type: DataType,
    pub nullable: bool,
    pub unique: bool,
    pub default: Option<Value>,
}

/// Column descriptor attached to a query schema.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchemaColumn {
    pub table: Option<String>,
    pub name: String,
    pub data_type: DataType,
    pub nullable: bool,
}

/// Ordered list of output columns for a plan node or operator.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Schema {
    pub columns: Vec<SchemaColumn>,
}

impl Schema {
    #[must_use]
    pub fn new(columns: Vec<SchemaColumn>) -> Self {
        Self { columns }
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.columns.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.columns.is_empty()
    }

    /// Combines two schemas horizontally (used for joins).
    #[must_use]
    pub fn merge(&self, other: &Self) -> Self {
        let mut columns = Vec::with_capacity(self.columns.len() + other.columns.len());
        columns.extend(self.columns.iter().cloned());
        columns.extend(other.columns.iter().cloned());
        Self { columns }
    }
}

