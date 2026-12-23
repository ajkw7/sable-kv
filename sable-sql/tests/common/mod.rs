//! What several test files need.
#![allow(dead_code)]

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use sable_kv::EngineOptions;
use sable_sql::{Database, QueryResult};

pub fn with_dir(test: impl FnOnce(&Path)) {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("sable_test_{}_{id}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    test(&dir);
    let _ = std::fs::remove_dir_all(&dir);
}

pub fn open(dir: &Path) -> Database {
    Database::open(dir, EngineOptions::default()).unwrap()
}

pub fn with_db(test: impl FnOnce(&Database)) {
    with_dir(|dir| test(&open(dir)));
}

/// Opens a copy of the files of an open database, as they would be after a crash.
pub fn with_crashed(dir: &Path, test: impl FnOnce(&Database)) {
    with_dir(|copy| {
        std::fs::create_dir_all(copy).unwrap();
        for entry in std::fs::read_dir(dir).unwrap() {
            let name = entry.unwrap().file_name();
            if name != "LOCK" {
                std::fs::write(copy.join(&name), std::fs::read(dir.join(&name)).unwrap()).unwrap();
            }
        }
        test(&open(copy));
    });
}

/// Returns the rows of a result as text, with `|` between columns and `?` for NULL.
pub fn text(result: QueryResult) -> Vec<String> {
    let (QueryResult::Rows { rows, .. } | QueryResult::Returning { rows, .. }) = result else {
        panic!("no rows: {result:?}");
    };
    rows.iter()
        .map(|row| {
            let fields: Vec<_> = row
                .iter()
                .map(|v| v.to_pg_text().unwrap_or_else(|| "?".into()))
                .collect();
            fields.join("|")
        })
        .collect()
}

pub fn rows(db: &Database, sql: &str) -> Vec<String> {
    match db.execute(sql) {
        Ok(mut results) => text(results.pop().unwrap()),
        Err(e) => panic!("{sql}: {e}"),
    }
}

pub fn check(db: &Database, cases: &[(&str, &[&str])]) {
    for (sql, expected) in cases {
        assert_eq!(rows(db, sql), *expected, "{sql}");
    }
}

pub fn check_errors(db: &Database, cases: &[(&str, &str)]) {
    for (sql, state) in cases {
        match db.execute(sql) {
            Ok(result) => panic!("no error: {sql}: {result:?}"),
            Err(e) => assert_eq!(e.sqlstate(), *state, "{sql}: {e}"),
        }
    }
}
