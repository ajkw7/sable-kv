use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use crate::compaction::{CompactionConfig, compact_level, pick_compaction_level};
use crate::error::Result;
use crate::iter::{KWayMergeIter, MergeSource, collect_visible_scan};
use crate::manifest::{FileMeta, ManifestState, NUM_LEVELS, cleanup_orphaned_files};
use crate::memtable::{LookupResult, MemTable, WriteBatch};
use crate::sstable::{SsTableReader, SsTableWriter, SstGetOutcome};
use crate::wal::{SyncMode, Wal, WalOp};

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
        }
    }
}

struct DbState {
    memtable: MemTable,
    wal: Wal,
    manifest: ManifestState,
    readers: HashMap<u64, Arc<SsTableReader>>,
}

struct EngineInner {
    dir: PathBuf,
    options: EngineOptions,
    state: RwLock<DbState>,
    write_lock: Mutex<()>,
    active_snapshots: Mutex<Vec<u64>>,
    metrics: Metrics,
}

/// Pure-Rust LSM-Tree key-value storage engine.
#[derive(Clone)]
pub struct Engine {
    inner: Arc<EngineInner>,
}

/// Point-in-time consistent read view over the database.
pub struct Snapshot {
    seq: u64,
    inner: Arc<EngineInner>,
}

impl Drop for Snapshot {
    fn drop(&mut self) {
        if let Ok(mut snaps) = self.inner.active_snapshots.lock()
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
        self.inner.get_at(key, self.seq)
    }

    /// Scans all live key-value pairs in `[start, end)` as of this snapshot.
    pub fn scan(
        &self,
        start: Option<&[u8]>,
        end: Option<&[u8]>,
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        self.inner.scan_at(self.seq, start, end)
    }
}

impl Engine {
    /// Opens or creates an LSM-Tree database at `dir`.
    pub fn open(dir: impl AsRef<Path>, options: EngineOptions) -> Result<Self> {
        let dir = dir.as_ref().to_path_buf();
        std::fs::create_dir_all(&dir)?;

        let mut manifest = ManifestState::load_or_default(&dir)?;
        let _ = cleanup_orphaned_files(&dir, &manifest)?;

        let mut readers = HashMap::new();
        for level in &manifest.levels {
            for f in level {
                let path = dir.join(format!("{:06}.sst", f.id));
                readers.insert(f.id, Arc::new(SsTableReader::open(path, f.id)?));
            }
        }

        let wal_path = dir.join(format!("{:06}.wal", manifest.active_wal_id));
        let (wal_records, _) = Wal::recover(&wal_path)?;
        let mut memtable = MemTable::new();
        let mut max_recovered_seq = 0u64;
        for rec in wal_records {
            if !rec.ops.is_empty() {
                let end_seq = rec.base_seq + rec.ops.len() as u64 - 1;
                if end_seq > max_recovered_seq {
                    max_recovered_seq = end_seq;
                }
                memtable.apply_ops(rec.base_seq, &rec.ops);
            }
        }
        if max_recovered_seq >= manifest.next_seq {
            manifest.next_seq = max_recovered_seq + 1;
        }

        let wal = Wal::open(&wal_path, options.sync_mode)?;

        Ok(Self {
            inner: Arc::new(EngineInner {
                dir,
                options,
                state: RwLock::new(DbState {
                    memtable,
                    wal,
                    manifest,
                    readers,
                }),
                write_lock: Mutex::new(()),
                active_snapshots: Mutex::new(Vec::new()),
                metrics: Metrics::new(),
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
    pub fn write_batch_with_seq(&self, batch: WriteBatch) -> Result<u64> {
        if batch.is_empty() {
            return self.latest_seq();
        }

        let _guard = self
            .inner
            .write_lock
            .lock()
            .map_err(|_| crate::error::Error::Corruption("write mutex poisoned".into()))?;

        let user_bytes: u64 = batch
            .ops()
            .iter()
            .map(|op| match op {
                WalOp::Put { key, value } => (key.len() + value.len()) as u64,
                WalOp::Delete { key } => key.len() as u64,
            })
            .sum();

        let (commit_seq, should_flush) = {
            let mut st = self
                .inner
                .state
                .write()
                .map_err(|_| crate::error::Error::Corruption("state rwlock poisoned".into()))?;
            let base_seq = st.manifest.next_seq;
            let batch_len = batch.len() as u64;
            let wal_bytes = st.wal.append(base_seq, batch.ops())?;
            st.memtable.apply_ops(base_seq, batch.ops());
            st.manifest.next_seq += batch_len;

            self.inner
                .metrics
                .user_bytes_written
                .fetch_add(user_bytes, Ordering::Relaxed);
            self.inner
                .metrics
                .wal_bytes_written
                .fetch_add(wal_bytes, Ordering::Relaxed);

            (
                base_seq + batch_len - 1,
                st.memtable.approx_bytes() >= self.inner.options.memtable_size_bytes,
            )
        };

        if should_flush {
            self.inner.flush_and_maybe_compact(false)?;
        }

        Ok(commit_seq)
    }

    /// Returns the latest committed sequence number (0 if no writes have occurred).
    pub fn latest_seq(&self) -> Result<u64> {
        let st = self
            .inner
            .state
            .read()
            .map_err(|_| crate::error::Error::Corruption("state rwlock poisoned".into()))?;
        Ok(st.manifest.next_seq.saturating_sub(1))
    }

    /// Reads the latest value for `key`.
    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        let read_seq = {
            let st = self
                .inner
                .state
                .read()
                .map_err(|_| crate::error::Error::Corruption("state rwlock poisoned".into()))?;
            st.manifest.next_seq.saturating_sub(1)
        };
        self.inner.get_at(key, read_seq)
    }

    /// Scans all live key-value pairs in `[start, end)`.
    pub fn scan(
        &self,
        start: Option<&[u8]>,
        end: Option<&[u8]>,
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        let read_seq = {
            let st = self
                .inner
                .state
                .read()
                .map_err(|_| crate::error::Error::Corruption("state rwlock poisoned".into()))?;
            st.manifest.next_seq.saturating_sub(1)
        };
        self.inner.scan_at(read_seq, start, end)
    }

    /// Creates a consistent point-in-time [`Snapshot`].
    pub fn snapshot(&self) -> Snapshot {
        // Hold `state` read lock while registering into `active_snapshots` so
        // lock ordering (`state -> active_snapshots`) matches compaction and
        // prevents a concurrent flush/compact from dropping versions at `seq`.
        let seq = if let Ok(st) = self.inner.state.read() {
            let seq = st.manifest.next_seq.saturating_sub(1);
            if let Ok(mut snaps) = self.inner.active_snapshots.lock() {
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

    /// Flushes the active memtable to an L0 SSTable (if non-empty).
    pub fn flush(&self) -> Result<()> {
        let _guard = self
            .inner
            .write_lock
            .lock()
            .map_err(|_| crate::error::Error::Corruption("write mutex poisoned".into()))?;
        self.inner.flush_and_maybe_compact(false)
    }

    /// Flushes the active memtable and compacts all levels.
    pub fn compact_all(&self) -> Result<()> {
        let _guard = self
            .inner
            .write_lock
            .lock()
            .map_err(|_| crate::error::Error::Corruption("write mutex poisoned".into()))?;
        self.inner.flush_and_maybe_compact(true)
    }

    /// Returns a snapshot of live engine statistics.
    #[must_use]
    pub fn stats(&self) -> EngineStats {
        let user_bytes = self
            .inner
            .metrics
            .user_bytes_written
            .load(Ordering::Relaxed);
        let wal_bytes = self.inner.metrics.wal_bytes_written.load(Ordering::Relaxed);
        let sst_bytes = self.inner.metrics.sst_bytes_written.load(Ordering::Relaxed);
        let total_disk_written = wal_bytes + sst_bytes;
        let write_amplification = if user_bytes == 0 {
            0.0
        } else {
            total_disk_written as f64 / user_bytes as f64
        };

        let (level_files, level_bytes, memtable_bytes) = self
            .inner
            .state
            .read()
            .map(|st| {
                let lf: Vec<usize> = st.manifest.levels.iter().map(Vec::len).collect();
                let lb: Vec<u64> = st
                    .manifest
                    .levels
                    .iter()
                    .map(|lvl| lvl.iter().map(|f| f.size_bytes).sum())
                    .collect();
                (lf, lb, st.memtable.approx_bytes())
            })
            .unwrap_or_else(|_| (vec![0; NUM_LEVELS], vec![0; NUM_LEVELS], 0));

        EngineStats {
            write_amplification,
            user_bytes_written: user_bytes,
            wal_bytes_written: wal_bytes,
            sst_bytes_written: sst_bytes,
            bloom_skips: self.inner.metrics.bloom_skips.load(Ordering::Relaxed),
            bloom_false_positives: self
                .inner
                .metrics
                .bloom_false_positives
                .load(Ordering::Relaxed),
            compactions_total: self.inner.metrics.compactions_total.load(Ordering::Relaxed),
            level_files,
            level_bytes,
            memtable_bytes,
        }
    }
}

impl EngineInner {
    fn oldest_snapshot(&self) -> Option<u64> {
        self.active_snapshots
            .lock()
            .ok()
            .and_then(|snaps| snaps.iter().copied().min())
    }

    fn flush_and_maybe_compact(&self, force_all: bool) -> Result<()> {
        let mut st = self
            .state
            .write()
            .map_err(|_| crate::error::Error::Corruption("state rwlock poisoned".into()))?;

        if !st.memtable.is_empty() {
            let sst_id = st.manifest.next_file_id;
            st.manifest.next_file_id += 1;
            let new_wal_id = st.manifest.next_file_id;
            st.manifest.next_file_id += 1;

            let mut writer = SsTableWriter::create(&self.dir, sst_id)?;
            for (k, v) in st.memtable.iter_from(None) {
                writer.add(&k, v.as_deref())?;
            }
            let meta = writer.finish()?;
            self.metrics
                .sst_bytes_written
                .fetch_add(meta.size_bytes, Ordering::Relaxed);

            let sst_path = self.dir.join(format!("{sst_id:06}.sst"));
            let reader = Arc::new(SsTableReader::open(sst_path, sst_id)?);
            st.readers.insert(sst_id, reader);

            if let Some(l0) = st.manifest.levels.get_mut(0) {
                l0.push(FileMeta {
                    id: meta.id,
                    level: 0,
                    size_bytes: meta.size_bytes,
                    entry_count: meta.entry_count,
                    min_key: meta.min_key,
                    max_key: meta.max_key,
                    min_seq: meta.min_seq,
                    max_seq: meta.max_seq,
                });
            }

            let old_wal_path = st.wal.path().to_path_buf();
            let new_wal_path = self.dir.join(format!("{new_wal_id:06}.wal"));
            let new_wal = Wal::open(&new_wal_path, self.options.sync_mode)?;
            st.wal = new_wal;
            st.manifest.active_wal_id = new_wal_id;
            st.memtable = MemTable::new();

            st.manifest.save_atomic(&self.dir)?;
            let _ = std::fs::remove_file(old_wal_path);
        }

        let oldest_snap = self.oldest_snapshot();
        loop {
            let next_level = if force_all && !st.manifest.levels.first().is_none_or(Vec::is_empty) {
                Some(0)
            } else {
                pick_compaction_level(&st.manifest, self.options.compaction)
            };

            let Some(level) = next_level else {
                break;
            };

            let DbState {
                manifest, readers, ..
            } = &mut *st;
            let outcome = compact_level(
                &self.dir,
                manifest,
                readers,
                level,
                self.options.compaction.target_file_size,
                oldest_snap,
            )?;
            self.metrics
                .sst_bytes_written
                .fetch_add(outcome.bytes_written, Ordering::Relaxed);
            self.metrics
                .compactions_total
                .fetch_add(1, Ordering::Relaxed);
        }

        Ok(())
    }

    fn get_at(&self, key: &[u8], read_seq: u64) -> Result<Option<Vec<u8>>> {
        let st = self
            .state
            .read()
            .map_err(|_| crate::error::Error::Corruption("state rwlock poisoned".into()))?;

        match st.memtable.get(key, read_seq) {
            LookupResult::Value(v) => return Ok(Some(v)),
            LookupResult::Tombstone => return Ok(None),
            LookupResult::NotFound => {}
        }

        let use_bloom = self.options.bloom_enabled;

        // L0 files can overlap; search newest-to-oldest by max_seq.
        if let Some(l0) = st.manifest.levels.first() {
            let mut l0_sorted: Vec<&FileMeta> = l0
                .iter()
                .filter(|f| f.min_key.as_slice() <= key && key <= f.max_key.as_slice())
                .collect();
            l0_sorted.sort_by_key(|a| std::cmp::Reverse(a.max_seq));

            for f in l0_sorted {
                if let Some(reader) = st.readers.get(&f.id) {
                    match self.probe_sst(reader, key, read_seq, use_bloom)? {
                        LookupResult::Value(v) => return Ok(Some(v)),
                        LookupResult::Tombstone => return Ok(None),
                        LookupResult::NotFound => {}
                    }
                }
            }
        }

        // L1..L3 are non-overlapping and sorted by min_key/max_key.
        for level_files in st.manifest.levels.iter().skip(1) {
            let idx = level_files.partition_point(|f| f.max_key.as_slice() < key);
            if let Some(f) = level_files.get(idx)
                && f.min_key.as_slice() <= key
                && let Some(reader) = st.readers.get(&f.id)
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

    fn scan_at(
        &self,
        read_seq: u64,
        start: Option<&[u8]>,
        end: Option<&[u8]>,
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        let st = self
            .state
            .read()
            .map_err(|_| crate::error::Error::Corruption("state rwlock poisoned".into()))?;

        let mut sources = Vec::new();
        let mem_items: Vec<_> = st.memtable.iter_from(start).collect();
        if !mem_items.is_empty() {
            sources.push(MergeSource::from_vec(mem_items));
        }

        for level_files in &st.manifest.levels {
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
                if let Some(reader) = st.readers.get(&f.id) {
                    sources.push(MergeSource::Sst(reader.iter(start)?));
                }
            }
        }

        let merged = KWayMergeIter::new(sources)?;
        collect_visible_scan(merged, read_seq, start, end)
    }
}
