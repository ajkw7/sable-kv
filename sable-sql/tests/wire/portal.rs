//! Portals of the extended protocol, used as cursors in SQL.

use crate::client::{Client, Message, bind, execute, parse, run, with_server};

const SELECT: &str = "SELECT id FROM t ORDER BY id";
const RETURNING: &str = "INSERT INTO t VALUES (6), (7), (8) RETURNING id";

fn with_rows(name: &str, test: impl FnOnce(&mut Client)) {
    with_server(name, |addr| {
        let mut c = Client::connect(addr);
        c.query(
            "CREATE TABLE t (id INT PRIMARY KEY); INSERT INTO t VALUES (1), (2), (3), (4), (5)",
        )
        .assert_ok();
        test(&mut c);
    });
}

/// Begins a block with an unexecuted portal for `sql`.
fn open(c: &mut Client, portal: &str, sql: &str) {
    c.query("BEGIN").assert_ok();
    c.pipeline(&[parse(sql), bind(portal, &[])]).assert_ok();
}

fn describe(kind: char, name: &str) -> Message {
    (b'D', format!("{kind}{name}\0").into_bytes())
}

#[track_caller]
fn check(c: &mut Client, sql: &str, rows: &[&str], tag: &str) {
    for extended in [false, true] {
        // Statements that do not move give the same twice.
        if extended && !sql.contains(" 0 ") {
            break;
        }
        let reply = if extended {
            c.run(&[sql])
        } else {
            c.query(sql)
        };
        assert_eq!(reply.assert_ok().rows(), rows, "{sql}");
        assert_eq!(reply.completed(), [tag], "{sql}");
    }
}

#[test]
fn fetch_and_execute_share_the_position_of_a_portal() {
    with_rows("portal_position", |c| {
        // Not executed yet.
        open(c, "p", SELECT);
        check(c, "MOVE 0 FROM p", &[], "MOVE 0");
        check(c, "FETCH 2 FROM p", &["1", "2"], "FETCH 2");
        let reply = c.pipeline(&[execute("p", 1)]);
        assert_eq!(
            (reply.tags().as_str(), reply.rows()),
            ("Ds", vec!["3".into()])
        );
        check(c, "MOVE FORWARD 1 FROM p", &[], "MOVE 1");
        let reply = c.pipeline(&[execute("p", 0)]);
        assert_eq!(
            (reply.rows(), reply.completed()),
            (vec!["5".into()], vec!["SELECT 1".into()])
        );
        // Exhausted.
        check(c, "FETCH p", &[], "FETCH 0");
        check(c, "FETCH 0 FROM p", &[], "FETCH 0");
        check(c, "MOVE ALL FROM p", &[], "MOVE 0");
        assert_eq!(c.pipeline(&[execute("p", 0)]).completed(), ["SELECT 0"]);
        c.query("COMMIT").assert_ok();

        // Partly fetched, and moved like asyncpg does it.
        open(c, "__asyncpg_portal_1__", SELECT);
        let reply = c.pipeline(&[execute("__asyncpg_portal_1__", 1)]);
        assert_eq!(reply.tags(), "Ds");
        check(c, "MOVE FORWARD 2 __asyncpg_portal_1__", &[], "MOVE 2");
        let reply = c.pipeline(&[execute("__asyncpg_portal_1__", 1)]);
        assert_eq!(reply.rows(), ["4"]);
        c.query("COMMIT").assert_ok();

        // Further on by number.
        open(c, "p", SELECT);
        check(c, "FETCH ABSOLUTE 2 FROM p", &["2"], "FETCH 1");
        check(c, "FETCH RELATIVE 2 FROM p", &["4"], "FETCH 1");
        c.query("COMMIT").assert_ok();
    });
}

#[test]
fn portals_cannot_go_back() {
    with_rows("portal_back", |c| {
        for sql in [
            "FETCH PRIOR FROM p",
            "FETCH 0 FROM p",
            "FETCH FIRST FROM p",
            "FETCH LAST FROM p",
            "FETCH ABSOLUTE 2 FROM p",
            "MOVE BACKWARD ALL FROM p",
        ] {
            open(c, "p", SELECT);
            c.pipeline(&[execute("p", 2)]).assert_ok();
            let reply = c.query(sql);
            assert_eq!(
                (reply.error().unwrap().as_str(), reply.status),
                ("55000", b'E'),
                "{sql}"
            );
            // The block has failed for portals too.
            assert_eq!(c.query("FETCH p").error().unwrap(), "25P02");
            assert_eq!(c.pipeline(&[execute("p", 1)]).error().unwrap(), "25P02");
            c.query("ROLLBACK").assert_ok();
            assert_eq!(c.query("FETCH p").error().unwrap(), "34000");
        }
    });
}

#[test]
fn portals_of_other_statements() {
    with_rows("portal_other", |c| {
        // Executed once, by whatever comes first.
        open(c, "p", RETURNING);
        check(c, "FETCH 1 FROM p", &["6"], "FETCH 1");
        assert_eq!(c.value("SELECT count(*) FROM t"), "8");
        let reply = c.pipeline(&[execute("p", 0)]);
        assert_eq!(
            (reply.rows(), reply.completed()),
            (vec!["7".into(), "8".into()], vec!["INSERT 0 3".into()])
        );
        c.query("ROLLBACK").assert_ok();
        open(c, "p", "SHOW transaction_isolation");
        assert_eq!(c.query("FETCH ALL FROM p").assert_ok().rows().len(), 1);
        c.query("ROLLBACK").assert_ok();

        // Those without rows are not executed by FETCH, and cannot be executed twice.
        for sql in [
            "DELETE FROM t",
            "INSERT INTO t VALUES (9)",
            "COMMIT",
            "CLOSE ALL",
            "",
            "COPY t TO STDOUT",
        ] {
            for fetch in ["FETCH p", "MOVE p"] {
                open(c, "p", sql);
                let reply = c.query(fetch);
                assert_eq!(
                    (reply.error().unwrap().as_str(), reply.status),
                    ("55000", b'E'),
                    "{sql}"
                );
                c.query("ROLLBACK").assert_ok();
            }
        }
        open(c, "p", "INSERT INTO t VALUES (9)");
        c.pipeline(&[execute("p", 0)]).assert_ok();
        assert_eq!(c.query("FETCH p").error().unwrap(), "55000");
        c.query("ROLLBACK").assert_ok();
        assert_eq!(c.value("SELECT count(*) FROM t"), "5");

        // An error in the statement of the portal.
        open(c, "p", "SELECT 1/0");
        let reply = c.query("FETCH p");
        assert_eq!(
            (reply.error().unwrap().as_str(), reply.status),
            ("22012", b'E')
        );
        c.query("ROLLBACK").assert_ok();
    });
}

#[test]
fn portals_that_fetch_from_portals() {
    with_rows("portal_nested", |c| {
        open(c, "p", SELECT);
        // The columns are known before the portal is executed.
        let reply = c.pipeline(&[
            parse("FETCH 3 FROM p"),
            describe('S', ""),
            bind("q", &[]),
            describe('P', "q"),
            execute("q", 1),
        ]);
        assert_eq!(reply.assert_ok().tags(), "1tT2TDs");
        check(c, "FETCH 1 FROM q", &["2"], "FETCH 1");
        check(c, "FETCH 1 FROM p", &["4"], "FETCH 1");
        c.query("COMMIT").assert_ok();

        // Itself, and one that would have to be executed first.
        for name in ["p", "q"] {
            open(c, "p", "FETCH q");
            c.pipeline(&[parse("FETCH p"), bind("q", &[])]);
            let reply = c.pipeline(&[execute(name, 0)]);
            assert_eq!(reply.error().unwrap(), "0A000");
            c.query("ROLLBACK").assert_ok();
        }
        for (sql, state) in [
            ("FETCH p", "55000"),
            ("CLOSE p", "55000"),
            ("DECLARE p CURSOR FOR SELECT 1", "42P03"),
        ] {
            open(c, "p", sql);
            assert_eq!(
                c.pipeline(&[execute("p", 0)]).error().unwrap(),
                state,
                "{sql}"
            );
            c.query("ROLLBACK").assert_ok();
        }
        open(c, "p", "MOVE q");
        assert_eq!(c.query("FETCH p").error().unwrap(), "0A000");
        c.query("ROLLBACK").assert_ok();
    });
}

#[test]
fn names_of_portals_and_cursors() {
    with_rows("portal_names", |c| {
        open(c, "My \"Portal\"", SELECT);
        check(c, "FETCH \"My \"\"Portal\"\"\"", &["1"], "FETCH 1");
        c.pipeline(&[
            parse("SELECT 7"),
            bind("Cur", &[]),
            parse("SELECT 8"),
            bind("cur", &[]),
        ])
        .assert_ok();
        check(c, "FETCH \"Cur\"", &["7"], "FETCH 1");
        check(c, "FETCH CUR", &["8"], "FETCH 1");
        c.pipeline(&[parse("SELECT 9"), bind("all", &[])])
            .assert_ok();
        c.query("CLOSE \"all\"").assert_ok();
        check(c, "FETCH \"My \"\"Portal\"\"\"", &["2"], "FETCH 1");
        c.query("DECLARE \"Decl\" CURSOR FOR SELECT 1").assert_ok();
        assert_eq!(c.query("FETCH decl").error().unwrap(), "34000");
        c.query("ROLLBACK").assert_ok();
        assert_eq!(c.query("FETCH \"\"").error().unwrap(), "34000");
    });
}

#[test]
fn portals_and_cursors_share_their_names() {
    with_rows("portal_clash", |c| {
        for hold in ["", "WITH HOLD"] {
            let declare = format!("DECLARE p CURSOR {hold} FOR SELECT 1");
            open(c, "p", SELECT);
            let reply = c.query(&declare);
            assert_eq!(
                (reply.error().unwrap().as_str(), reply.status),
                ("42P03", b'E')
            );
            c.query("ROLLBACK; BEGIN").assert_ok();
            c.query(&declare).assert_ok();
            let reply = c.pipeline(&[parse(SELECT), bind("p", &[])]);
            assert_eq!((reply.tags().as_str(), reply.status), ("1E", b'E'));
            assert_eq!(reply.error().unwrap(), "42P03");
            c.query("ROLLBACK").assert_ok();
        }
        open(c, "p", SELECT);
        assert_eq!(c.pipeline(&[bind("p", &[])]).error().unwrap(), "42P03");
        c.query("ROLLBACK").assert_ok();

        // Only the unnamed portal is replaced, and closing makes a name free.
        open(c, "", SELECT);
        c.pipeline(&[bind("", &[]), bind("p", &[])]).assert_ok();
        assert_eq!(c.query("CLOSE p").assert_ok().completed(), ["CLOSE CURSOR"]);
        c.query("DECLARE p CURSOR FOR SELECT 1").assert_ok();
        c.pipeline(&[(b'C', b"Pp\0".to_vec()), bind("p", &[]), bind("q", &[])])
            .assert_ok();
        // CLOSE ALL closes both kinds.
        c.query("DECLARE r CURSOR FOR SELECT 1; CLOSE ALL")
            .assert_ok();
        c.pipeline(&[bind("p", &[])]).assert_ok();
        c.query("SAVEPOINT s").assert_ok();
        for name in ["q", "r"] {
            assert_eq!(c.query(&format!("FETCH {name}")).error().unwrap(), "34000");
            c.query("ROLLBACK TO s").assert_ok();
        }
        // A cursor WITH HOLD keeps its name after the transaction.
        c.query("DECLARE h CURSOR WITH HOLD FOR SELECT 1; COMMIT")
            .assert_ok();
        assert_eq!(
            c.pipeline(&[parse(SELECT), bind("h", &[])])
                .error()
                .unwrap(),
            "42P03"
        );
    });
}

#[test]
fn portals_used_as_cursors_end_with_their_transaction() {
    with_rows("portal_end", |c| {
        for end in ["COMMIT", "ROLLBACK"] {
            open(c, "p", SELECT);
            check(c, "FETCH p", &["1"], "FETCH 1");
            // Also between statements that were sent together.
            let reply = c.query(&format!("{end}; BEGIN; FETCH p"));
            assert_eq!(reply.error().unwrap(), "34000", "{end}");
            c.query("ROLLBACK").assert_ok();
        }
        // Without a block, the transaction ends with the pipeline, or the query behind it.
        let mut messages = vec![parse(RETURNING), bind("p", &[])];
        messages.extend(run("FETCH 2 FROM p"));
        let reply = c.pipeline(&messages);
        assert_eq!(reply.assert_ok().rows(), ["6", "7"]);
        assert_eq!(c.query("FETCH p").error().unwrap(), "34000");
        assert_eq!(c.value("SELECT count(*) FROM t"), "8");
        c.send_all(&[
            parse("DELETE FROM t WHERE id > 5 RETURNING id"),
            bind("p", &[]),
        ]);
        assert_eq!(c.query("SELECT 0; FETCH p").assert_ok().rows(), ["0", "6"]);
        assert_eq!(c.value("SELECT count(*) FROM t"), "5");
        // An error behind it undoes what the portal did.
        c.send_all(&[parse(RETURNING), bind("p", &[])]);
        assert_eq!(c.query("FETCH p; SELECT 1/0").error().unwrap(), "22012");
        assert_eq!(c.value("SELECT count(*) FROM t"), "5");
    });
}

#[test]
fn rollback_to_ends_the_portals_opened_since_the_savepoint() {
    with_rows("portal_savepoint", |c| {
        for extended in [false, true] {
            let exec = |c: &mut Client, sql: &str| {
                if extended {
                    c.run(&[sql]).assert_ok();
                } else {
                    c.query(sql).assert_ok();
                }
            };
            open(c, "before", SELECT);
            exec(c, "SAVEPOINT a");
            c.pipeline(&[parse(RETURNING), bind("undone", &[]), execute("undone", 1)])
                .assert_ok();
            exec(c, "SAVEPOINT b");
            c.pipeline(&[parse(SELECT), bind("released", &[])])
                .assert_ok();
            exec(c, "RELEASE SAVEPOINT b");
            exec(c, "ROLLBACK TO SAVEPOINT a");
            check(c, "FETCH 1 FROM before", &["1"], "FETCH 1");

            // Its name is free again, and the savepoint is still there.
            c.pipeline(&[parse(SELECT), bind("undone", &[])])
                .assert_ok();
            exec(c, "RELEASE SAVEPOINT a");
            exec(c, "SAVEPOINT c");
            exec(c, "ROLLBACK TO SAVEPOINT c");
            check(c, "FETCH 1 FROM undone", &["1"], "FETCH 1");
            let reply = c.pipeline(&[execute("released", 0)]);
            assert_eq!(reply.error().unwrap(), "34000");
            c.query("ROLLBACK").assert_ok();
        }
    });
}

/// Its rows are too many for memory, so they are read from a file.
#[test]
fn large_portals_are_fetched_in_parts() {
    with_rows("portal_large", |c| {
        let text = "x".repeat(3000);
        let select = format!("SELECT i, '{text}' || i FROM generate_series(1, 3000) i ORDER BY i");
        let returning = format!(
            "INSERT INTO t SELECT i FROM generate_series(11, 3010) i RETURNING id - 10, '{text}' || (id - 10)"
        );
        for (sql, tag) in [(select, "SELECT 1498"), (returning, "INSERT 0 3000")] {
            open(c, "p", &sql);
            let row = |n: usize| format!("{n}|{text}{n}");
            let reply = c.pipeline(&[execute("p", 2), execute("p", 1498)]);
            let rows = reply.assert_ok().rows();
            assert_eq!(rows.len(), 1500);
            assert!(rows[0] == row(1) && rows[1499] == row(1500));
            assert_eq!(c.query("MOVE 1 FROM p").completed(), ["MOVE 1"]);
            assert!(c.query("FETCH p").rows() == [row(1502)]);
            let reply = c.pipeline(&[execute("p", 0)]);
            assert_eq!(reply.assert_ok().completed(), [tag]);
            assert!(reply.rows()[1497] == row(3000));
            c.query("ROLLBACK").assert_ok();
        }
    });
}
