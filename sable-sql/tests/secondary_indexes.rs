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
    let dir =
        std::env::temp_dir().join(format!("sable_sql_idx_{name}_{}_{id}", std::process::id()));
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
    db.execute("CREATE INDEX idx_city_age ON users (city, age)")
        .unwrap();

    let p = explain(&db, "SELECT id FROM users WHERE city = 'NYC' AND age >= 35");
    assert!(p.contains("IndexScan [idx_city_age]"), "got:\n{p}");

    assert_eq!(
        rows(
            &db.execute("SELECT id FROM users WHERE city = 'NYC' AND age >= 35")
                .unwrap()
        ),
        vec![vec![Value::Int64(3)]]
    );

    // BETWEEN range query
    assert_eq!(
        rows(
            &db.execute(
                "SELECT id FROM users WHERE city = 'NYC' AND age BETWEEN 25 AND 45 ORDER BY id"
            )
            .unwrap()
        ),
        vec![vec![Value::Int64(1)], vec![Value::Int64(3)]]
    );

    // Update indexed column -> old entry removed, new entry visible.
    db.execute("UPDATE users SET city = 'LA', age = 50 WHERE id = 1")
        .unwrap();
    assert_eq!(
        rows(
            &db.execute("SELECT id FROM users WHERE city = 'NYC'")
                .unwrap()
        ),
        vec![vec![Value::Int64(3)]]
    );
    assert_eq!(
        rows(
            &db.execute("SELECT id FROM users WHERE city = 'LA' ORDER BY id")
                .unwrap()
        ),
        vec![vec![Value::Int64(1)], vec![Value::Int64(4)]]
    );

    // Delete removes index entry.
    db.execute("DELETE FROM users WHERE id = 3").unwrap();
    assert_eq!(
        rows(
            &db.execute("SELECT id FROM users WHERE city = 'NYC'")
                .unwrap()
        ),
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

    db.execute("CREATE TABLE emails (id INT PRIMARY KEY, addr TEXT UNIQUE)")
        .unwrap();

    // Multiple NULLs are allowed in UNIQUE index.
    db.execute("INSERT INTO emails VALUES (1, NULL), (2, NULL), (3, 'a@b.com')")
        .unwrap();

    // Duplicate non-NULL rejected with 23505.
    let err = db
        .execute("INSERT INTO emails VALUES (4, 'a@b.com')")
        .unwrap_err();
    assert_eq!(err.sqlstate(), "23505");

    // Concurrent transactions inserting the same UNIQUE key -> second gets 40001.
    let mut s1 = db.session();
    let mut s2 = db.session();
    s1.execute("BEGIN").unwrap();
    s2.execute("BEGIN").unwrap();
    s1.execute("INSERT INTO emails VALUES (10, 'dup@b.com')")
        .unwrap();
    s2.execute("INSERT INTO emails VALUES (11, 'dup@b.com')")
        .unwrap();
    s1.execute("COMMIT").unwrap();
    let err = s2.execute("COMMIT").unwrap_err();
    assert_eq!(err.sqlstate(), "40001");

    // Creating a UNIQUE INDEX over existing duplicates fails cleanly with 23505.
    db.execute(
        "CREATE TABLE dup (id INT PRIMARY KEY, k INT);
         INSERT INTO dup VALUES (1, 5), (2, 5);",
    )
    .unwrap();
    let err = db
        .execute("CREATE UNIQUE INDEX idx_dup_k ON dup (k)")
        .unwrap_err();
    assert_eq!(err.sqlstate(), "23505");

    // Table still works and no broken index metadata was saved.
    let p = explain(&db, "SELECT id FROM dup WHERE k = 5");
    assert!(p.contains("SeqScan"), "got:\n{p}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn inexact_literals_in_key_lookups_match_sequential_scan() {
    let dir = temp_dir("inexact");
    let db = Database::open(&dir, EngineOptions::default()).unwrap();
    db.execute(
        "CREATE TABLE seq (id INT, f DOUBLE PRECISION);
         CREATE TABLE pk (id INT PRIMARY KEY, f DOUBLE PRECISION);
         CREATE TABLE fpk (id INT, f DOUBLE PRECISION PRIMARY KEY);
         CREATE TABLE idx (id INT, f DOUBLE PRECISION);
         CREATE INDEX idx_id ON idx (id);
         CREATE INDEX idx_f ON idx (f);",
    )
    .unwrap();
    let ints = [
        i64::MIN + 1,
        -6,
        -5,
        -1,
        0,
        1,
        5,
        6,
        9_007_199_254_740_993,
        i64::MAX,
    ];
    for t in ["seq", "pk", "fpk", "idx"] {
        for (i, n) in ints.iter().enumerate() {
            let f = [
                -1e300,
                -5.5,
                -5.0,
                -0.5,
                0.0,
                1.5,
                5.0,
                9_007_199_254_740_992.0,
                9.3e18,
                1e300,
            ][i];
            db.execute(&format!("INSERT INTO {t} VALUES ({n}, {f:?})"))
                .unwrap();
        }
    }

    let lits = [
        "1.5",
        "-5.5",
        "5.5",
        "5.0",
        "-5.0",
        "-0.5",
        "0.0",
        "1e300",
        "-1e300",
        "9223372036854775808.0",
        "9007199254740992.0",
        "9007199254740993",
        "9223372036854775807",
        "5",
        "-5",
        "0",
    ];
    for col in ["id", "f"] {
        for lit in lits {
            let mut preds = vec![
                format!("{col} BETWEEN -5.5 AND {lit}"),
                format!("{col} > -5.5 AND {col} < {lit}"),
            ];
            for op in ["=", "<", "<=", ">", ">="] {
                preds.push(format!("{col} {op} {lit}"));
                preds.push(format!("{lit} {op} {col}"));
            }
            for pred in preds {
                let run = |t: &str| {
                    rows(
                        &db.execute(&format!("SELECT id FROM {t} WHERE {pred} ORDER BY id"))
                            .unwrap(),
                    )
                };
                let expected = run("seq");
                for t in ["pk", "fpk", "idx"] {
                    assert_eq!(run(t), expected, "table {t}, predicate {pred}");
                }
            }
        }
    }
    assert!(rows(&db.execute("SELECT id FROM pk WHERE id = 1.5").unwrap()).is_empty());
    assert_eq!(
        rows(
            &db.execute("SELECT id FROM pk WHERE id > 1 AND id < 5.5")
                .unwrap()
        ),
        vec![vec![Value::Int64(5)]]
    );
    assert!(explain(&db, "SELECT id FROM pk WHERE id < 5.5").contains("PkRangeScan"));

    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Changes one row with `sql` while another transaction changes row 9, both serializable.
/// Returns whether the commit succeeds, which it cannot after reading the whole table.
fn commits_beside_other_write(db: &Database, sql: &str) -> bool {
    let mut s1 = db.session();
    let mut s2 = db.session();
    s1.execute("BEGIN ISOLATION LEVEL SERIALIZABLE").unwrap();
    s2.execute("BEGIN ISOLATION LEVEL SERIALIZABLE").unwrap();
    let res = s1.execute(sql).unwrap();
    assert!(
        matches!(
            res[0],
            QueryResult::Command {
                rows_affected: 1,
                ..
            }
        ),
        "{sql}: {res:?}"
    );
    s2.execute("UPDATE t SET note = 'other' WHERE id = 9")
        .unwrap();
    s2.execute("COMMIT").unwrap();
    s1.execute("COMMIT").is_ok()
}

#[test]
fn update_and_delete_read_only_the_matching_key_range() {
    let dir = temp_dir("dml_paths");
    let db = Database::open(&dir, EngineOptions::default()).unwrap();
    db.execute(
        "CREATE TABLE t (id INT PRIMARY KEY, grp INT, code TEXT UNIQUE, note TEXT);
         CREATE INDEX idx_grp ON t (grp);
         INSERT INTO t VALUES (1, 10, 'a', 'x'), (2, 20, 'b', 'x'), (3, 30, 'c', 'x'),
                              (4, 40, 'd', 'x'), (5, 50, 'e', 'x'), (9, 90, 'z', 'x');",
    )
    .unwrap();

    for sql in [
        "UPDATE t SET note = 'y' WHERE id = 1",
        "UPDATE t SET note = 'y' WHERE id < 2",
        "UPDATE t SET note = 'y' WHERE grp = 10 AND note <> 'z'",
        "UPDATE t AS u SET grp = 11 WHERE u.grp BETWEEN 5 AND 15",
        "UPDATE t SET code = 'aa' WHERE code = 'a'",
        "DELETE FROM t WHERE id = 2",
        "DELETE FROM t WHERE grp > 25 AND grp <= 30",
        "DELETE FROM t WHERE code = 'd'",
    ] {
        assert!(commits_beside_other_write(&db, sql), "{sql}");
    }
    // Without a usable key the whole table is still read.
    assert!(!commits_beside_other_write(
        &db,
        "UPDATE t SET note = 'w' WHERE grp + 0 = 50"
    ));

    assert_eq!(
        rows(
            &db.execute("SELECT id, grp, code FROM t ORDER BY id")
                .unwrap()
        ),
        vec![
            vec![Value::Int64(1), Value::Int64(11), Value::Text("aa".into())],
            vec![Value::Int64(5), Value::Int64(50), Value::Text("e".into())],
            vec![Value::Int64(9), Value::Int64(90), Value::Text("z".into())],
        ]
    );
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn index_driven_update_visits_moved_rows_once() {
    let dir = temp_dir("halloween");
    let db = Database::open(&dir, EngineOptions::default()).unwrap();
    // One table with a primary key and one with a hidden row id.
    for (table, id) in [("p", "id INT PRIMARY KEY"), ("h", "id INT")] {
        db.execute(&format!(
            "CREATE TABLE {table} ({id}, x INT);
             CREATE INDEX idx_{table} ON {table} (x);"
        ))
        .unwrap();
        for i in 0..50 {
            db.execute(&format!("INSERT INTO {table} VALUES ({i}, {i})"))
                .unwrap();
        }
        assert!(
            explain(&db, &format!("SELECT * FROM {table} WHERE x >= 10")).contains("IndexScan")
        );
        let all = |s: &mut sable_sql::Session, order: &str| {
            rows(
                &s.execute(&format!("SELECT id, x FROM {table} ORDER BY {order}"))
                    .unwrap(),
            )
        };
        let expect = |f: &dyn Fn(i64) -> i64| -> Vec<Vec<Value>> {
            (0..50)
                .map(|i| vec![Value::Int64(i), Value::Int64(f(i))])
                .collect()
        };
        let mut s = db.session();

        // Each new value lies ahead in the scanned range, over keys of other rows.
        s.execute(&format!("UPDATE {table} SET x = x + 3 WHERE x >= 10"))
            .unwrap();
        assert_eq!(
            all(&mut s, "id"),
            expect(&|i| if i >= 10 { i + 3 } else { i })
        );

        // Again within a transaction that already moved the same rows.
        s.execute("BEGIN").unwrap();
        s.execute(&format!("UPDATE {table} SET x = x + 100 WHERE x >= 0"))
            .unwrap();
        let res = s
            .execute(&format!("UPDATE {table} SET x = x + 1000 WHERE x >= 100"))
            .unwrap();
        assert!(matches!(
            res[0],
            QueryResult::Command {
                rows_affected: 50,
                ..
            }
        ));
        s.execute("COMMIT").unwrap();
        assert_eq!(
            all(&mut s, "id"),
            expect(&|i| if i >= 10 { i + 1103 } else { i + 1100 })
        );

        // The index agrees with the rows afterwards.
        let by_index = rows(
            &s.execute(&format!("SELECT id FROM {table} WHERE x >= 0"))
                .unwrap(),
        );
        assert_eq!(by_index.len(), 50);
        s.execute(&format!("DELETE FROM {table} WHERE x < 2000"))
            .unwrap();
        assert!(all(&mut s, "id").is_empty());
    }

    // Moving the primary key itself, ahead in the scanned range.
    db.execute("INSERT INTO p VALUES (1, 3), (2, 2), (3, 1)")
        .unwrap();
    db.execute("UPDATE p SET id = id + 10 WHERE id >= 1")
        .unwrap();
    // The index holds these rows in descending `id` order. Changing them in that order would
    // hit keys that are still taken.
    db.execute("UPDATE p SET id = id - 1 WHERE x >= 1").unwrap();
    assert_eq!(
        rows(&db.execute("SELECT id, x FROM p ORDER BY id").unwrap()),
        vec![
            vec![Value::Int64(10), Value::Int64(3)],
            vec![Value::Int64(11), Value::Int64(2)],
            vec![Value::Int64(12), Value::Int64(1)],
        ]
    );
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}
