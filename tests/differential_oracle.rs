#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::collections::BTreeMap;
use std::ops::Bound;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use sable_kv::{CompactionConfig, Engine, EngineOptions, Snapshot, SyncMode, WriteBatch};

struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn gen_range(&mut self, upper: usize) -> usize {
        (self.next_u64() as usize) % upper
    }

    fn gen_key(&mut self, key_space: usize) -> Vec<u8> {
        let idx = self.gen_range(key_space);
        format!("k-{idx:04}").into_bytes()
    }

    fn gen_val(&mut self) -> Vec<u8> {
        let len = 8 + self.gen_range(120);
        let mut v = Vec::with_capacity(len);
        let seed = self.next_u64();
        for i in 0..len {
            v.push(((seed >> ((i % 8) * 8)) as u8) ^ (i as u8));
        }
        v
    }
}

fn temp_dir(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("sable_diff_{name}_{nanos}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn oracle_scan(
    oracle: &BTreeMap<Vec<u8>, Vec<u8>>,
    start: Option<&[u8]>,
    end: Option<&[u8]>,
) -> Vec<(Vec<u8>, Vec<u8>)> {
    let lo = match start {
        Some(s) => Bound::Included(s.to_vec()),
        None => Bound::Unbounded,
    };
    let hi = match end {
        Some(e) => Bound::Excluded(e.to_vec()),
        None => Bound::Unbounded,
    };
    oracle
        .range((lo, hi))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

#[test]
fn differential_oracle_12000_ops() {
    let dir = temp_dir("12k");
    let opts = EngineOptions {
        memtable_size_bytes: 8 * 1024,
        sync_mode: SyncMode::Buffered,
        bloom_enabled: true,
        compaction: CompactionConfig {
            l0_compaction_trigger: 3,
            l1_max_bytes: 16 * 1024,
            level_size_multiplier: 4,
            target_file_size: 8 * 1024,
        },
    };

    let mut engine = Engine::open(&dir, opts.clone()).unwrap();
    let mut oracle: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
    type SnapshotPair = (Snapshot, BTreeMap<Vec<u8>, Vec<u8>>);
    let mut snapshots: Vec<SnapshotPair> = Vec::new();
    let mut rng = Rng(0xDEAD_BEEF_CAFE_BABE);
    let key_space = 400;
    let mut total_compactions = 0u64;

    for step in 0..12_000usize {
        let roll = rng.gen_range(100);
        if roll < 42 {
            // Put
            let k = rng.gen_key(key_space);
            let v = rng.gen_val();
            engine.put(&k, &v).unwrap();
            oracle.insert(k, v);
        } else if roll < 58 {
            // Delete
            let k = rng.gen_key(key_space);
            engine.delete(&k).unwrap();
            oracle.remove(&k);
        } else if roll < 68 {
            // WriteBatch
            let batch_len = 1 + rng.gen_range(6);
            let mut batch = WriteBatch::new();
            for _ in 0..batch_len {
                let k = rng.gen_key(key_space);
                if rng.gen_range(3) == 0 {
                    batch.delete(k.clone());
                    oracle.remove(&k);
                } else {
                    let v = rng.gen_val();
                    batch.put(k.clone(), v.clone());
                    oracle.insert(k, v);
                }
            }
            engine.write_batch(batch).unwrap();
        } else if roll < 86 {
            // Point Get
            let k = rng.gen_key(key_space);
            assert_eq!(
                engine.get(&k).unwrap(),
                oracle.get(&k).cloned(),
                "step {step}"
            );
        } else if roll < 94 {
            // Range Scan
            let a = rng.gen_range(key_space);
            let b = rng.gen_range(key_space);
            let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
            let s = format!("k-{lo:04}").into_bytes();
            let e = format!("k-{hi:04}").into_bytes();
            assert_eq!(
                engine.scan(Some(&s), Some(&e)).unwrap(),
                oracle_scan(&oracle, Some(&s), Some(&e)),
                "scan mismatch at step {step}"
            );
        } else if roll < 97 {
            // Take or verify snapshot
            if snapshots.len() < 4 {
                snapshots.push((engine.snapshot(), oracle.clone()));
            } else {
                let idx = rng.gen_range(snapshots.len());
                let (snap, snap_oracle) = &snapshots[idx];
                let k = rng.gen_key(key_space);
                assert_eq!(snap.get(&k).unwrap(), snap_oracle.get(&k).cloned());
                assert_eq!(
                    snap.scan(None, None).unwrap(),
                    oracle_scan(snap_oracle, None, None)
                );
                if rng.gen_range(2) == 0 {
                    snapshots.swap_remove(idx);
                }
            }
        } else if roll < 98 {
            engine.flush().unwrap();
        } else if roll < 99 {
            engine.compact_all().unwrap();
        } else {
            // Reopen database
            total_compactions += engine.stats().compactions_total;
            snapshots.clear();
            drop(engine);
            engine = Engine::open(&dir, opts.clone()).unwrap();
            assert_eq!(
                engine.scan(None, None).unwrap(),
                oracle_scan(&oracle, None, None),
                "post-reopen full scan mismatch at step {step}"
            );
        }
    }

    // Final verification of all snapshots and full DB.
    for (snap, snap_oracle) in snapshots {
        assert_eq!(
            snap.scan(None, None).unwrap(),
            oracle_scan(&snap_oracle, None, None)
        );
    }
    assert_eq!(
        engine.scan(None, None).unwrap(),
        oracle_scan(&oracle, None, None)
    );
    let stats = engine.stats();
    assert!(total_compactions + stats.compactions_total > 0);
    drop(engine);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn differential_sync_on_write_small() {
    let dir = temp_dir("sync");
    let opts = EngineOptions {
        memtable_size_bytes: 2048,
        sync_mode: SyncMode::SyncOnWrite,
        ..EngineOptions::default()
    };
    let engine = Engine::open(&dir, opts.clone()).unwrap();
    let mut oracle = BTreeMap::new();
    let mut rng = Rng(12345);

    for _ in 0..200 {
        let k = rng.gen_key(50);
        if rng.gen_range(4) == 0 {
            engine.delete(&k).unwrap();
            oracle.remove(&k);
        } else {
            let v = rng.gen_val();
            engine.put(&k, &v).unwrap();
            oracle.insert(k, v);
        }
    }
    drop(engine);

    let reopened = Engine::open(&dir, opts).unwrap();
    assert_eq!(
        reopened.scan(None, None).unwrap(),
        oracle_scan(&oracle, None, None)
    );
    drop(reopened);
    let _ = std::fs::remove_dir_all(&dir);
}
