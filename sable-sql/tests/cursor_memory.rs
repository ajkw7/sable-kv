//! Counts the bytes that cursors keep in memory. This has a process of its own, since everything
//! that runs at the same time would count too.
#![allow(clippy::unwrap_used, clippy::panic, unsafe_code)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

use sable_kv::{EngineOptions, SyncMode};
use sable_sql::{Database, QueryResult, Session, Value};

struct Counting;

static USED: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

// SAFETY: all calls go to `System` unchanged.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let used = USED.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
        PEAK.fetch_max(used, Ordering::Relaxed);
        // SAFETY: as for this function.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        USED.fetch_sub(layout.size(), Ordering::Relaxed);
        // SAFETY: as for this function.
        unsafe { System.dealloc(pointer, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

const MB: usize = 1024 * 1024;
const ROWS: usize = 10_000;
const ROW_BYTES: usize = 1000;

/// Returns what `work` returned, with the bytes that it left allocated and the most that it used.
fn measure<T>(work: impl FnOnce() -> T) -> (T, usize, usize) {
    let before = USED.load(Ordering::Relaxed);
    PEAK.store(before, Ordering::Relaxed);
    let result = work();
    let left = USED.load(Ordering::Relaxed).saturating_sub(before);
    (result, left, PEAK.load(Ordering::Relaxed) - before)
}

fn run(session: &mut Session, sql: &str) {
    session
        .execute(sql)
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
}

fn fetch(session: &mut Session, sql: &str) -> Vec<Vec<Value>> {
    match session.execute(sql).unwrap().pop() {
        Some(QueryResult::Returning { rows, .. }) => rows,
        other => panic!("{sql}: {other:?}"),
    }
}

#[test]
fn a_large_result_does_not_stay_in_memory() {
    let dir = std::env::temp_dir().join(format!("sable_cursor_memory_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let options = EngineOptions {
        sync_mode: SyncMode::Buffered,
        ..EngineOptions::default()
    };
    let db = Database::open(&dir, options).unwrap();
    let mut session = db.session();
    run(
        &mut session,
        "CREATE TABLE t (id BIGINT PRIMARY KEY, n BIGINT, s TEXT); CREATE INDEX t_n ON t (n)",
    );
    let text = "x".repeat(ROW_BYTES);
    for part in 0..10 {
        let (from, to) = (part * ROWS / 10 + 1, (part + 1) * ROWS / 10);
        let sql =
            format!("INSERT INTO t SELECT i, i, '{text}' FROM generate_series({from}, {to}) i");
        run(&mut session, &sql);
    }
    // Nothing runs in the background after this.
    db.engine().compact_all().unwrap();

    let queries = [
        "SELECT * FROM t",
        "SELECT * FROM t WHERE n > 0",
        "SELECT id, n, s FROM t WHERE id > 0 AND s <> '' UNION ALL SELECT 0, 0, 'last'",
    ];
    for (number, query) in queries.into_iter().enumerate() {
        for hold in ["", "WITH HOLD"].into_iter().take(2 - number.min(1)) {
            run(&mut session, "BEGIN");
            let declare = format!("DECLARE c SCROLL CURSOR {hold} FOR {query}");
            let ((), held, peak) = measure(|| run(&mut session, &declare));
            assert!(held < MB / 4, "{declare}: {held} bytes stay");
            assert!(peak < 6 * MB, "{declare}: {peak} bytes at a time");
            if !hold.is_empty() {
                run(&mut session, "COMMIT");
            }

            let (count, held, peak) = measure(|| {
                let mut count = 0;
                loop {
                    let rows = fetch(&mut session, "FETCH 500 FROM c");
                    if rows.is_empty() {
                        return count;
                    }
                    count += rows.len();
                }
            });
            assert!(count >= ROWS, "{declare}: {count} rows");
            assert!(held < MB / 4, "{declare}: {held} bytes stay after FETCH");
            assert!(peak < 2 * MB, "{declare}: {peak} bytes at a time for FETCH");
            let (rows, _, peak) = measure(|| fetch(&mut session, "FETCH ABSOLUTE 9000 FROM c"));
            assert_eq!(rows.len(), 1);
            assert!(peak < MB, "{declare}: {peak} bytes for one row");
            run(&mut session, "CLOSE c");
            if hold.is_empty() {
                run(&mut session, "COMMIT");
            }
        }
    }

    // The numbers above mean something: this is what the rows take if they do stay.
    let (rows, held, _) = measure(|| session.execute("SELECT * FROM t").unwrap());
    assert!(held > ROWS * ROW_BYTES, "{held} bytes");
    drop((rows, session, db));
    std::fs::remove_dir_all(&dir).unwrap();
}
