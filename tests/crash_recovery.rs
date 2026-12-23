#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::fs::OpenOptions;
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use sable_kv::manifest::{FileMeta, ManifestState};
use sable_kv::sstable::SsTableWriter;
use sable_kv::{CompactionConfig, Engine, EngineOptions, Error, SyncMode};

fn temp_dir(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("sable_crash_{name}_{nanos}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn find_wal_file(dir: &Path) -> PathBuf {
    std::fs::read_dir(dir)
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .find(|p| p.extension().and_then(|e| e.to_str()) == Some("wal"))
        .unwrap()
}

#[test]
fn torn_wal_tail_recovery() {
    let dir = temp_dir("torn_wal");
    let opts = EngineOptions {
        sync_mode: SyncMode::Buffered,
        ..EngineOptions::default()
    };
    {
        let engine = Engine::open(&dir, opts.clone()).unwrap();
        for i in 0..20 {
            engine
                .put(
                    format!("k-{i:02}").as_bytes(),
                    format!("v-{i:02}").as_bytes(),
                )
                .unwrap();
        }
    }

    let wal_path = find_wal_file(&dir);
    let valid_len = std::fs::metadata(&wal_path).unwrap().len();

    // Simulate a torn write at the tail of the WAL.
    {
        let mut f = OpenOptions::new().append(true).open(&wal_path).unwrap();
        f.write_all(&[0xAA, 0xBB, 0xCC, 0xDD, 0x50, 0x00, 0x00, 0x00, 0x01, 0x02])
            .unwrap();
    }

    let engine = Engine::open(&dir, opts).unwrap();
    assert_eq!(std::fs::metadata(&wal_path).unwrap().len(), valid_len);
    for i in 0..20 {
        assert_eq!(
            engine.get(format!("k-{i:02}").as_bytes()).unwrap(),
            Some(format!("v-{i:02}").into_bytes())
        );
    }
    drop(engine);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn mid_wal_corruption_detected() {
    let dir = temp_dir("corrupt_wal");
    let opts = EngineOptions {
        sync_mode: SyncMode::Buffered,
        ..EngineOptions::default()
    };
    {
        let engine = Engine::open(&dir, opts.clone()).unwrap();
        for i in 0..10 {
            engine
                .put(format!("key-{i}").as_bytes(), b"payload-value-123456")
                .unwrap();
        }
    }

    let wal_path = find_wal_file(&dir);
    // Flip a byte inside the first record's payload.
    {
        let mut f = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&wal_path)
            .unwrap();
        f.seek(SeekFrom::Start(16)).unwrap();
        f.write_all(&[0xFF]).unwrap();
    }

    let res = Engine::open(&dir, opts);
    assert!(matches!(res, Err(Error::Corruption(_))));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn orphaned_tmp_and_mid_compaction_crash_before_and_after_manifest_swap() {
    let dir = temp_dir("orphan_crash");
    let opts = EngineOptions {
        memtable_size_bytes: 1024,
        sync_mode: SyncMode::Buffered,
        ..EngineOptions::default()
    };

    {
        let engine = Engine::open(&dir, opts.clone()).unwrap();
        for i in 0..30 {
            engine
                .put(format!("k-{i:03}").as_bytes(), b"value-data-block")
                .unwrap();
        }
        engine.flush().unwrap();
    }

    // 1) Simulate crash BEFORE MANIFEST swap: orphaned .sst.tmp, MANIFEST.tmp, and unreferenced .sst.
    std::fs::write(dir.join("999999.sst.tmp"), b"partial sst bytes").unwrap();
    std::fs::write(dir.join("MANIFEST.tmp"), b"partial manifest").unwrap();
    std::fs::write(dir.join("888888.sst"), b"uncommitted sst").unwrap();

    {
        let engine = Engine::open(&dir, opts.clone()).unwrap();
        assert!(!dir.join("999999.sst.tmp").exists());
        assert!(!dir.join("MANIFEST.tmp").exists());
        assert!(!dir.join("888888.sst").exists());
        for i in 0..30 {
            assert_eq!(
                engine.get(format!("k-{i:03}").as_bytes()).unwrap(),
                Some(b"value-data-block".to_vec())
            );
        }
    }

    // 2) Simulate crash AFTER MANIFEST swap: new SSTable committed in MANIFEST,
    //    but old SSTable was not yet unlinked.
    let mut manifest = ManifestState::load_or_default(&dir).unwrap();
    let old_ids: Vec<u64> = manifest.levels[0].iter().map(|f| f.id).collect();
    assert!(!old_ids.is_empty());

    let new_id = manifest.next_file_id;
    manifest.next_file_id += 1;
    let mut writer = SsTableWriter::create(&dir, new_id).unwrap();
    for i in 0..30 {
        writer
            .add(
                &sable_kv::codec::InternalKey::new(format!("k-{i:03}").into_bytes(), 1 + i as u64),
                Some(b"value-after-swap"),
            )
            .unwrap();
    }
    let meta = writer.finish().unwrap();
    manifest.levels[0].clear();
    manifest.levels[1].push(FileMeta {
        id: meta.id,
        level: 1,
        size_bytes: meta.size_bytes,
        entry_count: meta.entry_count,
        min_key: meta.min_key,
        max_key: meta.max_key,
        min_seq: meta.min_seq,
        max_seq: meta.max_seq,
    });
    manifest.save_atomic(&dir).unwrap();

    // Old SSTable still exists on disk because we "crashed" before deleting it.
    for old_id in &old_ids {
        assert!(dir.join(format!("{old_id:06}.sst")).exists());
    }

    let engine = Engine::open(&dir, opts).unwrap();
    // Old SSTable should now be cleaned up on restart.
    for old_id in &old_ids {
        assert!(!dir.join(format!("{old_id:06}.sst")).exists());
    }
    for i in 0..30 {
        assert_eq!(
            engine.get(format!("k-{i:03}").as_bytes()).unwrap(),
            Some(b"value-after-swap".to_vec())
        );
    }
    drop(engine);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn tombstone_non_resurrection_across_3_plus_levels() {
    let dir = temp_dir("zombie_3_levels");
    let opts = EngineOptions {
        memtable_size_bytes: 2 * 1024,
        sync_mode: SyncMode::Buffered,
        bloom_enabled: true,
        compaction: CompactionConfig {
            l0_compaction_trigger: 2,
            l1_max_bytes: 4 * 1024,
            level_size_multiplier: 2,
            target_file_size: 2 * 1024,
        },
    };

    let mut engine = Engine::open(&dir, opts.clone()).unwrap();

    // Write enough data across multiple flushes to populate L2/L3.
    let target_key = b"zombie-key-0100";
    engine.put(target_key, b"alive-in-deep-level").unwrap();
    for round in 0..16u32 {
        for i in 0..40u32 {
            let k = format!("pad-{round:02}-{i:03}").into_bytes();
            let v = vec![b'x'; 128];
            engine.put(&k, &v).unwrap();
        }
        engine.flush().unwrap();
    }

    let stats_before_del = engine.stats();
    let deepest_populated = stats_before_del
        .level_files
        .iter()
        .rposition(|&c| c > 0)
        .unwrap_or(0);
    assert!(
        deepest_populated >= 2,
        "expected data in >= L2, got level_files={:?}",
        stats_before_del.level_files
    );

    // Delete target_key and flush + trigger L0->L1 compaction (NOT bottommost).
    engine.delete(target_key).unwrap();
    engine.flush().unwrap();
    engine.put(b"pad-trigger", b"1").unwrap();
    engine.flush().unwrap();

    assert_eq!(engine.get(target_key).unwrap(), None);
    assert!(
        !engine
            .scan(Some(b"zombie"), Some(b"zombif"))
            .unwrap()
            .iter()
            .any(|(k, _)| k.as_slice() == target_key)
    );

    // Reopen and verify tombstone was NOT dropped prematurely.
    drop(engine);
    engine = Engine::open(&dir, opts).unwrap();
    assert_eq!(engine.get(target_key).unwrap(), None);

    // Compact all and verify key still does not resurrect.
    engine.compact_all().unwrap();
    assert_eq!(engine.get(target_key).unwrap(), None);
    drop(engine);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn failed_manifest_save_keeps_confirmed_writes() {
    let dir = temp_dir("manifest_fail");
    let opts = EngineOptions {
        memtable_size_bytes: 512,
        ..EngineOptions::default()
    };
    let key = |i: u32| format!("k-{i:03}").into_bytes();
    let blocker = dir.join("MANIFEST.tmp");
    {
        let engine = Engine::open(&dir, opts.clone()).unwrap();
        engine.put(b"first", b"1").unwrap();
        engine.flush().unwrap();

        // A directory in place of MANIFEST.tmp makes every manifest save fail.
        std::fs::create_dir(&blocker).unwrap();
        for i in 0..30 {
            // The batch is durable in the WAL, so a failed automatic flush is not a failed write.
            engine.put(&key(i), b"value-data-block").unwrap();
        }
        assert!(engine.stats().flush_failures > 0);
        assert!(engine.flush().is_err());
        engine.put(&key(30), b"value-data-block").unwrap();
    }
    std::fs::remove_dir(&blocker).unwrap();

    for _ in 0..2 {
        let engine = Engine::open(&dir, opts.clone()).unwrap();
        assert_eq!(engine.get(b"first").unwrap(), Some(b"1".to_vec()));
        for i in 0..31 {
            assert_eq!(
                engine.get(&key(i)).unwrap(),
                Some(b"value-data-block".to_vec()),
                "key {i}"
            );
        }
        engine.flush().unwrap();
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn missing_active_wal_is_an_error() {
    let dir = temp_dir("missing_wal");
    let opts = EngineOptions::default();
    // A new database, an unflushed one and a flushed one all reopen.
    drop(Engine::open(&dir, opts.clone()).unwrap());
    let engine = Engine::open(&dir, opts.clone()).unwrap();
    engine.put(b"a", b"1").unwrap();
    engine.flush().unwrap();
    drop(engine);
    drop(Engine::open(&dir, opts.clone()).unwrap());

    std::fs::remove_file(find_wal_file(&dir)).unwrap();
    assert!(matches!(
        Engine::open(&dir, opts.clone()),
        Err(Error::Corruption(_))
    ));
    // Losing MANIFEST as well must not look like a new database and delete the SSTables.
    std::fs::remove_file(dir.join("MANIFEST")).unwrap();
    assert!(matches!(
        Engine::open(&dir, opts),
        Err(Error::Corruption(_))
    ));
    assert!(
        std::fs::read_dir(&dir).unwrap().any(|e| e
            .unwrap()
            .path()
            .extension()
            .is_some_and(|x| x == "sst"))
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn second_process_cannot_open_the_same_directory() {
    const CHILD_DIR: &str = "SABLE_KV_LOCK_TEST_DIR";
    if let Some(dir) = std::env::var_os(CHILD_DIR) {
        // Running as the second process started below.
        match Engine::open(dir, EngineOptions::default()) {
            Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::WouldBlock => return,
            Err(e) => panic!("unexpected error: {e}"),
            Ok(_) => panic!("opened a locked database"),
        }
    }

    let dir = temp_dir("lock");
    let engine = Engine::open(&dir, EngineOptions::default()).unwrap();
    engine.put(b"a", b"1").unwrap();
    assert!(Engine::open(&dir, EngineOptions::default()).is_err());
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "second_process_cannot_open_the_same_directory"])
        .env(CHILD_DIR, &dir)
        .stdout(std::process::Stdio::null())
        .status()
        .unwrap();
    assert!(status.success());

    // The lock file left behind does not block a later open.
    drop(engine);
    let engine = Engine::open(&dir, EngineOptions::default()).unwrap();
    assert_eq!(engine.get(b"a").unwrap(), Some(b"1".to_vec()));
    drop(engine);
    let _ = std::fs::remove_dir_all(&dir);
}
