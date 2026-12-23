//! Reads the system catalogs the way drivers and other clients do.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::sync::atomic::{AtomicU64, Ordering};

use sable_kv::EngineOptions;
use sable_sql::catalog::{Catalog, TableSchema};
use sable_sql::{ColumnDef, DataType, Database, IsolationLevel, QueryResult, Session};

fn with_db(test: impl FnOnce(&Database)) {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("sable_pg_cat_{}_{id}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let db = Database::open(&dir, EngineOptions::default()).unwrap();
    test(&db);
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

fn text(result: QueryResult) -> Vec<String> {
    let QueryResult::Rows { rows, .. } = result else {
        panic!("no rows: {result:?}");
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

/// Runs one query and returns its rows as text, with `|` between columns.
fn rows(db: &Database, sql: &str) -> Vec<String> {
    let mut results = db.execute(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    text(results.pop().unwrap())
}

fn state(db: &Database, sql: &str) -> &'static str {
    match db.execute(sql) {
        Ok(result) => panic!("{sql} succeeded: {result:?}"),
        Err(e) => e.sqlstate(),
    }
}

const TABLES: &str = "
    CREATE TABLE people (
        id BIGINT PRIMARY KEY,
        email TEXT UNIQUE,
        score DOUBLE PRECISION NOT NULL DEFAULT 1.5,
        tags TEXT[] DEFAULT '{a}',
        made TIMESTAMPTZ DEFAULT now()
    );
    CREATE TABLE notes (body TEXT DEFAULT 'it''s', n BIGINT DEFAULT -1);
    CREATE INDEX by_score ON people (score, id);";

#[test]
fn tables_and_columns_are_listed() {
    with_db(|db| {
        db.execute(TABLES).unwrap();
        assert_eq!(
            rows(
                db,
                "SELECT table_name, table_type FROM information_schema.tables
                 WHERE table_schema = 'public' ORDER BY 1"
            ),
            ["notes|BASE TABLE", "people|BASE TABLE"]
        );
        assert_eq!(
            rows(
                db,
                "SELECT column_name, ordinal_position, data_type, udt_name, is_nullable, column_default
                 FROM information_schema.columns WHERE table_name = 'people' ORDER BY 2"
            ),
            [
                "id|1|bigint|int8|NO|NULL",
                "email|2|text|text|YES|NULL",
                "score|3|double precision|float8|NO|1.5",
                "tags|4|ARRAY|_text|YES|'{a}'::text[]",
                "made|5|timestamp with time zone|timestamptz|YES|now()",
            ]
        );
        // The hidden key of a table without a primary key does not show.
        assert_eq!(
            rows(
                db,
                "SELECT a.attname, format_type(a.atttypid, a.atttypmod), pg_get_expr(d.adbin, d.adrelid)
                 FROM pg_attribute a
                 LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum
                 WHERE a.attrelid = 'notes'::regclass AND a.attnum > 0 AND NOT a.attisdropped
                 ORDER BY a.attnum"
            ),
            ["body|text|'it''s'::text", "n|bigint|'-1'::bigint"]
        );
        assert_eq!(
            rows(
                db,
                "SELECT c.relname, c.relkind, c.relnatts, n.nspname FROM pg_catalog.pg_class c
                 JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
                 WHERE n.nspname = 'public' ORDER BY 1"
            ),
            [
                "__uniq_people_email|i|1|public",
                "by_score|i|2|public",
                "notes|r|2|public",
                "people|r|5|public",
                "people_pkey|i|1|public",
            ]
        );
        assert_eq!(
            rows(
                db,
                "SELECT schema_name FROM information_schema.schemata ORDER BY 1"
            ),
            ["information_schema", "pg_catalog", "public"]
        );
    });
}

#[test]
fn keys_and_indexes_are_listed() {
    with_db(|db| {
        db.execute(TABLES).unwrap();
        assert_eq!(
            rows(
                db,
                "SELECT i.indexrelid::regclass, i.indisprimary, i.indisunique, i.indkey,
                        pg_get_indexdef(i.indexrelid)
                 FROM pg_index i WHERE i.indrelid = 'people'::regclass ORDER BY 2 DESC, 3 DESC"
            ),
            [
                "people_pkey|t|t|{1}|CREATE UNIQUE INDEX people_pkey ON public.people USING btree (id)",
                "__uniq_people_email|f|t|{2}|CREATE UNIQUE INDEX __uniq_people_email ON public.people USING btree (email)",
                "by_score|f|f|{3,1}|CREATE INDEX by_score ON public.people USING btree (score, id)",
            ]
        );
        // The usual way to find a primary key.
        assert_eq!(
            rows(
                db,
                "SELECT a.attname FROM pg_index i
                 JOIN pg_attribute a ON a.attrelid = i.indrelid AND a.attnum = ANY(i.indkey)
                 WHERE i.indrelid = 'public.people'::regclass AND i.indisprimary"
            ),
            ["id"]
        );
        assert_eq!(
            rows(
                db,
                "SELECT conname, contype, pg_get_constraintdef(oid) FROM pg_constraint ORDER BY 2"
            ),
            [
                "people_pkey|p|PRIMARY KEY (id)",
                "__uniq_people_email|u|UNIQUE (email)"
            ]
        );
        assert_eq!(
            rows(
                db,
                "SELECT c.constraint_type, k.column_name
                 FROM information_schema.table_constraints c
                 JOIN information_schema.key_column_usage k ON k.constraint_name = c.constraint_name
                 ORDER BY 1"
            ),
            ["PRIMARY KEY|id", "UNIQUE|email"]
        );
    });
}

#[test]
fn names_and_oids_convert_to_each_other() {
    with_db(|db| {
        db.execute(TABLES).unwrap();
        for (sql, expected) in [
            ("SELECT 'people'::regclass", "people"),
            (
                "SELECT 'public.people'::regclass::oid::regclass::text",
                "people",
            ),
            ("SELECT 'pg_class'::regclass::oid", "1259"),
            (
                "SELECT 'information_schema.tables'::regclass",
                "information_schema.tables",
            ),
            ("SELECT to_regclass('missing')", "NULL"),
            ("SELECT to_regclass('people_pkey')", "people_pkey"),
            ("SELECT 'bigint'::regtype::oid", "20"),
            ("SELECT 'timestamp with time zone[]'::regtype::oid", "1185"),
            ("SELECT 1016::regtype", "bigint[]"),
            ("SELECT 0::regtype", "-"),
            ("SELECT to_regtype('hstore')", "NULL"),
            ("SELECT 2200::regnamespace", "public"),
            ("SELECT format_type(1043, 24)", "character varying"),
            ("SELECT format_type(NULL, NULL)", "NULL"),
            ("SELECT pg_table_is_visible('people'::regclass)", "t"),
            (
                "SELECT pg_table_is_visible('information_schema.tables'::regclass)",
                "f",
            ),
            ("SELECT current_schemas(true)", "{pg_catalog,public}"),
            ("SELECT current_setting('jit')", "off"),
            ("SELECT current_setting('missing.one', true)", "NULL"),
            ("SELECT set_config('jit', 'on', false)", "on"),
            ("SELECT quote_ident('order')", "\"order\""),
        ] {
            assert_eq!(rows(db, sql), [expected], "{sql}");
        }
        for (sql, expected) in [
            ("SELECT 'missing'::regclass", "42P01"),
            ("SELECT 'hstore'::regtype", "42704"),
            ("SELECT 'missing'::regnamespace", "42704"),
            ("SELECT current_setting('missing.one')", "42704"),
            (
                "SELECT set_config('timezone', 'Europe/Paris', false)",
                "22023",
            ),
            (
                "SELECT set_config('default_transaction_read_only', 'on', false)",
                "0A000",
            ),
            ("SELECT format_type(20)", "42601"),
        ] {
            assert_eq!(state(db, sql), expected, "{sql}");
        }
        // The OIDs stay when a table gets another name, and no other table gets them.
        let oid = rows(db, "SELECT 'notes'::regclass::oid");
        db.execute("ALTER TABLE notes RENAME TO remarks; CREATE TABLE notes (a BIGINT)")
            .unwrap();
        assert_eq!(rows(db, "SELECT 'remarks'::regclass::oid"), oid);
        assert_ne!(rows(db, "SELECT 'notes'::regclass::oid"), oid);
    });
}

#[test]
fn catalogs_cannot_be_changed() {
    with_db(|db| {
        db.execute("CREATE TABLE t (a BIGINT)").unwrap();
        for sql in [
            "INSERT INTO pg_type (oid) VALUES (1)",
            "INSERT INTO pg_catalog.pg_type (oid) VALUES (1)",
            "UPDATE pg_class SET relname = 'x'",
            "DELETE FROM pg_catalog.pg_attribute",
            "DELETE FROM information_schema.tables",
            "DROP TABLE pg_class",
            "ALTER TABLE pg_class ADD COLUMN x BIGINT",
            "CREATE INDEX i ON pg_class (relname)",
            "CREATE TABLE pg_class (a BIGINT)",
            "CREATE TABLE pg_catalog.mine (a BIGINT)",
            "ALTER TABLE t RENAME TO pg_type",
        ] {
            assert_eq!(state(db, sql), "42501", "{sql}");
        }
        assert_eq!(state(db, "SELECT * FROM pg_catalog.missing"), "42P01");
        assert_eq!(state(db, "SELECT * FROM pg_catalog.t"), "42P01");
        assert_eq!(state(db, "SELECT * FROM public.pg_class"), "42P01");
        assert_eq!(state(db, "SELECT * FROM other.t"), "42P01");
        // Without the schema this is no relation, so users can have a table by this name.
        assert_eq!(state(db, "SELECT * FROM columns"), "42P01");
        db.execute("CREATE TABLE columns (a BIGINT); INSERT INTO columns VALUES (7)")
            .unwrap();
        assert_eq!(rows(db, "SELECT * FROM columns"), ["7"]);
        assert_eq!(rows(db, "SELECT t.a FROM public.columns t"), ["7"]);
    });
}

/// Earlier versions had no system catalogs, so a database can have a table with such a name.
#[test]
fn a_table_of_the_user_is_not_hidden() {
    with_db(|db| {
        let mut tx = db.begin(IsolationLevel::SnapshotIsolation).unwrap();
        let table = TableSchema {
            id: 900,
            name: "pg_type".into(),
            columns: vec![ColumnDef {
                name: "mine".into(),
                data_type: DataType::Int64,
                nullable: false,
                unique: false,
                default: None,
                default_now: None,
                sequence: None,
                default_sequence: None,
            }],
            primary_key: vec![0],
            has_hidden_rowid: false,
            indexes: Vec::new(),
            foreign_keys: Vec::new(),
            referenced_by: Vec::new(),
            nested_keys: false,
        };
        Catalog::save_table(&mut tx, &table);
        db.commit(tx).unwrap();

        db.execute("INSERT INTO pg_type VALUES (5)").unwrap();
        assert_eq!(rows(db, "SELECT * FROM pg_type"), ["5"]);
        assert_eq!(rows(db, "SELECT mine FROM public.pg_type"), ["5"]);
        assert_eq!(
            rows(db, "SELECT typname FROM pg_catalog.pg_type WHERE oid = 20"),
            ["int8"]
        );
        assert_eq!(rows(db, "SELECT 1247::regclass"), ["pg_catalog.pg_type"]);
        db.execute("ALTER TABLE pg_type RENAME TO types").unwrap();
        assert_eq!(rows(db, "SELECT mine FROM types"), ["5"]);
    });
}

#[test]
fn catalogs_show_what_the_transaction_sees() {
    with_db(|db| {
        const COUNT: &str = "SELECT count(*) FROM pg_class WHERE relname = 't'";
        let mut writer = db.session();
        let mut reader = db.session();
        let run = |session: &mut Session, sql: &str| session.execute(sql).unwrap().pop().unwrap();
        run(&mut reader, "BEGIN READ ONLY");
        assert_eq!(text(run(&mut reader, COUNT)), ["0"]);
        run(&mut writer, "BEGIN");
        run(&mut writer, "CREATE TABLE t (a BIGINT)");
        assert_eq!(text(run(&mut writer, COUNT)), ["1"]);
        assert_eq!(text(run(&mut reader, COUNT)), ["0"]);
        assert_eq!(rows(db, COUNT), ["0"]);
        run(&mut writer, "COMMIT");
        assert_eq!(text(run(&mut reader, COUNT)), ["0"]);
        run(&mut reader, "COMMIT");
        assert_eq!(text(run(&mut reader, COUNT)), ["1"]);
        run(&mut writer, "BEGIN");
        run(&mut writer, "DROP TABLE t");
        run(&mut writer, "ROLLBACK");
        assert_eq!(rows(db, COUNT), ["1"]);
    });
}

#[test]
fn tables_can_have_more_rows_than_columns() {
    with_db(|db| {
        db.execute("CREATE TABLE t (a BIGINT)").unwrap();
        db.execute("INSERT INTO t VALUES (1), (2), (3), (4)")
            .unwrap();
        assert_eq!(rows(db, "SELECT * FROM t"), ["1", "2", "3", "4"]);
        assert_eq!(rows(db, "SELECT count(*) FROM pg_namespace"), ["3"]);
        // `pg_type` has 32 columns.
        assert_eq!(rows(db, "SELECT count(*) > 32 FROM pg_type"), ["t"]);
    });
}
