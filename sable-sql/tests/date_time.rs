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

fn with_db(test: impl FnOnce(&Database, &PathBuf)) {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir: PathBuf = std::env::temp_dir().join(format!("sable_dt_{}_{id}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let db = Database::open(&dir, EngineOptions::default()).unwrap();
    test(&db, &dir);
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Runs one statement and returns its rows as text, with `|` between columns.
fn rows(db: &Database, sql: &str) -> Vec<String> {
    let mut results = db.execute(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    match results.pop().unwrap() {
        QueryResult::Rows { rows, .. } | QueryResult::Returning { rows, .. } => rows
            .iter()
            .map(|r| {
                let text = |v: &Value| v.to_pg_text().unwrap_or_else(|| "NULL".into());
                r.iter().map(text).collect::<Vec<_>>().join("|")
            })
            .collect(),
        QueryResult::Command { .. } => Vec::new(),
    }
}

fn check(db: &Database, cases: &[(&str, &str)]) {
    for (expr, expected) in cases {
        assert_eq!(rows(db, &format!("SELECT {expr}")), [*expected], "{expr}");
    }
}

fn check_errors(db: &Database, cases: &[(&str, &str)]) {
    for (sql, state) in cases {
        match db.execute(sql) {
            Ok(_) => panic!("no error: {sql}"),
            Err(e) => assert_eq!(e.sqlstate(), *state, "{sql}: {e}"),
        }
    }
}

#[test]
fn literals_and_casts() {
    with_db(|db, _| {
        check(
            db,
            &[
                ("DATE '2024-02-29'", "2024-02-29"),
                ("'0001-01-01'::date", "0001-01-01"),
                ("CAST('9999-12-31' AS DATE)", "9999-12-31"),
                ("TIME '04:05'", "04:05:00"),
                ("TIME '24:00:00'", "24:00:00"),
                ("TIME(3) WITHOUT TIME ZONE '04:05:06.120'", "04:05:06.12"),
                (
                    "TIMESTAMP '2024-01-31T23:59:59.000001'",
                    "2024-01-31 23:59:59.000001",
                ),
                ("TIMESTAMP '1969-12-31 23:59:59.5'", "1969-12-31 23:59:59.5"),
                ("TIMESTAMP '2024-01-31'", "2024-01-31 00:00:00"),
                // Without a zone, the offset does not count.
                ("TIMESTAMP '2024-01-31 10:00+05'", "2024-01-31 10:00:00"),
                (
                    "TIMESTAMPTZ '2024-01-31 01:00:00+05:30'",
                    "2024-01-30 19:30:00+00",
                ),
                (
                    "TIMESTAMP WITH TIME ZONE '2024-01-31 01:00 -0800'",
                    "2024-01-31 09:00:00+00",
                ),
                (
                    "TIMESTAMPTZ '2024-01-31 01:00:00Z'",
                    "2024-01-31 01:00:00+00",
                ),
                (
                    "TIMESTAMPTZ '2024-01-31 01:00:00 UTC'",
                    "2024-01-31 01:00:00+00",
                ),
                ("'2024-01-31 10:20:30'::timestamp::date", "2024-01-31"),
                ("'2024-01-31 10:20:30'::timestamp::time", "10:20:30"),
                ("DATE '2024-01-31'::timestamptz", "2024-01-31 00:00:00+00"),
                ("DATE '2024-01-31'::text || '!'", "2024-01-31!"),
                (
                    "INTERVAL '1 year 2 months -3 days 04:05:06.7'",
                    "1 year 2 mons -3 days +04:05:06.7",
                ),
                ("INTERVAL '3' DAY", "3 days"),
                ("INTERVAL '90 minutes ago'", "-01:30:00"),
                ("INTERVAL '0'", "00:00:00"),
                ("NULL::date IS NULL", "t"),
            ],
        );
        check_errors(
            db,
            &[
                ("SELECT DATE '2023-02-29'", "22008"),
                ("SELECT DATE '2024-13-01'", "22008"),
                ("SELECT TIME '25:00'", "22008"),
                ("SELECT DATE 'yesterday-ish'", "22007"),
                ("SELECT DATE ''", "22007"),
                ("SELECT TIMESTAMP '2024-01-01 10:00:00 x y'", "22007"),
                (
                    "SELECT TIMESTAMPTZ '2024-01-01 10:00 Europe/Paris'",
                    "22007",
                ),
                ("SELECT INTERVAL '1 lightyear'", "22007"),
                ("SELECT TIME WITH TIME ZONE '10:00'", "0A000"),
                ("SELECT 5::date", "42804"),
                ("CREATE TABLE x (i INTERVAL)", "0A000"),
                ("CREATE TABLE x (i TIMETZ)", "0A000"),
            ],
        );
    });
}

#[test]
fn arithmetic_and_extract() {
    with_db(|db, _| {
        check(
            db,
            &[
                ("DATE '2024-02-28' + 2", "2024-03-01"),
                ("1 + DATE '2023-12-31'", "2024-01-01"),
                ("DATE '2024-03-01' - DATE '2024-02-01'", "29"),
                ("DATE '2024-03-01' - '2024-02-01'", "29"),
                ("DATE '2024-03-01' - 1", "2024-02-29"),
                (
                    "DATE '2024-01-31' + INTERVAL '1 month'",
                    "2024-02-29 00:00:00",
                ),
                ("DATE '2024-01-31' + TIME '10:30'", "2024-01-31 10:30:00"),
                (
                    "TIMESTAMP '2024-03-31 12:00' - INTERVAL '1 month'",
                    "2024-02-29 12:00:00",
                ),
                (
                    "TIMESTAMP '2024-01-01 00:00' + '1 day 2 hours'",
                    "2024-01-02 02:00:00",
                ),
                (
                    "TIMESTAMPTZ '2024-01-02 00:00Z' - TIMESTAMPTZ '2024-01-01 01:30Z'",
                    "22:30:00",
                ),
                (
                    "TIMESTAMP '2024-01-01 00:00' - TIMESTAMP '2024-01-03 01:00'",
                    "-2 days -01:00:00",
                ),
                ("TIME '23:00' + INTERVAL '2 hours'", "01:00:00"),
                ("TIME '10:00' - TIME '12:30'", "-02:30:00"),
                ("INTERVAL '1 day' * 3", "3 days"),
                ("-INTERVAL '1 day'", "-1 days"),
                ("INTERVAL '1 month' = INTERVAL '30 days'", "t"),
                ("DATE '2024-01-01' + NULL IS NULL", "t"),
                ("EXTRACT(YEAR FROM DATE '2024-02-29')", "2024"),
                ("EXTRACT(doy FROM DATE '2024-12-31')", "366"),
                ("EXTRACT(dow FROM DATE '2024-12-29')", "0"),
                ("EXTRACT(isodow FROM DATE '2024-12-29')", "7"),
                // This Monday is in the first week of the next year.
                ("EXTRACT(week FROM DATE '2024-12-30')", "1"),
                ("EXTRACT(isoyear FROM DATE '2024-12-30')", "2025"),
                ("EXTRACT(quarter FROM DATE '2024-10-01')", "4"),
                ("EXTRACT(second FROM TIME '10:11:12.5')", "12.5"),
                (
                    "EXTRACT(epoch FROM TIMESTAMPTZ '1970-01-02 00:00:00+00')",
                    "86400",
                ),
                ("EXTRACT(epoch FROM INTERVAL '1 day 1 second')", "86401"),
                ("date_part('hour', TIMESTAMP '2024-01-01 17:00')", "17"),
                ("EXTRACT(day FROM NULL::date) IS NULL", "t"),
            ],
        );
        check_errors(
            db,
            &[
                ("SELECT DATE '9999-12-31' + 1", "22008"),
                ("SELECT DATE '2024-01-01' + 9223372036854775807", "22008"),
                (
                    "SELECT DATE '2024-01-01' - (-9223372036854775807 - 1)",
                    "22008",
                ),
                (
                    "SELECT TIMESTAMP '0001-01-01 00:00' - INTERVAL '1 second'",
                    "22008",
                ),
                (
                    "SELECT INTERVAL '2000000000 days' * 9223372036854775807",
                    "22008",
                ),
                ("SELECT DATE '2024-01-01' * 2", "42804"),
                ("SELECT DATE '2024-01-01' + DATE '2024-01-01'", "42804"),
                ("SELECT DATE '2024-01-01' = 5", "42804"),
                ("SELECT EXTRACT(hour FROM DATE '2024-01-01')", "0A000"),
                ("SELECT EXTRACT(sandwich FROM TIME '10:00')", "0A000"),
            ],
        );
    });
}

const EVENTS: &str =
    "CREATE TABLE ev (id INT PRIMARY KEY, d DATE, t TIME, ts TIMESTAMP, tz TIMESTAMPTZ);
    INSERT INTO ev VALUES
        (1, '2024-03-01', '10:00', '2024-03-01 10:00', '2024-03-01 10:00+00'),
        (2, '1969-12-31', '00:00:00.5', '1969-12-31 23:00', '1969-12-31 23:00-05'),
        (3, '2024-02-29', '23:59', '2024-02-29 00:00', '2024-03-01 11:00+02'),
        (4, NULL, NULL, NULL, NULL);
    INSERT INTO ev SELECT n.id * 10 + m.id, DATE '1990-01-01' + n.id * 10 + m.id, NULL, NULL, NULL
        FROM ev n JOIN ev m ON true;";

#[test]
fn comparison_ordering_and_indexes() {
    with_db(|db, dir| {
        db.execute(EVENTS).unwrap();
        // The same answers without and with indexes, and after reopening.
        let verify = |db: &Database| {
            for (sql, expected) in [
                (
                    "SELECT id FROM ev WHERE id < 5 ORDER BY d",
                    &["2", "3", "1", "4"][..],
                ),
                (
                    "SELECT id FROM ev WHERE id < 5 ORDER BY t DESC NULLS LAST",
                    &["3", "1", "2", "4"],
                ),
                (
                    "SELECT id FROM ev WHERE id < 5 ORDER BY tz",
                    &["2", "3", "1", "4"],
                ),
                ("SELECT id FROM ev WHERE d = '2024-02-29'", &["3"]),
                ("SELECT id FROM ev WHERE d < DATE '1980-01-01'", &["2"]),
                (
                    "SELECT id FROM ev WHERE d > '2000-01-01' ORDER BY id",
                    &["1", "3"],
                ),
                (
                    "SELECT id FROM ev WHERE d IN ('2024-03-01', '1969-12-31') ORDER BY id",
                    &["1", "2"],
                ),
                (
                    "SELECT id FROM ev WHERE d BETWEEN '2024-02-01' AND '2024-02-29'",
                    &["3"],
                ),
                // Not at midnight, so no date is equal to it.
                (
                    "SELECT id FROM ev WHERE d = TIMESTAMP '2024-02-29 12:00'",
                    &[],
                ),
                (
                    "SELECT id FROM ev WHERE d > TIMESTAMP '2024-02-29 12:00'",
                    &["1"],
                ),
                (
                    "SELECT id FROM ev WHERE d >= TIMESTAMP '2024-02-29 00:00' ORDER BY id",
                    &["1", "3"],
                ),
                ("SELECT id FROM ev WHERE ts = DATE '2024-02-29'", &["3"]),
                ("SELECT id FROM ev WHERE tz = '2024-03-01 09:00Z'", &["3"]),
                (
                    "SELECT id FROM ev WHERE tz < '1970-01-01 04:00:01Z'",
                    &["2"],
                ),
                ("SELECT a.id FROM ev a JOIN ev b ON a.ts = b.d", &["3"]),
                (
                    "SELECT min(d), max(tz) FROM ev",
                    &["1969-12-31|2024-03-01 10:00:00+00"],
                ),
                ("SELECT count(DISTINCT d) FROM ev WHERE id < 5", &["3"]),
            ] {
                assert_eq!(rows(db, sql), expected, "{sql}");
            }
        };
        verify(db);
        for column in ["d", "t", "ts", "tz"] {
            db.execute(&format!("CREATE INDEX ev_{column} ON ev ({column})"))
                .unwrap();
        }
        let plan = rows(db, "EXPLAIN SELECT id FROM ev WHERE d = '2024-02-29'").join("\n");
        assert!(plan.contains("ev_d"), "{plan}");
        verify(db);

        // As a primary key.
        db.execute(
            "CREATE TABLE days (d DATE PRIMARY KEY, n INT);
             INSERT INTO days VALUES ('2024-01-02', 2), ('1950-01-01', 0), ('2024-01-01', 1);",
        )
        .unwrap();
        assert_eq!(
            rows(db, "SELECT n FROM days WHERE d >= '2024-01-01'"),
            ["1", "2"]
        );
        check_errors(
            db,
            &[("INSERT INTO days VALUES (DATE '2024-01-01', 5)", "23505")],
        );

        let copy = dir.with_extension("copy");
        let _ = std::fs::remove_dir_all(&copy);
        db.engine().compact_all().unwrap();
        std::fs::create_dir_all(&copy).unwrap();
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if let Ok(bytes) = std::fs::read(&path) {
                std::fs::write(copy.join(path.file_name().unwrap()), bytes).unwrap();
            }
        }
        let reopened = Database::open(&copy, EngineOptions::default()).unwrap();
        verify(&reopened);
        drop(reopened);
        let _ = std::fs::remove_dir_all(&copy);
    });
}

#[test]
fn mixed_types_get_a_common_type() {
    with_db(|db, _| {
        check(
            db,
            &[
                (
                    "COALESCE(NULL, DATE '2024-01-01', '2025-01-01')",
                    "2024-01-01",
                ),
                (
                    "COALESCE(DATE '2024-01-01', TIMESTAMP '2025-01-01 00:00')",
                    "2024-01-01 00:00:00",
                ),
                (
                    "CASE WHEN true THEN DATE '2024-01-01' ELSE now() END",
                    "2024-01-01 00:00:00+00",
                ),
                (
                    "CASE DATE '2024-01-01' WHEN '2024-01-01' THEN 'a' ELSE 'b' END",
                    "a",
                ),
                ("NULLIF(DATE '2024-01-01', '2024-01-01') IS NULL", "t"),
                ("'2024-01-01' IN (SELECT DATE '2024-01-01')", "t"),
            ],
        );
        let union = "SELECT DATE '2024-01-01' UNION SELECT TIMESTAMP '2024-01-01 00:00'";
        assert_eq!(rows(db, union), ["2024-01-01 00:00:00"]);
        check_errors(db, &[("SELECT DATE '2024-01-01' = 'tomorrow'", "22007")]);
    });
}

#[test]
fn the_current_time_is_that_of_the_transaction() {
    with_db(|db, _| {
        let mut session = db.session();
        let mut now = || {
            let sql = "SELECT now(), CURRENT_TIMESTAMP, LOCALTIMESTAMP, CURRENT_DATE, CURRENT_TIME";
            match session.execute(sql).unwrap().pop().unwrap() {
                QueryResult::Rows { mut rows, .. } => rows.pop().unwrap(),
                other => panic!("{other:?}"),
            }
        };
        let first = now();
        let Value::TimestampTz(micros) = first[0] else {
            panic!("{first:?}");
        };
        let system = std::time::UNIX_EPOCH.elapsed().unwrap().as_micros() as i64;
        assert!((0..60_000_000).contains(&(system - micros)));
        assert_eq!(first[1], first[0]);
        assert_eq!(first[2], Value::Timestamp(micros));
        assert_eq!(first[3], Value::Date((micros / 86_400_000_000) as i32));
        assert_eq!(first[4], Value::Time(micros % 86_400_000_000));

        std::thread::sleep(std::time::Duration::from_millis(20));
        assert_ne!(now()[0], first[0]);

        let mut session = db.session();
        session.execute("CREATE TABLE t (id INT, at TIMESTAMPTZ DEFAULT now()); BEGIN; INSERT INTO t (id) VALUES (1)").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        session
            .execute("INSERT INTO t VALUES (2, now()); COMMIT")
            .unwrap();
        assert_eq!(rows(db, "SELECT count(DISTINCT at) FROM t"), ["1"]);
        assert_eq!(
            rows(
                db,
                "UPDATE t SET at = now() WHERE id = 1 RETURNING at = now()"
            ),
            ["t"]
        );
        assert_eq!(rows(db, "SELECT count(DISTINCT at) FROM t"), ["2"]);
    });
}

#[test]
fn defaults_are_evaluated_at_each_insert() {
    with_db(|db, _| {
        db.execute(
            "CREATE TABLE t (id INT, at TIMESTAMPTZ DEFAULT now(), day DATE DEFAULT CURRENT_DATE, old DATE DEFAULT '2000-01-01');
             INSERT INTO t (id) VALUES (1);",
        )
        .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        db.execute("INSERT INTO t (id) VALUES (2)").unwrap();
        assert_eq!(
            rows(db, "SELECT count(DISTINCT at), max(old) FROM t"),
            ["2|2000-01-01"]
        );
        assert_eq!(
            rows(db, "SELECT id FROM t WHERE day = at::date ORDER BY id"),
            ["1", "2"]
        );

        // Existing rows get the time of the change.
        db.execute(
            "ALTER TABLE t ADD COLUMN added TIMESTAMP DEFAULT LOCALTIMESTAMP;
             ALTER TABLE t ALTER COLUMN at DROP DEFAULT;
             ALTER TABLE t ALTER COLUMN old SET DEFAULT CURRENT_DATE;",
        )
        .unwrap();
        let count = rows(db, "SELECT count(added), count(DISTINCT added) FROM t");
        assert_eq!(count, ["2|1"]);
        db.execute("INSERT INTO t (id) VALUES (3)").unwrap();
        assert_eq!(
            rows(db, "SELECT at IS NULL, old = day FROM t WHERE id = 3"),
            ["t|t"]
        );
        check_errors(
            db,
            &[
                ("CREATE TABLE x (d DATE DEFAULT CURRENT_DATE + 1)", "0A000"),
                ("CREATE TABLE x (n INT DEFAULT now())", "42804"),
                ("CREATE TABLE x (d DATE DEFAULT 'soon')", "22007"),
            ],
        );
    });
}

#[test]
fn defaults_survive_reopening() {
    with_db(|_, dir| {
        // A second database, since the first one stays open.
        let dir = dir.with_extension("two");
        let _ = std::fs::remove_dir_all(&dir);
        let db = Database::open(&dir, EngineOptions::default()).unwrap();
        db.execute("CREATE TABLE t (id INT, at TIMESTAMPTZ DEFAULT now(), n INT DEFAULT 7)")
            .unwrap();
        drop(db);
        let db = Database::open(&dir, EngineOptions::default()).unwrap();
        db.execute("INSERT INTO t (id) VALUES (1)").unwrap();
        assert_eq!(rows(&db, "SELECT at > '2024-01-01', n FROM t"), ["t|7"]);
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    });
}

#[test]
fn type_names_still_work_as_names() {
    with_db(|db, _| {
        db.execute(
            "CREATE TABLE date (date DATE, time INT, timestamp TEXT, interval INT, current_date INT, extract INT);
             INSERT INTO date (date, time, timestamp, interval, current_date) VALUES ('2024-01-01', 1, 'x', 2, 3);",
        )
        .unwrap();
        assert_eq!(
            rows(
                db,
                "SELECT date, time, timestamp, interval, current_date, extract FROM date WHERE date.time = 1"
            ),
            ["2024-01-01|1|x|2|3|NULL"]
        );
    });
}

#[test]
fn sessions_use_utc() {
    with_db(|db, _| {
        for sql in [
            "SET timezone = 'UTC'",
            "SET TIME ZONE 'utc'",
            "SET TIME ZONE UTC",
            "SET datestyle = 'ISO'",
        ] {
            db.execute(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
        }
        check_errors(
            db,
            &[
                ("SET timezone = 'Europe/Paris'", "22023"),
                ("SET TIME ZONE 'America/New_York'", "22023"),
            ],
        );
    });
}
