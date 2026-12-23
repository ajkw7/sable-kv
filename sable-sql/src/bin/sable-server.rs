use std::env;
use std::process::ExitCode;

use sable_kv::EngineOptions;
use sable_sql::auth::user_line;
use sable_sql::{DEFAULT_MAX_CONNECTIONS, Database, PgServer, TlsConfig, Users};

fn main() -> ExitCode {
    let mut host = "127.0.0.1".to_string();
    let mut port: u16 = 5432;
    let mut data_dir = "./sable_data".to_string();
    let mut max_connections = DEFAULT_MAX_CONNECTIONS;
    let mut work_mem = None;

    let mut users_file = None;
    let mut tls_cert = None;
    let mut tls_key = None;
    let mut require_tls = false;
    let mut allow_no_auth = false;

    let mut args = env::args().skip(1).peekable();
    if args.next_if(|a| a == "hash-password").is_some() {
        return hash_password(args.next());
    }
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--help" | "-h" => {
                println!(
                    "sable-server - PostgreSQL wire-compatible server for sable-sql\n\n\
                     USAGE:\n    sable-server [OPTIONS]\n    \
                     sable-server hash-password <user>  Read a password from standard input and\n    \
                     \x20                                  print the line for the --users file\n\n\
                     OPTIONS:\n    \
                     --host <addr>    Bind address (default: 127.0.0.1)\n    \
                     --port <port>    TCP port (default: 5432)\n    \
                     --data <path>    Storage directory (default: ./sable_data)\n    \
                     --max-connections <n>  Connection limit (default: {DEFAULT_MAX_CONNECTIONS})\n    \
                     --work-mem <MB>  Memory of each sort, join or GROUP BY before it uses\n    \
                     \x20                temporary files, unless a client sets work_mem (default: 4)\n    \
                     --users <file>   Let in only the users in this file, by password\n    \
                     --tls-cert <file>  PEM certificate chain; offers TLS\n    \
                     --tls-key <file>   PEM private key of the certificate\n    \
                     --require-tls    Refuse connections without TLS\n    \
                     --allow-no-auth  Listen beyond this machine without --users\n    \
                     -h, --help       Print this help message"
                );
                return ExitCode::SUCCESS;
            }
            "--host" => {
                if let Some(v) = args.next() {
                    host = v;
                } else {
                    eprintln!("error: --host requires a value");
                    return ExitCode::FAILURE;
                }
            }
            "--port" => {
                if let Some(v) = args.next()
                    && let Ok(p) = v.parse::<u16>()
                {
                    port = p;
                } else {
                    eprintln!("error: --port requires a valid port number");
                    return ExitCode::FAILURE;
                }
            }
            "--data" => {
                if let Some(v) = args.next() {
                    data_dir = v;
                } else {
                    eprintln!("error: --data requires a path");
                    return ExitCode::FAILURE;
                }
            }
            "--users" | "--tls-cert" | "--tls-key" => {
                let Some(v) = args.next() else {
                    eprintln!("error: {arg} requires a path");
                    return ExitCode::FAILURE;
                };
                match arg.as_str() {
                    "--users" => users_file = Some(v),
                    "--tls-cert" => tls_cert = Some(v),
                    _ => tls_key = Some(v),
                }
            }
            "--require-tls" => require_tls = true,
            "--allow-no-auth" => allow_no_auth = true,
            "--max-connections" => {
                if let Some(v) = args.next()
                    && let Ok(n) = v.parse::<usize>()
                    && n > 0
                {
                    max_connections = n;
                } else {
                    eprintln!("error: --max-connections requires a positive number");
                    return ExitCode::FAILURE;
                }
            }
            "--work-mem" => {
                if let Some(v) = args.next()
                    && let Ok(n) = v.parse::<u32>()
                    && n > 0
                {
                    work_mem = Some(u64::from(n) * 1024 * 1024);
                } else {
                    eprintln!("error: --work-mem requires a positive number of megabytes");
                    return ExitCode::FAILURE;
                }
            }
            other => {
                eprintln!("error: unknown argument '{other}' (try --help)");
                return ExitCode::FAILURE;
            }
        }
    }

    let users = match users_file.as_ref().map(Users::load).transpose() {
        Ok(users) => users,
        Err(e) => {
            eprintln!("error: failed to read --users: {e}");
            return ExitCode::FAILURE;
        }
    };
    let tls = match (tls_cert, tls_key) {
        (Some(cert), Some(key)) => match TlsConfig::from_pem_files(cert, key) {
            Ok(tls) => Some(tls),
            Err(e) => {
                eprintln!("error: failed to set up TLS: {e}");
                return ExitCode::FAILURE;
            }
        },
        (None, None) => None,
        _ => {
            eprintln!("error: --tls-cert and --tls-key belong together");
            return ExitCode::FAILURE;
        }
    };

    let db = match Database::open(&data_dir, EngineOptions::default()) {
        Ok(db) => match work_mem {
            Some(bytes) => db.with_work_mem(bytes),
            None => db,
        },
        Err(e) => {
            eprintln!("error: failed to open database at '{data_dir}': {e}");
            return ExitCode::FAILURE;
        }
    };

    let addr = format!("{host}:{port}");
    let mut server = match PgServer::bind(&addr, db) {
        Ok(s) => s.with_max_connections(max_connections),
        Err(e) => {
            eprintln!("error: failed to bind '{addr}': {e}");
            return ExitCode::FAILURE;
        }
    };

    let (has_users, has_tls) = (users.is_some(), tls.is_some());
    if let Some(users) = users {
        server = server.with_users(users);
    }
    if let Some(tls) = tls {
        server = server.with_tls(tls);
    }
    if require_tls {
        server = server.require_tls();
    }
    if allow_no_auth {
        server = server.allow_unauthenticated();
    }
    if let Err(e) = server.check_config() {
        eprintln!("error: {e} (see --users, --allow-no-auth and --tls-cert)");
        return ExitCode::FAILURE;
    }
    if !server.local_addr().ip().is_loopback() {
        if !has_users {
            eprintln!("warning: anyone who can reach this address has full access");
        }
        if !has_tls {
            eprintln!("warning: queries and results cross the network unencrypted");
        }
    }

    println!(
        "sable-server listening on {} (data={data_dir})",
        server.local_addr()
    );
    if let Err(e) = server.serve() {
        eprintln!("error: server exited with error: {e}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

fn hash_password(user: Option<String>) -> ExitCode {
    let Some(user) = user else {
        eprintln!("error: hash-password requires a user name");
        return ExitCode::FAILURE;
    };
    let mut password = String::new();
    if let Err(e) = std::io::stdin().read_line(&mut password) {
        eprintln!("error: failed to read the password: {e}");
        return ExitCode::FAILURE;
    }
    let password = password.trim_end_matches(['\r', '\n']);
    if password.is_empty() {
        eprintln!("error: the password is empty");
        return ExitCode::FAILURE;
    }
    match user_line(&user, password) {
        Ok(line) => {
            println!("{line}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}
