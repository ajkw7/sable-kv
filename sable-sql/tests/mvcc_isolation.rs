#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;

use sable_kv::EngineOptions;
use sable_sql::{Database, QueryResult, Value};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_dir(name: &str) -> PathBuf {
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("sable_sql_mvcc_{name}_{}_{id}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn query_i64(res: &[QueryResult]) -> i64 {
    match res.last().unwrap() {
        QueryResult::Rows { rows, .. } => match &rows[0][0] {
            Value::Int64(n) => *n,
            other => panic!("expected Int64, got {other:?}"),
        },
        other => panic!("expected Rows, got {other:?}"),
    }
}

fn query_rows(res: &[QueryResult]) -> Vec<Vec<Value>> {
    match res.last().unwrap() {
        QueryResult::Rows { rows, .. } => rows.clone(),
        other => panic!("expected Rows, got {other:?}"),
    }
}

#[test]
fn snapshot_isolation_and_read_your_own_writes() {
    let dir = temp_dir("si_ryow");
    let db = Database::open(&dir, EngineOptions::default()).unwrap();
    db.execute(
        "CREATE TABLE kv (id INT PRIMARY KEY, val INT); INSERT INTO kv VALUES (1, 10), (2, 20);",
    )
    .unwrap();

    let mut s1 = db.session();
    let mut s2 = db.session();

    s1.execute("BEGIN").unwrap();
    assert_eq!(
        query_i64(&s1.execute("SELECT val FROM kv WHERE id = 1").unwrap()),
        10
    );

    // s2 updates and commits after s1's snapshot.
    s2.execute("UPDATE kv SET val = 99 WHERE id = 1").unwrap();
    s2.execute("INSERT INTO kv VALUES (3, 30)").unwrap();

    // s1 must NOT see s2's committed writes.
    assert_eq!(
        query_i64(&s1.execute("SELECT val FROM kv WHERE id = 1").unwrap()),
        10
    );
    assert_eq!(
        query_rows(&s1.execute("SELECT id, val FROM kv ORDER BY id").unwrap()).len(),
        2
    );

    // s1 sees its own uncommitted insert/update/delete.
    s1.execute("UPDATE kv SET val = 11 WHERE id = 2").unwrap();
    s1.execute("INSERT INTO kv VALUES (4, 40)").unwrap();
    let rows = query_rows(&s1.execute("SELECT id, val FROM kv ORDER BY id").unwrap());
    assert_eq!(
        rows,
        vec![
            vec![Value::Int64(1), Value::Int64(10)],
            vec![Value::Int64(2), Value::Int64(11)],
            vec![Value::Int64(4), Value::Int64(40)],
        ]
    );

    // Commit s1 (disjoint keys from s2).
    s1.execute("COMMIT").unwrap();

    let final_rows = query_rows(&db.execute("SELECT id, val FROM kv ORDER BY id").unwrap());
    assert_eq!(
        final_rows,
        vec![
            vec![Value::Int64(1), Value::Int64(99)],
            vec![Value::Int64(2), Value::Int64(11)],
            vec![Value::Int64(3), Value::Int64(30)],
            vec![Value::Int64(4), Value::Int64(40)],
        ]
    );

    assert_eq!(db.mvcc_stats().retained_commit_history, 0);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn first_committer_wins_write_write_conflict() {
    let dir = temp_dir("ww_conflict");
    let db = Database::open(&dir, EngineOptions::default()).unwrap();
    db.execute("CREATE TABLE accounts (id INT PRIMARY KEY, bal INT); INSERT INTO accounts VALUES (1, 100);")
        .unwrap();

    let mut s1 = db.session();
    let mut s2 = db.session();

    s1.execute("BEGIN").unwrap();
    s2.execute("BEGIN").unwrap();

    s1.execute("UPDATE accounts SET bal = 90 WHERE id = 1")
        .unwrap();
    s2.execute("UPDATE accounts SET bal = 80 WHERE id = 1")
        .unwrap();

    s1.execute("COMMIT").unwrap();
    let err = s2.execute("COMMIT").unwrap_err();
    assert_eq!(err.sqlstate(), "40001");
    assert_eq!(
        query_i64(&db.execute("SELECT bal FROM accounts WHERE id = 1").unwrap()),
        90
    );
    assert_eq!(db.mvcc_stats().conflict_aborts, 1);
    assert_eq!(db.mvcc_stats().retained_commit_history, 0);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn serializable_prevents_write_skew() {
    let dir = temp_dir("write_skew");
    let db = Database::open(&dir, EngineOptions::default()).unwrap();
    db.execute(
        "CREATE TABLE doctors (id INT PRIMARY KEY, on_call BOOL);
         INSERT INTO doctors VALUES (1, true), (2, true);",
    )
    .unwrap();

    let mut s1 = db.session();
    let mut s2 = db.session();

    s1.execute("BEGIN ISOLATION LEVEL SERIALIZABLE").unwrap();
    s2.execute("BEGIN ISOLATION LEVEL SERIALIZABLE").unwrap();

    // Both observe 2 doctors on call.
    assert_eq!(
        query_i64(
            &s1.execute("SELECT COUNT(*) FROM doctors WHERE on_call = true")
                .unwrap()
        ),
        2
    );
    assert_eq!(
        query_i64(
            &s2.execute("SELECT COUNT(*) FROM doctors WHERE on_call = true")
                .unwrap()
        ),
        2
    );

    // Each takes a DIFFERENT doctor off call.
    s1.execute("UPDATE doctors SET on_call = false WHERE id = 1")
        .unwrap();
    s2.execute("UPDATE doctors SET on_call = false WHERE id = 2")
        .unwrap();

    s1.execute("COMMIT").unwrap();
    let err = s2.execute("COMMIT").unwrap_err();
    assert_eq!(err.sqlstate(), "40001");

    // Invariant preserved: at least 1 doctor remains on call!
    assert_eq!(
        query_i64(
            &db.execute("SELECT COUNT(*) FROM doctors WHERE on_call = true")
                .unwrap()
        ),
        1
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn serializable_prevents_phantom_read() {
    let dir = temp_dir("phantom");
    let db = Database::open(&dir, EngineOptions::default()).unwrap();
    db.execute(
        "CREATE TABLE items (id INT PRIMARY KEY, price INT); INSERT INTO items VALUES (1, 10);",
    )
    .unwrap();

    let mut s1 = db.session();
    let mut s2 = db.session();

    s1.execute("BEGIN ISOLATION LEVEL SERIALIZABLE").unwrap();
    s2.execute("BEGIN ISOLATION LEVEL SERIALIZABLE").unwrap();

    assert_eq!(
        query_i64(
            &s1.execute("SELECT COUNT(*) FROM items WHERE price >= 0")
                .unwrap()
        ),
        1
    );
    s2.execute("INSERT INTO items VALUES (2, 20)").unwrap();
    s2.execute("COMMIT").unwrap();

    s1.execute("INSERT INTO items VALUES (3, 30)").unwrap();
    let err = s1.execute("COMMIT").unwrap_err();
    assert_eq!(err.sqlstate(), "40001");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn savepoints_and_nested_rollback_with_indexes() {
    let dir = temp_dir("savepoints");
    let db = Database::open(&dir, EngineOptions::default()).unwrap();
    db.execute(
        "CREATE TABLE t (id INT PRIMARY KEY, email TEXT);
         CREATE UNIQUE INDEX idx_email ON t (email);",
    )
    .unwrap();

    let mut s = db.session();
    s.execute("BEGIN").unwrap();
    s.execute("INSERT INTO t VALUES (1, 'a@x.com')").unwrap();
    s.execute("SAVEPOINT sp1").unwrap();
    s.execute("INSERT INTO t VALUES (2, 'b@x.com')").unwrap();
    s.execute("SAVEPOINT sp2").unwrap();
    s.execute("INSERT INTO t VALUES (3, 'c@x.com')").unwrap();
    s.execute("ROLLBACK TO sp2").unwrap();
    assert_eq!(query_i64(&s.execute("SELECT COUNT(*) FROM t").unwrap()), 2);

    s.execute("ROLLBACK TO sp1").unwrap();
    assert_eq!(query_i64(&s.execute("SELECT COUNT(*) FROM t").unwrap()), 1);

    // Re-inserting 'b@x.com' must succeed because its unique sentinel was undone!
    s.execute("INSERT INTO t VALUES (20, 'b@x.com')").unwrap();
    s.execute("RELEASE SAVEPOINT sp1").unwrap();
    s.execute("COMMIT").unwrap();

    let rows = query_rows(&db.execute("SELECT id, email FROM t ORDER BY id").unwrap());
    assert_eq!(
        rows,
        vec![
            vec![Value::Int64(1), Value::Text("a@x.com".into())],
            vec![Value::Int64(20), Value::Text("b@x.com".into())],
        ]
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn persistence_across_reopen() {
    let dir = temp_dir("reopen");
    {
        let db = Database::open(&dir, EngineOptions::default()).unwrap();
        db.execute("CREATE TABLE notes (id INT PRIMARY KEY, body TEXT); INSERT INTO notes VALUES (1, 'saved');")
            .unwrap();
        let mut s = db.session();
        s.execute("BEGIN").unwrap();
        s.execute("INSERT INTO notes VALUES (2, 'uncommitted')")
            .unwrap();
        // Dropped without COMMIT -> must NOT persist.
    }

    {
        let db = Database::open(&dir, EngineOptions::default()).unwrap();
        let rows = query_rows(
            &db.execute("SELECT id, body FROM notes ORDER BY id")
                .unwrap(),
        );
        assert_eq!(
            rows,
            vec![vec![Value::Int64(1), Value::Text("saved".into())]]
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn concurrent_transfers_preserve_total_sum() {
    let dir = temp_dir("concurrent_transfers");
    let db = Database::open(&dir, EngineOptions::default()).unwrap();
    db.execute(
        "CREATE TABLE acct (id INT PRIMARY KEY, bal INT);
         INSERT INTO acct VALUES (1, 1000), (2, 1000), (3, 1000), (4, 1000);",
    )
    .unwrap();

    let mut handles = Vec::new();
    for worker in 0..4i64 {
        let db = db.clone();
        handles.push(thread::spawn(move || {
            for iter in 0..15i64 {
                let from = ((worker + iter) % 4) + 1;
                let to = ((worker + iter + 1) % 4) + 1;
                let mut attempts = 0;
                loop {
                    attempts += 1;
                    assert!(attempts < 200, "too many retries");
                    let mut sess = db.session();
                    if sess.execute("BEGIN ISOLATION LEVEL SERIALIZABLE").is_err() {
                        continue;
                    }
                    let res = sess
                        .execute(&format!(
                            "UPDATE acct SET bal = bal - 1 WHERE id = {from};
                             UPDATE acct SET bal = bal + 1 WHERE id = {to};"
                        ))
                        .and_then(|_| sess.execute("COMMIT"));
                    match res {
                        Ok(_) => break,
                        Err(e) if e.sqlstate() == "40001" => {
                            let _ = sess.execute("ROLLBACK");
                            thread::yield_now();
                        }
                        Err(e) => panic!("unexpected error: {e}"),
                    }
                }
            }
        }));
    }

    for h in handles {
        h.join().unwrap();
    }

    let total = query_i64(&db.execute("SELECT SUM(bal) FROM acct").unwrap());
    assert_eq!(total, 4000);
    assert_eq!(db.mvcc_stats().active_transactions, 0);
    assert_eq!(db.mvcc_stats().retained_commit_history, 0);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn schema_changes_conflict_with_concurrent_row_writes() {
    let dir = temp_dir("ddl_dml");
    let db = Database::open(&dir, EngineOptions::default()).unwrap();
    db.execute(
        "CREATE TABLE other (id INT PRIMARY KEY);
         CREATE TABLE t (id INT PRIMARY KEY, k INT);
         INSERT INTO t VALUES (1, 10), (2, 20);",
    )
    .unwrap();

    let cases = [
        (
            "CREATE UNIQUE INDEX i ON t (k)",
            "INSERT INTO t VALUES (3, 10)",
        ),
        (
            "CREATE INDEX i ON t (k)",
            "UPDATE t SET k = 30 WHERE id = 1",
        ),
        ("CREATE INDEX i ON t (k)", "DELETE FROM t WHERE id = 1"),
        ("DROP TABLE t", "INSERT INTO t VALUES (3, 30)"),
    ];
    for (ddl, dml) in cases {
        for ddl_first in [true, false] {
            let (first, second) = if ddl_first { (ddl, dml) } else { (dml, ddl) };
            let (mut s1, mut s2) = (db.session(), db.session());
            for s in [&mut s1, &mut s2] {
                s.execute("BEGIN").unwrap();
            }
            s1.execute(first).unwrap();
            s2.execute(second).unwrap();
            s1.execute("COMMIT").unwrap();
            let err = s2.execute("COMMIT").unwrap_err();
            assert_eq!(err.sqlstate(), "40001", "{first} then {second}");

            db.execute("DROP TABLE IF EXISTS t").unwrap();
            db.execute("CREATE TABLE t (id INT PRIMARY KEY, k INT); INSERT INTO t VALUES (1, 10), (2, 20);")
                .unwrap();
        }
    }

    // Row writes still do not conflict with each other or with DDL on another table.
    let mut sessions = [db.session(), db.session(), db.session()];
    let stmts = [
        "INSERT INTO t VALUES (5, 5)",
        "INSERT INTO t VALUES (6, 6)",
        "DROP TABLE other",
    ];
    for s in &mut sessions {
        s.execute("BEGIN").unwrap();
    }
    for (s, sql) in sessions.iter_mut().zip(stmts) {
        s.execute(sql).unwrap();
    }
    for s in &mut sessions {
        s.execute("COMMIT").unwrap();
    }

    drop(sessions);
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}
