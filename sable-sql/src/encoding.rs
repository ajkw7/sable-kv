use crate::array::ArrayValue;
use crate::datetime::Interval;
use crate::error::{Result, SqlError};
use crate::types::{DataType, Value, canonical_f64_bits};

/// Namespace byte for catalog metadata, table schemas, and rowid sequences.
pub const NS_CATALOG: u8 = 0x01;
/// Namespace byte for table row entries keyed by primary key tuple.
pub const NS_ROW: u8 = 0x02;
/// Namespace byte for secondary index entries (`idx_vals || pk_vals`).
pub const NS_INDEX: u8 = 0x03;
/// Namespace byte for unique index sentinels (`idx_vals`, written only when non-NULL).
pub const NS_UNIQUE_SENTINEL: u8 = 0x04;

/// Key storing `CatalogMeta` (`next_table_id`, `next_index_id`).
#[must_use]
pub fn catalog_meta_key() -> Vec<u8> {
    vec![NS_CATALOG, b'm']
}

/// Prefix matching all catalog table schema records.
#[must_use]
pub fn catalog_table_prefix() -> Vec<u8> {
    vec![NS_CATALOG, b't']
}

/// Key storing the serialized `TableSchema` for `name`.
#[must_use]
pub fn catalog_table_key(name: &str) -> Vec<u8> {
    let mut key = Vec::with_capacity(2 + name.len());
    key.push(NS_CATALOG);
    key.push(b't');
    key.extend_from_slice(name.as_bytes());
    key
}

/// Key storing the monotonic hidden rowid counter for `table_id`.
#[must_use]
pub fn table_seq_key(table_id: u32) -> Vec<u8> {
    let mut key = Vec::with_capacity(6);
    key.push(NS_CATALOG);
    key.push(b's');
    key.extend_from_slice(&table_id.to_be_bytes());
    key
}

/// Key storing the state of a sequence. `created` keeps those apart that got the same id.
#[must_use]
pub fn sequence_key(id: u32, created: i64) -> Vec<u8> {
    let mut key = vec![NS_CATALOG, b'q'];
    key.extend_from_slice(&id.to_be_bytes());
    key.extend_from_slice(&created.to_be_bytes());
    key
}

/// Key that never has a value. Removing the key `values` of a table writes it, so that this
/// conflicts with transactions that add a reference to it. `key` is an index, or 0 for the
/// primary key.
#[must_use]
pub fn foreign_key_marker(table_id: u32, key: u32, values: &[Value]) -> Vec<u8> {
    let mut marker = vec![NS_CATALOG, b'f'];
    marker.extend_from_slice(&table_id.to_be_bytes());
    marker.extend_from_slice(&key.to_be_bytes());
    encode_memcomparable_tuple(&mut marker, values);
    marker
}

/// Prefix matching all rows of `table_id`.
#[must_use]
pub fn table_row_prefix(table_id: u32) -> Vec<u8> {
    let mut key = Vec::with_capacity(5);
    key.push(NS_ROW);
    key.extend_from_slice(&table_id.to_be_bytes());
    key
}

/// Full row key: `[NS_ROW] || table_id_be || memcomparable(pk_vals)`.
#[must_use]
pub fn encode_row_key(table_id: u32, pk_vals: &[Value]) -> Vec<u8> {
    let mut key = table_row_prefix(table_id);
    encode_memcomparable_tuple(&mut key, pk_vals);
    key
}

/// Prefix matching all entries of `(table_id, index_id)`.
#[must_use]
pub fn index_prefix(table_id: u32, index_id: u32) -> Vec<u8> {
    let mut key = Vec::with_capacity(9);
    key.push(NS_INDEX);
    key.extend_from_slice(&table_id.to_be_bytes());
    key.extend_from_slice(&index_id.to_be_bytes());
    key
}

/// Full secondary index key: `[NS_INDEX] || table_id || index_id || memcomparable(idx_vals) || memcomparable(pk_vals)`.
#[must_use]
pub fn encode_index_key(
    table_id: u32,
    index_id: u32,
    idx_vals: &[Value],
    pk_vals: &[Value],
) -> Vec<u8> {
    let mut key = index_prefix(table_id, index_id);
    encode_memcomparable_tuple(&mut key, idx_vals);
    encode_memcomparable_tuple(&mut key, pk_vals);
    key
}

/// Prefix matching all unique sentinels for `(table_id, index_id)`.
#[must_use]
pub fn unique_sentinel_prefix(table_id: u32, index_id: u32) -> Vec<u8> {
    let mut key = Vec::with_capacity(9);
    key.push(NS_UNIQUE_SENTINEL);
    key.extend_from_slice(&table_id.to_be_bytes());
    key.extend_from_slice(&index_id.to_be_bytes());
    key
}

/// Full unique sentinel key: `[NS_UNIQUE_SENTINEL] || table_id || index_id || memcomparable(idx_vals)`.
#[must_use]
pub fn encode_unique_sentinel_key(table_id: u32, index_id: u32, idx_vals: &[Value]) -> Vec<u8> {
    let mut key = unique_sentinel_prefix(table_id, index_id);
    encode_memcomparable_tuple(&mut key, idx_vals);
    key
}

/// Tag of an array in a key, and what stands before each element and at the end. Their order
/// matters.
const ARRAY: u8 = 0x0A;
const ARRAY_END: u8 = 0x00;
const ARRAY_ITEM: u8 = 0x01;
const ARRAY_NULL: u8 = 0x02;
/// Follows the end of an array with more than one dimension, before their number and lengths. No
/// value begins with it, so an array with one dimension comes first if the elements are the same.
const ARRAY_DIMS: u8 = 0xFF;

/// Set in the tag of an array in a row that has more than one dimension, whose lengths follow.
const NESTED_TAG: u8 = 0x80;

/// Encodes a single [`Value`] in an order-preserving (memcomparable) byte format.
pub fn encode_memcomparable_value(out: &mut Vec<u8>, value: &Value) {
    match value {
        Value::Null => out.push(0x00),
        Value::Boolean(b) => {
            out.push(0x01);
            out.push(u8::from(*b));
        }
        Value::Int64(n) => {
            out.push(0x02);
            let encoded = (*n as u64) ^ (1u64 << 63);
            out.extend_from_slice(&encoded.to_be_bytes());
        }
        Value::Float64(f) => {
            out.push(0x03);
            let bits = canonical_f64_bits(*f);
            let encoded = if (bits & (1u64 << 63)) == 0 {
                bits ^ (1u64 << 63)
            } else {
                !bits
            };
            out.extend_from_slice(&encoded.to_be_bytes());
        }
        Value::Text(s) => {
            out.push(0x04);
            for &b in s.as_bytes() {
                if b == 0x00 {
                    out.push(0x00);
                    out.push(0xFF);
                } else {
                    out.push(b);
                }
            }
            out.push(0x00);
            out.push(0x00);
        }
        Value::Date(days) => encode_ordered(out, 0x05, i64::from(*days)),
        Value::Time(micros) => encode_ordered(out, 0x06, *micros),
        Value::Timestamp(micros) => encode_ordered(out, 0x07, *micros),
        Value::TimestampTz(micros) => encode_ordered(out, 0x08, *micros),
        // Not used, since no column has this type.
        Value::Interval(interval) => {
            for part in [
                interval.months.into(),
                interval.days.into(),
                interval.micros,
            ] {
                encode_ordered(out, 0x09, part);
            }
        }
        // The type of the elements is the same for all arrays in a column. No element begins
        // like another one or like the end, so the first byte that differs decides as it does
        // for `ArrayValue`: an array comes after those that it begins with, and a NULL element
        // after all others. The dimensions only matter if all elements are the same.
        Value::Array(array) => {
            out.push(ARRAY);
            out.push(array.element().tag());
            for item in array.items() {
                if item.is_null() {
                    out.push(ARRAY_NULL);
                } else {
                    out.push(ARRAY_ITEM);
                    encode_memcomparable_value(out, item);
                }
            }
            out.push(ARRAY_END);
            if array.is_nested() {
                out.extend_from_slice(&[ARRAY_DIMS, array.dims().len() as u8]);
                for len in array.dims() {
                    out.extend_from_slice(&(*len as u32).to_be_bytes());
                }
            }
        }
    }
}

fn encode_ordered(out: &mut Vec<u8>, tag: u8, number: i64) {
    out.push(tag);
    out.extend_from_slice(&((number as u64) ^ (1u64 << 63)).to_be_bytes());
}

/// Decodes one memcomparable [`Value`], returning `(value, remaining_slice)`.
pub fn decode_memcomparable_value(input: &[u8]) -> Result<(Value, &[u8])> {
    let (tag_slice, rest) = input
        .split_at_checked(1)
        .ok_or_else(|| SqlError::Internal("unexpected EOF decoding memcomparable tag".into()))?;
    let tag = tag_slice.first().copied().unwrap_or(0);
    match tag {
        0x00 => Ok((Value::Null, rest)),
        0x01 => {
            let (b_slice, tail) = rest
                .split_at_checked(1)
                .ok_or_else(|| SqlError::Internal("unexpected EOF decoding bool".into()))?;
            let b = b_slice.first().copied().unwrap_or(0);
            Ok((Value::Boolean(b != 0), tail))
        }
        0x02 => {
            let (bytes, tail) = rest
                .split_at_checked(8)
                .ok_or_else(|| SqlError::Internal("unexpected EOF decoding i64".into()))?;
            let arr: [u8; 8] = bytes
                .try_into()
                .map_err(|_| SqlError::Internal("invalid i64 bytes".into()))?;
            let encoded = u64::from_be_bytes(arr);
            let n = (encoded ^ (1u64 << 63)) as i64;
            Ok((Value::Int64(n), tail))
        }
        0x03 => {
            let (bytes, tail) = rest
                .split_at_checked(8)
                .ok_or_else(|| SqlError::Internal("unexpected EOF decoding f64".into()))?;
            let arr: [u8; 8] = bytes
                .try_into()
                .map_err(|_| SqlError::Internal("invalid f64 bytes".into()))?;
            let encoded = u64::from_be_bytes(arr);
            let bits = if (encoded & (1u64 << 63)) != 0 {
                encoded ^ (1u64 << 63)
            } else {
                !encoded
            };
            Ok((Value::Float64(f64::from_bits(bits)), tail))
        }
        0x04 => {
            let mut out = Vec::new();
            let mut i = 0usize;
            while let Some(&b) = rest.get(i) {
                if b == 0x00 {
                    let next = rest.get(i + 1).copied().ok_or_else(|| {
                        SqlError::Internal("truncated escape sequence in memcomparable text".into())
                    })?;
                    if next == 0x00 {
                        let s = String::from_utf8(out).map_err(|e| {
                            SqlError::Internal(format!("invalid UTF-8 in key: {e}"))
                        })?;
                        let (_, tail) = rest
                            .split_at_checked(i + 2)
                            .ok_or_else(|| SqlError::Internal("invalid text slice tail".into()))?;
                        return Ok((Value::Text(s), tail));
                    } else if next == 0xFF {
                        out.push(0x00);
                        i += 2;
                    } else {
                        return Err(SqlError::Internal(format!(
                            "invalid escape byte in memcomparable text: {next:#x}"
                        )));
                    }
                } else {
                    out.push(b);
                    i += 1;
                }
            }
            Err(SqlError::Internal(
                "unterminated memcomparable text value".into(),
            ))
        }
        0x05..=0x08 => {
            let mut tail = rest;
            let encoded = u64::from_be_bytes(read_fixed::<8>(&mut tail)?);
            let number = (encoded ^ (1u64 << 63)) as i64;
            let value = match tag {
                0x05 => Value::Date(
                    i32::try_from(number)
                        .map_err(|_| SqlError::Internal("invalid date in key".into()))?,
                ),
                0x06 => Value::Time(number),
                0x07 => Value::Timestamp(number),
                _ => Value::TimestampTz(number),
            };
            Ok((value, tail))
        }
        ARRAY => decode_memcomparable_array(rest),
        other => Err(SqlError::Internal(format!(
            "invalid memcomparable tag: {other:#x}"
        ))),
    }
}

/// Decodes the rest of an array after its tag.
fn decode_memcomparable_array(mut input: &[u8]) -> Result<(Value, &[u8])> {
    let invalid = || SqlError::Internal("invalid array in key".into());
    let element = DataType::from_tag(read_u8(&mut input)?)?;
    if element.array_of().is_none() {
        return Err(invalid());
    }
    let mut items = Vec::new();
    loop {
        match read_u8(&mut input)? {
            ARRAY_END => break,
            ARRAY_NULL => items.push(Value::Null),
            // Checked before decoding, so that a broken key cannot nest arrays.
            ARRAY_ITEM if input.first() == Some(&element.tag()) => {
                let (item, rest) = decode_memcomparable_value(input)?;
                items.push(item);
                input = rest;
            }
            _ => return Err(invalid()),
        }
    }
    let Some((&ARRAY_DIMS, mut input)) = input.split_first() else {
        return Ok((Value::Array(ArrayValue::new(element, items)?), input));
    };
    let count = read_u8(&mut input)?;
    let dims = (0..count)
        .map(|_| Ok(u32::from_be_bytes(read_fixed::<4>(&mut input)?) as usize))
        .collect::<Result<Vec<_>>>()?;
    let array = ArrayValue::with_dims(element, items, dims)?;
    if !array.is_nested() {
        return Err(invalid());
    }
    Ok((Value::Array(array), input))
}

/// Encodes a tuple of values sequentially in memcomparable format.
pub fn encode_memcomparable_tuple(out: &mut Vec<u8>, values: &[Value]) {
    for v in values {
        encode_memcomparable_value(out, v);
    }
}

/// Decodes `count` memcomparable values, returning `(values, remaining_slice)`.
pub fn decode_memcomparable_tuple(mut input: &[u8], count: usize) -> Result<(Vec<Value>, &[u8])> {
    let mut values = Vec::with_capacity(count);
    for _ in 0..count {
        let (v, rest) = decode_memcomparable_value(input)?;
        values.push(v);
        input = rest;
    }
    Ok((values, input))
}

/// Decodes the trailing primary key tuple from a secondary index key.
pub fn decode_pk_from_index_key(
    key: &[u8],
    index_col_count: usize,
    pk_col_count: usize,
) -> Result<Vec<Value>> {
    let (_, after_header) = key
        .split_at_checked(9)
        .ok_or_else(|| SqlError::Internal("index key shorter than 9-byte header".into()))?;
    let (_, after_idx) = decode_memcomparable_tuple(after_header, index_col_count)?;
    let (pk_vals, _) = decode_memcomparable_tuple(after_idx, pk_col_count)?;
    Ok(pk_vals)
}

/// Computes the smallest byte vector strictly greater than all keys starting with `prefix`.
/// Returns `None` if `prefix` is empty or consists solely of `0xFF` bytes.
#[must_use]
pub fn increment_prefix(prefix: &[u8]) -> Option<Vec<u8>> {
    let mut out = prefix.to_vec();
    while let Some(last) = out.last_mut() {
        if *last < 0xFF {
            *last += 1;
            return Some(out);
        }
        out.pop();
    }
    None
}

/// Returns the end of the range of keys that begin with exactly the encoded values in `prefix`,
/// whatever values follow. [`increment_prefix`] would let in arrays that have the same elements as
/// one at the end of `prefix`, but more dimensions.
#[must_use]
pub fn end_of_values(prefix: &[u8]) -> Vec<u8> {
    [prefix, &[ARRAY_DIMS]].concat()
}

/// Encodes a row (`&[Value]`) into a compact deterministic byte vector.
#[must_use]
pub fn encode_row(values: &[Value]) -> Vec<u8> {
    let mut out = Vec::new();
    let len = values.len() as u32;
    out.extend_from_slice(&len.to_le_bytes());
    for v in values {
        encode_row_value(&mut out, v);
    }
    out
}

/// Encodes a value after the tag of its type. An array has the number of its elements and then
/// each of them in the same way, with the tag of its type or of NULL.
pub(crate) fn encode_row_value(out: &mut Vec<u8>, v: &Value) {
    let tag = v.data_type().tag();
    match v {
        Value::Array(array) if array.is_nested() => {
            out.extend_from_slice(&[tag | NESTED_TAG, array.dims().len() as u8]);
            for len in array.dims() {
                out.extend_from_slice(&(*len as u32).to_le_bytes());
            }
        }
        _ => out.push(tag),
    }
    match v {
        Value::Null => {}
        Value::Boolean(b) => out.push(u8::from(*b)),
        Value::Int64(n) => out.extend_from_slice(&n.to_le_bytes()),
        Value::Float64(f) => out.extend_from_slice(&f.to_bits().to_le_bytes()),
        Value::Text(s) => {
            let bytes = s.as_bytes();
            let slen = bytes.len() as u32;
            out.extend_from_slice(&slen.to_le_bytes());
            out.extend_from_slice(bytes);
        }
        Value::Date(days) => out.extend_from_slice(&days.to_le_bytes()),
        Value::Time(micros) | Value::Timestamp(micros) | Value::TimestampTz(micros) => {
            out.extend_from_slice(&micros.to_le_bytes());
        }
        Value::Interval(interval) => {
            out.extend_from_slice(&interval.months.to_le_bytes());
            out.extend_from_slice(&interval.days.to_le_bytes());
            out.extend_from_slice(&interval.micros.to_le_bytes());
        }
        Value::Array(array) => {
            out.extend_from_slice(&(array.items().len() as u32).to_le_bytes());
            for item in array.items() {
                encode_row_value(out, item);
            }
        }
    }
}

/// Decodes a row previously encoded with [`encode_row`].
pub fn decode_row(input: &[u8]) -> Result<Vec<Value>> {
    let mut cur = input;
    let count = read_u32(&mut cur)? as usize;
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        out.push(decode_row_value(&mut cur)?);
    }
    Ok(out)
}

pub(crate) fn decode_row_value(cur: &mut &[u8]) -> Result<Value> {
    let mut tag = read_u8(cur)?;
    let mut dims = None;
    if tag & NESTED_TAG != 0 {
        tag &= !NESTED_TAG;
        let lengths = (0..read_u8(cur)?).map(|_| read_u32(cur).map(|len| len as usize));
        dims = Some(lengths.collect::<Result<Vec<_>>>()?);
    }
    let ty = DataType::from_tag(tag)?;
    if dims.is_some() && ty.element().is_none() {
        return Err(SqlError::Internal("only an array has dimensions".into()));
    }
    Ok(match ty {
        DataType::Null => Value::Null,
        DataType::Boolean => Value::Boolean(read_u8(cur)? != 0),
        DataType::Int64 => Value::Int64(i64::from_le_bytes(read_fixed::<8>(cur)?)),
        DataType::Float64 => {
            Value::Float64(f64::from_bits(u64::from_le_bytes(read_fixed::<8>(cur)?)))
        }
        DataType::Text => {
            let len = read_u32(cur)? as usize;
            let (bytes, rest) = cur.split_at_checked(len).ok_or_else(|| {
                SqlError::Internal("unexpected EOF decoding text row field".into())
            })?;
            *cur = rest;
            let s = String::from_utf8(bytes.to_vec())
                .map_err(|e| SqlError::Internal(format!("invalid UTF-8 in row: {e}")))?;
            Value::Text(s)
        }
        DataType::Date => Value::Date(i32::from_le_bytes(read_fixed::<4>(cur)?)),
        DataType::Time => Value::Time(i64::from_le_bytes(read_fixed::<8>(cur)?)),
        DataType::Timestamp => Value::Timestamp(i64::from_le_bytes(read_fixed::<8>(cur)?)),
        DataType::TimestampTz => Value::TimestampTz(i64::from_le_bytes(read_fixed::<8>(cur)?)),
        DataType::Interval => Value::Interval(Interval {
            months: i32::from_le_bytes(read_fixed::<4>(cur)?),
            days: i32::from_le_bytes(read_fixed::<4>(cur)?),
            micros: i64::from_le_bytes(read_fixed::<8>(cur)?),
        }),
        DataType::Array(element) => {
            let count = read_u32(cur)?;
            let mut items = Vec::new();
            for _ in 0..count {
                let item = decode_row_value(cur)?;
                if !item.is_null() && item.data_type() != *element {
                    return Err(SqlError::Internal("wrong type of an array element".into()));
                }
                items.push(item);
            }
            Value::Array(match dims {
                Some(dims) => ArrayValue::with_dims(*element, items, dims)?,
                None => ArrayValue::new(*element, items)?,
            })
        }
        DataType::Oid
        | DataType::Name
        | DataType::Json
        | DataType::Char
        | DataType::Int2Vector
        | DataType::Reg(_) => {
            return Err(SqlError::Internal(format!(
                "a row cannot hold a value of type {ty}"
            )));
        }
    })
}

pub(crate) fn read_u8(cur: &mut &[u8]) -> Result<u8> {
    let (h, t) = cur
        .split_at_checked(1)
        .ok_or_else(|| SqlError::Internal("unexpected EOF reading u8".into()))?;
    *cur = t;
    h.first()
        .copied()
        .ok_or_else(|| SqlError::Internal("unexpected EOF reading u8".into()))
}

pub(crate) fn read_u32(cur: &mut &[u8]) -> Result<u32> {
    Ok(u32::from_le_bytes(read_fixed::<4>(cur)?))
}

fn read_fixed<const N: usize>(cur: &mut &[u8]) -> Result<[u8; N]> {
    let (h, t) = cur
        .split_at_checked(N)
        .ok_or_else(|| SqlError::Internal("unexpected EOF reading fixed bytes".into()))?;
    *cur = t;
    h.try_into()
        .map_err(|_| SqlError::Internal("invalid fixed byte slice".into()))
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
mod tests {
    use super::*;
    use crate::types::KeyValue;

    fn enc(v: Value) -> Vec<u8> {
        let mut out = Vec::new();
        encode_memcomparable_value(&mut out, &v);
        out
    }

    #[test]
    fn memcomparable_ordering_all_types() {
        let ints = [i64::MIN, -1000, -1, 0, 1, 1000, i64::MAX];
        for w in ints.windows(2) {
            assert!(enc(Value::Int64(w[0])) < enc(Value::Int64(w[1])));
        }
        for n in ints {
            let bytes = enc(Value::Int64(n));
            let (dec, rest) = decode_memcomparable_value(&bytes).unwrap();
            assert!(rest.is_empty());
            assert_eq!(dec, Value::Int64(n));
        }

        let floats = [
            f64::NEG_INFINITY,
            -1e100,
            -1.5,
            -0.0,
            1.5,
            1e100,
            f64::INFINITY,
        ];
        assert_eq!(enc(Value::Float64(-0.0)), enc(Value::Float64(0.0)));
        for w in floats.windows(2) {
            assert!(
                enc(Value::Float64(w[0])) < enc(Value::Float64(w[1])),
                "{} vs {}",
                w[0],
                w[1]
            );
        }
        for f in floats {
            let bytes = enc(Value::Float64(f));
            let (dec, rest) = decode_memcomparable_value(&bytes).unwrap();
            assert!(rest.is_empty());
            assert_eq!(dec, Value::Float64(f));
        }

        let texts = ["", "\0", "\0a", "a", "a\0", "a\0b", "ab", "b"];
        for w in texts.windows(2) {
            assert!(
                enc(Value::Text(w[0].into())) < enc(Value::Text(w[1].into())),
                "{:?} vs {:?}",
                w[0],
                w[1]
            );
        }
        for t in texts {
            let bytes = enc(Value::Text(t.into()));
            let (dec, rest) = decode_memcomparable_value(&bytes).unwrap();
            assert!(rest.is_empty());
            assert_eq!(dec, Value::Text(t.into()));
        }

        assert!(enc(Value::Null) < enc(Value::Boolean(false)));
        assert!(enc(Value::Boolean(false)) < enc(Value::Boolean(true)));
        assert!(enc(Value::Boolean(true)) < enc(Value::Int64(i64::MIN)));
        assert!(enc(Value::Int64(i64::MAX)) < enc(Value::Float64(f64::NEG_INFINITY)));
        assert!(enc(Value::Float64(f64::INFINITY)) < enc(Value::Text("".into())));
    }

    #[test]
    fn arrays_in_keys_keep_their_order() {
        let texts = ["", "\0", "\0\u{1}", "a", "a\0", "a\0b", "ab", "\u{e9}"];
        let columns: [(DataType, Vec<Value>); 8] = [
            (DataType::Boolean, [false, true].map(Value::Boolean).into()),
            (
                DataType::Int64,
                [i64::MIN, -1, 0, 1, 255, 256, i64::MAX]
                    .map(Value::Int64)
                    .into(),
            ),
            (
                DataType::Float64,
                [f64::NEG_INFINITY, -1.5, -0.0, 0.0, 2.5, f64::NAN]
                    .map(Value::Float64)
                    .into(),
            ),
            (DataType::Text, texts.map(|t| Value::Text(t.into())).into()),
            (DataType::Date, [-800_000, -1, 0, 1].map(Value::Date).into()),
            (DataType::Time, [0, 1].map(Value::Time).into()),
            (DataType::Timestamp, [-1, 0, 1].map(Value::Timestamp).into()),
            (
                DataType::TimestampTz,
                [-1, 0, 1].map(Value::TimestampTz).into(),
            ),
        ];
        for (element, mut items) in columns {
            items.push(Value::Null);
            // All arrays with up to three of these elements.
            let mut lists = vec![Vec::new()];
            let mut start = 0;
            for _ in 0..3 {
                let end = lists.len();
                for i in start..end {
                    for item in &items {
                        lists.push([&lists[i][..], std::slice::from_ref(item)].concat());
                    }
                }
                start = end;
            }
            let shapes: [&[usize]; 9] = [
                &[1, 1],
                &[1, 2],
                &[2, 1],
                &[1, 3],
                &[3, 1],
                &[1, 1, 1],
                &[1, 1, 2],
                &[2, 1, 1],
                &[1, 1, 1, 1, 1, 3],
            ];
            let nested = lists.iter().flat_map(|list| {
                (shapes.iter())
                    .filter(|dims| dims.iter().product::<usize>() == list.len())
                    // Enough to see how the shapes and the elements work together.
                    .filter(|_| list.len() < 3 || list.iter().any(Value::is_null))
                    .map(|dims| ArrayValue::with_dims(element, list.clone(), dims.to_vec()))
            });
            let arrays: Vec<_> = nested
                .chain((lists.iter()).map(|list| ArrayValue::new(element, list.clone())))
                .map(|array| Value::Array(array.unwrap()))
                .map(|array| (enc(array.clone()), KeyValue(array)))
                .collect();
            let tails = [&[][..], &[0x00], &[0x0a, 2, 0]];
            let followed: Vec<_> = (arrays.iter())
                .map(|(bytes, _)| tails.map(|tail| [bytes, tail].concat()))
                .collect();
            for (bytes, array) in &arrays {
                // What follows in a composite key does not matter.
                for tail in [&[][..], &[0x00], &[0x02, 0xff]] {
                    let key = [bytes, tail].concat();
                    let (decoded, rest) = decode_memcomparable_value(&key).unwrap();
                    assert_eq!(rest, tail);
                    assert_eq!(decoded.data_type().element(), Some(element));
                    assert_eq!(enc(decoded.clone()), *bytes);
                    assert_eq!(KeyValue(decoded), *array);
                }
                let end = end_of_values(bytes);
                for ((other_bytes, other), keys) in arrays.iter().zip(&followed) {
                    assert_eq!(
                        bytes.cmp(other_bytes),
                        array.cmp(other),
                        "{array:?} {other:?}"
                    );
                    // What begins with these values is in their range, and nothing else is.
                    for key in keys {
                        let is_inside = *bytes <= *key && *key < end;
                        assert_eq!(is_inside, bytes == other_bytes, "{array:?} {other:?}");
                    }
                }
            }
        }
    }

    /// Databases contain these bytes, so they must never change.
    #[test]
    fn the_encoding_of_arrays_in_keys_is_fixed() {
        let items = vec![Value::Text("a\0".into()), Value::Null];
        let array = Value::Array(ArrayValue::new(DataType::Text, items).unwrap());
        assert_eq!(
            enc(array),
            [0x0a, 4, 1, 4, b'a', 0x00, 0xff, 0x00, 0x00, 2, 0]
        );
        let items = vec![Value::Boolean(true), Value::Null];
        let array =
            Value::Array(ArrayValue::with_dims(DataType::Boolean, items, vec![2, 1]).unwrap());
        assert_eq!(
            enc(array),
            [0x0a, 1, 1, 1, 1, 2, 0, 0xff, 2, 0, 0, 0, 2, 0, 0, 0, 1]
        );
        for broken in [
            &[0x0a][..],
            &[0x0a, 2],
            &[0x0a, 0, 0],
            &[0x0a, 0x42, 0],
            &[0x0a, 0x42, 1, 0x0a, 2, 0, 0],
            &[0x0a, 2, 2],
            &[0x0a, 2, 3, 0],
            &[0x0a, 2, 1, 1, 1, 0],
            &[0x0a, 2, 1, 2, 0, 0],
            &[0x0a, 1, 2, 0, 0xff],
            &[0x0a, 1, 2, 0, 0xff, 0],
            &[0x0a, 1, 2, 0, 0xff, 1, 0, 0, 0, 1],
            &[0x0a, 1, 2, 0, 0xff, 2, 0, 0, 0, 1],
            &[0x0a, 1, 2, 0, 0xff, 2, 0, 0, 0, 1, 0, 0, 0, 2],
            &[0x0a, 1, 0, 0xff, 2, 0, 0, 0, 0, 0, 0, 0, 0],
        ] {
            assert!(decode_memcomparable_value(broken).is_err(), "{broken:?}");
        }
    }

    #[test]
    fn composite_index_key_roundtrip() {
        let idx_vals = vec![Value::Text("us\0east".into()), Value::Int64(-42)];
        let pk_vals = vec![Value::Int64(1001), Value::Boolean(true)];
        let key = encode_index_key(7, 3, &idx_vals, &pk_vals);
        let decoded_pk = decode_pk_from_index_key(&key, idx_vals.len(), pk_vals.len()).unwrap();
        assert_eq!(decoded_pk, pk_vals);
    }

    #[test]
    fn increment_prefix_edges() {
        assert_eq!(increment_prefix(&[0x01, 0x02]), Some(vec![0x01, 0x03]));
        assert_eq!(increment_prefix(&[0x01, 0xFF]), Some(vec![0x02]));
        assert_eq!(increment_prefix(&[0xFF, 0xFF]), None);
        assert_eq!(increment_prefix(&[]), None);
    }

    #[test]
    fn row_encode_decode_roundtrip() {
        let row = vec![
            Value::Null,
            Value::Boolean(true),
            Value::Int64(i64::MIN),
            Value::Float64(std::f64::consts::PI),
            Value::Text("hello\0world".into()),
        ];
        let encoded = encode_row(&row);
        let decoded = decode_row(&encoded).unwrap();
        assert_eq!(decoded, row);
    }
}
