#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use sable_kv::EngineOptions;
use sable_sql::{Database, QueryResult};

fn temp_dir() -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("sable_alter_{}_{id}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn with_db(test: impl FnOnce(&Database)) {
    let dir = temp_dir();
    let db = Database::open(&dir, EngineOptions::default()).unwrap();
    test(&db);
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

fn run(db: &Database, sql: &str) {
    db.execute(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
}

/// Runs one query and returns its rows as text, with `|` between columns.
fn rows(db: &Database, sql: &str) -> Vec<String> {
    let mut results = db.execute(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    let QueryResult::Rows { rows, .. } = results.pop().unwrap() else {
        panic!("no rows: {sql}");
    };
    rows.iter()
        .map(|r| {
            let fields: Vec<_> = r
                .iter()
                .map(|v| v.to_pg_text().unwrap_or_else(|| "NULL".into()))
                .collect();
            fields.join("|")
        })
        .collect()
}

fn sqlstate(db: &Database, sql: &str) -> &'static str {
    match db.execute(sql) {
        Ok(_) => panic!("no error: {sql}"),
        Err(e) => e.sqlstate(),
    }
}

#[test]
fn columns_can_be_added_and_dropped() {
    // With and without a hidden row id behind the visible columns.
    for id in ["id INT PRIMARY KEY", "id INT"] {
        let dir = temp_dir();
        let db = Database::open(&dir, EngineOptions::default()).unwrap();
        run(
            &db,
            &format!(
                "CREATE TABLE t ({id}, a TEXT, b INT UNIQUE);
                 CREATE INDEX t_a ON t (a);
                 CREATE INDEX t_ab ON t (a, b);
                 INSERT INTO t VALUES (1, 'x', 10), (2, 'y', 20);"
            ),
        );
        run(
            &db,
            "ALTER TABLE t ADD COLUMN c INT NOT NULL DEFAULT 7, ADD d TEXT, DROP COLUMN a",
        );
        run(&db, "INSERT INTO t (id, b, d) VALUES (3, 30, 'z')");
        let expected = ["1|10|7|NULL", "2|20|7|NULL", "3|30|7|z"];
        assert_eq!(rows(&db, "SELECT * FROM t ORDER BY id"), expected);

        // The index on `b` has moved with its column, those on `a` are gone.
        assert_eq!(rows(&db, "SELECT id FROM t WHERE b = 20"), ["2"]);
        assert_eq!(
            sqlstate(&db, "INSERT INTO t VALUES (4, 10, 1, '')"),
            "23505"
        );
        assert_eq!(sqlstate(&db, "DROP INDEX t_a"), "42704");
        assert_eq!(sqlstate(&db, "DROP INDEX t_ab"), "42704");
        run(
            &db,
            "UPDATE t SET b = 21 WHERE b = 20; DELETE FROM t WHERE b = 10",
        );

        drop(db);
        let db = Database::open(&dir, EngineOptions::default()).unwrap();
        assert_eq!(
            rows(&db, "SELECT * FROM t ORDER BY id"),
            ["2|21|7|NULL", "3|30|7|z"]
        );
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn a_unique_column_is_checked_and_indexed() {
    with_db(|db| {
        run(
            db,
            "CREATE TABLE t (id INT PRIMARY KEY); INSERT INTO t VALUES (1), (2)",
        );
        assert_eq!(
            sqlstate(db, "ALTER TABLE t ADD c INT UNIQUE DEFAULT 1"),
            "23505"
        );
        run(db, "ALTER TABLE t ADD c INT UNIQUE; UPDATE t SET c = id");
        assert_eq!(sqlstate(db, "INSERT INTO t VALUES (3, 2)"), "23505");
        assert_eq!(rows(db, "SELECT id FROM t WHERE c = 2"), ["2"]);
    });
}

#[test]
fn renames() {
    with_db(|db| {
        run(
            db,
            "CREATE TABLE t (id INT PRIMARY KEY, a INT UNIQUE); INSERT INTO t VALUES (1, 2)",
        );
        run(
            db,
            "ALTER TABLE t RENAME COLUMN a TO b; ALTER TABLE t RENAME TO u",
        );
        assert_eq!(rows(db, "SELECT b FROM u WHERE b = 2"), ["2"]);
        assert_eq!(sqlstate(db, "SELECT a FROM u"), "42703");
        assert_eq!(sqlstate(db, "SELECT * FROM t"), "42P01");
        assert_eq!(sqlstate(db, "ALTER TABLE u RENAME b TO id"), "42701");

        // The old names can be used again, and each index still has a name of its own.
        run(
            db,
            "CREATE TABLE t (id INT PRIMARY KEY, a INT UNIQUE); INSERT INTO t VALUES (1, 2)",
        );
        run(db, "DROP TABLE t");
        assert_eq!(sqlstate(db, "INSERT INTO u VALUES (2, 2)"), "23505");
        run(db, "CREATE TABLE t (id INT)");
        assert_eq!(sqlstate(db, "ALTER TABLE u RENAME TO t"), "42P07");
    });
}

#[test]
fn defaults_and_not_null() {
    with_db(|db| {
        run(
            db,
            "CREATE TABLE t (id INT PRIMARY KEY, a INT); INSERT INTO t VALUES (1, NULL)",
        );
        assert_eq!(sqlstate(db, "ALTER TABLE t ALTER a SET NOT NULL"), "23502");
        run(db, "UPDATE t SET a = 0");
        run(
            db,
            "ALTER TABLE t ALTER COLUMN a SET NOT NULL, ALTER a SET DEFAULT 2 + 3",
        );
        run(db, "INSERT INTO t (id) VALUES (2)");
        assert_eq!(rows(db, "SELECT a FROM t WHERE id = 2"), ["5"]);
        run(db, "ALTER TABLE t ALTER a DROP DEFAULT");
        assert_eq!(sqlstate(db, "INSERT INTO t (id) VALUES (3)"), "23502");
        run(
            db,
            "ALTER TABLE t ALTER a DROP NOT NULL; INSERT INTO t (id) VALUES (3)",
        );
        assert_eq!(rows(db, "SELECT a FROM t WHERE id = 3"), ["NULL"]);
    });
}

#[test]
fn refused_changes_leave_the_table_alone() {
    with_db(|db| {
        run(
            db,
            "CREATE TABLE t (id INT PRIMARY KEY, a INT); INSERT INTO t VALUES (1, 2)",
        );
        run(db, "CREATE TABLE one (a INT)");
        for (sql, state) in [
            ("ALTER TABLE t ADD b INT, ADD c INT NOT NULL", "23502"),
            ("ALTER TABLE t ADD a INT", "42701"),
            ("ALTER TABLE t ADD b INT PRIMARY KEY", "0A000"),
            ("ALTER TABLE t DROP id", "0A000"),
            ("ALTER TABLE t DROP nope", "42703"),
            ("ALTER TABLE t ALTER id DROP NOT NULL", "42P16"),
            ("ALTER TABLE t ALTER a TYPE TEXT", "0A000"),
            ("ALTER TABLE one DROP a", "42P16"),
            ("ALTER TABLE one DROP _rowid", "42703"),
            ("ALTER TABLE nope ADD a INT", "42P01"),
            ("ALTER TABLE t", "42601"),
        ] {
            assert_eq!(sqlstate(db, sql), state, "{sql}");
        }
        run(
            db,
            "ALTER TABLE IF EXISTS nope ADD a INT; ALTER TABLE t DROP IF EXISTS nope; \
             ALTER TABLE t ADD COLUMN IF NOT EXISTS a INT",
        );
        assert_eq!(rows(db, "SELECT * FROM t"), ["1|2"]);
    });
}

#[test]
fn follows_transactions() {
    with_db(|db| {
        run(
            db,
            "CREATE TABLE t (id INT PRIMARY KEY); INSERT INTO t VALUES (1)",
        );
        let mut a = db.session();
        a.execute("BEGIN; ALTER TABLE t ADD b INT DEFAULT 5; ROLLBACK")
            .unwrap();
        assert_eq!(rows(db, "SELECT * FROM t"), ["1"]);

        // A row written meanwhile in the old layout must not slip through, in either order.
        a.execute("BEGIN; ALTER TABLE t ADD b INT DEFAULT 5")
            .unwrap();
        run(db, "INSERT INTO t VALUES (2)");
        assert_eq!(a.execute("COMMIT").unwrap_err().sqlstate(), "40001");

        a.execute("BEGIN; INSERT INTO t VALUES (3)").unwrap();
        run(db, "ALTER TABLE t ADD b INT DEFAULT 5");
        assert_eq!(a.execute("COMMIT").unwrap_err().sqlstate(), "40001");

        a.execute("BEGIN; INSERT INTO t VALUES (3, 3)").unwrap();
        run(db, "ALTER TABLE t RENAME TO u");
        assert_eq!(a.execute("COMMIT").unwrap_err().sqlstate(), "40001");
        assert_eq!(rows(db, "SELECT * FROM u ORDER BY id"), ["1|5", "2|5"]);
    });
}
