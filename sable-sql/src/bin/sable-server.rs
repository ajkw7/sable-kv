use std::env;
use std::process::ExitCode;

use sable_kv::EngineOptions;
use sable_sql::{Database, PgServer};

fn main() -> ExitCode {
    let mut host = "127.0.0.1".to_string();
    let mut port: u16 = 5432;
    let mut data_dir = "./sable_data".to_string();

    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--help" | "-h" => {
                println!(
                    "sable-server - PostgreSQL wire-compatible server for sable-sql\n\n\
                     USAGE:\n    sable-server [OPTIONS]\n\n\
                     OPTIONS:\n    \
                     --host <addr>    Bind address (default: 127.0.0.1)\n    \
                     --port <port>    TCP port (default: 5432)\n    \
                     --data <path>    Storage directory (default: ./sable_data)\n    \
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
            other => {
                eprintln!("error: unknown argument '{other}' (try --help)");
                return ExitCode::FAILURE;
            }
        }
    }

    let db = match Database::open(&data_dir, EngineOptions::default()) {
        Ok(db) => db,
        Err(e) => {
            eprintln!("error: failed to open database at '{data_dir}': {e}");
            return ExitCode::FAILURE;
        }
    };

    let addr = format!("{host}:{port}");
    let server = match PgServer::bind(&addr, db) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error: failed to bind '{addr}': {e}");
            return ExitCode::FAILURE;
        }
    };

    println!("sable-server listening on {} (data={data_dir})", server.local_addr());
    if let Err(e) = server.serve() {
        eprintln!("error: server exited with error: {e}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

