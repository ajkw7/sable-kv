use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;

use sable_kv::EngineOptions;
use sable_sql::{Database, PgServer};

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// Runs `test` against a server with a fresh database.
pub fn with_server(name: &str, test: impl FnOnce(SocketAddr)) {
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("sable_sql_{name}_{}_{id}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let db = Database::open(&dir, EngineOptions::default()).unwrap();
    let server = PgServer::bind("127.0.0.1:0", db).unwrap();
    let addr = server.local_addr();
    let shutdown = server.shutdown_handle();
    let handle = thread::spawn(move || server.serve());
    test(addr);
    shutdown.shutdown();
    handle.join().unwrap().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

/// A message with its type.
pub type Message = (u8, Vec<u8>);

/// What the server sent up to `ReadyForQuery`.
#[derive(Debug, Default)]
pub struct Reply {
    pub messages: Vec<Message>,
    /// The transaction status.
    pub status: u8,
}

impl Reply {
    /// The types of the messages.
    pub fn tags(&self) -> String {
        self.messages.iter().map(|m| m.0 as char).collect()
    }

    fn bodies(&self, tag: u8) -> impl Iterator<Item = &[u8]> {
        self.messages
            .iter()
            .filter(move |m| m.0 == tag)
            .map(|m| &m.1[..])
    }

    /// SQLSTATE of the error, if there was one.
    pub fn error(&self) -> Option<String> {
        assert!(self.bodies(b'E').count() <= 1, "{self:?}");
        self.error_field(b'C')
    }

    pub fn message(&self) -> String {
        self.error_field(b'M').unwrap_or_default()
    }

    fn error_field(&self, wanted: u8) -> Option<String> {
        let body = self.bodies(b'E').next()?;
        let field = body.split(|&b| b == 0).find(|f| f.first() == Some(&wanted));
        Some(String::from_utf8(field.unwrap()[1..].to_vec()).unwrap())
    }

    /// The tags of the completed commands.
    pub fn completed(&self) -> Vec<String> {
        self.bodies(b'C')
            .map(|b| String::from_utf8(b[..b.len() - 1].to_vec()).unwrap())
            .collect()
    }

    /// The rows, with columns joined by `|` and NULL as `-`.
    pub fn rows(&self) -> Vec<String> {
        self.bodies(b'D')
            .map(|body| {
                let count = i16::from_be_bytes([body[0], body[1]]);
                let mut rest = &body[2..];
                let fields: Vec<String> = (0..count)
                    .map(|_| {
                        let len = i32::from_be_bytes(rest[..4].try_into().unwrap());
                        rest = &rest[4..];
                        let Ok(len) = usize::try_from(len) else {
                            return "-".into();
                        };
                        let (value, tail) = rest.split_at(len);
                        rest = tail;
                        String::from_utf8(value.to_vec()).unwrap()
                    })
                    .collect();
                fields.join("|")
            })
            .collect()
    }

    /// The contents of the `CopyData` messages.
    pub fn copy_data(&self) -> Vec<u8> {
        self.bodies(b'd').collect::<Vec<_>>().concat()
    }

    #[track_caller]
    pub fn assert_ok(&self) -> &Self {
        assert_eq!(self.error(), None, "{}", self.message());
        self
    }
}

pub struct Client {
    pub stream: TcpStream,
    addr: SocketAddr,
    key: Vec<u8>,
}

impl Client {
    pub fn connect(addr: SocketAddr) -> Self {
        let mut body = 196_608i32.to_be_bytes().to_vec();
        body.extend_from_slice(b"user\0u\0\0");
        let mut stream = TcpStream::connect(addr).unwrap();
        stream.set_nodelay(true).unwrap();
        let len = (body.len() + 4) as i32;
        stream.write_all(&len.to_be_bytes()).unwrap();
        stream.write_all(&body).unwrap();
        let mut client = Self {
            stream,
            addr,
            key: Vec::new(),
        };
        let reply = client.read_reply();
        client.key = reply.bodies(b'K').next().unwrap().to_vec();
        client
    }

    pub fn send(&mut self, tag: u8, body: &[u8]) {
        let mut message = vec![tag];
        message.extend_from_slice(&((body.len() + 4) as i32).to_be_bytes());
        message.extend_from_slice(body);
        self.stream.write_all(&message).unwrap();
    }

    pub fn read_msg(&mut self) -> Message {
        let mut header = [0u8; 5];
        self.stream.read_exact(&mut header).unwrap();
        let len = i32::from_be_bytes(header[1..].try_into().unwrap()) as usize;
        let mut body = vec![0u8; len - 4];
        self.stream.read_exact(&mut body).unwrap();
        (header[0], body)
    }

    /// Reads up to `ReadyForQuery`.
    pub fn read_reply(&mut self) -> Reply {
        let mut reply = Reply::default();
        loop {
            let (tag, body) = self.read_msg();
            if tag == b'Z' {
                reply.status = body[0];
                return reply;
            }
            reply.messages.push((tag, body));
        }
    }

    pub fn query(&mut self, sql: &str) -> Reply {
        self.send(b'Q', &[sql.as_bytes(), b"\0"].concat());
        self.read_reply()
    }

    /// The only value that `sql` returns.
    #[track_caller]
    pub fn value(&mut self, sql: &str) -> String {
        let reply = self.query(sql);
        let rows = reply.assert_ok().rows();
        assert_eq!(rows.len(), 1);
        rows[0].clone()
    }

    pub fn send_all(&mut self, messages: &[Message]) {
        for (tag, body) in messages {
            self.send(*tag, body);
        }
    }

    /// Sends `messages` and `Sync`.
    pub fn pipeline(&mut self, messages: &[Message]) -> Reply {
        self.send_all(messages);
        self.send(b'S', b"");
        self.read_reply()
    }

    /// Runs statements without parameters as a pipeline.
    pub fn run(&mut self, statements: &[&str]) -> Reply {
        self.pipeline(&statements.iter().flat_map(|s| run(s)).collect::<Vec<_>>())
    }

    /// Asks the server to cancel what this client is running.
    pub fn cancel(&self) {
        let mut stream = TcpStream::connect(self.addr).unwrap();
        let mut message = 16i32.to_be_bytes().to_vec();
        message.extend_from_slice(&80_877_102i32.to_be_bytes());
        message.extend_from_slice(&self.key);
        stream.write_all(&message).unwrap();
        // The server closes the connection once it has handled the request.
        let _ = stream.read_to_end(&mut Vec::new());
    }
}

pub fn parse(sql: &str) -> Message {
    (b'P', format!("\0{sql}\0\0\0").into_bytes())
}

/// Binds the unnamed statement to a portal, with text parameters.
pub fn bind(portal: &str, params: &[&str]) -> Message {
    let mut body = format!("{portal}\0\0\0\0").into_bytes();
    body.extend_from_slice(&(params.len() as i16).to_be_bytes());
    for param in params {
        body.extend_from_slice(&(param.len() as i32).to_be_bytes());
        body.extend_from_slice(param.as_bytes());
    }
    body.extend_from_slice(&[0, 0]);
    (b'B', body)
}

/// Executes a portal. A `limit` of zero means all rows.
pub fn execute(portal: &str, limit: i32) -> Message {
    let mut body = format!("{portal}\0").into_bytes();
    body.extend_from_slice(&limit.to_be_bytes());
    (b'E', body)
}

pub fn run_with(sql: &str, params: &[&str]) -> Vec<Message> {
    vec![parse(sql), bind("", params), execute("", 0)]
}

pub fn run(sql: &str) -> Vec<Message> {
    run_with(sql, &[])
}
