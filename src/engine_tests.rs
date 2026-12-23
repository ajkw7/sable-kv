#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use super::*;
use std::collections::BTreeMap;
use std::sync::mpsc;
use std::time::Duration;

/// Long enough that only a real deadlock reaches it.
const PATIENCE: Duration = Duration::from_secs(60);

type Model = BTreeMap<Vec<u8>, Vec<u8>>;

fn temp_dir(name: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("sable_engine_{name}_{}_{id}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn small_options() -> EngineOptions {
    EngineOptions {
        memtable_size_bytes: 512,
        sync_mode: SyncMode::Buffered,
        bloom_enabled: true,
        compaction: CompactionConfig {
            l0_compaction_trigger: 2,
            l1_max_bytes: 2 * 1024,
            level_size_multiplier: 2,
            target_file_size: 1024,
        },
    }
}

fn set_hook(engine: &Engine, hook: impl Fn(&str) -> Result<()> + Send + Sync + 'static) {
    *engine.inner.core.hook.lock().unwrap() = Some(Arc::new(hook));
}

fn injected(step: &str) -> Error {
    Error::Io(std::io::Error::other(format!("injected at {step}")))
}

/// Copies a database directory as a crash at this moment would leave it.
fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        if entry.file_name() != LOCK_FILE && entry.file_type().unwrap().is_file() {
            std::fs::copy(entry.path(), to.join(entry.file_name())).unwrap();
        }
    }
}

fn contents(engine: &Engine) -> Model {
    engine.scan(None, None).unwrap().into_iter().collect()
}

fn count_files(dir: &Path, ext: &str) -> usize {
    std::fs::read_dir(dir)
        .unwrap()
        .filter(|e| {
            e.as_ref()
                .unwrap()
                .path()
                .extension()
                .is_some_and(|x| x == ext)
        })
        .count()
}

/// Runs `body` while a background compaction is held at `step`, then lets it go on.
fn while_paused_at(engine: &Engine, step: &'static str, body: impl FnOnce()) {
    let (reached_tx, reached_rx) = mpsc::channel();
    let (resume_tx, resume_rx) = mpsc::channel::<()>();
    let gate = Mutex::new((reached_tx, resume_rx));
    let done = AtomicBool::new(false);
    set_hook(engine, move |name| {
        if name == step && !done.swap(true, Ordering::SeqCst) {
            let gate = gate.lock().unwrap();
            gate.0.send(()).unwrap();
            let _ = gate.1.recv_timeout(PATIENCE);
        }
        Ok(())
    });
    std::thread::scope(|scope| {
        let flusher = scope.spawn(|| engine.compact_all());
        reached_rx.recv_timeout(PATIENCE).unwrap();
        body();
        resume_tx.send(()).unwrap();
        flusher.join().unwrap().unwrap();
    });
}

/// Runs `f` on another thread and fails if it is still blocked after [`PATIENCE`].
fn finishes<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || tx.send(f()));
    rx.recv_timeout(PATIENCE).expect("blocked")
}

#[test]
fn reads_and_writes_go_on_while_flush_and_compaction_do_file_io() {
    for step in [
        "flush:sst_written",
        "compact:start",
        "compact:outputs_written",
        "commit:manifest_replaced",
    ] {
        let dir = temp_dir("no_block");
        let options = EngineOptions {
            memtable_size_bytes: 1 << 20,
            ..small_options()
        };
        let engine = Engine::open(&dir, options).unwrap();
        for i in 0..50 {
            engine.put(format!("k{i:02}").as_bytes(), b"old").unwrap();
        }
        while_paused_at(&engine, step, || {
            let e = engine.clone();
            finishes(move || {
                assert_eq!(e.get(b"k07").unwrap(), Some(b"old".to_vec()), "{step}");
                assert_eq!(e.scan(None, None).unwrap().len(), 50, "{step}");
                let snap = e.snapshot();
                e.put(b"k07", b"new").unwrap();
                e.delete(b"k08").unwrap();
                assert_eq!(e.get(b"k07").unwrap(), Some(b"new".to_vec()), "{step}");
                assert_eq!(snap.get(b"k07").unwrap(), Some(b"old".to_vec()), "{step}");
                assert_eq!(snap.scan(None, None).unwrap().len(), 50, "{step}");
                assert_eq!(e.scan(None, None).unwrap().len(), 49, "{step}");
            });
        });
        assert_eq!(engine.get(b"k07").unwrap(), Some(b"new".to_vec()));
        assert_eq!(engine.get(b"k08").unwrap(), None);
        drop(engine);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn iterators_and_snapshots_outlive_the_files_they_read() {
    let dir = temp_dir("iter");
    let options = EngineOptions {
        memtable_size_bytes: 1 << 20,
        ..small_options()
    };
    let engine = Engine::open(&dir, options).unwrap();
    for i in 0..300 {
        engine
            .put(format!("k{i:03}").as_bytes(), &[b'v'; 64])
            .unwrap();
    }
    engine.compact_all().unwrap();
    let snap = engine.snapshot();
    let version = Arc::clone(&engine.inner.core.state.read().unwrap().version);
    let old_ids: Vec<u64> = version.readers.keys().copied().collect();
    let mut iters: Vec<_> = version
        .readers
        .values()
        .map(|r| r.iter(None).unwrap())
        .collect();
    drop(version);
    assert!(iters[0].next_entry().unwrap().is_some());

    for i in 0..300 {
        engine.delete(format!("k{i:03}").as_bytes()).unwrap();
    }
    engine.compact_all().unwrap();
    assert_eq!(engine.scan(None, None).unwrap().len(), 0);
    assert_eq!(snap.scan(None, None).unwrap().len(), 300);

    // Files on deeper levels that no compaction touched are still in use.
    let version = Arc::clone(&engine.inner.core.state.read().unwrap().version);
    let old_files: Vec<PathBuf> = old_ids
        .iter()
        .filter(|id| !version.readers.contains_key(id))
        .map(|id| dir.join(format!("{id:06}.sst")))
        .collect();
    assert!(!old_files.is_empty());
    drop(version);

    // The replaced files are readable until the iterators are gone, then deleted.
    assert!(old_files.iter().all(|f| f.exists()));
    let mut left = 0;
    for iter in &mut iters {
        while iter.next_entry().unwrap().is_some() {
            left += 1;
        }
    }
    assert_eq!(left, 299);
    drop(iters);
    assert!(old_files.iter().all(|f| !f.exists()));

    drop(snap);
    drop(engine);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn every_crash_point_recovers_all_committed_writes() {
    let dir = temp_dir("points");
    let images = temp_dir("points_images");
    let engine = Engine::open(&dir, small_options()).unwrap();

    // `sure` is the number of writes that were committed before the crash. The worker's
    // steps run beside the writer, so an image may also hold a few of the next ones.
    let history: Arc<Mutex<Vec<Model>>> = Arc::new(Mutex::new(vec![Model::new()]));
    let taken: Arc<Mutex<Vec<(String, usize, PathBuf)>>> = Arc::default();
    {
        let (dir, images) = (dir.clone(), images.clone());
        let (history, taken) = (Arc::clone(&history), Arc::clone(&taken));
        let serial = Mutex::new(());
        let core = Arc::downgrade(&engine.inner.core);
        set_hook(&engine, move |step| {
            let core = core.upgrade().unwrap();
            // Every other step runs with `maintenance` held. Here the worker may be
            // deleting files, and a copy made meanwhile is not a single moment.
            let _quiet = match (step, core.maintenance.try_lock()) {
                ("freeze:wal_created", Err(_)) => return Ok(()),
                (_, guard) => guard,
            };
            let _serial = serial.lock().unwrap();
            let sure = history.lock().unwrap().len() - 1;
            let mut taken = taken.lock().unwrap();
            let image = images.join(format!("{:04}", taken.len()));
            copy_dir(&dir, &image);
            taken.push((step.to_string(), sure, image));
            Ok(())
        });
    }

    let mut model = Model::new();
    for i in 0..220u32 {
        let key = format!("k{:02}", (i * 7) % 40).into_bytes();
        if i % 5 == 4 {
            engine.delete(&key).unwrap();
            model.remove(&key);
        } else {
            let value = format!("value-{i:04}-{}", "x".repeat(20)).into_bytes();
            engine.put(&key, &value).unwrap();
            model.insert(key, value);
        }
        history.lock().unwrap().push(model.clone());
        if i % 10 == 9 {
            engine.flush().unwrap();
        }
    }
    *engine.inner.core.hook.lock().unwrap() = None;
    drop(engine);

    let history = history.lock().unwrap();
    let taken = taken.lock().unwrap();
    for step in [
        "freeze:wal_created",
        "flush:sst_written",
        "compact:start",
        "compact:outputs_written",
        "commit:manifest_replaced",
        "commit:done",
    ] {
        assert!(taken.iter().any(|(s, ..)| s == step), "{step} not reached");
    }
    for (step, sure, image) in taken.iter() {
        // Twice: recovery itself must leave a recoverable directory.
        let mut found = None;
        for _ in 0..2 {
            let engine = Engine::open(image, small_options())
                .unwrap_or_else(|e| panic!("{step} after {sure} writes: {e}"));
            let now = contents(&engine);
            let matched = history[*sure..].iter().position(|m| *m == now);
            assert!(matched.is_some(), "{step} lost one of {sure} writes");
            assert!(found.is_none() || found == Some(now.clone()), "{step}");
            found = Some(now);
            engine.put(b"after", b"1").unwrap();
            engine.delete(b"after").unwrap();
            engine.compact_all().unwrap();
        }
        assert_eq!(count_files(image, "wal"), 1, "{step}");
    }
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&images);
}

#[test]
fn a_failure_at_any_step_is_reported_and_loses_nothing() {
    for step in [
        "freeze:wal_created",
        "flush:sst_written",
        "compact:start",
        "compact:outputs_written",
        "commit:manifest_replaced",
    ] {
        let dir = temp_dir("fail");
        let engine = Engine::open(&dir, small_options()).unwrap();
        let mut model = Model::new();
        let mut put = |i: u32| {
            let key = format!("k{:02}", i % 30).into_bytes();
            let value = format!("value-{i:04}-{}", "x".repeat(20)).into_bytes();
            engine.put(&key, &value).unwrap();
            model.insert(key, value);
        };
        (0..20).for_each(&mut put);

        set_hook(&engine, move |name| {
            if name == step {
                return Err(injected(step));
            }
            Ok(())
        });
        // Writes succeed although nothing can be flushed.
        (20..120).for_each(&mut put);
        let err = engine.compact_all().unwrap_err();
        assert!(err.to_string().contains("injected"), "{step}: {err}");
        assert!(engine.stats().flush_failures > 0, "{step}");
        assert!(
            engine.background_error().unwrap().contains("injected"),
            "{step}"
        );
        assert_eq!(contents(&engine), model, "{step}");

        // A crash now, and carrying on after the fault is gone, both keep everything.
        let image = temp_dir("fail_image");
        {
            // The worker may still be retrying: a crash is a single moment.
            let _quiet = engine.inner.core.maintenance.lock().unwrap();
            copy_dir(&dir, &image);
        }
        let crashed = Engine::open(&image, small_options()).unwrap();
        assert_eq!(contents(&crashed), model, "{step}");
        drop(crashed);

        *engine.inner.core.hook.lock().unwrap() = None;
        engine.compact_all().unwrap();
        assert_eq!(contents(&engine), model, "{step}");
        assert_eq!(count_files(&dir, "wal"), 1, "{step}");
        assert_eq!(
            count_files(&dir, "sst"),
            engine.stats().level_files.iter().sum::<usize>(),
            "{step}"
        );
        drop(engine);
        let engine = Engine::open(&dir, small_options()).unwrap();
        assert_eq!(contents(&engine), model, "{step}");
        drop(engine);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&image);
    }
}

#[test]
fn a_panic_in_the_worker_is_reported_and_does_not_hang_writers() {
    let dir = temp_dir("panic");
    let engine = Engine::open(&dir, small_options()).unwrap();
    set_hook(&engine, |name| {
        assert_ne!(name, "flush:sst_written", "injected panic");
        Ok(())
    });
    let e = engine.clone();
    finishes(move || {
        for i in 0..100 {
            e.put(format!("k{i:03}").as_bytes(), &[b'v'; 32]).unwrap();
        }
    });
    assert!(engine.background_error().is_some());
    assert!(engine.flush().is_err());
    drop(engine);
    let engine = Engine::open(&dir, small_options()).unwrap();
    assert_eq!(engine.scan(None, None).unwrap().len(), 100);
    drop(engine);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_gap_between_wals_is_corruption() {
    let dir = temp_dir("gap");
    let engine = Engine::open(&dir, small_options()).unwrap();
    engine.put(b"a", b"1").unwrap();
    drop(engine);
    let put = |key: &[u8]| {
        [WalOp::Put {
            key: key.to_vec(),
            value: b"v".to_vec(),
        }]
    };
    let later = |id: u64, seq: u64, key: &[u8]| {
        let mut wal = Wal::create(wal_path(&dir, id), SyncMode::Buffered).unwrap();
        wal.append(seq, &put(key)).unwrap();
    };
    // Logs 2 and 3 were in use as well: all three are replayed.
    later(2, 2, b"b");
    later(3, 3, b"c");
    let image = temp_dir("gap_image");
    copy_dir(&dir, &image);
    let engine = Engine::open(&image, small_options()).unwrap();
    assert_eq!(engine.scan(None, None).unwrap().len(), 3);
    engine.put(b"d", b"4").unwrap();
    assert_eq!(engine.latest_seq().unwrap(), 4);
    engine.flush().unwrap();
    drop(engine);
    let engine = Engine::open(&image, small_options()).unwrap();
    assert_eq!(engine.scan(None, None).unwrap().len(), 4);
    drop(engine);

    std::fs::remove_file(wal_path(&dir, 2)).unwrap();
    assert!(matches!(
        Engine::open(&dir, small_options()),
        Err(Error::Corruption(_))
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&image);
}

#[test]
fn concurrent_readers_writers_and_compaction_agree() {
    const WRITERS: usize = 3;
    const KEYS: usize = 25;
    const ROUNDS: usize = 60;
    let dir = temp_dir("stress");
    let engine = Engine::open(&dir, small_options()).unwrap();
    let writing = AtomicBool::new(true);

    std::thread::scope(|scope| {
        let writers: Vec<_> = (0..WRITERS)
            .map(|w| {
                let engine = &engine;
                scope.spawn(move || {
                    for round in 0..ROUNDS {
                        // One batch gives all keys of this writer the same value.
                        let mut batch = WriteBatch::new();
                        for k in 0..KEYS {
                            let value = format!("{round:04}").into_bytes();
                            batch.put(format!("w{w}-{k:02}").into_bytes(), value);
                        }
                        engine.write_batch(batch).unwrap();
                    }
                })
            })
            .collect();
        for _ in 0..2 {
            scope.spawn(|| {
                let mut newest = [0usize; WRITERS];
                while writing.load(Ordering::Relaxed) {
                    let snap = engine.snapshot();
                    for (w, newest) in newest.iter_mut().enumerate() {
                        let (from, to) = (format!("w{w}-"), format!("w{w}."));
                        let read = || snap.scan(Some(from.as_bytes()), Some(to.as_bytes()));
                        let rows = read().unwrap();
                        assert!(rows.is_empty() || rows.len() == KEYS, "{}", rows.len());
                        assert!(rows.windows(2).all(|p| p[0].1 == p[1].1), "torn batch");
                        assert_eq!(read().unwrap(), rows, "snapshot changed");
                        if let Some((key, value)) = rows.first() {
                            assert_eq!(snap.get(key).unwrap().as_ref(), Some(value));
                            // An unpinned read is never older than the snapshot.
                            assert!(engine.get(key).unwrap().unwrap() >= *value);
                            let round = String::from_utf8_lossy(value).parse().unwrap();
                            assert!(round >= *newest, "went back in time");
                            *newest = round;
                        }
                    }
                }
            });
        }
        scope.spawn(|| {
            while writing.load(Ordering::Relaxed) {
                engine.compact_all().unwrap();
            }
        });
        for writer in writers {
            writer.join().unwrap();
        }
        writing.store(false, Ordering::Relaxed);
    });

    assert_eq!(engine.background_error(), None);
    let expected = contents(&engine);
    assert_eq!(expected.len(), WRITERS * KEYS);
    assert!(expected.values().all(|v| *v == b"0059"));
    drop(engine);
    let engine = Engine::open(&dir, small_options()).unwrap();
    assert_eq!(contents(&engine), expected);
    drop(engine);
    let _ = std::fs::remove_dir_all(&dir);
}
