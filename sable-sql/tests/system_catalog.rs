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

fn with_db(test: impl FnOnce(&Database)) {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir: PathBuf =
        std::env::temp_dir().join(format!("sable_catalog_{}_{id}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let db = Database::open(&dir, EngineOptions::default()).unwrap();
    test(&db);
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

fn rows(db: &Database, sql: &str) -> Vec<Vec<String>> {
    let mut result = db.execute(sql).unwrap();
    match result.pop().unwrap() {
        QueryResult::Rows { rows, .. } => rows
            .into_iter()
            .map(|row| {
                row.into_iter()
                    .map(|v| v.to_pg_text().unwrap_or_else(|| "NULL".into()))
                    .collect()
            })
            .collect(),
        other => panic!("expected rows, got {other:?}"),
    }
}

#[test]
fn built_in_type_and_namespace_catalogs_are_queryable() {
    with_db(|db| {
        assert_eq!(
            rows(
                db,
                "SELECT n.oid, n.nspname FROM pg_catalog.pg_namespace n WHERE n.nspname = 'pg_catalog'"
            ),
            vec![vec![String::from("11"), String::from("pg_catalog")]]
        );
        assert_eq!(
            rows(
                db,
                "SELECT t.oid, t.typelem, t.typcategory FROM pg_catalog.pg_type t WHERE t.typname = '_int8'"
            ),
            vec![vec![
                String::from("1016"),
                String::from("20"),
                String::from("A")
            ]]
        );
        assert_eq!(
            rows(
                db,
                "SELECT t.oid, a.oid FROM pg_catalog.pg_type t JOIN pg_catalog.pg_type a ON a.oid = t.typarray WHERE t.typname = 'int8'"
            ),
            vec![vec![String::from("20"), String::from("1016")]]
        );
    });
}
