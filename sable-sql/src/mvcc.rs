use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use sable_kv::{Engine, ScanIter, Snapshot, WriteBatch};

use crate::cancel::CancelHandle;
use crate::datetime::system_time;
use crate::error::{Result, SqlError};
use crate::exec::foreign_keys::{Check, check_deferred};
use crate::exec::spill::{DEFAULT_WORK_MEM, Workspace};
use crate::sequence::{Position, Sequence, Sequences, SessionNumbers};
use crate::spool::Space;
use crate::types::Value;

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
    sequences: Sequences,
}

impl Drop for TxManagerInner {
    fn drop(&mut self) {
        self.sequences.close(&self.engine);
    }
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
                sequences: Sequences::default(),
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
            guarded_ranges: Vec::new(),
            savepoints: Vec::new(),
            undo_log: Vec::new(),
            finished: false,
            cancel: CancelHandle::default(),
            started: system_time(),
            read_only: false,
            defaults: TxModes::default(),
            local_work_mem: None,
            space: None,
            numbers: SessionNumbers::default(),
            deferred_checks: Vec::new(),
            defer_all: None,
            manager: Arc::clone(&self.inner),
        })
    }

    /// Validates and atomically commits `tx`, returning the commit sequence number.
    pub fn commit(&self, mut tx: Transaction) -> Result<u64> {
        if let Err(e) = check_deferred(&mut tx) {
            self.rollback(tx);
            return Err(e);
        }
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

                // Schema changes against concurrent row writes, for all isolation levels.
                if tx
                    .guarded_ranges
                    .iter()
                    .any(|r| range_was_written(written_keys, r))
                {
                    conflict_msg = Some("concurrent schema change or table write".into());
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
                    if tx
                        .range_reads
                        .iter()
                        .any(|r| range_was_written(written_keys, r))
                    {
                        conflict_msg = Some("read-write conflict on range scan".into());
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

/// Returns `true` if any of the sorted `written_keys` lies in `[start, end)`.
fn range_was_written(written_keys: &[Vec<u8>], (start, end): &KeyRange) -> bool {
    let start_idx = match start {
        Some(s) => written_keys.partition_point(|k| k.as_slice() < s.as_slice()),
        None => 0,
    };
    written_keys
        .get(start_idx)
        .is_some_and(|candidate| match end {
            Some(e) => candidate.as_slice() < e.as_slice(),
            None => true,
        })
}

/// A scan of keys that reads them as they are needed, see [`Transaction::start_scan`].
pub(crate) struct RangeScan {
    /// What is left of the snapshot, after `next`.
    base: Option<ScanIter>,
    next: Option<(Vec<u8>, Vec<u8>)>,
    /// Where the rest of the range begins.
    start: Bound<Vec<u8>>,
    end: Option<Vec<u8>>,
}

type UndoEntry = (Vec<u8>, Option<Option<Vec<u8>>>);

/// The modes of a transaction, and what else a session can set.
#[derive(Debug, Clone, Copy)]
pub(crate) struct TxModes {
    pub isolation: IsolationLevel,
    pub read_only: bool,
    /// How many bytes one sort or table of a query may take in memory.
    pub work_mem: u64,
}

impl Default for TxModes {
    fn default() -> Self {
        Self {
            isolation: IsolationLevel::SnapshotIsolation,
            read_only: false,
            work_mem: DEFAULT_WORK_MEM,
        }
    }
}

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
    /// Ranges that must be unchanged at commit under every isolation level.
    guarded_ranges: Vec<KeyRange>,
    savepoints: Vec<SavepointMark>,
    /// Undo log storing `(key, previous_write_set_entry)` when savepoints are active.
    undo_log: Vec<UndoEntry>,
    finished: bool,
    cancel: CancelHandle,
    /// Time at which this transaction began, in microseconds since 1970.
    started: i64,
    /// Whether statements may not change data.
    read_only: bool,
    /// The settings of the session, and the modes with which it starts transactions.
    defaults: TxModes,
    /// What `SET LOCAL work_mem` said, if anything.
    local_work_mem: Option<u64>,
    /// Where queries keep what is too large for `work_mem`.
    space: Option<Space>,
    /// The numbers that the session took from sequences.
    numbers: SessionNumbers,
    /// References to check before commit. Some may be from work that was rolled back to a
    /// savepoint, which does no harm.
    deferred_checks: Vec<(Check, Vec<Value>)>,
    /// What `SET CONSTRAINTS ALL` said, if anything.
    defer_all: Option<bool>,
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

    /// Returns the time that `now()` has in this transaction.
    pub(crate) const fn started(&self) -> i64 {
        self.started
    }

    pub(crate) const fn is_read_only(&self) -> bool {
        self.read_only
    }

    pub(crate) const fn set_read_only(&mut self, read_only: bool) {
        self.read_only = read_only;
    }

    pub(crate) const fn session_defaults(&self) -> TxModes {
        self.defaults
    }

    pub(crate) const fn set_session_defaults(&mut self, defaults: TxModes) {
        self.defaults = defaults;
    }

    pub(crate) fn work_mem(&self) -> u64 {
        self.local_work_mem.unwrap_or(self.defaults.work_mem)
    }

    pub(crate) const fn local_work_mem(&self) -> Option<u64> {
        self.local_work_mem
    }

    pub(crate) const fn set_local_work_mem(&mut self, bytes: Option<u64>) {
        self.local_work_mem = bytes;
    }

    pub(crate) fn set_space(&mut self, space: Space) {
        self.space = Some(space);
    }

    pub(crate) fn workspace(&self) -> Workspace {
        Workspace::new(self.space.clone(), self.work_mem(), self.cancel.clone())
    }

    /// Returns how much the session has written to temporary files.
    pub(crate) fn temporary_bytes(&self) -> u64 {
        self.space.as_ref().map_or(0, Space::written)
    }

    pub(crate) fn set_session_numbers(&mut self, numbers: SessionNumbers) {
        self.numbers = numbers;
    }

    pub(crate) const fn session_numbers(&self) -> &SessionNumbers {
        &self.numbers
    }

    /// Takes the next number of a sequence, which stays taken if this transaction is rolled back.
    pub(crate) fn next_number(&mut self, sequence: &Sequence) -> Result<i64> {
        if self.read_only {
            return Err(SqlError::read_only_tx());
        }
        let number = (self.manager.sequences).next(&self.manager.engine, sequence, |key| {
            self.committed_before(key)
        })?;
        self.numbers.remember(sequence, number, true);
        Ok(number)
    }

    /// Makes `number` the last one that was taken, or else the next one.
    pub(crate) fn set_number(
        &mut self,
        sequence: &Sequence,
        number: i64,
        is_taken: bool,
    ) -> Result<()> {
        if self.read_only {
            return Err(SqlError::read_only_tx());
        }
        (self.manager.sequences).set(&self.manager.engine, sequence, number, is_taken)?;
        if is_taken {
            self.numbers.remember(sequence, number, false);
        }
        Ok(())
    }

    /// Returns where the counter of a sequence is.
    pub(crate) fn sequence_position(&self, sequence: &Sequence) -> Result<Position> {
        (self.manager.sequences).position(&self.manager.engine, sequence, |key| {
            self.committed_before(key)
        })
    }

    /// Like [`Transaction::sequence_position`], before the options of the sequence change.
    pub(crate) fn settle_sequence(&self, sequence: &Sequence) -> Result<Position> {
        (self.manager.sequences).settle(&self.manager.engine, sequence, |key| {
            self.committed_before(key)
        })
    }

    /// Reads a value as it was when this transaction began.
    fn committed_before(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        match &self.snapshot {
            Some(snapshot) => Ok(snapshot.get(key)?),
            None => Ok(None),
        }
    }

    /// Returns whether a constraint that can be deferred is, which it is by default if
    /// `initially`.
    pub(crate) fn defers_constraints(&self, initially: bool) -> bool {
        self.defer_all.unwrap_or(initially)
    }

    pub(crate) const fn set_defers_constraints(&mut self, deferred: bool) {
        self.defer_all = Some(deferred);
    }

    pub(crate) fn defer_check(&mut self, check: Check, values: Vec<Value>) {
        self.deferred_checks.push((check, values));
    }

    pub(crate) fn take_deferred_checks(&mut self) -> Vec<(Check, Vec<Value>)> {
        std::mem::take(&mut self.deferred_checks)
    }

    pub(crate) fn set_cancel_handle(&mut self, cancel: CancelHandle) {
        self.cancel = cancel;
    }

    /// Fails if the running statement was cancelled. Called wherever a statement may take long.
    pub(crate) fn check_cancelled(&self) -> Result<()> {
        self.cancel.check()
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

        // `BTreeMap::range` panics for these.
        if let (Some(start), Some(end)) = (start, end)
            && start >= end
        {
            return Ok(Vec::new());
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

    /// Like [`Transaction::scan`], for [`Transaction::scan_next`]. The whole range counts as read.
    pub(crate) fn start_scan(&mut self, start: &[u8], end: Option<&[u8]>) -> Result<RangeScan> {
        if self.isolation == IsolationLevel::Serializable {
            self.range_reads
                .push((Some(start.to_vec()), end.map(<[u8]>::to_vec)));
        }
        let snap = self
            .snapshot
            .as_ref()
            .ok_or_else(|| SqlError::Internal("transaction snapshot already released".into()))?;
        Ok(RangeScan {
            base: Some(snap.iter(Some(start), end)?),
            next: None,
            start: Bound::Included(start.to_vec()),
            end: end.map(<[u8]>::to_vec),
        })
    }

    /// Returns the next pair of `scan`. The transaction must not write to its range before the
    /// last one.
    pub(crate) fn scan_next(&self, scan: &mut RangeScan) -> Result<Option<(Vec<u8>, Vec<u8>)>> {
        loop {
            if scan.next.is_none()
                && let Some(base) = &mut scan.base
            {
                scan.next = base.next().transpose()?;
                if scan.next.is_none() {
                    scan.base = None;
                }
            }
            // `BTreeMap::range` panics if it ends before it starts.
            let written = match (&scan.start, &scan.end) {
                (Bound::Included(start), Some(end)) if start >= end => None,
                (start, end) => {
                    let end = end.as_deref().map_or(Bound::Unbounded, Bound::Excluded);
                    let range = (start.as_ref().map(Vec::as_slice), end);
                    self.write_set.range::<[u8], _>(range).next()
                }
            };
            let stored = scan.next.as_ref().map(|(key, _)| key);
            let Some((key, value)) = written.filter(|(key, _)| stored.is_none_or(|k| *key <= k))
            else {
                let stored = scan.next.take();
                if let Some((key, _)) = &stored {
                    scan.start = Bound::Excluded(key.clone());
                }
                return Ok(stored);
            };
            if stored == Some(key) {
                scan.next = None;
            }
            scan.start = Bound::Excluded(key.clone());
            if let Some(value) = value {
                return Ok(Some((key.clone(), value.clone())));
            }
        }
    }

    /// Makes commit fail if another transaction commits a write to `[start, end)` after
    /// this transaction's snapshot, whatever the isolation level.
    pub fn guard_range(&mut self, start: Vec<u8>, end: Option<Vec<u8>>) {
        let range = (Some(start), end);
        if !self.guarded_ranges.contains(&range) {
            self.guarded_ranges.push(range);
        }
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

    pub(crate) fn has_writes(&self) -> bool {
        !self.write_set.is_empty()
    }

    /// Returns the number of savepoints that are nested at this point.
    pub(crate) const fn savepoint_depth(&self) -> usize {
        self.savepoints.len()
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

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// A scan in steps must return the same as one at once, also for what the transaction wrote.
    #[test]
    fn scanning_in_steps_finds_the_same() {
        let dir = std::env::temp_dir().join(format!("sable_scan_steps_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let engine = Engine::open(&dir, sable_kv::EngineOptions::default()).unwrap();
        let manager = TransactionManager::new(engine);
        let mut state = 7u64;
        let mut random = |n: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % n
        };
        for round in 0..60u8 {
            let mut tx = manager.begin(IsolationLevel::Serializable).unwrap();
            for _ in 0..random(12) {
                let key = vec![random(30) as u8; 1 + random(2) as usize];
                match random(3) {
                    0 => tx.delete(key),
                    _ => tx.put(key, vec![round]),
                }
            }
            for _ in 0..40 {
                let (start, end) = ([random(32) as u8], [random(32) as u8]);
                let end = (random(4) > 0).then_some(&end[..]);
                let mut scan = tx.start_scan(&start, end).unwrap();
                let mut found = Vec::new();
                while let Some(pair) = tx.scan_next(&mut scan).unwrap() {
                    found.push(pair);
                }
                assert!(tx.scan_next(&mut scan).unwrap().is_none());
                assert_eq!(found, tx.scan(Some(&start), end).unwrap());
                // Both note what they read.
                assert_eq!(tx.range_reads.pop(), tx.range_reads.pop());
            }
            manager.commit(tx).unwrap();
            if round == 30 {
                manager.engine().compact_all().unwrap();
            }
        }
        drop(manager);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
