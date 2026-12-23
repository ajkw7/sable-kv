//! `LIKE`, `ILIKE` and regular expressions in queries.
#![allow(clippy::unwrap_used, clippy::panic)]

use std::sync::atomic::{AtomicU64, Ordering};

use sable_kv::EngineOptions;
use sable_sql::sql::parser::parse_sql;
use sable_sql::{DataType, Database, QueryResult, Value};

/// Runs `test` with a table `t` of names.
fn with_db(test: impl FnOnce(&Database)) {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("sable_patterns_{}_{id}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let db = Database::open(&dir, EngineOptions::default()).unwrap();
    db.execute(
        "CREATE TABLE t (id BIGINT PRIMARY KEY, name TEXT);
         INSERT INTO t VALUES (1, 'pg_class'), (2, 'pgx'), (3, 'Public'), (4, NULL), (5, 'a\\b')",
    )
    .unwrap();
    test(&db);
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The values of the first column, joined by commas.
fn values(rows: &[Vec<Value>]) -> String {
    let fields = rows.iter().filter_map(|row| row.first());
    let texts = fields.map(|v| v.to_pg_text().unwrap_or_else(|| "NULL".into()));
    texts.collect::<Vec<_>>().join(",")
}

#[track_caller]
fn check(db: &Database, sql: &str, expected: &str) {
    let mut results = db.execute(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    let Some(QueryResult::Rows { rows, .. }) = results.pop() else {
        panic!("no rows: {sql}");
    };
    assert_eq!(values(&rows), expected, "{sql}");
}

/// Checks which rows of `t` a condition finds.
#[track_caller]
fn check_ids(db: &Database, condition: &str, expected: &str) {
    let sql = format!("SELECT id FROM t WHERE {condition} ORDER BY id");
    check(db, &sql, expected);
}

#[track_caller]
fn check_error(db: &Database, sql: &str, state: &str) {
    match db.execute(sql) {
        Ok(result) => panic!("no error: {sql}: {result:?}"),
        Err(e) => assert_eq!(e.sqlstate(), state, "{sql}: {e}"),
    }
}

#[test]
fn like_takes_an_escape_character() {
    with_db(|db| {
        check_ids(db, "name LIKE 'pg_%'", "1,2");
        check_ids(db, "name LIKE 'pg/_%' ESCAPE '/'", "1");
        check_ids(db, "name NOT LIKE 'pg/_%' ESCAPE '/' AND id < 9", "2,3,5");
        // The default is a backslash.
        check_ids(db, r"name LIKE 'pg\_%'", "1");
        check_ids(db, r"name LIKE 'a\\b'", "5");
        check_ids(db, r"name LIKE 'a\b' ESCAPE ''", "5");
        check_ids(db, r"name LIKE 'a\b'", "");
        check_ids(db, r"name LIKE 'pg!_' || '%' ESCAPE '!' OR id = 3", "1,3");
        check_ids(db, "name LIKE name ESCAPE '/'", "1,2,3,5");
        check_ids(db, "name ~~ 'pg%'", "1,2");
        check_ids(db, "name !~~ 'pg%'", "3,5");
        check(db, "SELECT 'a' LIKE 'a' ESCAPE NULL", "NULL");
        check(db, "SELECT NULL LIKE 'a' ESCAPE '/'", "NULL");
        check_error(db, "SELECT 'a' LIKE 'a' ESCAPE '//'", "22025");
        check_error(db, r"SELECT name LIKE '%\' FROM t", "22025");
        check_error(db, "SELECT 'a' LIKE 'a' ESCAPE 1", "42804");
        // This word is still a name elsewhere.
        check(db, "SELECT escape FROM (SELECT 1 AS escape) q", "1");
    });
}

#[test]
fn ilike_ignores_case() {
    with_db(|db| {
        check_ids(db, "name ILIKE 'PU%'", "3");
        check_ids(db, "name NOT ILIKE 'P%'", "5");
        check_ids(db, "NOT name ilike 'P%'", "5");
        check_ids(db, "name ILIKE 'PG/_%' ESCAPE '/'", "1");
        check_ids(db, "name ~~* 'PG%' AND name !~~* '%X'", "1");
        check(db, "SELECT 'STRA\u{c9}E' ILIKE 'stra\u{e9}_'", "t");
        check(db, "SELECT NULL ILIKE 'a'", "NULL");
        check_error(db, "SELECT 1 ILIKE 'a'", "42804");
        check_error(db, "SELECT \"~~*\"('a', 'a')", "42601");
        check(
            db,
            "SELECT count(*) FROM t GROUP BY name ILIKE 'p%' ORDER BY 1",
            "1,1,3",
        );
        check(db, "SELECT max(name) ILIKE 'PGX' FROM t", "t");
    });
}

#[test]
fn parameters_of_patterns_are_text() {
    with_db(|db| {
        let mut session = db.session();
        for (condition, params, expected) in [
            ("name LIKE $1 ESCAPE $2", ["pg/_%", "/"], "1"),
            ("name ~ $1 AND name !~* $2", ["^P", "x"], "3"),
            ("name ILIKE $1 OR name ILIKE $2", ["PUB%", "A%"], "3,5"),
        ] {
            let sql = format!("SELECT id FROM t WHERE {condition} ORDER BY id");
            let stmt = parse_sql(&sql).unwrap().remove(0);
            let types = session.param_types(&stmt, &[]).unwrap();
            assert_eq!(types, [DataType::Text; 2], "{sql}");
            let params = params.map(|p| Value::Text(p.into()));
            let QueryResult::Rows { rows, .. } = session.execute_stmt(&stmt, &params).unwrap()
            else {
                panic!("no rows: {sql}");
            };
            assert_eq!(values(&rows), expected, "{sql}");
        }
    });
}

#[test]
fn regular_expressions_find_rows() {
    with_db(|db| {
        check_ids(db, "name ~ '^pg'", "1,2");
        check_ids(db, "name !~ '^pg_'", "2,3,5");
        check_ids(db, "name ~* '^P'", "1,2,3");
        check_ids(db, "name !~* '^P'", "5");
        check_ids(db, r"name ~ '\\'", "5");
        check_ids(db, r"name ~ E'\\\\'", "5");
        check_ids(
            db,
            "name OPERATOR(pg_catalog.~) '^(pgx|Public)$' COLLATE pg_catalog.default",
            "2,3",
        );
        check_ids(db, "name operator(pg_catalog.!~*) 'P'", "5");
        check_ids(db, "id OPERATOR(pg_catalog.=) 2 OR id OPERATOR(<) 2", "1,2");
        check_ids(db, "id OPERATOR(pg_catalog.=) ANY (ARRAY[2, 4])", "2,4");
        // Binds stronger than a comparison and weaker than arithmetic, like `||`.
        check_ids(db, "name ~ 'x' = true", "2");
        check_error(db, "SELECT id FROM t WHERE name ~ 'p' || 'gx'", "42804");
        check_ids(db, "name ~ ('p' || 'gx')", "2");
        check(db, "SELECT 'a' || 1 + 2", "a3");
        check(db, "SELECT NULL ~ 'a'", "NULL");
        check(db, "SELECT 'a' ~ NULL", "NULL");
        check(
            db,
            "SELECT name COLLATE \"C\" AS n FROM t WHERE id = 2",
            "pgx",
        );
        check(db, "SELECT collate FROM (SELECT 1 AS collate) q", "1");
        check(
            db,
            "SELECT count(*) FROM t GROUP BY name ~ 'p' ORDER BY 1",
            "1,2,2",
        );
    });
}

#[test]
fn unusable_regular_expressions_are_refused() {
    with_db(|db| {
        for (expr, state) in [
            ("'a' ~ '('", "2201B"),
            (r"'aa' ~ '(a)\1'", "0A000"),
            ("'a' ~ '(?=a)'", "0A000"),
            ("'a' ~ '((a{255}){255}){255}'", "2201B"),
            ("1 ~ '1'", "42804"),
            ("'1' ~ 1", "42804"),
            ("'a' ~ ANY (ARRAY['('])", "2201B"),
            ("'a' COLLATE \"de_DE\"", "42704"),
            ("'a' COLLATE other.\"C\"", "42704"),
            ("1 OPERATOR(other.=) 1", "42601"),
            ("true OPERATOR(and) true", "42601"),
        ] {
            check_error(db, &format!("SELECT {expr}"), state);
        }
        // Only an error for the rows that it is used for.
        check(
            db,
            "SELECT count(*) FROM t WHERE id > 9 AND name ~ '('",
            "0",
        );
    });
}

#[test]
fn escape_strings_are_read() {
    with_db(|db| {
        check(
            db,
            r"SELECT E'a\tb\n\'\\\x41\101\u00e9\q''' || e''",
            "a\tb\n'\\AA\u{e9}q'",
        );
        check(db, r"SELECT 'a\tb'", r"a\tb");
        for bad in [r"E'\u12'", r"E'\xc3'", r"E'\0'", r"E'\ud800'", r"E'a\'"] {
            check_error(db, &format!("SELECT {bad}"), "42601");
        }
    });
}

#[test]
fn patterns_are_compared_with_arrays() {
    with_db(|db| {
        check_ids(db, "name LIKE ANY (ARRAY['pg%', '%b'])", "1,2,5");
        check_ids(db, "name NOT LIKE ALL (ARRAY['pg%', '%b'])", "3");
        check_ids(db, "name ~ ANY ('{^pg,b$}')", "1,2,5");
        for (expr, expected) in [
            ("'ab' LIKE ANY ('{a%,x}')", "t"),
            ("'ab' LIKE ALL ('{a%,x}')", "f"),
            ("'ab' LIKE ALL ('{a%,%b}')", "t"),
            ("'ab' NOT LIKE ANY ('{a%,x}')", "t"),
            ("'ab' NOT LIKE ANY ('{a%,%b}')", "f"),
            ("'ab' NOT LIKE ALL ('{x,y}')", "t"),
            ("'AB' ILIKE ANY ('{a%}')", "t"),
            ("'AB' NOT ILIKE ALL ('{a%}')", "f"),
            ("'ab' ~~ ANY (ARRAY['a%'])", "t"),
            ("'AB' ~* ALL ('{a,b}')", "t"),
            ("'ab' !~ ALL ('{x,b}')", "f"),
            ("'AB' !~* ANY ('{x,b}')", "t"),
            // As with `=`, NULL only decides if nothing else does.
            ("'ab' LIKE ANY ('{x,NULL}')", "NULL"),
            ("'ab' LIKE ANY ('{a%,NULL}')", "t"),
            ("'ab' LIKE ALL ('{x,NULL}')", "f"),
            ("NULL LIKE ANY ('{a}')", "NULL"),
            ("'ab' LIKE ANY (NULL::TEXT[])", "NULL"),
            ("'ab' LIKE ANY ('{}')", "f"),
            ("'ab' LIKE ALL ('{}')", "t"),
            ("'ab' LIKE ANY ('{{x,y},{a%,z}}')", "t"),
        ] {
            check(db, &format!("SELECT {expr}"), expected);
        }
        check_error(db, "SELECT 1 LIKE ANY ('{1}')", "42804");
        check_error(db, "SELECT 'a' LIKE ANY (ARRAY[1])", "42804");
    });
}
