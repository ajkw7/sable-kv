use std::cmp::Reverse;

use crate::error::{Error, Result};

/// Entry operation kind stored in WAL and SSTable records.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ValueType {
    Put = 1,
    Delete = 2,
}

impl ValueType {
    pub fn from_u8(v: u8) -> Result<Self> {
        match v {
            1 => Ok(Self::Put),
            2 => Ok(Self::Delete),
            _ => Err(Error::Corruption(format!("invalid value type tag: {v}"))),
        }
    }
}

/// Internal key ordering: ascending `user_key`, then descending `seq`
/// so newer versions of a key always sort before older versions.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct InternalKey {
    pub user_key: Vec<u8>,
    pub seq: Reverse<u64>,
}

impl InternalKey {
    #[must_use]
    pub fn new(user_key: Vec<u8>, seq: u64) -> Self {
        Self {
            user_key,
            seq: Reverse(seq),
        }
    }

    #[must_use]
    pub fn seq_num(&self) -> u64 {
        self.seq.0
    }
}

/// Cursor-based deterministic binary reader over a byte slice.
pub struct Decoder<'a> {
    buf: &'a [u8],
}

impl<'a> Decoder<'a> {
    #[must_use]
    pub const fn new(buf: &'a [u8]) -> Self {
        Self { buf }
    }

    #[must_use]
    pub const fn remaining(&self) -> usize {
        self.buf.len()
    }

    pub fn read_u8(&mut self) -> Result<u8> {
        let (head, tail) = self
            .buf
            .split_at_checked(1)
            .ok_or_else(|| Error::Corruption("unexpected EOF reading u8".into()))?;
        self.buf = tail;
        head.first()
            .copied()
            .ok_or_else(|| Error::Corruption("unexpected EOF reading u8".into()))
    }

    pub fn read_u32(&mut self) -> Result<u32> {
        let (head, tail) = self
            .buf
            .split_at_checked(4)
            .ok_or_else(|| Error::Corruption("unexpected EOF reading u32".into()))?;
        self.buf = tail;
        let arr: [u8; 4] = head
            .try_into()
            .map_err(|_| Error::Corruption("invalid u32 slice".into()))?;
        Ok(u32::from_le_bytes(arr))
    }

    pub fn read_u64(&mut self) -> Result<u64> {
        let (head, tail) = self
            .buf
            .split_at_checked(8)
            .ok_or_else(|| Error::Corruption("unexpected EOF reading u64".into()))?;
        self.buf = tail;
        let arr: [u8; 8] = head
            .try_into()
            .map_err(|_| Error::Corruption("invalid u64 slice".into()))?;
        Ok(u64::from_le_bytes(arr))
    }

    pub fn read_bytes(&mut self) -> Result<&'a [u8]> {
        let len = self.read_u32()? as usize;
        let (head, tail) = self.buf.split_at_checked(len).ok_or_else(|| {
            Error::Corruption("unexpected EOF reading length-prefixed bytes".into())
        })?;
        self.buf = tail;
        Ok(head)
    }

    pub fn read_fixed(&mut self, len: usize) -> Result<&'a [u8]> {
        let (head, tail) = self
            .buf
            .split_at_checked(len)
            .ok_or_else(|| Error::Corruption("unexpected EOF reading fixed bytes".into()))?;
        self.buf = tail;
        Ok(head)
    }
}

/// Appends a `u32` length-prefixed byte slice to `out`.
pub fn encode_bytes(out: &mut Vec<u8>, data: &[u8]) -> Result<()> {
    let len = u32::try_from(data.len())
        .map_err(|_| Error::InvalidArgument("slice exceeds u32::MAX bytes".into()))?;
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(data);
    Ok(())
}

/// Encodes an internal key + optional value (`None` = tombstone).
pub fn encode_internal_entry(
    out: &mut Vec<u8>,
    key: &InternalKey,
    value: Option<&[u8]>,
) -> Result<()> {
    encode_bytes(out, &key.user_key)?;
    out.extend_from_slice(&key.seq_num().to_le_bytes());
    match value {
        Some(v) => {
            out.push(ValueType::Put as u8);
            encode_bytes(out, v)?;
        }
        None => {
            out.push(ValueType::Delete as u8);
        }
    }
    Ok(())
}

/// Decodes an internal key + optional value from `dec`.
pub fn decode_internal_entry(dec: &mut Decoder<'_>) -> Result<(InternalKey, Option<Vec<u8>>)> {
    let user_key = dec.read_bytes()?.to_vec();
    let seq = dec.read_u64()?;
    let vtype = ValueType::from_u8(dec.read_u8()?)?;
    let val = match vtype {
        ValueType::Put => Some(dec.read_bytes()?.to_vec()),
        ValueType::Delete => None,
    };
    Ok((InternalKey::new(user_key, seq), val))
}
