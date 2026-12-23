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
use sable_sql::{Database, QueryResult, Value};

fn with_db(test: impl FnOnce(&Database)) {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir: PathBuf = std::env::temp_dir().join(format!("sable_cmp_{}_{id}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let db = Database::open(&dir, EngineOptions::default()).unwrap();
    for table in ["plain", "indexed"] {
        db.execute(&format!(
            "CREATE TABLE {table} (id INT, n INT, f FLOAT, b BOOLEAN, s TEXT, d DATE, ts TIMESTAMP);
             INSERT INTO {table} VALUES
                (1, -5, -5.5, false, '-5', '1969-12-31', '1969-12-31 12:00'),
                (2, 5, 5, true, '5', '2024-01-01', '2024-01-01 00:00'),
                (3, 10, 1e300, NULL, 'x', '2024-01-02', '2024-01-01 12:00'),
                (4, 9007199254740993, 9007199254740996, true, 'true', NULL, NULL),
                (5, -9223372036854775807 - 1, 0, false, '', '0001-01-01', '9999-12-31 00:00'),
                (6, NULL, NULL, NULL, NULL, NULL, NULL);"
        ))
        .unwrap();
    }
    for column in ["n", "f", "b", "s", "d", "ts"] {
        db.execute(&format!("CREATE INDEX i_{column} ON indexed ({column})"))
            .unwrap();
    }
    test(&db);
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Returns the matching ids, or the error code.
fn ids(db: &Database, table: &str, condition: &str, params: &[Value]) -> String {
    let sql = format!("SELECT id FROM {table} WHERE {condition}");
    let stmt = parse_sql(&sql).unwrap().pop().unwrap();
    match db.session().execute_stmt(&stmt, params) {
        Ok(QueryResult::Rows { rows, .. }) => {
            let mut ids: Vec<_> = rows.iter().map(|r| r[0].to_string()).collect();
            ids.sort();
            ids.join(" ")
        }
        Ok(other) => panic!("{sql}: {other:?}"),
        Err(e) => e.sqlstate().into(),
    }
}

/// Returns the result, which must not depend on the indexes.
fn check(db: &Database, condition: &str, params: &[Value]) -> String {
    let result = ids(db, "plain", condition, params);
    let indexed = ids(db, "indexed", condition, params);
    assert_eq!(indexed, result, "{condition} {params:?}");
    result
}

#[test]
fn literals_take_the_type_of_the_column() {
    with_db(|db| {
        for (condition, expected) in [
            ("n = '5'", "2"),
            ("' 5 ' = n", "2"),
            ("n <> '5'", "1 3 4 5"),
            ("n > '-5'", "2 3 4"),
            ("'5' >= n", "1 2 5"),
            ("n = '9007199254740993'", "4"),
            ("n IN ('5', 10)", "2 3"),
            ("n NOT IN ('5', '10')", "1 4 5"),
            ("n BETWEEN '-5' AND '5'", "1 2"),
            ("n BETWEEN '9007199254740993' AND 1e300", "4"),
            ("'5' BETWEEN n AND 7", "1 2 5"),
            ("n + 1 = '6'", "2"),
            ("CASE n WHEN '5' THEN true ELSE false END", "2"),
            ("NULLIF(n, '5') IS NULL", "2 6"),
            ("'5' IN (SELECT 5) AND n = 5", "2"),
            ("f = '-5.5'", "1"),
            ("f < '1'", "1 5"),
            ("b = 't'", "2 4"),
            ("'no' = b", "1 5"),
            ("s = '5'", "2"),
            ("d = '2024-01-01'", "2"),
            ("ts >= '2024-01-01'", "2 3 5"),
            // Not readable as the type of the column.
            ("n = 'x'", "22P02"),
            ("'5.5' > n", "22P02"),
            ("n IN (1, '')", "22P02"),
            ("n BETWEEN 1 AND 'x'", "22P02"),
            ("n = '9223372036854775808'", "22003"),
            ("f = 'x'", "22P02"),
            ("b = 'maybe'", "22P02"),
            ("d = 'x'", "22007"),
            // Types that do not fit, whatever the values are.
            ("s = 5", "42804"),
            ("s IN ('5', 5)", "42804"),
            ("s BETWEEN 1 AND 2", "42804"),
            ("n = s", "42804"),
            ("n = '5'::text", "42804"),
            ("n = LOWER('5')", "42804"),
            ("n IN (SELECT '5')", "42804"),
            ("b = 1", "42804"),
            ("n = true", "42804"),
            ("d = 1", "42804"),
            ("n = 1 AND s = 1", "42804"),
        ] {
            assert_eq!(check(db, condition, &[]), expected, "{condition}");
        }
        let plan = db
            .execute("EXPLAIN SELECT id FROM indexed WHERE n = '5'")
            .unwrap();
        assert!(format!("{plan:?}").contains("i_n"), "{plan:?}");
    });
}

#[test]
fn numbers_between_the_values_of_the_column() {
    with_db(|db| {
        for (condition, expected) in [
            ("n > -5.5", "1 2 3 4"),
            ("n >= -5.5", "1 2 3 4"),
            ("n < -4.5", "1 5"),
            ("n = 5.0", "2"),
            ("n = 5.5", ""),
            ("n > -1e300", "1 2 3 4 5"),
            ("n < 1e300", "1 2 3 4 5"),
            ("f > 9007199254740995", "3 4"),
            ("f < 9007199254740997", "1 2 4 5"),
            ("d > TIMESTAMP '1969-12-31 12:00'", "2 3"),
            ("d >= TIMESTAMP '1969-12-30 12:00'", "1 2 3"),
            ("ts > DATE '2024-01-01'", "3 5"),
        ] {
            assert_eq!(check(db, condition, &[]), expected, "{condition}");
        }
    });
}

#[test]
fn casts_to_integers_give_the_same_with_and_without_an_index() {
    with_db(|db| {
        for (condition, expected) in [
            ("n = 4.7::FLOAT8::INT", "2"),
            ("n = 4.5::FLOAT8::INT", ""),
            ("n = 4.5::INT", "2"),
            ("n = (-5.4)::INT", "1"),
            ("n >= 9.5::INT", "3 4"),
            ("n < (-4.5)::INT", "5"),
            ("n = f::INT", "22003"),
            ("CASE WHEN f < 1e18 THEN n = f::INT END", "2"),
            ("n = 1e300::INT", "22003"),
            ("n < 1e300::INT", "22003"),
            // Not a cast, so that nothing is out of range.
            ("n < 9223372036854775808", "1 2 3 4 5"),
            ("n > 9223372036854775808", ""),
            ("n = 9223372036854775808", ""),
            ("n = -9223372036854775808", "5"),
            ("n > -9223372036854775808", "1 2 3 4"),
            ("n IN (-9223372036854775808, 10)", "3 5"),
        ] {
            assert_eq!(check(db, condition, &[]), expected, "{condition}");
        }
        for (value, expected) in [(4.7, "2"), (4.5, ""), (5.5, ""), (1e300, "22003")] {
            let found = check(db, "n = $1::INT", &[Value::Float64(value)]);
            assert_eq!(found, expected, "{value}");
        }
        // A bound that no integer reaches still limits what is read.
        for bound in ["n > 1e300", "n < 1e300"] {
            let plan = db.execute(&format!("EXPLAIN SELECT id FROM indexed WHERE {bound}"));
            assert!(format!("{plan:?}").contains("i_n"), "{plan:?}");
        }
    });
}

#[test]
fn every_operator_gives_the_same_with_and_without_an_index() {
    with_db(|db| {
        let texts = [
            "5",
            "-5",
            "5.5",
            "-5.5",
            "true",
            "0",
            "x",
            "",
            "2024-01-01",
            "1969-12-31 12:00",
        ];
        let mut literals: Vec<String> = texts.map(|t| format!("'{t}'")).to_vec();
        literals.extend(
            [
                "5", "-5", "5.5", "-5.5", "1", "1e300", "-1e300", "true", "false", "NULL",
            ]
            .map(String::from),
        );
        literals.extend(["DATE '2024-01-01'", "TIMESTAMP '2024-01-01 12:00'"].map(String::from));
        let mut params: Vec<Value> = texts.map(|t| Value::Text(t.into())).to_vec();
        params.extend([
            Value::Int64(5),
            Value::Float64(-5.5),
            Value::Boolean(true),
            Value::Date(19_723),
        ]);

        for column in ["n", "f", "b", "s", "d", "ts"] {
            for op in ["=", "<>", "<", "<=", ">", ">="] {
                for literal in &literals {
                    let after = check(db, &format!("{column} {op} {literal}"), &[]);
                    let flipped = op.replace('<', "l").replace('>', "<").replace('l', ">");
                    let flipped = if op == "<>" { "<>".into() } else { flipped };
                    let before = check(db, &format!("{literal} {flipped} {column}"), &[]);
                    assert_eq!(after, before, "{column} {op} {literal}");
                }
                for param in &params {
                    check(
                        db,
                        &format!("{column} {op} $1"),
                        std::slice::from_ref(param),
                    );
                    check(
                        db,
                        &format!("$1 {op} {column}"),
                        std::slice::from_ref(param),
                    );
                }
            }
            for low in &literals {
                let equal = check(db, &format!("{column} = {low}"), &[]);
                assert_eq!(check(db, &format!("{column} IN ({low})"), &[]), equal);
                for high in &literals {
                    check(db, &format!("{column} BETWEEN {low} AND {high}"), &[]);
                }
            }
        }
    });
}

#[test]
fn updates_and_deletes_find_the_same_rows() {
    with_db(|db| {
        for table in ["plain", "indexed"] {
            for (sql, expected) in [
                (
                    format!("UPDATE {table} SET s = 'hit' WHERE n = '5'"),
                    "UPDATE 1",
                ),
                (format!("DELETE FROM {table} WHERE n > '5'"), "DELETE 2"),
            ] {
                match db.execute(&sql).unwrap().pop().unwrap() {
                    QueryResult::Command { tag, .. } => assert_eq!(tag, expected, "{sql}"),
                    other => panic!("{other:?}"),
                }
            }
            let error = db
                .execute(&format!("DELETE FROM {table} WHERE n = 'x'"))
                .unwrap_err();
            assert_eq!(error.sqlstate(), "22P02");
        }
        // Joins too, whatever algorithm they use.
        let join = db
            .execute("SELECT 1 FROM plain a JOIN indexed b ON a.n = b.s")
            .unwrap_err();
        assert_eq!(join.sqlstate(), "42804");
    });
}
