#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use sable_kv::EngineOptions;
use sable_sql::sql::parse_sql;
use sable_sql::{DataType, Database, QueryResult, Value};

fn with_db(test: impl FnOnce(&Database)) {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir: PathBuf = std::env::temp_dir().join(format!("sable_ins_{}_{id}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let db = Database::open(&dir, EngineOptions::default()).unwrap();
    db.execute(
        "CREATE TABLE src (id INT PRIMARY KEY, a TEXT, n INT);
         CREATE TABLE dst (id INT PRIMARY KEY, a TEXT DEFAULT 'none', x FLOAT);
         CREATE TABLE log (v INT);
         INSERT INTO src VALUES (1, 'p', 10), (2, 'q', 20), (3, NULL, 30);",
    )
    .unwrap();
    test(&db);
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Runs one statement and returns its tag and its rows as text, with `|` between columns.
fn run(db: &Database, sql: &str) -> (String, Vec<String>) {
    let mut results = db.execute(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    let (tag, rows) = match results.pop().unwrap() {
        QueryResult::Rows { rows, .. } => (String::new(), rows),
        QueryResult::Returning { tag, rows, .. } => (tag, rows),
        QueryResult::Command { tag, .. } => (tag, Vec::new()),
    };
    let text = |v: &Value| v.to_pg_text().unwrap_or_else(|| "NULL".into());
    let join = |r: &Vec<Value>| r.iter().map(text).collect::<Vec<_>>().join("|");
    (tag, rows.iter().map(join).collect())
}

fn sqlstate(db: &Database, sql: &str) -> &'static str {
    match db.execute(sql) {
        Ok(_) => panic!("no error: {sql}"),
        Err(e) => e.sqlstate(),
    }
}

#[test]
fn copies_rows_with_casts_and_defaults() {
    with_db(|db| {
        assert_eq!(
            run(
                db,
                "INSERT INTO dst (x, id) SELECT n, id FROM src WHERE id < 3"
            )
            .0,
            "INSERT 0 2"
        );
        assert_eq!(
            run(db, "SELECT * FROM dst ORDER BY id").1,
            ["1|none|10", "2|none|20"]
        );
        // Every form that a query can have.
        for sql in [
            "INSERT INTO log SELECT id FROM src",
            "INSERT INTO log (SELECT id FROM src)",
            "INSERT INTO log (v) (SELECT id FROM src ORDER BY id LIMIT 3)",
            "INSERT INTO log WITH w AS (SELECT id FROM src) SELECT id FROM w",
            "INSERT INTO log (WITH w AS (SELECT id FROM src) SELECT id FROM w)",
            "WITH w AS (SELECT id FROM src) INSERT INTO log SELECT id FROM w",
            "INSERT INTO log SELECT 1 UNION ALL SELECT 2 UNION ALL SELECT 3",
            "INSERT INTO log ((SELECT 1) UNION ALL SELECT 2) UNION ALL SELECT 3",
        ] {
            assert_eq!(run(db, sql).0, "INSERT 0 3", "{sql}");
        }
        assert_eq!(run(db, "SELECT count(*), sum(v) FROM log").1, ["24|48"]);
        assert_eq!(
            run(db, "INSERT INTO log SELECT id FROM src WHERE id > 9").0,
            "INSERT 0 0"
        );
    });
}

#[test]
fn can_read_the_table_it_writes_to() {
    with_db(|db| {
        run(db, "INSERT INTO log VALUES (1)");
        for expected in [2, 4, 8] {
            run(db, "INSERT INTO log SELECT v + 1 FROM log");
            let count = run(db, "SELECT count(*) FROM log").1;
            assert_eq!(count, [expected.to_string()]);
        }
        assert_eq!(
            run(
                db,
                "INSERT INTO src SELECT id + 3, a, n FROM src RETURNING id"
            )
            .1,
            ["4", "5", "6"]
        );
    });
}

#[test]
fn returning_and_on_conflict() {
    with_db(|db| {
        run(db, "INSERT INTO dst VALUES (2, 'old', 1)");
        let nothing = "INSERT INTO dst SELECT * FROM src ON CONFLICT DO NOTHING RETURNING id";
        assert_eq!(
            run(db, nothing),
            ("INSERT 0 2".into(), vec!["1".into(), "3".into()])
        );
        assert_eq!(
            run(
                db,
                "INSERT INTO dst AS d SELECT s.id, s.a, s.n FROM src s JOIN src t ON s.id = t.id \
                 ON CONFLICT (id) DO UPDATE SET x = d.x + excluded.x WHERE d.id > 1 RETURNING id, x"
            )
            .1,
            ["2|21", "3|60"]
        );
        // The query gives the same key twice.
        assert_eq!(
            sqlstate(
                db,
                "INSERT INTO dst SELECT 9, 'a', id FROM src ON CONFLICT (id) DO UPDATE SET x = 0"
            ),
            "21000"
        );
    });
}

#[test]
fn errors_write_nothing() {
    with_db(|db| {
        for (sql, state) in [
            ("INSERT INTO dst SELECT id, a, n, n FROM src", "42601"),
            (
                "INSERT INTO dst (id) SELECT id, a FROM src WHERE id > 9",
                "42601",
            ),
            ("INSERT INTO dst SELECT 1, a, n FROM src", "23505"),
            ("INSERT INTO dst (id) SELECT NULL FROM src", "23502"),
            ("INSERT INTO log SELECT a FROM src", "22P02"),
            ("INSERT INTO log SELECT v FROM nope", "42P01"),
            ("INSERT INTO log UPDATE", "42601"),
        ] {
            assert_eq!(sqlstate(db, sql), state, "{sql}");
        }
        assert_eq!(run(db, "SELECT count(*) FROM dst").1, ["0"]);
        assert_eq!(run(db, "SELECT count(*) FROM log").1, ["0"]);
    });
}

#[test]
fn parameters_take_the_type_of_their_column() {
    with_db(|db| {
        let sql = "INSERT INTO dst SELECT $1, $2, n FROM src WHERE id = $3 \
                   UNION ALL SELECT 8, $4, $5 RETURNING id, a, x";
        let stmt = parse_sql(sql).unwrap().pop().unwrap();
        let mut session = db.session();
        let types = [
            DataType::Int64,
            DataType::Text,
            DataType::Int64,
            DataType::Text,
            DataType::Int64,
        ];
        assert_eq!(session.param_types(&stmt, &[]).unwrap(), types);
        let params = [
            Value::Int64(7),
            Value::Text("s".into()),
            Value::Int64(2),
            Value::Text("t".into()),
            Value::Int64(5),
        ];
        let QueryResult::Returning { rows, .. } = session.execute_stmt(&stmt, &params).unwrap()
        else {
            panic!("no rows");
        };
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0][0], Value::Int64(7));
        assert_eq!(rows[1][2], Value::Float64(5.0));
    });
}

#[test]
fn trailing_columns_can_be_left_out() {
    with_db(|db| {
        db.execute("CREATE TABLE need (id INT, must INT NOT NULL, made INT NOT NULL DEFAULT 7)")
            .unwrap();
        for (sql, expected) in [
            (
                "INSERT INTO dst VALUES (1), (2) RETURNING *",
                &["1|none|NULL", "2|none|NULL"][..],
            ),
            ("INSERT INTO dst VALUES (3, 'x') RETURNING *", &["3|x|NULL"]),
            (
                "INSERT INTO dst SELECT id + 10 FROM src WHERE id < 2 RETURNING *",
                &["11|none|NULL"],
            ),
            (
                "INSERT INTO dst SELECT id + 20, a FROM src WHERE id < 2 RETURNING *",
                &["21|p|NULL"],
            ),
            ("INSERT INTO need VALUES (1, 2) RETURNING *", &["1|2|7"]),
        ] {
            assert_eq!(run(db, sql).1, expected, "{sql}");
        }
        for (sql, state) in [
            ("INSERT INTO need VALUES (1)", "23502"),
            ("INSERT INTO need SELECT id FROM src", "23502"),
            ("INSERT INTO dst VALUES (4, 'x', 1, 2)", "42601"),
            ("INSERT INTO dst VALUES (4), (5, 'x')", "42601"),
            ("INSERT INTO dst (id, a) VALUES (4)", "42601"),
            ("INSERT INTO dst (id) VALUES (4, 'x')", "42601"),
        ] {
            assert_eq!(sqlstate(db, sql), state, "{sql}");
        }
        assert_eq!(run(db, "SELECT count(*) FROM dst").1, ["5"]);
    });
}

#[test]
fn a_column_can_be_set_only_once() {
    with_db(|db| {
        // PostgreSQL uses different codes for column lists and assignments.
        for (sql, state) in [
            ("INSERT INTO dst (id, id) VALUES (1, 2)", "42701"),
            (
                "INSERT INTO dst (id, a, ID) SELECT id, a, n FROM src",
                "42701",
            ),
            ("UPDATE src SET n = 1, a = 'x', N = 2", "42601"),
            ("UPDATE src SET n = 1, n = 2 WHERE id = 99", "42601"),
            (
                "INSERT INTO src VALUES (1) ON CONFLICT (id) DO UPDATE SET n = 1, n = 2",
                "42601",
            ),
        ] {
            assert_eq!(sqlstate(db, sql), state, "{sql}");
        }
        assert_eq!(run(db, "SELECT sum(n) FROM src").1, ["60"]);
    });
}
