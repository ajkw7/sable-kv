use std::collections::{HashMap, HashSet};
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

/// Input files of one compaction from `source_level` into `source_level + 1`.
pub(crate) struct CompactionPlan {
    source_level: usize,
    inputs: Vec<FileMeta>,
    drop_tombstones: bool,
}

impl CompactionPlan {
    /// Chooses the inputs for compacting `source_level`, or `None` if there are none.
    pub(crate) fn new(state: &ManifestState, source_level: usize) -> Option<Self> {
        if source_level >= NUM_LEVELS - 1 {
            return None;
        }
        let target_level = source_level + 1;

        let mut inputs: Vec<FileMeta> = if source_level == 0 {
            state.levels.first().cloned().unwrap_or_default()
        } else {
            // Pick the largest file in source_level for compaction.
            state
                .levels
                .get(source_level)
                .and_then(|files| files.iter().max_by_key(|f| f.size_bytes).cloned())
                .into_iter()
                .collect()
        };

        let min_k = inputs.iter().map(|f| f.min_key.clone()).min()?;
        let max_k = inputs.iter().map(|f| f.max_key.clone()).max()?;
        if let Some(files) = state.levels.get(target_level) {
            inputs.extend(files.iter().filter(|f| f.overlaps(&min_k, &max_k)).cloned());
        }

        // Drop tombstones ONLY when compacting into the bottommost populated level.
        let drop_tombstones = state
            .levels
            .get((target_level + 1)..)
            .is_none_or(|deeper| deeper.iter().all(Vec::is_empty));

        Some(Self {
            source_level,
            inputs,
            drop_tombstones,
        })
    }

    pub(crate) fn input_ids(&self) -> HashSet<u64> {
        self.inputs.iter().map(|f| f.id).collect()
    }

    /// Replaces the input files with `outputs` in `state`.
    pub(crate) fn apply(&self, state: &mut ManifestState, outputs: &[FileMeta]) {
        let removed = self.input_ids();
        if let Some(lvl) = state.levels.get_mut(self.source_level) {
            lvl.retain(|f| !removed.contains(&f.id));
        }
        if let Some(lvl) = state.levels.get_mut(self.source_level + 1) {
            lvl.retain(|f| !removed.contains(&f.id));
            lvl.extend(outputs.iter().cloned());
            lvl.sort_by(|a, b| a.min_key.cmp(&b.min_key));
        }
    }

    /// Merges the input files into new, synced SSTables. Nothing refers to them yet.
    ///
    /// `next_file_id` allocates output ids and `cancelled` is polled between entries.
    /// Returns `None` if cancelled. The outputs are deleted again unless all of them
    /// were written.
    pub(crate) fn run(
        &self,
        dir: &Path,
        readers: &HashMap<u64, Arc<SsTableReader>>,
        target_file_size: u64,
        oldest_snapshot: Option<u64>,
        mut next_file_id: impl FnMut() -> u64,
        cancelled: impl Fn() -> bool,
    ) -> Result<Option<Vec<FileMeta>>> {
        let mut created = Vec::new();
        let result = self.merge(
            dir,
            readers,
            target_file_size,
            oldest_snapshot,
            || {
                let id = next_file_id();
                created.push(id);
                id
            },
            cancelled,
        );
        if !matches!(result, Ok(Some(_))) {
            remove_sst_files(dir, &created);
        }
        result
    }

    fn merge(
        &self,
        dir: &Path,
        readers: &HashMap<u64, Arc<SsTableReader>>,
        target_file_size: u64,
        oldest_snapshot: Option<u64>,
        mut next_file_id: impl FnMut() -> u64,
        cancelled: impl Fn() -> bool,
    ) -> Result<Option<Vec<FileMeta>>> {
        let target_level = self.source_level + 1;
        let drop_tombstones = self.drop_tombstones;
        let mut sources = Vec::with_capacity(self.inputs.len());
        for f in &self.inputs {
            let reader = match readers.get(&f.id) {
                Some(r) => Arc::clone(r),
                None => Arc::new(SsTableReader::open(
                    dir.join(format!("{:06}.sst", f.id)),
                    f.id,
                )?),
            };
            sources.push(MergeSource::Sst(reader.iter(None)?));
        }

        let mut merge_iter = KWayMergeIter::new(sources)?;
        let mut new_metas = Vec::new();
        let mut current_writer: Option<SsTableWriter> = None;

        let mut current_user_key: Option<Vec<u8>> = None;
        let mut emitted_at_or_below_snap = false;
        let mut kept_any_for_key = false;

        while let Some((ikey, val)) = merge_iter.next_raw()? {
            if cancelled() {
                return Ok(None);
            }
            let is_new_key = current_user_key.as_deref() != Some(ikey.user_key.as_slice());
            if is_new_key {
                // Split SSTable only on user_key boundary to keep non-L0 ranges disjoint.
                if let Some(ref w) = current_writer
                    && w.estimated_size() >= target_file_size
                    && !w.is_empty()
                    && let Some(writer) = current_writer.take()
                {
                    new_metas.push(FileMeta::from_sst(writer.finish()?, target_level));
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
                current_writer = Some(SsTableWriter::create(dir, next_file_id())?);
            }
            if let Some(ref mut w) = current_writer {
                w.add(&ikey, val.as_deref())?;
            }
        }

        if let Some(writer) = current_writer.take()
            && !writer.is_empty()
        {
            new_metas.push(FileMeta::from_sst(writer.finish()?, target_level));
        }
        Ok(Some(new_metas))
    }
}

/// Best-effort removal of finished or partly written SSTables that nothing refers to.
pub(crate) fn remove_sst_files(dir: &Path, ids: &[u64]) {
    for id in ids {
        let _ = std::fs::remove_file(dir.join(format!("{id:06}.sst.tmp")));
        let _ = std::fs::remove_file(dir.join(format!("{id:06}.sst")));
    }
}

/// Opens a reader for each of `files`.
pub(crate) fn open_readers(
    dir: &Path,
    files: &[FileMeta],
) -> Result<Vec<(u64, Arc<SsTableReader>)>> {
    files
        .iter()
        .map(|f| {
            let path = dir.join(format!("{:06}.sst", f.id));
            Ok((f.id, Arc::new(SsTableReader::open(path, f.id)?)))
        })
        .collect()
}

/// Executes one compaction from `source_level` into `source_level + 1`.
///
/// Writes new SSTables, atomically commits the updated `MANIFEST`, and only then
/// deletes the superseded input SSTable files. The caller must have exclusive use of
/// `state` and of the files; [`crate::Engine`] compacts without blocking its readers.
pub fn compact_level(
    dir: &Path,
    state: &mut ManifestState,
    readers: &mut HashMap<u64, Arc<SsTableReader>>,
    source_level: usize,
    target_file_size: u64,
    oldest_snapshot: Option<u64>,
) -> Result<CompactionOutcome> {
    let Some(plan) = CompactionPlan::new(state, source_level) else {
        return Ok(CompactionOutcome::default());
    };
    let mut next_file_id = state.next_file_id;
    let outputs = plan.run(
        dir,
        readers,
        target_file_size,
        oldest_snapshot,
        || {
            next_file_id += 1;
            next_file_id - 1
        },
        || false,
    )?;
    state.next_file_id = next_file_id;
    let new_metas = outputs.unwrap_or_default();

    // Open readers for newly created SSTables before touching `state`.
    let new_readers = open_readers(dir, &new_metas)?;
    let mut next_state = state.clone();
    plan.apply(&mut next_state, &new_metas);

    // Atomic MANIFEST swap.
    next_state.save_atomic(dir)?;
    *state = next_state;
    readers.extend(new_readers);

    // Safe to remove old SSTables after MANIFEST is committed.
    let removed_ids = plan.input_ids();
    for id in &removed_ids {
        readers.remove(id);
        let _ = std::fs::remove_file(dir.join(format!("{id:06}.sst")));
    }

    Ok(CompactionOutcome {
        bytes_written: new_metas.iter().map(|f| f.size_bytes).sum(),
        files_removed: removed_ids.into_iter().collect(),
        files_added: new_metas,
    })
}
