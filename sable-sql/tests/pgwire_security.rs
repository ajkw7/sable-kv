#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

use postgres_protocol::authentication::sasl::{ChannelBinding, ScramSha256};
use rustls::pki_types::{CertificateDer, ServerName, pem::PemObject};
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use sable_kv::EngineOptions;
use sable_sql::auth::user_line;
use sable_sql::{Database, PgServer, SqlError, TlsConfig, Users};

const SSL_REQUEST: i32 = 80_877_103;
const GSSENC_REQUEST: i32 = 80_877_104;
const CANCEL_REQUEST: i32 = 80_877_102;

fn temp_dir(name: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("sable_sec_{name}_{}_{id}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn with_server(
    name: &str,
    configure: impl FnOnce(PgServer) -> PgServer,
    test: impl FnOnce(SocketAddr),
) {
    let dir = temp_dir(name);
    let db = Database::open(&dir, EngineOptions::default()).unwrap();
    let server = configure(PgServer::bind("127.0.0.1:0", db).unwrap());
    let addr = server.local_addr();
    let shutdown = server.shutdown_handle();
    let handle = thread::spawn(move || server.serve());
    test(addr);
    shutdown.shutdown();
    handle.join().unwrap().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

trait Io: Read + Write {}
impl<T: Read + Write> Io for T {}

struct Client {
    io: Box<dyn Io>,
    /// Process id and secret, as sent in a cancel request.
    cancel_key: Vec<u8>,
}

type Row = Vec<Option<String>>;

impl Client {
    /// Connects and logs in; fails with the SQLSTATE that the server sends.
    fn login(mut io: Box<dyn Io>, user: &str, password: &str) -> Result<Self, String> {
        let mut body = 196_608i32.to_be_bytes().to_vec();
        body.extend_from_slice(format!("user\0{user}\0database\0sable\0\0").as_bytes());
        io.write_all(&(body.len() as i32 + 4).to_be_bytes())
            .unwrap();
        io.write_all(&body).unwrap();
        io.flush().unwrap();

        let mut client = Self {
            io,
            cancel_key: Vec::new(),
        };
        let mut scram = ScramSha256::new(password.as_bytes(), ChannelBinding::unsupported());
        loop {
            let (tag, payload) = client.read_msg();
            match tag {
                b'R' => match i32::from_be_bytes(payload[..4].try_into().unwrap()) {
                    0 => {}
                    10 => {
                        assert_eq!(&payload[4..], b"SCRAM-SHA-256\0\0");
                        let mut reply = b"SCRAM-SHA-256\0".to_vec();
                        reply.extend_from_slice(&(scram.message().len() as i32).to_be_bytes());
                        reply.extend_from_slice(scram.message());
                        client.send(b'p', &reply);
                    }
                    11 => {
                        scram.update(&payload[4..]).unwrap();
                        let reply = scram.message().to_vec();
                        client.send(b'p', &reply);
                    }
                    // Checks that the server knows the password as well.
                    12 => scram.finish(&payload[4..]).unwrap(),
                    other => panic!("unexpected authentication request {other}"),
                },
                b'K' => client.cancel_key = payload,
                b'S' => {}
                b'E' => return Err(sqlstate(&payload)),
                b'Z' => return Ok(client),
                other => panic!("unexpected message '{}'", other as char),
            }
        }
    }

    fn send(&mut self, tag: u8, body: &[u8]) {
        self.io.write_all(&[tag]).unwrap();
        self.io
            .write_all(&(body.len() as i32 + 4).to_be_bytes())
            .unwrap();
        self.io.write_all(body).unwrap();
        self.io.flush().unwrap();
    }

    fn read_msg(&mut self) -> (u8, Vec<u8>) {
        let mut header = [0u8; 5];
        self.io.read_exact(&mut header).unwrap();
        let len = i32::from_be_bytes(header[1..].try_into().unwrap()) as usize;
        let mut payload = vec![0u8; len - 4];
        self.io.read_exact(&mut payload).unwrap();
        (header[0], payload)
    }

    fn query(&mut self, sql: &str) -> (Result<Vec<Row>, String>, u8) {
        self.send(b'Q', format!("{sql}\0").as_bytes());
        let mut result = Ok(Vec::new());
        loop {
            let (tag, payload) = self.read_msg();
            match tag {
                b'D' => {
                    if let Ok(rows) = &mut result {
                        rows.push(data_row(&payload));
                    }
                }
                b'E' => result = Err(sqlstate(&payload)),
                b'Z' => return (result, payload[0]),
                _ => {}
            }
        }
    }
}

fn data_row(payload: &[u8]) -> Row {
    let mut pos = 2;
    let mut row = Vec::new();
    while pos < payload.len() {
        let len = i32::from_be_bytes(payload[pos..pos + 4].try_into().unwrap());
        pos += 4;
        row.push((len >= 0).then(|| {
            let end = pos + len as usize;
            let text = String::from_utf8(payload[pos..end].to_vec()).unwrap();
            pos = end;
            text
        }));
    }
    row
}

fn sqlstate(payload: &[u8]) -> String {
    let text = String::from_utf8_lossy(payload);
    let code = text.split('\0').find(|f| f.starts_with('C')).unwrap();
    code[1..].to_string()
}

fn tcp(addr: SocketAddr) -> Box<dyn Io> {
    Box::new(TcpStream::connect(addr).unwrap())
}

/// Sends a request without a body, such as `SSLRequest`, and returns the one-byte reply.
fn ask(stream: &mut TcpStream, code: i32) -> u8 {
    stream.write_all(&8i32.to_be_bytes()).unwrap();
    stream.write_all(&code.to_be_bytes()).unwrap();
    let mut reply = [0u8; 1];
    stream.read_exact(&mut reply).unwrap();
    reply[0]
}

fn users() -> Users {
    Users::parse(&format!(
        "{}\n{}",
        user_line("anna", "correct horse").unwrap(),
        // SASLprep turns the ligature into "fi" on both sides.
        user_line("björn", "\u{FB01}sch").unwrap(),
    ))
    .unwrap()
}

#[test]
fn scram_lets_in_only_the_right_password() {
    with_server(
        "scram",
        |s| s.with_users(users()),
        |addr| {
            let mut client = Client::login(tcp(addr), "anna", "correct horse").unwrap();
            assert_eq!(
                client.query("SELECT 1").0.unwrap(),
                vec![vec![Some("1".to_string())]]
            );
            assert!(Client::login(tcp(addr), "björn", "fisch").is_ok());

            for (user, password) in [("anna", "wrong"), ("anna", ""), ("nobody", "correct horse")] {
                assert_eq!(
                    Client::login(tcp(addr), user, password).err().as_deref(),
                    Some("28P01"),
                    "{user}"
                );
            }
            assert_eq!(
                Client::login(tcp(addr), "", "x").err().as_deref(),
                Some("28000")
            );
        },
    );
}

#[test]
fn queries_before_the_login_are_refused() {
    with_server(
        "early",
        |s| s.with_users(users()),
        |addr| {
            let mut stream = TcpStream::connect(addr).unwrap();
            let mut body = 196_608i32.to_be_bytes().to_vec();
            body.extend_from_slice(b"user\0anna\0\0");
            stream
                .write_all(&(body.len() as i32 + 4).to_be_bytes())
                .unwrap();
            stream.write_all(&body).unwrap();
            stream
                .write_all(b"Q\0\0\0\x20CREATE TABLE t (a INT);    \0")
                .unwrap();
            let mut reply = Vec::new();
            // The server hangs up with input unread, which may reset the connection.
            let _ = stream.read_to_end(&mut reply);
            assert!(!reply.contains(&b'Z'));

            let mut client = Client::login(tcp(addr), "anna", "correct horse").unwrap();
            assert_eq!(client.query("SELECT * FROM t").0, Err("42P01".into()));
        },
    );
}

#[test]
fn other_machines_are_not_served_without_users() {
    let dir = temp_dir("exposed");
    let db = Database::open(&dir, EngineOptions::default()).unwrap();
    let bind = || PgServer::bind("0.0.0.0:0", db.clone()).unwrap();
    assert!(matches!(bind().serve(), Err(SqlError::Io(_))));
    assert!(bind().with_users(users()).check_config().is_ok());
    assert!(bind().allow_unauthenticated().check_config().is_ok());
    let local = || PgServer::bind("127.0.0.1:0", db.clone()).unwrap();
    assert!(local().check_config().is_ok());
    assert!(local().require_tls().check_config().is_err());
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

struct TlsSetup {
    server: TlsConfig,
    client: Arc<ClientConfig>,
}

fn tls_setup() -> TlsSetup {
    let made = rcgen::generate_simple_self_signed(["localhost".to_string()]).unwrap();
    let cert = made.cert.pem();
    let server =
        TlsConfig::from_pem(cert.as_bytes(), made.signing_key.serialize_pem().as_bytes()).unwrap();
    let mut roots = RootCertStore::empty();
    roots
        .add(CertificateDer::from_pem_slice(cert.as_bytes()).unwrap())
        .unwrap();
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let client = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    TlsSetup {
        server,
        client: Arc::new(client),
    }
}

fn tls(addr: SocketAddr, config: &Arc<ClientConfig>) -> Box<dyn Io> {
    let mut stream = TcpStream::connect(addr).unwrap();
    assert_eq!(ask(&mut stream, GSSENC_REQUEST), b'N');
    assert_eq!(ask(&mut stream, SSL_REQUEST), b'S');
    let name = ServerName::try_from("localhost").unwrap();
    let session = ClientConnection::new(Arc::clone(config), name).unwrap();
    Box::new(StreamOwned::new(session, stream))
}

#[test]
fn tls_carries_the_whole_session() {
    let setup = tls_setup();
    with_server(
        "tls",
        |s| s.with_users(users()).with_tls(setup.server).require_tls(),
        |addr| {
            let io = tls(addr, &setup.client);
            let mut client = Client::login(io, "anna", "correct horse").unwrap();
            // Larger than the output buffer and a TLS record.
            let long = "x".repeat(100_000);
            assert_eq!(
                client.query(&format!("SELECT '{long}'")).0.unwrap(),
                vec![vec![Some(long)]]
            );
            assert_eq!(client.query("SELECT nope").0, Err("42703".into()));
            assert_eq!(client.query("SELECT 2").1, b'I');

            let denied = Client::login(tls(addr, &setup.client), "anna", "wrong");
            assert_eq!(denied.err().as_deref(), Some("28P01"));
            let plain = Client::login(tcp(addr), "anna", "correct horse");
            assert_eq!(plain.err().as_deref(), Some("28000"));
        },
    );
    assert!(TlsConfig::from_pem(b"", b"").is_err());
}

#[test]
fn tls_is_declined_without_a_certificate() {
    with_server(
        "no_tls",
        |s| s,
        |addr| {
            let mut stream = TcpStream::connect(addr).unwrap();
            assert_eq!(ask(&mut stream, GSSENC_REQUEST), b'N');
            assert_eq!(ask(&mut stream, SSL_REQUEST), b'N');
            assert!(Client::login(Box::new(stream), "anyone", "").is_ok());
        },
    );
}

fn send_cancel(addr: SocketAddr, key: &[u8]) {
    let mut stream = TcpStream::connect(addr).unwrap();
    stream.write_all(&16i32.to_be_bytes()).unwrap();
    stream.write_all(&CANCEL_REQUEST.to_be_bytes()).unwrap();
    stream.write_all(key).unwrap();
    // The server hangs up once it has handled the request.
    let _ = stream.read_to_end(&mut Vec::new());
}

#[test]
fn cancel_stops_only_the_running_statement_of_its_session() {
    // Compares 25 million pairs, which takes far longer than the test waits.
    const SLOW: &str = "SELECT count(*) FROM t a JOIN t b ON a.x + b.x < 0";
    with_server(
        "cancel",
        |s| s,
        |addr| {
            let mut client = Client::login(tcp(addr), "u", "").unwrap();
            let values: Vec<String> = (0..5000).map(|i| format!("({i})")).collect();
            let setup = format!(
                "CREATE TABLE t (x INT PRIMARY KEY); INSERT INTO t VALUES {}",
                values.join(",")
            );
            assert!(client.query(&setup).0.is_ok());
            let key = client.cancel_key.clone();

            // Nothing is running, so the next statement is not affected.
            send_cancel(addr, &key);
            assert!(client.query("SELECT 1").0.is_ok());

            // A wrong secret does nothing.
            let done = AtomicBool::new(false);
            let mut wrong = key.clone();
            wrong[7] ^= 1;
            thread::scope(|scope| {
                scope.spawn(|| {
                    while !done.load(Ordering::SeqCst) {
                        send_cancel(addr, &wrong);
                    }
                });
                let short = "SELECT count(*) FROM t a JOIN t b ON a.x = b.x";
                assert!(client.query(short).0.is_ok());
                done.store(true, Ordering::SeqCst);
            });

            for (begin, status) in [("SELECT 1", b'I'), ("BEGIN", b'E')] {
                assert!(client.query(begin).0.is_ok());
                let done = AtomicBool::new(false);
                thread::scope(|scope| {
                    scope.spawn(|| {
                        while !done.load(Ordering::SeqCst) {
                            thread::sleep(Duration::from_millis(100));
                            send_cancel(addr, &key);
                        }
                    });
                    let (result, st) = client.query(SLOW);
                    done.store(true, Ordering::SeqCst);
                    assert_eq!(result, Err("57014".into()));
                    assert_eq!(st, status);
                });
            }
            assert!(client.query("ROLLBACK").0.is_ok());
            assert!(client.query("SELECT 1").0.is_ok());
        },
    );
}
