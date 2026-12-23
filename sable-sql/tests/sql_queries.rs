//! `UNION`, subqueries and `WITH`.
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
    let dir: PathBuf =
        std::env::temp_dir().join(format!("sable_queries_{}_{id}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let db = Database::open(&dir, EngineOptions::default()).unwrap();
    db.execute(
        "CREATE TABLE dept (id INT PRIMARY KEY, name TEXT);
         CREATE TABLE emp (id INT PRIMARY KEY, dept_id INT, boss INT, name TEXT, pay INT);
         CREATE INDEX emp_dept ON emp (dept_id);
         INSERT INTO dept VALUES (1, 'eng'), (2, 'ops'), (3, 'empty');
         INSERT INTO emp VALUES (1, 1, NULL, 'ann', 100), (2, 1, 1, 'bob', 80),
             (3, 2, 1, 'cat', 70), (4, 2, 3, 'dan', 60), (5, NULL, 4, 'eve', 50);",
    )
    .unwrap();
    test(&db);
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Runs one query and returns its rows as text, with `|` between columns.
fn rows(db: &Database, sql: &str) -> Vec<String> {
    let mut results = db.execute(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    match results.pop().unwrap() {
        QueryResult::Rows { rows, .. } | QueryResult::Returning { rows, .. } => rows
            .iter()
            .map(|r| {
                let fields: Vec<_> = r
                    .iter()
                    .map(|v| v.to_pg_text().unwrap_or_else(|| "NULL".into()))
                    .collect();
                fields.join("|")
            })
            .collect(),
        QueryResult::Command { tag, .. } => panic!("no rows: {tag}"),
    }
}

fn check(db: &Database, cases: &[(&str, &[&str])]) {
    for (sql, expected) in cases {
        assert_eq!(rows(db, sql), *expected, "{sql}");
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
fn union() {
    with_db(|db| {
        check(
            db,
            &[
                ("SELECT 1 UNION SELECT 1", &["1"]),
                ("SELECT 1 UNION ALL SELECT 1", &["1", "1"]),
                ("SELECT NULL UNION SELECT NULL", &["NULL"]),
                // Evaluated from left to right.
                ("SELECT 1 UNION SELECT 1 UNION ALL SELECT 1", &["1", "1"]),
                (
                    "SELECT 1 UNION ALL SELECT 1 UNION DISTINCT SELECT 1",
                    &["1"],
                ),
                ("SELECT 1 UNION ALL (SELECT 1 UNION SELECT 1)", &["1", "1"]),
                // ORDER BY and LIMIT belong to the whole.
                (
                    "SELECT id AS n FROM dept UNION SELECT pay FROM emp ORDER BY n DESC LIMIT 3",
                    &["100", "80", "70"],
                ),
                (
                    "SELECT id FROM dept UNION ALL SELECT id FROM dept ORDER BY 1 LIMIT 2 OFFSET 1",
                    &["1", "2"],
                ),
                (
                    "(SELECT id FROM emp ORDER BY id DESC LIMIT 1) UNION ALL \
                     (SELECT id FROM emp ORDER BY id LIMIT 1)",
                    &["5", "1"],
                ),
                (
                    "(SELECT id FROM emp ORDER BY id LIMIT 3) ORDER BY id DESC LIMIT 1",
                    &["3"],
                ),
                // Integers become floats next to floats.
                ("SELECT 1 UNION SELECT 1.0", &["1"]),
                ("SELECT 1 UNION ALL SELECT 2.5 ORDER BY 1", &["1", "2.5"]),
                ("SELECT NULL UNION ALL SELECT 'x'", &["NULL", "x"]),
            ],
        );
        check_errors(
            db,
            &[
                ("SELECT 1, 2 UNION SELECT 1", "42601"),
                ("SELECT 1 UNION SELECT 'a'", "42804"),
                ("SELECT 1 AS a UNION SELECT 2 ORDER BY b", "42703"),
                ("SELECT 1 UNION", "42601"),
            ],
        );
    });
}

#[test]
fn subqueries_as_values() {
    with_db(|db| {
        check(
            db,
            &[
                ("SELECT (SELECT max(pay) FROM emp) + 1", &["101"]),
                ("SELECT (SELECT id FROM emp WHERE id = 99)", &["NULL"]),
                (
                    "SELECT name FROM emp WHERE pay = (SELECT min(pay) FROM emp)",
                    &["eve"],
                ),
                // Correlated.
                (
                    "SELECT name, (SELECT count(*) FROM emp e WHERE e.dept_id = d.id) \
                     FROM dept d ORDER BY id",
                    &["eng|2", "ops|2", "empty|0"],
                ),
                (
                    "SELECT name FROM emp e WHERE pay > \
                     (SELECT avg(pay) FROM emp WHERE dept_id = e.dept_id) ORDER BY id",
                    &["ann", "cat"],
                ),
                // Two levels up.
                (
                    "SELECT name FROM dept d WHERE EXISTS (SELECT 1 FROM emp a WHERE EXISTS \
                     (SELECT 1 FROM emp b WHERE b.boss = a.id AND b.dept_id = d.id)) ORDER BY id",
                    &["eng", "ops"],
                ),
                (
                    "SELECT name FROM dept d WHERE NOT EXISTS \
                     (SELECT * FROM emp WHERE dept_id = d.id)",
                    &["empty"],
                ),
                // With groups.
                (
                    "SELECT dept_id, (SELECT name FROM dept WHERE id = e.dept_id), sum(pay) \
                     FROM emp e GROUP BY dept_id \
                     HAVING sum(pay) > (SELECT min(pay) FROM emp) ORDER BY dept_id",
                    &["1|eng|180", "2|ops|130"],
                ),
                (
                    "SELECT name FROM emp ORDER BY \
                     (SELECT name FROM dept WHERE id = emp.dept_id) DESC, id LIMIT 2",
                    &["eve", "cat"],
                ),
                (
                    "SELECT d.name, e.name FROM dept d LEFT JOIN emp e ON e.dept_id = d.id \
                     AND e.pay = (SELECT max(pay) FROM emp WHERE dept_id = d.id) ORDER BY d.id",
                    &["eng|ann", "ops|cat", "empty|NULL"],
                ),
            ],
        );
        check_errors(
            db,
            &[
                ("SELECT (SELECT id FROM emp)", "21000"),
                ("SELECT (SELECT id, pay FROM emp)", "42601"),
                ("SELECT (SELECT nope FROM emp)", "42703"),
                ("SELECT (SELECT e.pay) FROM emp e GROUP BY dept_id", "42601"),
            ],
        );
    });
}

#[test]
fn correlated_subqueries_use_the_values_of_each_row() {
    with_db(|db| {
        check(
            db,
            &[
                // By primary key and by index, also with a computed or missing value.
                (
                    "SELECT name, (SELECT name FROM emp WHERE id = e.boss) FROM emp e ORDER BY id",
                    &["ann|NULL", "bob|ann", "cat|ann", "dan|cat", "eve|dan"],
                ),
                (
                    "SELECT id, (SELECT count(*) FROM emp WHERE dept_id = d.id * 2 - 1) \
                     FROM dept d ORDER BY id",
                    &["1|2", "2|0", "3|0"],
                ),
                (
                    "SELECT id, (SELECT count(*) FROM emp WHERE id BETWEEN d.id AND d.id + 1.5) \
                     FROM dept d ORDER BY id",
                    &["1|2", "2|2", "3|2"],
                ),
                (
                    "SELECT id, (SELECT count(*) FROM emp WHERE d.id / 1.5 > id) \
                     FROM dept d ORDER BY id",
                    &["1|0", "2|1", "3|1"],
                ),
                // The inner of two subqueries uses the rows of both around it.
                (
                    "SELECT id, (SELECT sum((SELECT count(*) FROM emp x WHERE x.id > m.id \
                     AND x.dept_id = d.id)) FROM emp m) FROM dept d ORDER BY id",
                    &["1|1", "2|5", "3|0"],
                ),
                // The same query at two depths.
                (
                    "WITH c AS (SELECT id, (SELECT max(id) FROM emp WHERE boss = d.id) AS m \
                     FROM dept d) SELECT id, m, (SELECT sum(m) FROM c WHERE c.id <= o.id) \
                     FROM c o ORDER BY id",
                    &["1|3|3", "2|NULL|3", "3|4|7"],
                ),
            ],
        );
    });
}

#[test]
fn in_subquery_follows_null_rules() {
    with_db(|db| {
        check(
            db,
            &[
                (
                    "SELECT name FROM emp WHERE id IN (SELECT boss FROM emp) ORDER BY id",
                    &["ann", "cat", "dan"],
                ),
                // One boss is NULL, so nobody is known not to be a boss.
                (
                    "SELECT name FROM emp WHERE id NOT IN (SELECT boss FROM emp)",
                    &[],
                ),
                (
                    "SELECT name FROM emp WHERE id NOT IN \
                     (SELECT boss FROM emp WHERE boss IS NOT NULL) ORDER BY id",
                    &["bob", "eve"],
                ),
                ("SELECT NULL IN (SELECT id FROM emp)", &["NULL"]),
                ("SELECT NULL IN (SELECT id FROM emp WHERE id > 9)", &["f"]),
                (
                    "SELECT NULL NOT IN (SELECT id FROM emp WHERE id > 9)",
                    &["t"],
                ),
                ("SELECT 9 IN (SELECT boss FROM emp)", &["NULL"]),
                ("SELECT 2.0 IN (SELECT id FROM emp)", &["t"]),
            ],
        );
        check_errors(db, &[("SELECT 1 IN (SELECT id, pay FROM emp)", "42601")]);
    });
}

#[test]
fn any_and_all_compare_with_arrays() {
    with_db(|db| {
        let all_ids = &["ann", "bob", "cat", "dan", "eve"][..];
        check(
            db,
            &[
                (
                    "SELECT name FROM emp WHERE id = ANY ('{1, 3,99}') ORDER BY id",
                    &["ann", "cat"],
                ),
                (
                    "SELECT name FROM emp WHERE id = SOME('{1,3}'::BIGINT[]) ORDER BY id",
                    &["ann", "cat"],
                ),
                (
                    "SELECT name FROM emp WHERE id = ANY(ARRAY[1, 1 + 2]) AND id > 1",
                    &["cat"],
                ),
                (
                    "SELECT name FROM emp WHERE name = ANY(ARRAY['bob', 'x']::TEXT[])",
                    &["bob"],
                ),
                (
                    "SELECT name FROM emp WHERE name <> ALL('{ann,\"bob\",cat}') ORDER BY id",
                    &["dan", "eve"],
                ),
                (
                    "SELECT name FROM emp WHERE id = ANY(CAST('{2}' AS INT[]))",
                    &["bob"],
                ),
                (
                    "SELECT name FROM emp WHERE id = ANY(SELECT boss FROM emp) ORDER BY id",
                    &["ann", "cat", "dan"],
                ),
                (
                    "SELECT name FROM emp WHERE id <> ALL(SELECT boss FROM emp WHERE boss > 0) \
                     ORDER BY id",
                    &["bob", "eve"],
                ),
                (
                    "SELECT dept_id, count(*) = ANY('{2}') FROM emp WHERE dept_id = 1 \
                     GROUP BY dept_id",
                    &["1|t"],
                ),
                (
                    "SELECT DATE '2024-01-31' = ANY('{2024-01-30,2024-01-31}')",
                    &["t"],
                ),
                // An empty array matches nothing, not even NULL.
                ("SELECT name FROM emp WHERE id = ANY('{}')", &[]),
                (
                    "SELECT name FROM emp WHERE id <> ALL('{}') ORDER BY id",
                    all_ids,
                ),
                ("SELECT NULL = ANY('{}'), NULL <> ALL('{}')", &["f|t"]),
                (
                    "SELECT 1 = ANY('{1,NULL}'), 2 = ANY('{1,NULL}')",
                    &["t|NULL"],
                ),
                (
                    "SELECT 1 <> ALL('{1,NULL}'), 2 <> ALL('{1,NULL}')",
                    &["f|NULL"],
                ),
                ("SELECT 1 = ANY(NULL), 1 <> ALL(NULL)", &["NULL|NULL"]),
                ("SELECT 1 < ANY('{1}'), 1 = ALL('{1}')", &["f|t"]),
            ],
        );
        check_errors(
            db,
            &[
                ("SELECT 1 = ANY('{x}')", "22P02"),
                ("SELECT 1 = ANY('1,2')", "22P02"),
                ("SELECT 1 = ANY('{{1},{2,3}}')", "22P02"),
                ("SELECT 1 < ANY('{x}')", "22P02"),
                ("SELECT 1 = ALL('{x}')", "22P02"),
                ("SELECT 1 = ANY(2)", "0A000"),
                ("SELECT 1 = ANY('{1}'::BIGINT)", "42601"),
                ("SELECT id = ANY('{a}'::TEXT[]) FROM emp", "42804"),
                ("SELECT 1 = ANY(ARRAY[1,])", "42601"),
            ],
        );
    });
}

#[test]
fn derived_tables() {
    with_db(|db| {
        check(
            db,
            &[
                (
                    "SELECT t.d, t.total FROM (SELECT dept_id AS d, sum(pay) AS total FROM emp \
                     GROUP BY dept_id) t WHERE t.total > 50 ORDER BY t.d",
                    &["1|180", "2|130"],
                ),
                (
                    "SELECT d.name, t.n FROM dept d JOIN (SELECT dept_id, count(*) AS n FROM emp \
                     GROUP BY dept_id) AS t (dep) ON t.dep = d.id ORDER BY d.id",
                    &["eng|2", "ops|2"],
                ),
                (
                    "SELECT * FROM (SELECT 1 UNION ALL SELECT 2) AS t (a) WHERE a > 1",
                    &["2"],
                ),
                // The limit applies before the condition.
                (
                    "SELECT * FROM (SELECT id FROM emp ORDER BY id LIMIT 2) t WHERE id > 1",
                    &["2"],
                ),
            ],
        );
        check_errors(
            db,
            &[
                ("SELECT * FROM (SELECT 1) AS t (a, b)", "42P10"),
                ("SELECT emp.id FROM (SELECT id FROM emp) t", "42703"),
            ],
        );
    });
}

#[test]
fn with_queries() {
    with_db(|db| {
        check(
            db,
            &[
                (
                    "WITH a AS (SELECT id FROM emp WHERE pay > 60), b (x) AS (SELECT id + 1 FROM a) \
                     SELECT a.id, b.x FROM a JOIN b ON a.id = b.x ORDER BY 1",
                    &["2|2", "3|3"],
                ),
                // Hides the table of the same name, but not within its own definition.
                (
                    "WITH emp AS (SELECT name FROM emp WHERE id = 1) SELECT * FROM emp",
                    &["ann"],
                ),
                (
                    "WITH a AS (SELECT 1 AS n) SELECT * FROM (WITH a AS (SELECT 2 AS n) \
                     SELECT n FROM a) t UNION ALL SELECT n FROM a",
                    &["2", "1"],
                ),
                (
                    "WITH top AS (SELECT max(pay) AS p FROM emp) \
                     SELECT name FROM emp WHERE pay = (SELECT p FROM top)",
                    &["ann"],
                ),
                (
                    "WITH RECURSIVE t (n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM t WHERE n < 5) \
                     SELECT sum(n), count(*) FROM t",
                    &["15|5"],
                ),
                (
                    "WITH RECURSIVE under (id, depth) AS (SELECT id, 0 FROM emp WHERE id = 1 \
                     UNION ALL SELECT e.id, u.depth + 1 FROM emp e JOIN under u ON e.boss = u.id) \
                     SELECT id, depth FROM under ORDER BY id",
                    &["1|0", "2|1", "3|1", "4|2", "5|3"],
                ),
                // Ends because repeated rows are left out.
                (
                    "WITH RECURSIVE t (n) AS (SELECT 0 UNION SELECT (n + 1) % 3 FROM t) \
                     SELECT n FROM t ORDER BY n",
                    &["0", "1", "2"],
                ),
                // Ends because no more rows are asked for.
                (
                    "WITH RECURSIVE t (n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM t) \
                     SELECT n FROM t LIMIT 3",
                    &["1", "2", "3"],
                ),
                (
                    "WITH RECURSIVE t (n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM t WHERE n < 3) \
                     SELECT a.n, b.n FROM t a JOIN t b ON a.n = b.n + 1 ORDER BY 1",
                    &["2|1", "3|2"],
                ),
            ],
        );
        check_errors(
            db,
            &[
                (
                    "WITH a AS (SELECT 1), a AS (SELECT 2) SELECT * FROM a",
                    "42P07",
                ),
                ("WITH a AS (SELECT * FROM a) SELECT * FROM a", "42P01"),
                (
                    "WITH RECURSIVE t (n) AS (SELECT 1 UNION ALL SELECT id FROM emp \
                     WHERE id IN (SELECT n + 1 FROM t)) SELECT * FROM t",
                    "0A000",
                ),
                (
                    "WITH RECURSIVE t (n) AS (SELECT 1 UNION ALL SELECT n + 0.5 FROM t \
                     WHERE n < 3) SELECT * FROM t",
                    "42804",
                ),
            ],
        );
    });
}

#[test]
fn changes_with_subqueries_see_the_table_as_it_was() {
    with_db(|db| {
        check(
            db,
            &[
                (
                    "UPDATE emp SET pay = (SELECT max(pay) FROM emp) + 1 WHERE dept_id IN \
                     (SELECT id FROM dept WHERE name = 'eng') RETURNING id, pay",
                    &["1|101", "2|101"],
                ),
                (
                    "INSERT INTO dept VALUES ((SELECT max(id) FROM dept) + 1, 'a'), \
                     ((SELECT max(id) FROM dept) + 2, 'b') RETURNING id",
                    &["4", "5"],
                ),
                (
                    "WITH big AS (SELECT dept_id AS d FROM emp) DELETE FROM dept \
                     WHERE id NOT IN (SELECT d FROM big WHERE d IS NOT NULL) RETURNING id",
                    &["3", "4", "5"],
                ),
                (
                    "WITH n AS (SELECT 7 AS v) UPDATE emp SET pay = (SELECT v FROM n) \
                     WHERE id = 5 RETURNING pay",
                    &["7"],
                ),
            ],
        );
        check_errors(
            db,
            &[
                ("DELETE FROM emp RETURNING (SELECT 1)", "0A000"),
                ("CREATE TABLE d (a INT DEFAULT (SELECT 1))", "0A000"),
                (
                    "INSERT INTO dept VALUES (1, 'x') ON CONFLICT (id) DO UPDATE \
                     SET name = (SELECT 'y')",
                    "0A000",
                ),
            ],
        );
        check(db, &[("SELECT count(*) FROM emp", &["5"])]);
    });
}

#[test]
fn parameters_in_nested_queries() {
    with_db(|db| {
        let sql = "WITH a AS (SELECT id FROM emp WHERE pay > $1) \
                   SELECT id FROM a WHERE id IN (SELECT boss FROM emp WHERE name <> $2) \
                   UNION ALL SELECT $3 ORDER BY 1 LIMIT $4";
        let params = [
            Value::Int64(60),
            Value::Text("bob".into()),
            Value::Int64(42),
            Value::Int64(9),
        ];
        let stmt = parse_sql(sql).unwrap().pop().unwrap();
        let mut session = db.session();
        let expected = [
            DataType::Int64,
            DataType::Text,
            DataType::Int64,
            DataType::Int64,
        ];
        assert_eq!(session.param_types(&stmt, &[]).unwrap(), expected);
        let result = session.execute_stmt(&stmt, &params).unwrap();
        let QueryResult::Rows { rows, .. } = result else {
            panic!("no rows");
        };
        assert_eq!(
            rows,
            [[Value::Int64(1)], [Value::Int64(3)], [Value::Int64(42)]]
        );
    });
}

#[test]
fn deep_nesting_is_an_error_and_not_a_crash() {
    with_db(|db| {
        let nest = |n: usize, open: &str, core: &str, close: &str| {
            format!("SELECT {}{core}{}", open.repeat(n), close.repeat(n))
        };
        check(db, &[(&nest(15, "(SELECT ", "1", ")"), &["1"])]);
        let many_arms = |n: usize| format!("SELECT 0{}", " UNION ALL SELECT 1".repeat(n));
        assert_eq!(rows(db, &many_arms(5_000)).len(), 5_001);

        // Each query doubles the size of the one before.
        let mut doubling = "WITH q0 AS (SELECT 1 AS n)".to_string();
        for i in 1..40 {
            let p = i - 1;
            doubling += &format!(", q{i} AS (SELECT n FROM q{p} UNION ALL SELECT n FROM q{p})");
        }
        doubling += " SELECT count(*) FROM q39";
        let chain = |n: usize| {
            let mut sql = "WITH q0 AS (SELECT 1 AS n)".to_string();
            for i in 1..n {
                sql += &format!(", q{i} AS (SELECT n + n AS n FROM q{} WHERE n > 0)", i - 1);
            }
            sql + &format!(" SELECT n FROM q{} WHERE n > 0", n - 1)
        };
        assert_eq!(rows(db, &chain(30)), [(1_i64 << 29).to_string()]);
        let nested_groups = nest(12, "(SELECT ABS(ABS(ABS(", "1", "))) FROM emp GROUP BY id)");

        for sql in [
            nest(5_000, "(SELECT ", "1", ")"),
            nest(5_000, "EXISTS (SELECT ", "1", ")"),
            format!(
                "SELECT * FROM {}emp{}",
                "(SELECT * FROM ".repeat(500),
                ") t".repeat(500)
            ),
            doubling,
            chain(1_000),
            // Bound once to compare it with the groups and once more for its value.
            nested_groups,
        ] {
            assert_eq!(db.execute(&sql).unwrap_err().sqlstate(), "54001");
        }
    });
}

#[test]
fn floats_become_the_nearest_integer() {
    with_db(|db| {
        db.execute(
            "CREATE TABLE f (id INT PRIMARY KEY, x FLOAT);
             INSERT INTO f VALUES (1, 2.5), (2, -2.5), (3, 3.5), (4, 2.7), (5, -0.4)",
        )
        .unwrap();
        check(
            db,
            &[
                // Ties go to the even number.
                (
                    "SELECT x::BIGINT FROM f ORDER BY id",
                    &["2", "-2", "4", "3", "0"],
                ),
                (
                    "SELECT 2.7::FLOAT8::INT, 3.5::FLOAT8::INT, 2.5::FLOAT8::INT,
                            (-2.5)::FLOAT8::INT, (-2.7)::FLOAT8::INT",
                    &["3|4|2|-2|-3"],
                ),
                (
                    "SELECT '{0.5,1.5,-1.7}'::FLOAT8[]::BIGINT[], CAST(2.0 + 0.5 AS INT)",
                    &["{0,2,-2}|2"],
                ),
                // A literal is NUMERIC in PostgreSQL, where ties go away from zero.
                (
                    "SELECT 2.5::INT, (-2.5)::INT, CAST(+0.5 AS INT), 2.4::INT, ARRAY[0.5, -1.5]::INT[]",
                    &["3|-3|1|2|{1,-2}"],
                ),
                ("SELECT 2.5::INT, count(*) FROM f", &["3|5"]),
                // The largest and smallest that fit.
                (
                    "SELECT (-9223372036854775808.0)::BIGINT, 9223372036854774784.0::FLOAT8::BIGINT",
                    &["-9223372036854775808|9223372036854774784"],
                ),
            ],
        );
        for value in [
            "9223372036854775808",
            "'9223372036854775808'::FLOAT8",
            "(-9223372036854777856.0)",
            "1e300",
            "'Infinity'::FLOAT8",
            "'-Infinity'::FLOAT8",
            "'NaN'::FLOAT8",
        ] {
            check_errors(
                db,
                &[
                    (&format!("SELECT {value}::BIGINT"), "22003"),
                    (&format!("INSERT INTO f (id) VALUES ({value})"), "22003"),
                    (&format!("UPDATE f SET id = {value} WHERE id = 1"), "22003"),
                ],
            );
        }
    });
}

#[test]
fn assigned_floats_become_the_nearest_integer() {
    with_db(|db| {
        db.execute(
            "CREATE TABLE f (x FLOAT);
             INSERT INTO f VALUES (2.5), (2.7), (3.5);
             CREATE TABLE t (id INT PRIMARY KEY, n INT DEFAULT 2.5, a INT[]);",
        )
        .unwrap();
        check(
            db,
            &[
                (
                    "INSERT INTO t VALUES (2.7, -2.5, ARRAY[2.5, 2.7]), (4.5, 2.5::FLOAT8, ARRAY[2.5::FLOAT8]) RETURNING *",
                    &["3|-3|{3,3}", "5|2|{2}"],
                ),
                ("INSERT INTO t (id) VALUES (6) RETURNING n", &["3"]),
                (
                    "INSERT INTO t (id, n) SELECT x + 10, x FROM f ORDER BY x RETURNING id, n",
                    &["12|2", "13|3", "14|4"],
                ),
                (
                    "INSERT INTO t VALUES (3) ON CONFLICT (id) DO UPDATE SET n = 6.5 RETURNING n",
                    &["7"],
                ),
                (
                    "UPDATE t SET n = 0.5, a[2] = 4.5 WHERE id = 3 RETURNING n, a",
                    &["1|{3,5}"],
                ),
                (
                    "UPDATE t SET n = 0.5::FLOAT8, a[2] = 4.5::FLOAT8 WHERE id = 3 RETURNING n, a",
                    &["0|{3,4}"],
                ),
            ],
        );
        // Found by the key that was stored.
        check(
            db,
            &[("SELECT id FROM t WHERE id = 2.7::FLOAT8::INT", &["3"])],
        );
        check_errors(db, &[("INSERT INTO t VALUES (2.7)", "23505")]);
    });
}

#[test]
fn substr_starts_before_the_text() {
    with_db(|db| {
        check(
            db,
            &[
                (
                    "SELECT substr('hello', -1, 4), substr('hello', 0, 2), substr('hello', 1, 2),
                            substring('hello', -5, 6), substr('hello', -5, 7), substr('hello', -1)",
                    &["he|h|he||h|hello"],
                ),
                (
                    "SELECT substr('hello', 4, 9), substr('hello', 6, 1), substr('hello', 2, 0),
                            substr('h\u{e9}llo', 0, 3)",
                    &["lo|||h\u{e9}"],
                ),
                (
                    "SELECT substr('hello', 2, 9223372036854775807),
                            substr('hello', 9223372036854775807, 9223372036854775807),
                            substr('hello', -9223372036854775807 - 1, 9223372036854775807),
                            substr('hello', -9223372036854775807 - 1)",
                    &["ello|||hello"],
                ),
                (
                    "SELECT substr('hello', 9, NULL), substr(NULL, 1, -1)",
                    &["NULL|NULL"],
                ),
            ],
        );
        check_errors(
            db,
            &[
                ("SELECT substr('hello', 2, -1)", "22011"),
                ("SELECT substr('hello', 9, -1)", "22011"),
                (
                    "SELECT substr('hello', -9223372036854775807 - 1, -9223372036854775807)",
                    "22011",
                ),
            ],
        );
    });
}

#[test]
fn the_smallest_bigint_is_a_literal() {
    with_db(|db| {
        db.execute(
            "CREATE TABLE t (id BIGINT PRIMARY KEY, n BIGINT DEFAULT -9223372036854775808);
             INSERT INTO t VALUES (-9223372036854775808, 1), (-9223372036854775807, 2);
             INSERT INTO t (id) VALUES (3)",
        )
        .unwrap();
        check(
            db,
            &[
                (
                    "SELECT -9223372036854775808, - 9223372036854775808, -(9223372036854775808),
                            (-9223372036854775808)::BIGINT, -9223372036854775808 + 1",
                    &[
                        "-9223372036854775808|-9223372036854775808|-9223372036854775808|-9223372036854775808|-9223372036854775807",
                    ],
                ),
                ("SELECT n FROM t WHERE id = -9223372036854775808", &["1"]),
                (
                    "SELECT n FROM t WHERE id IN (-9223372036854775808, 5)",
                    &["1"],
                ),
                (
                    "SELECT n FROM t WHERE id > -9223372036854775808 ORDER BY id",
                    &["2", "-9223372036854775808"],
                ),
                (
                    "SELECT id FROM t WHERE n BETWEEN -9223372036854775808 AND -1",
                    &["3"],
                ),
                (
                    "UPDATE t SET n = -9223372036854775808 WHERE id = 3 RETURNING n",
                    &["-9223372036854775808"],
                ),
                (
                    "SELECT ARRAY[-9223372036854775808, 1]",
                    &["{-9223372036854775808,1}"],
                ),
                // Everything else stays as it was.
                (
                    "SELECT 9223372036854775808, - -9223372036854775808, -9223372036854775809,
                            -9223372036854775808.0, 1 -9223372036854775808",
                    &[
                        "9223372036854776000|9223372036854776000|-9223372036854776000|-9223372036854776000|-9223372036854776000",
                    ],
                ),
                (
                    "SELECT 2 - 1, 2 -1, -2 - -1, -9223372036854775807",
                    &["1|1|-1|-9223372036854775807"],
                ),
            ],
        );
        for (sql, expected) in [
            ("SELECT -9223372036854775808", DataType::Int64),
            ("SELECT 9223372036854775808", DataType::Float64),
            ("SELECT - -9223372036854775808", DataType::Float64),
            ("SELECT -9223372036854775809", DataType::Float64),
            ("SELECT -9223372036854775808.0", DataType::Float64),
            ("SELECT 1 -9223372036854775808", DataType::Float64),
        ] {
            let result = db.execute(sql).unwrap().pop();
            let Some(QueryResult::Rows { columns, .. }) = result else {
                panic!("{sql}: {result:?}");
            };
            assert_eq!(columns[0].data_type, expected, "{sql}");
        }
        // The cast comes before the minus.
        check_errors(db, &[("SELECT - 9223372036854775808::BIGINT", "22003")]);
    });
}

#[test]
fn integers_out_of_range_are_an_error() {
    with_db(|db| {
        db.execute(
            "CREATE TABLE t (id INT PRIMARY KEY, n BIGINT);
             INSERT INTO t VALUES (1, 9223372036854775807), (2, -9223372036854775808)",
        )
        .unwrap();
        for (id, value) in [
            (1, "n + 1"),
            (2, "n - 1"),
            (1, "n * 2"),
            (2, "n / -1"),
            (2, "-n"),
            (2, "abs(n)"),
        ] {
            check_errors(
                db,
                &[
                    (&format!("SELECT {value} FROM t WHERE id = {id}"), "22003"),
                    (
                        &format!("UPDATE t SET n = {value} WHERE id = {id}"),
                        "22003",
                    ),
                ],
            );
        }
        check_errors(
            db,
            &[
                ("SELECT 9223372036854775807 + 1", "22003"),
                ("SELECT -9223372036854775808 / -1", "22003"),
                ("SELECT abs(-9223372036854775808)", "22003"),
                ("SELECT 'x'::BIGINT", "22P02"),
            ],
        );
        check(
            db,
            &[
                (
                    "SELECT n - 1, -n, abs(n), n / -1 FROM t WHERE id = 1",
                    &[
                        "9223372036854775806|-9223372036854775807|9223372036854775807|-9223372036854775807",
                    ],
                ),
                // The sum of BIGINT is NUMERIC in PostgreSQL, which has no such limit.
                (
                    "SELECT sum(n) FROM t, dept WHERE t.id = 1",
                    &["27670116110564327000"],
                ),
            ],
        );
    });
}

#[test]
fn the_remainder_of_the_smallest_bigint_by_minus_one() {
    with_db(|db| {
        check(
            db,
            &[
                (
                    "SELECT -9223372036854775808 % -1, -9223372036854775808 % 10, 7 % -1, -7 % 3",
                    &["0|-8|0|-1"],
                ),
                (
                    "SELECT n % -1 FROM (SELECT -9223372036854775808 AS n) s",
                    &["0"],
                ),
            ],
        );
        check_errors(db, &[("SELECT -9223372036854775808 % 0", "22012")]);
    });
}

#[test]
fn numbers_beyond_the_range_of_a_float_are_an_error() {
    with_db(|db| {
        db.execute("CREATE TABLE f (id INT PRIMARY KEY, x FLOAT8)")
            .unwrap();
        let digits = "9".repeat(400);
        for value in [
            "'1e400'",
            "'-1e400'",
            "' 1E+400 '",
            "1e400",
            "-1e400",
            &digits,
            &format!("{digits}.5"),
        ] {
            check_errors(
                db,
                &[
                    (&format!("SELECT {value}::FLOAT8"), "22003"),
                    (&format!("INSERT INTO f VALUES (1, {value})"), "22003"),
                    (&format!("SELECT * FROM f WHERE x = {value}"), "22003"),
                ],
            );
        }
        check_errors(
            db,
            &[
                ("SELECT 1e400", "22003"),
                ("SELECT '{1,1e400}'::FLOAT8[]", "22003"),
                ("SELECT '1e'::FLOAT8", "22P02"),
            ],
        );
        check(
            db,
            &[
                (
                    "SELECT 'Infinity'::FLOAT8, '-Infinity'::FLOAT8, 'inf'::FLOAT8, ' -INF '::FLOAT8,
                            'NaN'::FLOAT8, '{inf,nan}'::FLOAT8[]",
                    &["Infinity|-Infinity|Infinity|-Infinity|NaN|{Infinity,NaN}"],
                ),
                (
                    "INSERT INTO f VALUES (1, 'Infinity'), (2, 'nan'), (3, '1e308') RETURNING x > 1e307",
                    &["t", "t", "t"],
                ),
                ("SELECT id FROM f WHERE x = 'inf'", &["1"]),
            ],
        );
    });
}

#[test]
fn float_arithmetic_beyond_the_range_is_an_error() {
    with_db(|db| {
        db.execute(
            "CREATE TABLE f (id INT PRIMARY KEY, x FLOAT8);
             INSERT INTO f VALUES (1, 1e308), (2, 1.5e308), (3, 'Infinity'), (4, 'NaN'), (5, 0.1)",
        )
        .unwrap();
        check_errors(
            db,
            &[
                ("SELECT 1e308::FLOAT8 * 10", "22003"),
                ("SELECT x * x FROM f WHERE id = 1", "22003"),
                ("SELECT 10 * x FROM f WHERE id = 1", "22003"),
                ("SELECT x + x FROM f WHERE id = 1", "22003"),
                ("SELECT -x - x FROM f WHERE id = 1", "22003"),
                ("SELECT x / 0.1 FROM f WHERE id = 1", "22003"),
                ("SELECT sum(x) FROM f WHERE id < 3", "22003"),
                ("SELECT avg(x) FROM f WHERE id < 3", "22003"),
                ("SELECT 1.5::FLOAT8 / 0", "22012"),
            ],
        );
        // What was infinite before stays so.
        check(
            db,
            &[
                (
                    "SELECT x + 1, 1 - x, x * 2, x / 2, 1 / x, x - x, x % 2 FROM f WHERE id = 3",
                    &["Infinity|-Infinity|Infinity|Infinity|0|NaN|NaN"],
                ),
                ("SELECT x + 1, x * 1e308 FROM f WHERE id = 4", &["NaN|NaN"]),
                (
                    "SELECT sum(x), avg(x) FROM f WHERE id IN (1, 3)",
                    &["Infinity|Infinity"],
                ),
            ],
        );
    });
}

#[test]
fn full_joins_keep_the_rows_of_both_sides() {
    with_db(|db| {
        let all: &[&str] = &[
            "ann|eng",
            "bob|eng",
            "cat|ops",
            "dan|ops",
            "eve|NULL",
            "NULL|empty",
        ];
        for (join, condition) in [
            ("emp e FULL JOIN dept d", "d.id = e.dept_id"),
            ("emp AS e full outer join dept d", "d.id = e.dept_id"),
            // Without a hash table.
            (
                "emp e FULL JOIN dept d",
                "d.id <= e.dept_id AND d.id >= e.dept_id",
            ),
        ] {
            let sql =
                format!("SELECT e.name, d.name FROM {join} ON {condition} ORDER BY e.id, d.id");
            check(db, &[(&sql, all)]);
        }
        check(
            db,
            &[
                // A condition on one side only decides what matches.
                (
                    "SELECT e.id, d.id FROM emp e FULL JOIN dept d ON d.id = e.dept_id AND e.pay > 90 ORDER BY 1, 2",
                    &[
                        "1|1", "2|NULL", "3|NULL", "4|NULL", "5|NULL", "NULL|2", "NULL|3",
                    ],
                ),
                // WHERE applies to the result, so it must not be moved below the join.
                (
                    "SELECT e.id, d.id FROM emp e FULL JOIN dept d ON d.id = e.dept_id WHERE e.id IS NULL",
                    &["NULL|3"],
                ),
                (
                    "SELECT e.id, d.id FROM emp e FULL JOIN dept d ON d.id = e.dept_id WHERE d.id IS NULL",
                    &["5|NULL"],
                ),
                (
                    "SELECT e.id, d.id FROM emp e FULL JOIN dept d ON d.id = e.dept_id WHERE d.id = 2 AND e.id > 3",
                    &["4|2"],
                ),
                (
                    "SELECT s.id, d.id FROM (SELECT 9 AS id) s FULL JOIN dept d ON d.id = s.id ORDER BY 2",
                    &["NULL|1", "NULL|2", "NULL|3", "9|NULL"],
                ),
                (
                    "SELECT count(*) FROM generate_series(1, 2) FULL JOIN dept ON true",
                    &["6"],
                ),
                ("SELECT count(*) FROM emp FULL JOIN dept ON false", &["8"]),
                (
                    "SELECT e.id, b.id, d.id FROM emp e JOIN dept b ON b.id = e.dept_id FULL JOIN dept d ON d.id = e.id ORDER BY 1, 3",
                    &["1|1|1", "2|1|2", "3|2|3", "4|2|NULL"],
                ),
            ],
        );
        // Other things can have that name.
        check(
            db,
            &[
                (
                    r#"SELECT "full".name, d.name FROM emp "full" JOIN dept d ON d.id = "full".dept_id WHERE "full".id = 3"#,
                    &["cat|ops"],
                ),
                (
                    r#"SELECT "full".id FROM dept AS "full" JOIN emp ON emp.id = "full".id WHERE emp.id = 1"#,
                    &["1"],
                ),
                (
                    r#"SELECT "full" FROM (SELECT 7 AS "full") s JOIN dept ON dept.id = 1 WHERE "full" = 7"#,
                    &["7"],
                ),
                (
                    r#"SELECT "full".id FROM dept "full" WHERE "full".id = 2"#,
                    &["2"],
                ),
            ],
        );
    });
}

#[test]
fn round_to_any_scale() {
    with_db(|db| {
        db.execute(
            "CREATE TABLE f (id INT PRIMARY KEY, x FLOAT8);
             INSERT INTO f VALUES (1, 'Infinity'), (2, '-Infinity'), (3, 'NaN')",
        )
        .unwrap();
        for (call, expected) in [
            // The scale also counts for integers. Ties go away from zero.
            ("round(1234, -2)", "1200"),
            ("round(1250, -2)", "1300"),
            ("round(-1250, -2)", "-1300"),
            ("round(1249, -2)", "1200"),
            ("round(50, -2)", "100"),
            ("round(49, -2)", "0"),
            ("round(9007199254740993, -1)", "9007199254740990"),
            ("round(9223372036854775807, -19)", "10000000000000000000"),
            ("round(-9223372036854775808, -18)", "-9000000000000000000"),
            ("round(9223372036854775807, -20)", "0"),
            ("round(5, -9223372036854775808)", "0"),
            ("round(1234)", "1234"),
            ("round(1234, 2)", "1234"),
            ("round(1234, 400)", "1234"),
            // Scales beyond the powers of ten that a float can hold.
            ("round(1.5, 400)", "1.5"),
            ("round(-1.5, 9223372036854775807)", "-1.5"),
            ("round(1.5, 4294967296)", "1.5"),
            ("round(1.5, -4294967296)", "0"),
            ("round(1.5, -400)", "0"),
            ("round(-1.5, -9223372036854775808)", "0"),
            ("round(1e300, 10) = 1e300", "t"),
            ("round(1e-310, 309) = 0", "t"),
            ("round(1.26e-309, 310) = 1.3e-309", "t"),
            // Everything else stays as it was.
            ("round(2.5)", "3"),
            ("round(-2.5)", "-3"),
            ("round(3.14159, 2)", "3.14"),
            ("round(1250.0, -2)", "1300"),
            ("round(NULL, 2)", "NULL"),
            ("round(1234, NULL)", "NULL"),
        ] {
            check(db, &[(&format!("SELECT {call}"), &[expected])]);
        }
        for scale in ["0", "2", "-2", "400", "-400"] {
            check(
                db,
                &[(
                    &format!("SELECT round(x, {scale}) FROM f ORDER BY id"),
                    &["Infinity", "-Infinity", "NaN"],
                )],
            );
        }
        check_errors(db, &[("SELECT round(1.7e308, -308)", "22003")]);
    });
}

#[test]
fn integers_as_text_out_of_range() {
    with_db(|db| {
        check_errors(
            db,
            &[
                ("SELECT '9223372036854775808'::BIGINT", "22003"),
                ("SELECT ' -9223372036854775809 '::BIGINT", "22003"),
                ("SELECT '+99999999999999999999'::BIGINT", "22003"),
                ("SELECT '{1,9223372036854775808}'::BIGINT[]", "22003"),
                (
                    "INSERT INTO dept (id) VALUES ('9223372036854775808')",
                    "22003",
                ),
                (
                    "SELECT * FROM dept WHERE id = '9223372036854775808'",
                    "22003",
                ),
                ("SELECT '4294967296'::OID", "22003"),
                ("SELECT 4294967296::OID", "22003"),
                ("SELECT '9223372036854775808'::OID", "22003"),
                ("SELECT ''::BIGINT", "22P02"),
                ("SELECT '-'::BIGINT", "22P02"),
                ("SELECT '1.5'::BIGINT", "22P02"),
                ("SELECT '--1'::BIGINT", "22P02"),
                ("SELECT '99999999999999999999x'::BIGINT", "22P02"),
                ("SELECT 'x'::OID", "22P02"),
                ("SELECT '-2147483649'::OID", "22003"),
                ("SELECT (-1)::BIGINT::OID", "22003"),
                // Numbers too small for a float, which would become 0.
                ("SELECT 1e-400", "22003"),
                ("SELECT ' -1.5E-400 '::FLOAT8", "22003"),
                ("SELECT 0.0000001e-330::FLOAT8", "22003"),
                ("SELECT 1e-200 * 1e-200", "22003"),
                ("SELECT 1e-200 / 1e200", "22003"),
            ],
        );
        check(
            db,
            &[
                (
                    "SELECT '-1'::OID, '-2147483648'::OID, '4294967295'::OID",
                    &["4294967295|2147483648|4294967295"],
                ),
                (
                    "SELECT 0e-400 = 0, '0.00E5'::FLOAT8 = 0, 5e-324 > 0, 0 * 1e-200 = 0, 1e-200 - 1e-200 = 0, 1 / 'Infinity'::FLOAT8 = 0",
                    &["t|t|t|t|t|t"],
                ),
            ],
        );
        check(
            db,
            &[(
                "SELECT '9223372036854775807'::BIGINT, ' -9223372036854775808 '::BIGINT, '4294967295'::OID",
                &["9223372036854775807|-9223372036854775808|4294967295"],
            )],
        );
    });
}

#[test]
fn key_can_be_a_column_name() {
    with_db(|db| {
        db.execute(
            "CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT);
             CREATE TABLE uses (id INT, Key TEXT, PRIMARY KEY (id, key), FOREIGN KEY (key) REFERENCES settings (key));
             CREATE INDEX uses_key ON uses (key);
             INSERT INTO settings (key, value) VALUES ('a', '1'), ('b', '2');
             INSERT INTO uses VALUES (1, 'a')",
        )
        .unwrap();
        check(
            db,
            &[
                (
                    "SELECT key, s.key FROM settings s WHERE key = 'b'",
                    &["b|b"],
                ),
                (
                    "UPDATE settings SET key = 'c' WHERE KEY = 'b' RETURNING \"key\"",
                    &["c"],
                ),
                ("SELECT 1 AS key", &["1"]),
            ],
        );
        check_errors(db, &[("CREATE TABLE x (id INT PRIMARY)", "42601")]);
    });
}
