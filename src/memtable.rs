use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::ops::Bound;

use crate::codec::InternalKey;
use crate::wal::WalOp;

/// Atomic batch of writes (puts and deletes) applied together with contiguous
/// sequence numbers and written as a single WAL record.
#[derive(Debug, Clone, Default)]
pub struct WriteBatch {
    ops: Vec<WalOp>,
}

impl WriteBatch {
    /// Creates an empty `WriteBatch`.
    #[must_use]
    pub fn new() -> Self {
        Self { ops: Vec::new() }
    }

    /// Adds a key-value insertion/overwrite to the batch.
    pub fn put(&mut self, key: impl Into<Vec<u8>>, value: impl Into<Vec<u8>>) {
        self.ops.push(WalOp::Put {
            key: key.into(),
            value: value.into(),
        });
    }

    /// Adds a tombstone deletion to the batch.
    pub fn delete(&mut self, key: impl Into<Vec<u8>>) {
        self.ops.push(WalOp::Delete { key: key.into() });
    }

    /// Returns the number of operations in the batch.
    #[must_use]
    pub fn len(&self) -> usize {
        self.ops.len()
    }

    /// Returns `true` if the batch contains no operations.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.ops.is_empty()
    }

    /// Returns the operations slice.
    #[must_use]
    pub fn ops(&self) -> &[WalOp] {
        &self.ops
    }
}

/// Lookup result from a single storage layer (memtable or SSTable).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LookupResult {
    /// Key was found with a live value.
    Value(Vec<u8>),
    /// Key was found as a tombstone (explicitly deleted).
    Tombstone,
    /// Key was not present in this layer at or below `read_seq`.
    NotFound,
}

/// Ordered in-memory table keyed by `(user_key, Reverse(seq))`.
#[derive(Debug, Clone)]
pub struct MemTable {
    entries: BTreeMap<InternalKey, Option<Vec<u8>>>,
    approx_bytes: usize,
    min_seq: u64,
    max_seq: u64,
}

impl MemTable {
    /// Creates an empty `MemTable`.
    #[must_use]
    pub fn new() -> Self {
        Self {
            entries: BTreeMap::new(),
            approx_bytes: 0,
            min_seq: u64::MAX,
            max_seq: 0,
        }
    }

    /// Inserts a `Put` entry at `seq`.
    pub fn put(&mut self, user_key: Vec<u8>, value: Vec<u8>, seq: u64) {
        self.approx_bytes += user_key.len() + value.len() + 24;
        self.update_seq_bounds(seq);
        self.entries
            .insert(InternalKey::new(user_key, seq), Some(value));
    }

    /// Inserts a `Delete` tombstone at `seq`.
    pub fn delete(&mut self, user_key: Vec<u8>, seq: u64) {
        self.approx_bytes += user_key.len() + 24;
        self.update_seq_bounds(seq);
        self.entries.insert(InternalKey::new(user_key, seq), None);
    }

    /// Applies a `WalOp` slice starting at `base_seq`.
    pub fn apply_ops(&mut self, base_seq: u64, ops: &[WalOp]) {
        for (i, op) in ops.iter().enumerate() {
            let seq = base_seq + i as u64;
            match op {
                WalOp::Put { key, value } => self.put(key.clone(), value.clone(), seq),
                WalOp::Delete { key } => self.delete(key.clone(), seq),
            }
        }
    }

    /// Looks up `user_key` at point-in-time `read_seq`.
    #[must_use]
    pub fn get(&self, user_key: &[u8], read_seq: u64) -> LookupResult {
        let start = InternalKey {
            user_key: user_key.to_vec(),
            seq: Reverse(read_seq),
        };
        if let Some((k, v)) = self
            .entries
            .range((Bound::Included(start), Bound::Unbounded))
            .next()
            && k.user_key.as_slice() == user_key
        {
            return match v {
                Some(val) => LookupResult::Value(val.clone()),
                None => LookupResult::Tombstone,
            };
        }
        LookupResult::NotFound
    }

    /// Returns an iterator over all entries in sorted `InternalKey` order,
    /// optionally starting at `start_user_key`.
    pub fn iter_from(
        &self,
        start_user_key: Option<&[u8]>,
    ) -> impl Iterator<Item = (InternalKey, Option<Vec<u8>>)> + '_ {
        let lower = match start_user_key {
            Some(k) => Bound::Included(InternalKey::new(k.to_vec(), u64::MAX)),
            None => Bound::Unbounded,
        };
        self.entries
            .range((lower, Bound::Unbounded))
            .map(|(k, v)| (k.clone(), v.clone()))
    }

    /// Returns all entries in sorted `InternalKey` order without copying them.
    pub(crate) fn iter(&self) -> impl Iterator<Item = (&InternalKey, Option<&[u8]>)> {
        self.entries.iter().map(|(k, v)| (k, v.as_deref()))
    }

    /// Approximate memory footprint in bytes.
    #[must_use]
    pub const fn approx_bytes(&self) -> usize {
        self.approx_bytes
    }

    /// Number of internal entries in the memtable.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` if the memtable has no entries.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Minimum sequence number present (or `u64::MAX` if empty).
    #[must_use]
    pub const fn min_seq(&self) -> u64 {
        self.min_seq
    }

    /// Maximum sequence number present (or `0` if empty).
    #[must_use]
    pub const fn max_seq(&self) -> u64 {
        self.max_seq
    }

    fn update_seq_bounds(&mut self, seq: u64) {
        if seq < self.min_seq {
            self.min_seq = seq;
        }
        if seq > self.max_seq {
            self.max_seq = seq;
        }
    }
}

impl Default for MemTable {
    fn default() -> Self {
        Self::new()
    }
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

    #[test]
    fn mvcc_point_in_time_reads() {
        let mut mt = MemTable::new();
        mt.put(b"k".to_vec(), b"v1".to_vec(), 1);
        mt.put(b"k".to_vec(), b"v2".to_vec(), 5);
        mt.delete(b"k".to_vec(), 10);

        assert_eq!(mt.get(b"k", 0), LookupResult::NotFound);
        assert_eq!(mt.get(b"k", 1), LookupResult::Value(b"v1".to_vec()));
        assert_eq!(mt.get(b"k", 4), LookupResult::Value(b"v1".to_vec()));
        assert_eq!(mt.get(b"k", 5), LookupResult::Value(b"v2".to_vec()));
        assert_eq!(mt.get(b"k", 9), LookupResult::Value(b"v2".to_vec()));
        assert_eq!(mt.get(b"k", 10), LookupResult::Tombstone);
    }
}
