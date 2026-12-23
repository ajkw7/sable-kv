mod copy;
mod portal;

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use subtle::ConstantTimeEq;

use self::copy::WireCopy;
use self::portal::{
    Portal, PortalRun, Portals, already_exists, describe_columns, end_portals_after,
    execute_on_portals,
};
use crate::array::{self, ArrayValue};
use crate::auth::{MECHANISM, ScramError, ScramExchange, Users, random_bytes};
use crate::cancel::CancelHandle;
use crate::datetime::{Interval, date_from_days, time_from_micros, timestamp_from_micros};
use crate::db::{Database, Session, TxStatus};
use crate::error::{Result, SqlError};
use crate::exec::{QueryResult, REPORTED_SETTINGS, is_utc_setting};
use crate::sql::ast::CursorMove;
use crate::sql::parser::default_mode;
use crate::sql::{Statement, parse_sql};
use crate::transport::{Conn, TlsConfig};
use crate::types::{DataType, SchemaColumn, Value};

const SSL_REQUEST_CODE: i32 = 80_877_103;
const GSSENC_REQUEST_CODE: i32 = 80_877_104;
const CANCEL_REQUEST_CODE: i32 = 80_877_102;
const PROTOCOL_VERSION_3: i32 = 196_608;

/// Largest startup packet accepted, as in PostgreSQL.
const MAX_STARTUP_LEN: usize = 10_000;
/// How long a client may take to log in, as in PostgreSQL.
const LOGIN_TIMEOUT: Duration = Duration::from_secs(60);
/// Largest message accepted after startup.
const MAX_MESSAGE_LEN: usize = 64 * 1024 * 1024;

/// Default connection limit, as in PostgreSQL.
pub const DEFAULT_MAX_CONNECTIONS: usize = 100;
/// Connections over the limit that may wait for their error at the same time. Any more are
/// closed without one, so that refusing clients cannot use up threads either.
const MAX_REFUSALS: usize = 16;
/// How long a refused client may take to send its startup packet or to read the error.
const REFUSAL_TIMEOUT: Duration = Duration::from_secs(5);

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

/// Multi-threaded PostgreSQL v3.0 wire-protocol server.
///
/// Without [`PgServer::with_users`], everyone who can reach it has full access, so it then only
/// serves loopback addresses unless [`PgServer::allow_unauthenticated`] is called.
pub struct PgServer {
    db: Database,
    listener: TcpListener,
    local_addr: SocketAddr,
    shutdown: Arc<AtomicBool>,
    max_connections: usize,
    allow_unauthenticated: bool,
    access: Access,
}

/// How clients get in, and the running sessions that they may cancel.
#[derive(Default)]
struct Access {
    users: Option<Users>,
    tls: Option<TlsConfig>,
    require_tls: bool,
    cancel_keys: Mutex<HashMap<i32, (CancelSecret, CancelHandle)>>,
}

type CancelSecret = [u8; 4];

impl Access {
    /// Cancels the statement of session `pid`, if `secret` is the one that it was given.
    fn cancel(&self, pid: i32, secret: CancelSecret) {
        let keys = self
            .cancel_keys
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some((expected, handle)) = keys.get(&pid)
            && bool::from(expected.ct_eq(&secret))
        {
            handle.cancel();
        }
    }
}

/// Lets a session be cancelled until dropped.
struct CancelRegistration<'a> {
    access: &'a Access,
    pid: i32,
}

impl<'a> CancelRegistration<'a> {
    fn new(access: &'a Access, pid: i32, secret: CancelSecret, handle: CancelHandle) -> Self {
        access
            .cancel_keys
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(pid, (secret, handle));
        Self { access, pid }
    }
}

impl Drop for CancelRegistration<'_> {
    fn drop(&mut self) {
        self.access
            .cancel_keys
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.pid);
    }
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
            max_connections: DEFAULT_MAX_CONNECTIONS,
            allow_unauthenticated: false,
            access: Access::default(),
        })
    }

    /// Sets how many connections are served at the same time (default:
    /// [`DEFAULT_MAX_CONNECTIONS`]). Further clients get the error `53300`.
    #[must_use]
    pub const fn with_max_connections(mut self, max_connections: usize) -> Self {
        self.max_connections = max_connections;
        self
    }

    /// Lets in only `users`, who prove their password with SCRAM-SHA-256.
    #[must_use]
    pub fn with_users(mut self, users: Users) -> Self {
        self.access.users = Some(users);
        self
    }

    /// Offers TLS to clients that ask for it.
    #[must_use]
    pub fn with_tls(mut self, tls: TlsConfig) -> Self {
        self.access.tls = Some(tls);
        self
    }

    /// Refuses clients that do not use TLS. Needs [`PgServer::with_tls`].
    #[must_use]
    pub const fn require_tls(mut self) -> Self {
        self.access.require_tls = true;
        self
    }

    /// Accepts that anyone who can reach a non-loopback address has full access.
    #[must_use]
    pub const fn allow_unauthenticated(mut self) -> Self {
        self.allow_unauthenticated = true;
        self
    }

    /// Returns the error with which [`PgServer::serve`] would refuse the configuration.
    pub fn check_config(&self) -> Result<()> {
        let refuse = |msg: String| {
            Err(SqlError::Io(io::Error::new(
                io::ErrorKind::PermissionDenied,
                msg,
            )))
        };
        if self.access.users.is_none()
            && !self.allow_unauthenticated
            && !self.local_addr.ip().is_loopback()
        {
            return refuse(format!(
                "refusing to listen on {}, which other machines can reach, without users",
                self.local_addr
            ));
        }
        if self.access.require_tls && self.access.tls.is_none() {
            return refuse("TLS is required, but there is no certificate".into());
        }
        Ok(())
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
    ///
    /// Fails at once if [`PgServer::check_config`] does.
    pub fn serve(self) -> Result<()> {
        self.check_config()?;
        let access = Arc::new(self.access);
        let mut workers: Vec<JoinHandle<()>> = Vec::new();
        let mut refusals: Vec<JoinHandle<()>> = Vec::new();
        let mut next_pid = 1i32;
        while !self.shutdown.load(Ordering::SeqCst) {
            match self.listener.accept() {
                Ok((stream, _peer)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_nodelay(true);
                    workers.retain(|w| !w.is_finished());
                    refusals.retain(|w| !w.is_finished());
                    let access = Arc::clone(&access);
                    if workers.len() >= self.max_connections {
                        if refusals.len() < MAX_REFUSALS
                            && let Ok(refusal) = thread::Builder::new().spawn(move || {
                                refuse_connection(stream, &access);
                            })
                        {
                            refusals.push(refusal);
                        }
                        continue;
                    }
                    let session = self.db.session();
                    let pid = next_pid;
                    next_pid = next_pid.wrapping_add(1);
                    // Without a thread to serve it, the connection is dropped.
                    if let Ok(worker) = thread::Builder::new().spawn(move || {
                        handle_connection(stream, session, pid, &access);
                    }) {
                        workers.push(worker);
                    }
                }
                Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(ref e) if is_transient_accept_error(e) => {
                    thread::sleep(Duration::from_millis(50));
                }
                Err(e) => return Err(SqlError::Io(e)),
            }
        }
        for w in workers.into_iter().chain(refusals) {
            let _ = w.join();
        }
        Ok(())
    }
}

/// Returns `true` for accept errors caused by one client or by a temporary lack of
/// resources, after which the listener still works.
fn is_transient_accept_error(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::Interrupted
            | io::ErrorKind::TimedOut
            | io::ErrorKind::OutOfMemory
            | io::ErrorKind::NetworkDown
            | io::ErrorKind::NetworkUnreachable
            | io::ErrorKind::HostUnreachable
    ) || e.raw_os_error().is_some_and(|code| {
        if cfg!(windows) {
            matches!(code, 10_024 | 10_055) // WSAEMFILE, WSAENOBUFS
        } else {
            matches!(code, 23 | 24 | 55 | 105) // ENFILE, EMFILE, ENOBUFS (BSD, Linux)
        }
    })
}

struct PreparedStmt {
    stmt: Option<Statement>,
    /// Type OID of each parameter, as declared in `Parse` or else inferred.
    param_oids: Vec<i32>,
    param_types: Vec<DataType>,
}

impl PreparedStmt {
    /// Stand-ins with the right types, to describe the statement before `Bind`.
    fn sample_params(&self) -> Vec<Value> {
        self.param_types
            .iter()
            .map(|ty| match ty {
                DataType::Boolean => Value::Boolean(false),
                DataType::Int64 => Value::Int64(0),
                DataType::Float64 => Value::Float64(0.0),
                // Not an empty text, which could not be read as the type of what it is
                // compared with. NULL is described as text too.
                DataType::Text
                | DataType::Null
                | DataType::Name
                | DataType::Json
                | DataType::Char
                | DataType::Int2Vector
                | DataType::Reg(_) => Value::Null,
                DataType::Oid => Value::Int64(0),
                DataType::Array(element) => {
                    ArrayValue::new(**element, Vec::new()).map_or(Value::Null, Value::Array)
                }
                DataType::Date => Value::Date(0),
                DataType::Time => Value::Time(0),
                DataType::Timestamp => Value::Timestamp(0),
                DataType::TimestampTz => Value::TimestampTz(0),
                DataType::Interval => Value::Interval(Interval::default()),
            })
            .collect()
    }
}

/// What is left of a portal that has been executed.
/// An error to report to the client.
pub(crate) struct WireError {
    sqlstate: &'static str,
    message: String,
}

impl WireError {
    fn new(sqlstate: &'static str, message: impl Into<String>) -> Self {
        Self {
            sqlstate,
            message: message.into(),
        }
    }

    fn write(&self, w: &mut impl Write) -> io::Result<()> {
        write_error(w, self.sqlstate, &self.message)
    }
}

impl From<SqlError> for WireError {
    fn from(e: SqlError) -> Self {
        Self::new(e.sqlstate(), e.to_string())
    }
}

impl From<WireError> for SqlError {
    fn from(e: WireError) -> Self {
        Self::Other {
            sqlstate: e.sqlstate,
            msg: e.message,
        }
    }
}

pub(crate) type WireResult<T> = std::result::Result<T, WireError>;

/// Tells a client over the connection limit why it is not served.
fn refuse_connection(stream: TcpStream, access: &Access) {
    let conn = Conn::new(stream, REFUSAL_TIMEOUT);
    if let Ok(Some((mut conn, _))) = read_startup(conn, access) {
        let _ = write_error(&mut conn, "53300", "sorry, too many clients already");
        conn.close();
    }
}

fn handle_connection(stream: TcpStream, session: Session, pid: i32, access: &Access) {
    let conn = Conn::new(stream, LOGIN_TIMEOUT);
    if let Ok(Some((mut conn, startup))) = read_startup(conn, access) {
        let _ = serve_client(&mut conn, session, pid, &startup, access);
        conn.close();
    }
}

/// Handles the startup packet and any request for encryption before it, and returns what
/// it asks for. Returns `None` if the connection is over, because the client left, was refused
/// or only wanted to cancel.
fn read_startup(mut conn: Conn, access: &Access) -> io::Result<Option<(Conn, Startup)>> {
    let refuse = |mut conn: Conn, sqlstate: &str, msg: &str| {
        write_error(&mut conn, sqlstate, msg)?;
        conn.close();
        Ok(None)
    };
    let mut asked_gssenc = false;
    let mut asked_ssl = false;
    let (len, code) = loop {
        let mut header = [0u8; 8];
        if conn.read_exact(&mut header).is_err() {
            return Ok(None);
        }
        let [l0, l1, l2, l3, c0, c1, c2, c3] = header;
        let len = i32::from_be_bytes([l0, l1, l2, l3]);
        match i32::from_be_bytes([c0, c1, c2, c3]) {
            SSL_REQUEST_CODE if !asked_ssl => {
                asked_ssl = true;
                conn.write_all(if access.tls.is_some() { b"S" } else { b"N" })?;
                conn.flush()?;
                if let Some(tls) = &access.tls {
                    conn = conn.start_tls(tls)?;
                }
            }
            GSSENC_REQUEST_CODE if !asked_gssenc => {
                asked_gssenc = true;
                conn.write_all(b"N")?;
                conn.flush()?;
            }
            code => break (len, code),
        }
    };

    if code == CANCEL_REQUEST_CODE {
        // Clients may send this without TLS even where it is required, as in PostgreSQL.
        let pid = read_i32(&mut conn)?;
        let mut secret = CancelSecret::default();
        conn.read_exact(&mut secret)?;
        access.cancel(pid, secret);
        return Ok(None);
    }

    if code != PROTOCOL_VERSION_3 {
        return refuse(
            conn,
            "0A000",
            &format!("unsupported protocol version {code}"),
        );
    }

    // Read remaining startup key/value parameters.
    let rem = (len - 8).max(0) as usize;
    if rem > MAX_STARTUP_LEN {
        return refuse(conn, "08P01", "startup packet is too large");
    }
    let params = read_payload(&mut conn, rem)?;
    if access.require_tls && !conn.is_tls() {
        return refuse(conn, "28000", "this server only accepts TLS connections");
    }

    let mut user = None;
    let mut settings = Vec::new();
    let mut pos = 0;
    while pos < params.len() {
        let (key, value_pos) = read_cstr(&params, pos);
        let (value, next) = read_cstr(&params, value_pos);
        if key.is_empty() {
            break;
        }
        if key == "user" {
            user = Some(value.to_string());
        } else if key == "options" {
            // Settings with a parameter of their own come later and win.
            settings.splice(0..0, settings_in_options(value));
        } else {
            settings.push((key.to_string(), value.to_string()));
        }
        pos = next;
    }
    Ok(Some((conn, Startup { user, settings })))
}

/// What the server uses of the startup packet.
struct Startup {
    user: Option<String>,
    /// Names and values of all other parameters, including ones that are no settings.
    settings: Vec<(String, String)>,
}

impl Startup {
    /// The time zone that the client asks for, unless it is UTC.
    fn unsupported_zone(&self) -> Option<&str> {
        let is_zone = |name: &str| name.eq_ignore_ascii_case("timezone");
        let zone = self.settings.iter().rfind(|(name, _)| is_zone(name));
        zone.map(|(_, value)| value.as_str())
            .filter(|zone| !is_utc_setting(zone))
    }

    /// Applies the default transaction modes and the `work_mem` that the client asks for.
    fn set_defaults(&self, session: &mut Session) -> Result<()> {
        for (name, value) in &self.settings {
            if let Some(Statement::SetDefaults {
                isolation,
                read_only,
                work_mem,
            }) = default_mode(name, value)?
            {
                session.set_initial_defaults(isolation, read_only, work_mem);
            }
        }
        Ok(())
    }
}

/// Finds the settings in options such as `-c TimeZone=Europe/Paris --geqo=off`. A backslash
/// keeps the character after it, such as a space, in the value.
fn settings_in_options(options: &str) -> Vec<(String, String)> {
    let mut words = vec![String::new()];
    let mut chars = options.chars();
    while let Some(c) = chars.next() {
        if c.is_whitespace() {
            words.push(String::new());
        } else if let Some(word) = words.last_mut() {
            word.extend(if c == '\\' { chars.next() } else { Some(c) });
        }
    }
    let setting = |word: &String| {
        let word = word.trim_start_matches("--").trim_start_matches("-c");
        let (name, value) = word.split_once('=')?;
        Some((name.to_string(), value.to_string()))
    };
    words.iter().filter_map(setting).collect()
}

/// Has the client prove that it is `user`. Returns `false` after telling it why it failed.
fn authenticate(stream: &mut Conn, users: &Users, user: Option<&str>) -> io::Result<bool> {
    let Some(user) = user.filter(|u| !u.is_empty()) else {
        write_error(stream, "28000", "no user name in the startup packet")?;
        return Ok(false);
    };
    let outcome = scram_login(stream, users, user)?;
    let (sqlstate, msg) = match outcome {
        Ok(()) => return Ok(true),
        Err(ScramError::Denied) => (
            "28P01",
            format!("password authentication failed for user \"{user}\""),
        ),
        Err(ScramError::Protocol(msg)) => ("08P01", msg.into()),
        Err(ScramError::Internal) => ("XX000", "authentication failed on the server".into()),
    };
    write_error(stream, sqlstate, &msg)?;
    Ok(false)
}

fn scram_login(
    stream: &mut Conn,
    users: &Users,
    user: &str,
) -> io::Result<std::result::Result<(), ScramError>> {
    const AUTH_SASL: i32 = 10;
    const AUTH_SASL_CONTINUE: i32 = 11;
    const AUTH_SASL_FINAL: i32 = 12;
    const MALFORMED: ScramError = ScramError::Protocol("malformed SASL message");

    write_auth(stream, AUTH_SASL, format!("{MECHANISM}\0\0").as_bytes())?;
    let Some(payload) = read_password_message(stream)? else {
        return Ok(Err(MALFORMED));
    };
    let (mechanism, mut pos) = read_cstr(&payload, 0);
    if mechanism != MECHANISM {
        return Ok(Err(ScramError::Protocol(
            "the client chose a SASL mechanism that was not offered",
        )));
    }
    let len = read_be_i32(&payload, &mut pos).ok();
    let message = payload.get(pos..).unwrap_or_default();
    let Some(first) = std::str::from_utf8(message)
        .ok()
        .filter(|m| len == i32::try_from(m.len()).ok())
    else {
        return Ok(Err(MALFORMED));
    };
    let (exchange, reply) = match ScramExchange::start(users, user, first) {
        Ok(started) => started,
        Err(e) => return Ok(Err(e)),
    };
    write_auth(stream, AUTH_SASL_CONTINUE, reply.as_bytes())?;

    let payload = read_password_message(stream)?;
    let Some(last) = payload.as_deref().and_then(|p| std::str::from_utf8(p).ok()) else {
        return Ok(Err(MALFORMED));
    };
    Ok(match exchange.finish(last) {
        Ok(reply) => {
            write_auth(stream, AUTH_SASL_FINAL, reply.as_bytes())?;
            Ok(())
        }
        Err(e) => Err(e),
    })
}

/// Reads a message of the login. Returns `None` if it is another one or too long.
fn read_password_message(stream: &mut Conn) -> io::Result<Option<Vec<u8>>> {
    let mut tag = [0u8; 1];
    stream.read_exact(&mut tag)?;
    let len = usize::try_from(read_i32(stream)?).unwrap_or(0);
    if tag != *b"p" || !(4..=MAX_STARTUP_LEN).contains(&len) {
        return Ok(None);
    }
    read_payload(stream, len - 4).map(Some)
}

fn serve_client(
    stream: &mut Conn,
    mut session: Session,
    pid: i32,
    startup: &Startup,
    access: &Access,
) -> io::Result<()> {
    // 1. Login.
    if let Some(users) = &access.users
        && !authenticate(stream, users, startup.user.as_deref())?
    {
        return Ok(());
    }
    stream.clear_time_limit()?;
    if let Err(e) = startup.set_defaults(&mut session) {
        write_error(stream, e.sqlstate(), &e.to_string())?;
        return stream.flush();
    }
    let secret: CancelSecret = random_bytes().map_err(io::Error::other)?;
    let _registration = CancelRegistration::new(access, pid, secret, session.cancel_handle());

    // Send AuthenticationOk, ParameterStatus, BackendKeyData, ReadyForQuery.
    write_auth(stream, 0, &[])?;
    for (name, value) in REPORTED_SETTINGS {
        write_param_status(stream, name, value)?;
    }
    if let Some(zone) = startup.unsupported_zone() {
        let msg = format!("time zone \"{zone}\" is not supported, this session uses UTC");
        write_report(stream, b'N', "WARNING", "01000", &msg)?;
    }
    write_backend_key_data(stream, pid, secret)?;
    write_ready_for_query(stream, session.tx_status().as_pg_byte())?;
    stream.flush()?;

    // 2. Main frontend message loop.
    let mut prepared: HashMap<String, PreparedStmt> = HashMap::new();
    let mut portals = Portals::new();
    let mut skip_until_sync = false;
    let mut broken = false;
    // The success of the last statement, while its changes are not committed. It is sent before
    // the next message is handled, unless that is `Sync` and the commit fails: the error then
    // takes its place. An error for `Sync` itself is right too, but psycopg 3 does not get out
    // of its pipeline after one. Nobody waits for this, since only `Flush` and `Sync` entitle a
    // client to an answer.
    let mut completion: Option<String> = None;

    loop {
        let mut tag_buf = [0u8; 1];
        if stream.read_exact(&mut tag_buf).is_err() {
            break;
        }
        let msg_type = tag_buf[0];
        let msg_len = match read_i32(stream) {
            Ok(l) => l,
            Err(_) => break,
        };
        if msg_len < 4 {
            break;
        }
        let payload_len = (msg_len - 4) as usize;
        if payload_len > MAX_MESSAGE_LEN {
            write_error(
                stream,
                "54000",
                &format!("message exceeds the limit of {MAX_MESSAGE_LEN} bytes"),
            )?;
            return stream.flush();
        }
        let payload = read_payload(stream, payload_len)?;
        if skip_until_sync && !matches!(msg_type, b'S' | b'X') {
            continue;
        }
        if msg_type != b'S' {
            write_completion(stream, completion.take())?;
        }

        match msg_type {
            b'X' => break, // Terminate
            b'Q' => {
                // Simple Query. A cancel request may hit any of its statements.
                let cancel = session.cancel_handle();
                let _running = cancel.start();
                let sql = read_cstr(&payload, 0).0;
                if sql.trim().is_empty() {
                    write_empty_query(stream)?;
                } else {
                    match parse_sql(sql) {
                        Ok(stmts) => {
                            if stmts.is_empty() {
                                write_empty_query(stream)?;
                            } else {
                                for (i, stmt) in stmts.iter().enumerate() {
                                    let is_last = i + 1 == stmts.len();
                                    // Checked first, since the last statement is committed at once.
                                    if let Statement::Deallocate(Some(name)) = stmt
                                        && let Err(e) = find_statement(&prepared, name)
                                    {
                                        session.abort_batch();
                                        e.write(stream)?;
                                        break;
                                    }
                                    if let Some(result) =
                                        execute_on_portals(stmt, &mut portals, None, &mut session)
                                    {
                                        // The last statement is committed before its success is
                                        // reported.
                                        let result = result.and_then(|res| {
                                            if is_last {
                                                session.end_pipeline()?;
                                            }
                                            Ok(res)
                                        });
                                        match result {
                                            Ok(res) => {
                                                write_query_result(stream, &res)?;
                                                continue;
                                            }
                                            Err(e) => {
                                                fail_pipeline(stream, &mut session, &e)?;
                                                break;
                                            }
                                        }
                                    }
                                    let mut io = WireCopy {
                                        conn: stream,
                                        broken: &mut broken,
                                    };
                                    match session.execute_in_batch(stmt, is_last, &mut io) {
                                        Ok(res) => {
                                            if let Err(e) = deallocate(stmt, &mut prepared) {
                                                e.write(stream)?;
                                                break;
                                            }
                                            end_portals_after(stmt, &mut portals, &session);
                                            write_query_result(stream, &res)?;
                                        }
                                        Err(e) => {
                                            write_error(stream, e.sqlstate(), &e.to_string())?;
                                            break;
                                        }
                                    }
                                }
                            }
                        }
                        Err(e) => {
                            session.abort_batch();
                            write_error(stream, e.sqlstate(), &e.to_string())?;
                        }
                    }
                }
                if broken {
                    return stream.flush();
                }
                // An empty query ends a pipeline before it too.
                if let Err(e) = session.end_pipeline() {
                    WireError::from(e).write(stream)?;
                }
                end_portals(&mut portals, &session);
                write_ready_for_query(stream, session.tx_status().as_pg_byte())?;
                stream.flush()?;
            }
            b'P' => {
                match parse_parse_message(&payload, &mut session) {
                    Ok((name, stmt)) => {
                        prepared.insert(name, stmt);
                        write_msg(stream, b'1', &[])?; // ParseComplete
                    }
                    Err(e) => {
                        fail_pipeline(stream, &mut session, &e)?;
                        skip_until_sync = true;
                    }
                }
            }
            b'B' => {
                match parse_bind_message(&payload, &prepared, &portals, &mut session) {
                    Ok((portal_name, portal)) => {
                        portals.insert(portal_name, portal);
                        write_msg(stream, b'2', &[])?; // BindComplete
                    }
                    Err(e) => {
                        fail_pipeline(stream, &mut session, &e)?;
                        skip_until_sync = true;
                    }
                }
            }
            b'D' => {
                let kind = payload.first().copied().unwrap_or(0);
                let (name, _) = read_cstr(&payload, 1);
                let description = if kind == b'S' {
                    describe_statement(name, &prepared, &portals, &mut session, stream)?
                } else {
                    describe_portal(name, &portals, &mut session)
                };
                match description {
                    Ok(Some((cols, formats))) => {
                        write_row_description(stream, &cols, &formats)?;
                    }
                    Ok(None) => write_msg(stream, b'n', &[])?, // NoData
                    Err(e) => {
                        fail_pipeline(stream, &mut session, &e)?;
                        skip_until_sync = true;
                    }
                }
            }
            b'E' => {
                let (portal_name, mut pos) = read_cstr(&payload, 0);
                // A limit of zero means all rows.
                let limit = read_be_i32(&payload, &mut pos).unwrap_or(0);
                let limit = usize::try_from(limit).ok().filter(|&n| n > 0);
                // Taken out, so that its statement can use the other portals.
                if let Some(mut portal) = portals.remove(portal_name) {
                    let ends_tx =
                        matches!(portal.stmt, Some(Statement::Commit | Statement::Rollback));
                    if portal.stmt.is_some() {
                        let sent = execute_portal(
                            stream,
                            (portal_name, &mut portal),
                            &mut portals,
                            limit,
                            &mut session,
                            &mut prepared,
                            &mut broken,
                        )?;
                        match sent {
                            Ok(tag) if session.has_pipeline_changes() => completion = tag,
                            Ok(tag) => write_completion(stream, tag)?,
                            Err(e) => {
                                fail_pipeline(stream, &mut session, &e)?;
                                skip_until_sync = true;
                            }
                        }
                        if !skip_until_sync && let Some(stmt) = &portal.stmt {
                            end_portals_after(stmt, &mut portals, &session);
                        }
                    } else {
                        write_empty_query(stream)?;
                    }
                    if !ends_tx || skip_until_sync {
                        portals.insert(portal_name.into(), portal);
                    }
                } else {
                    let e = undefined_portal(portal_name);
                    fail_pipeline(stream, &mut session, &e)?;
                    skip_until_sync = true;
                }
            }
            b'C' => {
                let kind = payload.first().copied().unwrap_or(0);
                let (name, _) = read_cstr(&payload, 1);
                if kind == b'S' {
                    prepared.remove(name);
                } else if kind == b'P' && portals.remove(name).is_none() {
                    // It may be a cursor. Closing what does not exist is no error here.
                    let _ = session.close_cursor(Some(name));
                }
                write_msg(stream, b'3', &[])?; // CloseComplete
            }
            b'H' => {
                stream.flush()?;
            }
            b'S' => {
                skip_until_sync = false;
                match session.end_pipeline() {
                    Ok(()) => write_completion(stream, completion.take())?,
                    Err(e) => {
                        completion = None;
                        WireError::from(e).write(stream)?;
                    }
                }
                end_portals(&mut portals, &session);
                write_ready_for_query(stream, session.tx_status().as_pg_byte())?;
                stream.flush()?;
            }
            // The rest of a refused or failed COPY, which PostgreSQL ignores too.
            b'd' | b'c' | b'f' => {}
            _ => {
                let msg = format!("unsupported message type '{}'", msg_type as char);
                fail_pipeline(stream, &mut session, &WireError::new("0A000", msg))?;
                skip_until_sync = true;
            }
        }
        if broken {
            return stream.flush();
        }
    }

    Ok(())
}

/// Reports an error in the extended protocol, after which messages are skipped until `Sync`.
fn fail_pipeline(w: &mut impl Write, session: &mut Session, e: &WireError) -> io::Result<()> {
    session.fail_pipeline();
    e.write(w)
}

fn undefined_portal(name: &str) -> WireError {
    WireError::new("34000", format!("portal \"{name}\" does not exist"))
}

/// Drops the prepared statements that `stmt` deallocates.
fn deallocate(stmt: &Statement, prepared: &mut HashMap<String, PreparedStmt>) -> WireResult<()> {
    match stmt {
        Statement::Deallocate(None) | Statement::DiscardAll => prepared.clear(),
        Statement::Deallocate(Some(name)) => {
            find_statement(prepared, name)?;
            prepared.remove(name);
        }
        _ => {}
    }
    Ok(())
}

/// Drops the portals at the end of a transaction.
fn end_portals(portals: &mut Portals, session: &Session) {
    if session.tx_status() == TxStatus::Idle {
        portals.clear();
    }
}

fn parse_parse_message(
    payload: &[u8],
    session: &mut Session,
) -> WireResult<(String, PreparedStmt)> {
    let (name, pos) = read_cstr(payload, 0);
    let (sql, mut pos) = read_cstr(payload, pos);

    let declared_count = usize::from(read_be_i16(payload, &mut pos)? as u16);
    let mut param_oids = Vec::with_capacity(declared_count);
    for _ in 0..declared_count {
        param_oids.push(read_be_i32(payload, &mut pos)?);
    }
    let mut param_types: Vec<DataType> = param_oids.iter().map(|&o| declared_type(o)).collect();

    let mut stmts = parse_sql(sql)?;
    let stmt = stmts.pop();
    if !stmts.is_empty() {
        return Err(WireError::new(
            "42601",
            "cannot insert multiple commands into a prepared statement",
        ));
    }
    if let Some(stmt) = &stmt
        && sql.contains('$')
    {
        param_types = session.param_types(stmt, &param_types)?;
    }

    param_oids.resize(param_types.len(), 0);
    for (oid, ty) in param_oids.iter_mut().zip(&mut param_types) {
        if declared_type(*oid) == DataType::Null {
            *oid = ty.pg_oid();
        }
        if *ty == DataType::Null {
            *ty = DataType::Text;
        }
    }
    Ok((
        name.to_string(),
        PreparedStmt {
            stmt,
            param_oids,
            param_types,
        },
    ))
}

/// Maps a parameter type OID from `Parse` to an engine type. [`DataType::Null`] means that the
/// client left the type open. Types that the engine lacks are taken as text.
fn declared_type(oid: i32) -> DataType {
    match oid {
        0 | 705 => DataType::Null,             // unspecified, unknown
        16 => DataType::Boolean,               // bool
        20 | 21 | 23 => DataType::Int64,       // int8, int2, int4
        700 | 701 | 1700 => DataType::Float64, // float4, float8, numeric
        1082 => DataType::Date,
        1083 => DataType::Time,
        1114 => DataType::Timestamp,
        1184 => DataType::TimestampTz,
        1186 => DataType::Interval,
        26 => DataType::Oid,
        _ => array::element_oid(oid)
            .and_then(|element| declared_type(element).array_of())
            .unwrap_or(DataType::Text),
    }
}

fn parse_bind_message(
    payload: &[u8],
    prepared: &HashMap<String, PreparedStmt>,
    portals: &Portals,
    session: &mut Session,
) -> WireResult<(String, Portal)> {
    let (portal_name, pos) = read_cstr(payload, 0);
    let (stmt_name, mut pos) = read_cstr(payload, pos);
    let statement = find_statement(prepared, stmt_name)?;
    // Only the unnamed portal can be replaced. Cursors are portals too.
    let is_taken = portals.contains_key(portal_name) || session.cursor_columns(portal_name).is_ok();
    if !portal_name.is_empty() && is_taken {
        return Err(already_exists(portal_name));
    }

    let param_formats = read_formats(payload, &mut pos)?;
    let param_count = usize::from(read_be_i16(payload, &mut pos)? as u16);
    if param_formats.len() > 1 && param_formats.len() != param_count {
        return Err(WireError::new(
            "08P01",
            format!(
                "bind message has {} parameter formats but {param_count} parameters",
                param_formats.len()
            ),
        ));
    }
    if param_count != statement.param_oids.len() {
        return Err(WireError::new(
            "08P01",
            format!(
                "bind message supplies {param_count} parameters, but prepared statement \"{stmt_name}\" requires {}",
                statement.param_oids.len()
            ),
        ));
    }

    let mut params = Vec::with_capacity(param_count);
    for (idx, (&oid, &ty)) in statement
        .param_oids
        .iter()
        .zip(&statement.param_types)
        .enumerate()
    {
        let len = read_be_i32(payload, &mut pos)?;
        if len < 0 {
            params.push(Value::Null);
            continue;
        }
        let end = pos.saturating_add(len as usize);
        let bytes = payload
            .get(pos..end)
            .ok_or_else(|| SqlError::Parse("truncated Bind parameter".into()))?;
        pos = end;
        params.push(if is_binary(&param_formats, idx) {
            decode_binary_param(bytes, oid, idx + 1)?
        } else {
            Value::parse_pg_text(param_text(bytes)?, ty)?
        });
    }

    let result_formats = read_formats(payload, &mut pos)?;
    let sample_params = statement.sample_params();
    let mut columns = None;
    if let Some(stmt) = &statement.stmt
        && (result_formats.len() > 1 || is_binary(&result_formats, 0))
    {
        columns = describe_columns(stmt, &sample_params, portals, session)?;
        if let Some(cols) = &columns
            && result_formats.len() > 1
            && result_formats.len() != cols.len()
        {
            return Err(WireError::new(
                "08P01",
                format!(
                    "bind message has {} result formats but query has {} columns",
                    result_formats.len(),
                    cols.len()
                ),
            ));
        }
    }

    Ok((
        portal_name.to_string(),
        Portal {
            stmt: statement.stmt.clone(),
            params,
            sample_params,
            result_formats,
            run: None,
            columns,
            savepoint_depth: session.savepoint_depth(),
        },
    ))
}

fn find_statement<'a>(
    prepared: &'a HashMap<String, PreparedStmt>,
    name: &str,
) -> WireResult<&'a PreparedStmt> {
    prepared.get(name).ok_or_else(|| {
        WireError::new(
            "26000",
            format!("prepared statement \"{name}\" does not exist"),
        )
    })
}

/// Reads a counted list of format codes (0 = text, 1 = binary).
fn read_formats(payload: &[u8], pos: &mut usize) -> WireResult<Vec<i16>> {
    let count = usize::from(read_be_i16(payload, pos)? as u16);
    let mut formats = Vec::with_capacity(count);
    for _ in 0..count {
        let code = read_be_i16(payload, pos)?;
        if !matches!(code, 0 | 1) {
            return Err(WireError::new(
                "22023",
                format!("unsupported format code: {code}"),
            ));
        }
        formats.push(code);
    }
    Ok(formats)
}

/// Returns whether item `idx` is binary: no codes mean text, and a single code covers all.
fn is_binary(formats: &[i16], idx: usize) -> bool {
    let code = match formats {
        [only] => Some(only),
        many => many.get(idx),
    };
    code == Some(&1)
}

fn param_text(bytes: &[u8]) -> WireResult<&str> {
    std::str::from_utf8(bytes).map_err(|_| WireError::new("22021", "non-UTF-8 parameter"))
}

/// Days from 1970-01-01, where the engine counts from, to 2000-01-01, where PostgreSQL does.
const PG_EPOCH_DAYS: i64 = 10_957;
const PG_EPOCH_MICROS: i64 = PG_EPOCH_DAYS * 86_400_000_000;

/// Reads the microseconds, days and months of an interval.
fn decode_binary_interval(bytes: &[u8]) -> Option<Value> {
    let (micros, rest) = bytes.split_first_chunk::<8>()?;
    let (days, rest) = rest.split_first_chunk::<4>()?;
    Some(Value::Interval(Interval {
        micros: i64::from_be_bytes(*micros),
        days: i32::from_be_bytes(*days),
        months: i32::from_be_bytes(rest.try_into().ok()?),
    }))
}

/// Reads a binary array. Returns `None` if it is malformed.
fn decode_binary_array(bytes: &[u8], element: i32, number: usize) -> WireResult<Option<Value>> {
    let mut rest = bytes;
    let mut next_i32 = || {
        let (first, tail) = rest.split_first_chunk::<4>()?;
        rest = tail;
        Some(i32::from_be_bytes(*first))
    };
    let (Some(dimensions), Some(_has_nulls), Some(sent)) = (next_i32(), next_i32(), next_i32())
    else {
        return Ok(None);
    };
    if sent != element {
        return Ok(None);
    }
    let Some(dimensions) =
        (usize::try_from(dimensions).ok()).filter(|n| *n <= array::MAX_DIMENSIONS)
    else {
        return Ok(None);
    };
    let mut dims = Vec::with_capacity(dimensions);
    for _ in 0..dimensions {
        let (Some(length), Some(_lower_bound)) = (next_i32(), next_i32()) else {
            return Ok(None);
        };
        let Ok(length) = usize::try_from(length) else {
            return Ok(None);
        };
        dims.push(length);
    }
    let count = match dims.iter().try_fold(1usize, |n, len| n.checked_mul(*len)) {
        Some(count) if dimensions > 0 => count,
        Some(_) => 0,
        None => return Ok(None),
    };
    // Not reserved up front, because the client chose the count.
    let mut elements = Vec::new();
    for _ in 0..count {
        let Some((len, tail)) = rest.split_first_chunk::<4>() else {
            return Ok(None);
        };
        rest = tail;
        let Ok(len) = usize::try_from(i32::from_be_bytes(*len)) else {
            elements.push(Value::Null);
            continue;
        };
        let Some((value, tail)) = rest.split_at_checked(len) else {
            return Ok(None);
        };
        rest = tail;
        elements.push(decode_binary_param(value, element, number)?);
    }
    if !rest.is_empty() {
        return Ok(None);
    }
    let array = ArrayValue::with_dims(declared_type(element), elements, dims)?;
    Ok(Some(Value::Array(array)))
}

pub(crate) fn decode_binary_param(bytes: &[u8], oid: i32, number: usize) -> WireResult<Value> {
    let value = match oid {
        16 => match bytes {
            [b] => Some(Value::Boolean(*b != 0)),
            _ => None,
        },
        20 => bytes
            .try_into()
            .ok()
            .map(|b| Value::Int64(i64::from_be_bytes(b))),
        21 => bytes
            .try_into()
            .ok()
            .map(|b| Value::Int64(i16::from_be_bytes(b).into())),
        23 => bytes
            .try_into()
            .ok()
            .map(|b| Value::Int64(i32::from_be_bytes(b).into())),
        700 => bytes
            .try_into()
            .ok()
            .map(|b| Value::Float64(f32::from_be_bytes(b).into())),
        701 => bytes
            .try_into()
            .ok()
            .map(|b| Value::Float64(f64::from_be_bytes(b))),
        1082 => match bytes.try_into().ok().map(i32::from_be_bytes) {
            Some(days) => Some(date_from_days(i64::from(days) + PG_EPOCH_DAYS)?),
            None => None,
        },
        1083 => match bytes.try_into().ok().map(i64::from_be_bytes) {
            Some(micros) => Some(time_from_micros(micros)?),
            None => None,
        },
        1114 | 1184 => match bytes.try_into().ok().map(i64::from_be_bytes) {
            // A sum out of range stays out of range when it saturates.
            Some(micros) => Some(timestamp_from_micros(
                micros.saturating_add(PG_EPOCH_MICROS),
                declared_type(oid),
            )?),
            None => None,
        },
        1186 => decode_binary_interval(bytes),
        26 => bytes
            .try_into()
            .ok()
            .map(|b| Value::Int64(u32::from_be_bytes(b).into())),
        // "char", name, text, bpchar, varchar
        18 | 19 | 25 | 1042 | 1043 => Some(Value::Text(param_text(bytes)?.to_string())),
        _ => match array::element_oid(oid) {
            Some(element) => decode_binary_array(bytes, element, number)?,
            None => {
                return Err(WireError::new(
                    "0A000",
                    format!(
                        "binary format is not supported for parameter ${number} of type OID {oid}"
                    ),
                ));
            }
        },
    };
    value.ok_or_else(|| {
        WireError::new(
            "22P03",
            format!("incorrect binary data format in bind parameter {number}"),
        )
    })
}

/// Result columns with their format codes, or `None` for a statement without rows.
type Description = Option<(Vec<SchemaColumn>, Vec<i16>)>;

/// Sends the parameter types of a prepared statement and returns its columns.
fn describe_statement(
    name: &str,
    prepared: &HashMap<String, PreparedStmt>,
    portals: &Portals,
    session: &mut Session,
    w: &mut impl Write,
) -> io::Result<WireResult<Description>> {
    let statement = match find_statement(prepared, name) {
        Ok(statement) => statement,
        Err(e) => return Ok(Err(e)),
    };
    let columns = match &statement.stmt {
        Some(stmt) => describe_columns(stmt, &statement.sample_params(), portals, session),
        None => Ok(None),
    };
    if columns.is_ok() {
        write_parameter_description(w, &statement.param_oids)?;
    }
    // The formats are not chosen before `Bind`, so all columns are reported as text.
    Ok(columns.map(|cols| cols.map(|c| (c, Vec::new()))))
}

fn describe_portal(
    name: &str,
    portals: &Portals,
    session: &mut Session,
) -> WireResult<Description> {
    let Some(portal) = portals.get(name) else {
        // Cursors are portals too in PostgreSQL, and psycopg describes them like this.
        return match session.cursor_columns(name) {
            Ok(columns) => Ok(Some((columns, Vec::new()))),
            Err(_) => Err(undefined_portal(name)),
        };
    };
    let columns = match (&portal.columns, &portal.stmt) {
        (Some(cols), _) => Some(cols.clone()),
        (None, Some(stmt)) => describe_columns(stmt, &portal.sample_params, portals, session)?,
        (None, None) => None,
    };
    Ok(columns.map(|c| (c, portal.result_formats.clone())))
}

fn write_query_result(w: &mut impl Write, res: &QueryResult) -> io::Result<()> {
    match res {
        QueryResult::Rows { columns, rows } => {
            write_row_description(w, columns, &[])?;
            for row in rows {
                write_msg(w, b'D', &encode_text_row(row))?;
            }
            write_command_complete(w, &format!("SELECT {}", rows.len()))?;
        }
        QueryResult::Returning {
            tag, columns, rows, ..
        } => {
            write_row_description(w, columns, &[])?;
            for row in rows {
                write_msg(w, b'D', &encode_text_row(row))?;
            }
            write_command_complete(w, tag)?;
        }
        QueryResult::Command { tag, .. } => {
            write_command_complete(w, tag)?;
        }
    }
    Ok(())
}

/// Sends at most `limit` rows of `portal`, after executing its statement if this is the first
/// time. Returns the tag of a completion that is still to be sent.
fn execute_portal(
    w: &mut Conn,
    (name, portal): (&str, &mut Portal),
    portals: &mut Portals,
    limit: Option<usize>,
    session: &mut Session,
    prepared: &mut HashMap<String, PreparedStmt>,
    broken: &mut bool,
) -> io::Result<WireResult<Option<String>>> {
    if portal.run.is_some() && session.tx_status() == TxStatus::Failed {
        return Ok(Err(SqlError::in_failed_tx().into()));
    }
    if portal.run.is_none()
        && limit.is_some()
        && let Err(e) = portal.start_query(session)
    {
        return Ok(Err(e));
    }
    if portal.run.is_none()
        && let Some(stmt) = &portal.stmt
    {
        let result = match execute_on_portals(stmt, portals, Some(name), session) {
            Some(result) => result,
            None => {
                let mut io = WireCopy { conn: w, broken };
                let result = session.execute_in_pipeline(stmt, &portal.params, &mut io);
                result.map_err(WireError::from)
            }
        };
        let result = match result {
            Ok(result) => result,
            Err(e) => return Ok(Err(e)),
        };
        if let Err(e) = deallocate(stmt, prepared) {
            return Ok(Err(e));
        }
        match portal.start(result, limit.is_none(), session) {
            Ok(None) => {}
            result => return Ok(result),
        }
    }
    let Some(PortalRun::Rows { cursor, tag }) = &mut portal.run else {
        return Ok(Err(WireError::new("55000", "portal cannot be run again")));
    };

    let to = limit.map_or(CursorMove::ForwardAll, |n| CursorMove::Forward(n as u64));
    let cancel = session.cancel_handle();
    let _running = cancel.start();
    let (sent, rows) = match cursor.fetch(to, false, &cancel) {
        Ok(fetched) => fetched,
        Err(e) => return Ok(Err(e.into())),
    };
    for row in rows {
        match encode_row(&row, cursor.columns(), &portal.result_formats) {
            Ok(body) => write_msg(w, b'D', &body)?,
            Err(e) => return Ok(Err(e)),
        }
    }
    if limit == Some(sent) {
        // Even if there are no more rows, which only the next `Execute` tells.
        write_msg(w, b's', &[])?; // PortalSuspended
        return Ok(Ok(None));
    }
    let tag = tag.clone().unwrap_or_else(|| format!("SELECT {sent}"));
    Ok(Ok(Some(tag)))
}

/// Writes an authentication message: 0 means that the client is in.
fn write_auth(w: &mut impl Write, code: i32, data: &[u8]) -> io::Result<()> {
    write_msg(w, b'R', &[&code.to_be_bytes(), data].concat())
}

fn write_param_status(w: &mut impl Write, key: &str, val: &str) -> io::Result<()> {
    let mut body = Vec::new();
    body.extend_from_slice(key.as_bytes());
    body.push(0);
    body.extend_from_slice(val.as_bytes());
    body.push(0);
    write_msg(w, b'S', &body)
}

fn write_backend_key_data(w: &mut impl Write, pid: i32, secret: CancelSecret) -> io::Result<()> {
    let mut body = Vec::with_capacity(8);
    body.extend_from_slice(&pid.to_be_bytes());
    body.extend_from_slice(&secret);
    write_msg(w, b'K', &body)
}

fn write_ready_for_query(w: &mut impl Write, status: u8) -> io::Result<()> {
    write_msg(w, b'Z', &[status])
}

fn write_empty_query(w: &mut impl Write) -> io::Result<()> {
    write_msg(w, b'I', &[])
}

fn write_completion(w: &mut impl Write, tag: Option<String>) -> io::Result<()> {
    tag.map_or(Ok(()), |tag| write_command_complete(w, &tag))
}

fn write_command_complete(w: &mut impl Write, tag: &str) -> io::Result<()> {
    let mut body = Vec::with_capacity(tag.len() + 1);
    body.extend_from_slice(tag.as_bytes());
    body.push(0);
    write_msg(w, b'C', &body)
}

fn write_parameter_description(w: &mut impl Write, oids: &[i32]) -> io::Result<()> {
    let mut body = Vec::with_capacity(2 + oids.len() * 4);
    body.extend_from_slice(&(oids.len() as u16).to_be_bytes());
    for oid in oids {
        body.extend_from_slice(&oid.to_be_bytes());
    }
    write_msg(w, b't', &body)
}

fn write_row_description(
    w: &mut impl Write,
    columns: &[SchemaColumn],
    formats: &[i16],
) -> io::Result<()> {
    let mut body = Vec::new();
    body.extend_from_slice(&(columns.len() as i16).to_be_bytes());
    for (idx, col) in columns.iter().enumerate() {
        body.extend_from_slice(col.name.as_bytes());
        body.push(0);
        body.extend_from_slice(&0i32.to_be_bytes()); // table OID
        body.extend_from_slice(&0i16.to_be_bytes()); // attnum
        body.extend_from_slice(&col.data_type.pg_oid().to_be_bytes());
        body.extend_from_slice(&col.data_type.pg_type_len().to_be_bytes());
        body.extend_from_slice(&(-1i32).to_be_bytes()); // typmod
        body.extend_from_slice(&i16::from(is_binary(formats, idx)).to_be_bytes());
    }
    write_msg(w, b'T', &body)
}

fn encode_text_row(row: &[Value]) -> Vec<u8> {
    let mut body = (row.len() as i16).to_be_bytes().to_vec();
    for val in row {
        push_field(&mut body, val.to_pg_text().as_deref().map(str::as_bytes));
    }
    body
}

fn encode_row(row: &[Value], columns: &[SchemaColumn], formats: &[i16]) -> WireResult<Vec<u8>> {
    if !formats.contains(&1) {
        return Ok(encode_text_row(row));
    }
    if row.len() != columns.len() {
        return Err(WireError::new(
            "0A000",
            "cached plan must not change result type",
        ));
    }
    let mut body = (row.len() as i16).to_be_bytes().to_vec();
    for (idx, (val, col)) in row.iter().zip(columns).enumerate() {
        if is_binary(formats, idx) {
            push_field(&mut body, encode_binary(val, col.data_type)?.as_deref());
        } else {
            push_field(&mut body, val.to_pg_text().as_deref().map(str::as_bytes));
        }
    }
    Ok(body)
}

/// Appends one length-prefixed field (`None` = SQL `NULL`).
fn push_field(body: &mut Vec<u8>, field: Option<&[u8]>) {
    match field {
        Some(bytes) => {
            body.extend_from_slice(&(bytes.len() as i32).to_be_bytes());
            body.extend_from_slice(bytes);
        }
        None => body.extend_from_slice(&(-1i32).to_be_bytes()),
    }
}

/// Encodes `val` in the binary format of the type `ty` that was described to the client.
pub(crate) fn encode_binary(val: &Value, ty: DataType) -> WireResult<Option<Vec<u8>>> {
    Ok(match (ty, val) {
        (_, Value::Null) => None,
        (DataType::Array(element), Value::Array(array)) => {
            let items = array.items();
            let has_nulls = items.iter().any(Value::is_null);
            let mut out = Vec::new();
            let mut push = |n: i32| out.extend_from_slice(&n.to_be_bytes());
            push(array.dims().len() as i32);
            push(i32::from(has_nulls));
            push(element.pg_oid());
            for len in array.dims() {
                push(*len as i32);
                push(1); // number of the first element
            }
            for item in items {
                push_field(&mut out, encode_binary(item, *element)?.as_deref());
            }
            Some(out)
        }
        // An array of `int2` whose numbers begin at 0.
        (DataType::Int2Vector, Value::Text(text)) => {
            let numbers: Vec<i16> = text.split(' ').filter_map(|n| n.parse().ok()).collect();
            let mut out = Vec::new();
            for n in [1, 0, 21, numbers.len() as i32, 0] {
                out.extend_from_slice(&n.to_be_bytes());
            }
            for n in numbers {
                push_field(&mut out, Some(&n.to_be_bytes()));
            }
            Some(out)
        }
        (DataType::Oid, Value::Int64(n)) if let Ok(oid) = u32::try_from(*n) => {
            Some(oid.to_be_bytes().to_vec())
        }
        (DataType::Text | DataType::Null | DataType::Name | DataType::Char | DataType::Json, _) => {
            val.to_pg_text().map(String::into_bytes)
        }
        (DataType::Boolean, Value::Boolean(b)) => Some(vec![u8::from(*b)]),
        (DataType::Int64, Value::Int64(n)) => Some(n.to_be_bytes().to_vec()),
        (DataType::Float64, Value::Float64(f)) => Some(f.to_be_bytes().to_vec()),
        (DataType::Float64, Value::Int64(n)) => Some((*n as f64).to_be_bytes().to_vec()),
        (DataType::Date, Value::Date(days)) => {
            Some((days - PG_EPOCH_DAYS as i32).to_be_bytes().to_vec())
        }
        (DataType::Time, Value::Time(micros)) => Some(micros.to_be_bytes().to_vec()),
        (DataType::Timestamp, Value::Timestamp(micros))
        | (DataType::TimestampTz, Value::TimestampTz(micros)) => {
            Some((micros - PG_EPOCH_MICROS).to_be_bytes().to_vec())
        }
        (DataType::Interval, Value::Interval(i)) => {
            let mut out = i.micros.to_be_bytes().to_vec();
            out.extend_from_slice(&i.days.to_be_bytes());
            out.extend_from_slice(&i.months.to_be_bytes());
            Some(out)
        }
        // For example a BIGINT sum that overflowed into a float.
        _ => {
            return Err(WireError::new(
                "22003",
                format!("value {val} is out of range for type {ty}"),
            ));
        }
    })
}

fn write_error(w: &mut impl Write, sqlstate: &str, msg: &str) -> io::Result<()> {
    write_report(w, b'E', "ERROR", sqlstate, msg)
}

/// Writes an error (`E`) or a notice (`N`).
fn write_report(
    w: &mut impl Write,
    kind: u8,
    severity: &str,
    sqlstate: &str,
    msg: &str,
) -> io::Result<()> {
    let mut body = Vec::new();
    for (field, value) in [
        (b'S', severity),
        (b'V', severity),
        (b'C', sqlstate),
        (b'M', msg),
    ] {
        body.push(field);
        body.extend_from_slice(value.as_bytes());
        body.push(0);
    }
    body.push(0);
    write_msg(w, kind, &body)
}

fn write_msg(w: &mut impl Write, tag: u8, body: &[u8]) -> io::Result<()> {
    let len = (body.len() + 4) as i32;
    w.write_all(&[tag])?;
    w.write_all(&len.to_be_bytes())?;
    w.write_all(body)
}

/// Reads exactly `len` bytes, allocating only as they arrive.
fn read_payload(r: &mut impl Read, len: usize) -> io::Result<Vec<u8>> {
    let mut buf = Vec::new();
    if r.take(len as u64).read_to_end(&mut buf)? < len {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(buf)
}

fn read_i32(r: &mut impl Read) -> io::Result<i32> {
    let mut buf = [0u8; 4];
    r.read_exact(&mut buf)?;
    Ok(i32::from_be_bytes(buf))
}

fn read_cstr(buf: &[u8], start: usize) -> (&str, usize) {
    let slice = buf.get(start..).unwrap_or(&[]);
    let end = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_int2vector_is_sent_as_postgresql_does() {
        let encoded = encode_binary(&Value::Text("0 3".into()), DataType::Int2Vector);
        let mut expected = Vec::new();
        // One dimension, no NULL, elements of type int2, two of them, numbered from 0.
        for n in [1i32, 0, 21, 2, 0] {
            expected.extend(n.to_be_bytes());
        }
        expected.extend([0, 0, 0, 2, 0, 0, 0, 0, 0, 2, 0, 3]);
        assert_eq!(encoded.ok().flatten(), Some(expected));
    }

    #[test]
    fn only_listener_failures_stop_the_accept_loop() {
        for kind in [
            io::ErrorKind::ConnectionAborted,
            io::ErrorKind::ConnectionReset,
            io::ErrorKind::Interrupted,
        ] {
            assert!(is_transient_accept_error(&kind.into()));
        }
        let too_many_files = if cfg!(windows) { 10_024 } else { 24 };
        assert!(is_transient_accept_error(&io::Error::from_raw_os_error(
            too_many_files
        )));
        assert!(!is_transient_accept_error(
            &io::ErrorKind::InvalidInput.into()
        ));
    }
}
