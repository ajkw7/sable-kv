use std::collections::HashMap;
use std::fs::{File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{
    Arc, Condvar, Mutex, MutexGuard, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard,
};
use std::thread::JoinHandle;

use crate::compaction::{
    CompactionConfig, CompactionPlan, open_readers, pick_compaction_level, remove_sst_files,
};
use crate::error::{Error, Result};
use crate::iter::{KWayMergeIter, MergeSource, ScanIter};
use crate::manifest::{FileMeta, ManifestState, NUM_LEVELS, cleanup_orphaned_files, sync_dir};
use crate::memtable::{LookupResult, MemTable, WriteBatch};
use crate::sstable::{SsTableMeta, SsTableReader, SsTableWriter, SstGetOutcome};
use crate::wal::{SyncMode, Wal, WalOp};

const LOCK_FILE: &str = "LOCK";

/// Configuration options for opening an [`Engine`].
#[derive(Debug, Clone)]
pub struct EngineOptions {
    pub memtable_size_bytes: usize,
    pub sync_mode: SyncMode,
    pub bloom_enabled: bool,
    pub compaction: CompactionConfig,
}

impl Default for EngineOptions {
    fn default() -> Self {
        Self {
            memtable_size_bytes: 1024 * 1024,
            sync_mode: SyncMode::SyncOnWrite,
            bloom_enabled: true,
            compaction: CompactionConfig::default(),
        }
    }
}

/// Live operational telemetry for the storage engine.
#[derive(Debug, Clone, PartialEq)]
pub struct EngineStats {
    pub write_amplification: f64,
    pub user_bytes_written: u64,
    pub wal_bytes_written: u64,
    pub sst_bytes_written: u64,
    pub bloom_skips: u64,
    pub bloom_false_positives: u64,
    pub compactions_total: u64,
    /// Background flushes or compactions that failed; each is retried by a later write.
    /// [`Engine::background_error`] has the latest error, and [`Engine::flush`] returns
    /// its own.
    pub flush_failures: u64,
    pub level_files: Vec<usize>,
    pub level_bytes: Vec<u64>,
    pub memtable_bytes: usize,
}

struct Metrics {
    user_bytes_written: AtomicU64,
    wal_bytes_written: AtomicU64,
    sst_bytes_written: AtomicU64,
    bloom_skips: AtomicU64,
    bloom_false_positives: AtomicU64,
    compactions_total: AtomicU64,
    flush_failures: AtomicU64,
}

impl Metrics {
    fn new() -> Self {
        Self {
            user_bytes_written: AtomicU64::new(0),
            wal_bytes_written: AtomicU64::new(0),
            sst_bytes_written: AtomicU64::new(0),
            bloom_skips: AtomicU64::new(0),
            bloom_false_positives: AtomicU64::new(0),
            compactions_total: AtomicU64::new(0),
            flush_failures: AtomicU64::new(0),
        }
    }
}

/// What reads see. Its lock is held only for work in memory, never across file I/O.
struct DbState {
    memtable: MemTable,
    /// Full memtable that is being written to an SSTable.
    frozen: Option<Arc<FrozenMemTable>>,
    version: Arc<Version>,
    next_seq: u64,
}

/// A memtable that takes no more writes. Its WALs are kept until it is in an SSTable.
struct FrozenMemTable {
    table: MemTable,
    /// The WAL that took over from this memtable's; every older one ends with it.
    next_wal_id: u64,
}

/// Immutable set of live SSTables. A read keeps the one it started with.
struct Version {
    levels: Vec<Vec<FileMeta>>,
    readers: HashMap<u64, Arc<SsTableReader>>,
}

struct WriterState {
    wal: Wal,
    /// Set while the last attempt to flush `DbState::frozen` failed. Writers then let the
    /// memtable grow and ask for a retry instead of waiting for room.
    flush_failed: bool,
}

/// Owned by whoever flushes or compacts, so only one thread changes MANIFEST at a time.
struct Maintenance {
    /// Contents of the MANIFEST on disk.
    manifest: ManifestState,
    /// SSTables that `manifest` dropped but that may still be named after a power loss.
    obsolete: Vec<Arc<SsTableReader>>,
    /// Set when the last `MANIFEST` rename may not survive power loss yet. Until it does,
    /// the files that the previous MANIFEST names are kept.
    unsynced: bool,
}

#[derive(Default)]
struct WorkerSignal {
    work: bool,
    stop: bool,
}

#[cfg(test)]
type TestHook = Arc<dyn Fn(&str) -> Result<()> + Send + Sync>;

/// Lock order: `maintenance -> writer -> state -> active_snapshots`. `signal` and
/// `last_error` are leaves.
struct EngineInner {
    dir: PathBuf,
    options: EngineOptions,
    state: RwLock<DbState>,
    writer: Mutex<WriterState>,
    /// Signalled, with `writer`, whenever an attempt to flush the frozen memtable ends.
    room: Condvar,
    maintenance: Mutex<Maintenance>,
    next_file_id: AtomicU64,
    active_snapshots: Mutex<Vec<u64>>,
    metrics: Metrics,
    last_error: Mutex<Option<String>>,
    signal: Mutex<WorkerSignal>,
    signal_changed: Condvar,
    closing: AtomicBool,
    #[cfg(test)]
    hook: Mutex<Option<TestHook>>,
    /// Exclusive lock on the data directory, released when the last handle is dropped.
    _dir_lock: File,
}

/// Shared by every [`Engine`] clone and [`Snapshot`]; stops the worker when dropped.
struct EngineHandle {
    core: Arc<EngineInner>,
    worker: Option<JoinHandle<()>>,
}

impl Drop for EngineHandle {
    fn drop(&mut self) {
        self.core.closing.store(true, Ordering::Release);
        self.core.signal_worker(|s| s.stop = true);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// Pure-Rust LSM-Tree key-value storage engine.
///
/// A background thread writes full memtables to SSTables and compacts them. Reads are
/// never blocked by it. Writes wait only when a second memtable fills up before the first
/// one is on disk.
#[derive(Clone)]
pub struct Engine {
    inner: Arc<EngineHandle>,
}

/// Point-in-time consistent read view over the database.
pub struct Snapshot {
    seq: u64,
    inner: Arc<EngineHandle>,
}

impl Drop for Snapshot {
    fn drop(&mut self) {
        if let Ok(mut snaps) = self.inner.core.active_snapshots.lock()
            && let Some(pos) = snaps.iter().position(|&s| s == self.seq)
        {
            snaps.swap_remove(pos);
        }
    }
}

impl Snapshot {
    /// Returns the sequence number pinned by this snapshot.
    #[must_use]
    pub const fn seq(&self) -> u64 {
        self.seq
    }

    /// Reads the value for `key` as of this snapshot's sequence number.
    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.inner.core.get_at(key, Some(self.seq))
    }

    /// Scans all live key-value pairs in `[start, end)` as of this snapshot.
    pub fn scan(
        &self,
        start: Option<&[u8]>,
        end: Option<&[u8]>,
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        self.iter(start, end)?.collect()
    }

    /// Like [`Snapshot::scan`], but reads the pairs from disk as they are needed. The iterator
    /// keeps the files that it reads, and a copy of what was only in memory.
    pub fn iter(&self, start: Option<&[u8]>, end: Option<&[u8]>) -> Result<ScanIter> {
        self.inner.core.scan_at(Some(self.seq), start, end)
    }
}

impl Engine {
    /// Opens or creates an LSM-Tree database at `dir`.
    ///
    /// Fails if another process, or another [`Engine`] in this one, has it open. The
    /// directory stays locked until every clone and [`Snapshot`] is dropped.
    pub fn open(dir: impl AsRef<Path>, options: EngineOptions) -> Result<Self> {
        let dir = dir.as_ref().to_path_buf();
        std::fs::create_dir_all(&dir)?;
        let dir_lock = lock_dir(&dir)?;

        let mut manifest = ManifestState::load_or_default(&dir)?;
        let active_wal = wal_path(&dir, manifest.active_wal_id);
        // Only a database that was never written to may lack its active WAL.
        if !active_wal.exists() && !is_new_database(&dir)? {
            return Err(Error::Corruption(format!(
                "active WAL {} is missing",
                active_wal.display()
            )));
        }
        let _ = cleanup_orphaned_files(&dir, &manifest)?;

        let mut readers = HashMap::new();
        for level in &manifest.levels {
            readers.extend(open_readers(&dir, level)?);
        }

        let recovered = recover_wals(&dir, manifest.active_wal_id)?;
        if let Some(last_seq) = recovered.last_seq {
            manifest.next_seq = manifest.next_seq.max(last_seq + 1);
        }
        let next_file_id = manifest.next_file_id.max(recovered.max_wal_id + 1);

        let wal = Wal::open(wal_path(&dir, recovered.current_wal_id), options.sync_mode)?;
        sync_dir(&dir)?;
        if let Some(parent) = dir.canonicalize()?.parent() {
            // Best effort: the parent may not be readable by this user.
            let _ = sync_dir(parent);
        }

        let core = Arc::new(EngineInner {
            dir,
            options,
            state: RwLock::new(DbState {
                memtable: recovered.memtable,
                frozen: None,
                version: Arc::new(Version {
                    levels: manifest.levels.clone(),
                    readers,
                }),
                next_seq: manifest.next_seq,
            }),
            writer: Mutex::new(WriterState {
                wal,
                flush_failed: false,
            }),
            room: Condvar::new(),
            maintenance: Mutex::new(Maintenance {
                manifest,
                obsolete: Vec::new(),
                unsynced: false,
            }),
            next_file_id: AtomicU64::new(next_file_id),
            active_snapshots: Mutex::new(Vec::new()),
            metrics: Metrics::new(),
            last_error: Mutex::new(None),
            signal: Mutex::new(WorkerSignal::default()),
            signal_changed: Condvar::new(),
            closing: AtomicBool::new(false),
            #[cfg(test)]
            hook: Mutex::new(None),
            _dir_lock: dir_lock,
        });
        let worker = {
            let core = Arc::clone(&core);
            std::thread::Builder::new()
                .name("sable-kv-worker".into())
                .spawn(move || core.run_worker())?
        };
        Ok(Self {
            inner: Arc::new(EngineHandle {
                core,
                worker: Some(worker),
            }),
        })
    }

    /// Inserts or overwrites `key` with `value`.
    pub fn put(&self, key: &[u8], value: &[u8]) -> Result<()> {
        let mut batch = WriteBatch::new();
        batch.put(key.to_vec(), value.to_vec());
        self.write_batch(batch)
    }

    /// Deletes `key` by writing a tombstone.
    pub fn delete(&self, key: &[u8]) -> Result<()> {
        let mut batch = WriteBatch::new();
        batch.delete(key.to_vec());
        self.write_batch(batch)
    }

    /// Atomically applies a [`WriteBatch`] to the WAL and memtable.
    pub fn write_batch(&self, batch: WriteBatch) -> Result<()> {
        self.write_batch_with_seq(batch).map(|_| ())
    }

    /// Atomically applies a [`WriteBatch`] to the WAL and memtable, returning
    /// the highest sequence number assigned (or [`Engine::latest_seq`] if empty).
    ///
    /// An error means the batch was not applied. A failed background flush is not an
    /// error here because the batch is already in the WAL; see
    /// [`Engine::background_error`] and [`EngineStats::flush_failures`].
    pub fn write_batch_with_seq(&self, batch: WriteBatch) -> Result<u64> {
        if batch.is_empty() {
            return self.latest_seq();
        }

        let core = &self.inner.core;
        let user_bytes: u64 = batch
            .ops()
            .iter()
            .map(|op| match op {
                WalOp::Put { key, value } => (key.len() + value.len()) as u64,
                WalOp::Delete { key } => key.len() as u64,
            })
            .sum();

        let mut writer = core.wait_for_room(core.lock_writer()?)?;
        // Only the holder of `writer` changes `next_seq`.
        let base_seq = core.read_state()?.next_seq;
        let wal_bytes = writer.wal.append(base_seq, batch.ops())?;
        let next_seq = base_seq + batch.len() as u64;
        {
            let mut st = core.write_state()?;
            st.memtable.apply_ops(base_seq, batch.ops());
            st.next_seq = next_seq;
        }
        core.metrics
            .user_bytes_written
            .fetch_add(user_bytes, Ordering::Relaxed);
        core.metrics
            .wal_bytes_written
            .fetch_add(wal_bytes, Ordering::Relaxed);

        // The batch is committed whatever happens here; the next write tries again.
        if let Err(err) = core.freeze_if_full(&mut writer) {
            core.record_failure(&err);
        }
        Ok(next_seq - 1)
    }

    /// Returns the latest committed sequence number (0 if no writes have occurred).
    pub fn latest_seq(&self) -> Result<u64> {
        Ok(self.inner.core.read_state()?.next_seq.saturating_sub(1))
    }

    /// Reads the latest value for `key`.
    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.inner.core.get_at(key, None)
    }

    /// Scans all live key-value pairs in `[start, end)`.
    pub fn scan(
        &self,
        start: Option<&[u8]>,
        end: Option<&[u8]>,
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        self.inner.core.scan_at(None, start, end)?.collect()
    }

    /// Returns the data directory.
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.inner.core.dir
    }

    /// Creates a consistent point-in-time [`Snapshot`].
    pub fn snapshot(&self) -> Snapshot {
        // Hold the `state` read lock while registering into `active_snapshots`: compaction
        // reads the list under it too, so it either sees this snapshot or started from
        // files that hold nothing newer than `seq`.
        let core = &self.inner.core;
        let seq = if let Ok(st) = core.state.read() {
            let seq = st.next_seq.saturating_sub(1);
            if let Ok(mut snaps) = core.active_snapshots.lock() {
                snaps.push(seq);
            }
            seq
        } else {
            0
        };
        Snapshot {
            seq,
            inner: Arc::clone(&self.inner),
        }
    }

    /// Writes everything committed so far to SSTables, then compacts every level that is
    /// over its limit. Other threads can read and write meanwhile.
    pub fn flush(&self) -> Result<()> {
        self.inner.core.flush_now(false)
    }

    /// Like [`Engine::flush`], but always compacts L0 as well.
    pub fn compact_all(&self) -> Result<()> {
        self.inner.core.flush_now(true)
    }

    /// Returns the error of the last background flush or compaction, or `None` if it
    /// succeeded. Committed writes are safe in the WAL, but it and the memtable keep
    /// growing until a flush succeeds.
    #[must_use]
    pub fn background_error(&self) -> Option<String> {
        self.inner
            .core
            .last_error
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Returns a snapshot of live engine statistics.
    #[must_use]
    pub fn stats(&self) -> EngineStats {
        let core = &self.inner.core;
        let metrics = &core.metrics;
        let user_bytes = metrics.user_bytes_written.load(Ordering::Relaxed);
        let wal_bytes = metrics.wal_bytes_written.load(Ordering::Relaxed);
        let sst_bytes = metrics.sst_bytes_written.load(Ordering::Relaxed);
        let total_disk_written = wal_bytes + sst_bytes;
        let write_amplification = if user_bytes == 0 {
            0.0
        } else {
            total_disk_written as f64 / user_bytes as f64
        };

        let (level_files, level_bytes, memtable_bytes) = core
            .state
            .read()
            .map(|st| {
                let levels = &st.version.levels;
                let lf: Vec<usize> = levels.iter().map(Vec::len).collect();
                let lb: Vec<u64> = levels
                    .iter()
                    .map(|lvl| lvl.iter().map(|f| f.size_bytes).sum())
                    .collect();
                let frozen = st.frozen.as_ref().map_or(0, |f| f.table.approx_bytes());
                (lf, lb, st.memtable.approx_bytes() + frozen)
            })
            .unwrap_or_else(|_| (vec![0; NUM_LEVELS], vec![0; NUM_LEVELS], 0));

        EngineStats {
            write_amplification,
            user_bytes_written: user_bytes,
            wal_bytes_written: wal_bytes,
            sst_bytes_written: sst_bytes,
            bloom_skips: metrics.bloom_skips.load(Ordering::Relaxed),
            bloom_false_positives: metrics.bloom_false_positives.load(Ordering::Relaxed),
            compactions_total: metrics.compactions_total.load(Ordering::Relaxed),
            flush_failures: metrics.flush_failures.load(Ordering::Relaxed),
            level_files,
            level_bytes,
            memtable_bytes,
        }
    }
}

/// Takes the exclusive lock on `dir`. The OS releases it if the process dies.
fn lock_dir(dir: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(LOCK_FILE))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => Err(Error::Io(std::io::Error::new(
            std::io::ErrorKind::WouldBlock,
            format!("database directory {} is already open", dir.display()),
        ))),
        Err(TryLockError::Error(err)) => Err(err.into()),
    }
}

/// Returns `true` if `dir` holds no MANIFEST, SSTable or WAL.
fn is_new_database(dir: &Path) -> Result<bool> {
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        let ext = path.extension().and_then(|e| e.to_str());
        if path.file_name().is_some_and(|n| n == "MANIFEST") || matches!(ext, Some("sst" | "wal")) {
            return Ok(false);
        }
    }
    Ok(true)
}

fn wal_path(dir: &Path, id: u64) -> PathBuf {
    dir.join(format!("{id:06}.wal"))
}

/// Returns the ids of all WAL files in `dir`, ascending.
fn wal_ids(dir: &Path) -> Result<Vec<u64>> {
    let mut ids = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let name = entry?.file_name();
        if let Some(id) = name
            .to_str()
            .and_then(|n| n.strip_suffix(".wal"))
            .and_then(|stem| stem.parse::<u64>().ok())
        {
            ids.push(id);
        }
    }
    ids.sort_unstable();
    Ok(ids)
}

struct RecoveredWals {
    memtable: MemTable,
    last_seq: Option<u64>,
    /// The WAL to append to.
    current_wal_id: u64,
    max_wal_id: u64,
}

/// Replays the WAL that MANIFEST names and every later one, in order.
///
/// Later ones exist if the process stopped before a full memtable was in an SSTable. They
/// must continue the sequence numbers of the log before them. Logs that are not needed
/// any more, and later ones without a record, are deleted.
fn recover_wals(dir: &Path, active_wal_id: u64) -> Result<RecoveredWals> {
    let on_disk = wal_ids(dir)?;
    let mut out = RecoveredWals {
        memtable: MemTable::new(),
        last_seq: None,
        current_wal_id: active_wal_id,
        max_wal_id: on_disk.last().copied().unwrap_or(0).max(active_wal_id),
    };
    let later = on_disk.iter().copied().filter(|&id| id > active_wal_id);
    for id in std::iter::once(active_wal_id).chain(later) {
        let (records, _) = Wal::recover(wal_path(dir, id))?;
        for rec in records.iter().filter(|r| !r.ops.is_empty()) {
            if id != out.current_wal_id && out.last_seq.map(|s| s + 1) != Some(rec.base_seq) {
                return Err(Error::Corruption(format!(
                    "WAL {id:06} starts at sequence {}, but the log before it ends at {}",
                    rec.base_seq,
                    out.last_seq.unwrap_or(0)
                )));
            }
            out.current_wal_id = id;
            out.last_seq = Some(rec.base_seq + rec.ops.len() as u64 - 1);
            out.memtable.apply_ops(rec.base_seq, &rec.ops);
        }
    }
    for id in on_disk {
        if id < active_wal_id || id > out.current_wal_id {
            let _ = std::fs::remove_file(wal_path(dir, id));
        }
    }
    Ok(out)
}

impl EngineInner {
    fn read_state(&self) -> Result<RwLockReadGuard<'_, DbState>> {
        self.state
            .read()
            .map_err(|_| Error::Corruption("state rwlock poisoned".into()))
    }

    fn write_state(&self) -> Result<RwLockWriteGuard<'_, DbState>> {
        self.state
            .write()
            .map_err(|_| Error::Corruption("state rwlock poisoned".into()))
    }

    fn lock_writer(&self) -> Result<MutexGuard<'_, WriterState>> {
        self.writer
            .lock()
            .map_err(|_| Error::Corruption("write mutex poisoned".into()))
    }

    fn lock_maintenance(&self) -> Result<MutexGuard<'_, Maintenance>> {
        self.maintenance
            .lock()
            .map_err(|_| Error::Corruption("maintenance mutex poisoned".into()))
    }

    fn allocate_file_id(&self) -> u64 {
        self.next_file_id.fetch_add(1, Ordering::Relaxed)
    }

    /// Marks a step that tests can stop at, fail, or copy the directory in.
    #[cfg(test)]
    fn step(&self, name: &str) -> Result<()> {
        let hook = self.hook.lock().ok().and_then(|h| h.clone());
        hook.map_or(Ok(()), |hook| hook(name))
    }

    #[cfg(not(test))]
    #[allow(clippy::unused_self, clippy::unnecessary_wraps)]
    const fn step(&self, _name: &str) -> Result<()> {
        Ok(())
    }

    fn record_failure(&self, err: &Error) {
        self.metrics.flush_failures.fetch_add(1, Ordering::Relaxed);
        *self
            .last_error
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(err.to_string());
    }

    fn signal_worker(&self, change: impl FnOnce(&mut WorkerSignal)) {
        change(&mut self.signal.lock().unwrap_or_else(PoisonError::into_inner));
        self.signal_changed.notify_one();
    }

    /// Body of the background thread.
    fn run_worker(&self) {
        loop {
            {
                let mut signal = self.signal.lock().unwrap_or_else(PoisonError::into_inner);
                while !signal.work && !signal.stop {
                    signal = self
                        .signal_changed
                        .wait(signal)
                        .unwrap_or_else(PoisonError::into_inner);
                }
                if signal.stop {
                    break;
                }
                signal.work = false;
            }
            self.background_pass(|m| {
                self.maintain(m, false, || self.closing.load(Ordering::Acquire))
            });
        }
        // Closing: shorten the next open. If this fails, that open replays the WALs.
        if self.state.read().is_ok_and(|st| st.frozen.is_some()) {
            self.background_pass(|m| self.flush_frozen(m));
        }
    }

    fn background_pass(&self, work: impl FnOnce(&mut Maintenance) -> Result<()>) {
        // A panic must not leave writers waiting for room for ever.
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            work(&mut *self.lock_maintenance()?)
        }))
        .unwrap_or_else(|_| Err(Error::Corruption("background worker panicked".into())));
        match result {
            Ok(()) => {
                *self
                    .last_error
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner) = None;
            }
            Err(err) => {
                self.record_failure(&err);
                if self.state.read().map_or(true, |st| st.frozen.is_some()) {
                    self.flush_attempted(true);
                }
            }
        }
    }

    /// Lets waiting writers go on after an attempt to flush the frozen memtable.
    fn flush_attempted(&self, failed: bool) {
        self.writer
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .flush_failed = failed;
        self.room.notify_all();
    }

    /// Returns whether the memtable is full, and whether an older one is not flushed yet.
    fn memtable_pressure(&self) -> Result<(bool, bool)> {
        let st = self.read_state()?;
        Ok((
            st.memtable.approx_bytes() >= self.options.memtable_size_bytes,
            st.frozen.is_some(),
        ))
    }

    /// Waits while two memtables are full, unless flushing is failing.
    fn wait_for_room<'a>(
        &'a self,
        mut writer: MutexGuard<'a, WriterState>,
    ) -> Result<MutexGuard<'a, WriterState>> {
        while !writer.flush_failed && self.memtable_pressure()? == (true, true) {
            writer = self
                .room
                .wait(writer)
                .map_err(|_| Error::Corruption("write mutex poisoned".into()))?;
        }
        Ok(writer)
    }

    /// Hands a full memtable to the worker, or asks it to retry a failed flush.
    fn freeze_if_full(&self, writer: &mut WriterState) -> Result<()> {
        match self.memtable_pressure()? {
            (true, false) => self.freeze_memtable(writer)?,
            (true, true) if writer.flush_failed => {}
            _ => return Ok(()),
        }
        self.signal_worker(|s| s.work = true);
        Ok(())
    }

    /// Starts a new WAL and memtable. `DbState::frozen` must be empty.
    ///
    /// MANIFEST still names the oldest WAL in use, and recovery replays the later ones
    /// after it, so nothing needs to be committed here. The old WAL is durable before the
    /// new one takes a record, which keeps what recovery sees a prefix of the writes.
    fn freeze_memtable(&self, writer: &mut WriterState) -> Result<()> {
        writer.wal.seal()?;
        let next_wal_id = self.allocate_file_id();
        let path = wal_path(&self.dir, next_wal_id);
        let created = Wal::create(&path, self.options.sync_mode).and_then(|wal| {
            sync_dir(&self.dir)?;
            self.step("freeze:wal_created")?;
            Ok(wal)
        });
        let wal = match created {
            Ok(wal) => wal,
            Err(err) => {
                let _ = std::fs::remove_file(path);
                return Err(err);
            }
        };
        let mut st = self.write_state()?;
        let table = std::mem::take(&mut st.memtable);
        st.frozen = Some(Arc::new(FrozenMemTable { table, next_wal_id }));
        writer.wal = wal;
        Ok(())
    }

    /// Flushes and compacts on the calling thread.
    fn flush_now(&self, compact_l0: bool) -> Result<()> {
        let mut m = self.lock_maintenance()?;
        self.flush_frozen(&mut m)?;
        {
            let mut writer = self.lock_writer()?;
            let needed = {
                let st = self.read_state()?;
                // If a writer froze it meanwhile, that covers all writes before this call.
                st.frozen.is_none() && !st.memtable.is_empty()
            };
            if needed {
                self.freeze_memtable(&mut writer)?;
            }
        }
        self.maintain(&mut m, compact_l0, || false)
    }

    /// Flushes the frozen memtable, then compacts until every level is within its limit.
    fn maintain(
        &self,
        m: &mut Maintenance,
        mut compact_l0: bool,
        cancelled: impl Fn() -> bool,
    ) -> Result<()> {
        self.flush_frozen(m)?;
        while !cancelled() {
            let l0_has_files = m.manifest.levels.first().is_some_and(|l0| !l0.is_empty());
            let level = if std::mem::take(&mut compact_l0) && l0_has_files {
                Some(0)
            } else {
                pick_compaction_level(&m.manifest, self.options.compaction)
            };
            let Some(plan) = level.and_then(|level| CompactionPlan::new(&m.manifest, level)) else {
                break;
            };
            self.compact(m, &plan, &cancelled)?;
            // Writers may be waiting for room.
            self.flush_frozen(m)?;
        }
        Ok(())
    }

    fn flush_frozen(&self, m: &mut Maintenance) -> Result<()> {
        let result = self.try_flush_frozen(m);
        self.flush_attempted(result.is_err());
        result
    }

    fn try_flush_frozen(&self, m: &mut Maintenance) -> Result<()> {
        if m.unsynced {
            self.finish_commit(m)?;
        }
        let (frozen, version) = {
            let st = self.read_state()?;
            let Some(frozen) = st.frozen.clone() else {
                return Ok(());
            };
            (frozen, Arc::clone(&st.version))
        };

        let id = self.allocate_file_id();
        let written = self.write_memtable(&frozen.table, id).and_then(|meta| {
            let files = vec![FileMeta::from_sst(meta, 0)];
            let new_readers = open_readers(&self.dir, &files)?;
            self.step("flush:sst_written")?;
            Ok((files, new_readers))
        });
        let (files, new_readers) = match written {
            Ok(written) => written,
            Err(err) => {
                remove_sst_files(&self.dir, &[id]);
                return Err(err);
            }
        };

        let mut manifest = m.manifest.clone();
        if let Some(l0) = manifest.levels.get_mut(0) {
            l0.extend(files);
        }
        manifest.active_wal_id = frozen.next_wal_id;
        // Not the latest sequence number: the WALs may lose newer writes in a power loss.
        manifest.next_seq = manifest.next_seq.max(frozen.table.max_seq() + 1);
        let mut readers = version.readers.clone();
        readers.extend(new_readers);
        self.commit(m, manifest, readers, &[id], Vec::new(), true)
    }

    fn write_memtable(&self, table: &MemTable, id: u64) -> Result<SsTableMeta> {
        let mut writer = SsTableWriter::create(&self.dir, id)?;
        for (k, v) in table.iter() {
            writer.add(k, v)?;
        }
        let meta = writer.finish()?;
        self.metrics
            .sst_bytes_written
            .fetch_add(meta.size_bytes, Ordering::Relaxed);
        Ok(meta)
    }

    fn compact(
        &self,
        m: &mut Maintenance,
        plan: &CompactionPlan,
        cancelled: impl Fn() -> bool,
    ) -> Result<()> {
        self.step("compact:start")?;
        // Snapshots taken from here on see at least everything in the input files, so
        // only those that exist now need older versions of a key.
        let (version, oldest_snapshot) = {
            let st = self.read_state()?;
            let oldest = self
                .active_snapshots
                .lock()
                .map_err(|_| Error::Corruption("snapshot mutex poisoned".into()))?
                .iter()
                .copied()
                .min();
            (Arc::clone(&st.version), oldest)
        };
        let Some(files) = plan.run(
            &self.dir,
            &version.readers,
            self.options.compaction.target_file_size,
            oldest_snapshot,
            || self.allocate_file_id(),
            cancelled,
        )?
        else {
            return Ok(());
        };
        let ids: Vec<u64> = files.iter().map(|f| f.id).collect();
        let opened = open_readers(&self.dir, &files).and_then(|readers| {
            self.step("compact:outputs_written")?;
            Ok(readers)
        });
        let new_readers = match opened {
            Ok(readers) => readers,
            Err(err) => {
                remove_sst_files(&self.dir, &ids);
                return Err(err);
            }
        };
        let bytes_written: u64 = files.iter().map(|f| f.size_bytes).sum();

        let mut manifest = m.manifest.clone();
        plan.apply(&mut manifest, &files);
        let mut readers = version.readers.clone();
        let obsolete = plan
            .input_ids()
            .iter()
            .filter_map(|id| readers.remove(id))
            .collect();
        readers.extend(new_readers);
        self.commit(m, manifest, readers, &ids, obsolete, false)?;
        self.metrics
            .sst_bytes_written
            .fetch_add(bytes_written, Ordering::Relaxed);
        self.metrics
            .compactions_total
            .fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// Makes `manifest` the durable state, then shows it to reads.
    ///
    /// If MANIFEST cannot be replaced, nothing changes and `new_files` are deleted. The
    /// files it no longer needs go only once the new MANIFEST survives a power loss.
    fn commit(
        &self,
        m: &mut Maintenance,
        mut manifest: ManifestState,
        readers: HashMap<u64, Arc<SsTableReader>>,
        new_files: &[u64],
        obsolete: Vec<Arc<SsTableReader>>,
        flushed: bool,
    ) -> Result<()> {
        manifest.next_file_id = self.next_file_id.load(Ordering::Relaxed);
        if let Err(err) = manifest.replace_file(&self.dir) {
            remove_sst_files(&self.dir, new_files);
            return Err(err);
        }
        let version = Arc::new(Version {
            levels: manifest.levels.clone(),
            readers,
        });
        m.manifest = manifest;
        m.obsolete.extend(obsolete);
        m.unsynced = true;
        {
            let mut st = self.write_state()?;
            st.version = version;
            if flushed {
                st.frozen = None;
            }
        }
        self.finish_commit(m)
    }

    /// Syncs the MANIFEST rename and deletes the files that only older ones named.
    fn finish_commit(&self, m: &mut Maintenance) -> Result<()> {
        self.step("commit:manifest_replaced")?;
        sync_dir(&self.dir)?;
        m.unsynced = false;
        for reader in m.obsolete.drain(..) {
            reader.mark_obsolete();
        }
        // Best effort: the next open deletes them too.
        for id in wal_ids(&self.dir).unwrap_or_default() {
            if id < m.manifest.active_wal_id {
                let _ = std::fs::remove_file(wal_path(&self.dir, id));
            }
        }
        self.step("commit:done")
    }

    /// Reads `key` as of `read_seq`, or the latest value if it is `None`.
    fn get_at(&self, key: &[u8], read_seq: Option<u64>) -> Result<Option<Vec<u8>>> {
        // The sequence number and the files are taken together: a compaction finishing in
        // between could drop the version that belongs to an older number.
        let (read_seq, frozen, version) = {
            let st = self.read_state()?;
            let read_seq = read_seq.unwrap_or(st.next_seq.saturating_sub(1));
            match st.memtable.get(key, read_seq) {
                LookupResult::Value(v) => return Ok(Some(v)),
                LookupResult::Tombstone => return Ok(None),
                LookupResult::NotFound => {}
            }
            (read_seq, st.frozen.clone(), Arc::clone(&st.version))
        };
        if let Some(frozen) = frozen {
            match frozen.table.get(key, read_seq) {
                LookupResult::Value(v) => return Ok(Some(v)),
                LookupResult::Tombstone => return Ok(None),
                LookupResult::NotFound => {}
            }
        }

        let use_bloom = self.options.bloom_enabled;

        // L0 files can overlap; search newest-to-oldest by max_seq.
        if let Some(l0) = version.levels.first() {
            let mut l0_sorted: Vec<&FileMeta> = l0
                .iter()
                .filter(|f| f.min_key.as_slice() <= key && key <= f.max_key.as_slice())
                .collect();
            l0_sorted.sort_by_key(|a| std::cmp::Reverse(a.max_seq));

            for f in l0_sorted {
                if let Some(reader) = version.readers.get(&f.id) {
                    match self.probe_sst(reader, key, read_seq, use_bloom)? {
                        LookupResult::Value(v) => return Ok(Some(v)),
                        LookupResult::Tombstone => return Ok(None),
                        LookupResult::NotFound => {}
                    }
                }
            }
        }

        // L1..L3 are non-overlapping and sorted by min_key/max_key.
        for level_files in version.levels.iter().skip(1) {
            let idx = level_files.partition_point(|f| f.max_key.as_slice() < key);
            if let Some(f) = level_files.get(idx)
                && f.min_key.as_slice() <= key
                && let Some(reader) = version.readers.get(&f.id)
            {
                match self.probe_sst(reader, key, read_seq, use_bloom)? {
                    LookupResult::Value(v) => return Ok(Some(v)),
                    LookupResult::Tombstone => return Ok(None),
                    LookupResult::NotFound => {}
                }
            }
        }

        Ok(None)
    }

    fn probe_sst(
        &self,
        reader: &SsTableReader,
        key: &[u8],
        read_seq: u64,
        use_bloom: bool,
    ) -> Result<LookupResult> {
        let outcome = reader.get(key, read_seq, use_bloom)?;
        match &outcome {
            SstGetOutcome::BloomSkipped => {
                self.metrics.bloom_skips.fetch_add(1, Ordering::Relaxed);
            }
            SstGetOutcome::BloomFalsePositive => {
                self.metrics
                    .bloom_false_positives
                    .fetch_add(1, Ordering::Relaxed);
            }
            SstGetOutcome::Value(_) | SstGetOutcome::Tombstone | SstGetOutcome::NotFound => {}
        }
        Ok(LookupResult::from(outcome))
    }

    /// Scans `[start, end)` as of `read_seq`, or the latest state if it is `None`.
    fn scan_at(
        &self,
        read_seq: Option<u64>,
        start: Option<&[u8]>,
        end: Option<&[u8]>,
    ) -> Result<ScanIter> {
        let collect = |table: &MemTable| -> Vec<_> {
            table
                .iter_from(start)
                .take_while(|(k, _)| end.is_none_or(|e| k.user_key.as_slice() < e))
                .collect()
        };
        let (read_seq, mem_items, frozen, version) = {
            let st = self.read_state()?;
            (
                read_seq.unwrap_or(st.next_seq.saturating_sub(1)),
                collect(&st.memtable),
                st.frozen.clone(),
                Arc::clone(&st.version),
            )
        };

        let mut sources = vec![MergeSource::from_vec(mem_items)];
        if let Some(frozen) = frozen {
            sources.push(MergeSource::from_vec(collect(&frozen.table)));
        }

        for level_files in &version.levels {
            for f in level_files {
                if let Some(s) = start
                    && f.max_key.as_slice() < s
                {
                    continue;
                }
                if let Some(e) = end
                    && f.min_key.as_slice() >= e
                {
                    continue;
                }
                if let Some(reader) = version.readers.get(&f.id) {
                    sources.push(MergeSource::Sst(reader.iter(start)?));
                }
            }
        }

        let merged = KWayMergeIter::new(sources)?;
        Ok(ScanIter::new(merged, read_seq, start, end))
    }
}

#[cfg(test)]
#[path = "engine_tests.rs"]
mod tests;
