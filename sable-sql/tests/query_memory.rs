//! Counts the bytes that queries take in memory. This has a process of its own, since everything
//! that runs at the same time would count too.
#![allow(clippy::unwrap_used, clippy::panic, unsafe_code)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

use sable_kv::{EngineOptions, SyncMode};
use sable_sql::{Database, Session};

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

/// Returns the most bytes that `work` used.
fn peak(work: impl FnOnce()) -> usize {
    let before = USED.load(Ordering::Relaxed);
    PEAK.store(before, Ordering::Relaxed);
    work();
    PEAK.load(Ordering::Relaxed) - before
}

fn run(session: &mut Session, sql: &str) {
    session
        .execute(sql)
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
}

#[test]
fn queries_stay_within_a_multiple_of_work_mem() {
    let dir = std::env::temp_dir().join(format!("sable_query_memory_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let options = EngineOptions {
        sync_mode: SyncMode::Buffered,
        ..EngineOptions::default()
    };
    let db = Database::open(&dir, options).unwrap();
    let mut session = db.session();
    run(
        &mut session,
        "CREATE TABLE t (id BIGINT PRIMARY KEY, n BIGINT, s TEXT)",
    );
    let text = "x".repeat(ROW_BYTES);
    for part in 0..10 {
        let (from, to) = (part * ROWS / 10 + 1, (part + 1) * ROWS / 10);
        let sql = format!(
            "INSERT INTO t SELECT i, i * 7919 % {ROWS}, '{text}' || i FROM generate_series({from}, {to}) i"
        );
        run(&mut session, &sql);
    }
    // Nothing runs in the background after this.
    db.engine().compact_all().unwrap();

    // `EXPLAIN ANALYZE` does not keep the result. The numbers say how many sorts and tables of
    // `work_mem` a query can have at the same time.
    let queries = [
        (1, "SELECT * FROM t ORDER BY n"),
        (2, "SELECT DISTINCT n, s FROM t"),
        (2, "SELECT s, count(*), max(s) FROM t GROUP BY s"),
        (4, "SELECT id % 7, count(DISTINCT s), min(s) FROM t GROUP BY id % 7"),
        (2, "SELECT id, array_agg(s ORDER BY n) FROM t GROUP BY id"),
        (4, "SELECT * FROM t a JOIN t b ON a.id = b.n"),
        (4, "SELECT * FROM t a FULL JOIN t b ON a.s = b.s AND a.id = b.n"),
        (1, "SELECT a.id, b.s FROM (SELECT * FROM t WHERE id < 20) a LEFT JOIN t b ON b.n > a.n"),
        (
            4,
            "WITH RECURSIVE r (n, s) AS (SELECT n, s FROM t UNION SELECT n + 1, s FROM r WHERE n % 4 > 0)
             SELECT * FROM r",
        ),
    ];
    for work_mem in [MB / 2, MB] {
        run(&mut session, &format!("SET work_mem = {}", work_mem / 1024));
        for (parts, query) in queries {
            let used = peak(|| run(&mut session, &format!("EXPLAIN ANALYZE {query}")));
            // Reading the table needs some too.
            let most = parts * work_mem * 3 / 2 + MB / 2;
            assert!(
                used < most,
                "{query}: {used} bytes with {work_mem}, not {most}"
            );
        }
    }

    // The numbers above mean something: this is what the queries take otherwise.
    run(&mut session, "SET work_mem = '1GB'");
    for (_, query) in queries {
        let used = peak(|| run(&mut session, &format!("EXPLAIN ANALYZE {query}")));
        assert!(used > ROWS * ROW_BYTES, "{query}: {used} bytes");
    }
    drop((session, db));
    std::fs::remove_dir_all(&dir).unwrap();
}
