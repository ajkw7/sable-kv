#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;

use sable_kv::EngineOptions;
use sable_sql::{Database, PgServer};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_dir(name: &str) -> PathBuf {
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "sable_sql_pgwire_{name}_{}_{id}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

struct TestClient {
    stream: TcpStream,
    secret: Vec<u8>,
}

impl TestClient {
    fn connect(addr: std::net::SocketAddr) -> Self {
        let mut stream = TcpStream::connect(addr).unwrap();
        // Send SSLRequest and expect 'N'.
        stream.write_all(&8i32.to_be_bytes()).unwrap();
        stream.write_all(&80_877_103i32.to_be_bytes()).unwrap();
        stream.flush().unwrap();
        let mut ssl_reply = [0u8; 1];
        stream.read_exact(&mut ssl_reply).unwrap();
        assert_eq!(ssl_reply[0], b'N');

        // Send StartupMessage v3.0.
        let mut body = Vec::new();
        body.extend_from_slice(&196_608i32.to_be_bytes());
        body.extend_from_slice(b"user\0postgres\0database\0sable\0\0");
        let len = (body.len() + 4) as i32;
        stream.write_all(&len.to_be_bytes()).unwrap();
        stream.write_all(&body).unwrap();
        stream.flush().unwrap();

        let mut client = Self {
            stream,
            secret: Vec::new(),
        };
        let mut saw_auth_ok = false;
        loop {
            let (tag, payload) = client.read_msg();
            match tag {
                b'R' => {
                    assert_eq!(
                        i32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]),
                        0
                    );
                    saw_auth_ok = true;
                }
                b'Z' => {
                    assert_eq!(payload[0], b'I');
                    break;
                }
                b'K' => client.secret = payload[4..].to_vec(),
                b'S' => {}
                other => panic!("unexpected startup msg '{}'", other as char),
            }
        }
        assert!(saw_auth_ok);
        client
    }

    fn send_msg(&mut self, tag: u8, body: &[u8]) {
        let len = (body.len() + 4) as i32;
        self.stream.write_all(&[tag]).unwrap();
        self.stream.write_all(&len.to_be_bytes()).unwrap();
        self.stream.write_all(body).unwrap();
        self.stream.flush().unwrap();
    }

    fn read_msg(&mut self) -> (u8, Vec<u8>) {
        let mut tag = [0u8; 1];
        self.stream.read_exact(&mut tag).unwrap();
        let mut len_buf = [0u8; 4];
        self.stream.read_exact(&mut len_buf).unwrap();
        let len = i32::from_be_bytes(len_buf) as usize;
        let mut payload = vec![0u8; len - 4];
        self.stream.read_exact(&mut payload).unwrap();
        (tag[0], payload)
    }

    fn simple_query(&mut self, sql: &str) -> (Vec<Vec<Option<String>>>, Option<String>, u8) {
        let mut body = sql.as_bytes().to_vec();
        body.push(0);
        self.send_msg(b'Q', &body);

        let mut rows = Vec::new();
        let mut error_code = None;
        let status;
        loop {
            let (tag, payload) = self.read_msg();
            match tag {
                b'T' | b'C' | b'I' => {}
                b'D' => rows.push(parse_data_row(&payload)),
                b'E' => error_code = parse_error_code(&payload),
                b'Z' => {
                    status = payload[0];
                    break;
                }
                other => panic!("unexpected message '{}'", other as char),
            }
        }
        (rows, error_code, status)
    }

    fn terminate(&mut self) {
        self.send_msg(b'X', &[]);
    }
}

fn parse_data_row(payload: &[u8]) -> Vec<Option<String>> {
    let count = i16::from_be_bytes([payload[0], payload[1]]) as usize;
    let mut pos = 2;
    let mut row = Vec::with_capacity(count);
    for _ in 0..count {
        let len = i32::from_be_bytes([
            payload[pos],
            payload[pos + 1],
            payload[pos + 2],
            payload[pos + 3],
        ]);
        pos += 4;
        if len < 0 {
            row.push(None);
        } else {
            let ulen = len as usize;
            let s = String::from_utf8(payload[pos..pos + ulen].to_vec()).unwrap();
            pos += ulen;
            row.push(Some(s));
        }
    }
    row
}

fn parse_error_code(payload: &[u8]) -> Option<String> {
    let mut pos = 0;
    while pos < payload.len() && payload[pos] != 0 {
        let code = payload[pos];
        pos += 1;
        let end = payload[pos..].iter().position(|&b| b == 0).unwrap();
        let val = String::from_utf8(payload[pos..pos + end].to_vec()).unwrap();
        pos += end + 1;
        if code == b'C' {
            return Some(val);
        }
    }
    None
}

#[test]
fn pgwire_simple_extended_and_transactions() {
    let dir = temp_dir("wire");
    let db = Database::open(&dir, EngineOptions::default()).unwrap();
    let server = PgServer::bind("127.0.0.1:0", db).unwrap();
    let addr = server.local_addr();
    let shutdown = server.shutdown_handle();
    let handle = thread::spawn(move || {
        let _ = server.serve();
    });

    let mut c1 = TestClient::connect(addr);
    let (_, err, st) = c1.simple_query(
        "CREATE TABLE users (id INT PRIMARY KEY, name TEXT, age INT, city TEXT);
         INSERT INTO users VALUES (1, 'Alice', 30, 'NYC'), (2, 'Bob', 22, 'SF'), (3, 'Cara', 35, NULL);",
    );
    assert!(err.is_none());
    assert_eq!(st, b'I');

    // Simple SELECT including NULL field.
    let (rows, err, st) = c1.simple_query("SELECT name, city FROM users ORDER BY id");
    assert!(err.is_none());
    assert_eq!(st, b'I');
    assert_eq!(
        rows,
        vec![
            vec![Some("Alice".into()), Some("NYC".into())],
            vec![Some("Bob".into()), Some("SF".into())],
            vec![Some("Cara".into()), None],
        ]
    );

    // Extended Query protocol: Parse -> Bind -> Describe -> Execute -> Close -> Sync
    let mut p_body = Vec::new();
    p_body.extend_from_slice(b"s1\0SELECT name FROM users WHERE age >= $1 AND city = $2\0");
    p_body.extend_from_slice(&0i16.to_be_bytes());
    c1.send_msg(b'P', &p_body);
    assert_eq!(c1.read_msg().0, b'1'); // ParseComplete

    let mut b_body = Vec::new();
    b_body.extend_from_slice(b"p1\0s1\0");
    b_body.extend_from_slice(&0i16.to_be_bytes()); // format codes
    b_body.extend_from_slice(&2i16.to_be_bytes()); // 2 params
    b_body.extend_from_slice(&2i32.to_be_bytes());
    b_body.extend_from_slice(b"25");
    b_body.extend_from_slice(&3i32.to_be_bytes());
    b_body.extend_from_slice(b"NYC");
    b_body.extend_from_slice(&0i16.to_be_bytes()); // result formats
    c1.send_msg(b'B', &b_body);
    assert_eq!(c1.read_msg().0, b'2'); // BindComplete

    c1.send_msg(b'D', b"Pp1\0");
    let (desc_tag, _) = c1.read_msg();
    assert_eq!(desc_tag, b'T');

    let mut e_body = b"p1\0".to_vec();
    e_body.extend_from_slice(&0i32.to_be_bytes());
    c1.send_msg(b'E', &e_body);
    let (dtag, dpayload) = c1.read_msg();
    assert_eq!(dtag, b'D');
    assert_eq!(parse_data_row(&dpayload), vec![Some("Alice".into())]);
    assert_eq!(c1.read_msg().0, b'C'); // CommandComplete

    c1.send_msg(b'C', b"Ss1\0");
    assert_eq!(c1.read_msg().0, b'3'); // CloseComplete
    c1.send_msg(b'S', &[]);
    let (ztag, zpayload) = c1.read_msg();
    assert_eq!(ztag, b'Z');
    assert_eq!(zpayload[0], b'I');

    // Transaction state machine over wire: I -> T -> E -> I
    assert_eq!(c1.simple_query("BEGIN").2, b'T');
    let (_, err, st) = c1.simple_query("SELECT nope FROM missing_table");
    assert_eq!(err.as_deref(), Some("42P01"));
    assert_eq!(st, b'E');
    let (_, err, st) = c1.simple_query("SELECT 1");
    assert_eq!(err.as_deref(), Some("25P02"));
    assert_eq!(st, b'E');
    assert_eq!(c1.simple_query("ROLLBACK").2, b'I');

    // Concurrent conflict over wire (40001).
    let mut c2 = TestClient::connect(addr);
    assert_eq!(c1.simple_query("BEGIN").2, b'T');
    assert_eq!(c2.simple_query("BEGIN").2, b'T');
    assert!(
        c1.simple_query("UPDATE users SET age = 31 WHERE id = 1")
            .1
            .is_none()
    );
    assert!(
        c2.simple_query("UPDATE users SET age = 32 WHERE id = 1")
            .1
            .is_none()
    );
    assert!(c1.simple_query("COMMIT").1.is_none());
    let (_, conflict, _) = c2.simple_query("COMMIT");
    assert_eq!(conflict.as_deref(), Some("40001"));

    c1.terminate();
    c2.terminate();
    shutdown.shutdown();
    handle.join().unwrap();

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn oversized_messages_are_refused_and_secrets_differ() {
    let dir = temp_dir("limits");
    let db = Database::open(&dir, EngineOptions::default()).unwrap();
    let server = PgServer::bind("127.0.0.1:0", db).unwrap();
    let addr = server.local_addr();
    let shutdown = server.shutdown_handle();
    let handle = thread::spawn(move || server.serve());

    // Startup packet claiming 2 GiB.
    let mut stream = TcpStream::connect(addr).unwrap();
    stream.write_all(&i32::MAX.to_be_bytes()).unwrap();
    stream.write_all(&196_608i32.to_be_bytes()).unwrap();
    let mut reply = Vec::new();
    stream.read_to_end(&mut reply).unwrap();
    assert_eq!(parse_error_code(&reply[5..]).as_deref(), Some("08P01"));

    // Query message claiming 2 GiB.
    let mut client = TestClient::connect(addr);
    client.stream.write_all(b"Q").unwrap();
    client.stream.write_all(&i32::MAX.to_be_bytes()).unwrap();
    let (tag, payload) = client.read_msg();
    assert_eq!(tag, b'E');
    assert_eq!(parse_error_code(&payload).as_deref(), Some("54000"));

    // Bind with a parameter count that is negative as an i16.
    let mut bad_bind = TestClient::connect(addr);
    bad_bind.send_msg(b'P', b"\0SELECT 1\0\0\0");
    assert_eq!(bad_bind.read_msg().0, b'1');
    bad_bind.send_msg(b'B', b"\0\0\0\0\xFF\xFF");
    assert_eq!(bad_bind.read_msg().0, b'E');
    bad_bind.terminate();

    let (mut a, mut b) = (TestClient::connect(addr), TestClient::connect(addr));
    assert_ne!(a.secret, b.secret);
    assert_eq!(a.simple_query("SELECT 1").0, vec![vec![Some("1".into())]]);
    a.terminate();
    b.terminate();

    drop(client);
    shutdown.shutdown();
    handle.join().unwrap().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

/// Runs `test` against a server with a fresh database.
fn with_server(name: &str, max_connections: usize, test: impl FnOnce(std::net::SocketAddr)) {
    let dir = temp_dir(name);
    let db = Database::open(&dir, EngineOptions::default()).unwrap();
    let server = PgServer::bind("127.0.0.1:0", db)
        .unwrap()
        .with_max_connections(max_connections);
    let addr = server.local_addr();
    let shutdown = server.shutdown_handle();
    let handle = thread::spawn(move || server.serve());
    test(addr);
    shutdown.shutdown();
    handle.join().unwrap().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

fn parse_body(name: &str, sql: &str, oids: &[i32]) -> Vec<u8> {
    let mut body = format!("{name}\0{sql}\0").into_bytes();
    body.extend_from_slice(&(oids.len() as i16).to_be_bytes());
    for oid in oids {
        body.extend_from_slice(&oid.to_be_bytes());
    }
    body
}

/// Body of a `Bind` of the unnamed portal.
fn bind_body(stmt: &str, formats: &[i16], params: &[Option<&[u8]>], results: &[i16]) -> Vec<u8> {
    let mut body = format!("\0{stmt}\0").into_bytes();
    let push_formats = |body: &mut Vec<u8>, codes: &[i16]| {
        body.extend_from_slice(&(codes.len() as i16).to_be_bytes());
        for c in codes {
            body.extend_from_slice(&c.to_be_bytes());
        }
    };
    push_formats(&mut body, formats);
    body.extend_from_slice(&(params.len() as i16).to_be_bytes());
    for p in params {
        match p {
            Some(bytes) => {
                body.extend_from_slice(&(bytes.len() as i32).to_be_bytes());
                body.extend_from_slice(bytes);
            }
            None => body.extend_from_slice(&(-1i32).to_be_bytes()),
        }
    }
    push_formats(&mut body, results);
    body
}

/// Type OID and format code of each column in a `RowDescription`.
fn parse_row_description(payload: &[u8]) -> Vec<(i32, i16)> {
    let count = i16::from_be_bytes([payload[0], payload[1]]);
    let mut pos = 2;
    (0..count)
        .map(|_| {
            pos += payload[pos..].iter().position(|&b| b == 0).unwrap() + 1;
            let f = &payload[pos..pos + 18];
            pos += 18;
            (
                i32::from_be_bytes(f[6..10].try_into().unwrap()),
                i16::from_be_bytes([f[16], f[17]]),
            )
        })
        .collect()
}

fn raw_fields(payload: &[u8]) -> Vec<Option<Vec<u8>>> {
    let count = i16::from_be_bytes([payload[0], payload[1]]);
    let mut pos = 2;
    (0..count)
        .map(|_| {
            let len = i32::from_be_bytes(payload[pos..pos + 4].try_into().unwrap());
            pos += 4;
            (len >= 0).then(|| {
                pos += len as usize;
                payload[pos - len as usize..pos].to_vec()
            })
        })
        .collect()
}

impl TestClient {
    /// Sends `messages` and `Sync`, and returns every reply before `ReadyForQuery`.
    fn pipeline(&mut self, messages: &[(u8, Vec<u8>)]) -> Vec<(u8, Vec<u8>)> {
        for (tag, body) in messages {
            self.send_msg(*tag, body);
        }
        self.send_msg(b'S', &[]);
        let mut replies = Vec::new();
        loop {
            let msg = self.read_msg();
            if msg.0 == b'Z' {
                return replies;
            }
            replies.push(msg);
        }
    }

    /// Like `pipeline`, but expects a single error after `before`.
    fn pipeline_error(&mut self, messages: &[(u8, Vec<u8>)], before: &[u8]) -> String {
        let replies = self.pipeline(messages);
        let tags: Vec<u8> = replies.iter().map(|r| r.0).collect();
        assert_eq!(tags, [before, b"E"].concat());
        parse_error_code(&replies.last().unwrap().1).unwrap()
    }

    /// Parameter type OIDs reported for `sql`, with `declared` ones sent in `Parse`.
    fn described_params(&mut self, sql: &str, declared: &[i32]) -> Vec<i32> {
        let replies = self.pipeline(&[
            (b'P', parse_body("", sql, declared)),
            (b'D', b"S\0".to_vec()),
        ]);
        assert_eq!(replies[0].0, b'1', "{sql}: {:?}", replies[0]);
        assert_eq!(replies[1].0, b't', "{sql}: {:?}", replies[1]);
        assert!(
            matches!(replies[2].0, b'T' | b'n'),
            "{sql}: {:?}",
            replies[2]
        );
        let body = &replies[1].1;
        let oids: Vec<i32> = body[2..]
            .chunks(4)
            .map(|c| i32::from_be_bytes(c.try_into().unwrap()))
            .collect();
        assert_eq!(i16::from_be_bytes([body[0], body[1]]) as usize, oids.len());
        oids
    }
}

const EXECUTE: &[u8] = b"\0\0\0\0\0";

#[test]
fn parameter_types_are_described() {
    with_server("param_types", 10, |addr| {
        let mut c = TestClient::connect(addr);
        c.simple_query("CREATE TABLE t (id INT PRIMARY KEY, name TEXT, score FLOAT, ok BOOLEAN)");

        for (sql, expected) in [
            ("SELECT 1", vec![]),
            (
                "INSERT INTO t VALUES ($1, $2, $3, $4)",
                vec![20, 25, 701, 16],
            ),
            (
                "INSERT INTO t (ok, id) VALUES ($2, $1), ($3, $4 + 1)",
                vec![20, 16, 16, 20],
            ),
            (
                "UPDATE t SET score = $1, name = $2 WHERE id = $3 AND $4",
                vec![701, 25, 20, 16],
            ),
            (
                "DELETE FROM t WHERE score BETWEEN $1 AND $2",
                vec![701, 701],
            ),
            (
                "SELECT name FROM t WHERE $1 < id AND name LIKE $2 LIMIT $3 OFFSET $4",
                vec![20, 25, 20, 20],
            ),
            (
                "SELECT * FROM t WHERE id IN ($1, $2) OR ($3 IS NULL OR ok = $3)",
                vec![20, 20, 16],
            ),
            (
                "SELECT $1::INT, $2, COALESCE(score, $3), LENGTH($4), id * $5 FROM t",
                vec![20, 25, 701, 25, 20],
            ),
            (
                "SELECT name FROM t GROUP BY name HAVING COUNT(*) > $1 ORDER BY SUM(score) > $2",
                vec![20, 701],
            ),
            (
                "SELECT a.id FROM t a JOIN t b ON a.id = b.id AND b.name = $1",
                vec![25],
            ),
            (
                "SELECT CASE ok WHEN $1 THEN $2 ELSE 1.5 END FROM t",
                vec![16, 701],
            ),
            // Arrays of the type that they are compared with.
            (
                "SELECT * FROM t WHERE id = ANY($1) AND name <> ALL($2) AND score = ANY ($3)",
                vec![1016, 1009, 1022],
            ),
            (
                "SELECT * FROM t WHERE $1 = ANY($2::BIGINT[]) OR $3 = ANY($4)",
                vec![20, 1016, 25, 1009],
            ),
        ] {
            assert_eq!(c.described_params(sql, &[]), expected, "{sql}");
        }
        // Declared types are kept, and 0 or "unknown" is filled in.
        assert_eq!(
            c.described_params(
                "SELECT * FROM t WHERE id = $1 AND id = $2 AND id = $3",
                &[23, 0, 705]
            ),
            vec![23, 20, 20]
        );
        // The described result follows the declared type.
        let replies = c.pipeline(&[
            (b'P', parse_body("", "SELECT $1", &[23])),
            (b'D', b"S\0".to_vec()),
        ]);
        assert_eq!(parse_row_description(&replies[2].1), vec![(20, 0)]);

        for (sql, code) in [
            ("SELECT * FROM t WHERE id = $1 AND id = ANY($1)", "42804"),
            ("SELECT * FROM t WHERE id = ANY($1::TEXT[])", "42804"),
            ("SELECT * FROM t WHERE id = ANY($65536)", "42601"),
            ("SELECT * FROM missing WHERE id = $1", "42P01"),
            ("SELECT $65536", "42601"),
            ("SELECT $4000000000", "42601"),
        ] {
            assert_eq!(
                c.pipeline_error(&[(b'P', parse_body("", sql, &[]))], b""),
                code
            );
        }
        assert_eq!(
            c.pipeline_error(&[(b'D', b"Snone\0".to_vec())], b""),
            "26000"
        );
        assert_eq!(
            c.pipeline_error(&[(b'D', b"Pnone\0".to_vec())], b""),
            "34000"
        );
        c.terminate();
    });
}

#[test]
fn parse_rejects_multiple_statements() {
    with_server("multi", 10, |addr| {
        let mut c = TestClient::connect(addr);
        let code = c.pipeline_error(
            &[
                (
                    b'P',
                    parse_body("", "CREATE TABLE a (id INT); CREATE TABLE b (id INT)", &[]),
                ),
                (b'B', bind_body("", &[], &[], &[])),
                (b'E', EXECUTE.to_vec()),
            ],
            b"",
        );
        assert_eq!(code, "42601");
        assert_eq!(
            c.simple_query("SELECT * FROM a").1.as_deref(),
            Some("42P01")
        );

        // One statement with a trailing semicolon, and none at all, stay valid.
        for (sql, reply) in [("SELECT 1;", &b"12DC"[..]), (" ; ", b"12I"), ("", b"12I")] {
            let replies = c.pipeline(&[
                (b'P', parse_body("", sql, &[])),
                (b'B', bind_body("", &[], &[], &[])),
                (b'E', EXECUTE.to_vec()),
            ]);
            assert_eq!(
                replies.iter().map(|r| r.0).collect::<Vec<_>>(),
                reply,
                "{sql:?}"
            );
        }
        c.terminate();
    });
}

#[test]
fn binary_parameters_and_results() {
    with_server("binary", 10, |addr| {
        let mut c = TestClient::connect(addr);
        c.simple_query("CREATE TABLE t (id INT PRIMARY KEY, name TEXT, score FLOAT, ok BOOLEAN)");
        let insert = "INSERT INTO t VALUES ($1, $2, $3, $4)";

        // Inferred types: int8, text, float8, bool.
        let replies = c.pipeline(&[
            (b'P', parse_body("ins", insert, &[])),
            (
                b'B',
                bind_body(
                    "ins",
                    &[1],
                    &[
                        Some(&(-7i64).to_be_bytes()),
                        Some("h\u{e9}".as_bytes()),
                        Some(&2.5f64.to_be_bytes()),
                        Some(&[1]),
                    ],
                    &[],
                ),
            ),
            (b'E', EXECUTE.to_vec()),
            // Text and binary mixed, with NULLs.
            (
                b'B',
                bind_body(
                    "ins",
                    &[0, 1, 0, 1],
                    &[Some(b"8"), None, Some(b"-1e3"), Some(&[0])],
                    &[],
                ),
            ),
            (b'E', EXECUTE.to_vec()),
            // Narrow declared types: int2, varchar, float4, bool.
            (b'P', parse_body("narrow", insert, &[21, 1043, 700, 16])),
            (
                b'B',
                bind_body(
                    "narrow",
                    &[1],
                    &[
                        Some(&(-300i16).to_be_bytes()),
                        Some(b"123"),
                        Some(&0.5f32.to_be_bytes()),
                        None,
                    ],
                    &[],
                ),
            ),
            (b'E', EXECUTE.to_vec()),
            (b'P', parse_body("int4", insert, &[23])),
            (
                b'B',
                bind_body(
                    "int4",
                    &[1],
                    &[Some(&70_000i32.to_be_bytes()), None, None, None],
                    &[],
                ),
            ),
            (b'E', EXECUTE.to_vec()),
        ]);
        assert_eq!(
            replies.iter().map(|r| r.0).collect::<Vec<_>>(),
            b"12C2C12C12C"
        );
        assert_eq!(
            c.simple_query("SELECT * FROM t ORDER BY id").0,
            [
                [Some("-300"), Some("123"), Some("0.5"), None],
                [Some("-7"), Some("h\u{e9}"), Some("2.5"), Some("t")],
                [Some("8"), None, Some("-1000"), Some("f")],
                [Some("70000"), None, None, None],
            ]
            .map(|r| r.map(|v| v.map(String::from)).to_vec())
            .to_vec()
        );

        // Results: all binary, one code per column, and all text.
        let select = "SELECT id, name, score, ok, NULL FROM t WHERE id = $1";
        let id = Some(&8i64.to_be_bytes()[..]);
        let bin = |bytes: &[u8]| Some(bytes.to_vec());
        for (formats, described, expected) in [
            (
                &[1i16][..],
                [1, 1, 1, 1, 1],
                vec![
                    bin(&8i64.to_be_bytes()),
                    None,
                    bin(&(-1000f64).to_be_bytes()),
                    bin(&[0]),
                    None,
                ],
            ),
            (
                &[0, 1, 1, 0, 0],
                [0, 1, 1, 0, 0],
                vec![
                    bin(b"8"),
                    None,
                    bin(&(-1000f64).to_be_bytes()),
                    bin(b"f"),
                    None,
                ],
            ),
            (
                &[],
                [0; 5],
                vec![bin(b"8"), None, bin(b"-1000"), bin(b"f"), None],
            ),
        ] {
            let replies = c.pipeline(&[
                (b'P', parse_body("", select, &[])),
                (b'B', bind_body("", &[1], &[id], formats)),
                (b'D', b"P\0".to_vec()),
                (b'E', EXECUTE.to_vec()),
            ]);
            assert_eq!(replies.iter().map(|r| r.0).collect::<Vec<_>>(), b"12TDC");
            let oids = [20, 25, 701, 16, 25];
            assert_eq!(
                parse_row_description(&replies[2].1),
                oids.into_iter().zip(described).collect::<Vec<_>>()
            );
            assert_eq!(raw_fields(&replies[3].1), expected);
        }

        // The encoding follows the described type (float8), not the type of each value.
        for (sql, oids, params) in [
            ("SELECT COALESCE($1, 5)", &[701][..], &[None][..]),
            (
                "SELECT CASE WHEN id = 8 THEN 5 ELSE 1.5 END FROM t WHERE id = 8",
                &[],
                &[],
            ),
        ] {
            let replies = c.pipeline(&[
                (b'P', parse_body("", sql, oids)),
                (b'B', bind_body("", &[], params, &[1])),
                (b'D', b"P\0".to_vec()),
                (b'E', EXECUTE.to_vec()),
            ]);
            assert_eq!(
                parse_row_description(&replies[2].1),
                vec![(701, 1)],
                "{sql}"
            );
            assert_eq!(
                raw_fields(&replies[3].1),
                vec![bin(&5f64.to_be_bytes())],
                "{sql}"
            );
        }

        // A numeric string sent to a TEXT column is compared as text.
        let replies = c.pipeline(&[
            (
                b'P',
                parse_body("", "SELECT id FROM t WHERE name = $1", &[]),
            ),
            (b'B', bind_body("", &[], &[Some(b"123")], &[])),
            (b'E', EXECUTE.to_vec()),
        ]);
        assert_eq!(parse_data_row(&replies[2].1), vec![Some("-300".into())]);

        let sum = "SELECT SUM(id + 9223372036854775000) FROM t WHERE id >= -7 AND id <= 8";
        let long = 5i64.to_be_bytes();
        for (sql, oids, bind, before, code) in [
            // Wrong length, missing or extra parameters, and bad format codes.
            (
                select,
                vec![],
                bind_body("", &[1], &[Some(&[0, 0, 0, 5])], &[]),
                &b"1"[..],
                "22P03",
            ),
            (select, vec![], bind_body("", &[], &[], &[]), b"1", "08P01"),
            (
                select,
                vec![],
                bind_body("", &[], &[Some(b"1"), Some(b"2")], &[]),
                b"1",
                "08P01",
            ),
            (
                select,
                vec![],
                bind_body("", &[0, 1], &[Some(b"1")], &[]),
                b"1",
                "08P01",
            ),
            (
                select,
                vec![],
                bind_body("", &[2], &[Some(b"1")], &[]),
                b"1",
                "22023",
            ),
            (
                select,
                vec![],
                bind_body("", &[], &[Some(b"1")], &[1, 1]),
                b"1",
                "08P01",
            ),
            (
                select,
                vec![],
                bind_body("", &[], &[Some(b"x")], &[]),
                b"1",
                "22P02",
            ),
            // Binary NUMERIC is not supported.
            (
                select,
                vec![1700],
                bind_body("", &[1], &[Some(&long)], &[]),
                b"1",
                "0A000",
            ),
            // A sum too large for the described BIGINT.
            (sum, vec![], bind_body("", &[], &[], &[1]), b"12", "22003"),
            (
                select,
                vec![],
                bind_body("none", &[], &[], &[]),
                b"1",
                "26000",
            ),
        ] {
            let messages = [
                (b'P', parse_body("", sql, &oids)),
                (b'B', bind),
                (b'E', EXECUTE.to_vec()),
            ];
            assert_eq!(c.pipeline_error(&messages, before), code);
        }
        c.terminate();
    });
}

/// The binary form of an array with one dimension.
fn binary_array(element: i32, items: &[Option<&[u8]>]) -> Vec<u8> {
    let mut body = Vec::new();
    for n in [1, 1, element, items.len() as i32, 1] {
        body.extend(n.to_be_bytes());
    }
    for item in items {
        body.extend(item.map_or(-1, |i| i.len() as i32).to_be_bytes());
        body.extend(item.unwrap_or_default());
    }
    body
}

#[test]
fn array_parameters_in_text_and_binary() {
    with_server("arrays", 10, |addr| {
        let mut c = TestClient::connect(addr);
        c.simple_query("CREATE TABLE t (id INT PRIMARY KEY, name TEXT)");
        c.simple_query("INSERT INTO t VALUES (1, 'a'), (2, 'b,\"c'), (3, NULL), (4, 'NULL')");
        let by_id = "SELECT id FROM t WHERE id = ANY($1) ORDER BY id";
        let by_name = "SELECT id FROM t WHERE name = ANY($1) ORDER BY id";
        let not_name = "SELECT id FROM t WHERE name <> ALL($1) ORDER BY id";
        let empty = [0i32, 0, 20].map(i32::to_be_bytes).concat();
        let (two, three) = (2i64.to_be_bytes(), 3i32.to_be_bytes());

        type Case<'a> = (&'a str, i32, i16, Option<Vec<u8>>, &'a [&'a str]);
        let cases: [Case; 9] = [
            (by_id, 0, 0, Some(b"{1,3,NULL}".to_vec()), &["1", "3"]),
            (by_id, 1007, 0, Some(b"{4}".to_vec()), &["4"]),
            (
                by_id,
                0,
                1,
                Some(binary_array(20, &[Some(&two), None])),
                &["2"],
            ),
            (
                by_id,
                1007,
                1,
                Some(binary_array(23, &[Some(&three)])),
                &["3"],
            ),
            (by_id, 0, 1, Some(empty.clone()), &[]),
            (by_id, 0, 0, None, &[]),
            (
                by_name,
                0,
                1,
                Some(binary_array(25, &[Some(b"b,\"c"), Some(b"NULL")])),
                &["2", "4"],
            ),
            (
                not_name,
                1015,
                1,
                Some(binary_array(1043, &[Some(b"a")])),
                &["2", "4"],
            ),
            (not_name, 0, 0, Some(b"{}".to_vec()), &["1", "2", "3", "4"]),
        ];
        for (sql, oid, format, value, expected) in cases {
            let replies = c.pipeline(&[
                (b'P', parse_body("", sql, &[oid])),
                (b'B', bind_body("", &[format], &[value.as_deref()], &[])),
                (b'E', EXECUTE.to_vec()),
            ]);
            let rows: Vec<String> = (replies.iter().filter(|r| r.0 == b'D'))
                .map(|r| parse_data_row(&r.1).remove(0).unwrap())
                .collect();
            assert_eq!(
                rows, expected,
                "{sql} {oid} {format} {value:?}: {replies:?}"
            );
        }

        let good = binary_array(20, &[Some(&two)]);
        let mut two_dimensions = good.clone();
        two_dimensions[3] = 2;
        let mut huge = good.clone();
        huge[12..16].copy_from_slice(&i32::MAX.to_be_bytes());
        let mut negative = empty;
        negative[3] = 1;
        negative.extend([-1i32, 1].map(i32::to_be_bytes).concat());
        for (bytes, code) in [
            (good[..good.len() - 1].to_vec(), "22P03"),
            ([good.as_slice(), b"x"].concat(), "22P03"),
            (binary_array(23, &[Some(&three)]), "22P03"),
            (binary_array(20, &[Some(&three)]), "22P03"),
            (good[..10].to_vec(), "22P03"),
            (huge, "22P03"),
            (negative, "22P03"),
            (two_dimensions, "22P03"),
        ] {
            let messages = [
                (b'P', parse_body("", by_id, &[])),
                (b'B', bind_body("", &[1], &[Some(&bytes)], &[])),
            ];
            assert_eq!(c.pipeline_error(&messages, b"1"), code, "{bytes:?}");
        }
        c.terminate();
    });
}

#[test]
fn array_columns_in_text_and_binary() {
    with_server("array_columns", 10, |addr| {
        let mut c = TestClient::connect(addr);
        c.simple_query("CREATE TABLE t (id INT PRIMARY KEY, n INT[], s TEXT[])");
        let insert = "INSERT INTO t VALUES ($1, $2, $3)";
        assert_eq!(c.described_params(insert, &[]), [20, 1016, 1009]);
        let (one, two) = (1i64.to_be_bytes(), 2i64.to_be_bytes());
        let numbers = binary_array(20, &[Some(&two), None]);
        let empty = [0i32, 0, 25].map(i32::to_be_bytes).concat();
        let select = "SELECT n, s, $1::BIGINT[] FROM t";
        for (format, params, expected) in [
            (0, [&b"{2,NULL}"[..], b"{}"], [&b"{2,NULL}"[..], b"{}"]),
            (1, [&numbers[..], &empty], [&numbers[..], &empty]),
        ] {
            let id = if format == 0 { &b"1"[..] } else { &one };
            let replies = c.pipeline(&[
                (b'P', parse_body("", "DELETE FROM t", &[])),
                (b'B', bind_body("", &[], &[], &[])),
                (b'E', EXECUTE.to_vec()),
                (b'P', parse_body("", insert, &[])),
                (
                    b'B',
                    bind_body(
                        "",
                        &[format],
                        &[Some(id), Some(params[0]), Some(params[1])],
                        &[],
                    ),
                ),
                (b'E', EXECUTE.to_vec()),
                (b'P', parse_body("", select, &[])),
                (
                    b'B',
                    bind_body("", &[format], &[Some(params[0])], &[format]),
                ),
                (b'D', b"P\0".to_vec()),
                (b'E', EXECUTE.to_vec()),
            ]);
            let described = replies.iter().find(|r| r.0 == b'T').unwrap();
            assert_eq!(
                parse_row_description(&described.1),
                [(1016, format), (1009, format), (1016, format)]
            );
            let row = replies.iter().find(|r| r.0 == b'D').unwrap();
            let [n, s] = expected.map(|v| Some(v.to_vec()));
            assert_eq!(raw_fields(&row.1), [n.clone(), s, n]);
        }
        c.terminate();
    });
}

/// The query with which asyncpg 0.32 looks up the types that it does not know.
#[test]
fn the_type_lookup_of_asyncpg_works() {
    let types = "(
        SELECT t.oid AS oid, ns.nspname AS ns, t.typname AS name, t.typtype AS kind,
            (CASE WHEN t.typtype = 'd' THEN
                (WITH RECURSIVE typebases(oid, depth) AS (
                    SELECT t2.typbasetype AS oid, 0 AS depth FROM pg_type t2 WHERE t2.oid = t.oid
                    UNION ALL
                    SELECT t2.typbasetype AS oid, tb.depth + 1 AS depth
                    FROM pg_type t2, typebases tb
                    WHERE tb.oid = t2.oid AND t2.typbasetype != 0
                ) SELECT oid FROM typebases ORDER BY depth DESC LIMIT 1)
                ELSE NULL END) AS basetype,
            t.typelem AS elemtype, elem_t.typdelim AS elemdelim,
            COALESCE(range_t.rngsubtype, multirange_t.rngsubtype) AS range_subtype,
            (CASE WHEN t.typtype = 'c' THEN
                (SELECT array_agg(ia.atttypid ORDER BY ia.attnum)
                FROM pg_attribute ia INNER JOIN pg_class c ON (ia.attrelid = c.oid)
                WHERE ia.attnum > 0 AND NOT ia.attisdropped AND c.reltype = t.oid)
                ELSE NULL END) AS attrtypoids,
            (CASE WHEN t.typtype = 'c' THEN
                (SELECT array_agg(ia.attname::text ORDER BY ia.attnum)
                FROM pg_attribute ia INNER JOIN pg_class c ON (ia.attrelid = c.oid)
                WHERE ia.attnum > 0 AND NOT ia.attisdropped AND c.reltype = t.oid)
                ELSE NULL END) AS attrnames
        FROM pg_catalog.pg_type AS t
            INNER JOIN pg_catalog.pg_namespace ns ON (ns.oid = t.typnamespace)
            LEFT JOIN pg_type elem_t ON (
                t.typlen = -1 AND t.typelem != 0 AND t.typelem = elem_t.oid)
            LEFT JOIN pg_range range_t ON (t.oid = range_t.rngtypid)
            LEFT JOIN pg_range multirange_t ON (t.oid = multirange_t.rngmultitypid)
        )";
    let columns = "ti.oid, ti.ns, ti.name, ti.kind, ti.basetype, ti.elemtype, ti.elemdelim,
        ti.range_subtype, ti.attrtypoids, ti.attrnames";
    let sql = format!(
        "WITH RECURSIVE typeinfo_tree(oid, ns, name, kind, basetype, elemtype, elemdelim,
            range_subtype, attrtypoids, attrnames, depth)
        AS (
            SELECT {columns}, 0 FROM {types} AS ti WHERE ti.oid = any($1::oid[])
            UNION ALL
            SELECT {columns}, tt.depth + 1 FROM {types} ti, typeinfo_tree tt
            WHERE (tt.elemtype IS NOT NULL AND ti.oid = tt.elemtype)
                OR (tt.attrtypoids IS NOT NULL AND ti.oid = any(tt.attrtypoids))
                OR (tt.range_subtype IS NOT NULL AND ti.oid = tt.range_subtype)
                OR (tt.basetype IS NOT NULL AND ti.oid = tt.basetype)
        )
        SELECT DISTINCT *, basetype::regtype::text AS basetype_name,
            elemtype::regtype::text AS elemtype_name,
            range_subtype::regtype::text AS range_subtype_name
        FROM typeinfo_tree ORDER BY depth DESC"
    );
    with_server("asyncpg", 10, |addr| {
        let mut c = TestClient::connect(addr);
        let wanted = binary_array(26, &[Some(&1016i32.to_be_bytes())]);
        let replies = c.pipeline(&[
            (b'P', parse_body("", &sql, &[])),
            (b'D', b"S\0".to_vec()),
            (b'B', bind_body("", &[1], &[Some(&wanted)], &[1])),
            (b'E', EXECUTE.to_vec()),
        ]);
        let find = |tag| replies.iter().filter(move |r| r.0 == tag);
        assert_eq!(find(b't').next().unwrap().1[2..], 1028i32.to_be_bytes());
        let types: Vec<i32> = parse_row_description(&find(b'T').next().unwrap().1)
            .iter()
            .map(|(oid, _)| *oid)
            .collect();
        assert_eq!(types[..5], [26, 19, 19, 18, 26]);
        assert_eq!(types[5..], [26, 18, 26, 1028, 1009, 20, 25, 25, 25]);
        let rows: Vec<_> = find(b'D').map(|r| raw_fields(&r.1)).collect();
        assert_eq!(rows.len(), 2);
        let field = |row: usize, idx: usize| rows[row][idx].clone().unwrap();
        // The element type comes first, so that it is known when the array type is read.
        assert_eq!(field(0, 0), 20i32.to_be_bytes());
        assert_eq!(field(0, 2), b"int8");
        assert_eq!(field(0, 3), b"b");
        assert_eq!(field(1, 0), 1016i32.to_be_bytes());
        assert_eq!(field(1, 5), 20i32.to_be_bytes());
        assert_eq!(field(1, 6), b",");
        assert_eq!(field(1, 12), b"bigint");
        c.terminate();
    });
}

#[test]
fn dates_and_times_in_text_and_binary() {
    with_server("dates", 10, |addr| {
        let mut c = TestClient::connect(addr);
        c.simple_query(
            "CREATE TABLE ev (d DATE PRIMARY KEY, t TIME, ts TIMESTAMP, tz TIMESTAMPTZ)",
        );
        for (sql, expected) in [
            (
                "INSERT INTO ev VALUES ($1, $2, $3, $4)",
                vec![1082, 1083, 1114, 1184],
            ),
            (
                "SELECT 1 FROM ev WHERE d = $1 AND $2 < tz",
                vec![1082, 1184],
            ),
            (
                "SELECT d + $1, d - $2, ts + $3, tz - $4 FROM ev",
                vec![20, 1082, 1186, 1184],
            ),
            ("SELECT EXTRACT(year FROM $1), $2::DATE", vec![1184, 1082]),
        ] {
            assert_eq!(c.described_params(sql, &[]), expected, "{sql}");
        }

        // PostgreSQL counts from 2000-01-01. The first row is 2000-01-02 03:04:05.000006 and
        // the second one lies before 1970.
        let micros = |days: i64, seconds: i64, us: i64| (days * 86_400 + seconds) * 1_000_000 + us;
        let insert = parse_body("ins", "INSERT INTO ev VALUES ($1, $2, $3, $4)", &[]);
        let time = 3 * 3600 + 4 * 60 + 5;
        let first: [Vec<u8>; 4] = [
            1i32.to_be_bytes().to_vec(),
            micros(0, time, 6).to_be_bytes().to_vec(),
            micros(1, time, 6).to_be_bytes().to_vec(),
            micros(1, time, 6).to_be_bytes().to_vec(),
        ];
        let binary: Vec<_> = first.iter().map(|v| Some(&v[..])).collect();
        let text = [
            "1969-12-31",
            "00:00",
            "1969-12-31 23:00",
            "1969-12-31 23:00+01",
        ];
        let text: Vec<_> = text.iter().map(|v| Some(v.as_bytes())).collect();
        let replies = c.pipeline(&[
            (b'P', insert),
            (b'B', bind_body("ins", &[1], &binary, &[])),
            (b'E', EXECUTE.to_vec()),
            (b'B', bind_body("ins", &[0], &text, &[])),
            (b'E', EXECUTE.to_vec()),
        ]);
        assert_eq!(replies.iter().map(|r| r.0).collect::<Vec<_>>(), b"12C2C");
        assert_eq!(
            c.simple_query("SELECT * FROM ev ORDER BY d").0,
            [
                [
                    "1969-12-31",
                    "00:00:00",
                    "1969-12-31 23:00:00",
                    "1969-12-31 22:00:00+00"
                ],
                [
                    "2000-01-02",
                    "03:04:05.000006",
                    "2000-01-02 03:04:05.000006",
                    "2000-01-02 03:04:05.000006+00"
                ],
            ]
            .map(|r| r.map(|v| Some(v.to_string())).to_vec())
            .to_vec()
        );

        let select = "SELECT d, t, ts, tz, tz - ts, INTERVAL '1 month -2 days 3 seconds' FROM ev WHERE d = $1";
        let mut expected: Vec<_> = first.iter().cloned().map(Some).collect();
        expected.push(Some(vec![0; 16]));
        let interval = [
            3_000_000i64.to_be_bytes().to_vec(),
            [-2i32, 1].map(i32::to_be_bytes).concat(),
        ];
        expected.push(Some(interval.concat()));
        let replies = c.pipeline(&[
            (b'P', parse_body("", select, &[])),
            (b'B', bind_body("", &[1], &[Some(&first[0])], &[1])),
            (b'D', b"P\0".to_vec()),
            (b'E', EXECUTE.to_vec()),
        ]);
        assert_eq!(
            parse_row_description(&replies[2].1),
            [1082, 1083, 1114, 1184, 1186, 1186].map(|oid| (oid, 1))
        );
        assert_eq!(raw_fields(&replies[3].1), expected);

        // An interval as a parameter, and a declared type.
        let replies = c.pipeline(&[
            (b'P', parse_body("", "SELECT $1 + $2", &[1082, 1186])),
            (
                b'B',
                bind_body("", &[1], &[Some(&first[0]), Some(&interval.concat())], &[]),
            ),
            (b'E', EXECUTE.to_vec()),
        ]);
        assert_eq!(
            parse_data_row(&replies[2].1),
            vec![Some("2000-01-31 00:00:03".into())]
        );

        // Bad lengths and values out of range, among them the "infinity" of PostgreSQL.
        for (oid, value, code) in [
            (1082, &[0u8; 8][..], "22P03"),
            (1186, &[0; 12], "22P03"),
            (1082, &i32::MAX.to_be_bytes(), "22008"),
            (1083, &(-1i64).to_be_bytes(), "22008"),
            (1114, &i64::MAX.to_be_bytes(), "22008"),
            (1184, &i64::MIN.to_be_bytes(), "22008"),
        ] {
            let messages = [
                (b'P', parse_body("", "SELECT $1", &[oid])),
                (b'B', bind_body("", &[1], &[Some(value)], &[])),
            ];
            assert_eq!(c.pipeline_error(&messages, b"1"), code, "{oid} {value:?}");
        }
        let messages = [
            (b'P', parse_body("", "SELECT $1", &[1082])),
            (b'B', bind_body("", &[], &[Some(b"soon")], &[])),
        ];
        assert_eq!(c.pipeline_error(&messages, b"1"), "22007");
        c.terminate();
    });
}

#[test]
fn connections_over_the_limit_are_refused() {
    with_server("max_connections", 2, |addr| {
        let startup = |with_ssl: bool| {
            let mut stream = TcpStream::connect(addr).unwrap();
            if with_ssl {
                stream.write_all(&8i32.to_be_bytes()).unwrap();
                stream.write_all(&80_877_103i32.to_be_bytes()).unwrap();
                let mut reply = [0u8; 1];
                stream.read_exact(&mut reply).unwrap();
                assert_eq!(&reply, b"N");
            }
            let body = b"\0\x03\0\0user\0postgres\0\0";
            stream
                .write_all(&(body.len() as i32 + 4).to_be_bytes())
                .unwrap();
            stream.write_all(body).unwrap();
            stream
        };

        let mut a = TestClient::connect(addr);
        let mut b = TestClient::connect(addr);
        for with_ssl in [false, true] {
            let mut reply = Vec::new();
            startup(with_ssl).read_to_end(&mut reply).unwrap();
            assert_eq!(reply[0], b'E');
            assert_eq!(parse_error_code(&reply[5..]).as_deref(), Some("53300"));
        }
        assert_eq!(a.simple_query("SELECT 1").0.len(), 1);

        // Every closed connection frees its place, many times over.
        for _ in 0..20 {
            b.terminate();
            let freed = std::time::Instant::now();
            b = loop {
                let mut stream = startup(false);
                let mut tag = [0u8; 1];
                stream.read_exact(&mut tag).unwrap();
                if tag[0] == b'R' {
                    let mut client = TestClient {
                        stream,
                        secret: Vec::new(),
                    };
                    client.stream.read_exact(&mut [0u8; 8]).unwrap();
                    while client.read_msg().0 != b'Z' {}
                    break client;
                }
                assert!(freed.elapsed().as_secs() < 10, "place was not freed");
                thread::sleep(std::time::Duration::from_millis(10));
            };
        }
        assert_eq!(b.simple_query("SELECT 1").0.len(), 1);
        a.terminate();
        b.terminate();
    });
}

/// Commands that drivers and their connection pools send without being asked to.
#[test]
fn commands_of_drivers_are_understood() {
    with_server("drivers", 10, |addr| {
        let mut c = TestClient::connect(addr);
        for sql in [
            // asyncpg and Npgsql, when a connection goes back to the pool.
            "SELECT pg_advisory_unlock_all();\nCLOSE ALL;\nUNLISTEN *;\nRESET ALL;",
            "SET SESSION AUTHORIZATION DEFAULT;RESET ALL;CLOSE ALL;UNLISTEN *;SELECT pg_advisory_unlock_all();DISCARD SEQUENCES;DISCARD TEMP",
            "DISCARD ALL",
            // psycopg, after a rollback.
            "DEALLOCATE ALL",
            "SET SESSION timezone TO 'UTC'",
        ] {
            assert_eq!(c.simple_query(sql).1, None, "{sql}");
        }
        // SQLAlchemy, on connecting.
        for (sql, expected) in [
            (
                "select pg_catalog.version()",
                "PostgreSQL 16.0 (sable-sql 0.1.0)",
            ),
            ("select current_schema()", "public"),
            ("show standard_conforming_strings", "on"),
            ("show transaction isolation level", "repeatable read"),
            ("SHOW TIME ZONE", "UTC"),
        ] {
            assert_eq!(
                c.simple_query(sql).0,
                vec![vec![Some(expected.into())]],
                "{sql}"
            );
        }
        assert_eq!(c.simple_query("SHOW nothing").1.as_deref(), Some("42704"));

        // Statements that return rows are described with columns.
        c.simple_query("CREATE TABLE t (id INT PRIMARY KEY)");
        for sql in ["SHOW TABLES", "SHOW timezone", "EXPLAIN SELECT 1"] {
            let replies = c.pipeline(&[(b'P', parse_body("", sql, &[])), (b'D', b"S\0".to_vec())]);
            assert_eq!(
                replies.iter().map(|r| r.0).collect::<Vec<_>>(),
                b"1tT",
                "{sql}"
            );
        }
        // Parameters declared as text can be compared with numbers, as if they were literals.
        let replies = c.pipeline(&[
            (
                b'P',
                parse_body("", "SELECT count(*) FROM t WHERE id = $1", &[25]),
            ),
            (b'D', b"S\0".to_vec()),
            (b'B', bind_body("", &[], &[Some(b"5")], &[])),
            (b'E', EXECUTE.to_vec()),
        ]);
        assert_eq!(replies.iter().map(|r| r.0).collect::<Vec<_>>(), b"1tT2DC");

        // DEALLOCATE drops the statements that were prepared with messages.
        for name in ["a", "b"] {
            c.pipeline(&[(b'P', parse_body(name, "SELECT 1", &[]))]);
        }
        let bind = |name: &str| [(b'B', bind_body(name, &[], &[], &[]))];
        assert_eq!(c.simple_query("DEALLOCATE a").1, None);
        assert_eq!(c.simple_query("DEALLOCATE a").1.as_deref(), Some("26000"));
        assert_eq!(c.pipeline_error(&bind("a"), b""), "26000");
        assert_eq!(c.pipeline(&bind("b"))[0].0, b'2');
        c.simple_query("DEALLOCATE ALL");
        assert_eq!(c.pipeline_error(&bind("b"), b""), "26000");

        // asyncpg ends a refused COPY with CopyDone.
        assert_eq!(
            c.simple_query("COPY t FROM PROGRAM 'x'").1.as_deref(),
            Some("0A000")
        );
        c.send_msg(b'c', &[]);
        assert_eq!(c.simple_query("SELECT 1").0, vec![vec![Some("1".into())]]);
        c.terminate();
    });
}

/// `Execute` of the unnamed portal with a limit on the number of rows.
fn execute_limit(limit: i32) -> (u8, Vec<u8>) {
    (b'E', [&b"\0"[..], &limit.to_be_bytes()].concat())
}

#[test]
fn rows_are_fetched_in_parts() {
    with_server("portals", 10, |addr| {
        let mut c = TestClient::connect(addr);
        c.simple_query("CREATE TABLE t (id INT PRIMARY KEY); INSERT INTO t VALUES (1), (2), (3)");
        let tags = |replies: &[(u8, Vec<u8>)]| replies.iter().map(|r| r.0).collect::<Vec<_>>();

        c.simple_query("BEGIN");
        let select = [
            (b'P', parse_body("", "SELECT id FROM t ORDER BY id", &[])),
            (b'B', bind_body("", &[], &[], &[])),
            execute_limit(2),
        ];
        assert_eq!(tags(&c.pipeline(&select)), b"12DDs");
        // The portal goes on after Sync, until the transaction ends.
        let rest = c.pipeline(&[execute_limit(2), execute_limit(2)]);
        assert_eq!(tags(&rest), b"DCC");
        assert_eq!(parse_data_row(&rest[0].1), vec![Some("3".into())]);
        assert_eq!(
            (&rest[1].1[..], &rest[2].1[..]),
            (&b"SELECT 1\0"[..], &b"SELECT 0\0"[..])
        );

        // A change is made once, however often its rows are asked for.
        let insert = [
            (
                b'P',
                parse_body("", "INSERT INTO t VALUES (4), (5) RETURNING id", &[]),
            ),
            (b'B', bind_body("", &[], &[], &[])),
            execute_limit(1),
            execute_limit(0),
        ];
        assert_eq!(tags(&c.pipeline(&insert)), b"12DsDC");
        assert_eq!(
            c.simple_query("SELECT count(*) FROM t").0,
            vec![vec![Some("5".into())]]
        );
        let delete = [
            (b'P', parse_body("", "DELETE FROM t WHERE id > 3", &[])),
            (b'B', bind_body("", &[], &[], &[])),
            execute_limit(0),
            execute_limit(0),
        ];
        assert_eq!(c.pipeline_error(&delete, b"12C"), "55000");

        c.simple_query("ROLLBACK");
        assert_eq!(c.pipeline_error(&[execute_limit(0)], b""), "34000");
        assert_eq!(
            c.simple_query("SELECT count(*) FROM t").0,
            vec![vec![Some("3".into())]]
        );
        c.terminate();
    });
}

/// Connects with these startup parameters and returns the messages up to `ReadyForQuery`.
fn startup_replies(addr: std::net::SocketAddr, params: &[&str]) -> (TestClient, Vec<(u8, String)>) {
    let mut body = 196_608i32.to_be_bytes().to_vec();
    for text in ["user", "u"].iter().chain(params) {
        body.extend_from_slice(text.as_bytes());
        body.push(0);
    }
    body.push(0);
    let mut stream = TcpStream::connect(addr).unwrap();
    stream
        .write_all(&((body.len() + 4) as i32).to_be_bytes())
        .unwrap();
    stream.write_all(&body).unwrap();
    let mut client = TestClient {
        stream,
        secret: Vec::new(),
    };
    let mut replies = Vec::new();
    loop {
        let (tag, payload) = client.read_msg();
        if tag == b'Z' {
            return (client, replies);
        }
        replies.push((tag, String::from_utf8_lossy(&payload).into_owned()));
    }
}

#[test]
fn clients_that_ask_for_a_time_zone_are_told_that_they_get_utc() {
    with_server("zones", 10, |addr| {
        for (params, warns) in [
            (&["TimeZone", "Europe/Paris"][..], true),
            (&["timezone", "UTC"], false),
            (&["options", "-c geqo=off -c TimeZone=Europe/Paris"], true),
            (&["options", "--timezone=Asia/Tokyo"], true),
            (&["options", "-ctimezone=utc"], false),
            (&["database", "d"], false),
        ] {
            let (mut client, replies) = startup_replies(addr, params);
            for status in ["TimeZone\0UTC\0", "standard_conforming_strings\0on\0"] {
                assert!(replies.contains(&(b'S', status.into())), "{params:?}");
            }
            let notices: Vec<_> = replies.iter().filter(|r| r.0 == b'N').collect();
            assert_eq!(notices.len(), usize::from(warns), "{params:?}");
            assert!(
                notices
                    .iter()
                    .all(|n| n.1.contains("WARNING") && n.1.contains("UTC"))
            );

            // Later on, asking for another zone fails.
            assert_eq!(
                client
                    .simple_query("SET TIME ZONE 'Europe/Paris'")
                    .1
                    .as_deref(),
                Some("22023")
            );
            let shown = client
                .simple_query("SELECT TIMESTAMPTZ '2024-07-01 12:00+02'")
                .0;
            assert_eq!(shown, vec![vec![Some("2024-07-01 10:00:00+00".into())]]);
            client.terminate();
        }
    });
}

#[test]
fn clients_can_choose_the_default_modes_on_connecting() {
    with_server("modes", 10, |addr| {
        for params in [
            &["default_transaction_isolation", "serializable"][..],
            &[
                "options",
                "-c default_transaction_isolation=repeatable\\ read",
                "default_transaction_isolation",
                "serializable",
            ],
            &[
                "options",
                "--default_transaction_isolation=serializable -c geqo=off",
            ],
        ] {
            let (mut client, _) = startup_replies(addr, params);
            // Connection pools reset connections, which must not undo the choice.
            for sql in ["SELECT 1", "RESET ALL", "DISCARD ALL"] {
                assert_eq!(client.simple_query(sql).1, None);
                let shown = client.simple_query("SHOW transaction_isolation").0;
                assert_eq!(shown, [[Some("serializable".to_string())]], "{params:?}");
            }
            client.terminate();
        }
    });
}

#[test]
fn a_simple_query_is_one_transaction() {
    with_server("atomic", 10, |addr| {
        let mut c = TestClient::connect(addr);
        c.simple_query("CREATE TABLE t (id INT PRIMARY KEY)");
        for (sql, code) in [
            ("INSERT INTO t VALUES (1); SELECT 1/0; SELECT 1", "22012"),
            (
                "INSERT INTO t VALUES (1); DEALLOCATE missing; SELECT 1",
                "26000",
            ),
            ("INSERT INTO t VALUES (1); DEALLOCATE missing", "26000"),
        ] {
            let (_, error, status) = c.simple_query(sql);
            assert_eq!((error.as_deref(), status), (Some(code), b'I'), "{sql}");
            let count = c.simple_query("SELECT count(*) FROM t").0;
            assert_eq!(count, [[Some("0".to_string())]], "{sql}");
        }
        c.terminate();
    });
}
