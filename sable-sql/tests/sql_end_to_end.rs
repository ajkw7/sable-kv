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

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_dir(name: &str) -> PathBuf {
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("sable_sql_e2e_{name}_{}_{id}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn rows(res: &[QueryResult]) -> Vec<Vec<Value>> {
    match res.last().unwrap() {
        QueryResult::Rows { rows, .. } => rows.clone(),
        other => panic!("expected Rows, got {other:?}"),
    }
}

fn explain_text(db: &Database, sql: &str) -> String {
    rows(&db.execute(&format!("EXPLAIN {sql}")).unwrap())
        .into_iter()
        .map(|r| match &r[0] {
            Value::Text(s) => s.clone(),
            _ => String::new(),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn ddl_dml_expressions_and_3vl() {
    let dir = temp_dir("expr_3vl");
    let db = Database::open(&dir, EngineOptions::default()).unwrap();

    db.execute(
        "CREATE TABLE users (
            id INT PRIMARY KEY,
            name TEXT NOT NULL,
            score FLOAT DEFAULT 0.0,
            tag TEXT
        );
        INSERT INTO users (id, name, score, tag) VALUES
            (1, 'Alice', 95.5, 'pro'),
            (2, 'Bob', 80.0, NULL),
            (3, 'Charlie', 72.5, 'free'),
            (4, 'Diana', NULL, 'pro');",
    )
    .unwrap();

    // 3-valued NULL comparisons
    assert_eq!(
        rows(
            &db.execute("SELECT id FROM users WHERE tag = 'pro' ORDER BY id")
                .unwrap()
        ),
        vec![vec![Value::Int64(1)], vec![Value::Int64(4)]]
    );
    assert_eq!(
        rows(
            &db.execute("SELECT id FROM users WHERE tag IS NULL")
                .unwrap()
        ),
        vec![vec![Value::Int64(2)]]
    );
    assert_eq!(
        rows(&db.execute("SELECT id FROM users WHERE tag = NULL").unwrap()),
        Vec::<Vec<Value>>::new()
    );

    // LIKE, IN, BETWEEN, CASE, scalar functions, CAST
    let r = rows(
        &db.execute(
            "SELECT UPPER(name), COALESCE(tag, 'none'), CASE WHEN score >= 90 THEN 'A' ELSE 'B' END
             FROM users
             WHERE name LIKE 'A%' OR id IN (2, 3)
             ORDER BY id",
        )
        .unwrap(),
    );
    assert_eq!(
        r,
        vec![
            vec![
                Value::Text("ALICE".into()),
                Value::Text("pro".into()),
                Value::Text("A".into())
            ],
            vec![
                Value::Text("BOB".into()),
                Value::Text("none".into()),
                Value::Text("B".into())
            ],
            vec![
                Value::Text("CHARLIE".into()),
                Value::Text("free".into()),
                Value::Text("B".into())
            ],
        ]
    );

    // Arithmetic and cast folding
    assert_eq!(
        rows(
            &db.execute(
                "SELECT (1 + 2) * 3, '42'::INT + 8, SUBSTR('sable-sql', 1, 5), LENGTH('abc')"
            )
            .unwrap()
        ),
        vec![vec![
            Value::Int64(9),
            Value::Int64(50),
            Value::Text("sable".into()),
            Value::Int64(3),
        ]]
    );

    // Division by zero
    let err = db.execute("SELECT 10 / 0").unwrap_err();
    assert_eq!(err.sqlstate(), "22012");

    // NOT NULL violation
    let err = db
        .execute("INSERT INTO users (id, name) VALUES (99, NULL)")
        .unwrap_err();
    assert_eq!(err.sqlstate(), "23502");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn joins_and_outer_join_predicate_pushdown() {
    let dir = temp_dir("joins");
    let db = Database::open(&dir, EngineOptions::default()).unwrap();

    db.execute(
        "CREATE TABLE customers (id INT PRIMARY KEY, name TEXT);
         CREATE TABLE orders (id INT PRIMARY KEY, cid INT, amount INT);
         INSERT INTO customers VALUES (1, 'Alice'), (2, 'Bob'), (3, 'Cara');
         INSERT INTO orders VALUES (10, 1, 100), (11, 1, 50), (12, 2, 200);",
    )
    .unwrap();

    // Optimizer picks HashJoin for equi-join.
    let plan = explain_text(
        &db,
        "SELECT c.name, o.amount FROM customers c INNER JOIN orders o ON c.id = o.cid",
    );
    assert!(plan.contains("HashJoin"), "expected HashJoin in:\n{plan}");

    // INNER JOIN
    let inner = rows(
        &db.execute(
            "SELECT c.name, o.amount
             FROM customers c INNER JOIN orders o ON c.id = o.cid
             ORDER BY o.id",
        )
        .unwrap(),
    );
    assert_eq!(
        inner,
        vec![
            vec![Value::Text("Alice".into()), Value::Int64(100)],
            vec![Value::Text("Alice".into()), Value::Int64(50)],
            vec![Value::Text("Bob".into()), Value::Int64(200)],
        ]
    );

    // LEFT JOIN with WHERE right.col IS NULL (must NOT push below LEFT JOIN!)
    let unmatched = rows(
        &db.execute(
            "SELECT c.name, o.id
             FROM customers c LEFT JOIN orders o ON c.id = o.cid
             WHERE o.id IS NULL",
        )
        .unwrap(),
    );
    assert_eq!(
        unmatched,
        vec![vec![Value::Text("Cara".into()), Value::Null]]
    );

    // RIGHT JOIN
    let right_rows = rows(
        &db.execute(
            "SELECT c.name, o.id
             FROM orders o RIGHT JOIN customers c ON o.cid = c.id
             ORDER BY c.id, o.id NULLS FIRST",
        )
        .unwrap(),
    );
    assert_eq!(right_rows.len(), 4);
    assert_eq!(right_rows[3], vec![Value::Text("Cara".into()), Value::Null]);

    // CROSS JOIN
    assert_eq!(
        rows(
            &db.execute("SELECT c.id, o.id FROM customers c CROSS JOIN orders o")
                .unwrap()
        )
        .len(),
        9
    );

    // Non-equi join falls back to NestedLoopJoin.
    let nl_plan = explain_text(
        &db,
        "SELECT c.id, o.id FROM customers c INNER JOIN orders o ON c.id < o.cid",
    );
    assert!(
        nl_plan.contains("NestedLoopJoin"),
        "expected NestedLoopJoin in:\n{nl_plan}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn aggregations_group_by_having_distinct_order_limit() {
    let dir = temp_dir("aggs");
    let db = Database::open(&dir, EngineOptions::default()).unwrap();

    db.execute(
        "CREATE TABLE sales (id INT PRIMARY KEY, dept TEXT, amt INT);
         CREATE TABLE empty_t (id INT PRIMARY KEY, amt INT);
         INSERT INTO sales VALUES
            (1, 'eng', 100), (2, 'eng', 200), (3, 'eng', 200),
            (4, 'ops', 50), (5, NULL, 30);",
    )
    .unwrap();

    // Empty table global aggregate returns 1 row; GROUP BY returns 0 rows.
    assert_eq!(
        rows(
            &db.execute("SELECT COUNT(*), SUM(amt) FROM empty_t")
                .unwrap()
        ),
        vec![vec![Value::Int64(0), Value::Null]]
    );
    assert_eq!(
        rows(
            &db.execute("SELECT id, COUNT(*) FROM empty_t GROUP BY id")
                .unwrap()
        ),
        Vec::<Vec<Value>>::new()
    );

    // GROUP BY + HAVING + COUNT(DISTINCT)
    let grouped = rows(
        &db.execute(
            "SELECT dept, COUNT(*), COUNT(DISTINCT amt), SUM(amt), MIN(amt), MAX(amt)
             FROM sales
             GROUP BY dept
             HAVING COUNT(*) >= 1
             ORDER BY dept NULLS LAST",
        )
        .unwrap(),
    );
    assert_eq!(
        grouped,
        vec![
            vec![
                Value::Text("eng".into()),
                Value::Int64(3),
                Value::Int64(2),
                Value::Int64(500),
                Value::Int64(100),
                Value::Int64(200),
            ],
            vec![
                Value::Text("ops".into()),
                Value::Int64(1),
                Value::Int64(1),
                Value::Int64(50),
                Value::Int64(50),
                Value::Int64(50),
            ],
            vec![
                Value::Null,
                Value::Int64(1),
                Value::Int64(1),
                Value::Int64(30),
                Value::Int64(30),
                Value::Int64(30),
            ],
        ]
    );

    // DISTINCT + ORDER BY + LIMIT + OFFSET
    assert_eq!(
        rows(
            &db.execute("SELECT DISTINCT amt FROM sales ORDER BY amt DESC LIMIT 2 OFFSET 1")
                .unwrap()
        ),
        vec![vec![Value::Int64(100)], vec![Value::Int64(50)]]
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn halloween_problem_and_explain_analyze() {
    let dir = temp_dir("halloween");
    let db = Database::open(&dir, EngineOptions::default()).unwrap();

    db.execute(
        "CREATE TABLE nums (id INT PRIMARY KEY, x INT);
         CREATE INDEX idx_x ON nums (x);
         INSERT INTO nums VALUES (1, 0), (2, 1), (3, 2);",
    )
    .unwrap();

    // Must increment each row EXACTLY ONCE!
    db.execute("UPDATE nums SET x = x + 1 WHERE x >= 0")
        .unwrap();
    assert_eq!(
        rows(&db.execute("SELECT id, x FROM nums ORDER BY id").unwrap()),
        vec![
            vec![Value::Int64(1), Value::Int64(1)],
            vec![Value::Int64(2), Value::Int64(2)],
            vec![Value::Int64(3), Value::Int64(3)],
        ]
    );

    // EXPLAIN selects PkPointScan and EXPLAIN ANALYZE includes Execution line.
    let pk_plan = explain_text(&db, "SELECT x FROM nums WHERE id = 2");
    assert!(pk_plan.contains("PkPointScan"), "got:\n{pk_plan}");

    let analyzed = rows(
        &db.execute("EXPLAIN ANALYZE SELECT x FROM nums WHERE id = 2")
            .unwrap(),
    )
    .into_iter()
    .map(|r| match &r[0] {
        Value::Text(s) => s.clone(),
        _ => String::new(),
    })
    .collect::<Vec<_>>()
    .join("\n");
    assert!(analyzed.contains("Execution: rows=1"), "got:\n{analyzed}");

    // Constant-folded false predicate eliminates scan.
    let folded = explain_text(&db, "SELECT x FROM nums WHERE 1 = 2");
    assert!(folded.contains("EmptyRelation"), "got:\n{folded}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn deep_nesting_is_rejected_without_overflowing_the_stack() {
    let dir = temp_dir("depth");
    let db = Database::open(&dir, EngineOptions::default()).unwrap();
    db.execute("CREATE TABLE t (id INT PRIMARY KEY, a INT); INSERT INTO t VALUES (1, 1)")
        .unwrap();

    let shapes: [&dyn Fn(usize) -> String; 7] = [
        &|n| format!("SELECT {}1{}", "(".repeat(n), ")".repeat(n)),
        &|n| format!("SELECT a FROM t WHERE {}a = 1", "NOT ".repeat(n)),
        &|n| format!("SELECT {}a FROM t", "- ".repeat(n)),
        &|n| format!("SELECT a{} FROM t", " + 1".repeat(n)),
        &|n| {
            format!(
                "SELECT a FROM t ORDER BY {}a{}",
                "ABS(".repeat(n),
                ")".repeat(n)
            )
        },
        &|n| {
            format!(
                "SELECT {}a{} FROM t",
                "CASE WHEN a = 1 THEN ".repeat(n),
                " END".repeat(n)
            )
        },
        &|n| format!("SELECT COUNT(*) FROM t{}", ", t".repeat(n)),
    ];
    for shape in shapes {
        db.execute(&shape(90)).unwrap();
        for n in [101, 100_000] {
            assert_eq!(db.execute(&shape(n)).unwrap_err().sqlstate(), "54001");
        }
    }
    // Chains hidden in the leftmost operand add up, although no single part is deep.
    let chain = " + 1".repeat(20);
    let sql = format!(
        "SELECT {}1{}",
        "(".repeat(10),
        format!("{chain})").repeat(10)
    );
    assert_eq!(db.execute(&sql).unwrap_err().sqlstate(), "54001");
    // Many shallow parts stay allowed, including long generated AND/OR lists.
    for op in ["OR a =", "AND id ="] {
        let sql = format!(
            "SELECT a FROM t WHERE a = 1{}",
            format!(" {op} 1").repeat(5000)
        );
        assert_eq!(
            rows(&db.execute(&sql).unwrap()),
            vec![vec![Value::Int64(1)]]
        );
    }
    let list = vec!["(1 + 2)"; 5000].join(", ");
    db.execute(&format!("SELECT a FROM t WHERE a IN ({list})"))
        .unwrap();
    assert_eq!(
        db.execute(&format!("{}SELECT 1", "EXPLAIN ".repeat(100_000)))
            .unwrap_err()
            .sqlstate(),
        "54001"
    );

    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn repeated_columns_are_refused() {
    let dir = temp_dir("repeated");
    let db = Database::open(&dir, EngineOptions::default()).unwrap();
    for sql in [
        "CREATE TABLE t (a INT, b INT, A TEXT)",
        "CREATE TABLE IF NOT EXISTS t (a INT PRIMARY KEY, a INT)",
        "CREATE TABLE t (a INT, b INT, PRIMARY KEY (a, b, A))",
        "CREATE TABLE t (a INT, b INT, UNIQUE (b, a), UNIQUE (b, B))",
    ] {
        assert_eq!(db.execute(sql).unwrap_err().sqlstate(), "42701", "{sql}");
    }
    db.execute("CREATE TABLE t (a INT, b INT, PRIMARY KEY (a, b), UNIQUE (b, a))")
        .unwrap();

    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn order_by_and_group_by_positions() {
    let dir = temp_dir("positions");
    let db = Database::open(&dir, EngineOptions::default()).unwrap();
    db.execute(
        "CREATE TABLE t (id INT PRIMARY KEY, city TEXT, n INT);
         INSERT INTO t VALUES (1, 'b', 5), (2, 'a', 9), (3, 'b', 1), (4, 'c', 1);",
    )
    .unwrap();
    let q = |sql: &str| rows(&db.execute(sql).unwrap());

    assert_eq!(
        q("SELECT city, n FROM t ORDER BY 1 DESC, 2"),
        q("SELECT city, n FROM t ORDER BY city DESC, n")
    );
    assert_eq!(
        q("SELECT * FROM t ORDER BY 3, 1 DESC"),
        q("SELECT * FROM t ORDER BY n, id DESC")
    );
    // A position next to an expression that is not in the select list.
    assert_eq!(
        q("SELECT city FROM t ORDER BY 1, n"),
        q("SELECT city FROM t ORDER BY city, n")
    );
    let by_city = q("SELECT city, SUM(n) FROM t GROUP BY city ORDER BY city");
    assert_eq!(by_city.len(), 3);
    assert_eq!(
        q("SELECT city, SUM(n) FROM t GROUP BY 1 ORDER BY 1"),
        by_city
    );
    assert_eq!(
        q("SELECT city, SUM(n) FROM t GROUP BY 1 ORDER BY 2 DESC LIMIT 1"),
        vec![vec![Value::Text("a".into()), Value::Int64(9)]]
    );

    for sql in [
        "SELECT city FROM t ORDER BY 2",
        "SELECT city FROM t ORDER BY 0",
        "SELECT city FROM t ORDER BY -1",
        "SELECT city, COUNT(*) FROM t GROUP BY 3",
        "SELECT city, COUNT(*) FROM t GROUP BY 0",
    ] {
        assert_eq!(db.execute(sql).unwrap_err().sqlstate(), "42P10", "{sql}");
    }
    assert!(
        db.execute("SELECT city, COUNT(*) FROM t GROUP BY 2")
            .is_err()
    );

    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn order_by_aggregates_and_constants() {
    let dir = temp_dir("order_aggs");
    let db = Database::open(&dir, EngineOptions::default()).unwrap();
    db.execute(
        "CREATE TABLE t (id INT PRIMARY KEY, city TEXT, n INT);
         INSERT INTO t VALUES (1, 'a', 5), (2, 'b', 9), (3, 'b', 1), (4, 'b', 2), (5, 'c', 20), (6, 'c', 30);",
    )
    .unwrap();
    let cities = |sql: &str| {
        rows(&db.execute(sql).unwrap())
            .into_iter()
            .map(|r| {
                // The hidden sort column must not leak into the result.
                assert_eq!(r.len(), 1, "{sql}");
                r[0].to_string()
            })
            .collect::<String>()
    };

    for (order, expected) in [
        ("COUNT(*)", "acb"),
        ("COUNT(*) DESC", "bca"),
        ("SUM(n) DESC", "cba"),
        ("MIN(n)", "bac"),
        ("ABS(0 - MAX(n)) DESC, city", "cba"),
        ("COUNT(*) IN (3), SUM(n)", "acb"),
        ("SUM(n) BETWEEN 6 AND 20 DESC, COUNT(*)", "bac"),
        ("LENGTH(city), AVG(n)", "bac"),
        ("CASE WHEN city = 'b' THEN 0 ELSE 1 END, city", "bac"),
        ("t.city LIKE 'b%' DESC, city", "bac"),
    ] {
        let sql = format!("SELECT city FROM t GROUP BY city ORDER BY {order}");
        assert_eq!(cities(&sql), expected, "{order}");
    }
    assert_eq!(
        cities(
            "SELECT city FROM t GROUP BY city HAVING city LIKE 'b%' OR city IN ('c') ORDER BY 1"
        ),
        "bc"
    );
    // Grouped column that is not selected, and an aggregate without GROUP BY.
    assert_eq!(
        cities("SELECT UPPER(city) FROM t GROUP BY city ORDER BY city DESC"),
        "CBA"
    );
    assert_eq!(cities("SELECT 'x' FROM t ORDER BY COUNT(*)"), "x");
    // The same aggregate in both places is computed once, and may be used with DISTINCT.
    let sql = "SELECT DISTINCT COUNT(*) FROM t GROUP BY city ORDER BY COUNT(*) DESC";
    assert_eq!(cities(sql), "321");
    assert!(explain_text(&db, sql).contains("aggs=1"));
    // `2` and `2.0` compare equal but must not be merged.
    assert_eq!(
        rows(
            &db.execute("SELECT SUM(n / 2), SUM(n / 2.0) FROM t WHERE id = 1")
                .unwrap()
        ),
        vec![vec![Value::Int64(2), Value::Float64(2.5)]]
    );

    // Expressions made of constants are allowed, plain constants are not.
    assert_eq!(
        cities("SELECT city FROM t WHERE id = 1 ORDER BY 1 + 1"),
        "a"
    );
    for order in ["'city'", "1.5", "-1.5", "NULL", "TRUE"] {
        for sql in [
            format!("SELECT city FROM t ORDER BY {order}"),
            format!("SELECT city FROM t GROUP BY city ORDER BY {order}"),
        ] {
            assert_eq!(db.execute(&sql).unwrap_err().sqlstate(), "42601", "{sql}");
        }
    }
    for (sql, code) in [
        ("SELECT city FROM t GROUP BY city ORDER BY n", "42601"),
        ("SELECT city FROM t GROUP BY city ORDER BY nope", "42703"),
        (
            "SELECT city FROM t GROUP BY city ORDER BY SUM(COUNT(*))",
            "42601",
        ),
        (
            "SELECT DISTINCT city FROM t GROUP BY city ORDER BY COUNT(*)",
            "42P10",
        ),
        (
            "SELECT city, COUNT(*) FROM t GROUP BY city ORDER BY 3",
            "42P10",
        ),
    ] {
        assert_eq!(db.execute(sql).unwrap_err().sqlstate(), code, "{sql}");
    }

    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}
