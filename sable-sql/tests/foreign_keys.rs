//! `REFERENCES` and `FOREIGN KEY`.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod common;

use std::sync::Barrier;

use common::{check, check_errors, open, rows, with_db, with_dir};
use sable_sql::Database;

fn run(db: &Database, sql: &str) {
    db.execute(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
}

#[test]
fn references_must_exist() {
    with_db(|db| {
        run(
            db,
            "CREATE TABLE p (id INT PRIMARY KEY, code TEXT UNIQUE, a INT, b INT, UNIQUE (a, b));
             CREATE TABLE c (id INT PRIMARY KEY, p INT REFERENCES p, code TEXT REFERENCES p (code),
                             b INT, a INT, FOREIGN KEY (b, a) REFERENCES p (b, a));
             INSERT INTO p VALUES (1, 'x', 10, 20), (2, 'y', NULL, 5);
             INSERT INTO c VALUES (1, 1, 'x', 20, 10), (2, NULL, NULL, NULL, 77)",
        );
        check_errors(
            db,
            &[
                ("INSERT INTO c (id, p) VALUES (3, 9)", "23503"),
                ("INSERT INTO c (id, code) VALUES (3, 'z')", "23503"),
                ("INSERT INTO c (id, b, a) VALUES (3, 10, 20)", "23503"),
                ("UPDATE c SET p = 9 WHERE id = 1", "23503"),
                (
                    "INSERT INTO c (id, p) SELECT 3 + id, id + 1 FROM p",
                    "23503",
                ),
                (
                    "INSERT INTO c (id) VALUES (1) ON CONFLICT (id) DO UPDATE SET p = 9",
                    "23503",
                ),
                ("DELETE FROM p WHERE id = 1", "23503"),
                ("UPDATE p SET id = 3 WHERE id = 1", "23503"),
                ("UPDATE p SET code = 'w' WHERE id = 1", "23503"),
                ("UPDATE p SET b = 21 WHERE id = 1", "23503"),
            ],
        );
        let error = db
            .execute("INSERT INTO c (id, p) VALUES (3, 9)")
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("c_p_fkey") && error.contains("\"c\""),
            "{error}"
        );
        // Changes that keep the reference, and rows that nothing refers to.
        run(
            db,
            "UPDATE p SET id = 1, code = 'x' WHERE id = 1;
             UPDATE c SET b = NULL WHERE id = 1;
             UPDATE p SET b = 21 WHERE id = 1;
             DELETE FROM p WHERE id = 2;
             DELETE FROM c WHERE id = 1;
             DELETE FROM p",
        );
        check(db, &[("SELECT id FROM c", &["2"])]);
    });
}

#[test]
fn rows_are_checked_when_the_statement_ends() {
    with_db(|db| {
        run(
            db,
            "CREATE TABLE n (id INT PRIMARY KEY, up INT REFERENCES n);
             INSERT INTO n VALUES (1, 2), (2, 3), (3, 1);
             INSERT INTO n VALUES (4, 4)",
        );
        check_errors(
            db,
            &[
                ("INSERT INTO n VALUES (5, 6)", "23503"),
                ("DELETE FROM n WHERE id = 1", "23503"),
            ],
        );
        run(
            db,
            "DELETE FROM n WHERE id < 4; UPDATE n SET id = 7, up = 7; DELETE FROM n",
        );
        // One row's key is taken over by another one, and the other key is gone.
        run(
            db,
            "INSERT INTO n VALUES (1, 1), (2, 1);
             CREATE TABLE q (k INT UNIQUE, id INT PRIMARY KEY);
             CREATE TABLE r (k INT REFERENCES q (k));
             INSERT INTO q VALUES (1, 1), (2, 2);
             INSERT INTO r VALUES (1), (2)",
        );
        check_errors(db, &[("UPDATE q SET k = k - 1", "23503")]);
        check(db, &[("SELECT k FROM q ORDER BY k", &["1", "2"])]);
    });
}

#[test]
fn actions_change_the_rows_that_refer() {
    with_db(|db| {
        run(
            db,
            "CREATE TABLE p (id INT PRIMARY KEY);
             CREATE TABLE cas (id INT PRIMARY KEY, p INT REFERENCES p ON DELETE CASCADE ON UPDATE CASCADE);
             CREATE TABLE deep (cas INT REFERENCES cas (id) ON DELETE CASCADE);
             CREATE TABLE nul (p INT REFERENCES p ON DELETE SET NULL ON UPDATE SET NULL);
             CREATE TABLE def (p INT DEFAULT 0 REFERENCES p ON DELETE SET DEFAULT ON UPDATE SET DEFAULT);
             INSERT INTO p VALUES (0), (1), (2), (3);
             INSERT INTO cas VALUES (10, 1), (11, 1), (20, 2);
             INSERT INTO deep VALUES (10), (20);
             INSERT INTO nul VALUES (1), (2);
             INSERT INTO def VALUES (1), (2);
             UPDATE p SET id = 5 WHERE id = 1",
        );
        check(
            db,
            &[
                (
                    "SELECT id, p FROM cas ORDER BY id",
                    &["10|5", "11|5", "20|2"],
                ),
                ("SELECT p FROM nul ORDER BY p", &["2", "?"]),
                ("SELECT p FROM def ORDER BY p", &["0", "2"]),
            ],
        );
        run(db, "DELETE FROM p WHERE id IN (2, 5)");
        check(
            db,
            &[
                ("SELECT count(*) FROM cas", &["0"]),
                ("SELECT count(*) FROM deep", &["0"]),
                ("SELECT count(*), count(p) FROM nul", &["2|0"]),
                ("SELECT p FROM def", &["0", "0"]),
            ],
        );
        // The default must exist too.
        run(db, "INSERT INTO def VALUES (3); UPDATE def SET p = 3");
        check_errors(db, &[("DELETE FROM p", "23503")]);
        check(db, &[("SELECT count(*) FROM p", &["2"])]);

        // A cascade that ends at a row that must stay changes nothing.
        run(
            db,
            "CREATE TABLE keep (cas INT REFERENCES cas ON DELETE RESTRICT);
             INSERT INTO cas VALUES (30, 3); INSERT INTO keep VALUES (30);
             UPDATE def SET p = 0",
        );
        check_errors(db, &[("DELETE FROM p WHERE id = 3", "23503")]);
        check(
            db,
            &[
                ("SELECT id FROM cas", &["30"]),
                ("SELECT count(*) FROM p", &["2"]),
            ],
        );

        // Cycles end.
        run(
            db,
            "CREATE TABLE ring (id INT PRIMARY KEY, next INT REFERENCES ring ON DELETE CASCADE);
             INSERT INTO ring VALUES (1, 2), (2, 3), (3, 1), (4, 4);
             DELETE FROM ring WHERE id = 2",
        );
        check(db, &[("SELECT id FROM ring", &["4"])]);
    });
}

#[test]
fn checks_can_wait_for_the_commit() {
    with_db(|db| {
        run(
            db,
            "CREATE TABLE a (id INT PRIMARY KEY, b INT);
             CREATE TABLE b (id INT PRIMARY KEY, a INT REFERENCES a DEFERRABLE INITIALLY DEFERRED);
             ALTER TABLE a ADD CONSTRAINT to_b FOREIGN KEY (b) REFERENCES b DEFERRABLE",
        );
        let mut s = db.session();
        s.execute("BEGIN; INSERT INTO b VALUES (1, 1); INSERT INTO a VALUES (1, 1); COMMIT")
            .unwrap();
        s.execute("BEGIN; INSERT INTO b VALUES (2, 2)").unwrap();
        assert_eq!(s.execute("COMMIT").unwrap_err().sqlstate(), "23503");
        // Nothing of the transaction is left, and the session goes on.
        assert_eq!(rows(db, "SELECT id FROM b"), ["1"]);
        s.execute("SELECT 1").unwrap();

        // This one only waits when asked to.
        s.execute("BEGIN").unwrap();
        assert_eq!(
            s.execute("INSERT INTO a VALUES (3, 3)")
                .unwrap_err()
                .sqlstate(),
            "23503"
        );
        s.execute("ROLLBACK; BEGIN; SET CONSTRAINTS ALL DEFERRED; INSERT INTO a VALUES (3, 3)")
            .unwrap();
        s.execute("INSERT INTO b VALUES (3, 3); COMMIT").unwrap();

        // Checks are made at once when they no longer wait.
        s.execute("BEGIN; INSERT INTO b VALUES (4, 4)").unwrap();
        assert_eq!(
            s.execute("SET CONSTRAINTS ALL IMMEDIATE")
                .unwrap_err()
                .sqlstate(),
            "23503"
        );
        s.execute("ROLLBACK").unwrap();

        // What was undone, or repaired, is not checked.
        s.execute(
            "BEGIN; SAVEPOINT x; INSERT INTO b VALUES (5, 5); ROLLBACK TO x;
             INSERT INTO b VALUES (6, 6); DELETE FROM b WHERE id = 6;
             INSERT INTO b VALUES (7, 7); UPDATE b SET a = 1 WHERE id = 7; COMMIT",
        )
        .unwrap();
        // Outside of a transaction, the end of the statement is the end.
        check_errors(db, &[("INSERT INTO b VALUES (8, 8)", "23503")]);
        check(db, &[("SELECT id FROM b ORDER BY id", &["1", "3", "7"])]);
    });
}

/// However two transactions overlap, no row may end up referring to nothing.
#[test]
fn concurrent_changes_leave_no_dangling_reference() {
    with_db(|db| {
        run(
            db,
            "CREATE TABLE p (id INT PRIMARY KEY); CREATE TABLE c (p INT REFERENCES p)",
        );
        for isolation in ["READ COMMITTED", "REPEATABLE READ", "SERIALIZABLE"] {
            for insert_first in [true, false] {
                run(db, "DELETE FROM c; DELETE FROM p; INSERT INTO p VALUES (1)");
                let (mut adds, mut removes) = (db.session(), db.session());
                let begin = format!("BEGIN ISOLATION LEVEL {isolation}; SELECT * FROM p");
                adds.execute(&begin).unwrap();
                removes.execute(&begin).unwrap();
                let statements = [
                    (&mut adds, "INSERT INTO c VALUES (1)"),
                    (&mut removes, "DELETE FROM p"),
                ];
                let mut statements = Vec::from(statements);
                if !insert_first {
                    statements.reverse();
                }
                let mut done = 0;
                for (session, sql) in &mut statements {
                    if session.execute(sql).is_ok() && session.execute("COMMIT").is_ok() {
                        done += 1;
                    } else {
                        let _ = session.execute("ROLLBACK");
                    }
                }
                assert_eq!(done, 1, "{isolation} {insert_first}");
            }
        }

        // The same from threads, with any order of events.
        for round in 0..60 {
            run(db, "DELETE FROM c; DELETE FROM p; INSERT INTO p VALUES (1)");
            let barrier = Barrier::new(2);
            std::thread::scope(|scope| {
                for sql in ["INSERT INTO c VALUES (1)", "DELETE FROM p"] {
                    let barrier = &barrier;
                    scope.spawn(move || {
                        barrier.wait();
                        let _ = db.execute(sql);
                    });
                }
            });
            let dangling = "SELECT count(*) FROM c WHERE p NOT IN (SELECT id FROM p)";
            assert_eq!(rows(db, dangling), ["0"], "round {round}");
        }
    });
}

#[test]
fn definitions_are_checked() {
    with_db(|db| {
        run(
            db,
            "CREATE TABLE p (id INT PRIMARY KEY, a INT, u TEXT UNIQUE);
             CREATE TABLE nokey (a INT);
             CREATE TABLE full_ (a INT);
             INSERT INTO full_ VALUES (1)",
        );
        check_errors(
            db,
            &[
                ("CREATE TABLE c (a INT REFERENCES missing)", "42P01"),
                ("CREATE TABLE c (a INT REFERENCES nokey)", "42704"),
                ("CREATE TABLE c (a INT REFERENCES p (a))", "42830"),
                ("CREATE TABLE c (a INT REFERENCES p (x))", "42703"),
                ("CREATE TABLE c (a TEXT REFERENCES p)", "42804"),
                (
                    "CREATE TABLE c (a INT, FOREIGN KEY (a, a) REFERENCES p)",
                    "42701",
                ),
                (
                    "CREATE TABLE c (a INT, FOREIGN KEY (b) REFERENCES p)",
                    "42703",
                ),
                (
                    "ALTER TABLE full_ ADD FOREIGN KEY (a) REFERENCES p",
                    "23503",
                ),
            ],
        );
        run(
            db,
            "INSERT INTO p VALUES (1); ALTER TABLE full_ ADD CONSTRAINT f FOREIGN KEY (a) REFERENCES p",
        );
        check_errors(
            db,
            &[
                (
                    "ALTER TABLE full_ ADD CONSTRAINT f FOREIGN KEY (a) REFERENCES p",
                    "42710",
                ),
                ("INSERT INTO full_ VALUES (2)", "23503"),
                ("DROP TABLE p", "2BP01"),
                ("ALTER TABLE p DROP COLUMN id", "0A000"),
            ],
        );
        run(
            db,
            "ALTER TABLE full_ DROP CONSTRAINT f; INSERT INTO full_ VALUES (2)",
        );
        check_errors(db, &[("ALTER TABLE full_ DROP CONSTRAINT f", "42704")]);
        run(db, "ALTER TABLE full_ DROP CONSTRAINT IF EXISTS f");
        // A key that is referred to stays, and so does its table unless CASCADE says so.
        run(
            db,
            "CREATE TABLE c (u TEXT REFERENCES p (u)); INSERT INTO p VALUES (3, 3, 'x'); INSERT INTO c VALUES ('x')",
        );
        check_errors(
            db,
            &[
                ("ALTER TABLE p DROP CONSTRAINT __uniq_p_u", "2BP01"),
                ("ALTER TABLE p DROP COLUMN u", "2BP01"),
            ],
        );
        run(db, "DROP TABLE p CASCADE; INSERT INTO c VALUES ('y')");
        check(db, &[("SELECT u FROM c ORDER BY u", &["x", "y"])]);
        // What refers to a table goes first, unless that is the table itself.
        run(
            db,
            "CREATE TABLE p (id INT PRIMARY KEY); CREATE TABLE d (p INT REFERENCES p); DROP TABLE d; DROP TABLE p;
             CREATE TABLE self (id INT PRIMARY KEY, up INT REFERENCES self); DROP TABLE self",
        );
        // Tables that refer to each other can go at once, in any order.
        run(
            db,
            "CREATE TABLE p (id INT PRIMARY KEY); CREATE TABLE d (id INT PRIMARY KEY, p INT REFERENCES p);
             CREATE TABLE other (d INT REFERENCES d); INSERT INTO p VALUES (1); INSERT INTO d VALUES (1, 1)",
        );
        check_errors(
            db,
            &[
                ("DROP TABLE p, d", "2BP01"),
                ("DROP TABLE other, missing", "42P01"),
                ("DROP TABLE other,", "42601"),
            ],
        );
        check(db, &[("SELECT count(*) FROM other, d, p", &["0"])]);
        run(db, "DROP TABLE IF EXISTS p, missing, d, other, p");
        for table in ["p", "d", "other"] {
            check_errors(db, &[(&format!("SELECT * FROM {table}"), "42P01")]);
        }
    });
}

#[test]
fn foreign_keys_survive_reopening_and_renaming() {
    with_dir(|dir| {
        let db = open(dir);
        run(
            &db,
            "CREATE TABLE p (id SERIAL PRIMARY KEY);
             CREATE TABLE c (id SERIAL PRIMARY KEY, x INT, p INT REFERENCES p ON DELETE CASCADE);
             INSERT INTO p DEFAULT VALUES; INSERT INTO c (p) VALUES (1);
             ALTER TABLE p RENAME TO parent; ALTER TABLE parent RENAME COLUMN id TO nr;
             ALTER TABLE c RENAME COLUMN p TO parent; ALTER TABLE c DROP COLUMN x",
        );
        drop(db);
        let db = open(dir);
        check_errors(&db, &[("INSERT INTO c (parent) VALUES (2)", "23503")]);
        check(
            &db,
            &[
                (
                    "SELECT conname, contype, confdeltype, confupdtype, conkey, confkey, pg_get_constraintdef(oid)
                     FROM pg_constraint WHERE contype = 'f'",
                    &["c_p_fkey|f|c|a|{2}|{1}|FOREIGN KEY (parent) REFERENCES parent(nr) ON DELETE CASCADE"],
                ),
                (
                    "SELECT confrelid::regclass::TEXT, conrelid::regclass::TEXT, conindid::regclass::TEXT
                     FROM pg_constraint WHERE contype = 'f'",
                    &["parent|c|parent_pkey"],
                ),
                (
                    "SELECT k.column_name, u.table_name, u.column_name, r.delete_rule, r.unique_constraint_name
                     FROM information_schema.table_constraints t
                     JOIN information_schema.key_column_usage k ON k.constraint_name = t.constraint_name
                     JOIN information_schema.constraint_column_usage u ON u.constraint_name = t.constraint_name
                     JOIN information_schema.referential_constraints r ON r.constraint_name = t.constraint_name
                     WHERE t.constraint_type = 'FOREIGN KEY'",
                    &["parent|parent|nr|CASCADE|parent_pkey"],
                ),
            ],
        );
        run(&db, "DELETE FROM parent");
        check(&db, &[("SELECT count(*) FROM c", &["0"])]);
    });
}
