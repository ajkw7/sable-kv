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

        let mut client = Self { stream };
        let mut saw_auth_ok = false;
        loop {
            let (tag, payload) = client.read_msg();
            match tag {
                b'R' => {
                    assert_eq!(i32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]), 0);
                    saw_auth_ok = true;
                }
                b'Z' => {
                    assert_eq!(payload[0], b'I');
                    break;
                }
                b'S' | b'K' => {}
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
        let len = i32::from_be_bytes([payload[pos], payload[pos + 1], payload[pos + 2], payload[pos + 3]]);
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
    assert!(c1.simple_query("UPDATE users SET age = 31 WHERE id = 1").1.is_none());
    assert!(c2.simple_query("UPDATE users SET age = 32 WHERE id = 1").1.is_none());
    assert!(c1.simple_query("COMMIT").1.is_none());
    let (_, conflict, _) = c2.simple_query("COMMIT");
    assert_eq!(conflict.as_deref(), Some("40001"));

    c1.terminate();
    c2.terminate();
    shutdown.shutdown();
    handle.join().unwrap();

    let _ = std::fs::remove_dir_all(&dir);
}
