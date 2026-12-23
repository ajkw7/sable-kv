//! Client connections: plain TCP or TLS, with a time limit until the client has logged in.

use std::fmt;
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::{ServerConfig, ServerConnection, StreamOwned};

use crate::error::{Result, SqlError};

/// Output is sent once this much has gathered, or before waiting for the client.
const OUT_BUFFER_LEN: usize = 16 * 1024;

/// Certificate and key with which a [`PgServer`](crate::PgServer) offers TLS.
#[derive(Clone)]
pub struct TlsConfig(Arc<ServerConfig>);

impl fmt::Debug for TlsConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("TlsConfig")
    }
}

impl TlsConfig {
    /// Reads a PEM certificate chain (the server's own certificate first) and its private key.
    pub fn from_pem_files(cert: impl AsRef<Path>, key: impl AsRef<Path>) -> Result<Self> {
        Self::from_pem(&std::fs::read(cert)?, &std::fs::read(key)?)
    }

    /// Like [`TlsConfig::from_pem_files`], with the contents of the files.
    pub fn from_pem(cert: &[u8], key: &[u8]) -> Result<Self> {
        let invalid =
            |what: &str, e: &dyn fmt::Display| SqlError::InvalidValue(format!("TLS {what}: {e}"));
        let certs = CertificateDer::pem_slice_iter(cert)
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| invalid("certificate", &e))?;
        let key = PrivateKeyDer::from_pem_slice(key).map_err(|e| invalid("private key", &e))?;
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let config = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .and_then(|b| b.with_no_client_auth().with_single_cert(certs, key))
            .map_err(|e| invalid("configuration", &e))?;
        Ok(Self(Arc::new(config)))
    }
}

/// A TCP socket whose reads and writes fail once `deadline` has passed.
struct Socket {
    tcp: TcpStream,
    deadline: Option<Instant>,
}

impl Socket {
    fn time_left(&self) -> io::Result<Option<Duration>> {
        let Some(deadline) = self.deadline else {
            return Ok(None);
        };
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        Ok(Some(left))
    }
}

impl Socket {
    /// Waits until there is something to read, or the connection has ended.
    fn wait_readable(&self, time_limit: Duration) -> io::Result<bool> {
        self.tcp.set_read_timeout(Some(time_limit))?;
        let peeked = self.tcp.peek(&mut [0]);
        self.tcp.set_read_timeout(None)?;
        match peeked {
            Ok(_) => Ok(true),
            Err(e) => match e.kind() {
                io::ErrorKind::WouldBlock
                | io::ErrorKind::TimedOut
                | io::ErrorKind::Interrupted => Ok(false),
                _ => Err(e),
            },
        }
    }
}

impl Read for Socket {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if let Some(left) = self.time_left()? {
            self.tcp.set_read_timeout(Some(left))?;
        }
        self.tcp.read(buf)
    }
}

impl Write for Socket {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if let Some(left) = self.time_left()? {
            self.tcp.set_write_timeout(Some(left))?;
        }
        self.tcp.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.tcp.flush()
    }
}

enum Stream {
    Plain(Socket),
    Tls(Box<StreamOwned<ServerConnection, Socket>>),
}

/// Buffered connection to one client.
pub(crate) struct Conn {
    stream: Stream,
    out: Vec<u8>,
}

impl Conn {
    pub(crate) fn new(tcp: TcpStream, time_limit: Duration) -> Self {
        Self {
            stream: Stream::Plain(Socket {
                tcp,
                deadline: Some(Instant::now() + time_limit),
            }),
            out: Vec::new(),
        }
    }

    pub(crate) const fn is_tls(&self) -> bool {
        matches!(self.stream, Stream::Tls(_))
    }

    /// Starts TLS. The handshake runs with the first read.
    ///
    /// Nothing that the client sent early can be taken for encrypted data, because this side
    /// never reads ahead of the message it is working on.
    pub(crate) fn start_tls(self, config: &TlsConfig) -> io::Result<Self> {
        let Stream::Plain(socket) = self.stream else {
            return Err(io::ErrorKind::InvalidInput.into());
        };
        let session = ServerConnection::new(Arc::clone(&config.0)).map_err(io::Error::other)?;
        Ok(Self {
            stream: Stream::Tls(Box::new(StreamOwned::new(session, socket))),
            out: self.out,
        })
    }

    /// Lifts the time limit of [`Conn::new`].
    pub(crate) fn clear_time_limit(&mut self) -> io::Result<()> {
        let socket = match &mut self.stream {
            Stream::Plain(socket) => socket,
            Stream::Tls(tls) => &mut tls.sock,
        };
        socket.deadline = None;
        socket.tcp.set_read_timeout(None)?;
        socket.tcp.set_write_timeout(None)
    }

    /// Sends what is left and waits until the client has sent something or has left. Returns
    /// `false` if neither happens within `time_limit`. For use after the login only.
    pub(crate) fn wait_readable(&mut self, time_limit: Duration) -> io::Result<bool> {
        if !self.out.is_empty() {
            self.flush()?;
        }
        match &mut self.stream {
            Stream::Plain(socket) => socket.wait_readable(time_limit),
            Stream::Tls(tls) => {
                // What has been decrypted already can no longer be seen on the socket.
                let state = tls.conn.process_new_packets().map_err(io::Error::other)?;
                Ok(state.plaintext_bytes_to_read() > 0 || tls.sock.wait_readable(time_limit)?)
            }
        }
    }

    /// Sends what is left and ends the connection.
    pub(crate) fn close(mut self) {
        if self.flush().is_ok()
            && let Stream::Tls(tls) = &mut self.stream
        {
            tls.conn.send_close_notify();
            let _ = tls.flush();
        }
    }

    fn send_buffered(&mut self) -> io::Result<()> {
        // Taken out first, so that a failed write is not repeated.
        let out = std::mem::take(&mut self.out);
        match &mut self.stream {
            Stream::Plain(socket) => socket.write_all(&out),
            Stream::Tls(tls) => tls.write_all(&out),
        }
    }
}

impl Read for Conn {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if !self.out.is_empty() {
            self.flush()?;
        }
        match &mut self.stream {
            Stream::Plain(socket) => socket.read(buf),
            Stream::Tls(tls) => tls.read(buf),
        }
    }
}

impl Write for Conn {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.out.extend_from_slice(buf);
        if self.out.len() >= OUT_BUFFER_LEN {
            self.send_buffered()?;
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.send_buffered()?;
        match &mut self.stream {
            Stream::Plain(socket) => socket.flush(),
            Stream::Tls(tls) => tls.flush(),
        }
    }
}
