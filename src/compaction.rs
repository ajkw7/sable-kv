use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

use crate::error::Result;
use crate::iter::{KWayMergeIter, MergeSource};
use crate::manifest::{FileMeta, ManifestState, NUM_LEVELS};
use crate::sstable::{SsTableReader, SsTableWriter};

/// Configuration parameters controlling compaction triggers and file sizing.
#[derive(Debug, Clone, Copy)]
pub struct CompactionConfig {
    pub l0_compaction_trigger: usize,
    pub l1_max_bytes: u64,
    pub level_size_multiplier: u64,
    pub target_file_size: u64,
}

impl Default for CompactionConfig {
    fn default() -> Self {
        Self {
            l0_compaction_trigger: 4,
            l1_max_bytes: 2 * 1024 * 1024,
            level_size_multiplier: 10,
            target_file_size: 512 * 1024,
        }
    }
}

/// Result of a single compaction step.
#[derive(Debug, Clone, Default)]
pub struct CompactionOutcome {
    pub bytes_written: u64,
    pub files_removed: Vec<u64>,
    pub files_added: Vec<FileMeta>,
}

/// Picks the next level that exceeds its compaction budget, if any.
#[must_use]
pub fn pick_compaction_level(state: &ManifestState, cfg: CompactionConfig) -> Option<usize> {
    if state.levels.first().map_or(0, Vec::len) >= cfg.l0_compaction_trigger {
        return Some(0);
    }
    let mut max_bytes = cfg.l1_max_bytes;
    for level in 1..(NUM_LEVELS - 1) {
        let level_bytes: u64 = state
            .levels
            .get(level)
            .map_or(0, |files| files.iter().map(|f| f.size_bytes).sum());
        if level_bytes > max_bytes {
            return Some(level);
        }
        max_bytes = max_bytes.saturating_mul(cfg.level_size_multiplier);
    }
    None
}

/// Executes one compaction from `source_level` into `source_level + 1`.
///
/// Writes new SSTables, atomically commits the updated `MANIFEST`, and only then
/// deletes the superseded input SSTable files.
pub fn compact_level(
    dir: &Path,
    state: &mut ManifestState,
    readers: &mut std::collections::HashMap<u64, Arc<SsTableReader>>,
    source_level: usize,
    target_file_size: u64,
    oldest_snapshot: Option<u64>,
) -> Result<CompactionOutcome> {
    if source_level >= NUM_LEVELS - 1 {
        return Ok(CompactionOutcome::default());
    }
    let target_level = source_level + 1;

    let source_files: Vec<FileMeta> = if source_level == 0 {
        state.levels.first().cloned().unwrap_or_default()
    } else {
        // Pick the largest file in source_level for compaction.
        let picked = state
            .levels
            .get(source_level)
            .and_then(|files| files.iter().max_by_key(|f| f.size_bytes).cloned());
        match picked {
            Some(f) => vec![f],
            None => Vec::new(),
        }
    };

    if source_files.is_empty() {
        return Ok(CompactionOutcome::default());
    }

    let Some(min_k) = source_files.iter().map(|f| f.min_key.as_slice()).min() else {
        return Ok(CompactionOutcome::default());
    };
    let Some(max_k) = source_files.iter().map(|f| f.max_key.as_slice()).max() else {
        return Ok(CompactionOutcome::default());
    };

    let target_files: Vec<FileMeta> = state
        .levels
        .get(target_level)
        .map(|files| {
            files
                .iter()
                .filter(|f| f.overlaps(min_k, max_k))
                .cloned()
                .collect()
        })
        .unwrap_or_default();

    let mut sources = Vec::with_capacity(source_files.len() + target_files.len());
    for f in source_files.iter().chain(target_files.iter()) {
        let reader = get_or_open_reader(dir, readers, f.id)?;
        sources.push(MergeSource::Sst(reader.iter(None)?));
    }

    // Drop tombstones ONLY when compacting into the bottommost populated level.
    let deeper_levels_empty = state
        .levels
        .get((target_level + 1)..)
        .is_none_or(|deeper| deeper.iter().all(Vec::is_empty));
    let drop_tombstones = target_level == NUM_LEVELS - 1 || deeper_levels_empty;

    let mut merge_iter = KWayMergeIter::new(sources)?;
    let mut new_metas = Vec::new();
    let mut bytes_written = 0u64;
    let mut current_writer: Option<SsTableWriter> = None;

    let mut current_user_key: Option<Vec<u8>> = None;
    let mut emitted_at_or_below_snap = false;
    let mut kept_any_for_key = false;

    while let Some((ikey, val)) = merge_iter.next_raw()? {
        let is_new_key = current_user_key.as_deref() != Some(ikey.user_key.as_slice());
        if is_new_key {
            // Split SSTable only on user_key boundary to keep non-L0 ranges disjoint.
            if let Some(ref w) = current_writer
                && w.estimated_size() >= target_file_size
                && !w.is_empty()
            {
                let finished = current_writer.take();
                if let Some(writer) = finished {
                    let meta = writer.finish()?;
                    bytes_written += meta.size_bytes;
                    new_metas.push(FileMeta {
                        id: meta.id,
                        level: target_level,
                        size_bytes: meta.size_bytes,
                        entry_count: meta.entry_count,
                        min_key: meta.min_key,
                        max_key: meta.max_key,
                        min_seq: meta.min_seq,
                        max_seq: meta.max_seq,
                    });
                }
            }
            current_user_key = Some(ikey.user_key.clone());
            emitted_at_or_below_snap = false;
            kept_any_for_key = false;
        }

        let seq = ikey.seq_num();
        let should_keep = match oldest_snapshot {
            None => {
                if kept_any_for_key {
                    false
                } else {
                    kept_any_for_key = true;
                    !(val.is_none() && drop_tombstones)
                }
            }
            Some(snap_seq) => {
                if seq > snap_seq {
                    kept_any_for_key = true;
                    true
                } else if !emitted_at_or_below_snap {
                    emitted_at_or_below_snap = true;
                    // Drop tombstone only if it is the sole/newest entry for this key
                    // and we are at the bottommost level.
                    if val.is_none() && drop_tombstones && !kept_any_for_key {
                        false
                    } else {
                        kept_any_for_key = true;
                        true
                    }
                } else {
                    false
                }
            }
        };

        if !should_keep {
            continue;
        }

        if current_writer.is_none() {
            let file_id = state.next_file_id;
            state.next_file_id += 1;
            current_writer = Some(SsTableWriter::create(dir, file_id)?);
        }
        if let Some(ref mut w) = current_writer {
            w.add(&ikey, val.as_deref())?;
        }
    }

    if let Some(writer) = current_writer.take()
        && !writer.is_empty()
    {
        let meta = writer.finish()?;
        bytes_written += meta.size_bytes;
        new_metas.push(FileMeta {
            id: meta.id,
            level: target_level,
            size_bytes: meta.size_bytes,
            entry_count: meta.entry_count,
            min_key: meta.min_key,
            max_key: meta.max_key,
            min_seq: meta.min_seq,
            max_seq: meta.max_seq,
        });
    }

    let removed_ids: HashSet<u64> = source_files
        .iter()
        .chain(target_files.iter())
        .map(|f| f.id)
        .collect();

    if let Some(lvl) = state.levels.get_mut(source_level) {
        lvl.retain(|f| !removed_ids.contains(&f.id));
    }
    if let Some(lvl) = state.levels.get_mut(target_level) {
        lvl.retain(|f| !removed_ids.contains(&f.id));
        lvl.extend(new_metas.iter().cloned());
        lvl.sort_by(|a, b| a.min_key.cmp(&b.min_key));
    }

    // Open readers for newly created SSTables before committing MANIFEST.
    for f in &new_metas {
        let path = dir.join(format!("{:06}.sst", f.id));
        readers.insert(f.id, Arc::new(SsTableReader::open(path, f.id)?));
    }

    // Atomic MANIFEST swap.
    state.save_atomic(dir)?;

    // Safe to remove old SSTables after MANIFEST is committed.
    for id in &removed_ids {
        readers.remove(id);
        let path = dir.join(format!("{id:06}.sst"));
        let _ = std::fs::remove_file(path);
    }

    Ok(CompactionOutcome {
        bytes_written,
        files_removed: removed_ids.into_iter().collect(),
        files_added: new_metas,
    })
}

fn get_or_open_reader(
    dir: &Path,
    readers: &mut std::collections::HashMap<u64, Arc<SsTableReader>>,
    id: u64,
) -> Result<Arc<SsTableReader>> {
    if let Some(r) = readers.get(&id) {
        return Ok(Arc::clone(r));
    }
    let path = dir.join(format!("{id:06}.sst"));
    let reader = Arc::new(SsTableReader::open(path, id)?);
    readers.insert(id, Arc::clone(&reader));
    Ok(reader)
}
