use std::io::Read;
use std::net::SocketAddr;
use std::thread;
use std::time::Duration;

use crate::client::{Client, Reply, parse, run, run_with, with_server};

const COUNT: &str = "SELECT count(*) FROM t";
const ROWS: &str = "SELECT * FROM t ORDER BY id";

fn with_table(name: &str, test: impl FnOnce(&mut Client, SocketAddr)) {
    with_server(name, |addr| {
        let mut c = Client::connect(addr);
        c.query("CREATE TABLE t (id INT PRIMARY KEY, name TEXT, x DOUBLE DEFAULT 1.5, ok BOOLEAN)")
            .assert_ok();
        test(&mut c, addr);
    });
}

impl Client {
    /// Starts a `COPY FROM STDIN` and expects to be asked for `columns` columns.
    #[track_caller]
    fn start_copy(&mut self, sql: &str, columns: u8) {
        self.send(b'Q', &[sql.as_bytes(), b"\0"].concat());
        let (tag, body) = self.read_msg();
        assert_eq!((tag as char, &body[1..3]), ('G', &[0, columns][..]));
    }

    #[track_caller]
    fn copy_in(&mut self, sql: &str, columns: u8, data: &[u8]) -> Reply {
        self.start_copy(sql, columns);
        self.send(b'd', data);
        self.send(b'c', b"");
        self.read_reply()
    }
}

#[test]
fn rows_go_in_and_out_as_text() {
    with_table("text", |c, _| {
        let data = b"1\tplain\t2.5\tt\n2\ttab\\there\\\\\t\\N\tf\n3\t\\N\t0\t\\N\n4\t\t0\ttrue\n";
        let reply = c.copy_in("COPY t FROM STDIN", 4, data);
        assert_eq!(reply.assert_ok().completed(), ["COPY 4"]);
        assert_eq!(reply.status, b'I');
        assert_eq!(
            c.query(ROWS).rows(),
            ["1|plain|2.5|t", "2|tab\there\\|-|f", "3|-|0|-", "4||0|t"]
        );

        let reply = c.query("COPY t TO STDOUT");
        assert_eq!(reply.assert_ok().tags(), "HddddcC");
        assert_eq!(reply.completed(), ["COPY 4"]);
        assert_eq!(
            String::from_utf8(reply.copy_data()).unwrap(),
            "1\tplain\t2.5\tt\n2\ttab\\there\\\\\t\\N\tf\n3\t\\N\t0\t\\N\n4\t\t0\tt\n"
        );

        // Columns that are left out get their default.
        let reply = c.copy_in(
            "COPY t (name, id) FROM STDIN WITH DELIMITER '|' NULL AS ''",
            2,
            b"a\\|b|10\n|11",
        );
        assert_eq!(reply.assert_ok().completed(), ["COPY 2"]);
        assert_eq!(
            c.query("SELECT * FROM t WHERE id >= 10 ORDER BY id").rows(),
            ["10|a|b|1.5|-", "11|-|1.5|-"]
        );
        let reply = c.query(
            "COPY (SELECT name, id FROM t WHERE id >= 10 ORDER BY id DESC) TO STDOUT
             (DELIMITER '|', NULL 'nil', HEADER)",
        );
        assert_eq!(
            reply.assert_ok().copy_data(),
            b"name|id\nnil|11\na\\|b|10\n"
        );
        let reply = c.query("COPY t (id) TO STDOUT WITH (DELIMITER E'\\t', HEADER false)");
        assert_eq!(reply.assert_ok().copy_data(), b"1\n2\n3\n4\n10\n11\n");

        // Rows of a statement that changes data.
        let reply = c.query("COPY (DELETE FROM t WHERE id > 1 RETURNING id) TO STDOUT");
        assert_eq!(reply.assert_ok().copy_data(), b"2\n3\n4\n10\n11\n");
        assert_eq!(c.value(COUNT), "1");
        assert_eq!(
            c.copy_in("COPY t FROM STDIN", 4, b"").completed(),
            ["COPY 0"]
        );
    });
}

#[test]
fn rows_go_in_and_out_as_csv() {
    with_table("csv", |c, _| {
        let data =
            b"id,name,x,ok\r\n1,\"a \"\"b\"\", c\",1,t\r\n2,,,\r\n3,\"\",2,f\r\n4,\"x\r\ny\",3,t";
        let reply = c.copy_in("COPY t FROM STDIN WITH CSV HEADER", 4, data);
        assert_eq!(reply.assert_ok().completed(), ["COPY 4"]);
        assert_eq!(
            c.query(ROWS).rows(),
            ["1|a \"b\", c|1|t", "2|-|-|-", "3||2|f", "4|x\r\ny|3|t"]
        );
        let reply = c.query("COPY t TO STDOUT (FORMAT csv, HEADER true)");
        assert_eq!(
            String::from_utf8(reply.assert_ok().copy_data()).unwrap(),
            "id,name,x,ok\n1,\"a \"\"b\"\", c\",1,t\n2,,,\n3,\"\",2,f\n4,\"x\r\ny\",3,t\n"
        );
        let reply = c.query(
            "COPY (SELECT id, name FROM t WHERE id < 3) TO STDOUT
             (FORMAT 'csv', DELIMITER ';', QUOTE '''', ESCAPE '\\', NULL 'a')",
        );
        assert_eq!(reply.assert_ok().copy_data(), b"1;a \"b\", c\n2;a\n");

        for (header, code) in [
            ("id,name", None),
            ("name,id", Some("22P04")),
            ("id", Some("22P04")),
        ] {
            let reply = c.copy_in(
                "COPY t (id, name) FROM STDIN (FORMAT csv, HEADER match)",
                2,
                format!("{header}\n9,z\n").as_bytes(),
            );
            assert_eq!(reply.error().as_deref(), code, "{}", reply.message());
        }
    });
}

#[test]
fn rows_go_in_and_out_as_binary() {
    with_server("binary", |addr| {
        let mut c = Client::connect(addr);
        for table in ["a", "b"] {
            c.query(&format!(
                "CREATE TABLE {table} (i BIGINT, f DOUBLE, s TEXT, b BOOLEAN, d DATE, t TIME, ts TIMESTAMP, tz TIMESTAMPTZ)"
            ))
            .assert_ok();
        }
        c.query(
            "INSERT INTO a VALUES (-1, 0.1, 'é\t', true, '2024-02-29', '10:20:30.5', '1999-12-31 23:59:59', '2024-01-01 00:00+02'),
             (NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL)",
        )
        .assert_ok();
        let out = c.query("COPY a TO STDOUT (FORMAT binary)");
        assert_eq!(out.assert_ok().messages[0].1[..5], [1, 0, 8, 0, 1]);
        // The header comes along with the first row.
        assert_eq!(out.tags(), "HdddcC");
        let reply = c.copy_in("COPY BINARY b FROM STDIN", 8, &out.copy_data());
        assert_eq!(reply.assert_ok().completed(), ["COPY 2"]);
        assert_eq!(
            c.query("SELECT * FROM a").rows(),
            c.query("SELECT * FROM b").rows()
        );
        let empty = c.query("COPY (SELECT 1 WHERE false) TO STDOUT BINARY");
        assert_eq!(empty.assert_ok().tags(), "HdcC");

        // A value of another width than the column's.
        c.query("CREATE TABLE n (i BIGINT)").assert_ok();
        let mut data = out.copy_data()[..19].to_vec();
        data.extend_from_slice(&[0, 1, 0, 0, 0, 4, 0, 0, 0, 1, 0xff, 0xff]);
        let reply = c.copy_in("COPY n FROM STDIN BINARY", 1, &data);
        assert_eq!(reply.error().unwrap(), "22P03");
    });
}

#[test]
fn a_failed_copy_leaves_no_rows() {
    with_table("failed", |c, _| {
        c.query("INSERT INTO t (id) VALUES (100)").assert_ok();
        c.query("CREATE TABLE strict (id INT NOT NULL, u INT UNIQUE)")
            .assert_ok();
        for (sql, columns, data, code) in [
            ("COPY t FROM STDIN", 4, &b"1\ta\t1\tt\n2\ta\n"[..], "22P04"),
            (
                "COPY t FROM STDIN",
                4,
                b"1\ta\t1\tt\n2\ta\t1\tt\tx\n",
                "22P04",
            ),
            ("COPY t FROM STDIN", 4, b"1\ta\t1\tt\n\n", "22P04"),
            ("COPY t (id) FROM STDIN", 1, b"1\nx\n", "22P02"),
            ("COPY t (id) FROM STDIN", 1, b"1\n2\n1\n", "23505"),
            ("COPY t (id) FROM STDIN", 1, b"1\n100\n", "23505"),
            ("COPY t (name, id) FROM STDIN", 2, b"\xff\t1\n", "22021"),
            ("COPY t (name, id) FROM STDIN", 2, b"\\0\t1\n", "22021"),
            (
                "COPY t (name, id) FROM STDIN CSV",
                2,
                b"a,1\n\"b,2\n",
                "22P04",
            ),
            ("COPY strict FROM STDIN", 2, b"1\t1\n\\N\t2\n", "23502"),
            ("COPY strict FROM STDIN", 2, b"1\t1\n2\t1\n", "23505"),
        ] {
            let reply = c.copy_in(sql, columns, data);
            assert_eq!(reply.error().as_deref(), Some(code), "{}", reply.message());
            assert_eq!((reply.tags().as_str(), reply.status), ("E", b'I'));
            assert_eq!(c.value(COUNT), "1", "{sql}");
            assert_eq!(c.value("SELECT count(*) FROM strict"), "0", "{sql}");
        }
        let reply = c.copy_in("COPY t (id, name) FROM STDIN", 2, b"1\ta\n2\n");
        assert!(reply.message().contains("\"name\" (COPY t, line 2)"));

        // The client gives up.
        c.start_copy("COPY t (id) FROM STDIN", 1);
        c.send(b'd', b"1\n2\n");
        c.send(b'f', b"no more\0");
        let reply = c.read_reply();
        assert_eq!(reply.error().unwrap(), "57014");
        assert!(reply.message().contains("no more"));
        assert_eq!(c.value(COUNT), "1");

        // The client sends something else.
        c.start_copy("COPY t (id) FROM STDIN", 1);
        c.send(b'd', b"1\n");
        assert_eq!(c.query("SELECT 1").error().unwrap(), "08P01");
        assert_eq!(c.value(COUNT), "1");
    });
}

#[test]
fn leaving_during_a_copy_leaves_no_rows() {
    with_table("leave_copy", |c, addr| {
        for terminate in [true, false] {
            let mut other = Client::connect(addr);
            other.start_copy("COPY t (id) FROM STDIN", 1);
            other.send(b'd', b"1\n2\n");
            if terminate {
                other.send(b'X', b"");
                let mut rest = Vec::new();
                other.stream.read_to_end(&mut rest).unwrap();
            }
            drop(other);
            thread::sleep(Duration::from_millis(100));
            assert_eq!(c.value(COUNT), "0");
        }
        // A message that is too long to skip ends the connection.
        let mut other = Client::connect(addr);
        other.start_copy("COPY t (id) FROM STDIN", 1);
        std::io::Write::write_all(&mut other.stream, b"d\x7f\xff\xff\xff").unwrap();
        assert_eq!(other.read_msg().0, b'E');
        assert_eq!(other.stream.read_to_end(&mut Vec::new()).unwrap(), 0);
        assert_eq!(c.value(COUNT), "0");
    });
}

#[test]
fn a_waiting_copy_can_be_cancelled() {
    with_table("cancel_copy", |c, _| {
        c.start_copy("COPY t (id) FROM STDIN", 1);
        c.send(b'd', b"1\n");
        thread::sleep(Duration::from_millis(50));
        c.cancel();
        let reply = c.read_reply();
        assert_eq!(
            (reply.error().unwrap(), reply.status),
            ("57014".into(), b'I')
        );
        // What the client had still sent is ignored.
        c.send(b'd', b"2\n");
        c.send(b'c', b"");
        assert_eq!(c.value(COUNT), "0");
    });
}

#[test]
fn copy_in_transactions() {
    with_table("copy_tx", |c, addr| {
        let mut other = Client::connect(addr);
        c.query("BEGIN").assert_ok();
        let copied = c.copy_in("COPY t (id) FROM STDIN", 1, b"1\n2\n");
        assert_eq!(copied.assert_ok().status, b'T');
        assert_eq!(c.query("COPY t (id) TO STDOUT").copy_data(), b"1\n2\n");
        assert_eq!(other.value(COUNT), "0");
        let failed = c.copy_in("COPY t (id) FROM STDIN", 1, b"3\n1\n");
        assert_eq!(
            (failed.error().unwrap(), failed.status),
            ("23505".into(), b'E')
        );
        assert_eq!(c.query("COPY t FROM STDIN").error().unwrap(), "25P02");
        c.query("ROLLBACK").assert_ok();
        assert_eq!(c.value(COUNT), "0");

        // A conflict takes the place of the success.
        c.query("BEGIN").assert_ok();
        c.query(COUNT).assert_ok();
        other.query("INSERT INTO t (id) VALUES (1)").assert_ok();
        c.copy_in("COPY t (id) FROM STDIN", 1, b"1\n").assert_ok();
        assert_eq!(c.query("COMMIT").error().unwrap(), "40001");
        c.start_copy("COPY t (id) FROM STDIN", 1);
        other.query("INSERT INTO t (id) VALUES (2)").assert_ok();
        c.send(b'd', b"2\n");
        c.send(b'c', b"");
        let reply = c.read_reply();
        assert_eq!(
            (reply.tags().as_str(), reply.error().unwrap()),
            ("E", "40001".into())
        );

        // Read-only transactions refuse it like INSERT, before asking for data.
        c.query("BEGIN READ ONLY").assert_ok();
        assert_eq!(c.query("COPY t FROM STDIN").error().unwrap(), "25006");
        c.query("ROLLBACK; BEGIN READ ONLY").assert_ok();
        c.query("COPY t TO STDOUT").assert_ok();
        let delete = "COPY (DELETE FROM t RETURNING id) TO STDOUT";
        assert_eq!(c.query(delete).error().unwrap(), "25006");
        c.query("ROLLBACK").assert_ok();

        // Together with other statements it is one transaction.
        c.query("DELETE FROM t").assert_ok();
        c.start_copy("COPY t (id) FROM STDIN; SELECT 1/0", 1);
        c.send(b'd', b"1\n");
        c.send(b'c', b"");
        let reply = c.read_reply();
        assert_eq!(
            (reply.tags().as_str(), reply.error().unwrap()),
            ("CE", "22012".into())
        );
        assert_eq!(c.value(COUNT), "0");
    });
}

#[test]
fn copy_in_the_extended_protocol() {
    with_table("copy_ext", |c, _| {
        // Clients send the first Sync along with Execute, and another one after the data.
        let mut messages = run("COPY t (id) FROM STDIN");
        messages.insert(2, (b'D', b"P\0".to_vec()));
        messages.push((b'S', Vec::new()));
        for (data, end, code) in [
            (&b"1\n2\n"[..], b'c', None),
            (b"3\nx\n", b'c', Some("22P02")),
            (b"3\n", b'f', Some("57014")),
        ] {
            c.send_all(&messages);
            assert_eq!((0..4).map(|_| c.read_msg().0).collect::<Vec<_>>(), b"12nG");
            c.send(b'd', data);
            c.send(end, b"\0");
            let reply = c.pipeline(&[]);
            assert_eq!(reply.error().as_deref(), code);
            assert_eq!(reply.status, b'I');
            assert_eq!(c.value(COUNT), "2");
        }
        let reply = c.run(&["INSERT INTO t (id) VALUES (3)", "COPY t (id) TO STDOUT"]);
        assert_eq!(reply.assert_ok().copy_data(), b"1\n2\n3\n");
        assert_eq!(reply.completed(), ["INSERT 0 1", "COPY 3"]);

        // An error in the middle of the output.
        let reply = c.run(&["COPY (SELECT 1 / (id - 2) FROM t) TO STDOUT"]);
        assert_eq!(
            (reply.tags().as_str(), reply.error().unwrap()),
            ("12HdE", "22012".into())
        );
        assert_eq!(c.pipeline(&[parse("COPY t FROM STDIN")]).tags(), "1");
    });
}

#[test]
fn unsupported_forms_are_refused() {
    with_table("refused", |c, _| {
        for (sql, code) in [
            ("COPY t FROM '/tmp/file'", "0A000"),
            ("COPY t TO 'file'", "0A000"),
            ("COPY t FROM PROGRAM 'ls'", "0A000"),
            ("COPY t TO PROGRAM 'cat'", "0A000"),
            ("COPY t FROM STDIN WHERE id > 1", "0A000"),
            ("COPY t FROM STDIN (FREEZE)", "0A000"),
            ("COPY t TO STDOUT CSV FORCE QUOTE *", "0A000"),
            ("COPY t FROM STDIN (ENCODING 'LATIN1')", "0A000"),
            ("COPY t FROM STDIN (QUOTE '\"')", "0A000"),
            ("COPY t FROM STDIN (DELIMITER 'ab')", "0A000"),
            ("COPY t FROM STDIN (DELIMITER 'a')", "22023"),
            ("COPY t FROM STDIN (NULL '\t')", "22023"),
            ("COPY t FROM STDIN (FORMAT xml)", "22023"),
            ("COPY t FROM STDIN (FORMAT csv, FORMAT csv)", "42601"),
            ("COPY t FROM STDIN (FORMAT binary, HEADER)", "42601"),
            ("COPY t FROM STDIN (NOTHING)", "42601"),
            ("COPY t FROM", "42601"),
            ("COPY (SELECT 1) FROM STDIN", "42601"),
            ("COPY (COPY t TO STDOUT) TO STDOUT", "42601"),
            ("COPY (DELETE FROM t) TO STDOUT", "0A000"),
            ("COPY missing FROM STDIN", "42P01"),
            ("COPY missing TO STDOUT", "42P01"),
            ("COPY t (nope) FROM STDIN", "42703"),
            ("COPY t (nope) TO STDOUT", "42703"),
            ("COPY t (id, id) FROM STDIN", "42701"),
        ] {
            let reply = c.query(sql);
            assert_eq!(reply.error().as_deref(), Some(code), "{sql}");
            assert_eq!((reply.tags().as_str(), reply.status), ("E", b'I'), "{sql}");
        }
        assert_eq!(c.value(COUNT), "0");
    });
}

#[test]
fn array_columns_go_in_and_out() {
    with_table("arrays", |c, _| {
        c.query("CREATE TABLE a (id INT PRIMARY KEY, n BIGINT[], s TEXT[], d DATE[])")
            .assert_ok();
        c.query(
            r#"INSERT INTO a VALUES (1, '{1,NULL,-3}', '{"a,b","q\"\\","NULL",NULL,""}', '{2024-02-29}'),
               (2, '{}', '{"line
break","\t"}', NULL), (3, NULL, NULL, '{NULL}')"#,
        )
        .assert_ok();
        let all = "SELECT * FROM a ORDER BY id";
        let expected = c.query(all).assert_ok().rows();
        assert_eq!(expected.len(), 3);
        for format in ["text", "csv", "binary"] {
            let out = c.query(&format!("COPY a TO STDOUT (FORMAT {format})"));
            let data = out.assert_ok().copy_data();
            c.query("DELETE FROM a").assert_ok();
            let reply = c.copy_in(&format!("COPY a FROM STDIN (FORMAT {format})"), 4, &data);
            assert_eq!(reply.assert_ok().completed(), ["COPY 3"], "{format}");
            assert_eq!(c.query(all).rows(), expected, "{format}");
        }

        for (field, code) in [("{1,x}", "22P02"), ("{1", "22P02"), ("{{1},2}", "22P02")] {
            let data = format!("4\t{{7}}\t\\N\t\\N\n5\t{field}\t\\N\t\\N\n");
            let reply = c.copy_in("COPY a FROM STDIN", 4, data.as_bytes());
            assert_eq!(reply.error().as_deref(), Some(code), "{field}");
            assert!(reply.message().contains("line 2, column n"), "{field}");
        }
        assert_eq!(c.query(all).rows(), expected);
    });
}

#[test]
fn schemas_can_be_named_but_catalogs_not_changed() {
    with_table("schemas", |c, _| {
        let reply = c.copy_in("COPY public.t (id) FROM STDIN", 1, b"1\n");
        assert_eq!(reply.assert_ok().completed(), ["COPY 1"]);
        let reply = c.query("COPY public.t (id) TO STDOUT");
        assert_eq!(reply.assert_ok().copy_data(), b"1\n");
        let reply = c.query("COPY pg_catalog.pg_namespace (nspname) TO STDOUT");
        let names = String::from_utf8(reply.assert_ok().copy_data()).unwrap();
        assert!(names.lines().any(|n| n == "public"), "{names}");
        for table in ["pg_catalog.pg_type", "pg_type", "information_schema.tables"] {
            let reply = c.query(&format!("COPY {table} FROM STDIN"));
            assert_eq!(reply.error().as_deref(), Some("42501"), "{table}");
        }
        assert_eq!(c.value(COUNT), "1");
    });
}

#[test]
fn numbers_beyond_the_range_of_a_float() {
    with_table("float_range", |c, _| {
        for format in ["text", "csv"] {
            let sql = format!("COPY t (id, x) FROM STDIN (FORMAT {format}, DELIMITER ',')");
            let reply = c.copy_in(&sql, 2, b"1,Infinity\n2,-inf\n3,NaN\n");
            assert_eq!(reply.assert_ok().completed(), ["COPY 3"], "{format}");
            let found = c.query("SELECT id, x FROM t ORDER BY id").rows();
            assert_eq!(found, ["1|Infinity", "2|-Infinity", "3|NaN"], "{format}");
            c.query("DELETE FROM t").assert_ok();

            let reply = c.copy_in(&sql, 2, b"1,1\n2,1e400\n");
            assert_eq!(reply.error().as_deref(), Some("22003"), "{format}");
            assert!(reply.message().contains("line 2, column x"), "{format}");
        }
        let select = "SELECT $1::FLOAT8";
        for (param, expected) in [
            ("Infinity", "Infinity"),
            ("-inf", "-Infinity"),
            ("NaN", "NaN"),
        ] {
            let reply = c.pipeline(&run_with(select, &[param]));
            assert_eq!(reply.assert_ok().rows(), [expected]);
        }
        let reply = c.pipeline(&run_with(select, &["1e400"]));
        assert_eq!(reply.error().as_deref(), Some("22003"));
    });
}

#[test]
fn integers_out_of_range() {
    with_table("integer_range", |c, _| {
        for (field, code) in [("9223372036854775808", "22003"), ("9x", "22P02")] {
            for format in ["text", "csv"] {
                let sql = format!("COPY t (id) FROM STDIN (FORMAT {format})");
                let reply = c.copy_in(&sql, 1, format!("1\n{field}\n").as_bytes());
                assert_eq!(reply.error().as_deref(), Some(code), "{format} {field}");
                assert!(reply.message().contains("line 2, column id"), "{field}");
            }
            let reply = c.pipeline(&run_with("SELECT $1::BIGINT", &[field]));
            assert_eq!(reply.error().as_deref(), Some(code), "{field}");
        }
        assert_eq!(c.value(COUNT), "0");
    });
}
