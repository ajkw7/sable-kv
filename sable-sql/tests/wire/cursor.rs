use std::net::SocketAddr;

use crate::client::{Client, bind, execute, parse, run, run_with, with_server};

#[test]
fn forward_only_cursors_fetch_and_close_inside_a_transaction() {
    with_server("cursor", |addr| {
        let mut c = Client::connect(addr);
        c.query("CREATE TABLE t (id INT PRIMARY KEY)").assert_ok();
        for id in 1..=4 {
            c.query(&format!("INSERT INTO t VALUES ({id})")).assert_ok();
        }

        c.query("BEGIN").assert_ok();
        assert_eq!(
            c.query("SELECT id FROM t ORDER BY id").rows(),
            ["1", "2", "3", "4"]
        );
        assert_eq!(
            c.query("DECLARE c CURSOR FOR SELECT id FROM t ORDER BY id")
                .assert_ok()
                .completed(),
            ["DECLARE CURSOR"]
        );
        assert_eq!(c.query("FETCH 2 FROM c").assert_ok().rows(), ["1", "2"]);
        assert_eq!(c.query("FETCH ALL FROM c").assert_ok().rows(), ["3", "4"]);
        assert!(c.query("FETCH FROM c").assert_ok().rows().is_empty());
        assert_eq!(c.query("CLOSE c").assert_ok().completed(), ["CLOSE CURSOR"]);
        assert_eq!(c.query("COMMIT").assert_ok().completed(), ["COMMIT"]);
        assert_eq!(c.query("FETCH FROM c").error().as_deref(), Some("34000"));
    });
}

#[test]
fn cursors_without_hold_require_a_transaction() {
    with_server("cursor_options", |addr| {
        let mut c = Client::connect(addr);
        assert_eq!(
            c.query("DECLARE c CURSOR FOR SELECT 1").error().as_deref(),
            Some("25P01")
        );
        assert_eq!(
            c.query("DECLARE c SCROLL CURSOR FOR SELECT 1")
                .error()
                .as_deref(),
            Some("25P01")
        );
        c.query("BEGIN").assert_ok();
        c.query("DECLARE c CURSOR FOR SELECT 1").assert_ok();
        assert_eq!(
            c.query("DECLARE c CURSOR FOR SELECT 2").error().as_deref(),
            Some("42P03")
        );
        c.query("ROLLBACK").assert_ok();
        assert_eq!(c.query("FETCH FROM c").error().as_deref(), Some("34000"));
    });
}

fn with_rows(name: &str, test: impl FnOnce(&mut Client, SocketAddr)) {
    with_server(name, |addr| {
        let mut c = Client::connect(addr);
        c.query("CREATE TABLE t (id INT PRIMARY KEY, s TEXT); INSERT INTO t VALUES (1, 'a'), (2, 'b'), (3, 'c'), (4, 'd'), (5, 'e')")
            .assert_ok();
        test(&mut c, addr);
    });
}

const DECLARE: &str = "DECLARE c NO SCROLL CURSOR WITHOUT HOLD FOR SELECT id FROM t ORDER BY id";

#[test]
fn all_forward_directions_and_move() {
    with_rows("cursor_forward", |c, _| {
        c.query("BEGIN").assert_ok();
        for (sql, rows, tag) in [
            (DECLARE, &[][..], "DECLARE CURSOR"),
            ("FETCH c", &["1"], "FETCH 1"),
            ("FETCH NEXT FROM c", &["2"], "FETCH 1"),
            ("MOVE FORWARD 1 IN c", &[], "MOVE 1"),
            ("FETCH FORWARD FROM C", &["4"], "FETCH 1"),
            ("FETCH FORWARD 10 FROM \"c\"", &["5"], "FETCH 1"),
            ("FETCH ALL IN c", &[], "FETCH 0"),
            ("MOVE NEXT FROM c", &[], "MOVE 0"),
            ("CLOSE c", &[], "CLOSE CURSOR"),
            (DECLARE, &[], "DECLARE CURSOR"),
            ("FETCH 2 c", &["1", "2"], "FETCH 2"),
            ("MOVE 2 FROM c", &[], "MOVE 2"),
            ("FETCH FORWARD ALL FROM c", &["5"], "FETCH 1"),
            ("CLOSE ALL", &[], "CLOSE CURSOR ALL"),
        ] {
            let reply = c.query(sql);
            assert_eq!(reply.assert_ok().rows(), rows, "{sql}");
            assert_eq!(reply.completed(), [tag], "{sql}");
        }
        assert_eq!(c.query("FETCH c").error().unwrap(), "34000");
    });
}

#[test]
fn unsupported_cursors_are_refused() {
    with_rows("cursor_refused", |c, _| {
        for (sql, state) in [
            // The cursor is declared with NO SCROLL.
            ("FETCH PRIOR FROM c", "55000"),
            ("FETCH FIRST FROM c", "55000"),
            ("FETCH LAST FROM c", "55000"),
            ("FETCH ABSOLUTE 2 FROM c", "55000"),
            ("FETCH RELATIVE -1 FROM c", "55000"),
            ("FETCH BACKWARD ALL FROM c", "55000"),
            ("FETCH FORWARD -1 FROM c", "55000"),
            ("FETCH -1 FROM c", "55000"),
            ("FETCH 0 FROM c", "55000"),
            ("MOVE BACKWARD 1 FROM c", "55000"),
            ("DECLARE d BINARY CURSOR FOR SELECT 1", "0A000"),
            ("DECLARE d SCROLL NO SCROLL CURSOR FOR SELECT 1", "42P11"),
            ("FETCH ABSOLUTE FROM c", "42601"),
            ("FETCH RELATIVE - FROM c", "42601"),
            ("FETCH 1.5 FROM c", "42601"),
            ("FETCH $1 FROM c", "42601"),
        ] {
            c.query("BEGIN").assert_ok();
            c.query(DECLARE).assert_ok();
            c.query("MOVE 2 FROM c").assert_ok();
            assert_eq!(c.query(sql).error().as_deref(), Some(state), "{sql}");
            c.query("ROLLBACK").assert_ok();
        }
        for sql in [
            "DECLARE d CURSOR FOR DELETE FROM t",
            "DECLARE d CURSOR",
            "CLOSE",
        ] {
            assert_eq!(c.query(sql).error().as_deref(), Some("42601"), "{sql}");
        }
        // Statements that were sent together are no transaction block.
        for reply in [c.query(&format!("{DECLARE}; FETCH c")), c.run(&[DECLARE])] {
            assert_eq!(reply.error().unwrap(), "25P01");
        }
    });
}

#[test]
fn cursors_see_the_table_as_it_was() {
    with_rows("cursor_snapshot", |c, addr| {
        c.query("BEGIN").assert_ok();
        c.query(DECLARE).assert_ok();
        assert_eq!(c.query("FETCH c").rows(), ["1"]);
        c.query("DELETE FROM t WHERE id > 2; INSERT INTO t VALUES (0, 'z')")
            .assert_ok();
        Client::connect(addr)
            .query("INSERT INTO t VALUES (9, 'x')")
            .assert_ok();
        assert_eq!(c.query("FETCH ALL FROM c").rows(), ["2", "3", "4", "5"]);
    });
}

#[test]
fn cursors_end_with_their_transaction_or_savepoint() {
    with_rows("cursor_end", |c, _| {
        for end in ["COMMIT", "ROLLBACK"] {
            c.query("BEGIN").assert_ok();
            c.query(DECLARE).assert_ok();
            c.query(end).assert_ok();
            c.query("BEGIN").assert_ok();
            let reply = c.query("FETCH c");
            assert_eq!(
                (reply.error().unwrap(), reply.status),
                ("34000".into(), b'E')
            );
            c.query("ROLLBACK").assert_ok();
        }

        c.query("BEGIN").assert_ok();
        c.query(DECLARE).assert_ok();
        c.query("SAVEPOINT a").assert_ok();
        c.query("DECLARE inner_a CURSOR FOR SELECT 1").assert_ok();
        c.query("SAVEPOINT b").assert_ok();
        c.query("DECLARE inner_b CURSOR FOR SELECT 2 UNION ALL SELECT 3")
            .assert_ok();
        c.query("RELEASE b").assert_ok();
        c.query("SAVEPOINT b").assert_ok();
        assert_eq!(c.query("SELECT 1/0").status, b'E');
        assert_eq!(c.query("FETCH c").error().unwrap(), "25P02");
        c.query("ROLLBACK TO b").assert_ok();
        // Declared before the second savepoint of this name.
        assert_eq!(c.query("FETCH inner_b").assert_ok().rows(), ["2"]);
        c.query("ROLLBACK TO a").assert_ok();
        assert_eq!(c.query("FETCH c").assert_ok().rows(), ["1"]);
        assert_eq!(c.query("FETCH inner_a").error().unwrap(), "34000");
        c.query("ROLLBACK TO a").assert_ok();
        assert_eq!(c.query("FETCH inner_b").error().unwrap(), "34000");
    });
}

#[test]
fn cursors_in_the_extended_protocol() {
    with_rows("cursor_ext", |c, _| {
        let declare = "DECLARE \"Cur\" CURSOR FOR SELECT id, s FROM t WHERE id >= $1 ORDER BY id";
        let mut messages = run("BEGIN");
        messages.extend(run_with(declare, &["3"]));
        // Like psycopg, which describes the cursor itself.
        messages.push((b'D', b"PCur\0".to_vec()));
        messages.extend([
            parse("FETCH FORWARD 2 FROM \"Cur\""),
            (b'D', b"S\0".to_vec()),
            bind("", &[]),
            (b'D', b"P\0".to_vec()),
            execute("", 0),
        ]);
        messages.extend(run("MOVE \"Cur\""));
        let reply = c.pipeline(&messages);
        assert_eq!(reply.assert_ok().tags(), "12C12CT1tT2TDDC12C");
        assert_eq!(reply.rows(), ["3|c", "4|d"]);
        assert_eq!(
            reply.completed(),
            ["BEGIN", "DECLARE CURSOR", "FETCH 2", "MOVE 1"]
        );

        // Close does the same as CLOSE.
        assert_eq!(c.pipeline(&[(b'C', b"PCur\0".to_vec())]).tags(), "3");
        let reply = c.pipeline(&[parse("FETCH \"Cur\""), (b'D', b"S\0".to_vec())]);
        assert_eq!(
            (reply.error().unwrap(), reply.status),
            ("34000".into(), b'E')
        );
    });
}

#[test]
fn scroll_cursors_go_everywhere() {
    with_rows("cursor_scroll", |c, _| {
        for scroll in ["SCROLL", ""] {
            c.query("BEGIN").assert_ok();
            c.query(&format!(
                "DECLARE c {scroll} CURSOR FOR SELECT id FROM t ORDER BY id"
            ))
            .assert_ok();
            for (sql, rows, tag) in [
                // Before the first row.
                ("FETCH 0 FROM c", &[][..], "FETCH 0"),
                ("FETCH PRIOR FROM c", &[], "FETCH 0"),
                ("FETCH LAST FROM c", &["5"], "FETCH 1"),
                ("FETCH PRIOR FROM c", &["4"], "FETCH 1"),
                ("FETCH 0 FROM c", &["4"], "FETCH 1"),
                ("FETCH RELATIVE 0 FROM c", &["4"], "FETCH 1"),
                ("MOVE 0 FROM c", &[], "MOVE 1"),
                ("FETCH BACKWARD 2 FROM c", &["3", "2"], "FETCH 2"),
                ("FETCH FIRST FROM c", &["1"], "FETCH 1"),
                ("FETCH ABSOLUTE 4 FROM c", &["4"], "FETCH 1"),
                ("FETCH ABSOLUTE -4 FROM c", &["2"], "FETCH 1"),
                ("FETCH RELATIVE 2 FROM c", &["4"], "FETCH 1"),
                ("FETCH RELATIVE -3 FROM c", &["1"], "FETCH 1"),
                ("FETCH -1 FROM c", &[], "FETCH 0"),
                ("FETCH NEXT FROM c", &["1"], "FETCH 1"),
                ("FETCH BACKWARD -2 FROM c", &["2", "3"], "FETCH 2"),
                // After the last row.
                ("FETCH ABSOLUTE 9 FROM c", &[], "FETCH 0"),
                ("FETCH NEXT FROM c", &[], "FETCH 0"),
                ("FETCH 0 FROM c", &[], "FETCH 0"),
                ("FETCH BACKWARD FROM c", &["5"], "FETCH 1"),
                ("MOVE FORWARD ALL FROM c", &[], "MOVE 0"),
                (
                    "FETCH BACKWARD ALL FROM c",
                    &["5", "4", "3", "2", "1"],
                    "FETCH 5",
                ),
                ("MOVE LAST FROM c", &[], "MOVE 1"),
                ("MOVE BACKWARD ALL FROM c", &[], "MOVE 4"),
                ("MOVE ABSOLUTE 3 FROM c", &[], "MOVE 1"),
                ("MOVE ABSOLUTE 0 FROM c", &[], "MOVE 0"),
                ("FETCH c", &["1"], "FETCH 1"),
                ("FETCH ABSOLUTE -9 FROM c", &[], "FETCH 0"),
                (
                    "FETCH 9223372036854775807 FROM c",
                    &["1", "2", "3", "4", "5"],
                    "FETCH 5",
                ),
                ("FETCH RELATIVE -9223372036854775807 FROM c", &[], "FETCH 0"),
                ("FETCH c", &["1"], "FETCH 1"),
            ] {
                let reply = c.query(sql);
                assert_eq!(reply.assert_ok().rows(), rows, "{sql}");
                assert_eq!(reply.completed(), [tag], "{sql}");
            }
            c.query("COMMIT").assert_ok();
        }
    });
}

/// The names of columns that begin a direction are still names of cursors.
#[test]
fn cursors_can_have_the_names_of_directions() {
    with_rows("cursor_names", |c, _| {
        c.query("BEGIN; DECLARE prior CURSOR FOR SELECT 1; DECLARE absolute CURSOR FOR SELECT 2")
            .assert_ok();
        assert_eq!(c.query("FETCH prior").assert_ok().rows(), ["1"]);
        assert_eq!(
            c.query("FETCH PRIOR FROM prior").assert_ok().rows().len(),
            0
        );
        assert_eq!(c.query("FETCH NEXT absolute").assert_ok().rows(), ["2"]);
    });
}

const HOLD: &str = "DECLARE h CURSOR WITH HOLD FOR SELECT id FROM t ORDER BY id";

#[test]
fn held_cursors_stay_after_their_transaction() {
    with_rows("cursor_hold", |c, addr| {
        // Outside of a transaction block.
        c.query(HOLD).assert_ok();
        assert_eq!(c.query("FETCH 2 FROM h").assert_ok().rows(), ["1", "2"]);
        assert_eq!(c.query(HOLD).error().unwrap(), "42P03");
        c.query("DELETE FROM t WHERE id = 3").assert_ok();
        assert_eq!(c.query("FETCH h").assert_ok().rows(), ["3"]);
        // Other sessions do not see it.
        let mut other = Client::connect(addr);
        assert_eq!(other.query("FETCH h").error().unwrap(), "34000");
        // It is not part of later transactions, but it moves in them.
        c.query("BEGIN; SAVEPOINT a").assert_ok();
        assert_eq!(c.query("FETCH h").assert_ok().rows(), ["4"]);
        c.query("ROLLBACK TO a; ROLLBACK").assert_ok();
        assert_eq!(c.query("FETCH h").assert_ok().rows(), ["5"]);
        assert_eq!(c.query("COMMIT").error().unwrap(), "25P01");
        assert_eq!(c.query("FETCH PRIOR FROM h").assert_ok().rows(), ["4"]);
        c.query("BEGIN; CLOSE h; ROLLBACK").assert_ok();
        assert_eq!(c.query("FETCH h").error().unwrap(), "34000");

        // In a transaction block, with a cursor that ends with it.
        c.query("BEGIN; INSERT INTO t VALUES (7, 'g')").assert_ok();
        c.query(DECLARE).assert_ok();
        c.query("SAVEPOINT a").assert_ok();
        c.query(HOLD).assert_ok();
        c.query("RELEASE a").assert_ok();
        c.query("MOVE 3 FROM h").assert_ok();
        c.query("COMMIT").assert_ok();
        assert_eq!(c.query("FETCH ALL FROM h").assert_ok().rows(), ["5", "7"]);
        assert_eq!(c.query("FETCH c").error().unwrap(), "34000");
        c.query("DISCARD ALL").assert_ok();
        assert_eq!(c.query("FETCH h").error().unwrap(), "34000");

        // Sent together with other statements.
        let reply = c.query(&format!("{HOLD}; FETCH h; FETCH LAST FROM h"));
        assert_eq!(reply.assert_ok().rows(), ["1", "7"]);
        assert_eq!(c.query("FETCH PRIOR FROM h").assert_ok().rows(), ["5"]);
        c.query("CLOSE ALL").assert_ok();
        c.run(&[HOLD, "FETCH h"]).assert_ok();
        assert_eq!(c.query("FETCH h").assert_ok().rows(), ["2"]);
    });
}

#[test]
fn held_cursors_are_undone_with_their_transaction() {
    with_rows("cursor_hold_undone", |c, addr| {
        let undo = [
            format!("BEGIN; {HOLD}; ROLLBACK"),
            format!("BEGIN; SAVEPOINT a; {HOLD}; ROLLBACK TO a; COMMIT"),
        ];
        for sql in undo {
            c.query(&sql).assert_ok();
            assert_eq!(c.query("FETCH h").error().unwrap(), "34000", "{sql}");
        }
        assert_eq!(
            c.query(&format!("{HOLD}; SELECT 1/0")).error().unwrap(),
            "22012"
        );
        assert_eq!(c.query("FETCH h").error().unwrap(), "34000");
        assert_eq!(c.run(&[HOLD, "SELECT 1/0"]).error().unwrap(), "22012");
        assert_eq!(c.query("FETCH h").error().unwrap(), "34000");
        assert_eq!(
            c.query("DECLARE h CURSOR WITH HOLD FOR SELECT 1/0")
                .error()
                .unwrap(),
            "22012"
        );

        // The commit fails because of another session.
        c.query("BEGIN; UPDATE t SET s = 'x' WHERE id = 1")
            .assert_ok();
        c.query(HOLD).assert_ok();
        Client::connect(addr)
            .query("UPDATE t SET s = 'y' WHERE id = 1")
            .assert_ok();
        assert_eq!(c.query("COMMIT").error().unwrap(), "40001");
        assert_eq!(c.query("FETCH h").error().unwrap(), "34000");
    });
}

/// Adds a table whose rows are too many for the memory of a cursor.
fn add_large_table(c: &mut Client) {
    c.query(&format!(
        "CREATE TABLE large (id INT PRIMARY KEY, s TEXT);
         INSERT INTO large SELECT i, '{}' || i FROM generate_series(1, 3000) i",
        "x".repeat(3000)
    ))
    .assert_ok();
}

/// These have their rows in a file, but behave like small ones.
#[test]
fn large_cursors_behave_like_small_ones() {
    with_rows("cursor_large", |c, addr| {
        add_large_table(c);
        let rows = |c: &mut Client, sql: &str| c.query(sql).assert_ok().rows();
        c.query("BEGIN; INSERT INTO large VALUES (3001, 'mine')")
            .assert_ok();
        c.query("DECLARE c CURSOR FOR SELECT id, substr(s, 3000) FROM large ORDER BY id")
            .assert_ok();
        c.query("DECLARE whole CURSOR FOR SELECT * FROM large")
            .assert_ok();
        // Neither later changes of this transaction show, nor those of others.
        c.query("SAVEPOINT a; DELETE FROM large; DECLARE inner_a CURSOR FOR SELECT 1")
            .assert_ok();
        Client::connect(addr)
            .query("INSERT INTO large VALUES (3002, 'theirs')")
            .assert_ok();
        assert_eq!(rows(c, "FETCH 2 FROM c"), ["1|x1", "2|x2"]);
        for sql in ["MOVE 1498 FROM whole", "MOVE 1498 FROM c"] {
            assert_eq!(c.query(sql).completed(), ["MOVE 1498"]);
        }
        c.query("ROLLBACK TO a").assert_ok();
        assert_eq!(c.query("FETCH inner_a").error().unwrap(), "34000");
        c.query("ROLLBACK TO a").assert_ok();
        assert_eq!(rows(c, "FETCH c"), ["1501|x1501"]);
        assert_eq!(rows(c, "FETCH -2 FROM c"), ["1500|x1500", "1499|x1499"]);
        assert_eq!(rows(c, "FETCH LAST FROM whole"), ["3001|mine"]);
        assert_eq!(rows(c, "FETCH PRIOR FROM whole").len(), 1);
        assert_eq!(
            rows(c, "FETCH ABSOLUTE -3 FROM c"),
            ["2999|x2999"],
            "from the end"
        );
        assert_eq!(rows(c, "FETCH ALL FROM c").len(), 2);
        let mut back = rows(c, "FETCH BACKWARD ALL FROM c");
        assert_eq!(back.len(), 3001);
        back.reverse();
        assert_eq!((&*back[0], &*back[3000]), ("1|x1", "3001|"));
        c.query("COMMIT").assert_ok();
        assert_eq!(c.query("FETCH c").error().unwrap(), "34000");
    });
}

/// What a cursor has read counts, whether or not the rows were fetched.
#[test]
fn cursors_are_part_of_serializable_transactions() {
    with_rows("cursor_serializable", |c, addr| {
        add_large_table(c);
        for (sql, state) in [
            ("UPDATE large SET s = '' WHERE id = 2999", Some("40001")),
            ("INSERT INTO large VALUES (4000, '')", Some("40001")),
            ("UPDATE t SET s = 'y' WHERE id = 1", None),
        ] {
            c.query("BEGIN ISOLATION LEVEL SERIALIZABLE").assert_ok();
            c.query("DECLARE c CURSOR FOR SELECT * FROM large")
                .assert_ok();
            assert_eq!(c.query("FETCH c").assert_ok().rows().len(), 1);
            Client::connect(addr).query(sql).assert_ok();
            c.query("UPDATE t SET s = 'x' WHERE id = 5").assert_ok();
            assert_eq!(c.query("COMMIT").error().as_deref(), state, "{sql}");
        }
    });
}

#[test]
fn held_cursors_can_be_larger_than_the_memory_for_them() {
    with_rows("cursor_hold_memory", |c, _| {
        c.query(&format!("UPDATE t SET s = '{}'", "x".repeat(8_000_000)))
            .assert_ok();
        // 120 MB together.
        for name in ["a", "b", "c"] {
            c.query(&format!(
                "DECLARE {name} CURSOR WITH HOLD FOR SELECT s, id FROM t ORDER BY id"
            ))
            .assert_ok();
        }
        assert_eq!(c.query("MOVE ALL FROM a").completed(), ["MOVE 5"]);
        for name in ["a", "b", "c"] {
            let row = c.query(&format!("FETCH ABSOLUTE 4 FROM {name}")).rows();
            assert_eq!((row[0].len(), row[0].ends_with("x|4")), (8_000_002, true));
        }
    });
}
