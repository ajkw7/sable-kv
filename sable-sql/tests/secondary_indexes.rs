#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use sable_kv::EngineOptions;
use sable_sql::{Database, QueryResult, Value};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_dir(name: &str) -> PathBuf {
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "sable_sql_idx_{name}_{}_{id}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn rows(res: &[QueryResult]) -> Vec<Vec<Value>> {
    match res.last().unwrap() {
        QueryResult::Rows { rows, .. } => rows.clone(),
        other => panic!("expected Rows, got {other:?}"),
    }
}

fn explain(db: &Database, sql: &str) -> String {
    rows(&db.execute(&format!("EXPLAIN {sql}")).unwrap())
        .into_iter()
        .map(|r| match &r[0] {
            Value::Text(s) => s.clone(),
            _ => String::new(),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn secondary_index_backfill_lookup_update_delete_drop() {
    let dir = temp_dir("lifecycle");
    let db = Database::open(&dir, EngineOptions::default()).unwrap();

    db.execute(
        "CREATE TABLE users (id INT PRIMARY KEY, city TEXT, age INT);
         INSERT INTO users VALUES
            (1, 'NYC', 30),
            (2, 'SF', 25),
            (3, 'NYC', 42),
            (4, 'LA', 28);",
    )
    .unwrap();

    // Create composite index AFTER rows already exist (tests backfill).
    db.execute("CREATE INDEX idx_city_age ON users (city, age)").unwrap();

    let p = explain(&db, "SELECT id FROM users WHERE city = 'NYC' AND age >= 35");
    assert!(p.contains("IndexScan [idx_city_age]"), "got:\n{p}");

    assert_eq!(
        rows(&db.execute("SELECT id FROM users WHERE city = 'NYC' AND age >= 35").unwrap()),
        vec![vec![Value::Int64(3)]]
    );

    // BETWEEN range query
    assert_eq!(
        rows(&db.execute("SELECT id FROM users WHERE city = 'NYC' AND age BETWEEN 25 AND 45 ORDER BY id").unwrap()),
        vec![vec![Value::Int64(1)], vec![Value::Int64(3)]]
    );

    // Update indexed column -> old entry removed, new entry visible.
    db.execute("UPDATE users SET city = 'LA', age = 50 WHERE id = 1").unwrap();
    assert_eq!(
        rows(&db.execute("SELECT id FROM users WHERE city = 'NYC'").unwrap()),
        vec![vec![Value::Int64(3)]]
    );
    assert_eq!(
        rows(&db.execute("SELECT id FROM users WHERE city = 'LA' ORDER BY id").unwrap()),
        vec![vec![Value::Int64(1)], vec![Value::Int64(4)]]
    );

    // Delete removes index entry.
    db.execute("DELETE FROM users WHERE id = 3").unwrap();
    assert_eq!(
        rows(&db.execute("SELECT id FROM users WHERE city = 'NYC'").unwrap()),
        Vec::<Vec<Value>>::new()
    );

    // Drop index falls back to SeqScan.
    db.execute("DROP INDEX idx_city_age").unwrap();
    let p_after = explain(&db, "SELECT id FROM users WHERE city = 'LA'");
    assert!(p_after.contains("SeqScan"), "got:\n{p_after}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn unique_index_nulls_and_conflict_detection() {
    let dir = temp_dir("unique");
    let db = Database::open(&dir, EngineOptions::default()).unwrap();

    db.execute("CREATE TABLE emails (id INT PRIMARY KEY, addr TEXT UNIQUE)").unwrap();

    // Multiple NULLs are allowed in UNIQUE index.
    db.execute("INSERT INTO emails VALUES (1, NULL), (2, NULL), (3, 'a@b.com')").unwrap();

    // Duplicate non-NULL rejected with 23505.
    let err = db.execute("INSERT INTO emails VALUES (4, 'a@b.com')").unwrap_err();
    assert_eq!(err.sqlstate(), "23505");

    // Concurrent transactions inserting the same UNIQUE key -> second gets 40001.
    let mut s1 = db.session();
    let mut s2 = db.session();
    s1.execute("BEGIN").unwrap();
    s2.execute("BEGIN").unwrap();
    s1.execute("INSERT INTO emails VALUES (10, 'dup@b.com')").unwrap();
    s2.execute("INSERT INTO emails VALUES (11, 'dup@b.com')").unwrap();
    s1.execute("COMMIT").unwrap();
    let err = s2.execute("COMMIT").unwrap_err();
    assert_eq!(err.sqlstate(), "40001");

    // Creating a UNIQUE INDEX over existing duplicates fails cleanly with 23505.
    db.execute(
        "CREATE TABLE dup (id INT PRIMARY KEY, k INT);
         INSERT INTO dup VALUES (1, 5), (2, 5);",
    )
    .unwrap();
    let err = db.execute("CREATE UNIQUE INDEX idx_dup_k ON dup (k)").unwrap_err();
    assert_eq!(err.sqlstate(), "23505");

    // Table still works and no broken index metadata was saved.
    let p = explain(&db, "SELECT id FROM dup WHERE k = 5");
    assert!(p.contains("SeqScan"), "got:\n{p}");

    let _ = std::fs::remove_dir_all(&dir);
}

