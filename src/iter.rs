use std::cmp::{Ordering, Reverse};
use std::collections::BinaryHeap;

use crate::codec::InternalKey;
use crate::error::Result;
use crate::sstable::SsTableIter;

/// Abstract sorted source of `(InternalKey, Option<Vec<u8>>)` entries.
pub enum MergeSource {
    Vec {
        items: Vec<(InternalKey, Option<Vec<u8>>)>,
        pos: usize,
    },
    Sst(SsTableIter),
}

impl MergeSource {
    /// Creates a `MergeSource` from an already-sorted `Vec`.
    #[must_use]
    pub fn from_vec(items: Vec<(InternalKey, Option<Vec<u8>>)>) -> Self {
        Self::Vec { items, pos: 0 }
    }

    fn next_entry(&mut self) -> Result<Option<(InternalKey, Option<Vec<u8>>)>> {
        match self {
            Self::Vec { items, pos } => {
                if let Some(item) = items.get(*pos) {
                    *pos += 1;
                    Ok(Some(item.clone()))
                } else {
                    Ok(None)
                }
            }
            Self::Sst(iter) => iter.next_entry(),
        }
    }
}

struct HeapItem {
    key: InternalKey,
    value: Option<Vec<u8>>,
    source_idx: usize,
}

impl PartialEq for HeapItem {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key && self.source_idx == other.source_idx
    }
}

impl Eq for HeapItem {}

impl PartialOrd for HeapItem {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for HeapItem {
    fn cmp(&self, other: &Self) -> Ordering {
        self.key
            .cmp(&other.key)
            .then_with(|| self.source_idx.cmp(&other.source_idx))
    }
}

/// K-way merge iterator over sorted `MergeSource`s in `(user_key, Reverse(seq))` order.
pub struct KWayMergeIter {
    sources: Vec<MergeSource>,
    heap: BinaryHeap<Reverse<HeapItem>>,
}

impl KWayMergeIter {
    /// Initializes the K-way merge heap with the first element of each source.
    pub fn new(mut sources: Vec<MergeSource>) -> Result<Self> {
        let mut heap = BinaryHeap::with_capacity(sources.len());
        for (idx, src) in sources.iter_mut().enumerate() {
            if let Some((key, value)) = src.next_entry()? {
                heap.push(Reverse(HeapItem {
                    key,
                    value,
                    source_idx: idx,
                }));
            }
        }
        Ok(Self { sources, heap })
    }

    /// Returns the next raw `(InternalKey, Option<Vec<u8>>)` across all sources.
    pub fn next_raw(&mut self) -> Result<Option<(InternalKey, Option<Vec<u8>>)>> {
        let Some(Reverse(item)) = self.heap.pop() else {
            return Ok(None);
        };
        if let Some(src) = self.sources.get_mut(item.source_idx)
            && let Some((next_k, next_v)) = src.next_entry()?
        {
            self.heap.push(Reverse(HeapItem {
                key: next_k,
                value: next_v,
                source_idx: item.source_idx,
            }));
        }
        Ok(Some((item.key, item.value)))
    }
}

/// User-facing scan that performs sequence filtering, per-key deduplication, and tombstone
/// suppression over a `KWayMergeIter`. It reads SSTables block by block as it goes.
pub struct ScanIter {
    merged: KWayMergeIter,
    read_seq: u64,
    start: Option<Vec<u8>>,
    end: Option<Vec<u8>>,
    last_seen_key: Option<Vec<u8>>,
}

impl ScanIter {
    /// Returns the live pairs of `merged` in `[start, end)` as of `read_seq`.
    #[must_use]
    pub fn new(
        merged: KWayMergeIter,
        read_seq: u64,
        start: Option<&[u8]>,
        end: Option<&[u8]>,
    ) -> Self {
        Self {
            merged,
            read_seq,
            start: start.map(<[u8]>::to_vec),
            end: end.map(<[u8]>::to_vec),
            last_seen_key: None,
        }
    }

    fn next_visible(&mut self) -> Result<Option<(Vec<u8>, Vec<u8>)>> {
        while let Some((ikey, val)) = self.merged.next_raw()? {
            if self.start.as_ref().is_some_and(|s| ikey.user_key < *s) {
                continue;
            }
            if self.end.as_ref().is_some_and(|e| ikey.user_key >= *e) {
                break;
            }
            if ikey.seq_num() > self.read_seq {
                continue;
            }
            if self.last_seen_key.as_ref() == Some(&ikey.user_key) {
                continue;
            }
            self.last_seen_key = Some(ikey.user_key.clone());
            if let Some(v) = val {
                return Ok(Some((ikey.user_key, v)));
            }
        }
        Ok(None)
    }
}

impl Iterator for ScanIter {
    type Item = Result<(Vec<u8>, Vec<u8>)>;

    fn next(&mut self) -> Option<Self::Item> {
        self.next_visible().transpose()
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
    fn merge_dedup_and_tombstones() {
        let s1 = MergeSource::from_vec(vec![
            (InternalKey::new(b"a".to_vec(), 5), Some(b"a5".to_vec())),
            (InternalKey::new(b"b".to_vec(), 6), None), // deleted at 6
        ]);
        let s2 = MergeSource::from_vec(vec![
            (InternalKey::new(b"a".to_vec(), 2), Some(b"a2".to_vec())),
            (InternalKey::new(b"b".to_vec(), 1), Some(b"b1".to_vec())),
            (InternalKey::new(b"c".to_vec(), 3), Some(b"c3".to_vec())),
        ]);

        let merged = KWayMergeIter::new(vec![s1, s2]).unwrap();
        let scan = ScanIter::new(merged, 10, None, None);
        let res = scan.collect::<Result<Vec<_>>>().unwrap();
        assert_eq!(
            res,
            vec![
                (b"a".to_vec(), b"a5".to_vec()),
                (b"c".to_vec(), b"c3".to_vec()),
            ]
        );

        // Snapshot at seq=4 sees b=b1 and a=a2.
        let s1b = MergeSource::from_vec(vec![
            (InternalKey::new(b"a".to_vec(), 5), Some(b"a5".to_vec())),
            (InternalKey::new(b"b".to_vec(), 6), None),
        ]);
        let s2b = MergeSource::from_vec(vec![
            (InternalKey::new(b"a".to_vec(), 2), Some(b"a2".to_vec())),
            (InternalKey::new(b"b".to_vec(), 1), Some(b"b1".to_vec())),
            (InternalKey::new(b"c".to_vec(), 3), Some(b"c3".to_vec())),
        ]);
        let merged_snap = KWayMergeIter::new(vec![s1b, s2b]).unwrap();
        let scan = ScanIter::new(merged_snap, 4, None, None);
        let res_snap = scan.collect::<Result<Vec<_>>>().unwrap();
        assert_eq!(
            res_snap,
            vec![
                (b"a".to_vec(), b"a2".to_vec()),
                (b"b".to_vec(), b"b1".to_vec()),
                (b"c".to_vec(), b"c3".to_vec()),
            ]
        );
    }
}
