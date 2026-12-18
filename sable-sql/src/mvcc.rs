use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use sable_kv::{Engine, Snapshot, WriteBatch};

use crate::error::{Result, SqlError};

/// Transaction isolation level supported by `sable-sql`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum IsolationLevel {
    /// Snapshot Isolation with First-Committer-Wins write-write conflict detection.
    #[default]
    SnapshotIsolation,
    /// Serializable Snapshot Isolation adding point-read and range-read conflict detection.
    Serializable,
}

impl IsolationLevel {
    /// Returns the human-readable SQL name of this isolation level.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SnapshotIsolation => "snapshot isolation",
            Self::Serializable => "serializable",
        }
    }
}

/// Live telemetry reported by [`TransactionManager::stats`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MvccStats {
    pub active_transactions: usize,
    pub committed_transactions: u64,
    pub aborted_transactions: u64,
    pub conflict_aborts: u64,
    pub retained_commit_history: usize,
}

struct TrackerState {
    active_txns: BTreeMap<u64, u64>,
    commit_history: BTreeMap<u64, Vec<Vec<u8>>>,
    committed_transactions: u64,
    aborted_transactions: u64,
    conflict_aborts: u64,
}

impl TrackerState {
    fn new() -> Self {
        Self {
            active_txns: BTreeMap::new(),
            commit_history: BTreeMap::new(),
            committed_transactions: 0,
            aborted_transactions: 0,
            conflict_aborts: 0,
        }
    }

    fn prune_history(&mut self) {
        let Some(&min_active_seq) = self.active_txns.values().min() else {
            self.commit_history.clear();
            return;
        };
        let to_keep = self
            .commit_history
            .split_off(&(min_active_seq.saturating_add(1)));
        self.commit_history = to_keep;
    }

    fn unregister_and_prune(&mut self, tx_id: u64) {
        self.active_txns.remove(&tx_id);
        self.prune_history();
    }
}

/// Manages MVCC transactions, conflict detection, and commit history GC
/// on top of a [`sable_kv::Engine`].
///
/// Lock order hierarchy: `commit_lock -> tracker -> engine.state -> engine.active_snapshots`.
#[derive(Clone)]
pub struct TransactionManager {
    inner: Arc<TxManagerInner>,
}

struct TxManagerInner {
    engine: Engine,
    next_tx_id: AtomicU64,
    commit_lock: Mutex<()>,
    tracker: Mutex<TrackerState>,
}

impl TransactionManager {
    /// Creates a new [`TransactionManager`] wrapping `engine`.
    #[must_use]
    pub fn new(engine: Engine) -> Self {
        Self {
            inner: Arc::new(TxManagerInner {
                engine,
                next_tx_id: AtomicU64::new(1),
                commit_lock: Mutex::new(()),
                tracker: Mutex::new(TrackerState::new()),
            }),
        }
    }

    /// Returns a reference to the underlying [`Engine`].
    #[must_use]
    pub fn engine(&self) -> &Engine {
        &self.inner.engine
    }

    /// Begins a new MVCC transaction at the requested [`IsolationLevel`].
    pub fn begin(&self, isolation: IsolationLevel) -> Result<Transaction> {
        let tx_id = self.inner.next_tx_id.fetch_add(1, Ordering::Relaxed);
        let mut tracker = self
            .inner
            .tracker
            .lock()
            .map_err(|_| SqlError::Internal("mvcc tracker mutex poisoned".into()))?;
        let snapshot = self.inner.engine.snapshot();
        let read_seq = snapshot.seq();
        tracker.active_txns.insert(tx_id, read_seq);

        Ok(Transaction {
            tx_id,
            read_seq,
            isolation,
            snapshot: Some(snapshot),
            write_set: BTreeMap::new(),
            point_reads: BTreeSet::new(),
            range_reads: Vec::new(),
            savepoints: Vec::new(),
            undo_log: Vec::new(),
            finished: false,
            manager: Arc::clone(&self.inner),
        })
    }

    /// Validates and atomically commits `tx`, returning the commit sequence number.
    pub fn commit(&self, mut tx: Transaction) -> Result<u64> {
        tx.finished = true;

        if tx.write_set.is_empty() {
            let mut tracker = self
                .inner
                .tracker
                .lock()
                .map_err(|_| SqlError::Internal("mvcc tracker mutex poisoned".into()))?;
            tracker.unregister_and_prune(tx.tx_id);
            tracker.committed_transactions += 1;
            drop(tx.snapshot.take());
            return Ok(tx.read_seq);
        }

        let _commit_guard = self
            .inner
            .commit_lock
            .lock()
            .map_err(|_| SqlError::Internal("mvcc commit mutex poisoned".into()))?;

        // Phase 1: Conflict validation against commits with commit_seq > tx.read_seq.
        {
            let mut tracker = self
                .inner
                .tracker
                .lock()
                .map_err(|_| SqlError::Internal("mvcc tracker mutex poisoned".into()))?;

            let mut conflict_msg: Option<String> = None;
            for (&_c_seq, written_keys) in tracker
                .commit_history
                .range((Bound::Excluded(tx.read_seq), Bound::Unbounded))
            {
                // Write-Write conflict (First-Committer-Wins) for all isolation levels.
                for wkey in tx.write_set.keys() {
                    if written_keys.binary_search(wkey).is_ok() {
                        conflict_msg = Some("write-write conflict".into());
                        break;
                    }
                }
                if conflict_msg.is_some() {
                    break;
                }

                // Read-Write conflict detection for Serializable isolation.
                if tx.isolation == IsolationLevel::Serializable {
                    for rkey in &tx.point_reads {
                        if written_keys.binary_search(rkey).is_ok() {
                            conflict_msg = Some("read-write conflict on point read".into());
                            break;
                        }
                    }
                    if conflict_msg.is_some() {
                        break;
                    }
                    for (start, end) in &tx.range_reads {
                        let start_idx = match start {
                            Some(s) => {
                                written_keys.partition_point(|k| k.as_slice() < s.as_slice())
                            }
                            None => 0,
                        };
                        if let Some(candidate) = written_keys.get(start_idx) {
                            let within_end = match end {
                                Some(e) => candidate.as_slice() < e.as_slice(),
                                None => true,
                            };
                            if within_end {
                                conflict_msg = Some("read-write conflict on range scan".into());
                                break;
                            }
                        }
                    }
                    if conflict_msg.is_some() {
                        break;
                    }
                }
            }

            if let Some(reason) = conflict_msg {
                tracker.unregister_and_prune(tx.tx_id);
                tracker.aborted_transactions += 1;
                tracker.conflict_aborts += 1;
                drop(tx.snapshot.take());
                return Err(SqlError::SerializationConflict(reason));
            }
        }

        // Phase 2: Atomic batch commit to sable-kv WAL + memtable.
        let mut batch = WriteBatch::new();
        let mut sorted_keys = Vec::with_capacity(tx.write_set.len());
        for (k, v_opt) in std::mem::take(&mut tx.write_set) {
            match v_opt {
                Some(v) => batch.put(k.clone(), v),
                None => batch.delete(k.clone()),
            }
            sorted_keys.push(k);
        }
        // `tx.write_set` is a BTreeMap, so `sorted_keys` is already sorted ascending.
        let commit_seq = match self.inner.engine.write_batch_with_seq(batch) {
            Ok(seq) => seq,
            Err(e) => {
                if let Ok(mut tracker) = self.inner.tracker.lock() {
                    tracker.unregister_and_prune(tx.tx_id);
                    tracker.aborted_transactions += 1;
                }
                drop(tx.snapshot.take());
                return Err(SqlError::Storage(e));
            }
        };

        // Phase 3: Record commit history (only if an older active tx exists) and prune GC.
        {
            let mut tracker = self
                .inner
                .tracker
                .lock()
                .map_err(|_| SqlError::Internal("mvcc tracker mutex poisoned".into()))?;
            tracker.active_txns.remove(&tx.tx_id);
            if let Some(&min_active) = tracker.active_txns.values().min()
                && commit_seq > min_active
            {
                tracker.commit_history.insert(commit_seq, sorted_keys);
            }
            tracker.prune_history();
            tracker.committed_transactions += 1;
        }

        drop(tx.snapshot.take());
        Ok(commit_seq)
    }

    /// Explicitly rolls back `tx`.
    pub fn rollback(&self, mut tx: Transaction) {
        tx.finished = true;
        if let Ok(mut tracker) = self.inner.tracker.lock() {
            tracker.unregister_and_prune(tx.tx_id);
            tracker.aborted_transactions += 1;
        }
        drop(tx.snapshot.take());
    }

    /// Returns a snapshot of live MVCC statistics.
    #[must_use]
    pub fn stats(&self) -> MvccStats {
        self.inner
            .tracker
            .lock()
            .map(|t| MvccStats {
                active_transactions: t.active_txns.len(),
                committed_transactions: t.committed_transactions,
                aborted_transactions: t.aborted_transactions,
                conflict_aborts: t.conflict_aborts,
                retained_commit_history: t.commit_history.len(),
            })
            .unwrap_or(MvccStats {
                active_transactions: 0,
                committed_transactions: 0,
                aborted_transactions: 0,
                conflict_aborts: 0,
                retained_commit_history: 0,
            })
    }
}

struct SavepointMark {
    name: String,
    undo_len: usize,
    point_reads_snapshot: Option<BTreeSet<Vec<u8>>>,
    range_reads_len: usize,
}

type KeyRange = (Option<Vec<u8>>, Option<Vec<u8>>);
type UndoEntry = (Vec<u8>, Option<Option<Vec<u8>>>);

/// Active MVCC transaction with buffered write-set, read-your-own-writes overlay,
/// conflict tracking, and savepoint undo support.
pub struct Transaction {
    tx_id: u64,
    read_seq: u64,
    isolation: IsolationLevel,
    snapshot: Option<Snapshot>,
    write_set: BTreeMap<Vec<u8>, Option<Vec<u8>>>,
    point_reads: BTreeSet<Vec<u8>>,
    range_reads: Vec<KeyRange>,
    savepoints: Vec<SavepointMark>,
    /// Undo log storing `(key, previous_write_set_entry)` when savepoints are active.
    undo_log: Vec<UndoEntry>,
    finished: bool,
    manager: Arc<TxManagerInner>,
}

impl Drop for Transaction {
    fn drop(&mut self) {
        if !self.finished {
            self.finished = true;
            if let Ok(mut tracker) = self.manager.tracker.lock() {
                tracker.unregister_and_prune(self.tx_id);
                tracker.aborted_transactions += 1;
            }
            drop(self.snapshot.take());
        }
    }
}

impl Transaction {
    /// Returns this transaction's unique identifier.
    #[must_use]
    pub const fn tx_id(&self) -> u64 {
        self.tx_id
    }

    /// Returns the snapshot sequence number pinned by this transaction.
    #[must_use]
    pub const fn read_seq(&self) -> u64 {
        self.read_seq
    }

    /// Returns this transaction's [`IsolationLevel`].
    #[must_use]
    pub const fn isolation(&self) -> IsolationLevel {
        self.isolation
    }

    /// Reads the value for `key` with read-your-own-writes semantics.
    pub fn get(&mut self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        if self.isolation == IsolationLevel::Serializable {
            self.point_reads.insert(key.to_vec());
        }
        if let Some(overlay) = self.write_set.get(key) {
            return Ok(overlay.clone());
        }
        let snap = self
            .snapshot
            .as_ref()
            .ok_or_else(|| SqlError::Internal("transaction snapshot already released".into()))?;
        Ok(snap.get(key)?)
    }

    /// Scans all live key-value pairs in `[start, end)` with read-your-own-writes overlay.
    pub fn scan(
        &mut self,
        start: Option<&[u8]>,
        end: Option<&[u8]>,
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        if self.isolation == IsolationLevel::Serializable {
            self.range_reads
                .push((start.map(<[u8]>::to_vec), end.map(<[u8]>::to_vec)));
        }

        let snap = self
            .snapshot
            .as_ref()
            .ok_or_else(|| SqlError::Internal("transaction snapshot already released".into()))?;
        let base_rows = snap.scan(start, end)?;

        let lower = match start {
            Some(s) => Bound::Included(s),
            None => Bound::Unbounded,
        };
        let upper = match end {
            Some(e) => Bound::Excluded(e),
            None => Bound::Unbounded,
        };

        // Merge sorted base_rows with sorted write_set slice in one linear pass.
        let mut out = Vec::with_capacity(base_rows.len());
        let mut base_iter = base_rows.into_iter().peekable();
        let mut ws_iter = self.write_set.range::<[u8], _>((lower, upper)).peekable();

        loop {
            match (base_iter.peek(), ws_iter.peek()) {
                (None, None) => break,
                (Some(_), None) => {
                    if let Some(kv) = base_iter.next() {
                        out.push(kv);
                    }
                }
                (None, Some(_)) => {
                    if let Some((wk, wv)) = ws_iter.next()
                        && let Some(val) = wv
                    {
                        out.push((wk.clone(), val.clone()));
                    }
                }
                (Some((bk, _)), Some((wk, _))) => match bk.as_slice().cmp(wk.as_slice()) {
                    std::cmp::Ordering::Less => {
                        if let Some(kv) = base_iter.next() {
                            out.push(kv);
                        }
                    }
                    std::cmp::Ordering::Greater => {
                        if let Some((k, v_opt)) = ws_iter.next()
                            && let Some(v) = v_opt
                        {
                            out.push((k.clone(), v.clone()));
                        }
                    }
                    std::cmp::Ordering::Equal => {
                        let _ = base_iter.next();
                        if let Some((k, v_opt)) = ws_iter.next()
                            && let Some(v) = v_opt
                        {
                            out.push((k.clone(), v.clone()));
                        }
                    }
                },
            }
        }

        Ok(out)
    }

    /// Buffers a key-value write in this transaction's write-set.
    pub fn put(&mut self, key: Vec<u8>, value: Vec<u8>) {
        if !self.savepoints.is_empty() {
            let prev = self.write_set.insert(key.clone(), Some(value));
            self.undo_log.push((key, prev));
        } else {
            self.write_set.insert(key, Some(value));
        }
    }

    /// Buffers a key deletion (tombstone) in this transaction's write-set.
    pub fn delete(&mut self, key: Vec<u8>) {
        if !self.savepoints.is_empty() {
            let prev = self.write_set.insert(key.clone(), None);
            self.undo_log.push((key, prev));
        } else {
            self.write_set.insert(key, None);
        }
    }

    /// Creates a named savepoint capturing the current buffered write state.
    pub fn savepoint(&mut self, name: String) {
        let point_reads_snapshot = if self.isolation == IsolationLevel::Serializable {
            Some(self.point_reads.clone())
        } else {
            None
        };
        self.savepoints.push(SavepointMark {
            name: name.to_ascii_lowercase(),
            undo_len: self.undo_log.len(),
            point_reads_snapshot,
            range_reads_len: self.range_reads.len(),
        });
    }

    /// Reverts buffered writes to the most recent savepoint named `name` (keeping the savepoint).
    pub fn rollback_to_savepoint(&mut self, name: &str) -> Result<()> {
        let target = name.to_ascii_lowercase();
        let pos = self
            .savepoints
            .iter()
            .rposition(|sp| sp.name == target)
            .ok_or_else(|| SqlError::InvalidSavepoint(name.into()))?;
        let undo_target = self.savepoints.get(pos).map(|sp| sp.undo_len).unwrap_or(0);
        let range_target = self
            .savepoints
            .get(pos)
            .map(|sp| sp.range_reads_len)
            .unwrap_or(0);
        let pr_snap = self
            .savepoints
            .get(pos)
            .and_then(|sp| sp.point_reads_snapshot.clone());

        while self.undo_log.len() > undo_target {
            if let Some((key, prev)) = self.undo_log.pop() {
                match prev {
                    Some(v_opt) => {
                        self.write_set.insert(key, v_opt);
                    }
                    None => {
                        self.write_set.remove(&key);
                    }
                }
            }
        }
        self.range_reads.truncate(range_target);
        if let Some(pr) = pr_snap {
            self.point_reads = pr;
        }
        // Destroy any nested savepoints created after `name`, keeping `name` active.
        self.savepoints.truncate(pos + 1);
        Ok(())
    }

    /// Destroys the named savepoint and any savepoints nested inside it without rolling back.
    pub fn release_savepoint(&mut self, name: &str) -> Result<()> {
        let target = name.to_ascii_lowercase();
        let pos = self
            .savepoints
            .iter()
            .rposition(|sp| sp.name == target)
            .ok_or_else(|| SqlError::InvalidSavepoint(name.into()))?;
        self.savepoints.truncate(pos);
        if self.savepoints.is_empty() {
            self.undo_log.clear();
        }
        Ok(())
    }
}
