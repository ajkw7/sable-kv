use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

use crate::bloom::{BloomFilter, DEFAULT_BITS_PER_KEY};
use crate::codec::{
    Decoder, InternalKey, decode_internal_entry, encode_bytes, encode_internal_entry,
};
use crate::crc32::crc32;
use crate::error::{Error, Result};
use crate::manifest::sync_dir;
use crate::memtable::LookupResult;

/// Target size for uncompressed SSTable data blocks (4 KiB).
pub const DATA_BLOCK_TARGET_SIZE: usize = 4096;

/// Fixed footer size in bytes.
pub const FOOTER_SIZE: usize = 64;

const SST_MAGIC: u32 = 0x5354_524D; // "STRM"

/// Metadata for a single data block in the sparse index.
#[derive(Debug, Clone)]
pub struct IndexEntry {
    pub max_key: InternalKey,
    pub offset: u64,
    pub size: u64,
}

/// Summary metadata produced when finishing an SSTable.
#[derive(Debug, Clone)]
pub struct SsTableMeta {
    pub id: u64,
    pub size_bytes: u64,
    pub entry_count: u64,
    pub min_key: Vec<u8>,
    pub max_key: Vec<u8>,
    pub min_seq: u64,
    pub max_seq: u64,
}

/// Outcome of a point lookup in an SSTable, including Bloom filter telemetry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SstGetOutcome {
    Value(Vec<u8>),
    Tombstone,
    BloomSkipped,
    BloomFalsePositive,
    NotFound,
}

/// Streaming SSTable writer that writes to a `.sst.tmp` file and atomically
/// renames it to `.sst` on `finish`.
pub struct SsTableWriter {
    id: u64,
    tmp_path: PathBuf,
    final_path: PathBuf,
    writer: BufWriter<File>,
    offset: u64,
    block_buf: Vec<u8>,
    last_key: Option<InternalKey>,
    first_user_key: Option<Vec<u8>>,
    last_user_key: Option<Vec<u8>>,
    index: Vec<IndexEntry>,
    bloom_keys: Vec<Vec<u8>>,
    entry_count: u64,
    min_seq: u64,
    max_seq: u64,
}

impl SsTableWriter {
    /// Creates a new SSTable writer writing to `<dir>/<id:06>.sst.tmp`.
    pub fn create(dir: &Path, id: u64) -> Result<Self> {
        let tmp_path = dir.join(format!("{id:06}.sst.tmp"));
        let final_path = dir.join(format!("{id:06}.sst"));
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&tmp_path)?;
        Ok(Self {
            id,
            tmp_path,
            final_path,
            writer: BufWriter::new(file),
            offset: 0,
            block_buf: Vec::with_capacity(DATA_BLOCK_TARGET_SIZE + 256),
            last_key: None,
            first_user_key: None,
            last_user_key: None,
            index: Vec::new(),
            bloom_keys: Vec::new(),
            entry_count: 0,
            min_seq: u64::MAX,
            max_seq: 0,
        })
    }

    /// Appends an entry in strictly non-decreasing `InternalKey` order.
    pub fn add(&mut self, key: &InternalKey, value: Option<&[u8]>) -> Result<()> {
        let mut entry_buf = Vec::with_capacity(64);
        encode_internal_entry(&mut entry_buf, key, value)?;

        if !self.block_buf.is_empty()
            && self.block_buf.len() + entry_buf.len() > DATA_BLOCK_TARGET_SIZE
        {
            self.flush_data_block()?;
        }

        self.block_buf.extend_from_slice(&entry_buf);
        if self.first_user_key.is_none() {
            self.first_user_key = Some(key.user_key.clone());
        }
        if self.last_user_key.as_deref() != Some(key.user_key.as_slice()) {
            self.bloom_keys.push(key.user_key.clone());
            self.last_user_key = Some(key.user_key.clone());
        }
        self.last_key = Some(key.clone());

        let seq = key.seq_num();
        if seq < self.min_seq {
            self.min_seq = seq;
        }
        if seq > self.max_seq {
            self.max_seq = seq;
        }
        self.entry_count += 1;
        Ok(())
    }

    /// Returns the approximate current file size in bytes.
    #[must_use]
    pub fn estimated_size(&self) -> u64 {
        self.offset + self.block_buf.len() as u64
    }

    /// Returns `true` if no entries have been added.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.entry_count == 0
    }

    /// Flushes remaining blocks, writes Bloom filter, sparse index, and footer,
    /// syncs to disk, and atomically renames `.sst.tmp` to `.sst`.
    pub fn finish(mut self) -> Result<SsTableMeta> {
        if self.entry_count == 0 {
            return Err(Error::InvalidArgument("cannot write empty SSTable".into()));
        }
        if !self.block_buf.is_empty() {
            self.flush_data_block()?;
        }

        // Write Bloom filter block + CRC32.
        let bloom = BloomFilter::from_keys(
            self.bloom_keys.iter().map(Vec::as_slice),
            self.bloom_keys.len(),
            DEFAULT_BITS_PER_KEY,
        );
        let bloom_payload = bloom.encode();
        let bloom_offset = self.offset;
        let bloom_size = self.write_checksummed_block(&bloom_payload)?;

        // Write sparse index block + CRC32.
        let index_payload = encode_index(&self.index)?;
        let index_offset = self.offset;
        let index_size = self.write_checksummed_block(&index_payload)?;

        // Write 64-byte verified footer.
        let mut footer = Vec::with_capacity(FOOTER_SIZE);
        footer.extend_from_slice(&index_offset.to_le_bytes());
        footer.extend_from_slice(&index_size.to_le_bytes());
        footer.extend_from_slice(&bloom_offset.to_le_bytes());
        footer.extend_from_slice(&bloom_size.to_le_bytes());
        footer.extend_from_slice(&self.entry_count.to_le_bytes());
        footer.extend_from_slice(&self.min_seq.to_le_bytes());
        footer.extend_from_slice(&self.max_seq.to_le_bytes());
        let footer_crc = crc32(&footer);
        footer.extend_from_slice(&footer_crc.to_le_bytes());
        footer.extend_from_slice(&SST_MAGIC.to_le_bytes());

        self.writer.write_all(&footer)?;
        self.offset += footer.len() as u64;
        self.writer.flush()?;
        self.writer.get_ref().sync_data()?;
        drop(self.writer);

        std::fs::rename(&self.tmp_path, &self.final_path)?;
        if let Some(dir) = self.final_path.parent() {
            sync_dir(dir)?;
        }

        let min_key = self.first_user_key.unwrap_or_default();
        let max_key = self.last_user_key.unwrap_or_default();
        Ok(SsTableMeta {
            id: self.id,
            size_bytes: self.offset,
            entry_count: self.entry_count,
            min_key,
            max_key,
            min_seq: self.min_seq,
            max_seq: self.max_seq,
        })
    }

    fn flush_data_block(&mut self) -> Result<()> {
        let block_offset = self.offset;
        let payload = std::mem::take(&mut self.block_buf);
        let block_size = self.write_checksummed_block(&payload)?;
        if let Some(max_key) = self.last_key.clone() {
            self.index.push(IndexEntry {
                max_key,
                offset: block_offset,
                size: block_size,
            });
        }
        Ok(())
    }

    fn write_checksummed_block(&mut self, payload: &[u8]) -> Result<u64> {
        let checksum = crc32(payload);
        self.writer.write_all(payload)?;
        self.writer.write_all(&checksum.to_le_bytes())?;
        let total = (payload.len() + 4) as u64;
        self.offset += total;
        Ok(total)
    }
}

fn encode_index(index: &[IndexEntry]) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(index.len() * 32 + 4);
    let count = u32::try_from(index.len())
        .map_err(|_| Error::InvalidArgument("SSTable index exceeds u32::MAX".into()))?;
    out.extend_from_slice(&count.to_le_bytes());
    for entry in index {
        encode_bytes(&mut out, &entry.max_key.user_key)?;
        out.extend_from_slice(&entry.max_key.seq_num().to_le_bytes());
        out.extend_from_slice(&entry.offset.to_le_bytes());
        out.extend_from_slice(&entry.size.to_le_bytes());
    }
    Ok(out)
}

fn decode_index(payload: &[u8]) -> Result<Vec<IndexEntry>> {
    let mut dec = Decoder::new(payload);
    let count = dec.read_u32()? as usize;
    let mut entries = Vec::with_capacity(count.min(16384));
    for _ in 0..count {
        let user_key = dec.read_bytes()?.to_vec();
        let seq = dec.read_u64()?;
        let offset = dec.read_u64()?;
        let size = dec.read_u64()?;
        entries.push(IndexEntry {
            max_key: InternalKey::new(user_key, seq),
            offset,
            size,
        });
    }
    if dec.remaining() != 0 {
        return Err(Error::Corruption("trailing bytes in SSTable index".into()));
    }
    Ok(entries)
}

/// How many SSTable files the process keeps open between reads.
///
/// Leaves room below the usual limits on open files (256 on macOS, 1024 on Linux) for
/// sockets and other files. Tables beyond it are opened for each read instead.
const MAX_KEPT_FILES: usize = if cfg!(windows) {
    8192
} else if cfg!(target_os = "linux") {
    512
} else if cfg!(unix) {
    128
} else {
    // `read_exact_at` moves the cursor there, so files must not be shared.
    0
};

static KEPT_FILES: FileBudget = FileBudget::new(MAX_KEPT_FILES);

/// Counts the files kept open, up to `max`.
struct FileBudget {
    used: AtomicUsize,
    max: usize,
}

impl FileBudget {
    const fn new(max: usize) -> Self {
        Self {
            used: AtomicUsize::new(0),
            max,
        }
    }

    /// Wraps `file` to be kept open, or gives it back if the budget is used up.
    fn keep(&'static self, file: File) -> std::result::Result<KeptFile, File> {
        let mut used = self.used.load(Ordering::Relaxed);
        while used < self.max {
            match self.used.compare_exchange_weak(
                used,
                used + 1,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Ok(KeptFile { file, budget: self }),
                Err(now) => used = now,
            }
        }
        Err(file)
    }
}

/// An open file that counts towards a [`FileBudget`] until it is dropped.
struct KeptFile {
    file: File,
    budget: &'static FileBudget,
}

impl Drop for KeptFile {
    fn drop(&mut self) {
        self.budget.used.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Immutable SSTable reader with verified footer, sparse index, and Bloom filter.
pub struct SsTableReader {
    id: u64,
    path: PathBuf,
    size_bytes: u64,
    entry_count: u64,
    min_seq: u64,
    max_seq: u64,
    index: Vec<IndexEntry>,
    bloom: BloomFilter,
    /// Opened by the first block read and kept, if `budget` allows it.
    file: OnceLock<KeptFile>,
    budget: &'static FileBudget,
    /// Set once no MANIFEST refers to the file: the last user deletes it.
    obsolete: AtomicBool,
}

impl Drop for SsTableReader {
    fn drop(&mut self) {
        if self.obsolete.load(Ordering::Acquire) {
            // Close it first: not every Windows file system can delete open files.
            drop(self.file.take());
            // Best effort: the next open removes files that MANIFEST does not name.
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

impl SsTableReader {
    /// Deletes the file when the last reference to this reader is dropped, so reads and
    /// iterators that already hold it can finish.
    pub(crate) fn mark_obsolete(&self) {
        self.obsolete.store(true, Ordering::Release);
    }

    /// Opens and verifies an SSTable at `path`.
    pub fn open(path: impl AsRef<Path>, id: u64) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let mut file = File::open(&path)?;
        let size_bytes = file.metadata()?.len();
        if size_bytes < FOOTER_SIZE as u64 {
            return Err(Error::Corruption(format!(
                "SSTable {id} too small ({size_bytes} bytes)"
            )));
        }

        file.seek(SeekFrom::Start(size_bytes - FOOTER_SIZE as u64))?;
        let mut footer_buf = [0u8; FOOTER_SIZE];
        file.read_exact(&mut footer_buf)?;

        let mut dec = Decoder::new(&footer_buf);
        let index_offset = dec.read_u64()?;
        let index_size = dec.read_u64()?;
        let bloom_offset = dec.read_u64()?;
        let bloom_size = dec.read_u64()?;
        let entry_count = dec.read_u64()?;
        let min_seq = dec.read_u64()?;
        let max_seq = dec.read_u64()?;
        let expected_crc = dec.read_u32()?;
        let magic = dec.read_u32()?;

        if magic != SST_MAGIC {
            return Err(Error::Corruption(format!(
                "SSTable {id} bad magic: {magic:#010x}"
            )));
        }
        let body = footer_buf
            .get(..56)
            .ok_or_else(|| Error::Corruption("footer slice error".into()))?;
        let actual_crc = crc32(body);
        if actual_crc != expected_crc {
            return Err(Error::Corruption(format!(
                "SSTable {id} footer CRC mismatch"
            )));
        }

        let bloom_payload = read_checksummed_block(&file, bloom_offset, bloom_size)?;
        let bloom = BloomFilter::decode(&bloom_payload)?;

        let index_payload = read_checksummed_block(&file, index_offset, index_size)?;
        let index = decode_index(&index_payload)?;

        Ok(Self {
            id,
            path,
            size_bytes,
            entry_count,
            min_seq,
            max_seq,
            index,
            bloom,
            file: OnceLock::new(),
            budget: &KEPT_FILES,
            obsolete: AtomicBool::new(false),
        })
    }

    #[must_use]
    pub const fn id(&self) -> u64 {
        self.id
    }

    #[must_use]
    pub const fn size_bytes(&self) -> u64 {
        self.size_bytes
    }

    #[must_use]
    pub const fn entry_count(&self) -> u64 {
        self.entry_count
    }

    #[must_use]
    pub const fn min_seq(&self) -> u64 {
        self.min_seq
    }

    #[must_use]
    pub const fn max_seq(&self) -> u64 {
        self.max_seq
    }

    fn read_block(&self, offset: u64, size: u64) -> Result<Vec<u8>> {
        if let Some(kept) = self.file.get() {
            return read_checksummed_block(&kept.file, offset, size);
        }
        match self.budget.keep(File::open(&self.path)?) {
            // If another thread was faster, its file is used and this one closed.
            Ok(kept) => {
                let kept = self.file.get_or_init(|| kept);
                read_checksummed_block(&kept.file, offset, size)
            }
            Err(file) => read_checksummed_block(&file, offset, size),
        }
    }

    /// Performs a point lookup for `user_key` at `read_seq`.
    pub fn get(&self, user_key: &[u8], read_seq: u64, use_bloom: bool) -> Result<SstGetOutcome> {
        if use_bloom && !self.bloom.may_contain(user_key) {
            return Ok(SstGetOutcome::BloomSkipped);
        }

        let target = InternalKey::new(user_key.to_vec(), read_seq);
        let block_idx = self.index.partition_point(|entry| entry.max_key < target);
        let Some(idx_entry) = self.index.get(block_idx) else {
            return Ok(if use_bloom {
                SstGetOutcome::BloomFalsePositive
            } else {
                SstGetOutcome::NotFound
            });
        };

        let block_payload = self.read_block(idx_entry.offset, idx_entry.size)?;
        let entries = decode_data_block(&block_payload)?;

        let mut saw_user_key = false;
        for (k, v) in entries {
            match k.user_key.as_slice().cmp(user_key) {
                std::cmp::Ordering::Less => {}
                std::cmp::Ordering::Equal => {
                    saw_user_key = true;
                    if k.seq_num() <= read_seq {
                        return Ok(match v {
                            Some(val) => SstGetOutcome::Value(val),
                            None => SstGetOutcome::Tombstone,
                        });
                    }
                }
                std::cmp::Ordering::Greater => break,
            }
        }

        if use_bloom && !saw_user_key {
            Ok(SstGetOutcome::BloomFalsePositive)
        } else {
            Ok(SstGetOutcome::NotFound)
        }
    }

    /// Returns a sequential iterator over this SSTable starting at `start_user_key`.
    pub fn iter(self: &Arc<Self>, start_user_key: Option<&[u8]>) -> Result<SsTableIter> {
        let start_block = match start_user_key {
            Some(k) => {
                let target = InternalKey::new(k.to_vec(), u64::MAX);
                self.index.partition_point(|entry| entry.max_key < target)
            }
            None => 0,
        };
        Ok(SsTableIter {
            reader: Arc::clone(self),
            next_block: start_block,
            current_entries: Vec::new(),
            entry_pos: 0,
            start_key: start_user_key.map(<[u8]>::to_vec),
        })
    }
}

/// Sequential block-by-block iterator over an `SsTableReader`.
pub struct SsTableIter {
    reader: Arc<SsTableReader>,
    next_block: usize,
    current_entries: Vec<(InternalKey, Option<Vec<u8>>)>,
    entry_pos: usize,
    start_key: Option<Vec<u8>>,
}

impl SsTableIter {
    /// Advances and returns the next `(InternalKey, Option<Vec<u8>>)` entry.
    pub fn next_entry(&mut self) -> Result<Option<(InternalKey, Option<Vec<u8>>)>> {
        loop {
            if let Some(entry) = self.current_entries.get(self.entry_pos) {
                self.entry_pos += 1;
                if let Some(ref start) = self.start_key {
                    if entry.0.user_key.as_slice() < start.as_slice() {
                        continue;
                    }
                    self.start_key = None;
                }
                return Ok(Some(entry.clone()));
            }
            let Some(idx_entry) = self.reader.index.get(self.next_block) else {
                return Ok(None);
            };
            self.next_block += 1;
            let payload = self.reader.read_block(idx_entry.offset, idx_entry.size)?;
            self.current_entries = decode_data_block(&payload)?;
            self.entry_pos = 0;
        }
    }
}

/// Helper to convert `SstGetOutcome` to `LookupResult` when caller doesn't need Bloom detail.
impl From<SstGetOutcome> for LookupResult {
    fn from(outcome: SstGetOutcome) -> Self {
        match outcome {
            SstGetOutcome::Value(v) => Self::Value(v),
            SstGetOutcome::Tombstone => Self::Tombstone,
            SstGetOutcome::BloomSkipped
            | SstGetOutcome::BloomFalsePositive
            | SstGetOutcome::NotFound => Self::NotFound,
        }
    }
}

/// Fills `buf` from `offset`. Safe to call on one file from several threads.
#[cfg(unix)]
fn read_exact_at(file: &File, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
    std::os::unix::fs::FileExt::read_exact_at(file, buf, offset)
}

/// Fills `buf` from `offset`. Safe to call on one file from several threads.
#[cfg(windows)]
fn read_exact_at(file: &File, mut buf: &mut [u8], mut offset: u64) -> std::io::Result<()> {
    use std::io::ErrorKind;
    use std::os::windows::fs::FileExt;

    while !buf.is_empty() {
        match file.seek_read(buf, offset) {
            Ok(0) => return Err(ErrorKind::UnexpectedEof.into()),
            Ok(n) => {
                buf = buf.get_mut(n..).unwrap_or_default();
                offset += n as u64;
            }
            Err(err) if err.kind() == ErrorKind::Interrupted => {}
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

/// Fills `buf` from `offset`. Moves the cursor, so `file` must not be shared.
#[cfg(not(any(unix, windows)))]
fn read_exact_at(mut file: &File, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
    file.seek(SeekFrom::Start(offset))?;
    file.read_exact(buf)
}

fn read_checksummed_block(file: &File, offset: u64, size: u64) -> Result<Vec<u8>> {
    if size < 4 {
        return Err(Error::Corruption("block size < 4 bytes".into()));
    }
    let size_usize =
        usize::try_from(size).map_err(|_| Error::Corruption("block size exceeds usize".into()))?;
    let mut buf = vec![0u8; size_usize];
    read_exact_at(file, &mut buf, offset)?;

    let split = size_usize - 4;
    let payload = buf
        .get(..split)
        .ok_or_else(|| Error::Corruption("block payload slice error".into()))?;
    let crc_bytes: [u8; 4] = buf
        .get(split..)
        .and_then(|s| s.try_into().ok())
        .ok_or_else(|| Error::Corruption("block crc slice error".into()))?;
    let expected_crc = u32::from_le_bytes(crc_bytes);
    let actual_crc = crc32(payload);
    if actual_crc != expected_crc {
        return Err(Error::Corruption(format!(
            "SSTable block CRC mismatch at offset {offset}: expected {expected_crc:#010x}, got {actual_crc:#010x}"
        )));
    }
    Ok(payload.to_vec())
}

fn decode_data_block(payload: &[u8]) -> Result<Vec<(InternalKey, Option<Vec<u8>>)>> {
    let mut dec = Decoder::new(payload);
    let mut out = Vec::new();
    while dec.remaining() > 0 {
        out.push(decode_internal_entry(&mut dec)?);
    }
    Ok(out)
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
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("sable_sst_{name}_{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn write_read_and_scan() {
        let dir = temp_dir("rw");
        let mut writer = SsTableWriter::create(&dir, 1).unwrap();
        for i in 0..300u32 {
            let k = InternalKey::new(format!("k-{i:04}").into_bytes(), u64::from(i + 1));
            let v = format!("val-{i:04}-payload-padding-to-trigger-multiple-blocks").into_bytes();
            writer.add(&k, Some(&v)).unwrap();
        }
        let meta = writer.finish().unwrap();
        assert_eq!(meta.entry_count, 300);

        let reader = Arc::new(SsTableReader::open(dir.join("000001.sst"), 1).unwrap());
        assert_eq!(
            reader.get(b"k-0150", 500, true).unwrap(),
            SstGetOutcome::Value(b"val-0150-payload-padding-to-trigger-multiple-blocks".to_vec())
        );
        assert_eq!(
            reader.get(b"missing-key", 500, true).unwrap(),
            SstGetOutcome::BloomSkipped
        );

        let mut iter = reader.iter(Some(b"k-0295")).unwrap();
        let mut count = 0;
        while iter.next_entry().unwrap().is_some() {
            count += 1;
        }
        assert_eq!(count, 5);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn write_table(dir: &Path) -> SsTableReader {
        let mut writer = SsTableWriter::create(dir, 1).unwrap();
        for i in 0..2000u32 {
            let k = InternalKey::new(format!("k-{i:04}").into_bytes(), u64::from(i + 1));
            writer.add(&k, Some(format!("v-{i}").as_bytes())).unwrap();
        }
        writer.finish().unwrap();
        SsTableReader::open(dir.join("000001.sst"), 1).unwrap()
    }

    fn assert_value(reader: &SsTableReader, i: u32) {
        assert_eq!(
            reader
                .get(format!("k-{i:04}").as_bytes(), 5000, true)
                .unwrap(),
            SstGetOutcome::Value(format!("v-{i}").into_bytes())
        );
    }

    #[test]
    fn threads_share_one_kept_file() {
        static BUDGET: FileBudget = FileBudget::new(1);
        let dir = temp_dir("shared");
        let mut reader = write_table(&dir);
        reader.budget = &BUDGET;
        std::thread::scope(|s| {
            for t in 0..8u32 {
                let reader = &reader;
                s.spawn(move || {
                    for i in 0..2000 {
                        assert_value(reader, (i * 7 + t * 251) % 2000);
                    }
                });
            }
        });
        assert_eq!(BUDGET.used.load(Ordering::Relaxed), 1);
        assert!(reader.file.get().is_some());

        reader.mark_obsolete();
        drop(reader);
        assert_eq!(BUDGET.used.load(Ordering::Relaxed), 0);
        assert!(!dir.join("000001.sst").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reads_work_with_the_file_budget_used_up() {
        static BUDGET: FileBudget = FileBudget::new(0);
        let dir = temp_dir("budget");
        let mut reader = write_table(&dir);
        reader.budget = &BUDGET;
        for i in (0..2000).step_by(97) {
            assert_value(&reader, i);
        }
        assert!(reader.file.get().is_none());
        drop(reader);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
