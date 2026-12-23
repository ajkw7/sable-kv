//! Queries that need more memory than `work_mem` go on with temporary files. Their results have
//! to be the same as in memory, including the order of the rows.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod common;

use std::path::Path;
use std::thread;
use std::time::Duration;

use common::{open, text, with_db, with_dir};
use sable_sql::{Database, Session};

/// The least that can be set.
const SMALL: &str = "64kB";
const LARGE: &str = "1TB";

fn run(session: &mut Session, sql: &str) -> Vec<String> {
    match session.execute(sql) {
        Ok(mut results) => match results.pop().unwrap() {
            sable_sql::QueryResult::Command { .. } => Vec::new(),
            rows => text(rows),
        },
        Err(e) => panic!("{sql}: {e}"),
    }
}

/// Tables with NULL, duplicates, numbers of two types, long and short text, dates and arrays.
fn fill(db: &Database) {
    let mut session = db.session();
    for sql in [
        "CREATE TABLE a (id INT PRIMARY KEY, k INT, f FLOAT, s TEXT, d DATE, l INT[])",
        "CREATE TABLE b (id INT PRIMARY KEY, k INT, f FLOAT, s TEXT)",
        "CREATE TABLE one (id INT PRIMARY KEY, k INT)",
        "INSERT INTO a SELECT i,
             CASE WHEN i % 11 = 0 THEN NULL ELSE i * 7919 % 1500 END,
             CASE WHEN i % 13 = 0 THEN NULL ELSE (i * 31 % 700) / 7.0 END,
             CASE WHEN i % 17 = 0 THEN NULL WHEN i % 5 = 0 THEN 'Zoë' ELSE 'text ' || i * 13 % 900 END,
             DATE '2024-01-01' + i % 400,
             CASE WHEN i % 19 = 0 THEN NULL ELSE ARRAY[i % 40, NULL, i % 3] END
         FROM generate_series(1, 5000) i",
        "INSERT INTO b SELECT i,
             CASE WHEN i % 7 = 0 THEN NULL ELSE i * 104729 % 2500 END,
             (i % 900)::FLOAT,
             CASE WHEN i % 9 = 0 THEN NULL ELSE 'text ' || i % 1200 END
         FROM generate_series(1, 4000) i",
        "INSERT INTO one SELECT i, 1 FROM generate_series(1, 600) i",
    ] {
        run(&mut session, sql);
    }
}

/// Returns the last line of `EXPLAIN ANALYZE`.
fn explain(session: &mut Session, sql: &str) -> String {
    let lines = run(session, &format!("EXPLAIN ANALYZE {sql}"));
    lines.last().unwrap().clone()
}

fn check_same(db: &Database, queries: &[&str]) {
    let mut session = db.session();
    for sql in queries {
        run(&mut session, &format!("SET work_mem = '{LARGE}'"));
        let expected = run(&mut session, sql);
        assert!(expected.len() > 1, "{sql}: {expected:?}");
        for size in [SMALL, "200kB"] {
            run(&mut session, &format!("SET work_mem = '{size}'"));
            let found = run(&mut session, sql);
            assert_eq!(found.len(), expected.len(), "{sql}");
            for (number, (found, expected)) in found.iter().zip(&expected).enumerate() {
                assert_eq!(found, expected, "{sql}: row {number} with {size}");
            }
            if size == SMALL {
                let last = explain(&mut session, sql);
                assert!(last.starts_with("Temporary files: "), "{sql}: {last}");
            }
        }
    }
}

#[test]
fn sorting() {
    with_db(|db| {
        fill(db);
        check_same(
            db,
            &[
                "SELECT * FROM a ORDER BY k",
                "SELECT id, s FROM a ORDER BY s DESC, k",
                "SELECT id FROM a ORDER BY k NULLS FIRST, f DESC NULLS LAST",
                "SELECT id, l FROM a ORDER BY l, d DESC",
                "SELECT s FROM a ORDER BY length(s), k + id",
                "SELECT id FROM a ORDER BY s LIMIT 3000 OFFSET 500",
                "SELECT k FROM a UNION ALL SELECT f FROM b ORDER BY 1",
                "SELECT id FROM (SELECT * FROM a ORDER BY s LIMIT 2000) x ORDER BY k, id DESC",
            ],
        );
        let last = explain(&mut db.session(), "SELECT * FROM a ORDER BY k");
        assert!(last.starts_with("Execution"), "{last}");
        // Few rows of a large table need no file, whatever order they have.
        let mut session = db.session();
        run(&mut session, "SET work_mem = '64kB'");
        for (sql, expected) in [
            (
                "SELECT id FROM a ORDER BY id DESC LIMIT 2 OFFSET 1",
                ["4999", "4998"],
            ),
            ("SELECT id FROM a ORDER BY id LIMIT 2", ["1", "2"]),
            (
                "SELECT id FROM a ORDER BY k NULLS FIRST, id LIMIT 2",
                ["11", "22"],
            ),
        ] {
            assert_eq!(run(&mut session, sql), expected);
            assert!(explain(&mut session, sql).starts_with("Execution"), "{sql}");
        }
        assert!(run(&mut session, "SELECT id FROM a ORDER BY k LIMIT 0").is_empty());
    });
}

#[test]
fn joins() {
    with_db(|db| {
        fill(db);
        let mut queries = Vec::new();
        for kind in ["JOIN", "LEFT JOIN", "RIGHT JOIN", "FULL JOIN"] {
            for on in [
                "a.k = b.k",
                "a.k = b.k AND a.s < b.s",
                // An integer and a float.
                "a.k = b.f",
                "a.s = b.s AND a.k % 3 = b.k % 3",
                "a.id = b.id AND a.k > 700",
            ] {
                queries.push(format!(
                    "SELECT a.id, b.id, a.s, b.k FROM a {kind} b ON {on}"
                ));
            }
            // All rows have the same key.
            queries.push(format!(
                "SELECT x.id, y.id FROM one x {kind} one y ON x.k = y.k AND x.id + y.id = 700"
            ));
            // Without a key.
            queries.push(format!(
                "SELECT x.id, y.id FROM one x {kind} one y ON x.id > y.id + 590"
            ));
            // One side is empty.
            queries.push(format!(
                "SELECT x.id, y.id FROM one x {kind} (SELECT * FROM one WHERE id < 0) y ON x.k = y.k
                 UNION ALL SELECT id, k FROM a WHERE id < 5 UNION SELECT id, id FROM b"
            ));
        }
        queries.push(
            "SELECT a.id, b.id, c.id FROM a JOIN b ON a.k = b.k LEFT JOIN a c ON c.s = b.s \
             ORDER BY a.f, b.s"
                .into(),
        );
        let queries: Vec<_> = queries.iter().map(String::as_str).collect();
        check_same(db, &queries);
    });
}

#[test]
fn groups_and_distinct_rows() {
    with_db(|db| {
        fill(db);
        check_same(
            db,
            &[
                "SELECT k, count(*), sum(f), avg(f), min(s), max(s), min(d) FROM a GROUP BY k",
                "SELECT s, k, count(k) FROM a GROUP BY s, k HAVING count(*) > 0",
                "SELECT l, max(l), min(l) FROM a GROUP BY l, id",
                "SELECT id FROM a GROUP BY id",
                "SELECT k, count(DISTINCT s), sum(DISTINCT f), count(DISTINCT f), count(*) \
                 FROM a GROUP BY k",
                "SELECT k % 3, count(DISTINCT s), sum(DISTINCT f), min(DISTINCT id), avg(id) \
                 FROM a GROUP BY k % 3",
                "SELECT k, array_agg(s ORDER BY f DESC, id), array_agg(id), array_agg(DISTINCT s) \
                 FROM a GROUP BY k",
                "SELECT id % 2, array_agg(k ORDER BY s NULLS FIRST), array_agg(DISTINCT k), \
                 string_agg(s, ',' ORDER BY id DESC) FROM a GROUP BY id % 2",
                "SELECT d, bool_and(k > 5), bool_or(k > 1400), array_agg(l) FROM a \
                 WHERE l IS NOT NULL GROUP BY d, id",
                "SELECT DISTINCT k, s FROM a",
                "SELECT DISTINCT * FROM (SELECT k, l FROM a UNION ALL SELECT k, l FROM a) x",
                "SELECT k FROM a UNION SELECT f FROM b UNION SELECT id FROM b",
                "SELECT DISTINCT s FROM (SELECT s || k AS s, k FROM a) x ORDER BY s DESC",
                "SELECT id, (SELECT count(DISTINCT b.id) FROM b WHERE b.k > a.k) FROM a \
                 WHERE id < 4 UNION ALL SELECT DISTINCT id, k FROM a",
            ],
        );
        // One group, and none.
        let mut session = db.session();
        for size in [LARGE, SMALL] {
            run(&mut session, &format!("SET work_mem = '{size}'"));
            for (sql, expected) in [
                (
                    "SELECT count(DISTINCT id), count(DISTINCT k % 2), sum(DISTINCT id) FROM a",
                    "5000|2|12502500",
                ),
                (
                    "SELECT cardinality(array_agg(id)), min(s) FROM a",
                    "5000|Zoë",
                ),
                (
                    "SELECT count(DISTINCT id), sum(id), array_agg(id) FROM a WHERE id < 0",
                    "0|?|?",
                ),
                (
                    "SELECT count(*) FROM (SELECT DISTINCT id, k FROM a WHERE id < 0) x",
                    "0",
                ),
            ] {
                assert_eq!(run(&mut session, sql), [expected], "{sql}");
            }
            assert!(run(&mut session, "SELECT k FROM a WHERE id < 0 GROUP BY k").is_empty());
        }
    });
}

#[test]
fn recursive_queries() {
    with_db(|db| {
        fill(db);
        check_same(
            db,
            &[
                "WITH RECURSIVE r (n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 3000) \
                 SELECT n FROM r ORDER BY n DESC",
                // Large rounds, with rows from the round before and from all others.
                "WITH RECURSIVE r (n, t) AS (SELECT id, 'x' || id FROM b \
                 UNION SELECT (n * 3 + 1) % 9001, 'x' || (n * 3 + 1) % 9001 FROM r) SELECT * FROM r",
                "WITH RECURSIVE r (n, depth) AS (SELECT id, 0 FROM one \
                 UNION ALL SELECT n + 1, depth + 1 FROM r WHERE depth < 4) SELECT * FROM r",
                "WITH RECURSIVE r (n) AS (SELECT 1 UNION SELECT b.id FROM r JOIN one b ON b.id % 60 = r.n % 60 \
                 OR b.id = r.n + 1) SELECT x.n, y.n FROM r x JOIN r y ON x.n = y.n + 1",
            ],
        );
        // It still ends when enough rows are there.
        let mut session = db.session();
        run(&mut session, "SET work_mem = '64kB'");
        let sql = "WITH RECURSIVE r (n) AS (SELECT 1 UNION SELECT n + 1 FROM r) SELECT n FROM r LIMIT 5000";
        assert_eq!(run(&mut session, sql).len(), 5000);
    });
}

#[test]
fn other_statements_use_it_too() {
    with_db(|db| {
        fill(db);
        let mut session = db.session();
        run(&mut session, "SET work_mem = '64kB'");
        for sql in [
            "CREATE TABLE c (id INT PRIMARY KEY, n INT)",
            "INSERT INTO c SELECT DISTINCT a.id, count(*) FROM a JOIN b ON a.s = b.s GROUP BY a.id",
            "UPDATE c SET n = (SELECT count(DISTINCT s) FROM b) WHERE id < 10",
            "BEGIN",
            "DECLARE x SCROLL CURSOR FOR SELECT id FROM a ORDER BY s, id",
        ] {
            run(&mut session, sql);
        }
        let expected = run(
            &mut session,
            "SELECT id FROM a ORDER BY s, id LIMIT 1 OFFSET 4000",
        );
        assert_eq!(run(&mut session, "FETCH ABSOLUTE 4001 FROM x"), expected);
        run(&mut session, "COMMIT");
        assert_eq!(
            run(&mut session, "SELECT max(n) FROM c WHERE id < 10"),
            ["1200"]
        );
    });
}

fn temporary_files(dir: &Path) -> Vec<String> {
    let entries = std::fs::read_dir(dir).unwrap();
    let names = entries.map(|e| e.unwrap().file_name().into_string().unwrap());
    names.filter(|name| name.ends_with(".tmp")).collect()
}

#[test]
fn no_file_stays() {
    with_dir(|dir| {
        let db = open(dir);
        fill(&db);
        let mut session = db.session();
        run(&mut session, "SET work_mem = '64kB'");
        for (sql, state) in [
            // The last row fails, after the others have been written.
            ("SELECT 1 / (5000 - id) FROM a ORDER BY s", "22012"),
            (
                "SELECT k, sum(1 / (5000 - id)) FROM a GROUP BY k, id",
                "22012",
            ),
            ("SELECT DISTINCT id, 1 / (5000 - id) FROM a", "22012"),
            (
                "SELECT * FROM a FULL JOIN b ON a.s = b.s AND 1 / (3999 - b.id) >= 0",
                "22012",
            ),
        ] {
            assert_eq!(session.execute(sql).unwrap_err().sqlstate(), state, "{sql}");
            assert!(temporary_files(dir).is_empty(), "{sql}");
        }
        // A result that is not read to its end.
        run(
            &mut session,
            "SELECT id FROM a WHERE EXISTS (SELECT 1 FROM a x JOIN b ON x.k = b.k) LIMIT 1",
        );
        assert!(temporary_files(dir).is_empty());

        // Cancelled while it runs. Every row of the join is a new group.
        let cancel = session.cancel_handle();
        let query = thread::spawn(move || {
            let sql = "SELECT x.id, y.id, count(*) FROM a x, a y GROUP BY x.id, y.id ORDER BY 1";
            let state = session.execute(sql).unwrap_err().sqlstate();
            (state, session)
        });
        while temporary_files(dir).is_empty() && !query.is_finished() {
            if cfg!(not(windows)) {
                // There, the files have no names.
                thread::sleep(Duration::from_millis(300));
                break;
            }
            thread::yield_now();
        }
        while !query.is_finished() {
            cancel.cancel();
            thread::sleep(Duration::from_millis(5));
        }
        let (state, mut session) = query.join().unwrap();
        assert_eq!(state, "57014");
        assert!(temporary_files(dir).is_empty());
        assert_eq!(run(&mut session, "SELECT count(*) FROM a"), ["5000"]);
        drop((session, db));

        // Left by a crash of the machine.
        std::fs::write(dir.join("cursor-123.tmp"), "x").unwrap();
        drop(open(dir));
        assert!(temporary_files(dir).is_empty());
    });
}

#[test]
fn work_mem_is_a_setting() {
    with_db(|db| {
        let mut session = db.session();
        let mut check = |sql: &str, expected: &str| {
            if !sql.is_empty() {
                run(&mut session, sql);
            }
            assert_eq!(run(&mut session, "SHOW work_mem"), [expected], "{sql}");
            let query = "SELECT current_setting('work_mem'), setting FROM pg_settings WHERE name = 'work_mem'";
            assert_eq!(
                run(&mut session, query),
                [format!("{expected}|{expected}")],
                "{sql}"
            );
        };
        check("", "4MB");
        check("SET work_mem = '64MB'", "64MB");
        check("SET work_mem TO 2048", "2MB");
        check("SET work_mem = DEFAULT", "4MB");
        check("SET SESSION work_mem = '100kB'", "100kB");
        check("RESET work_mem", "4MB");
        check("SET work_mem = '1GB'", "1GB");
        check("RESET default_transaction_read_only", "1GB");
        check("RESET ALL", "4MB");
        check("SET work_mem = '1GB'", "1GB");
        check("DISCARD ALL", "4MB");

        // A rollback takes it back, and LOCAL ends with the transaction.
        check("BEGIN", "4MB");
        check("SET work_mem = '8MB'", "8MB");
        check("ROLLBACK", "4MB");
        check("SET LOCAL work_mem = '8MB'", "4MB");
        check("BEGIN", "4MB");
        check("SET LOCAL work_mem = '8MB'", "8MB");
        check("SET default_transaction_read_only = off", "8MB");
        check("SET LOCAL work_mem = DEFAULT", "4MB");
        check("SET LOCAL work_mem = '8MB'", "8MB");
        check("SET work_mem = '16MB'", "16MB");
        check("SET LOCAL work_mem = '8MB'", "8MB");
        check("COMMIT", "16MB");

        for sql in [
            "SET work_mem = 'much'",
            "SET work_mem = 63",
            "SET work_mem = '3TB'",
            "SET LOCAL work_mem = '1XB'",
        ] {
            assert_eq!(
                session.execute(sql).unwrap_err().sqlstate(),
                "22023",
                "{sql}"
            );
        }
        let error = session.execute("SELECT set_config('work_mem', '8MB', false)");
        assert_eq!(error.unwrap_err().sqlstate(), "0A000");

        let mut other = db.clone().with_work_mem(1).session();
        assert_eq!(run(&mut other, "SHOW work_mem"), ["64kB"]);
        run(&mut other, "SET work_mem = '1MB'; RESET work_mem");
        assert_eq!(run(&mut other, "SHOW work_mem"), ["64kB"]);
    });
}
