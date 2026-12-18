use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use crate::db::{Database, Session};
use crate::error::{Result, SqlError};
use crate::exec::QueryResult;
use crate::sql::{Statement, parse_sql};
use crate::types::{SchemaColumn, Value};

const SSL_REQUEST_CODE: i32 = 80_877_103;
const CANCEL_REQUEST_CODE: i32 = 80_877_102;
const PROTOCOL_VERSION_3: i32 = 196_608;

/// Handle used to signal graceful shutdown of a running [`PgServer`].
#[derive(Clone)]
pub struct ShutdownHandle {
    shutdown: Arc<AtomicBool>,
}

impl ShutdownHandle {
    /// Signals the server accept loop to exit promptly.
    pub fn shutdown(&self) {
        self.shutdown.store(true, Ordering::SeqCst);
    }
}

/// Multi-threaded PostgreSQL v3.0 wire-protocol server built purely on `std::net`.
pub struct PgServer {
    db: Database,
    listener: TcpListener,
    local_addr: SocketAddr,
    shutdown: Arc<AtomicBool>,
}

impl PgServer {
    /// Binds a new [`PgServer`] on `addr` (use `127.0.0.1:0` for an ephemeral port).
    pub fn bind(addr: &str, db: Database) -> Result<Self> {
        let listener = TcpListener::bind(addr)?;
        let local_addr = listener.local_addr()?;
        listener.set_nonblocking(true)?;
        Ok(Self {
            db,
            listener,
            local_addr,
            shutdown: Arc::new(AtomicBool::new(false)),
        })
    }

    /// Returns the socket address the server is bound to.
    #[must_use]
    pub const fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Returns a [`ShutdownHandle`] that can stop [`PgServer::serve`] from another thread.
    #[must_use]
    pub fn shutdown_handle(&self) -> ShutdownHandle {
        ShutdownHandle {
            shutdown: Arc::clone(&self.shutdown),
        }
    }

    /// Runs the accept loop until [`ShutdownHandle::shutdown`] is invoked.
    pub fn serve(self) -> Result<()> {
        let mut workers = Vec::new();
        let mut next_pid = 1i32;
        while !self.shutdown.load(Ordering::SeqCst) {
            match self.listener.accept() {
                Ok((stream, _peer)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_nodelay(true);
                    let session = self.db.session();
                    let pid = next_pid;
                    next_pid = next_pid.wrapping_add(1);
                    workers.push(thread::spawn(move || {
                        let _ = handle_connection(stream, session, pid);
                    }));
                }
                Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(e) => return Err(SqlError::Io(e)),
            }
        }
        for w in workers {
            let _ = w.join();
        }
        Ok(())
    }
}

struct PreparedStmt {
    stmt: Option<Statement>,
}

struct Portal {
    stmt: Option<Statement>,
    params: Vec<Value>,
}

fn handle_connection(mut stream: TcpStream, mut session: Session, pid: i32) -> io::Result<()> {
    // 1. Startup / SSLRequest negotiation.
    let mut header = [0u8; 8];
    if stream.read_exact(&mut header).is_err() {
        return Ok(());
    }
    let mut len = i32::from_be_bytes([header[0], header[1], header[2], header[3]]);
    let mut code = i32::from_be_bytes([header[4], header[5], header[6], header[7]]);

    if code == SSL_REQUEST_CODE {
        stream.write_all(b"N")?;
        stream.flush()?;
        if stream.read_exact(&mut header).is_err() {
            return Ok(());
        }
        len = i32::from_be_bytes([header[0], header[1], header[2], header[3]]);
        code = i32::from_be_bytes([header[4], header[5], header[6], header[7]]);
    }

    if code == CANCEL_REQUEST_CODE {
        let rem = (len - 8).max(0) as usize;
        let mut sink = vec![0u8; rem];
        let _ = stream.read_exact(&mut sink);
        return Ok(());
    }

    if code != PROTOCOL_VERSION_3 {
        write_error(
            &mut stream,
            "0A000",
            &format!("unsupported protocol version {code}"),
        )?;
        stream.flush()?;
        return Ok(());
    }

    // Read remaining startup key/value parameters.
    let rem = (len - 8).max(0) as usize;
    let mut startup_buf = vec![0u8; rem];
    stream.read_exact(&mut startup_buf)?;

    // Send AuthenticationOk, ParameterStatus, BackendKeyData, ReadyForQuery.
    write_auth_ok(&mut stream)?;
    write_param_status(&mut stream, "server_version", "16.0 (sable-sql)")?;
    write_param_status(&mut stream, "client_encoding", "UTF8")?;
    write_param_status(&mut stream, "server_encoding", "UTF8")?;
    write_param_status(&mut stream, "DateStyle", "ISO, MDY")?;
    write_backend_key_data(&mut stream, pid, 12_345)?;
    write_ready_for_query(&mut stream, session.tx_status().as_pg_byte())?;
    stream.flush()?;

    // 2. Main frontend message loop.
    let mut prepared: HashMap<String, PreparedStmt> = HashMap::new();
    let mut portals: HashMap<String, Portal> = HashMap::new();
    let mut skip_until_sync = false;

    loop {
        let mut tag_buf = [0u8; 1];
        if stream.read_exact(&mut tag_buf).is_err() {
            break;
        }
        let msg_type = tag_buf[0];
        let msg_len = match read_i32(&mut stream) {
            Ok(l) => l,
            Err(_) => break,
        };
        if msg_len < 4 {
            break;
        }
        let mut payload = vec![0u8; (msg_len - 4) as usize];
        stream.read_exact(&mut payload)?;

        match msg_type {
            b'X' => break, // Terminate
            b'Q' => {
                // Simple Query
                let sql = read_cstr(&payload, 0).0;
                if sql.trim().is_empty() {
                    write_empty_query(&mut stream)?;
                } else {
                    match parse_sql(sql) {
                        Ok(stmts) => {
                            if stmts.is_empty() {
                                write_empty_query(&mut stream)?;
                            } else {
                                for stmt in &stmts {
                                    match session.execute_stmt(stmt, &[]) {
                                        Ok(res) => write_query_result(&mut stream, &res)?,
                                        Err(e) => {
                                            write_error(&mut stream, e.sqlstate(), &e.to_string())?;
                                            break;
                                        }
                                    }
                                }
                            }
                        }
                        Err(e) => {
                            write_error(&mut stream, e.sqlstate(), &e.to_string())?;
                        }
                    }
                }
                write_ready_for_query(&mut stream, session.tx_status().as_pg_byte())?;
                stream.flush()?;
            }
            b'P' => {
                if skip_until_sync {
                    continue;
                }
                let (name, pos) = read_cstr(&payload, 0);
                let (sql, _pos) = read_cstr(&payload, pos);
                let parsed = if sql.trim().is_empty() {
                    Ok(None)
                } else {
                    parse_sql(sql).map(|mut v| {
                        if v.len() == 1 {
                            v.pop()
                        } else {
                            None
                        }
                    })
                };
                match parsed {
                    Ok(stmt_opt) => {
                        prepared.insert(name.to_string(), PreparedStmt { stmt: stmt_opt });
                        write_msg(&mut stream, b'1', &[])?; // ParseComplete
                    }
                    Err(e) => {
                        write_error(&mut stream, e.sqlstate(), &e.to_string())?;
                        skip_until_sync = true;
                    }
                }
            }
            b'B' => {
                if skip_until_sync {
                    continue;
                }
                match parse_bind_message(&payload, &prepared) {
                    Ok((portal_name, portal)) => {
                        portals.insert(portal_name, portal);
                        write_msg(&mut stream, b'2', &[])?; // BindComplete
                    }
                    Err(e) => {
                        write_error(&mut stream, e.sqlstate(), &e.to_string())?;
                        skip_until_sync = true;
                    }
                }
            }
            b'D' => {
                if skip_until_sync {
                    continue;
                }
                let kind = payload.first().copied().unwrap_or(0);
                let (name, _) = read_cstr(&payload, 1);
                let stmt_opt = if kind == b'S' {
                    prepared.get(name).and_then(|p| p.stmt.as_ref())
                } else if kind == b'P' {
                    portals.get(name).and_then(|p| p.stmt.as_ref())
                } else {
                    None
                };
                if let Some(stmt) = stmt_opt {
                    match session.describe_stmt(stmt) {
                        Ok(Some(cols)) => write_row_description(&mut stream, &cols)?,
                        Ok(None) => write_msg(&mut stream, b'n', &[])?, // NoData
                        Err(e) => {
                            write_error(&mut stream, e.sqlstate(), &e.to_string())?;
                            skip_until_sync = true;
                        }
                    }
                } else {
                    write_msg(&mut stream, b'n', &[])?; // NoData
                }
            }
            b'E' => {
                if skip_until_sync {
                    continue;
                }
                let (portal_name, _) = read_cstr(&payload, 0);
                if let Some(portal) = portals.get(portal_name) {
                    if let Some(ref stmt) = portal.stmt {
                        match session.execute_stmt(stmt, &portal.params) {
                            Ok(res) => write_extended_result(&mut stream, &res)?,
                            Err(e) => {
                                write_error(&mut stream, e.sqlstate(), &e.to_string())?;
                                skip_until_sync = true;
                            }
                        }
                    } else {
                        write_empty_query(&mut stream)?;
                    }
                } else {
                    write_error(
                        &mut stream,
                        "34000",
                        &format!("portal \"{portal_name}\" does not exist"),
                    )?;
                    skip_until_sync = true;
                }
            }
            b'C' => {
                if skip_until_sync {
                    continue;
                }
                let kind = payload.first().copied().unwrap_or(0);
                let (name, _) = read_cstr(&payload, 1);
                if kind == b'S' {
                    prepared.remove(name);
                } else if kind == b'P' {
                    portals.remove(name);
                }
                write_msg(&mut stream, b'3', &[])?; // CloseComplete
            }
            b'H' => {
                stream.flush()?;
            }
            b'S' => {
                skip_until_sync = false;
                write_ready_for_query(&mut stream, session.tx_status().as_pg_byte())?;
                stream.flush()?;
            }
            _ => {
                write_error(
                    &mut stream,
                    "0A000",
                    &format!("unsupported message type '{}'", msg_type as char),
                )?;
                skip_until_sync = true;
            }
        }
    }

    Ok(())
}

fn parse_bind_message(
    payload: &[u8],
    prepared: &HashMap<String, PreparedStmt>,
) -> Result<(String, Portal)> {
    let (portal_name, mut pos) = read_cstr(payload, 0);
    let (stmt_name, next_pos) = read_cstr(payload, pos);
    pos = next_pos;

    let stmt = prepared
        .get(stmt_name)
        .ok_or_else(|| SqlError::Parse(format!("prepared statement \"{stmt_name}\" does not exist")))?
        .stmt
        .clone();

    let fmt_count = read_be_i16(payload, &mut pos)? as usize;
    pos = pos.saturating_add(fmt_count * 2);

    let param_count = read_be_i16(payload, &mut pos)? as usize;
    let mut params = Vec::with_capacity(param_count);
    for _ in 0..param_count {
        let len = read_be_i32(payload, &mut pos)?;
        if len < 0 {
            params.push(Value::Null);
        } else {
            let ulen = len as usize;
            let bytes = payload
                .get(pos..pos + ulen)
                .ok_or_else(|| SqlError::Parse("truncated Bind parameter".into()))?;
            pos += ulen;
            let s = String::from_utf8(bytes.to_vec())
                .map_err(|_| SqlError::InvalidValue("non-UTF-8 parameter".into()))?;
            // Infer integer or float literals so numeric comparisons work seamlessly without casts.
            let val = if let Ok(n) = s.parse::<i64>() {
                Value::Int64(n)
            } else if let Ok(f) = s.parse::<f64>() {
                Value::Float64(f)
            } else {
                Value::Text(s)
            };
            params.push(val);
        }
    }

    Ok((portal_name.to_string(), Portal { stmt, params }))
}

fn write_query_result(w: &mut impl Write, res: &QueryResult) -> io::Result<()> {
    match res {
        QueryResult::Rows { columns, rows } => {
            write_row_description(w, columns)?;
            for row in rows {
                write_data_row(w, row)?;
            }
            write_command_complete(w, &format!("SELECT {}", rows.len()))?;
        }
        QueryResult::Command { tag, .. } => {
            write_command_complete(w, tag)?;
        }
    }
    Ok(())
}

fn write_extended_result(w: &mut impl Write, res: &QueryResult) -> io::Result<()> {
    match res {
        QueryResult::Rows { rows, .. } => {
            for row in rows {
                write_data_row(w, row)?;
            }
            write_command_complete(w, &format!("SELECT {}", rows.len()))?;
        }
        QueryResult::Command { tag, .. } => {
            write_command_complete(w, tag)?;
        }
    }
    Ok(())
}

fn write_auth_ok(w: &mut impl Write) -> io::Result<()> {
    write_msg(w, b'R', &0i32.to_be_bytes())
}

fn write_param_status(w: &mut impl Write, key: &str, val: &str) -> io::Result<()> {
    let mut body = Vec::new();
    body.extend_from_slice(key.as_bytes());
    body.push(0);
    body.extend_from_slice(val.as_bytes());
    body.push(0);
    write_msg(w, b'S', &body)
}

fn write_backend_key_data(w: &mut impl Write, pid: i32, secret: i32) -> io::Result<()> {
    let mut body = Vec::with_capacity(8);
    body.extend_from_slice(&pid.to_be_bytes());
    body.extend_from_slice(&secret.to_be_bytes());
    write_msg(w, b'K', &body)
}

fn write_ready_for_query(w: &mut impl Write, status: u8) -> io::Result<()> {
    write_msg(w, b'Z', &[status])
}

fn write_empty_query(w: &mut impl Write) -> io::Result<()> {
    write_msg(w, b'I', &[])
}

fn write_command_complete(w: &mut impl Write, tag: &str) -> io::Result<()> {
    let mut body = Vec::with_capacity(tag.len() + 1);
    body.extend_from_slice(tag.as_bytes());
    body.push(0);
    write_msg(w, b'C', &body)
}

fn write_row_description(w: &mut impl Write, columns: &[SchemaColumn]) -> io::Result<()> {
    let mut body = Vec::new();
    body.extend_from_slice(&(columns.len() as i16).to_be_bytes());
    for col in columns {
        body.extend_from_slice(col.name.as_bytes());
        body.push(0);
        body.extend_from_slice(&0i32.to_be_bytes()); // table OID
        body.extend_from_slice(&0i16.to_be_bytes()); // attnum
        body.extend_from_slice(&col.data_type.pg_oid().to_be_bytes());
        body.extend_from_slice(&col.data_type.pg_type_len().to_be_bytes());
        body.extend_from_slice(&(-1i32).to_be_bytes()); // typmod
        body.extend_from_slice(&0i16.to_be_bytes()); // text format
    }
    write_msg(w, b'T', &body)
}

fn write_data_row(w: &mut impl Write, row: &[Value]) -> io::Result<()> {
    let mut body = Vec::new();
    body.extend_from_slice(&(row.len() as i16).to_be_bytes());
    for val in row {
        match val.to_pg_text() {
            Some(text) => {
                let bytes = text.as_bytes();
                body.extend_from_slice(&(bytes.len() as i32).to_be_bytes());
                body.extend_from_slice(bytes);
            }
            None => {
                body.extend_from_slice(&(-1i32).to_be_bytes());
            }
        }
    }
    write_msg(w, b'D', &body)
}

fn write_error(w: &mut impl Write, sqlstate: &str, msg: &str) -> io::Result<()> {
    let mut body = Vec::new();
    body.push(b'S');
    body.extend_from_slice(b"ERROR\0");
    body.push(b'C');
    body.extend_from_slice(sqlstate.as_bytes());
    body.push(0);
    body.push(b'M');
    body.extend_from_slice(msg.as_bytes());
    body.push(0);
    body.push(0);
    write_msg(w, b'E', &body)
}

fn write_msg(w: &mut impl Write, tag: u8, body: &[u8]) -> io::Result<()> {
    let len = (body.len() + 4) as i32;
    w.write_all(&[tag])?;
    w.write_all(&len.to_be_bytes())?;
    w.write_all(body)
}

fn read_i32(r: &mut impl Read) -> io::Result<i32> {
    let mut buf = [0u8; 4];
    r.read_exact(&mut buf)?;
    Ok(i32::from_be_bytes(buf))
}

fn read_cstr(buf: &[u8], start: usize) -> (&str, usize) {
    let slice = buf.get(start..).unwrap_or(&[]);
    let end = slice
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(slice.len());
    let text = std::str::from_utf8(slice.get(..end).unwrap_or(&[])).unwrap_or("");
    (text, (start + end + 1).min(buf.len()))
}

fn read_be_i16(buf: &[u8], pos: &mut usize) -> Result<i16> {
    let slice = buf
        .get(*pos..*pos + 2)
        .ok_or_else(|| SqlError::Parse("unexpected EOF reading i16".into()))?;
    *pos += 2;
    let arr: [u8; 2] = slice
        .try_into()
        .map_err(|_| SqlError::Parse("invalid i16 slice".into()))?;
    Ok(i16::from_be_bytes(arr))
}

fn read_be_i32(buf: &[u8], pos: &mut usize) -> Result<i32> {
    let slice = buf
        .get(*pos..*pos + 4)
        .ok_or_else(|| SqlError::Parse("unexpected EOF reading i32".into()))?;
    *pos += 4;
    let arr: [u8; 4] = slice
        .try_into()
        .map_err(|_| SqlError::Parse("invalid i32 slice".into()))?;
    Ok(i32::from_be_bytes(arr))
}

