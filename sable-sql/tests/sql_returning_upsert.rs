#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use sable_kv::EngineOptions;
use sable_sql::{DataType, Database, QueryResult, SqlError, Value};

fn with_db(test: impl FnOnce(&Database)) {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir: PathBuf =
        std::env::temp_dir().join(format!("sable_upsert_{}_{id}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let db = Database::open(&dir, EngineOptions::default()).unwrap();
    test(&db);
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Runs one statement and returns its rows as text, with `|` between columns.
fn rows(db: &Database, sql: &str) -> Vec<String> {
    match db.execute(sql).unwrap().pop().unwrap() {
        QueryResult::Rows { rows, .. } | QueryResult::Returning { rows, .. } => rows
            .iter()
            .map(|r| {
                let fields: Vec<_> = r
                    .iter()
                    .map(|v| v.to_pg_text().unwrap_or_else(|| "NULL".into()))
                    .collect();
                fields.join("|")
            })
            .collect(),
        QueryResult::Command { tag, .. } => panic!("no rows: {tag}"),
    }
}

fn tag(db: &Database, sql: &str) -> String {
    match db.execute(sql).unwrap().pop().unwrap() {
        QueryResult::Command { tag, .. } | QueryResult::Returning { tag, .. } => tag,
        QueryResult::Rows { .. } => panic!("unexpected rows"),
    }
}

fn sqlstate(db: &Database, sql: &str) -> &'static str {
    db.execute(sql).unwrap_err().sqlstate()
}

#[test]
fn returning_gives_the_changed_rows() {
    with_db(|db| {
        db.execute("CREATE TABLE t (id INT PRIMARY KEY, name TEXT DEFAULT 'none', n INT)")
            .unwrap();
        assert_eq!(
            rows(
                db,
                "INSERT INTO t (id, n) VALUES (1, 10), (2, 20) RETURNING *"
            ),
            ["1|none|10", "2|none|20"]
        );
        // New values for UPDATE, old ones for DELETE.
        assert_eq!(
            rows(
                db,
                "UPDATE t AS x SET n = n + 1, id = id + 10 RETURNING x.id, n * 2 AS double"
            ),
            ["11|22", "12|42"]
        );
        assert_eq!(
            rows(db, "UPDATE t SET n = 0 WHERE id = 99 RETURNING id").len(),
            0
        );
        assert_eq!(
            tag(db, "DELETE FROM t WHERE id = 11 RETURNING id"),
            "DELETE 1"
        );
        assert_eq!(rows(db, "DELETE FROM t RETURNING n, name"), ["21|none"]);
        assert_eq!(tag(db, "DELETE FROM t"), "DELETE 0");

        // A failing RETURNING undoes the statement.
        assert_eq!(
            sqlstate(db, "INSERT INTO t (id) VALUES (3) RETURNING 1 / 0"),
            "22012"
        );
        assert_eq!(
            sqlstate(db, "INSERT INTO t (id) VALUES (3) RETURNING nope"),
            "42703"
        );
        assert_eq!(
            sqlstate(db, "INSERT INTO t (id) VALUES (3) RETURNING COUNT(*)"),
            "42601"
        );
        assert!(rows(db, "SELECT * FROM t").is_empty());

        // The hidden row id stays hidden, and the word is still usable as a name.
        db.execute("CREATE TABLE returning (returning TEXT)")
            .unwrap();
        assert_eq!(
            rows(db, "INSERT INTO returning VALUES ('a') RETURNING *"),
            ["a"]
        );
        assert_eq!(rows(db, "SELECT returning FROM returning"), ["a"]);
    });
}

#[test]
fn returning_is_described() {
    with_db(|db| {
        db.execute("CREATE TABLE t (id INT PRIMARY KEY, name TEXT)")
            .unwrap();
        let mut session = db.session();
        let describe = |session: &mut sable_sql::Session, sql: &str| {
            let stmt = sable_sql::sql::parse_sql(sql).unwrap().remove(0);
            let types = session.param_types(&stmt, &[]).unwrap();
            let cols = session.describe_stmt(&stmt).unwrap();
            let cols = cols.map(|c| {
                c.into_iter()
                    .map(|c| (c.name, c.data_type))
                    .collect::<Vec<_>>()
            });
            (types, cols)
        };
        assert_eq!(
            describe(
                &mut session,
                "INSERT INTO t AS x VALUES ($1, $2) ON CONFLICT (id) DO UPDATE \
                 SET name = $3 WHERE x.id > $4 RETURNING id, name AS n"
            ),
            (
                vec![
                    DataType::Int64,
                    DataType::Text,
                    DataType::Text,
                    DataType::Int64
                ],
                Some(vec![
                    ("id".into(), DataType::Int64),
                    ("n".into(), DataType::Text)
                ])
            )
        );
        assert_eq!(describe(&mut session, "DELETE FROM t").1, None);
        assert_eq!(rows(db, "SELECT * FROM t").len(), 0);
    });
}

#[test]
fn on_conflict_do_nothing() {
    with_db(|db| {
        db.execute(
            "CREATE TABLE t (id INT PRIMARY KEY, email TEXT UNIQUE, n INT);
             INSERT INTO t VALUES (1, 'a', 1)",
        )
        .unwrap();
        // Conflicts with the primary key, the unique column, and an earlier row of the same
        // statement. Only inserted rows are counted and returned.
        assert_eq!(
            rows(
                db,
                "INSERT INTO t VALUES (1, 'x', 0), (2, 'a', 0), (3, 'c', 3), (3, 'd', 4) \
                 ON CONFLICT DO NOTHING RETURNING id, n"
            ),
            ["3|3"]
        );
        // Another key than the named one is still an error.
        let sql = "INSERT INTO t VALUES (2, 'a', 0) ON CONFLICT (id) DO NOTHING";
        assert_eq!(sqlstate(db, sql), "23505");
        assert_eq!(tag(db, &sql.replace("(id)", "(email)")), "INSERT 0 0");
        // NULLs never conflict.
        let sql = "INSERT INTO t VALUES (4, NULL, 0), (5, NULL, 0) ON CONFLICT (email) DO NOTHING";
        assert_eq!(tag(db, sql), "INSERT 0 2");
        // NOT NULL is checked first.
        let sql = "INSERT INTO t VALUES (NULL, 'a', 0) ON CONFLICT DO NOTHING";
        assert_eq!(sqlstate(db, sql), "23502");
        assert_eq!(rows(db, "SELECT COUNT(*) FROM t"), ["4"]);
    });
}

#[test]
fn on_conflict_do_update() {
    with_db(|db| {
        db.execute(
            "CREATE TABLE t (id INT PRIMARY KEY, email TEXT, n INT NOT NULL);
             CREATE UNIQUE INDEX by_email ON t (email);
             CREATE INDEX by_n ON t (n);
             INSERT INTO t VALUES (1, 'a', 1), (2, 'b', 2)",
        )
        .unwrap();
        assert_eq!(
            rows(
                db,
                "INSERT INTO t VALUES (1, 'z', 10), (3, 'c', 3) ON CONFLICT (id) \
                 DO UPDATE SET n = t.n + excluded.n, email = excluded.email RETURNING *"
            ),
            ["1|z|11", "3|c|3"]
        );
        // The indexes follow: the old value is free, the new one is taken and found.
        assert_eq!(rows(db, "SELECT id FROM t WHERE n = 11"), ["1"]);
        assert_eq!(rows(db, "SELECT id FROM t WHERE email = 'a'").len(), 0);
        assert_eq!(sqlstate(db, "INSERT INTO t VALUES (9, 'z', 0)"), "23505");

        // By unique index, by constraint name, and moving the primary key.
        let sql =
            "INSERT INTO t VALUES (7, 'b', 0) ON CONFLICT (email) DO UPDATE SET id = excluded.id";
        assert_eq!(tag(db, sql), "INSERT 0 1");
        let sql = "INSERT INTO t VALUES (7, 'q', 5) ON CONFLICT ON CONSTRAINT t_pkey \
                   DO UPDATE SET n = excluded.n WHERE t.n < 5 RETURNING n";
        assert_eq!(rows(db, sql), ["5"]);
        // The condition is false now: the row is neither changed nor returned.
        assert_eq!(rows(db, sql).len(), 0);
        assert_eq!(
            rows(db, "SELECT * FROM t ORDER BY id"),
            ["1|z|11", "3|c|3", "7|b|5"]
        );

        for (sql, state) in [
            // The same row twice in one statement.
            (
                "VALUES (8, 'h', 0), (8, 'i', 0) ON CONFLICT (id) DO UPDATE SET n = 1",
                "21000",
            ),
            (
                "VALUES (1, 'h', 0), (1, 'i', 0) ON CONFLICT (id) DO UPDATE SET n = 1",
                "21000",
            ),
            // The update itself breaks a constraint.
            (
                "VALUES (1, 'h', 0) ON CONFLICT (id) DO UPDATE SET email = 'c'",
                "23505",
            ),
            (
                "VALUES (1, 'h', 0) ON CONFLICT (id) DO UPDATE SET id = 3",
                "23505",
            ),
            (
                "VALUES (1, 'h', 0) ON CONFLICT (id) DO UPDATE SET n = NULL",
                "23502",
            ),
            ("VALUES (1, 'h', 0) ON CONFLICT (n) DO NOTHING", "42P10"),
            (
                "VALUES (1, 'h', 0) ON CONFLICT (id, email) DO NOTHING",
                "42P10",
            ),
            ("VALUES (1, 'h', 0) ON CONFLICT (nope) DO NOTHING", "42703"),
            (
                "VALUES (1, 'h', 0) ON CONFLICT ON CONSTRAINT nope DO NOTHING",
                "42704",
            ),
            (
                "VALUES (1, 'h', 0) ON CONFLICT (id) DO UPDATE SET n = n + 1",
                "42702",
            ),
            (
                "VALUES (1, 'h', 0) ON CONFLICT DO UPDATE SET n = 1",
                "42601",
            ),
        ] {
            assert_eq!(
                sqlstate(db, &format!("INSERT INTO t {sql}")),
                state,
                "{sql}"
            );
        }
        assert_eq!(rows(db, "SELECT COUNT(*) FROM t"), ["3"]);
    });
}

#[test]
fn on_conflict_without_a_primary_key_and_under_concurrency() {
    with_db(|db| {
        db.execute("CREATE TABLE t (k TEXT UNIQUE, n INT); INSERT INTO t VALUES ('a', 1)")
            .unwrap();
        let upsert = "INSERT INTO t AS old VALUES ('a', 1), ('b', 1) ON CONFLICT (k) \
                      DO UPDATE SET n = old.n + excluded.n RETURNING k, n";
        assert_eq!(rows(db, upsert), ["a|2", "b|1"]);

        // Two transactions that update the same row: the second must not lose the first.
        let (mut a, mut b) = (db.session(), db.session());
        a.execute("BEGIN").unwrap();
        b.execute("BEGIN").unwrap();
        a.execute(upsert).unwrap();
        b.execute(upsert).unwrap();
        a.execute("COMMIT").unwrap();
        assert!(matches!(
            b.execute("COMMIT"),
            Err(SqlError::SerializationConflict(_))
        ));
        assert_eq!(rows(db, "SELECT * FROM t ORDER BY k"), ["a|3", "b|2"]);
        assert_eq!(
            db.execute("SELECT n FROM t WHERE k = 'a'").unwrap()[0],
            QueryResult::Rows {
                columns: match &db.execute("SELECT n FROM t").unwrap()[0] {
                    QueryResult::Rows { columns, .. } => columns.clone(),
                    _ => panic!("no rows"),
                },
                rows: vec![vec![Value::Int64(3)]],
            }
        );
    });
}
