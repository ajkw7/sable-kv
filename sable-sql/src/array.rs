//! Arrays: their values, their functions, and their text form in PostgreSQL, such as
//! `{1,NULL,"a b"}`, or `{{1,2},{3,4}}` with two dimensions.

use std::cmp::Ordering;
use std::collections::HashSet;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::ops::Range;

use crate::error::{Result, SqlError};
use crate::pattern;
use crate::sql::ast::BinaryOp;
use crate::types::{DataType, KeyValue, Value, compare};

/// OIDs of array types with those of their elements.
const ARRAY_OIDS: [(i32, i32); 18] = [
    (1000, 16),   // bool
    (1005, 21),   // int2
    (1007, 23),   // int4
    (1016, 20),   // int8
    (1021, 700),  // float4
    (1022, 701),  // float8
    (1231, 1700), // numeric
    (1009, 25),   // text
    (1014, 1042), // bpchar
    (1015, 1043), // varchar
    (1182, 1082), // date
    (1183, 1083), // time
    (1115, 1114), // timestamp
    (1185, 1184), // timestamptz
    (1187, 1186), // interval
    (1002, 18),   // "char"
    (1003, 19),   // name
    (1028, 26),   // oid
];

/// Largest number of dimensions, as in PostgreSQL.
pub const MAX_DIMENSIONS: usize = 6;

/// Largest length that assigning to an element behind the end can give an array.
const MAX_EXTENDED: usize = 1_000_000;

/// The value of an array.
#[derive(Debug, Clone)]
pub struct ArrayValue {
    element: DataType,
    /// The elements in all dimensions, of which the last changes fastest.
    items: Vec<Value>,
    /// The length in each dimension. An array without elements has no dimensions.
    dims: Vec<usize>,
}

impl ArrayValue {
    /// Fills an array with at most one dimension with NULL up to this length.
    fn extend_to(&mut self, length: usize) -> Result<()> {
        if length > self.items.len() {
            if length > MAX_EXTENDED {
                return Err(SqlError::Other {
                    sqlstate: "54000",
                    msg: format!("an assignment cannot make an array longer than {MAX_EXTENDED}"),
                });
            }
            self.items.resize(length, Value::Null);
            self.dims = vec![length];
        }
        Ok(())
    }

    /// Whether the element at `idx` of all is within the range of each dimension.
    fn is_within(&self, idx: usize, ranges: &[Range<usize>]) -> bool {
        let mut rest = idx;
        (self.dims.iter().zip(ranges)).rev().all(|(len, range)| {
            let at = rest % len;
            rest /= len;
            range.contains(&at)
        })
    }

    /// Makes an array with one dimension whose elements are converted to the type `element`.
    pub fn new(element: DataType, items: Vec<Value>) -> Result<Self> {
        if element.array_of().is_none() {
            return Err(match element {
                DataType::Array(_) => nested(),
                _ => SqlError::Unsupported(format!("arrays of {element} are not supported")),
            });
        }
        let items = items
            .into_iter()
            .map(|item| match item {
                item if item.data_type() == element => Ok(item),
                item => item.cast_to(element),
            })
            .collect::<Result<Vec<_>>>()?;
        let dims = match items.len() {
            0 => Vec::new(),
            length => vec![length],
        };
        Ok(Self {
            element,
            items,
            dims,
        })
    }

    /// Like [`ArrayValue::new`], for an array with these lengths in its dimensions.
    pub fn with_dims(element: DataType, items: Vec<Value>, dims: Vec<usize>) -> Result<Self> {
        if dims.len() > MAX_DIMENSIONS {
            return Err(too_many_dimensions(dims.len()));
        }
        let expected = dims.iter().try_fold(1usize, |n, len| n.checked_mul(*len));
        let expected = if dims.is_empty() { Some(0) } else { expected };
        if expected != Some(items.len()) {
            return Err(SqlError::InvalidValue(
                "the elements of the array do not fit its dimensions".into(),
            ));
        }
        let mut array = Self::new(element, items)?;
        if !array.items.is_empty() {
            array.dims = dims;
        }
        Ok(array)
    }

    /// Returns the length in each dimension, which is nothing for an array without elements.
    #[must_use]
    pub fn dims(&self) -> &[usize] {
        &self.dims
    }

    /// Whether it has more than one dimension.
    #[must_use]
    pub fn is_nested(&self) -> bool {
        self.dims.len() > 1
    }

    /// Returns the type of the elements.
    #[must_use]
    pub const fn element(&self) -> DataType {
        self.element
    }

    /// Returns the elements, which can be [`Value::Null`].
    #[must_use]
    pub fn items(&self) -> &[Value] {
        &self.items
    }

    pub(crate) fn into_items(self) -> Vec<Value> {
        self.items
    }

    pub(crate) fn data_type(&self) -> DataType {
        self.element.array_of().unwrap_or(DataType::Null)
    }

    pub(crate) fn is_comparable(&self, other: &Self) -> bool {
        self.element.value_type() == other.element.value_type()
    }

    /// Compares the elements in turn, then the lengths, then the dimensions. As in PostgreSQL, a NULL element equals
    /// another one and comes after all others.
    pub(crate) fn cmp(&self, other: &Self) -> Ordering {
        for (a, b) in self.items.iter().zip(&other.items) {
            let order = match (a.is_null(), b.is_null()) {
                (false, false) => compare(a, b),
                (a_null, b_null) => a_null.cmp(&b_null),
            };
            if order != Ordering::Equal {
                return order;
            }
        }
        (self.items.len().cmp(&other.items.len()))
            .then(self.dims.len().cmp(&other.dims.len()))
            .then_with(|| self.dims.cmp(&other.dims))
    }

    pub(crate) fn hash<H: Hasher>(&self, state: &mut H) {
        self.items.len().hash(state);
        for item in &self.items {
            KeyValue(item.clone()).hash(state);
        }
    }
}

impl fmt::Display for ArrayValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let items: Vec<_> = self.items.iter().map(Value::to_pg_text).collect();
        f.write_str(&write(&items, &self.dims))
    }
}

/// Converts from or to an array, or to a type of the system catalogs. Returns `None` for other
/// conversions.
pub(crate) fn cast(value: &Value, target: DataType) -> Option<Result<Value>> {
    let mismatch =
        || SqlError::TypeMismatch(format!("cannot cast {} to {target}", value.data_type()));
    let array = |items, dims| {
        ArrayValue::with_dims(target.element()?, items, dims)
            .map(Value::Array)
            .into()
    };
    match (value, target) {
        (Value::Array(array), DataType::Text | DataType::Name) => {
            Some(Ok(Value::Text(array.to_string())))
        }
        (Value::Array(from), DataType::Array(_)) => array(from.items.clone(), from.dims.clone()),
        (Value::Text(text), DataType::Array(_)) => match parse(text) {
            Ok((items, dims)) => array(
                (items.into_iter())
                    .map(|item| item.map_or(Value::Null, Value::Text))
                    .collect(),
                dims,
            ),
            Err(e) => Some(Err(e)),
        },
        (_, DataType::Array(_)) | (Value::Array(_), _) => Some(Err(mismatch())),
        (_, DataType::Name | DataType::Json) => Some(value.cast_to(DataType::Text)),
        (Value::Text(text), DataType::Char) => {
            Some(Ok(Value::Text(text.chars().take(1).collect())))
        }
        (_, DataType::Char) => Some(Err(mismatch())),
        (Value::Text(_) | Value::Int64(_), DataType::Oid) | (Value::Int64(_), DataType::Reg(_)) => {
            Some(match value.cast_to(DataType::Int64) {
                // As in PostgreSQL, text can have the number as a signed one.
                Ok(Value::Int64(n)) if n < 0 && matches!(value, Value::Text(_)) => i32::try_from(n)
                    .map(|n| Value::Int64(n.cast_unsigned().into()))
                    .map_err(|_| {
                        SqlError::out_of_range(format!("value {n} is out of range for type OID"))
                    }),
                Ok(Value::Int64(n)) if u32::try_from(n).is_err() => Err(SqlError::out_of_range(
                    format!("value {n} is out of range for type OID"),
                )),
                result => result,
            })
        }
        (_, DataType::Oid | DataType::Reg(_)) => Some(Err(mismatch())),
        _ => None,
    }
}

/// Names of the functions that stand for operators on arrays. They cannot be called by them.
pub(crate) const CONSTRUCTOR: &str = "ARRAY[]";
pub(crate) const SUBSCRIPT: &str = "ARRAY SUBSCRIPT";
pub(crate) const ANY: &str = "= ANY";
/// The numbers of the elements, which `generate_subscripts` returns as rows.
pub(crate) const SUBSCRIPTS: &str = "ARRAY SUBSCRIPTS";
/// The numbers that `generate_series` returns as rows.
pub(crate) const SERIES: &str = "ARRAY SERIES";
/// The array in which the element at some subscripts, which come last, has another value.
pub(crate) const ASSIGN: &str = "ARRAY ASSIGN";
/// Like [`ASSIGN`], with an array of the new elements and two bounds for each dimension.
pub(crate) const ASSIGN_SLICE: &str = "ARRAY ASSIGN SLICE";
/// `array[from:to]`, with the smallest or largest number for a bound that is left out. More
/// dimensions follow with two bounds each.
pub(crate) const SLICE: &str = "ARRAY SLICE";
pub(crate) const CONTAINS: &str = "@>";
const OVERLAPS: &str = "&&";
pub(crate) const CAT: &str = "ARRAY_CAT";
pub(crate) const APPEND: &str = "ARRAY_APPEND";
pub(crate) const PREPEND: &str = "ARRAY_PREPEND";
/// Joins the texts that `string_agg` collected in an array.
pub(crate) const STRING_AGG: &str = "STRING_AGG";

/// Largest number of rows from one call of `generate_series`, which all take memory at once.
const MAX_SERIES: i128 = 1_000_000;

/// The functions for comparisons with `ANY` and `ALL`, besides `= ANY` and its opposite.
const QUANTIFIED: [(&str, BinaryOp, bool); 10] = [
    ("= ALL", BinaryOp::Eq, true),
    ("<> ANY", BinaryOp::NotEq, false),
    ("< ANY", BinaryOp::Lt, false),
    ("< ALL", BinaryOp::Lt, true),
    ("<= ANY", BinaryOp::LtEq, false),
    ("<= ALL", BinaryOp::LtEq, true),
    ("> ANY", BinaryOp::Gt, false),
    ("> ALL", BinaryOp::Gt, true),
    (">= ANY", BinaryOp::GtEq, false),
    (">= ALL", BinaryOp::GtEq, true),
];

/// Returns the name of the function for `op ANY`, or for `op ALL`.
pub(crate) fn quantified(op: BinaryOp, is_all: bool) -> Option<&'static str> {
    let mut all = QUANTIFIED.iter();
    all.find(|(_, o, all)| *o == op && *all == is_all)
        .map(|(name, ..)| *name)
}

/// The functions for the operators on patterns with `ANY` and `ALL`, where `~~` is `LIKE`.
const QUANTIFIED_PATTERNS: [(&str, &str, bool); 16] = [
    ("~~ ANY", "~~", false),
    ("~~ ALL", "~~", true),
    ("!~~ ANY", "!~~", false),
    ("!~~ ALL", "!~~", true),
    ("~~* ANY", "~~*", false),
    ("~~* ALL", "~~*", true),
    ("!~~* ANY", "!~~*", false),
    ("!~~* ALL", "!~~*", true),
    ("~ ANY", "~", false),
    ("~ ALL", "~", true),
    ("!~ ANY", "!~", false),
    ("!~ ALL", "!~", true),
    ("~* ANY", "~*", false),
    ("~* ALL", "~*", true),
    ("!~* ANY", "!~*", false),
    ("!~* ALL", "!~*", true),
];

/// Like [`quantified`], for an operator on patterns.
pub(crate) fn quantified_pattern(op: &str, is_all: bool) -> Option<&'static str> {
    let mut all = QUANTIFIED_PATTERNS.iter();
    all.find(|(_, o, all)| *o == op && *all == is_all)
        .map(|(name, ..)| *name)
}

pub(crate) fn is_quantified_pattern(name: &str) -> bool {
    QUANTIFIED_PATTERNS.iter().any(|(known, ..)| *known == name)
}

/// Whether this is the function of a comparison with `ANY` or `ALL`.
pub(crate) fn quantified_name(name: &str) -> bool {
    QUANTIFIED.iter().any(|(known, ..)| *known == name) || is_quantified_pattern(name)
}

/// What a function takes as an argument.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Arg {
    /// An array whose elements have the common type of all `Array` and `Element` arguments.
    Array,
    Element,
    Int,
    Text,
}

/// How a function treats its arguments.
pub(crate) struct Signature {
    pub args: &'static [Arg],
    /// How many of `args` are required.
    pub required: usize,
    /// Whether the arrays and elements must really have the same type, or only be comparable.
    pub same_type: bool,
}

/// Returns what a function takes, if its arguments are adapted to each other.
pub(crate) fn signature(name: &str) -> Option<Signature> {
    use Arg::{Array, Element, Int, Text};
    let (args, required, same_type): (&[Arg], _, _) = match name {
        CAT | CONTAINS | OVERLAPS => (&[Array, Array], 2, true),
        APPEND | "ARRAY_REMOVE" | "ARRAY_POSITIONS" => (&[Array, Element], 2, true),
        PREPEND => (&[Element, Array], 2, true),
        "ARRAY_POSITION" => (&[Array, Element, Int], 2, true),
        "ARRAY_TO_STRING" => (&[Array, Text, Text], 2, false),
        STRING_AGG => (&[Array, Text], 2, false),
        // With the subscripts or bounds of up to 6 dimensions.
        ASSIGN => (&[Array, Element, Int, Int, Int, Int, Int, Int], 3, true),
        ASSIGN_SLICE => (
            &[
                Array, Array, Int, Int, Int, Int, Int, Int, Int, Int, Int, Int, Int, Int,
            ],
            4,
            true,
        ),
        SLICE => (
            &[
                Array, Int, Int, Int, Int, Int, Int, Int, Int, Int, Int, Int, Int,
            ],
            3,
            false,
        ),
        "GENERATE_SERIES" | SERIES => (&[Int, Int, Int], 2, false),
        _ if quantified_name(name) => (&[Element, Array], 2, false),
        _ => return None,
    };
    Some(Signature {
        args,
        required,
        same_type,
    })
}

/// Returns the type of the result of an array function, or `None` if there is none by this name.
pub(crate) fn function_type(name: &str, args: &[DataType]) -> Option<DataType> {
    let first = args.first().copied().unwrap_or(DataType::Null);
    Some(match name {
        CONSTRUCTOR => collected_type(first),
        SUBSCRIPT | "UNNEST" => first.element().unwrap_or(DataType::Null),
        ANY | CONTAINS | OVERLAPS => DataType::Boolean,
        SUBSCRIPTS | SERIES | "ARRAY_POSITIONS" => DataType::Array(&DataType::Int64),
        "ARRAY_LENGTH"
        | "ARRAY_LOWER"
        | "ARRAY_UPPER"
        | "ARRAY_NDIMS"
        | "CARDINALITY"
        | "GENERATE_SUBSCRIPTS"
        | "GENERATE_SERIES"
        | "ARRAY_POSITION" => DataType::Int64,
        "ARRAY_TO_STRING" | "ARRAY_DIMS" | STRING_AGG => DataType::Text,
        SLICE | ASSIGN | ASSIGN_SLICE | CAT | APPEND | PREPEND | "ARRAY_REMOVE" => {
            let array = args.iter().find(|ty| ty.element().is_some()).copied();
            let element = args.iter().find(|ty| **ty != DataType::Null);
            array
                .or_else(|| element.and_then(|ty| ty.array_of()))
                .unwrap_or(DataType::Array(&DataType::Text))
        }
        _ if quantified_name(name) => DataType::Boolean,
        _ => return None,
    })
}

/// Calls an array function. Returns `None` if there is none by this name.
pub(crate) fn call(name: &str, args: &[Value]) -> Option<Result<Value>> {
    if matches!(name, "UNNEST" | "GENERATE_SUBSCRIPTS" | "GENERATE_SERIES") {
        return Some(Err(SqlError::Unsupported(format!(
            "{} is only supported as an item of a select list and in FROM",
            name.to_ascii_lowercase()
        ))));
    }
    if name == CONSTRUCTOR {
        return Some(construct(args));
    }
    if signature(name).is_some() {
        return Some(call_adapted(name, args));
    }
    if name == SUBSCRIPT {
        return Some(subscript(args));
    }
    let count = match name {
        ANY | SUBSCRIPTS | "ARRAY_LENGTH" | "ARRAY_LOWER" | "ARRAY_UPPER" => 2,
        "CARDINALITY" | "ARRAY_NDIMS" | "ARRAY_DIMS" => 1,
        _ => return None,
    };
    if args.len() != count {
        return Some(Err(SqlError::Parse(format!(
            "{name} takes {count} argument(s)"
        ))));
    }
    Some(call_checked(name, args))
}

/// The type of an array that is made of values of type `item`, which can be arrays themselves.
pub(crate) fn collected_type(item: DataType) -> DataType {
    match item {
        DataType::Array(_) => item,
        _ => (item.array_of()).unwrap_or(DataType::Array(&DataType::Text)),
    }
}

/// Makes an array of values of type `item`. If they are arrays, it has one more dimension.
pub(crate) fn collect(item: DataType, items: Vec<Value>) -> Result<ArrayValue> {
    let DataType::Array(element) = item else {
        return ArrayValue::new(item, items);
    };
    let mismatch = || {
        array_error("multidimensional arrays must have array expressions with matching dimensions")
    };
    let mut all = Vec::new();
    let mut dims: Option<Vec<usize>> = None;
    let count = items.len();
    for item in items {
        let Value::Array(array) = item else {
            return Err(mismatch());
        };
        if *dims.get_or_insert_with(|| array.dims.clone()) != array.dims {
            return Err(mismatch());
        }
        all.extend(array.items);
    }
    let mut dims = dims.unwrap_or_default();
    if !dims.is_empty() {
        dims.insert(0, count);
    }
    ArrayValue::with_dims(*element, all, dims)
}

fn array_error(msg: &str) -> SqlError {
    SqlError::Other {
        sqlstate: "2202E",
        msg: msg.into(),
    }
}

fn too_many_dimensions(count: usize) -> SqlError {
    SqlError::Other {
        sqlstate: "54000",
        msg: format!(
            "number of array dimensions ({count}) exceeds the maximum allowed ({MAX_DIMENSIONS})"
        ),
    }
}

fn integer(value: &Value) -> Result<Option<i64>> {
    match value {
        Value::Null => Ok(None),
        Value::Int64(n) => Ok(Some(*n)),
        other => Err(SqlError::TypeMismatch(format!(
            "expected an integer, got {}",
            other.data_type()
        ))),
    }
}

/// Returns the position in `items` of the element with these subscripts, if there is one.
fn position(dims: &[usize], subscripts: &[i64]) -> Option<usize> {
    if dims.len() != subscripts.len() {
        return None;
    }
    dims.iter()
        .zip(subscripts)
        .try_fold(0, |position, (len, n)| {
            let idx = usize::try_from(*n).ok()?.checked_sub(1)?;
            (idx < *len).then_some(position * len + idx)
        })
}

/// `array[1][2]`, which is NULL without such an element, or if the array has a different number of
/// dimensions.
fn subscript(args: &[Value]) -> Result<Value> {
    let Some((array, subscripts)) = args.split_first() else {
        return Err(SqlError::Internal("wrong number of arguments".into()));
    };
    let array = match array {
        Value::Null => return Ok(Value::Null),
        Value::Array(array) => array,
        other => return Err(not_an_array(other)),
    };
    let subscripts = (subscripts.iter())
        .map(integer)
        .collect::<Result<Option<Vec<_>>>>()?;
    let found = subscripts.and_then(|s| position(&array.dims, &s));
    Ok(found
        .and_then(|i| array.items.get(i))
        .cloned()
        .unwrap_or(Value::Null))
}

/// Returns `array` with another element at `subscripts`. One that is directly or further behind the
/// end of an array with one dimension makes it longer.
fn assign(array: &Value, value: &Value, subscripts: &[Value]) -> Result<Value> {
    let subscripts = assigned_subscripts(subscripts)?;
    let mut array = match array {
        Value::Array(array) => array.clone(),
        Value::Null => {
            let element = match value.data_type() {
                DataType::Null => DataType::Text,
                known => known,
            };
            ArrayValue::new(element, Vec::new())?
        }
        other => return Err(not_an_array(other)),
    };
    let out_of_range = || array_error("array subscript out of range");
    if array.items.is_empty() && subscripts.len() > 1 {
        if subscripts.iter().any(|n| *n != 1) {
            return Err(out_of_range());
        }
        array.items.push(Value::Null);
        array.dims = vec![1; subscripts.len()];
    }
    if let (0 | 1, [number]) = (array.dims.len(), subscripts.as_slice()) {
        let length = usize::try_from(*number).unwrap_or(0);
        if length == 0 {
            return Err(before_first());
        }
        array.extend_to(length)?;
    }
    if subscripts.len() != array.dims.len() {
        return Err(array_error("wrong number of array subscripts"));
    }
    let value = value.cast_to(array.element)?;
    let slot = position(&array.dims, &subscripts).and_then(|i| array.items.get_mut(i));
    *slot.ok_or_else(out_of_range)? = value;
    Ok(Value::Array(array))
}

fn assigned_subscripts(subscripts: &[Value]) -> Result<Vec<i64>> {
    (subscripts.iter())
        .map(integer)
        .collect::<Result<Option<Vec<_>>>>()?
        .ok_or_else(|| SqlError::Other {
            sqlstate: "22004",
            msg: "array subscript in assignment must not be null".into(),
        })
}

fn before_first() -> SqlError {
    SqlError::Unsupported("arrays with elements before number 1 are not supported".into())
}

/// Returns `array` with the first elements of `value` between the pairs of `bounds`. As in
/// PostgreSQL, NULL changes nothing, and only an array with one dimension can become longer.
fn assign_slice(array: &Value, value: &Value, bounds: &[Value]) -> Result<Value> {
    let numbers = assigned_subscripts(bounds)?;
    let new = match value {
        Value::Null => None,
        Value::Array(new) => Some(new),
        other => return Err(not_an_array(other)),
    };
    let mut array = match (array, new) {
        (Value::Array(array), _) => array.clone(),
        (Value::Null, Some(new)) => ArrayValue::new(new.element, Vec::new())?,
        (Value::Null, None) => return Ok(Value::Null),
        (other, _) => return Err(not_an_array(other)),
    };
    let Some(new) = new else {
        return Ok(Value::Array(array));
    };
    let given = numbers.len() / 2;
    let is_new = array.items.is_empty();
    if !is_new && given > array.dims.len() {
        return Err(array_error("wrong number of array subscripts"));
    }
    // Of each dimension, the elements to change, numbered from 0. Those without bounds are whole.
    let mut ranges: Vec<_> = array.dims.iter().map(|len| 0..*len).collect();
    ranges.resize(ranges.len().max(given), 0..0);
    for (range, &[from, to]) in ranges.iter_mut().zip(numbers.as_chunks::<2>().0) {
        // How the parser writes a bound that was left out.
        let (no_from, no_to) = (from == i64::MIN, to == i64::MAX);
        if is_new && (no_from || no_to) {
            return Err(array_error(
                "array slice subscript must provide both boundaries",
            ));
        }
        let from = if no_from { 1 } else { from };
        let to = match no_to {
            true => range.end,
            false => usize::try_from(to).unwrap_or(0),
        };
        let from = usize::try_from(from)
            .ok()
            .and_then(|n| n.checked_sub(1))
            .ok_or_else(before_first)?;
        if from >= to {
            return Err(array_error("upper bound cannot be less than lower bound"));
        }
        if (is_new && given > 1 && from > 0) || (array.dims.len() > 1 && to > range.end) {
            return Err(array_error("array subscript out of range"));
        }
        *range = from..to;
    }
    let wanted = (ranges.iter()).try_fold(1usize, |all, range| all.checked_mul(range.len()));
    if wanted.is_none_or(|wanted| wanted > new.items.len()) {
        return Err(array_error("source array too small"));
    }
    if let [range] = ranges.as_slice() {
        array.extend_to(range.end)?;
    } else if is_new {
        array.dims = ranges.iter().map(ExactSizeIterator::len).collect();
        array.items = vec![Value::Null; array.dims.iter().product()];
    }
    let mut new = new.items.iter();
    for idx in 0..array.items.len() {
        if array.is_within(idx, &ranges)
            && let (Some(slot), Some(item)) = (array.items.get_mut(idx), new.next())
        {
            *slot = item.cast_to(array.element)?;
        }
    }
    Ok(Value::Array(array))
}

/// Returns the part of `array` between the pairs of `bounds`. Dimensions without bounds stay whole.
fn slice(array: &ArrayValue, bounds: &[(i64, i64)]) -> Result<Value> {
    // Of each dimension, what is outside of the array is left out, and the rest numbered from 1.
    let mut ranges: Vec<_> = array.dims.iter().map(|len| 0..*len).collect();
    if bounds.len() > ranges.len() {
        ranges.clear();
    }
    for (range, (from, to)) in ranges.iter_mut().zip(bounds) {
        let from = usize::try_from((*from).max(1) - 1).unwrap_or(usize::MAX);
        let to = usize::try_from((*to).max(0)).unwrap_or(usize::MAX);
        *range = from..to.min(range.end);
    }
    let dims: Vec<_> = ranges.iter().map(ExactSizeIterator::len).collect();
    if ranges.is_empty() || dims.contains(&0) {
        return ArrayValue::new(array.element, Vec::new()).map(Value::Array);
    }
    let mut items = Vec::new();
    for (idx, item) in array.items.iter().enumerate() {
        if array.is_within(idx, &ranges) {
            items.push(item.clone());
        }
    }
    ArrayValue::with_dims(array.element, items, dims).map(Value::Array)
}

/// Joins two arrays. As in PostgreSQL, they have the same dimensions but for the first, or one is
/// like an element of the other.
fn concat(left: &ArrayValue, right: &ArrayValue) -> Result<Value> {
    let result = match (left.dims.as_slice(), right.dims.as_slice()) {
        (_, []) => Ok(left.clone()),
        ([], _) => Ok(right.clone()),
        (l, r) => {
            let (l_rest, r_rest) = (l.get(1..), r.get(1..));
            let first = |dims: &[usize]| dims.first().copied().unwrap_or(0);
            let (count, rest) = if l_rest == r_rest {
                (first(l) + first(r), l_rest)
            } else if l_rest == Some(r) {
                (first(l) + 1, l_rest)
            } else if r_rest == Some(l) {
                (first(r) + 1, r_rest)
            } else {
                return Err(array_error("cannot concatenate incompatible arrays"));
            };
            let dims = [&[count], rest.unwrap_or_default()].concat();
            let items = [left.items(), right.items()].concat();
            ArrayValue::with_dims(left.element, items, dims)
        }
    };
    result.map(Value::Array)
}

fn construct(args: &[Value]) -> Result<Value> {
    let mut types = args.iter().map(Value::data_type);
    let element = match types.find(|ty| *ty != DataType::Null) {
        Some(ty) => ty,
        None if args.is_empty() => {
            return Err(SqlError::TypeMismatch(
                "cannot determine the type of an empty array, write for example ARRAY[]::bigint[]"
                    .into(),
            ));
        }
        None => DataType::Text,
    };
    collect(element, args.to_vec()).map(Value::Array)
}

fn call_checked(name: &str, args: &[Value]) -> Result<Value> {
    let (array, other) = match args {
        [other, array] if name == ANY => (array, other),
        [array, other] => (array, other),
        [array] => (array, &Value::Boolean(true)),
        _ => return Err(SqlError::Internal("wrong number of arguments".into())),
    };
    let (items, dims) = match array {
        Value::Null => return Ok(Value::Null),
        Value::Array(array) => (&array.items, &array.dims),
        other => {
            return Err(SqlError::TypeMismatch(format!(
                "expected an array, got {}",
                other.data_type()
            )));
        }
    };
    let as_int =
        |n: usize| i64::try_from(n).map_err(|_| SqlError::Internal("array is too long".into()));
    match name {
        "CARDINALITY" => return as_int(items.len()).map(Value::Int64),
        "ARRAY_NDIMS" | "ARRAY_DIMS" if dims.is_empty() => return Ok(Value::Null),
        "ARRAY_NDIMS" => return as_int(dims.len()).map(Value::Int64),
        "ARRAY_DIMS" => {
            return Ok(Value::Text(
                dims.iter().map(|len| format!("[1:{len}]")).collect(),
            ));
        }
        _ => {}
    }
    if name == ANY {
        let mut found = Value::Boolean(false);
        for item in items {
            match other.sql_eq(item)? {
                Some(true) => return Ok(Value::Boolean(true)),
                Some(false) => {}
                None => found = Value::Null,
            }
        }
        return Ok(found);
    }
    let Some(number) = integer(other)? else {
        return Ok(Value::Null);
    };
    let dimension = usize::try_from(number).ok().and_then(|n| n.checked_sub(1));
    let length = match dimension.and_then(|idx| dims.get(idx)) {
        Some(length) => Some(as_int(*length)?),
        None => None,
    };
    if name == SUBSCRIPTS {
        let numbers = (1..=length.unwrap_or(0)).map(Value::Int64);
        return ArrayValue::new(DataType::Int64, numbers.collect()).map(Value::Array);
    }
    Ok(match (name, length) {
        (_, None) => Value::Null,
        ("ARRAY_LOWER", _) => Value::Int64(1),
        (_, Some(length)) => Value::Int64(length),
    })
}

fn not_an_array(found: &Value) -> SqlError {
    SqlError::TypeMismatch(format!("expected an array, got {}", found.data_type()))
}

/// Calls one of the functions with a [`signature`], whose arguments fit it.
fn call_adapted(name: &str, args: &[Value]) -> Result<Value> {
    let arg = |idx: usize| args.get(idx).unwrap_or(&Value::Null);
    let items = |idx: usize| match arg(idx) {
        Value::Null => Ok(None),
        Value::Array(array) => Ok(Some(array.items())),
        other => Err(not_an_array(other)),
    };
    // The elements for functions that only take arrays with one dimension, as in PostgreSQL.
    let flat = |idx: usize, error: fn() -> SqlError| match arg(idx) {
        Value::Array(array) if array.is_nested() => Err(error()),
        _ => items(idx),
    };
    let int = |idx: usize| integer(arg(idx));
    let text = |idx: usize| match arg(idx) {
        Value::Null => Ok(None),
        Value::Text(text) => Ok(Some(text.as_str())),
        other => Err(SqlError::TypeMismatch(format!(
            "expected a TEXT, got {}",
            other.data_type()
        ))),
    };
    match name {
        CAT => {
            match (arg(0), arg(1)) {
                (Value::Array(left), Value::Array(right)) => concat(left, right),
                // As in PostgreSQL, NULL adds nothing to an array.
                (Value::Null, other) | (other, _) => Ok(other.clone()),
            }
        }
        ASSIGN => assign(arg(0), arg(1), args.get(2..).unwrap_or_default()),
        ASSIGN_SLICE => assign_slice(arg(0), arg(1), args.get(2..).unwrap_or_default()),
        APPEND | PREPEND => {
            let (array, element) = if name == APPEND { (0, 1) } else { (1, 0) };
            let old = flat(array, || {
                array_error("argument must be empty or one-dimensional array")
            })?
            .unwrap_or_default();
            let new = std::slice::from_ref(arg(element));
            let all = if name == APPEND {
                [old, new].concat()
            } else {
                [new, old].concat()
            };
            match (arg(array), arg(element).data_type()) {
                (Value::Null, DataType::Null) => ArrayValue::new(DataType::Text, all),
                (Value::Null, element) => ArrayValue::new(element, all),
                (array, _) => return with_items(array, all),
            }
            .map(Value::Array)
        }
        "ARRAY_REMOVE" => match flat(0, not_searchable)? {
            Some(old) => {
                let kept = old.iter().filter(|item| !is_same(item, arg(1)));
                with_items(arg(0), kept.cloned().collect())
            }
            None => Ok(Value::Null),
        },
        "ARRAY_POSITION" | "ARRAY_POSITIONS" => {
            let start = match (args.len(), int(2)?) {
                (3, None) => {
                    return Err(SqlError::Other {
                        sqlstate: "22004",
                        msg: "initial position must not be null".into(),
                    });
                }
                (_, start) => start.unwrap_or(1).max(1),
            };
            let Some(items) = flat(0, not_searchable)? else {
                return Ok(Value::Null);
            };
            let mut found = (1i64..)
                .zip(items)
                .filter(|(number, item)| *number >= start && is_same(item, arg(1)))
                .map(|(number, _)| Value::Int64(number));
            if name == "ARRAY_POSITION" {
                return Ok(found.next().unwrap_or(Value::Null));
            }
            ArrayValue::new(DataType::Int64, found.collect()).map(Value::Array)
        }
        CONTAINS | OVERLAPS => {
            let (Some(left), Some(right)) = (items(0)?, items(1)?) else {
                return Ok(Value::Null);
            };
            // A NULL element is not equal to any other.
            let known: HashSet<_> = (left.iter())
                .filter(|item| !item.is_null())
                .map(|item| KeyValue(item.clone()))
                .collect();
            let mut right = right.iter();
            let is_known = |item: &Value| known.contains(&KeyValue(item.clone()));
            Ok(Value::Boolean(if name == CONTAINS {
                right.all(is_known)
            } else {
                right.any(is_known)
            }))
        }
        "ARRAY_TO_STRING" | STRING_AGG => {
            let (Some(items), Some(separator)) = (items(0)?, text(1)?) else {
                return Ok(Value::Null);
            };
            let null = text(2)?;
            if name == STRING_AGG && items.iter().all(Value::is_null) {
                return Ok(Value::Null);
            }
            let texts = items
                .iter()
                .filter_map(|item| item.to_pg_text().or_else(|| null.map(str::to_string)));
            Ok(Value::Text(texts.collect::<Vec<_>>().join(separator)))
        }
        SLICE => {
            let mut bounds = Vec::new();
            for idx in (1..args.len()).step_by(2) {
                match (int(idx)?, int(idx + 1)?) {
                    (Some(from), Some(to)) => bounds.push((from, to)),
                    _ => return Ok(Value::Null),
                }
            }
            match arg(0) {
                Value::Array(array) => slice(array, &bounds),
                Value::Null => Ok(Value::Null),
                other => Err(not_an_array(other)),
            }
        }
        SERIES => {
            let step = if args.len() == 3 { int(2)? } else { Some(1) };
            match (int(0)?, int(1)?, step) {
                (Some(from), Some(to), Some(step)) => series(from, to, step),
                _ => ArrayValue::new(DataType::Int64, Vec::new()),
            }
            .map(Value::Array)
        }
        _ => {
            let mut patterns = QUANTIFIED_PATTERNS.iter();
            if let Some((_, op, is_all)) = patterns.find(|(known, ..)| *known == name) {
                return match (arg(0), items(1)?) {
                    (_, None) => Ok(Value::Null),
                    (value, Some(items)) => {
                        combine(items, *is_all, |item| pattern::matches(op, value, item))
                    }
                };
            }
            let Some((_, op, is_all)) = QUANTIFIED.iter().find(|(known, ..)| *known == name) else {
                return Err(SqlError::Internal(format!("{name} is no array function")));
            };
            match items(1)? {
                Some(items) => compare_all(arg(0), *op, items, *is_all),
                None => Ok(Value::Null),
            }
        }
    }
}

/// Makes an array of the same type as `array`.
fn with_items(array: &Value, items: Vec<Value>) -> Result<Value> {
    match array {
        Value::Array(array) => ArrayValue::new(array.element, items).map(Value::Array),
        other => Err(not_an_array(other)),
    }
}

/// Whether two elements are not distinct, for which NULL equals NULL.
fn is_same(a: &Value, b: &Value) -> bool {
    match (a.is_null(), b.is_null()) {
        (false, false) => KeyValue(a.clone()) == KeyValue(b.clone()),
        (a_null, b_null) => a_null == b_null,
    }
}

fn series(from: i64, to: i64, step: i64) -> Result<ArrayValue> {
    if step == 0 {
        return Err(SqlError::InvalidParameter(
            "step size cannot equal zero".into(),
        ));
    }
    let (from, to, step) = (i128::from(from), i128::from(to), i128::from(step));
    let count = ((to - from) / step + 1).max(0);
    let is_empty = if step > 0 { from > to } else { from < to };
    if !is_empty && count > MAX_SERIES {
        return Err(SqlError::Other {
            sqlstate: "54000",
            msg: format!("generate_series cannot return more than {MAX_SERIES} rows"),
        });
    }
    let numbers = (0..if is_empty { 0 } else { count })
        .filter_map(|n| i64::try_from(from + n * step).ok())
        .map(Value::Int64);
    ArrayValue::new(DataType::Int64, numbers.collect())
}

/// Compares `value` with each of `items`. The result is that of joining the comparisons with
/// `AND` if `is_all`, or else with `OR`.
fn compare_all(value: &Value, op: BinaryOp, items: &[Value], is_all: bool) -> Result<Value> {
    combine(items, is_all, |item| {
        Ok(value.sql_cmp(item)?.map(|order| match op {
            BinaryOp::Eq => order.is_eq(),
            BinaryOp::NotEq => order.is_ne(),
            BinaryOp::Lt => order.is_lt(),
            BinaryOp::LtEq => order.is_le(),
            BinaryOp::Gt => order.is_gt(),
            _ => order.is_ge(),
        }))
    })
}

/// Joins what `test` says about each of `items` with `AND` if `is_all`, or else with `OR`.
fn combine(
    items: &[Value],
    is_all: bool,
    test: impl Fn(&Value) -> Result<Option<bool>>,
) -> Result<Value> {
    let mut result = Value::Boolean(is_all);
    for item in items {
        match test(item)? {
            Some(holds) if holds != is_all => return Ok(Value::Boolean(holds)),
            Some(_) => {}
            None => result = Value::Null,
        }
    }
    Ok(result)
}

/// Returns the OID of the elements of the array type `oid`.
pub fn element_oid(oid: i32) -> Option<i32> {
    let found = ARRAY_OIDS.iter().find(|(array, _)| *array == oid);
    found.map(|(_, element)| *element)
}

/// Returns the OID of the type for arrays of `element`.
pub const fn array_oid(element: DataType) -> i32 {
    match element {
        DataType::Boolean => 1000,
        DataType::Int64 => 1016,
        DataType::Float64 => 1022,
        DataType::Date => 1182,
        DataType::Time => 1183,
        DataType::Timestamp => 1115,
        DataType::TimestampTz => 1185,
        DataType::Interval => 1187,
        DataType::Char => 1002,
        DataType::Name => 1003,
        DataType::Oid => 1028,
        DataType::Text
        | DataType::Null
        | DataType::Int2Vector
        | DataType::Json
        | DataType::Reg(_)
        | DataType::Array(_) => 1009,
    }
}

/// Error for an array where only something that arrays can be made of will do.
pub fn nested() -> SqlError {
    SqlError::Unsupported("an array cannot be used as an element of an array here".into())
}

fn not_searchable() -> SqlError {
    SqlError::Unsupported(
        "searching for elements in multidimensional arrays is not supported".into(),
    )
}

/// The elements of an array in its text form, with `None` for NULL, and its dimensions.
type Parsed = (Vec<Option<String>>, Vec<usize>);

/// Splits the text form of an array into its elements.
pub fn parse(text: &str) -> Result<Parsed> {
    let malformed = || SqlError::InvalidValue(format!("malformed array literal: \"{text}\""));
    let trimmed = text.trim_matches(is_space);
    if trimmed.starts_with('[') {
        return Err(SqlError::Unsupported(
            "array literals with explicit bounds are not supported".into(),
        ));
    }
    let mut parser = Parser {
        chars: trimmed.chars().peekable(),
        elements: Vec::new(),
        dims: Vec::new(),
        is_complete: false,
    };
    match parser.braces(0) {
        Ok(()) if parser.chars.next().is_none() => {}
        Err(e @ SqlError::Other { .. }) => return Err(e),
        _ => return Err(malformed()),
    }
    if parser.elements.is_empty() {
        // `{{},{}}` has no elements either, but only one pair of braces may be left out.
        return Ok((Vec::new(), Vec::new()));
    }
    Ok((parser.elements, parser.dims))
}

struct Parser<'a> {
    chars: std::iter::Peekable<std::str::Chars<'a>>,
    elements: Vec<Option<String>>,
    /// The length of each dimension that has been read to its end once.
    dims: Vec<usize>,
    /// Whether the innermost braces have been reached, after which there are no deeper ones.
    is_complete: bool,
}

impl Parser<'_> {
    /// Reads `{...}` inside of `level` others. The caller words all errors but that of the depth.
    fn braces(&mut self, level: usize) -> Result<()> {
        let malformed = || SqlError::InvalidValue(String::new());
        if level >= MAX_DIMENSIONS {
            return Err(too_many_dimensions(level + 1));
        }
        self.skip_spaces();
        if self.chars.next() != Some('{') {
            return Err(malformed());
        }
        let is_first = self.dims.len() <= level;
        if is_first {
            if self.is_complete {
                return Err(malformed());
            }
            self.dims.push(0);
        }
        let mut count = 0;
        let mut has_nested = None;
        loop {
            self.skip_spaces();
            let next = *self.chars.peek().ok_or_else(malformed)?;
            if next == '}' && count == 0 {
                self.is_complete = true;
                self.chars.next();
                break;
            }
            let is_nested = next == '{';
            if *has_nested.get_or_insert(is_nested) != is_nested {
                return Err(malformed());
            }
            if is_nested {
                self.braces(level + 1)?;
            } else {
                // All elements are in the innermost braces.
                if self.dims.len() > level + 1 {
                    return Err(malformed());
                }
                let element = self.element().ok_or_else(malformed)?;
                self.elements.push(element);
                self.is_complete = true;
            }
            count += 1;
            self.skip_spaces();
            match self.chars.next() {
                Some(',') => {
                    self.skip_spaces();
                    if self.chars.peek() == Some(&'}') {
                        return Err(malformed());
                    }
                }
                Some('}') => break,
                _ => return Err(malformed()),
            }
        }
        let expected = self.dims.get_mut(level).ok_or_else(malformed)?;
        if is_first {
            *expected = count;
        }
        if *expected != count {
            return Err(malformed());
        }
        Ok(())
    }

    fn skip_spaces(&mut self) {
        while self.chars.next_if(|c| is_space(*c)).is_some() {}
    }

    /// Reads an element up to the comma or brace after it. Returns `None` if it is malformed.
    fn element(&mut self) -> Option<Option<String>> {
        let mut element = String::new();
        if self.chars.next_if_eq(&'"').is_some() {
            loop {
                match self.chars.next()? {
                    '"' => return Some(Some(element)),
                    '\\' => element.push(self.chars.next()?),
                    c => element.push(c),
                }
            }
        }
        // Length up to the last character that is not a space.
        let mut end = 0;
        while let Some(c) = self.chars.next_if(|c| !matches!(c, ',' | '}')) {
            match c {
                '{' | '"' => return None,
                '\\' => {
                    element.push(self.chars.next()?);
                    end = element.len();
                }
                c => {
                    element.push(c);
                    if !is_space(c) {
                        end = element.len();
                    }
                }
            }
        }
        element.truncate(end);
        if element.is_empty() {
            return None;
        }
        let is_null = element.eq_ignore_ascii_case("NULL");
        Some((!is_null).then_some(element))
    }
}

const fn is_space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0b' | '\x0c')
}

/// Writes the text form that [`parse`] reads.
pub fn write(elements: &[Option<String>], dims: &[usize]) -> String {
    if elements.is_empty() {
        return "{}".into();
    }
    // How many elements the braces of each dimension hold, from the inside.
    let mut sizes = Vec::with_capacity(dims.len());
    for len in dims.iter().rev() {
        sizes.push(sizes.last().unwrap_or(&1) * len);
    }
    let mut out = String::new();
    for (i, element) in elements.iter().enumerate() {
        let edges = sizes.iter().filter(|size| i % **size == 0).count();
        if i > 0 {
            out.push_str(&"}".repeat(edges));
            out.push(',');
        }
        out.push_str(&"{".repeat(edges));
        let Some(element) = element else {
            out.push_str("NULL");
            continue;
        };
        // As in PostgreSQL, only where they would be read differently without quotes.
        let is_plain = !element.is_empty()
            && !element.eq_ignore_ascii_case("NULL")
            && !element.contains(|c| is_space(c) || matches!(c, '{' | '}' | ',' | '"' | '\\'));
        if is_plain {
            out.push_str(element);
            continue;
        }
        out.push('"');
        for c in element.chars() {
            if matches!(c, '"' | '\\') {
                out.push('\\');
            }
            out.push(c);
        }
        out.push('"');
    }
    out.push_str(&"}".repeat(sizes.len()));
    out
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn literals_are_read_as_in_postgresql() {
        let read = |text: &str| {
            let (elements, dims) = parse(text).unwrap();
            assert_eq!(dims, [elements.len()]);
            let shown = elements.iter().map(|e| e.as_deref().unwrap_or("<null>"));
            shown.collect::<Vec<_>>().join("|")
        };
        assert_eq!(read("{1,2, 3 }"), "1|2|3");
        assert_eq!(
            read(" { a b , \"c, d\" ,null, \"null\",\"\"} "),
            "a b|c, d|<null>|null|"
        );
        assert_eq!(
            read(r#"{"a\"b\\c",d\,e,f\ ,\null}"#),
            r#"a"b\c|d,e|f |<null>"#
        );
        for empty in ["{}", " { } ", "{{},{}}"] {
            assert_eq!(parse(empty).unwrap(), (Vec::new(), Vec::new()));
        }
        for bad in [
            "",
            "1",
            "{",
            "{1",
            "{1,}",
            "{,1}",
            "{,}",
            "{1}x",
            "{\"a\"b}",
            "{a\"b\"}",
            "{\"a",
            "{a\\",
            "{a{b}}",
            "{{1},{2,3}}",
            "{{1},2}",
            "{1,{2}}",
            "{{1},{{2}}}",
            "{{{1}},{2}}",
            "{{1}",
            "{{1},}",
            "{{1},{}}",
            "{{},{1}}",
            "{{1}}}",
        ] {
            assert!(
                matches!(parse(bad), Err(SqlError::InvalidValue(_))),
                "{bad}"
            );
        }
        assert_eq!(parse("[0:1]={1,2}").unwrap_err().sqlstate(), "0A000");
        let deep = |depth| format!("{}1{}", "{".repeat(depth), "}".repeat(depth));
        assert_eq!(parse(&deep(6)).unwrap().1, [1; 6]);
        assert_eq!(parse(&deep(7)).unwrap_err().sqlstate(), "54000");
        assert_eq!(parse(&deep(100_000)).unwrap_err().sqlstate(), "54000");
    }

    #[test]
    fn every_array_type_has_its_oid() {
        for (array, element) in ARRAY_OIDS {
            assert_eq!(element_oid(array), Some(element));
        }
        for tag in 1..=9 {
            let element = DataType::from_tag(tag).unwrap();
            let array = element.array_of().unwrap();
            assert_eq!(element_oid(array.pg_oid()), Some(element.pg_oid()));
            assert_eq!(DataType::from_tag(array.tag()).unwrap(), array);
        }
        for tag in [0x3f, 0x40, 0x4a, 0x7f, 0x81, 0xc1, 0xff] {
            assert!(DataType::from_tag(tag).is_err(), "{tag}");
        }
    }

    #[test]
    fn written_arrays_read_back_the_same() {
        let elements = ["", "a", "NULL", " b ", "{\"c\\,", "h\u{e9}"].map(|e| Some(e.to_string()));
        let elements = [elements.as_slice(), &[None]].concat();
        let dims = vec![elements.len()];
        let text = write(&elements, &dims);
        assert_eq!(parse(&text).unwrap(), (elements, dims));
        assert_eq!(write(&[], &[]), "{}");
        assert_eq!(text, r#"{"",a,"NULL"," b ","{\"c\\,",hé,NULL}"#);
        for text in [
            "{{1,2,3},{4,5,6}}",
            "{{{1},{2}},{{3},{4}},{{5},{6}}}",
            "{{1}}",
        ] {
            let (elements, dims) = parse(text).unwrap();
            assert_eq!(write(&elements, &dims), text);
        }
    }
}
