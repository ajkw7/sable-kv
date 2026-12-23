//! Opens a database written by the first version of the server.
//!
//! `fixtures/initial_commit` was made by `sable-server` as of the initial commit, which was
//! killed at the end. Its default memtable size was lowered to 8 KiB, so that the small
//! database has a compacted table file besides its log. Never replace these files: a change
//! that cannot read them cannot read the databases of users either.
//!
//! `fixtures/serial_columns` was made in the same way by the last version without `CREATE SEQUENCE`.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use sable_kv::EngineOptions;
use sable_sql::{Database, QueryResult};

/// Runs `test` on a copy of the fixture, which must stay as it is.
fn with_copy(test: impl FnOnce(&Path)) {
    with_copy_of(
        "initial_commit",
        &["000002.sst", "000003.wal", "MANIFEST"],
        test,
    );
}

fn with_copy_of(name: &str, files: &[&str], test: impl FnOnce(&Path)) {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("sable_old_{}_{id}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name);
    for name in files {
        // Not `fs::copy`, which would also copy a read-only attribute.
        std::fs::write(dir.join(name), std::fs::read(fixture.join(name)).unwrap()).unwrap();
    }
    test(&dir);
    let _ = std::fs::remove_dir_all(&dir);
}

fn open(dir: &Path) -> Database {
    Database::open(dir, EngineOptions::default()).unwrap()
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

fn check_old_rows(db: &Database) {
    assert_eq!(rows(db, "SHOW TABLES"), ["notes", "pairs", "people"]);
    assert_eq!(
        rows(
            db,
            "SELECT count(*), sum(score), min(id), max(id) FROM people"
        ),
        ["40|825.25|1|41"]
    );
    // By primary key, by unique index and by index, with rows from the table file and the log.
    assert_eq!(
        rows(
            db,
            "SELECT * FROM people WHERE id IN (5, 7, 41) ORDER BY id"
        ),
        [
            "5|renamed|p5@example.org|5.25|t",
            "7|name7|p7@example.org|7.25|t",
            "41|defaults|NULL|1.5|t"
        ]
    );
    assert_eq!(
        rows(db, "SELECT id FROM people WHERE email = 'p12@example.org'"),
        ["12"]
    );
    assert_eq!(
        rows(db, "SELECT id FROM people WHERE name = 'name5' ORDER BY id"),
        ["15", "25", "35"]
    );
    assert_eq!(
        rows(db, "SELECT id FROM people WHERE name = 'name6' AND id < 10"),
        [""; 0]
    );
    assert_eq!(
        rows(db, "SELECT * FROM notes ORDER BY n"),
        ["it's ü|-3", "first|1", "NULL|2", "last|4"]
    );
    assert_eq!(
        rows(db, "SELECT * FROM pairs ORDER BY a, b"),
        ["1|x|0.5", "1|y|-2.5", "2|x|NULL"]
    );
}

#[test]
fn an_old_database_can_be_read() {
    with_copy(|dir| check_old_rows(&open(dir)));
}

#[test]
fn an_old_database_survives_flush_compaction_and_reopening() {
    with_copy(|dir| {
        let db = open(dir);
        db.engine().compact_all().unwrap();
        check_old_rows(&db);
        drop(db);
        check_old_rows(&open(dir));
    });
}

#[test]
fn an_old_database_can_be_changed() {
    with_copy(|dir| {
        let db = open(dir);
        for (sql, state) in [
            ("INSERT INTO people (id, name) VALUES (7, 'x')", "23505"),
            (
                "INSERT INTO people (id, name, email) VALUES (50, 'x', 'p7@example.org')",
                "23505",
            ),
            ("INSERT INTO people (id) VALUES (50)", "23502"),
        ] {
            assert_eq!(db.execute(sql).unwrap_err().sqlstate(), state, "{sql}");
        }
        db.execute(
            "INSERT INTO people (id, name, email) VALUES (6, 'back', 'p6@example.org');
             INSERT INTO notes VALUES ('new', 5);
             ALTER TABLE people DROP COLUMN active;
             ALTER TABLE people ADD COLUMN born DATE DEFAULT '2000-02-29';
             ALTER TABLE notes ADD COLUMN at TIMESTAMPTZ;
             UPDATE notes SET at = '2024-05-06 07:08:09+02' WHERE n = 5;
             CREATE TABLE fresh (d DATE PRIMARY KEY);
             INSERT INTO fresh SELECT born FROM people WHERE id = 1;",
        )
        .unwrap();
        drop(db);

        let db = open(dir);
        assert_eq!(
            rows(&db, "SELECT * FROM people WHERE id IN (6, 7) ORDER BY id"),
            [
                "6|back|p6@example.org|1.5|2000-02-29",
                "7|name7|p7@example.org|7.25|2000-02-29"
            ]
        );
        assert_eq!(
            rows(&db, "SELECT * FROM notes WHERE n > 3 ORDER BY n"),
            ["last|4|NULL", "new|5|2024-05-06 05:08:09+00"]
        );
        assert_eq!(rows(&db, "SELECT * FROM fresh"), ["2000-02-29"]);
    });
}

#[test]
fn an_old_database_gets_catalogs_and_arrays() {
    with_copy(|dir| {
        let db = open(dir);
        assert_eq!(
            rows(
                &db,
                "SELECT column_name, data_type, column_default FROM information_schema.columns
                 WHERE table_name = 'people' ORDER BY ordinal_position"
            ),
            [
                "id|bigint|NULL",
                "name|text|NULL",
                "email|text|NULL",
                "score|double precision|1.5",
                "active|boolean|true"
            ]
        );
        db.execute(
            "ALTER TABLE people ADD COLUMN tags TEXT[] DEFAULT '{old}';
             UPDATE people SET tags = '{a,NULL}' WHERE id = 7;",
        )
        .unwrap();
        db.engine().compact_all().unwrap();
        drop(db);
        assert_eq!(
            rows(
                &open(dir),
                "SELECT * FROM people WHERE id IN (5, 7) ORDER BY id"
            ),
            [
                "5|renamed|p5@example.org|5.25|t|{old}",
                "7|name7|p7@example.org|7.25|t|{a,NULL}"
            ]
        );
    });
}

/// The numbers go on after the 32 that the old version had reserved when it was killed.
#[test]
fn old_sequences_keep_their_numbers() {
    let with_copy = |test: &dyn Fn(&Path)| with_copy_of("serial_columns", &["000001.wal"], test);
    let numbers = |db: &Database| {
        for sql in [
            "INSERT INTO s (a) VALUES ('n')",
            "INSERT INTO i (a) VALUES ('n')",
            "INSERT INTO f (a) VALUES (2)",
            "INSERT INTO unused VALUES (DEFAULT)",
        ] {
            db.execute(sql).unwrap();
        }
        assert_eq!(
            rows(
                db,
                "SELECT max(s.id), max(i.id), max(n), max(f.id), max(unused.id) FROM s, i, f, unused"
            ),
            ["33|33|101|1|1"]
        );
    };
    with_copy(&|dir| {
        let db = open(dir);
        assert_eq!(
            rows(
                &db,
                "SELECT sequencename, start_value, min_value, increment_by, last_value FROM pg_sequences ORDER BY 1"
            ),
            [
                "f_id_seq|1|1|1|NULL",
                "i_id_seq|1|1|1|32",
                "i_n_seq|1|1|1|100",
                "old_id_seq|1|1|1|9223372036854775806",
                "s_id_seq|1|1|1|32",
                "unused_id_seq|1|1|1|NULL"
            ]
        );
        numbers(&db);
        drop(db);
        assert_eq!(
            rows(
                &open(dir),
                "INSERT INTO s (a) VALUES ('m'); SELECT max(id) FROM s"
            ),
            ["34"]
        );
    });
    // They become sequences of the new kind.
    with_copy(&|dir| {
        let db = open(dir);
        db.execute(
            "ALTER SEQUENCE s_id_seq OWNED BY NONE;
             ALTER SEQUENCE i_id_seq CACHE 5;
             ALTER SEQUENCE f_id_seq MAXVALUE 100;
             CREATE TABLE user_of_unused (a INT DEFAULT nextval('unused_id_seq'));
             ALTER TABLE renamed ALTER id DROP DEFAULT",
        )
        .unwrap();
        drop(db);
        let db = open(dir);
        numbers(&db);
        db.execute("INSERT INTO user_of_unused VALUES (DEFAULT)")
            .unwrap();
        assert_eq!(rows(&db, "SELECT a FROM user_of_unused"), ["2"]);
        // A table had the name of this one already.
        assert_eq!(
            rows(&db, "SELECT pg_get_serial_sequence('renamed', 'id')"),
            ["public.old_id_seq_6"]
        );
        assert_eq!(
            rows(&db, "SELECT nextval('old_id_seq_6')"),
            [i64::MAX.to_string()]
        );
    });
}
