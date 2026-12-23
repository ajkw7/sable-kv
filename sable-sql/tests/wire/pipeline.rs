//! Outside of a transaction block, the statements between two `Sync` messages are one
//! transaction.

use std::thread;
use std::time::{Duration, Instant};

use crate::client::{Client, bind, execute, parse, run, run_with, with_server};

const COUNT: &str = "SELECT count(*) FROM t";
const INSERT_1: &str = "INSERT INTO t VALUES (1, 0)";
const INSERT_2: &str = "INSERT INTO t VALUES (2, 0)";

fn with_table(name: &str, test: impl FnOnce(&mut Client, &mut Client)) {
    with_server(name, |addr| {
        let (mut a, mut b) = (Client::connect(addr), Client::connect(addr));
        a.query("CREATE TABLE t (id INT PRIMARY KEY, n INT)")
            .assert_ok();
        test(&mut a, &mut b);
    });
}

#[test]
fn a_pipeline_commits_at_sync() {
    with_table("commit", |a, b| {
        a.send_all(&run(INSERT_1));
        a.send_all(&run(COUNT));
        a.send(b'H', b"");
        let seen: String = (0..7).map(|_| a.read_msg().0 as char).collect();
        // The statement sees the one before it, but nobody else does before Sync.
        assert_eq!(seen, "12C12DC");
        assert_eq!(b.value(COUNT), "0");
        let reply = a.pipeline(&run(INSERT_2));
        assert_eq!((reply.tags().as_str(), reply.status), ("12C", b'I'));
        assert_eq!(b.value(COUNT), "2");
    });
}

#[test]
fn an_error_undoes_the_whole_pipeline() {
    with_table("undo", |a, b| {
        // An error in any message, not only in Execute.
        for (messages, code) in [
            (run("SELECT 1/0"), "22012"),
            (run("SELEC"), "42601"),
            (run("SELECT * FROM missing"), "42P01"),
            (run("INSERT INTO t VALUES (1, 1)"), "23505"),
            (vec![parse("SELECT $1::BIGINT"), bind("", &["x"])], "22P02"),
            (vec![execute("missing", 0)], "34000"),
            (vec![(b'D', b"Pmissing\0".to_vec())], "34000"),
            (vec![(b'F', Vec::new())], "0A000"),
            (run("DEALLOCATE missing"), "26000"),
            (run("SAVEPOINT s"), "25P01"),
        ] {
            let mut pipeline = run(INSERT_1);
            pipeline.extend(messages);
            // Skipped, like everything else until Sync.
            pipeline.extend(run(INSERT_2));
            pipeline.push((b'Q', b"INSERT INTO t VALUES (3, 0)\0".to_vec()));
            let reply = a.pipeline(&pipeline);
            assert_eq!(reply.error().as_deref(), Some(code));
            assert!(reply.tags().ends_with('E'), "{}", reply.tags());
            assert_eq!(reply.status, b'I', "{code}");
            assert_eq!(b.value(COUNT), "0", "{code}");
        }
        // The connection goes on.
        a.run(&[INSERT_1]).assert_ok();
        assert_eq!(b.value(COUNT), "1");
    });
}

#[test]
fn schema_changes_are_part_of_the_pipeline() {
    with_table("ddl", |a, b| {
        let create = [
            "CREATE TABLE u (id INT PRIMARY KEY)",
            "CREATE INDEX ui ON u (id)",
            "INSERT INTO u VALUES (1)",
            "ALTER TABLE u ADD COLUMN n INT DEFAULT 7",
            "SELECT n FROM u",
        ];
        let failing = [&create[..], &["SELECT 1/0"]].concat();
        let reply = a.run(&failing);
        assert_eq!(reply.error().as_deref(), Some("22012"));
        assert_eq!(b.query("SELECT * FROM u").error().unwrap(), "42P01");

        let reply = a.run(&create);
        assert_eq!(reply.assert_ok().rows(), ["7"]);
        assert_eq!(b.value("SELECT n FROM u"), "7");
    });
}

#[test]
fn transaction_blocks_in_a_pipeline() {
    with_table("blocks", |a, b| {
        // Statements before BEGIN become part of the block.
        let reply = a.run(&[INSERT_1, "BEGIN", INSERT_2]);
        assert_eq!(reply.assert_ok().status, b'T');
        assert_eq!(b.value(COUNT), "0");
        // An error fails the block, whichever message has it.
        let reply = a.run(&["SELEC"]);
        assert_eq!(
            (reply.error().unwrap(), reply.status),
            ("42601".into(), b'E')
        );
        let reply = a.run(&["SELECT 1"]);
        assert_eq!(
            (reply.error().unwrap(), reply.status),
            ("25P02".into(), b'E')
        );
        let reply = a.run(&["COMMIT"]);
        assert_eq!(reply.assert_ok().completed(), ["ROLLBACK"]);
        assert_eq!(reply.status, b'I');
        assert_eq!(b.value(COUNT), "0");

        // COMMIT keeps what is before it. The statements after it are another transaction.
        let reply = a.run(&["BEGIN", INSERT_1, "COMMIT", INSERT_2, "SELECT 1/0"]);
        assert_eq!(
            (reply.error().unwrap(), reply.status),
            ("22012".into(), b'I')
        );
        assert_eq!(b.value("SELECT id FROM t"), "1");
        // Also without BEGIN.
        a.run(&[INSERT_2, "COMMIT", "DELETE FROM t", "ROLLBACK", COUNT])
            .assert_ok();
        assert_eq!(b.value(COUNT), "2");

        // An error after BEGIN leaves the block failed until it is ended.
        let reply = a.run(&["BEGIN", "DELETE FROM t", "SELECT 1/0", "COMMIT"]);
        assert_eq!(
            (reply.error().unwrap(), reply.status),
            ("22012".into(), b'E')
        );
        assert_eq!(a.run(&["ROLLBACK"]).assert_ok().status, b'I');
        assert_eq!(b.value(COUNT), "2");
    });
}

#[test]
fn a_conflict_at_sync_is_reported_before_ready_for_query() {
    with_table("conflict", |a, b| {
        a.run(&[INSERT_1]).assert_ok();
        a.send_all(&run("UPDATE t SET n = n + 1"));
        a.send(b'H', b"");
        let seen: String = (0..3).map(|_| a.read_msg().0 as char).collect();
        assert_eq!(seen, "12C");
        b.query("UPDATE t SET n = n + 10").assert_ok();

        let reply = a.pipeline(&[]);
        assert_eq!((reply.tags().as_str(), reply.status), ("E", b'I'));
        assert_eq!(reply.error().unwrap(), "40001");
        assert_eq!(b.value("SELECT n FROM t"), "10");
        // It is reported once.
        assert_eq!(a.pipeline(&[]).tags(), "");

        // Without Flush, the success of the last statement has not been sent. The error takes
        // its place, however late Sync is.
        a.send_all(&run("UPDATE t SET n = n + 1"));
        a.send(b'H', b"");
        (0..3).for_each(|_| drop(a.read_msg()));
        b.query("UPDATE t SET n = n + 10").assert_ok();
        a.send_all(&run(INSERT_2));
        thread::sleep(Duration::from_millis(100));
        let reply = a.pipeline(&[]);
        assert_eq!((reply.tags().as_str(), reply.status), ("12E", b'I'));
        assert_eq!(reply.error().unwrap(), "40001");

        // The rows of a statement have been sent by then, and other answers stay.
        a.send_all(&run("UPDATE t SET n = n + 1 RETURNING n"));
        assert_eq!(a.read_msg().0, b'1');
        b.query("UPDATE t SET n = n + 10").assert_ok();
        assert_eq!(a.pipeline(&[]).tags(), "2DE");
        a.send_all(&run("UPDATE t SET n = n + 1"));
        a.send_all(&[(b'C', b"P\0".to_vec())]);
        let seen: String = (0..4).map(|_| a.read_msg().0 as char).collect();
        assert_eq!(seen, "12C3");
        b.query("UPDATE t SET n = n + 10").assert_ok();
        assert_eq!(a.pipeline(&[]).tags(), "E");

        // COMMIT reports it itself, and what follows is skipped.
        a.send_all(&run("UPDATE t SET n = n + 1"));
        a.send(b'H', b"");
        (0..3).for_each(|_| drop(a.read_msg()));
        b.query("UPDATE t SET n = n + 10").assert_ok();
        let reply = a.run(&["COMMIT", INSERT_2]);
        assert_eq!((reply.tags().as_str(), reply.status), ("12E", b'I'));
        assert_eq!(b.value(COUNT), "1");
    });
}

#[test]
fn a_simple_query_ends_the_pipeline_before_it() {
    with_table("mixed", |a, b| {
        a.send_all(&run(INSERT_1));
        let reply = a.query("SELECT 1/0");
        assert_eq!(
            (reply.error().unwrap(), reply.status),
            ("22012".into(), b'I')
        );
        assert_eq!(b.value(COUNT), "0");
        for sql in ["SELECT 1", "", "-- nothing"] {
            a.send_all(&run(INSERT_1));
            assert_eq!(a.query(sql).assert_ok().status, b'I');
            assert_eq!(b.value(COUNT), "1", "{sql:?}");
            a.query("DELETE FROM t").assert_ok();
        }
        a.send_all(&run(INSERT_1));
        assert_eq!(a.query("SELEC").error().unwrap(), "42601");
        assert_eq!(b.value(COUNT), "0");
    });
}

#[test]
fn portals_end_with_the_transaction_of_the_pipeline() {
    with_table("portals", |a, _| {
        a.query("INSERT INTO t VALUES (1, 0), (2, 0), (3, 0)")
            .assert_ok();
        let select = || [parse("SELECT id FROM t"), bind("p", &[]), execute("p", 2)];
        // Suspended, and continued behind another statement.
        let mut messages = select().to_vec();
        messages.extend(run("DELETE FROM t WHERE id = 3"));
        messages.push(execute("p", 2));
        let reply = a.pipeline(&messages);
        assert_eq!(reply.assert_ok().tags(), "12DDs12CDC");
        assert_eq!(a.pipeline(&[execute("p", 1)]).error().unwrap(), "34000");

        a.pipeline(&select()).assert_ok();
        assert_eq!(a.pipeline(&[execute("p", 1)]).error().unwrap(), "34000");

        let mut messages = select().to_vec();
        messages.extend(run("COMMIT"));
        messages.push(execute("p", 1));
        assert_eq!(a.pipeline(&messages).error().unwrap(), "34000");

        // In a failed block, a portal does not go on either.
        a.query("BEGIN").assert_ok();
        a.pipeline(&select()).assert_ok();
        a.query("SELECT 1/0");
        assert_eq!(a.pipeline(&[execute("p", 1)]).error().unwrap(), "25P02");
    });
}

#[test]
fn leaving_before_sync_undoes_the_pipeline() {
    with_table("leave", |a, b| {
        let addr = a.stream.peer_addr().unwrap();
        for terminate in [true, false] {
            let mut c = Client::connect(addr);
            c.send_all(&run(INSERT_1));
            c.send(b'H', b"");
            assert_eq!((0..3).map(|_| c.read_msg().0).last(), Some(b'C'));
            if terminate {
                c.send(b'X', b"");
            }
            drop(c);
            thread::sleep(Duration::from_millis(100));
            assert_eq!(b.value(COUNT), "0");
        }
    });
}

#[test]
fn a_cancelled_statement_undoes_the_pipeline() {
    with_table("cancel", |a, b| {
        a.query("CREATE TABLE big (id INT PRIMARY KEY)").assert_ok();
        let values: Vec<String> = (0..2000).map(|i| format!("({i})")).collect();
        a.query(&format!("INSERT INTO big VALUES {}", values.join(",")))
            .assert_ok();
        a.send_all(&run(INSERT_1));
        a.send_all(&run(
            "SELECT count(*) FROM big x, big y, big z WHERE x.id + y.id + z.id < 0",
        ));
        a.send(b'S', b"");
        let start = Instant::now();
        // Between two statements a request has no effect, so it is repeated.
        a.stream
            .set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        while a.stream.peek(&mut [0; 64]).unwrap_or(0) < 45 {
            assert!(start.elapsed() < Duration::from_secs(60));
            a.cancel();
        }
        a.stream.set_read_timeout(None).unwrap();
        let reply = a.read_reply();
        assert_eq!(
            (reply.error().unwrap(), reply.status),
            ("57014".into(), b'I')
        );
        assert_eq!(b.value(COUNT), "0");
    });
}

#[test]
fn parameters_and_reads_of_own_writes() {
    with_table("params", |a, _| {
        let mut messages = Vec::new();
        for id in ["5", "6"] {
            messages.extend(run_with("INSERT INTO t VALUES ($1, $2)", &[id, "1"]));
        }
        messages.extend(run_with(
            "SELECT id FROM t WHERE n = $1 ORDER BY id",
            &["1"],
        ));
        assert_eq!(a.pipeline(&messages).assert_ok().rows(), ["5", "6"]);
    });
}
