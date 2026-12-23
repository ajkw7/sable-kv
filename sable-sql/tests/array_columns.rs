//! Columns, literals and functions of array types.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use sable_kv::EngineOptions;
use sable_sql::encoding::{NS_ROW, NS_UNIQUE_SENTINEL, catalog_table_key, decode_row, encode_row};
use sable_sql::sql::parser::parse_sql;
use sable_sql::{ArrayValue, DataType, Database, IsolationLevel, QueryResult, Value};

fn with_dir(test: impl FnOnce(&Path)) {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("sable_arrays_{}_{id}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    test(&dir);
    let _ = std::fs::remove_dir_all(&dir);
}

fn open(dir: &Path) -> Database {
    Database::open(dir, EngineOptions::default()).unwrap()
}

/// Runs `test` with a table `t` of arrays.
fn with_db(test: impl FnOnce(&Database)) {
    with_dir(|dir| {
        let db = open(dir);
        db.execute(
            "CREATE TABLE t (id BIGINT PRIMARY KEY, n BIGINT[], s TEXT[]);
             INSERT INTO t VALUES
                (1, ARRAY[1, 2, 3], '{a,\"b c\",NULL,\"NULL\"}'),
                (2, '{3,NULL}', ARRAY['x']),
                (3, '{}', '{}'),
                (4, NULL, NULL);",
        )
        .unwrap();
        test(&db);
    });
}

/// Runs one query and returns its rows as text, with `|` between columns.
fn rows(db: &Database, sql: &str) -> Vec<String> {
    let mut results = db.execute(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    let (QueryResult::Rows { rows, .. } | QueryResult::Returning { rows, .. }) =
        results.pop().unwrap()
    else {
        panic!("no rows: {sql}");
    };
    rows.iter()
        .map(|r| {
            let fields: Vec<_> = r
                .iter()
                .map(|v| v.to_pg_text().unwrap_or_else(|| "?".into()))
                .collect();
            fields.join("|")
        })
        .collect()
}

fn check(db: &Database, cases: &[(&str, &[&str])]) {
    for (sql, expected) in cases {
        assert_eq!(rows(db, sql), *expected, "{sql}");
    }
}

fn check_errors(db: &Database, cases: &[(&str, &str)]) {
    for (sql, state) in cases {
        match db.execute(sql) {
            Ok(result) => panic!("no error: {sql}: {result:?}"),
            Err(e) => assert_eq!(e.sqlstate(), *state, "{sql}: {e}"),
        }
    }
}

#[test]
fn every_type_survives_reopening() {
    const COLUMNS: [(&str, &str); 8] = [
        ("BOOLEAN", "{t,NULL,f}"),
        ("BIGINT", "{-9223372036854775808,NULL,0}"),
        ("DOUBLE PRECISION", "{1.5,NULL,-Infinity}"),
        ("TEXT", r#"{ü,NULL,"NULL","","a \"b\" \\"}"#),
        ("DATE", "{2024-02-29,NULL}"),
        ("TIME", "{23:59:59.5,NULL}"),
        ("TIMESTAMP", "{\"2024-01-02 03:04:05\",NULL}"),
        ("TIMESTAMPTZ", "{\"2024-01-02 03:04:05+00\",NULL}"),
    ];
    with_dir(|dir| {
        let db = open(dir);
        for (idx, (ty, text)) in COLUMNS.iter().enumerate() {
            db.execute(&format!(
                "CREATE TABLE t{idx} (a {ty}[], b {ty}[] DEFAULT '{text}');
                 INSERT INTO t{idx} (a) VALUES ('{text}'), ('{{}}'), (NULL)"
            ))
            .unwrap();
        }
        db.engine().compact_all().unwrap();
        drop(db);
        let db = open(dir);
        for (idx, (_, text)) in COLUMNS.iter().enumerate() {
            let expected = [
                format!("{text}|{text}"),
                format!("{{}}|{text}"),
                format!("?|{text}"),
            ];
            assert_eq!(rows(&db, &format!("SELECT * FROM t{idx}")), expected);
            assert_eq!(
                rows(&db, &format!("SELECT count(*) FROM t{idx} WHERE a = b")),
                ["1"]
            );
        }
    });
}

/// Rows without arrays must have the same bytes as ever, and an array must not look like them.
#[test]
fn the_encoding_of_rows_is_fixed() {
    let old = [
        &[4, 0, 0, 0][..],
        &[0],
        &[1, 1],
        &[2, 5, 0, 0, 0, 0, 0, 0, 0],
        &[4, 2, 0, 0, 0, b'{', b'}'],
    ]
    .concat();
    let values = [
        Value::Null,
        Value::Boolean(true),
        Value::Int64(5),
        Value::Text("{}".into()),
    ];
    assert_eq!(encode_row(&values), old);
    assert_eq!(decode_row(&old).unwrap(), values);

    let array = |items| Value::Array(ArrayValue::new(DataType::Int64, items).unwrap());
    let new = [
        &[1, 0, 0, 0][..],
        &[0x42, 2, 0, 0, 0],
        &[2, 5, 0, 0, 0, 0, 0, 0, 0],
        &[0],
    ]
    .concat();
    let values = [array(vec![Value::Int64(5), Value::Null])];
    assert_eq!(encode_row(&values), new);
    assert_eq!(decode_row(&new).unwrap(), values);
    // An empty array keeps its type.
    let empty = encode_row(&[array(Vec::new())]);
    assert_eq!(
        decode_row(&empty).unwrap()[0].data_type(),
        DataType::Array(&DataType::Int64)
    );

    for broken in [
        // Cut off, a wrong element type, arrays in arrays and an array of NULL.
        new[..new.len() - 1].to_vec(),
        vec![1, 0, 0, 0, 0x42, 1, 0, 0, 0, 1, 1],
        vec![1, 0, 0, 0, 0x42, 1, 0, 0, 0, 0x42, 0, 0, 0, 0],
        vec![1, 0, 0, 0, 0x40, 0, 0, 0, 0],
        vec![1, 0, 0, 0, 0x42, 0xff, 0xff, 0xff, 0xff],
        vec![1, 0, 0, 0, 0x3f],
    ] {
        assert!(decode_row(&broken).is_err(), "{broken:?}");
    }
}

#[test]
fn arrays_are_compared() {
    with_db(|db| {
        check(
            db,
            &[
                ("SELECT id FROM t WHERE n = ARRAY[1, 2, 3]", &["1"]),
                ("SELECT id FROM t WHERE n = '{3,NULL}'", &["2"]),
                ("SELECT id FROM t WHERE n <> '{}' ORDER BY id", &["1", "2"]),
                ("SELECT id FROM t WHERE n = '{}'::BIGINT[]", &["3"]),
                ("SELECT id FROM t WHERE 3 = ANY(n) ORDER BY id", &["1", "2"]),
                ("SELECT id FROM t WHERE 'NULL' = ANY(s)", &["1"]),
                // With a NULL element the answer is unknown unless it is found.
                (
                    "SELECT id FROM t WHERE NOT 9 = ANY(n) ORDER BY id",
                    &["1", "3"],
                ),
                (
                    "SELECT id FROM t WHERE 9 <> ALL(n) ORDER BY id",
                    &["1", "3"],
                ),
                ("SELECT id FROM t WHERE id = ANY(n)", &["1"]),
                ("SELECT id FROM t ORDER BY n", &["3", "1", "2", "4"]),
                (
                    "SELECT DISTINCT n FROM (SELECT n FROM t UNION ALL SELECT n FROM t) q ORDER BY n",
                    &["{}", "{1,2,3}", "{3,NULL}", "?"],
                ),
                (
                    "SELECT n, count(*) FROM t GROUP BY n ORDER BY n",
                    &["{}|1", "{1,2,3}|1", "{3,NULL}|1", "?|1"],
                ),
                (
                    "SELECT a.id, b.id FROM t a JOIN t b ON a.n = b.n ORDER BY 1",
                    &["1|1", "2|2", "3|3"],
                ),
            ],
        );
        check_errors(
            db,
            &[
                ("SELECT id FROM t WHERE n = 1", "42804"),
                ("SELECT id FROM t WHERE n = s", "42804"),
                ("SELECT id FROM t WHERE 'a' = ANY(n)", "22P02"),
                ("SELECT id FROM t WHERE true = ANY(n)", "42804"),
                ("SELECT id FROM t WHERE 1 = ANY(id)", "42804"),
                ("SELECT id FROM t WHERE 1 + ANY(n)", "0A000"),
            ],
        );
    });
}

#[test]
fn elements_and_lengths() {
    with_db(|db| {
        check(
            db,
            &[
                (
                    "SELECT n[1], n[2], n[0], n[4], n[-1] FROM t WHERE id < 3 ORDER BY id",
                    &["1|2|?|?|?", "3|?|?|?|?"],
                ),
                (
                    "SELECT s[id] FROM t WHERE id = 2 OR s[2] = 'b c' ORDER BY id",
                    &["a", "?"],
                ),
                (
                    "SELECT array_length(n, 1), cardinality(n), array_upper(n, 1) FROM t ORDER BY id",
                    &["3|3|3", "2|2|2", "?|0|?", "?|?|?"],
                ),
                ("SELECT array_length(n, 2) FROM t WHERE id = 1", &["?"]),
                ("SELECT (ARRAY['a', 'b'])[2]", &["b"]),
                (
                    "SELECT unnest(n) FROM t WHERE id < 4 ORDER BY 1",
                    &["1", "2", "3", "3", "?"],
                ),
                ("SELECT x FROM unnest(ARRAY[3, 4]) AS x WHERE x > 3", &["4"]),
                (
                    "SELECT array_agg(id ORDER BY id DESC) FROM t",
                    &["{4,3,2,1}"],
                ),
                ("SELECT array_agg(id) FROM t WHERE id > 9", &["?"]),
                ("SELECT ARRAY[id, id + 1] FROM t WHERE id = 1", &["{1,2}"]),
                ("SELECT ARRAY[1, 2.5, NULL]", &["{1,2.5,NULL}"]),
                ("SELECT ARRAY[2.5, id] FROM t WHERE id = 1", &["{2.5,1}"]),
                (
                    "SELECT ARRAY[DATE '2024-01-01', TIMESTAMP '2024-01-01 05:00']",
                    &["{\"2024-01-01 00:00:00\",\"2024-01-01 05:00:00\"}"],
                ),
                ("SELECT ARRAY[NULL, NULL]", &["{NULL,NULL}"]),
                ("SELECT ARRAY['1', '2']::BIGINT[]", &["{1,2}"]),
                ("SELECT ARRAY[]::TEXT[]", &["{}"]),
                ("SELECT n::TEXT || '!' FROM t WHERE id = 1", &["{1,2,3}!"]),
            ],
        );
        check_errors(
            db,
            &[
                ("SELECT ARRAY[]", "42804"),
                ("SELECT ARRAY[1, 'x']", "22P02"),
                ("SELECT ARRAY[1, true]", "42804"),
                ("SELECT id[1] FROM t", "42804"),
                ("SELECT n[1:2:3] FROM t", "42601"),
                ("SELECT id[1:2] FROM t", "42804"),
                ("SELECT n['a':2] FROM t", "22P02"),
                ("SELECT n[1.5:2] FROM t", "42804"),
                ("SELECT unnest(n) FROM t ORDER BY id", "0A000"),
            ],
        );
    });
}

#[test]
fn rows_with_arrays_are_changed() {
    with_db(|db| {
        check(
            db,
            &[
                (
                    "UPDATE t SET n = '{7}', s = NULL WHERE 2 = ANY(n) RETURNING n, s",
                    &["{7}|?"],
                ),
                (
                    "INSERT INTO t SELECT id + 10, n, s FROM t WHERE id = 2 RETURNING *",
                    &["12|{3,NULL}|{x}"],
                ),
                (
                    "INSERT INTO t VALUES (2, '{8}', '{}') ON CONFLICT (id) DO UPDATE SET n = excluded.n RETURNING n",
                    &["{8}"],
                ),
                ("DELETE FROM t WHERE n = '{8}' RETURNING id", &["2"]),
            ],
        );
        db.execute("ALTER TABLE t ADD COLUMN d DATE[] DEFAULT '{2024-01-31}'")
            .unwrap();
        check(db, &[("SELECT d FROM t WHERE id = 1", &["{2024-01-31}"])]);
        check_errors(
            db,
            &[
                ("INSERT INTO t (id, n) VALUES (20, '{a}')", "22P02"),
                ("INSERT INTO t (id, n) VALUES (20, '{1')", "22P02"),
                ("INSERT INTO t (id, n) VALUES (20, 5)", "42804"),
                ("INSERT INTO t (id, n) VALUES (20, '{{1},{2,3}}')", "22P02"),
                ("INSERT INTO t (id, n) VALUES (20, '[2:3]={1,2}')", "0A000"),
            ],
        );
        check(db, &[("SELECT count(*) FROM t WHERE id = 20", &["0"])]);
    });
}

#[test]
fn some_types_have_no_arrays() {
    with_db(|db| {
        check_errors(
            db,
            &[
                ("CREATE TABLE k (a INTERVAL[])", "0A000"),
                ("CREATE TABLE k (a OID)", "0A000"),
            ],
        );
        assert_eq!(rows(db, "SHOW TABLES"), ["t"]);
    });
}

/// Arrays in all kinds of keys, also after reading them from a table file.
#[test]
fn arrays_are_keys() {
    with_dir(|dir| {
        let db = open(dir);
        db.execute(
            r#"CREATE TABLE k (a TEXT[], b BIGINT, c BIGINT[] UNIQUE, PRIMARY KEY (a, b));
               INSERT INTO k VALUES
                  ('{b}', 1, '{1}'), ('{}', 2, NULL), ('{a,NULL}', 3, NULL), ('{a}', 4, '{}'),
                  ('{a,b}', 5, '{1,NULL}'), ('{a,""}', 6, '{1,2}'), ('{NULL}', 7, '{NULL}'),
                  ('{a}', 5, '{2}');
               CREATE INDEX by_c ON k (c, b)"#,
        )
        .unwrap();
        let test = |db: &Database| {
            check(
                db,
                &[
                    (
                        "SELECT b FROM k ORDER BY a, b",
                        &["2", "4", "5", "6", "5", "3", "1", "7"],
                    ),
                    ("SELECT b FROM k WHERE a = '{a}' ORDER BY b", &["4", "5"]),
                    ("SELECT c FROM k WHERE a = '{a}' AND b = 5", &["{2}"]),
                    (
                        "SELECT b FROM k WHERE a > '{a}' AND a < '{a,NULL}' ORDER BY a",
                        &["6", "5"],
                    ),
                    (
                        "SELECT b FROM k WHERE a BETWEEN '{a,b}' AND '{b}' ORDER BY a",
                        &["5", "3", "1"],
                    ),
                    ("SELECT b FROM k WHERE c = '{1,NULL}'", &["5"]),
                    (
                        "SELECT c FROM k WHERE c >= '{1}' ORDER BY c",
                        &["{1}", "{1,2}", "{1,NULL}", "{2}", "{NULL}"],
                    ),
                    ("SELECT c FROM k WHERE c < '{1}'", &["{}"]),
                    ("SELECT b FROM k WHERE c IS NULL ORDER BY b", &["2", "3"]),
                ],
            );
            // The indexes are really used, and the same rows found without them.
            for (condition, scan) in [
                ("a = '{a}' AND b = 5", "PkPointScan"),
                ("a > '{a}'", "PkRangeScan"),
                ("c = '{1}'", "IndexScan"),
                ("c > '{1}'", "IndexScan"),
                ("c <= '{1,2}'", "IndexScan"),
                ("a < '{a,b}'", "PkRangeScan"),
            ] {
                let plan = rows(db, &format!("EXPLAIN SELECT b FROM k WHERE {condition}"));
                assert!(plan.concat().contains(scan), "{condition}: {plan:?}");
                let hidden = condition.replace("a ", "a[:] ").replace("c ", "c[:] ");
                assert_eq!(
                    rows(
                        db,
                        &format!("SELECT * FROM k WHERE {condition} ORDER BY a, b")
                    ),
                    rows(db, &format!("SELECT * FROM k WHERE {hidden} ORDER BY a, b")),
                );
            }
        };
        test(&db);
        check_errors(
            &db,
            &[
                ("INSERT INTO k VALUES ('{a}', 4, '{9}')", "23505"),
                ("INSERT INTO k VALUES ('{z}', 1, '{1,NULL}')", "23505"),
                ("INSERT INTO k VALUES ('{z}', 1, '{}')", "23505"),
                ("INSERT INTO k VALUES (NULL, 1, '{9}')", "23502"),
                ("SELECT b FROM k WHERE c = '{a}'", "22P02"),
                ("SELECT b FROM k WHERE c = a", "42804"),
                ("CREATE UNIQUE INDEX i ON k (a)", "23505"),
            ],
        );
        db.engine().compact_all().unwrap();
        drop(db);
        let db = open(dir);
        test(&db);
        check(
            &db,
            &[
                (
                    "INSERT INTO k VALUES ('{q}', 1, '{1}') ON CONFLICT (c) DO UPDATE SET b = 10
                     RETURNING a, b",
                    &["{b}|10"],
                ),
                (
                    "UPDATE k SET c = c || 7, a = a || 'x'::TEXT WHERE c = '{}' RETURNING a, c",
                    &["{a,x}|{7}"],
                ),
                (
                    "DELETE FROM k WHERE c > '{1,2}' RETURNING b",
                    &["5", "5", "4", "7"],
                ),
                ("SELECT b FROM k WHERE c = '{7}'", &[]),
                ("SELECT b FROM k ORDER BY b", &["2", "3", "6", "10"]),
                // The old values are free again.
                ("INSERT INTO k VALUES ('{a}', 4, '{}') RETURNING b", &["4"]),
            ],
        );
        db.execute("CREATE TABLE u (id BIGINT PRIMARY KEY); INSERT INTO u VALUES (1)")
            .unwrap();
        db.execute("ALTER TABLE u ADD COLUMN x DATE[] UNIQUE DEFAULT '{2024-01-31}'")
            .unwrap();
        check_errors(&db, &[("INSERT INTO u VALUES (2)", "23505")]);
        check(
            &db,
            &[(
                "SELECT o.opcname, pg_get_indexdef(i.indexrelid) FROM pg_index i
                 JOIN pg_opclass o ON o.oid = ANY(i.indclass) WHERE i.indrelid = 'u'::regclass
                 ORDER BY 1",
                &[
                    "array_ops|CREATE UNIQUE INDEX __uniq_u_x ON public.u USING btree (x)",
                    "int8_ops|CREATE UNIQUE INDEX u_pkey ON public.u USING btree (id)",
                ],
            )],
        );
    });
}

#[test]
fn any_and_all_take_every_comparison() {
    with_db(|db| {
        check(
            db,
            &[
                ("SELECT id FROM t WHERE 1 < ANY(n) ORDER BY id", &["1", "2"]),
                ("SELECT id FROM t WHERE 4 > ALL(n) ORDER BY id", &["1", "3"]),
                (
                    "SELECT id FROM t WHERE 1 <= SOME(n) AND 2 >= any(n)",
                    &["1"],
                ),
                (
                    "SELECT 1 <> ANY(ARRAY[1, 1]), 1 <> ANY(ARRAY[1, 2])",
                    &["f|t"],
                ),
                (
                    "SELECT 1 = ALL(ARRAY[1, 1]), 1 = ALL(ARRAY[1, 2])",
                    &["t|f"],
                ),
                // What PostgreSQL gives for NULL and for empty arrays.
                (
                    "SELECT 1 < ANY('{0,NULL}'), 1 < ANY('{2,NULL}'), 1 < ALL('{0,NULL}'),
                            1 < ALL('{2,NULL}')",
                    &["?|t|f|?"],
                ),
                (
                    "SELECT NULL < ANY('{}'::BIGINT[]), NULL < ALL('{}'::BIGINT[]),
                            1 < ANY(NULL::BIGINT[]), NULL::BIGINT < ALL('{1}')",
                    &["f|t|?|?"],
                ),
                (
                    "SELECT 1.5 < ALL(ARRAY[2, 3]), 'b' > ALL('{a,b}')",
                    &["t|f"],
                ),
                (
                    "SELECT '2024-01-02' > ALL(ARRAY[DATE '2024-01-01'])",
                    &["t"],
                ),
                // Queries are the same as arrays of their rows.
                (
                    "SELECT id FROM t WHERE id >= ALL(SELECT id FROM t) OR id < ANY(SELECT 2)
                     ORDER BY id",
                    &["1", "4"],
                ),
                (
                    "SELECT id FROM t WHERE id > ALL(SELECT u.id FROM t u WHERE u.id < t.id)
                     AND id <> ANY(SELECT NULL::BIGINT UNION ALL SELECT 4) ORDER BY id",
                    &["1", "2", "3"],
                ),
            ],
        );
        check_errors(
            db,
            &[
                ("SELECT 1 < ANY(1)", "42804"),
                ("SELECT 1 < ANY(s) FROM t", "42804"),
                ("SELECT n < ANY(n) FROM t", "0A000"),
                ("SELECT 'a' < ANY(n) FROM t", "22P02"),
                ("SELECT 1 < ANY(SELECT id, id FROM t)", "42601"),
            ],
        );
    });
}

#[test]
fn slices_are_cut_at_the_ends() {
    with_db(|db| {
        check(
            db,
            &[
                (
                    "SELECT n[1:2], n[2:], n[:1], n[:], s[2:3] FROM t ORDER BY id",
                    &[
                        "{1,2}|{2,3}|{1}|{1,2,3}|{\"b c\",NULL}",
                        "{3,NULL}|{NULL}|{3}|{3,NULL}|{}",
                        "{}|{}|{}|{}|{}",
                        "?|?|?|?|?",
                    ],
                ),
                (
                    "SELECT n[-5:1], n[3:9], n[4:9], n[2:1], n[NULL:2], n[1:NULL], (n[2:3])[1]
                     FROM t WHERE id = 1",
                    &["{1}|{3}|{}|{}|?|?|2"],
                ),
                ("SELECT n[id:id + 1] FROM t WHERE id = 1", &["{1,2}"]),
                ("SELECT n[1::BIGINT:2] FROM t WHERE id = 1", &["{1,2}"]),
                (
                    "SELECT n[-9223372036854775807:9223372036854775807] FROM t WHERE id = 1",
                    &["{1,2,3}"],
                ),
                ("SELECT id FROM t WHERE n[1:1] = '{3}'", &["2"]),
            ],
        );
    });
}

#[test]
fn arrays_are_joined() {
    with_db(|db| {
        check(
            db,
            &[
                (
                    "SELECT n || n, n || 9, 0 || n FROM t ORDER BY id",
                    &[
                        "{1,2,3,1,2,3}|{1,2,3,9}|{0,1,2,3}",
                        "{3,NULL,3,NULL}|{3,NULL,9}|{0,3,NULL}",
                        "{}|{9}|{0}",
                        "?|{9}|{0}",
                    ],
                ),
                // An untyped literal is an array, also NULL.
                (
                    "SELECT n || '{4}', n || NULL, NULL || n, n || NULL::BIGINT FROM t WHERE id = 1",
                    &["{1,2,3,4}|{1,2,3}|{1,2,3}|{1,2,3,NULL}"],
                ),
                (
                    "SELECT s || 'z'::TEXT, s || ARRAY['{}'] FROM t WHERE id = 2",
                    &["{x,z}|{x,\"{}\"}"],
                ),
                (
                    "SELECT ARRAY[1, 2] || 2.5, ARRAY[1.5] || ARRAY[2]",
                    &["{1,2,2.5}|{1.5,2}"],
                ),
                (
                    "SELECT array_append(n, 4), array_prepend(0, n), array_cat(n, '{5}')
                     FROM t WHERE id = 1",
                    &["{1,2,3,4}|{0,1,2,3}|{1,2,3,5}"],
                ),
                (
                    "SELECT array_append(NULL::BIGINT[], 1), array_append('{1}'::BIGINT[], NULL)",
                    &["{1}|{1,NULL}"],
                ),
                (
                    "SELECT array_remove(ARRAY[1, 2, 1, NULL], 1), array_remove(ARRAY[1, NULL], NULL),
                            array_remove(NULL::BIGINT[], 1)",
                    &["{2,NULL}|{1}|?"],
                ),
                (
                    "SELECT array_position(s, 'NULL'), array_position(s, NULL),
                            array_position(s, 'q'), array_position(ARRAY[1, 2, 1], 1, 2),
                            array_positions(ARRAY[1, 2, 1], 1) FROM t WHERE id = 1",
                    &["4|3|?|3|{1,3}"],
                ),
                (
                    "SELECT array_to_string(s, ', '), array_to_string(s, '-', '*') FROM t
                     WHERE id < 4 ORDER BY id",
                    &["a, b c, NULL|a-b c-*-NULL", "x|x", "|"],
                ),
                ("SELECT ARRAY(SELECT id FROM t ORDER BY id DESC)", &["{4,3,2,1}"]),
                ("SELECT ARRAY(SELECT id FROM t WHERE id > 9) || 1", &["{1}"]),
                (
                    "SELECT id, array(SELECT x * t.id FROM unnest(t.n) x) FROM t ORDER BY id",
                    &["1|{1,2,3}", "2|{6,NULL}", "3|{}", "4|{}"],
                ),
                ("SELECT array_agg(id) || 9 FROM t", &["{1,2,3,4,9}"]),
                ("SELECT unnest(n || 7) FROM t WHERE id = 3", &["7"]),
            ],
        );
        db.execute("UPDATE t SET n = n || 5, s = array_remove(s, 'a') WHERE id = 1")
            .unwrap();
        check(
            db,
            &[(
                "SELECT n, s FROM t WHERE id = 1",
                &["{1,2,3,5}|{\"b c\",NULL,\"NULL\"}"],
            )],
        );
        check_errors(
            db,
            &[
                ("SELECT n || s FROM t", "42804"),
                ("SELECT n || true FROM t", "42804"),
                ("SELECT n || '4' FROM t", "22P02"),
                ("SELECT array_append(id, 1) FROM t", "42804"),
                ("SELECT array_append(n) FROM t", "42601"),
                ("SELECT array_append(n, n) FROM t", "0A000"),
                ("SELECT array_position(n, 1, NULL) FROM t", "22004"),
                ("SELECT array_cat('{1}', '{2}')", "42804"),
                ("SELECT ARRAY(SELECT n FROM t)", "2202E"),
                ("SELECT ARRAY(SELECT id, id FROM t)", "42601"),
                ("SELECT \"@>\"(n, n) FROM t", "42601"),
            ],
        );
    });
}

#[test]
fn arrays_contain_and_overlap() {
    with_db(|db| {
        check(
            db,
            &[
                (
                    "SELECT id FROM t WHERE n @> ARRAY[3] ORDER BY id",
                    &["1", "2"],
                ),
                ("SELECT id FROM t WHERE n @> '{3,1,3}'", &["1"]),
                (
                    "SELECT id FROM t WHERE n @> '{}' ORDER BY id",
                    &["1", "2", "3"],
                ),
                (
                    "SELECT id FROM t WHERE n <@ '{1,2,3,4}' ORDER BY id",
                    &["1", "3"],
                ),
                ("SELECT id FROM t WHERE '{b c}' <@ s", &["1"]),
                ("SELECT id FROM t WHERE n && '{2,9}'", &["1"]),
                // NULL is not equal to NULL.
                (
                    "SELECT ARRAY[1, NULL] @> ARRAY[1, NULL], ARRAY[NULL, 1] && ARRAY[NULL, 2],
                            ARRAY[1] @> NULL, ARRAY[1] && '{}'",
                    &["f|f|?|f"],
                ),
                ("SELECT ARRAY[1.0, 2.5] @> ARRAY[1]", &["t"]),
                // Binds like `||`, and stronger than a comparison.
                ("SELECT ARRAY[1] || 2 @> ARRAY[2] = true", &["t"]),
            ],
        );
        check_errors(
            db,
            &[
                ("SELECT n @> s FROM t", "42804"),
                ("SELECT n @> 1 FROM t", "42804"),
                ("SELECT n && 'x' FROM t", "22P02"),
                ("SELECT '{1}' @> '{1}'", "42804"),
            ],
        );
    });
}

#[test]
fn series_and_joined_texts() {
    with_db(|db| {
        check(
            db,
            &[
                (
                    "SELECT string_agg(x, ', ' ORDER BY x DESC), string_agg(x, '') FROM unnest(ARRAY['a', NULL, 'b']) x",
                    &["b, a|ab"],
                ),
                (
                    "SELECT string_agg(DISTINCT x, '-') FROM unnest('{b,a,b}'::TEXT[]) x",
                    &["a-b"],
                ),
                (
                    "SELECT string_agg(NULL::TEXT, ','), string_agg('a', ',') FROM t WHERE id > 9",
                    &["?|?"],
                ),
                ("SELECT string_agg(NULL::TEXT, ',') FROM t", &["?"]),
                ("SELECT n FROM generate_series(1, 3) n", &["1", "2", "3"]),
                ("SELECT * FROM generate_series(5, 1, -2)", &["5", "3", "1"]),
                ("SELECT count(*) FROM generate_series(2, 1) n", &["0"]),
                (
                    "SELECT count(*) FROM pg_catalog.generate_series(1, NULL) n",
                    &["0"],
                ),
                (
                    "SELECT n FROM generate_series(9223372036854775806, 9223372036854775807) n",
                    &["9223372036854775806", "9223372036854775807"],
                ),
                (
                    "SELECT count(*) FROM generate_series(1, 1000000) n",
                    &["1000000"],
                ),
            ],
        );
        check_errors(
            db,
            &[
                ("SELECT string_agg(id, ',') FROM t", "42804"),
                ("SELECT string_agg(s[1]) FROM t", "42601"),
                ("SELECT * FROM generate_series(1, 2, 0) n", "22023"),
                ("SELECT * FROM generate_series(1, 1000001) n", "54000"),
                (
                    "SELECT * FROM generate_series(-9223372036854775807, 9223372036854775807) n",
                    "54000",
                ),
                ("SELECT * FROM generate_series(1.5, 2) n", "42804"),
            ],
        );
    });
}

#[test]
fn parameters_of_array_functions_have_types() {
    const INTS: DataType = DataType::Array(&DataType::Int64);
    const TEXTS: DataType = DataType::Array(&DataType::Text);
    with_db(|db| {
        let mut session = db.session();
        let ints = |items: &[i64]| {
            let items = items.iter().map(|n| Value::Int64(*n)).collect();
            Value::Array(ArrayValue::new(DataType::Int64, items).unwrap())
        };
        for (expr, types, params, expected) in [
            ("n || $1", vec![INTS], vec![ints(&[4])], "{1,2,3,4}"),
            ("n @> $1", vec![INTS], vec![ints(&[1])], "t"),
            (
                "$1 < ALL(n)",
                vec![DataType::Int64],
                vec![Value::Int64(0)],
                "t",
            ),
            ("id < ANY($1)", vec![INTS], vec![ints(&[0, 1])], "f"),
            (
                "array_append(n, $1)",
                vec![DataType::Int64],
                vec![Value::Int64(4)],
                "{1,2,3,4}",
            ),
            (
                "n[$1:$2]",
                vec![DataType::Int64; 2],
                vec![Value::Int64(2), Value::Int64(3)],
                "{2,3}",
            ),
            ("s && $1", vec![TEXTS], vec![Value::Null], "?"),
        ] {
            let sql = format!("SELECT {expr} FROM t WHERE id = 1");
            let stmt = parse_sql(&sql).unwrap().remove(0);
            assert_eq!(session.param_types(&stmt, &[]).unwrap(), types, "{sql}");
            let result = session.execute_stmt(&stmt, &params).unwrap();
            let QueryResult::Rows { rows, .. } = result else {
                panic!("no rows: {sql}");
            };
            let found = rows[0][0].to_pg_text().unwrap_or_else(|| "?".into());
            assert_eq!(found, expected, "{sql}");
        }
        // Parameters that the client declared as an element are not read as arrays.
        for (sql, param, expected) in [
            (
                "SELECT n || $1 FROM t WHERE id = 1",
                Value::Int64(4),
                "{1,2,3,4}",
            ),
            (
                "SELECT s || $1 FROM t WHERE id = 2",
                Value::Text("{y}".into()),
                "{x,\"{y}\"}",
            ),
        ] {
            let stmt = parse_sql(sql).unwrap().remove(0);
            let types = session.param_types(&stmt, &[param.data_type()]).unwrap();
            assert_eq!(types, [param.data_type()]);
            let result = session.execute_stmt(&stmt, &[param]).unwrap();
            let QueryResult::Rows { rows, .. } = result else {
                panic!("no rows: {sql}");
            };
            assert_eq!(rows[0][0].to_pg_text().unwrap(), expected, "{sql}");
        }
    });
}

#[test]
fn arrays_with_more_dimensions() {
    with_dir(|dir| {
        let db = open(dir);
        db.execute(
            "CREATE TABLE m (id INT PRIMARY KEY, a BIGINT[][], s TEXT[3][3]);
             INSERT INTO m VALUES (1, '{{1,2,3},{4,5,6}}', ARRAY[['a', NULL], ['b c', 'd']]),
                                  (2, '{{{1},{2}}}', '{x}'), (3, '{}', NULL)",
        )
        .unwrap();
        db.engine().compact_all().unwrap();
        drop(db);
        let db = open(dir);
        check(
            &db,
            &[
                (
                    "SELECT a, s FROM m ORDER BY id",
                    &[
                        "{{1,2,3},{4,5,6}}|{{a,NULL},{\"b c\",d}}",
                        "{{{1},{2}}}|{x}",
                        "{}|?",
                    ],
                ),
                // Subscripts, which give NULL unless there is one for each dimension.
                (
                    "SELECT a[2][3], a[1][1], a[2], a[3][1], a[1][4], a[0][1], a[1][2][1] FROM m ORDER BY id",
                    &["6|1|?|?|?|?|?", "?|?|?|?|?|?|2", "?|?|?|?|?|?|?"],
                ),
                // Slices, where a single number stands for all up to it.
                (
                    "SELECT a[2:2], a[:][2:], a[2:][1:2], a[1:2][1], a[3:4], a[1:2][1:2][1:1] FROM m WHERE id = 1",
                    &["{{4,5,6}}|{{2,3},{5,6}}|{{4,5}}|{{1},{4}}|{}|{}"],
                ),
                (
                    "SELECT array_ndims(a), array_dims(a), array_length(a, 1), array_length(a, 2), array_lower(a, 2), array_upper(a, 3), cardinality(a) FROM m ORDER BY id",
                    &[
                        "2|[1:2][1:3]|2|3|1|?|6",
                        "3|[1:1][1:2][1:1]|1|2|1|1|2",
                        "?|?|?|?|?|?|0",
                    ],
                ),
                // Arrays of arrays, whose elements get one type.
                ("SELECT ARRAY[ARRAY[1, 2], ARRAY[3, 4]]", &["{{1,2},{3,4}}"]),
                ("SELECT ARRAY[[1, 2.5], [3, NULL]]", &["{{1,2.5},{3,NULL}}"]),
                (
                    "SELECT ARRAY[ARRAY[1, 'a'], ARRAY[NULL, '2']]::TEXT[][]",
                    &["{{1,a},{NULL,2}}"],
                ),
                ("SELECT ARRAY[ARRAY[1], ARRAY[2.5]]", &["{{1},{2.5}}"]),
                (
                    "SELECT ARRAY[a, a] FROM m WHERE id = 2",
                    &["{{{{1},{2}}},{{{1},{2}}}}"],
                ),
                (
                    "SELECT '{{1,2},{3,4}}'::TEXT[] = ARRAY[['1','2'],['3','4']]",
                    &["t"],
                ),
                (
                    "SELECT array_agg(x) FROM (SELECT ARRAY[id, 7] AS x FROM m ORDER BY id) q",
                    &["{{1,7},{2,7},{3,7}}"],
                ),
                (
                    "SELECT ARRAY(SELECT ARRAY[id] FROM m ORDER BY id)",
                    &["{{1},{2},{3}}"],
                ),
                // All elements count for these, whatever the dimensions.
                ("SELECT id FROM m WHERE 5 = ANY(a)", &["1"]),
                (
                    "SELECT unnest(a) FROM m WHERE id = 1 AND a @> '{6,1}'",
                    &["1", "2", "3", "4", "5", "6"],
                ),
                (
                    "SELECT array_to_string(a, '-') FROM m WHERE id = 1",
                    &["1-2-3-4-5-6"],
                ),
                // Joining rows, and a single row.
                ("SELECT ARRAY[[1, 2]] || ARRAY[[3, 4]]", &["{{1,2},{3,4}}"]),
                ("SELECT ARRAY[[1, 2]] || ARRAY[3, 4]", &["{{1,2},{3,4}}"]),
                ("SELECT ARRAY[1, 2] || ARRAY[[3, 4]]", &["{{1,2},{3,4}}"]),
                ("SELECT ARRAY[[1, 2]] || '{}'::INT[]", &["{{1,2}}"]),
                // The dimensions count when comparing, but only after the elements.
                (
                    "SELECT '{{1,2}}'::INT[] = '{1,2}', '{{1,2}}'::INT[] > '{1,2}', '{{1},{2}}'::INT[] < '{{1,3}}'",
                    &["f|t|t"],
                ),
                (
                    "SELECT count(*) FROM m WHERE a = '{{1,2,3},{4,5,6}}'",
                    &["1"],
                ),
                (
                    "SELECT count(DISTINCT x) FROM (SELECT '{{1,2}}'::INT[] AS x UNION ALL SELECT '{1,2}'::INT[] UNION ALL SELECT '{{1,2}}'::INT[]) q",
                    &["2"],
                ),
            ],
        );
        check_errors(
            &db,
            &[
                ("SELECT ARRAY[[1, 2], [3]]", "2202E"),
                ("SELECT ARRAY[ARRAY[1], ARRAY[]::INT[]]", "2202E"),
                ("SELECT ARRAY[[1], 2]", "42804"),
                ("SELECT ARRAY[[]]", "42804"),
                ("SELECT ARRAY[[1, 2]] || ARRAY[[3]]", "2202E"),
                ("SELECT array_append(a, 1) FROM m WHERE id = 1", "2202E"),
                ("SELECT array_position(a, 1) FROM m WHERE id = 1", "0A000"),
                ("SELECT '{{{{{{{1}}}}}}}'::INT[]", "54000"),
                ("SELECT ARRAY[[[[[[[1]]]]]]]", "54000"),
                ("SELECT a[1][1][1][1][1][1][1] FROM m", "54000"),
            ],
        );
    });
}

/// All arrays here have the same elements or begin with them, so only the dimensions keep them
/// apart.
const SHAPES: [&str; 8] = [
    "{}",
    "{1}",
    "{{1}}",
    "{{{1}}}",
    "{1,2}",
    "{{1,2}}",
    "{{1},{2}}",
    "{1,2,3}",
];

#[test]
fn arrays_with_more_dimensions_are_keys() {
    with_dir(|dir| {
        let db = open(dir);
        db.execute(
            "CREATE TABLE k (a INT[] PRIMARY KEY, n INT, u INT[] UNIQUE);
             CREATE TABLE c (a INT[], n INT, PRIMARY KEY (a, n));
             CREATE TABLE plain (n INT, a INT[]);",
        )
        .unwrap();
        // Not in their order.
        for n in [5, 2, 7, 0, 3, 6, 1, 4] {
            let a = SHAPES[n];
            db.execute(&format!(
                "INSERT INTO k VALUES ('{a}', {n}, '{a}');
                 INSERT INTO c VALUES ('{a}', 1), ('{a}', 2);
                 INSERT INTO plain VALUES ({n}, '{a}')"
            ))
            .unwrap();
        }
        // On rows that exist.
        db.execute("CREATE INDEX plain_a ON plain (a, n)").unwrap();
        let test = |db: &Database| {
            for (i, a) in SHAPES.iter().enumerate() {
                for (op, from, to) in [
                    ("=", i, i + 1),
                    ("<", 0, i),
                    ("<=", 0, i + 1),
                    (">", i + 1, SHAPES.len()),
                    (">=", i, SHAPES.len()),
                ] {
                    let expected: Vec<_> = (from..to).map(|n| n.to_string()).collect();
                    for (table, column) in [("k", "a"), ("k", "u"), ("plain", "a")] {
                        let sql = format!(
                            "SELECT n FROM {table} WHERE {column} {op} '{a}' ORDER BY {column}"
                        );
                        assert_eq!(rows(db, &sql), expected, "{sql}");
                        let plan = rows(db, &format!("EXPLAIN {sql}")).concat();
                        assert!(!plan.contains("SeqScan"), "{sql}: {plan}");
                    }
                    // By the first column of a key with two.
                    let sql = format!("SELECT a FROM c WHERE a {op} '{a}' AND n = 2 ORDER BY a");
                    assert_eq!(rows(db, &sql), SHAPES[from..to], "{sql}");
                }
                for (j, b) in SHAPES.iter().enumerate().skip(i) {
                    let sql =
                        format!("SELECT n FROM plain WHERE a BETWEEN '{a}' AND '{b}' ORDER BY a");
                    let expected: Vec<_> = (i..=j).map(|n| n.to_string()).collect();
                    assert_eq!(rows(db, &sql), expected, "{sql}");
                }
                check_errors(
                    db,
                    &[
                        (
                            &format!("INSERT INTO k VALUES ('{a}', 9, '{{9}}')"),
                            "23505",
                        ),
                        (
                            &format!("INSERT INTO k VALUES ('{{9}}', 9, '{a}')"),
                            "23505",
                        ),
                        (&format!("INSERT INTO c VALUES ('{a}', 2)"), "23505"),
                    ],
                );
            }
        };
        test(&db);
        db.engine().compact_all().unwrap();
        drop(db);
        let db = open(dir);
        test(&db);

        check(
            &db,
            &[
                (
                    "INSERT INTO k VALUES ('{9}', 9, '{{1,2}}') ON CONFLICT (u) DO UPDATE SET n = 50 RETURNING a",
                    &["{{1,2}}"],
                ),
                (
                    "INSERT INTO k VALUES ('{{1}}', 9, '{9}') ON CONFLICT (a) DO UPDATE SET n = 20 RETURNING u",
                    &["{{1}}"],
                ),
                (
                    "INSERT INTO k VALUES ('{{1}}', 9, '{9}') ON CONFLICT DO NOTHING RETURNING u",
                    &[],
                ),
                (
                    "UPDATE k SET a = '{{7},{8}}', u = '{{7,8}}' WHERE a = '{{1},{2}}' RETURNING n",
                    &["6"],
                ),
                (
                    "SELECT n FROM k WHERE a = '{{1},{2}}' OR u = '{{1},{2}}'",
                    &[],
                ),
                ("SELECT n FROM k WHERE u = '{{7,8}}'", &["6"]),
                ("DELETE FROM k WHERE u = '{1,2}' RETURNING a", &["{1,2}"]),
                ("DELETE FROM k WHERE a < '{{1}}' RETURNING n", &["0", "1"]),
                ("SELECT n FROM k ORDER BY a", &["20", "3", "50", "7", "6"]),
                // The old values are free again.
                (
                    "INSERT INTO k VALUES ('{{1},{2}}', 6, '{{1},{2}}') RETURNING n",
                    &["6"],
                ),
                ("DELETE FROM c WHERE a = '{1}' RETURNING n", &["1", "2"]),
                ("SELECT count(*) FROM c WHERE a = '{{1}}'", &["2"]),
            ],
        );
        check_errors(&db, &[("CREATE UNIQUE INDEX i ON c (a)", "23505")]);
        // Deleting all rows leaves nothing behind in the indexes.
        db.execute("DELETE FROM k; DELETE FROM c; DELETE FROM plain")
            .unwrap();
        let mut tx = db.begin(IsolationLevel::SnapshotIsolation).unwrap();
        let rest = tx.scan(Some(&[NS_ROW]), Some(&[NS_UNIQUE_SENTINEL + 1]));
        assert!(rest.unwrap().is_empty());
        db.rollback(tx);
    });
}

#[test]
fn foreign_keys_with_more_dimensions() {
    with_dir(|dir| {
        let db = open(dir);
        db.execute(
            "CREATE TABLE p (a INT[] PRIMARY KEY, u INT[] UNIQUE);
             INSERT INTO p VALUES ('{1,2}', '{1,2}'), ('{{1,2}}', '{{1},{2}}');
             CREATE TABLE c (n INT PRIMARY KEY,
                 a INT[] REFERENCES p ON DELETE CASCADE ON UPDATE CASCADE,
                 u INT[] REFERENCES p (u));
             CREATE INDEX c_a ON c (a, n);
             INSERT INTO c VALUES (1, '{1,2}', NULL), (2, '{{1,2}}', NULL), (3, NULL, '{{1},{2}}')",
        )
        .unwrap();
        check_errors(
            &db,
            &[
                ("INSERT INTO c VALUES (4, '{{1},{2}}', NULL)", "23503"),
                ("INSERT INTO c VALUES (4, NULL, '{{1,2}}')", "23503"),
                ("UPDATE p SET u = '{{1,2}}' WHERE a = '{{1,2}}'", "23503"),
            ],
        );
        db.execute("UPDATE p SET a = '{{3,4}}' WHERE a = '{{1,2}}'")
            .unwrap();
        check(
            &db,
            &[("SELECT a FROM c ORDER BY n", &["{1,2}", "{{3,4}}", "?"])],
        );
        // Only what refers to this one goes too.
        db.execute(
            "UPDATE p SET a = '{{1,2}}' WHERE a = '{{3,4}}'; DELETE FROM p WHERE a = '{1,2}'",
        )
        .unwrap();
        check(&db, &[("SELECT n FROM c ORDER BY n", &["2", "3"])]);
    });
}

/// Returns the type tag of the first column `a` in the stored definition of a table.
fn tag_of_a(db: &Database, table: &str) -> u8 {
    let mut tx = db.begin(IsolationLevel::SnapshotIsolation).unwrap();
    let bytes = tx.get(&catalog_table_key(table)).unwrap().unwrap();
    db.rollback(tx);
    // The id, the name, a flag, the number of columns, and the name of the first one.
    bytes[4 + 4 + table.len() + 1 + 4 + 4 + 1]
}

/// Earlier versions refuse tables with this tag. They can still read the others.
#[test]
fn only_tables_with_nested_keys_are_marked() {
    const PLAIN: u8 = DataType::Array(&DataType::Int64).tag();
    const MARKED: u8 = PLAIN | 0x80;
    assert!(DataType::from_tag(MARKED).is_err());
    with_dir(|dir| {
        let db = open(dir);
        db.execute(
            "CREATE TABLE k (a INT[] PRIMARY KEY, b INT[]);
             INSERT INTO k VALUES ('{1}', '{{1}}');
             CREATE TABLE l (a INT[], b INT);
             INSERT INTO l VALUES ('{{1}}', 1)",
        )
        .unwrap();
        assert_eq!((tag_of_a(&db, "k"), tag_of_a(&db, "l")), (PLAIN, PLAIN));
        for (undone, table) in [
            ("INSERT INTO k VALUES ('{{1}}', NULL)", "k"),
            ("CREATE INDEX l_a ON l (a)", "l"),
        ] {
            db.execute(&format!(
                "BEGIN; SAVEPOINT s; {undone}; ROLLBACK TO s; COMMIT"
            ))
            .unwrap();
            assert_eq!(tag_of_a(&db, table), PLAIN, "{undone}");
            db.execute(undone).unwrap();
            assert_eq!(tag_of_a(&db, table), MARKED, "{undone}");
        }
        // Later changes keep the mark.
        db.execute(
            "DELETE FROM k WHERE a = '{1}'; ALTER TABLE k ADD COLUMN c INT[] DEFAULT '{{2}}' UNIQUE; DROP INDEX l_a;
             ALTER TABLE l RENAME TO m",
        )
        .unwrap();
        drop(db);
        let db = open(dir);
        assert_eq!((tag_of_a(&db, "k"), tag_of_a(&db, "m")), (MARKED, MARKED));
        check(&db, &[("SELECT c FROM k WHERE c = '{{2}}'", &["{{2}}"])]);

        // UPDATE marks it too.
        db.execute("CREATE TABLE n (a INT[] UNIQUE); INSERT INTO n VALUES ('{1}')")
            .unwrap();
        db.execute("UPDATE n SET a = '{{1}}'").unwrap();
        assert_eq!(tag_of_a(&db, "n"), MARKED);
    });
}

#[test]
fn single_elements_are_assigned() {
    with_db(|db| {
        db.execute("CREATE TABLE e (id INT PRIMARY KEY, n INT[], f FLOAT[])")
            .unwrap();
        db.execute("INSERT INTO e VALUES (1, '{1,2,3}', NULL), (2, '{{1,2},{3,4}}', '{1.5}')")
            .unwrap();
        check(
            db,
            &[
                (
                    "UPDATE e SET n[2] = 20 WHERE id = 1 RETURNING n",
                    &["{1,20,3}"],
                ),
                // Several at once, each on top of the ones before it.
                (
                    "UPDATE e SET n[1] = n[3], n[3] = n[1] WHERE id = 1 RETURNING n",
                    &["{3,20,1}"],
                ),
                (
                    "UPDATE e SET n[5] = '9' WHERE id = 1 RETURNING n",
                    &["{3,20,1,NULL,9}"],
                ),
                (
                    "UPDATE e SET n[1] = NULL WHERE id = 1 RETURNING n",
                    &["{NULL,20,1,NULL,9}"],
                ),
                (
                    "UPDATE e SET n[id][1 + 1] = 7 WHERE id = 2 RETURNING n",
                    &["{{1,2},{3,7}}"],
                ),
                (
                    "UPDATE e SET f[2] = 2 WHERE id = 1 RETURNING f",
                    &["{NULL,2}"],
                ),
                ("UPDATE e SET n = NULL WHERE id = 1 RETURNING n", &["?"]),
                (
                    "UPDATE e SET n[1][1] = 4 WHERE id = 1 RETURNING n",
                    &["{{4}}"],
                ),
                (
                    "INSERT INTO e VALUES (2, '{5}') ON CONFLICT (id) DO UPDATE SET n[1][1] = excluded.n[1] RETURNING n",
                    &["{{5,2},{3,7}}"],
                ),
            ],
        );
        check_errors(
            db,
            &[
                ("UPDATE e SET f[0] = 1", "0A000"),
                ("UPDATE e SET f[NULL] = 1", "22004"),
                ("UPDATE e SET f[1000001] = 1", "54000"),
                ("UPDATE e SET n[3][1] = 1 WHERE id = 2", "2202E"),
                ("UPDATE e SET n[1] = 1 WHERE id = 2", "2202E"),
                ("UPDATE e SET n[1] = 'x'", "22P02"),
                ("UPDATE e SET id[1] = 1", "42804"),
                ("UPDATE e SET n[1] = 1, n = '{}'", "42601"),
            ],
        );
        check(db, &[("SELECT n FROM e WHERE id = 2", &["{{5,2},{3,7}}"])]);
    });
}

#[test]
fn slices_are_assigned() {
    with_db(|db| {
        db.execute("CREATE TABLE e (id INT PRIMARY KEY, n INT[], f FLOAT[])")
            .unwrap();
        db.execute("INSERT INTO e VALUES (1, '{1,2,3}', NULL), (2, '{{1,2},{3,4}}', '{1.5}')")
            .unwrap();
        let one = |set: &str, column: &str, expected: &str| {
            let sql = format!("UPDATE e SET {set} WHERE id = 1 RETURNING {column}");
            check(db, &[(&sql, &[expected])]);
        };
        one("n[2:3] = '{20,30}'", "n", "{1,20,30}");
        // More elements than needed are left out.
        one("n[:2] = ARRAY[7,8,9]", "n", "{7,8,30}");
        one("n[2:] = ARRAY[2.5,3.5]", "n", "{7,3,4}");
        one("n[5:6] = '{5,6}'", "n", "{7,3,4,NULL,5,6}");
        one(
            "n[1:1] = '{1}', n[2] = 2, n[3:3] = n[5:5]",
            "n",
            "{1,2,5,NULL,5,6}",
        );
        one("n[1:2] = NULL", "n", "{1,2,5,NULL,5,6}");
        one("f[1:2] = ARRAY[1,2]", "f", "{1,2}");
        one("f[1:2][1:1] = NULL", "f", "{1,2}");
        one("n = NULL", "n", "?");
        one("n[1:2][1:2] = '{{1,2},{3,4}}'", "n", "{{1,2},{3,4}}");
        // A single number stands for all up to it, and dimensions without bounds are whole.
        one("n[2:2][1] = '{9}'", "n", "{{1,2},{9,4}}");
        one("n[1:1] = '{5,6}'", "n", "{{5,6},{9,4}}");
        check_errors(
            db,
            &[
                ("UPDATE e SET n[1:2] = '{1}' WHERE id = 1", "2202E"),
                ("UPDATE e SET n[1:3][1:1] = '{1,2,3}' WHERE id = 1", "2202E"),
                (
                    "UPDATE e SET n[1:1][1:1][1:1] = '{1}' WHERE id = 1",
                    "2202E",
                ),
                ("UPDATE e SET f[2:1] = '{1}' WHERE id = 1", "2202E"),
                ("UPDATE e SET f[0:1] = '{1,2}' WHERE id = 1", "0A000"),
                ("UPDATE e SET f[1:NULL] = '{1}' WHERE id = 1", "22004"),
                ("UPDATE e SET f[1000001:1000001] = '{1}'", "54000"),
                ("UPDATE e SET f[1:9223372036854775806] = '{1}'", "2202E"),
                ("UPDATE e SET f[1:1] = 5", "42804"),
                ("UPDATE e SET f = '{}', f[:] = '{1}'", "42601"),
            ],
        );
        db.execute("UPDATE e SET f = '{}'").unwrap();
        check_errors(db, &[("UPDATE e SET f[:1] = '{1}'", "2202E")]);
    });
}
