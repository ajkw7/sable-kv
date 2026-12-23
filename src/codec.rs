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

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn proof_value_type_from_u8_no_panic() {
        let v: u8 = kani::any();
        let res = ValueType::from_u8(v);
        if v == 1 {
            assert_eq!(res.ok(), Some(ValueType::Put));
        } else if v == 2 {
            assert_eq!(res.ok(), Some(ValueType::Delete));
        } else {
            assert!(res.is_err());
        }
    }

    #[kani::proof]
    fn proof_decoder_arbitrary_bytes_no_panic() {
        let buf: [u8; 16] = kani::any();
        let mut dec = Decoder::new(&buf);
        let mut prev = dec.remaining();

        let _ = dec.read_u8();
        assert!(dec.remaining() <= prev);
        prev = dec.remaining();

        let _ = dec.read_u32();
        assert!(dec.remaining() <= prev);
        prev = dec.remaining();

        let _ = dec.read_u64();
        assert!(dec.remaining() <= prev);
        prev = dec.remaining();

        let _ = dec.read_bytes();
        assert!(dec.remaining() <= prev);
        prev = dec.remaining();

        let fix_len: usize = kani::any();
        kani::assume(fix_len <= 16);
        let _ = dec.read_fixed(fix_len);
        assert!(dec.remaining() <= prev);
    }

    #[kani::proof]
    fn proof_encode_decode_bytes_roundtrip() {
        let raw: [u8; 8] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= raw.len());
        if let Some(slice) = raw.get(..len) {
            let mut out = Vec::new();
            let enc = encode_bytes(&mut out, slice);
            assert!(enc.is_ok());
            let mut dec = Decoder::new(&out);
            let decoded = dec.read_bytes();
            assert_eq!(decoded.ok(), Some(slice));
            assert_eq!(dec.remaining(), 0);
        }
    }

    #[kani::proof]
    fn proof_internal_key_seq_ordering() {
        let key: [u8; 4] = kani::any();
        let seq_a: u64 = kani::any();
        let seq_b: u64 = kani::any();
        let ka = InternalKey::new(key.to_vec(), seq_a);
        let kb = InternalKey::new(key.to_vec(), seq_b);
        if seq_a > seq_b {
            assert!(ka < kb);
        } else if seq_a < seq_b {
            assert!(ka > kb);
        } else {
            assert_eq!(ka, kb);
        }
    }
}
