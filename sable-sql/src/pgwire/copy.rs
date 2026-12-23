//! The messages of `COPY`.

use std::io::{self, Read};
use std::time::Duration;

use super::{MAX_MESSAGE_LEN, read_cstr, read_i32, read_payload, write_msg};
use crate::copy::CopyIo;
use crate::error::{Result, SqlError};
use crate::transport::Conn;

/// How often the wait for a client's data is interrupted to look for a cancel request.
const POLL_INTERVAL: Duration = Duration::from_millis(200);

pub(super) struct WireCopy<'a> {
    pub conn: &'a mut Conn,
    /// Set when the connection cannot go on, because the client has left or a message could not
    /// be read to its end.
    pub broken: &'a mut bool,
}

impl WireCopy<'_> {
    fn write(&mut self, tag: u8, body: &[u8]) -> Result<()> {
        let written = write_msg(self.conn, tag, body);
        *self.broken |= written.is_err();
        Ok(written?)
    }

    fn start(&mut self, tag: u8, binary: bool, columns: usize) -> Result<()> {
        let mut body = vec![u8::from(binary)];
        body.extend_from_slice(&(columns as i16).to_be_bytes());
        for _ in 0..columns {
            body.extend_from_slice(&i16::from(binary).to_be_bytes());
        }
        self.write(tag, &body)
    }

    /// Reads a message, or returns `None` if there is none within [`POLL_INTERVAL`].
    fn read_message(&mut self) -> io::Result<Option<(u8, Vec<u8>)>> {
        if !self.conn.wait_readable(POLL_INTERVAL)? {
            return Ok(None);
        }
        let mut tag = [0u8; 1];
        self.conn.read_exact(&mut tag)?;
        let len = usize::try_from(read_i32(self.conn)?).unwrap_or(0);
        if !(4..=MAX_MESSAGE_LEN + 4).contains(&len) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("message is malformed or exceeds the limit of {MAX_MESSAGE_LEN} bytes"),
            ));
        }
        Ok(Some((tag[0], read_payload(self.conn, len - 4)?)))
    }
}

impl CopyIo for WireCopy<'_> {
    fn start_in(&mut self, binary: bool, columns: usize) -> Result<()> {
        self.start(b'G', binary, columns)
    }

    fn receive(&mut self, check: &dyn Fn() -> Result<()>) -> Result<Option<Vec<u8>>> {
        loop {
            check()?;
            let message = self.read_message();
            *self.broken |= message.is_err();
            let Some((tag, body)) = message? else {
                continue;
            };
            match tag {
                b'd' => return Ok(Some(body)),
                b'c' => return Ok(None),
                b'f' => {
                    return Err(SqlError::Other {
                        sqlstate: "57014",
                        msg: format!("COPY from stdin failed: {}", read_cstr(&body, 0).0),
                    });
                }
                // Clients may send these right after Execute, as in PostgreSQL.
                b'H' | b'S' => {}
                b'X' => {
                    *self.broken = true;
                    return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into());
                }
                _ => {
                    return Err(SqlError::Other {
                        sqlstate: "08P01",
                        msg: format!(
                            "unexpected message type '{}' during COPY from stdin",
                            tag.escape_ascii()
                        ),
                    });
                }
            }
        }
    }

    fn start_out(&mut self, binary: bool, columns: usize) -> Result<()> {
        self.start(b'H', binary, columns)
    }

    fn send(&mut self, data: &[u8]) -> Result<()> {
        self.write(b'd', data)
    }

    fn end_out(&mut self) -> Result<()> {
        self.write(b'c', &[])
    }
}
