use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::Path;

use crate::codec::{Decoder, encode_bytes};
use crate::crc32::crc32;
use crate::error::{Error, Result};
use crate::sstable::SsTableMeta;

/// Number of LSM levels (L0 overlapping + L1..L3 non-overlapping sorted runs).
pub const NUM_LEVELS: usize = 4;

const MANIFEST_MAGIC: u32 = 0x4D4E_4654; // "MNFT"
const MANIFEST_FILE: &str = "MANIFEST";
const MANIFEST_TMP_FILE: &str = "MANIFEST.tmp";

/// Metadata for a live SSTable tracked in the MANIFEST.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileMeta {
    pub id: u64,
    pub level: usize,
    pub size_bytes: u64,
    pub entry_count: u64,
    pub min_key: Vec<u8>,
    pub max_key: Vec<u8>,
    pub min_seq: u64,
    pub max_seq: u64,
}

impl FileMeta {
    pub(crate) fn from_sst(meta: SsTableMeta, level: usize) -> Self {
        Self {
            id: meta.id,
            level,
            size_bytes: meta.size_bytes,
            entry_count: meta.entry_count,
            min_key: meta.min_key,
            max_key: meta.max_key,
            min_seq: meta.min_seq,
            max_seq: meta.max_seq,
        }
    }

    /// Returns `true` if this file's key range overlaps `[min_k, max_k]`.
    #[must_use]
    pub fn overlaps(&self, min_k: &[u8], max_k: &[u8]) -> bool {
        self.max_key.as_slice() >= min_k && self.min_key.as_slice() <= max_k
    }
}

/// Persistent engine state stored atomically in `MANIFEST`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestState {
    pub next_file_id: u64,
    pub next_seq: u64,
    pub active_wal_id: u64,
    pub levels: Vec<Vec<FileMeta>>,
}

impl Default for ManifestState {
    fn default() -> Self {
        Self {
            next_file_id: 2,
            next_seq: 1,
            active_wal_id: 1,
            levels: vec![Vec::new(); NUM_LEVELS],
        }
    }
}

impl ManifestState {
    /// Loads `MANIFEST` from `dir`, or returns `ManifestState::default()` if none exists.
    pub fn load_or_default(dir: &Path) -> Result<Self> {
        let path = dir.join(MANIFEST_FILE);
        if !path.exists() {
            return Ok(Self::default());
        }
        let mut file = File::open(&path)?;
        let mut buf = Vec::new();
        file.read_to_end(&mut buf)?;
        Self::decode(&buf)
    }

    /// Atomically persists `self` to `MANIFEST` via `MANIFEST.tmp` + `sync_data` + `rename`
    /// + directory sync.
    pub fn save_atomic(&self, dir: &Path) -> Result<()> {
        self.replace_file(dir)?;
        sync_dir(dir)
    }

    /// Swaps in the new `MANIFEST` without making the rename itself durable.
    pub(crate) fn replace_file(&self, dir: &Path) -> Result<()> {
        let tmp_path = dir.join(MANIFEST_TMP_FILE);
        let final_path = dir.join(MANIFEST_FILE);
        let encoded = self.encode()?;
        {
            let mut file = OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&tmp_path)?;
            file.write_all(&encoded)?;
            file.sync_data()?;
        }
        std::fs::rename(&tmp_path, &final_path)?;
        Ok(())
    }

    /// Returns the set of all live SSTable IDs across all levels.
    #[must_use]
    pub fn live_sst_ids(&self) -> HashSet<u64> {
        let mut ids = HashSet::new();
        for level in &self.levels {
            for f in level {
                ids.insert(f.id);
            }
        }
        ids
    }

    fn encode(&self) -> Result<Vec<u8>> {
        let mut payload = Vec::with_capacity(256);
        payload.extend_from_slice(&self.next_file_id.to_le_bytes());
        payload.extend_from_slice(&self.next_seq.to_le_bytes());
        payload.extend_from_slice(&self.active_wal_id.to_le_bytes());
        let num_levels = u32::try_from(self.levels.len())
            .map_err(|_| Error::InvalidArgument("too many levels".into()))?;
        payload.extend_from_slice(&num_levels.to_le_bytes());

        for level_files in &self.levels {
            let count = u32::try_from(level_files.len())
                .map_err(|_| Error::InvalidArgument("too many files in level".into()))?;
            payload.extend_from_slice(&count.to_le_bytes());
            for f in level_files {
                payload.extend_from_slice(&f.id.to_le_bytes());
                payload.extend_from_slice(&(f.level as u32).to_le_bytes());
                payload.extend_from_slice(&f.size_bytes.to_le_bytes());
                payload.extend_from_slice(&f.entry_count.to_le_bytes());
                encode_bytes(&mut payload, &f.min_key)?;
                encode_bytes(&mut payload, &f.max_key)?;
                payload.extend_from_slice(&f.min_seq.to_le_bytes());
                payload.extend_from_slice(&f.max_seq.to_le_bytes());
            }
        }

        let checksum = crc32(&payload);
        let mut out = Vec::with_capacity(8 + payload.len());
        out.extend_from_slice(&MANIFEST_MAGIC.to_le_bytes());
        out.extend_from_slice(&checksum.to_le_bytes());
        out.extend_from_slice(&payload);
        Ok(out)
    }

    fn decode(buf: &[u8]) -> Result<Self> {
        let mut dec = Decoder::new(buf);
        let magic = dec.read_u32()?;
        if magic != MANIFEST_MAGIC {
            return Err(Error::Corruption(format!(
                "bad MANIFEST magic: {magic:#010x}"
            )));
        }
        let expected_crc = dec.read_u32()?;
        let payload = dec.read_fixed(dec.remaining())?;
        let actual_crc = crc32(payload);
        if actual_crc != expected_crc {
            return Err(Error::Corruption("MANIFEST CRC mismatch".into()));
        }

        let mut pdec = Decoder::new(payload);
        let next_file_id = pdec.read_u64()?;
        let next_seq = pdec.read_u64()?;
        let active_wal_id = pdec.read_u64()?;
        let num_levels = pdec.read_u32()? as usize;
        if num_levels != NUM_LEVELS {
            return Err(Error::Corruption(format!(
                "unexpected MANIFEST level count: {num_levels}"
            )));
        }

        let mut levels = Vec::with_capacity(num_levels);
        for _ in 0..num_levels {
            let count = pdec.read_u32()? as usize;
            let mut files = Vec::with_capacity(count.min(4096));
            for _ in 0..count {
                let id = pdec.read_u64()?;
                let level = pdec.read_u32()? as usize;
                let size_bytes = pdec.read_u64()?;
                let entry_count = pdec.read_u64()?;
                let min_key = pdec.read_bytes()?.to_vec();
                let max_key = pdec.read_bytes()?.to_vec();
                let min_seq = pdec.read_u64()?;
                let max_seq = pdec.read_u64()?;
                files.push(FileMeta {
                    id,
                    level,
                    size_bytes,
                    entry_count,
                    min_key,
                    max_key,
                    min_seq,
                    max_seq,
                });
            }
            levels.push(files);
        }

        if pdec.remaining() != 0 {
            return Err(Error::Corruption("trailing bytes in MANIFEST".into()));
        }

        Ok(Self {
            next_file_id,
            next_seq,
            active_wal_id,
            levels,
        })
    }
}

/// Makes renames, creations and removals inside `dir` durable.
///
/// A no-op on Windows, where directories cannot be synced through `std`.
pub(crate) fn sync_dir(dir: &Path) -> Result<()> {
    if cfg!(not(windows)) {
        File::open(dir)?.sync_all()?;
    }
    Ok(())
}

/// Removes orphaned `.sst.tmp` files, `MANIFEST.tmp`, and any `.sst` files
/// not referenced by the committed `ManifestState`.
pub fn cleanup_orphaned_files(dir: &Path, state: &ManifestState) -> Result<usize> {
    let live_ids = state.live_sst_ids();
    let mut removed = 0usize;

    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };

        if name.ends_with(".sst.tmp") || name == MANIFEST_TMP_FILE {
            let _ = std::fs::remove_file(&path);
            removed += 1;
        } else if let Some(stem) = name.strip_suffix(".sst")
            && let Ok(id) = stem.parse::<u64>()
            && !live_ids.contains(&id)
        {
            let _ = std::fs::remove_file(&path);
            removed += 1;
        }
    }

    Ok(removed)
}
