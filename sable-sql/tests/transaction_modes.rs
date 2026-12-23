#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use sable_kv::EngineOptions;
use sable_sql::{Database, QueryResult, Session, TxStatus};

fn with_session(name: &str, test: impl FnOnce(&mut Session)) {
    let dir = std::env::temp_dir().join(format!("sable_modes_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let db = Database::open(&dir, EngineOptions::default()).unwrap();
    db.execute("CREATE TABLE t (id INT PRIMARY KEY)").unwrap();
    test(&mut db.session());
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

fn run(session: &mut Session, sql: &str) {
    session
        .execute(sql)
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
}

fn sqlstate(session: &mut Session, sql: &str) -> &'static str {
    match session.execute(sql) {
        Ok(_) => panic!("no error: {sql}"),
        Err(e) => e.sqlstate(),
    }
}

fn isolation(session: &mut Session) -> String {
    let sql = "SHOW TRANSACTION ISOLATION LEVEL";
    match session.execute(sql).unwrap().pop().unwrap() {
        QueryResult::Rows { rows, .. } => rows[0][0].to_string(),
        other => panic!("{other:?}"),
    }
}

#[test]
fn transactions_start_with_all_modes() {
    with_session("start", |s| {
        for (sql, level) in [
            ("BEGIN", "repeatable read"),
            ("START TRANSACTION", "repeatable read"),
            ("BEGIN READ WRITE", "repeatable read"),
            ("BEGIN ISOLATION LEVEL READ UNCOMMITTED", "repeatable read"),
            ("BEGIN ISOLATION LEVEL SERIALIZABLE", "serializable"),
            (
                "BEGIN TRANSACTION ISOLATION LEVEL SERIALIZABLE, READ WRITE, NOT DEFERRABLE",
                "serializable",
            ),
            (
                "START TRANSACTION READ ONLY ISOLATION LEVEL SERIALIZABLE DEFERRABLE",
                "serializable",
            ),
            (
                "BEGIN; SET TRANSACTION ISOLATION LEVEL SERIALIZABLE",
                "serializable",
            ),
        ] {
            run(s, sql);
            assert_eq!(s.tx_status(), TxStatus::InTransaction);
            assert_eq!(isolation(s), level, "{sql}");
            run(s, "END");
            assert_eq!(s.tx_status(), TxStatus::Idle);
        }
        run(s, "BEGIN; INSERT INTO t VALUES (1); ABORT");
        run(s, "INSERT INTO t VALUES (1)");
        assert_eq!(sqlstate(s, "BEGIN READ"), "42601");
    });
}

#[test]
fn read_only_transactions_refuse_changes() {
    with_session("read_only", |s| {
        for begin in ["BEGIN READ ONLY", "BEGIN; SET TRANSACTION READ ONLY"] {
            for change in [
                "INSERT INTO t VALUES (1)",
                "UPDATE t SET id = 2",
                "DELETE FROM t",
                "CREATE TABLE u (id INT)",
                "DROP TABLE t",
                "ALTER TABLE t ADD COLUMN n INT",
                "CREATE INDEX i ON t (id)",
            ] {
                run(s, begin);
                run(s, "SELECT * FROM t");
                assert_eq!(sqlstate(s, change), "25006", "{begin}; {change}");
                assert_eq!(s.tx_status(), TxStatus::Failed);
                run(s, "ROLLBACK");
            }
        }
        // Only that transaction.
        run(s, "BEGIN; INSERT INTO t VALUES (1); COMMIT");
        run(s, "BEGIN READ ONLY; COMMIT; INSERT INTO t VALUES (2)");
    });
}

#[test]
fn modes_are_set_before_the_first_statement() {
    with_session("late", |s| {
        for mode in ["ISOLATION LEVEL SERIALIZABLE", "READ WRITE"] {
            run(s, "BEGIN; INSERT INTO t VALUES (1)");
            assert_eq!(sqlstate(s, &format!("SET TRANSACTION {mode}")), "25001");
            run(s, "ROLLBACK");
        }
        // This is possible at any time, and keeps earlier changes.
        run(
            s,
            "BEGIN; INSERT INTO t VALUES (1); SET TRANSACTION READ ONLY; COMMIT",
        );
        assert_eq!(sqlstate(s, "INSERT INTO t VALUES (1)"), "23505");
        run(s, "SET TRANSACTION READ ONLY; INSERT INTO t VALUES (2)");
    });
}

fn ids(session: &mut Session) -> Vec<String> {
    match session
        .execute("SELECT id FROM t ORDER BY id")
        .unwrap()
        .pop()
    {
        Some(QueryResult::Rows { rows, .. }) => rows.iter().map(|r| r[0].to_string()).collect(),
        other => panic!("{other:?}"),
    }
}

fn show(session: &mut Session, name: &str) -> String {
    match session.execute(&format!("SHOW {name}")).unwrap().pop() {
        Some(QueryResult::Rows { rows, .. }) => rows[0][0].to_string(),
        other => panic!("{other:?}"),
    }
}

#[test]
fn statements_sent_together_are_one_transaction() {
    with_session("together", |s| {
        let failing = "INSERT INTO t VALUES (1); CREATE TABLE u (id INT); INSERT INTO t VALUES (1)";
        assert_eq!(sqlstate(s, failing), "23505");
        assert_eq!(s.tx_status(), TxStatus::Idle);
        assert!(ids(s).is_empty());
        assert_eq!(sqlstate(s, "SELECT * FROM u"), "42P01");

        run(s, "INSERT INTO t VALUES (1); INSERT INTO t VALUES (2)");
        assert_eq!(ids(s), ["1", "2"]);

        // COMMIT and ROLLBACK end the transaction, and what follows is another one.
        assert_eq!(
            sqlstate(
                s,
                "INSERT INTO t VALUES (3); COMMIT; INSERT INTO t VALUES (4); SELECT 1/0"
            ),
            "22012"
        );
        run(
            s,
            "INSERT INTO t VALUES (5); ROLLBACK; INSERT INTO t VALUES (6)",
        );
        assert_eq!(ids(s), ["1", "2", "3", "6"]);

        // BEGIN takes the statements before it into the block.
        run(
            s,
            "INSERT INTO t VALUES (7); BEGIN; INSERT INTO t VALUES (8)",
        );
        assert_eq!(s.tx_status(), TxStatus::InTransaction);
        assert_eq!(sqlstate(s, "SELECT 1; SELECT 1/0; SELECT 1"), "22012");
        assert_eq!(s.tx_status(), TxStatus::Failed);
        run(s, "ROLLBACK");
        assert_eq!(ids(s), ["1", "2", "3", "6"]);
        run(s, "BEGIN; INSERT INTO t VALUES (9); COMMIT; SELECT 1");
        assert_eq!(ids(s).last().map(String::as_str), Some("9"));

        for sql in [
            "DELETE FROM t; BEGIN ISOLATION LEVEL SERIALIZABLE",
            "DELETE FROM t; SAVEPOINT a; SELECT 1",
        ] {
            assert!(sqlstate(s, sql).starts_with("25"), "{sql}");
            assert_eq!(s.tx_status(), TxStatus::Idle);
            assert_eq!(ids(s).len(), 5, "{sql}");
        }
        run(s, "SET TIME ZONE 'UTC'; BEGIN ISOLATION LEVEL SERIALIZABLE");
        assert_eq!(isolation(s), "serializable");
    });
}

#[test]
fn default_modes_apply_to_later_transactions() {
    with_session("defaults", |s| {
        const LEVEL: &str = "default_transaction_isolation";
        const READ_ONLY: &str = "default_transaction_read_only";
        for (set, reset) in [
            (
                "SET default_transaction_isolation = 'serializable'",
                "RESET default_transaction_isolation",
            ),
            (
                "SET SESSION default_transaction_isolation TO serializable",
                "SET default_transaction_isolation TO DEFAULT",
            ),
            (
                "SET SESSION CHARACTERISTICS AS TRANSACTION ISOLATION LEVEL SERIALIZABLE",
                "RESET ALL",
            ),
            (
                "SET SESSION CHARACTERISTICS AS TRANSACTION ISOLATION LEVEL SERIALIZABLE",
                "DISCARD ALL",
            ),
        ] {
            run(s, set);
            assert_eq!(show(s, LEVEL), "serializable", "{set}");
            assert_eq!(isolation(s), "serializable", "{set}");
            run(s, "BEGIN");
            assert_eq!(isolation(s), "serializable", "{set}");
            run(s, "COMMIT; BEGIN ISOLATION LEVEL REPEATABLE READ");
            assert_eq!(isolation(s), "repeatable read");
            run(s, "COMMIT");
            run(s, reset);
            assert_eq!(show(s, LEVEL), "repeatable read", "{reset}");
            assert_eq!(isolation(s), "repeatable read", "{reset}");
        }

        run(s, "SET default_transaction_read_only = on");
        assert_eq!(show(s, "transaction_read_only"), "on");
        assert_eq!(sqlstate(s, "INSERT INTO t VALUES (1)"), "25006");
        run(s, "BEGIN");
        assert_eq!(sqlstate(s, "INSERT INTO t VALUES (1)"), "25006");
        run(
            s,
            "ROLLBACK; BEGIN READ WRITE; INSERT INTO t VALUES (1); COMMIT",
        );
        run(s, "SET SESSION CHARACTERISTICS AS TRANSACTION READ WRITE");
        run(s, "INSERT INTO t VALUES (2)");

        // The running transaction keeps its modes, and a rollback undoes the change.
        run(
            s,
            "BEGIN; SET default_transaction_isolation = 'serializable'",
        );
        assert_eq!(isolation(s), "repeatable read");
        assert_eq!(show(s, LEVEL), "serializable");
        run(s, "ROLLBACK");
        assert_eq!(show(s, LEVEL), "repeatable read");
        run(s, "BEGIN; SET default_transaction_read_only = on; COMMIT");
        assert_eq!(show(s, READ_ONLY), "on");
        run(s, "RESET ALL; SET LOCAL default_transaction_read_only = on");
        assert_eq!(show(s, READ_ONLY), "off");

        for sql in [
            "SET default_transaction_isolation = 'chaos'",
            "SET default_transaction_read_only = 'serializable'",
        ] {
            assert_eq!(sqlstate(s, sql), "22023");
        }
    });
}
