use std::cmp::Ordering;
use std::fmt;
use std::hash::{Hash, Hasher};

use crate::array::{self, ArrayValue};
use crate::datetime::{self, CurrentTime, Interval};
use crate::error::{Result, SqlError};
use crate::sequence::Sequence;
use crate::sql::ast::BinaryOp;

/// Canonical quiet NaN bit pattern for deterministic hashing/ordering.
pub const CANONICAL_NAN_BITS: u64 = 0x7ff8_0000_0000_0000;

const TWO_POW_63: f64 = 9_223_372_036_854_775_808.0;

/// Supported SQL column and expression data types.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DataType {
    Boolean,
    Int64,
    Float64,
    Text,
    Null,
    Date,
    Time,
    Timestamp,
    TimestampTz,
    /// Only for values in expressions. Columns cannot have this type.
    Interval,
    /// An object identifier in the system catalogs, whose value is a [`Value::Int64`]. This and
    /// the types up to `Reg` are only for expressions.
    Oid,
    /// An identifier in the system catalogs, whose value is a [`Value::Text`].
    Name,
    /// The type `"char"` in the system catalogs, whose value is a [`Value::Text`].
    Char,
    /// The type `int2vector` of `pg_index.indoption`, whose value is a [`Value::Text`] with numbers
    /// between spaces, as PostgreSQL writes it.
    Int2Vector,
    /// What `json_build_object` returns, whose value is a [`Value::Text`].
    Json,
    /// An object identifier that is written as the name of the object.
    Reg(RegKind),
    /// An array of elements with this type, which is no array itself.
    Array(&'static DataType),
}

/// The kinds of objects that [`DataType::Reg`] can refer to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RegKind {
    Class,
    Type,
    Namespace,
}

/// Set in the byte tag of an array type. The other bits are the tag of its elements.
const ARRAY_TAG: u8 = 0x40;

impl DataType {
    /// Returns the type of arrays of this type, or `None` if there are none.
    #[must_use]
    pub const fn array_of(self) -> Option<Self> {
        Some(Self::Array(match self {
            Self::Boolean => &Self::Boolean,
            Self::Int64 => &Self::Int64,
            Self::Float64 => &Self::Float64,
            Self::Text => &Self::Text,
            Self::Date => &Self::Date,
            Self::Time => &Self::Time,
            Self::Timestamp => &Self::Timestamp,
            Self::TimestampTz => &Self::TimestampTz,
            Self::Interval => &Self::Interval,
            Self::Oid => &Self::Oid,
            Self::Name => &Self::Name,
            Self::Char => &Self::Char,
            Self::Null | Self::Int2Vector | Self::Json | Self::Reg(_) | Self::Array(_) => {
                return None;
            }
        }))
    }

    /// Returns the type of the elements, if this is an array type.
    #[must_use]
    pub const fn element(self) -> Option<Self> {
        match self {
            Self::Array(element) => Some(*element),
            _ => None,
        }
    }

    /// Returns the type that the values of this type have at run time, which differs for the
    /// types of the system catalogs.
    #[must_use]
    pub const fn value_type(self) -> Self {
        match self {
            Self::Oid | Self::Reg(_) => Self::Int64,
            Self::Name | Self::Char | Self::Int2Vector | Self::Json => Self::Text,
            Self::Array(Self::Oid) => Self::Array(&Self::Int64),
            Self::Array(Self::Name | Self::Char) => Self::Array(&Self::Text),
            other => other,
        }
    }

    /// Returns whether a table column can have this type.
    #[must_use]
    pub const fn is_storable(self) -> bool {
        match self {
            Self::Null
            | Self::Interval
            | Self::Oid
            | Self::Name
            | Self::Json
            | Self::Char
            | Self::Int2Vector
            | Self::Reg(_) => false,
            Self::Array(element) => element.is_storable(),
            _ => true,
        }
    }

    /// Returns whether this is one of the date, time and interval types.
    #[must_use]
    pub const fn is_datetime(self) -> bool {
        matches!(
            self,
            Self::Date | Self::Time | Self::Timestamp | Self::TimestampTz | Self::Interval
        )
    }

    /// Returns the PostgreSQL type OID used in `RowDescription` messages.
    #[must_use]
    pub const fn pg_oid(self) -> i32 {
        match self {
            Self::Boolean => 16,
            Self::Int64 => 20,
            Self::Float64 => 701,
            Self::Text | Self::Null => 25,
            Self::Date => 1082,
            Self::Time => 1083,
            Self::Timestamp => 1114,
            Self::TimestampTz => 1184,
            Self::Interval => 1186,
            Self::Oid => 26,
            Self::Name => 19,
            Self::Json => 114,
            Self::Char => 18,
            Self::Int2Vector => 22,
            Self::Reg(RegKind::Class) => 2205,
            Self::Reg(RegKind::Type) => 2206,
            Self::Reg(RegKind::Namespace) => 4089,
            Self::Array(element) => array::array_oid(*element),
        }
    }

    /// Returns the PostgreSQL `typlen` (`-1` for variable-length types).
    #[must_use]
    pub const fn pg_type_len(self) -> i16 {
        match self {
            Self::Boolean | Self::Char => 1,
            Self::Date | Self::Oid | Self::Reg(_) => 4,
            Self::Int64 | Self::Float64 => 8,
            Self::Time | Self::Timestamp | Self::TimestampTz => 8,
            Self::Interval => 16,
            Self::Name => 64,
            Self::Text | Self::Null | Self::Int2Vector | Self::Json | Self::Array(_) => -1,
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
            Self::Date => 5,
            Self::Time => 6,
            Self::Timestamp => 7,
            Self::TimestampTz => 8,
            Self::Interval => 9,
            // Never stored, and refused by `from_tag`.
            Self::Oid | Self::Name | Self::Char | Self::Int2Vector | Self::Json | Self::Reg(_) => {
                0x3f
            }
            Self::Array(element) => ARRAY_TAG | element.tag(),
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
            5 => Ok(Self::Date),
            6 => Ok(Self::Time),
            7 => Ok(Self::Timestamp),
            8 => Ok(Self::TimestampTz),
            9 => Ok(Self::Interval),
            _ if tag & ARRAY_TAG != 0 => Self::from_tag(tag & !ARRAY_TAG)?
                .array_of()
                .ok_or_else(|| SqlError::Internal(format!("invalid data type tag: {tag}"))),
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
            Self::Date => write!(f, "DATE"),
            Self::Time => write!(f, "TIME"),
            Self::Timestamp => write!(f, "TIMESTAMP"),
            Self::TimestampTz => write!(f, "TIMESTAMP WITH TIME ZONE"),
            Self::Interval => write!(f, "INTERVAL"),
            Self::Oid => write!(f, "OID"),
            Self::Name => write!(f, "NAME"),
            Self::Json => write!(f, "JSON"),
            Self::Char => write!(f, "\"char\""),
            Self::Int2Vector => write!(f, "INT2VECTOR"),
            Self::Reg(RegKind::Class) => write!(f, "REGCLASS"),
            Self::Reg(RegKind::Type) => write!(f, "REGTYPE"),
            Self::Reg(RegKind::Namespace) => write!(f, "REGNAMESPACE"),
            Self::Array(element) => write!(f, "{element}[]"),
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

/// The result of integer arithmetic, which is `None` if it does not fit.
pub(crate) fn bigint(result: Option<i64>) -> Result<Value> {
    (result.map(Value::Int64)).ok_or_else(|| SqlError::out_of_range("bigint out of range"))
}

/// The `result` of arithmetic with `a` and `b`, which is only infinite if one of them is.
pub(crate) fn float_in_range(result: f64, a: f64, b: f64) -> Result<f64> {
    if result.is_infinite() && a.is_finite() && b.is_finite() {
        return Err(SqlError::out_of_range("value out of range: overflow"));
    }
    Ok(result)
}

fn float(result: f64, a: f64, b: f64) -> Result<Value> {
    float_in_range(result, a, b).map(Value::Float64)
}

/// Like [`float`], for a product or quotient, which is only 0 if that is not due to rounding.
fn product(result: f64, a: f64, b: f64) -> Result<Value> {
    if result == 0.0 && a != 0.0 && b != 0.0 && b.is_finite() {
        return Err(SqlError::out_of_range("value out of range: underflow"));
    }
    float(result, a, b)
}

/// Refuses an infinite `f` that was parsed from the digits of `text` instead of a word for it, and
/// a 0 that was parsed from a number too small for a float.
pub(crate) fn literal_in_range(text: &str, f: f64) -> Result<f64> {
    let digits = text.split(['e', 'E']).next().unwrap_or(text);
    let is_lost = f == 0.0 && digits.contains(|c: char| matches!(c, '1'..='9'));
    if is_lost || f.is_infinite() && text.contains(|c: char| c.is_ascii_digit()) {
        return Err(SqlError::out_of_range(format!(
            "\"{text}\" is out of range for type double precision"
        )));
    }
    Ok(f)
}

/// Runtime SQL scalar value.
#[derive(Debug, Clone)]
pub enum Value {
    Null,
    Boolean(bool),
    Int64(i64),
    Float64(f64),
    Text(String),
    /// Days since 1970-01-01.
    Date(i32),
    /// Microseconds since midnight.
    Time(i64),
    /// Microseconds since 1970-01-01 00:00.
    Timestamp(i64),
    /// Microseconds since 1970-01-01 00:00 UTC.
    TimestampTz(i64),
    Interval(Interval),
    Array(ArrayValue),
}

impl Value {
    /// Returns the runtime [`DataType`] of this value.
    #[must_use]
    pub fn data_type(&self) -> DataType {
        match self {
            Self::Null => DataType::Null,
            Self::Boolean(_) => DataType::Boolean,
            Self::Int64(_) => DataType::Int64,
            Self::Float64(_) => DataType::Float64,
            Self::Text(_) => DataType::Text,
            Self::Date(_) => DataType::Date,
            Self::Time(_) => DataType::Time,
            Self::Timestamp(_) => DataType::Timestamp,
            Self::TimestampTz(_) => DataType::TimestampTz,
            Self::Interval(_) => DataType::Interval,
            Self::Array(array) => array.data_type(),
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
            (Self::Float64(a), Self::Float64(b)) => Ok(Some(canonical_f64_cmp(*a, *b))),
            (Self::Int64(a), Self::Float64(b)) => Ok(Some(cmp_i64_f64(*a, *b))),
            (Self::Float64(a), Self::Int64(b)) => Ok(Some(cmp_i64_f64(*b, *a).reverse())),
            (Self::Text(a), Self::Text(b)) => Ok(Some(a.cmp(b))),
            (Self::Array(a), Self::Array(b)) if a.is_comparable(b) => Ok(Some(a.cmp(b))),
            _ => datetime::compare(self, other).map(Some).ok_or_else(|| {
                SqlError::TypeMismatch(format!(
                    "cannot compare {} and {}",
                    self.data_type(),
                    other.data_type()
                ))
            }),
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
        if let Some(result) = array::cast(self, target) {
            return result;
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
                // 2^63 is the first number that does not fit. NaN fits nowhere.
                let rounded = f.round_ties_even();
                if !(-TWO_POW_63..TWO_POW_63).contains(&rounded) {
                    return bigint(None);
                }
                Ok(Self::Int64(rounded as i64))
            }
            (Self::Float64(f), DataType::Boolean) => Ok(Self::Boolean(*f != 0.0)),
            (Self::Float64(f), DataType::Text) => Ok(Self::Text(format_float(*f))),

            (Self::Text(s), DataType::Text) => Ok(Self::Text(s.clone())),
            (Self::Text(s), DataType::Boolean) => parse_bool_text(s).map(Self::Boolean),
            (Self::Text(s), DataType::Int64) => {
                let number = s.trim();
                number.parse::<i64>().map(Self::Int64).map_err(|_| {
                    let digits = number.strip_prefix(['+', '-']).unwrap_or(number);
                    if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
                        return SqlError::out_of_range(format!(
                            "value \"{s}\" is out of range for type bigint"
                        ));
                    }
                    SqlError::InvalidValue(format!("invalid input syntax for BIGINT: \"{s}\""))
                })
            }
            (Self::Text(s), DataType::Float64) => {
                let f = s.trim().parse::<f64>().map_err(|_| {
                    SqlError::InvalidValue(format!("invalid input syntax for DOUBLE: \"{s}\""))
                })?;
                literal_in_range(s, f).map(Self::Float64)
            }
            _ => datetime::cast(self, target).unwrap_or_else(|| {
                Err(SqlError::TypeMismatch(format!(
                    "cannot cast {} to {target}",
                    self.data_type()
                )))
            }),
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
            _ => Some(self.to_string()),
        }
    }

    /// Unary negation.
    pub fn neg(&self) -> Result<Self> {
        match self {
            Self::Null => Ok(Self::Null),
            Self::Int64(n) => bigint(n.checked_neg()),
            Self::Float64(f) => Ok(Self::Float64(-f)),
            Self::Interval(_) => self.mul(&Self::Int64(-1)),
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
            (Self::Int64(a), Self::Int64(b)) => bigint(a.checked_add(*b)),
            (Self::Float64(a), Self::Float64(b)) => float(a + b, *a, *b),
            (Self::Int64(a), Self::Float64(b)) => float(*a as f64 + b, *a as f64, *b),
            (Self::Float64(a), Self::Int64(b)) => float(a + *b as f64, *a, *b as f64),
            _ => datetime::arithmetic(BinaryOp::Add, self, other).unwrap_or_else(|| {
                Err(SqlError::TypeMismatch(format!(
                    "operator + does not exist for {} and {}",
                    self.data_type(),
                    other.data_type()
                )))
            }),
        }
    }

    /// Subtraction (`-`).
    pub fn sub(&self, other: &Self) -> Result<Self> {
        match (self, other) {
            (Self::Null, _) | (_, Self::Null) => Ok(Self::Null),
            (Self::Int64(a), Self::Int64(b)) => bigint(a.checked_sub(*b)),
            (Self::Float64(a), Self::Float64(b)) => float(a - b, *a, *b),
            (Self::Int64(a), Self::Float64(b)) => float(*a as f64 - b, *a as f64, *b),
            (Self::Float64(a), Self::Int64(b)) => float(a - *b as f64, *a, *b as f64),
            _ => datetime::arithmetic(BinaryOp::Sub, self, other).unwrap_or_else(|| {
                Err(SqlError::TypeMismatch(format!(
                    "operator - does not exist for {} and {}",
                    self.data_type(),
                    other.data_type()
                )))
            }),
        }
    }

    /// Multiplication (`*`).
    pub fn mul(&self, other: &Self) -> Result<Self> {
        match (self, other) {
            (Self::Null, _) | (_, Self::Null) => Ok(Self::Null),
            (Self::Int64(a), Self::Int64(b)) => bigint(a.checked_mul(*b)),
            (Self::Float64(a), Self::Float64(b)) => product(a * b, *a, *b),
            (Self::Int64(a), Self::Float64(b)) => product(*a as f64 * b, *a as f64, *b),
            (Self::Float64(a), Self::Int64(b)) => product(a * *b as f64, *a, *b as f64),
            _ => datetime::arithmetic(BinaryOp::Mul, self, other).unwrap_or_else(|| {
                Err(SqlError::TypeMismatch(format!(
                    "operator * does not exist for {} and {}",
                    self.data_type(),
                    other.data_type()
                )))
            }),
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
                bigint(a.checked_div(*b))
            }
            (Self::Float64(a), Self::Float64(b)) => {
                if *b == 0.0 {
                    return Err(SqlError::DivisionByZero);
                }
                product(a / b, *a, *b)
            }
            (Self::Int64(a), Self::Float64(b)) => {
                if *b == 0.0 {
                    return Err(SqlError::DivisionByZero);
                }
                product(*a as f64 / b, *a as f64, *b)
            }
            (Self::Float64(a), Self::Int64(b)) => {
                if *b == 0 {
                    return Err(SqlError::DivisionByZero);
                }
                product(a / *b as f64, *a, *b as f64)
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
                // The smallest number by -1 leaves 0, although its quotient does not fit.
                Ok(Self::Int64(a.wrapping_rem(*b)))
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
        compare(self, other) == Ordering::Equal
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
            Self::Array(array) => write!(f, "{array}"),
            _ => datetime::write_value(f, self),
        }
    }
}

/// Wrapper providing total deterministic `Eq`, `Ord`, and `Hash` over [`Value`]
/// for `GROUP BY`, `DISTINCT`, `HashJoin`, and `ORDER BY`.
#[derive(Debug, Clone)]
pub struct KeyValue(pub Value);

const fn rank(value: &Value) -> u8 {
    match value {
        Value::Null => 0,
        Value::Boolean(_) => 1,
        Value::Int64(_) | Value::Float64(_) => 2,
        Value::Text(_) => 3,
        Value::Date(_) | Value::Timestamp(_) | Value::TimestampTz(_) => 4,
        Value::Time(_) => 5,
        Value::Interval(_) => 6,
        Value::Array(_) => 7,
    }
}

/// The order of [`KeyValue`].
pub(crate) fn compare(a: &Value, b: &Value) -> Ordering {
    match (a, b) {
        (Value::Null, Value::Null) => Ordering::Equal,
        (Value::Boolean(a), Value::Boolean(b)) => a.cmp(b),
        (Value::Int64(a), Value::Int64(b)) => a.cmp(b),
        (Value::Float64(a), Value::Float64(b)) => canonical_f64_cmp(*a, *b),
        (Value::Int64(a), Value::Float64(b)) => cmp_i64_f64(*a, *b),
        (Value::Float64(a), Value::Int64(b)) => cmp_i64_f64(*b, *a).reverse(),
        (Value::Text(a), Value::Text(b)) => a.cmp(b),
        (Value::Array(a), Value::Array(b)) => a.cmp(b),
        (a, b) => datetime::compare(a, b).unwrap_or_else(|| rank(a).cmp(&rank(b))),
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
        compare(&self.0, &other.0)
    }
}

impl Hash for KeyValue {
    fn hash<H: Hasher>(&self, state: &mut H) {
        rank(&self.0).hash(state);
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
            Value::Array(array) => array.hash(state),
            other => datetime::order_key(other).hash(state),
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
    /// Set if the default is the current time, which then takes the place of `default`.
    pub default_now: Option<CurrentTime>,
    /// Set if the default is the next number of a sequence, which then takes the place of both.
    pub sequence: Option<Sequence>,
    /// The name of a sequence of `CREATE SEQUENCE`, if the default is its next number. Then the
    /// other three are not set.
    pub default_sequence: Option<String>,
}

impl ColumnDef {
    /// Returns the default value at the time `now`, in microseconds since 1970. That of a column
    /// with either kind of sequence is NULL here, since only an insert may take a number.
    pub(crate) fn default_at(&self, now: i64) -> Result<Value> {
        match (self.default_now, &self.default) {
            (Some(function), _) => function.value(now).cast_to(self.data_type),
            (None, Some(value)) => Ok(value.clone()),
            (None, None) => Ok(Value::Null),
        }
    }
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
