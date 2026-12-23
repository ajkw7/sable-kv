use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use sable_kv::{CompactionConfig, EngineOptions, SyncMode};
use sable_sql::{Database, QueryResult};

const CUSTOMER_COUNT: usize = 500;
const ORDER_COUNT: usize = 5_000;
const POINT_LOOKUPS: usize = 2_000;
const RANGE_QUERIES: usize = 500;
const JOIN_QUERIES: usize = 200;
const UPDATES: usize = 1_000;

struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn gen_range(&mut self, upper: usize) -> usize {
        if upper == 0 {
            return 0;
        }
        (self.next_u64() as usize) % upper
    }
}

#[derive(Clone, Debug)]
struct BenchConfig {
    sqlite_bin: Option<String>,
    psql_conn: Option<String>,
    format_markdown: bool,
    runs: usize,
}

#[derive(Clone, Debug)]
struct EngineResult {
    engine: String,
    bulk_insert_ms: f64,
    point_select_ms: f64,
    range_select_ms: f64,
    join_agg_ms: f64,
    point_update_ms: f64,
    point_p50_us: Option<f64>,
    point_p95_us: Option<f64>,
    point_p99_us: Option<f64>,
}

fn parse_args() -> Result<BenchConfig, String> {
    let mut cfg = BenchConfig {
        sqlite_bin: None,
        psql_conn: None,
        format_markdown: true,
        runs: 1,
    };
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--sqlite" => {
                cfg.sqlite_bin = Some(
                    args.next()
                        .ok_or_else(|| "missing value for --sqlite".to_string())?,
                );
            }
            "--psql" => {
                cfg.psql_conn = Some(
                    args.next()
                        .ok_or_else(|| "missing value for --psql".to_string())?,
                );
            }
            "--format" => {
                let fmt = args
                    .next()
                    .ok_or_else(|| "missing value for --format".to_string())?;
                cfg.format_markdown = fmt != "plain";
            }
            "--runs" => {
                let raw = args
                    .next()
                    .ok_or_else(|| "missing value for --runs".to_string())?;
                cfg.runs = raw
                    .parse::<usize>()
                    .map_err(|_| format!("invalid --runs value: {raw}"))?
                    .clamp(1, 10);
            }
            "--help" | "-h" => {
                println!(
                    "Usage: sable-sql-bench [--sqlite <path>] [--psql <conninfo>] [--runs <1..10>] [--format markdown|plain]"
                );
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    Ok(cfg)
}

fn temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_nanos();
    std::env::temp_dir().join(format!("sable-sql-bench-{label}-{nanos}"))
}

fn percentile_us(sorted_ns: &[u64], pct: usize) -> f64 {
    if sorted_ns.is_empty() {
        return 0.0;
    }
    let idx = (sorted_ns.len() * pct / 100).min(sorted_ns.len() - 1);
    sorted_ns.get(idx).copied().unwrap_or(0) as f64 / 1000.0
}

fn schema_sql() -> &'static str {
    "DROP TABLE IF EXISTS orders;\n\
     DROP TABLE IF EXISTS customers;\n\
     CREATE TABLE customers (id INTEGER PRIMARY KEY, name TEXT NOT NULL, region TEXT NOT NULL);\n\
     CREATE TABLE orders (id INTEGER PRIMARY KEY, customer_id INTEGER NOT NULL, amount INTEGER NOT NULL, status TEXT NOT NULL);\n"
}

fn build_seed_sql() -> String {
    let mut sql = String::with_capacity(ORDER_COUNT * 80);
    let _ = writeln!(sql, "{}", schema_sql());
    let _ = writeln!(sql, "BEGIN;");
    let regions = ["us-east", "us-west", "eu-west", "ap-south"];
    for id in 1..=CUSTOMER_COUNT {
        let region = regions.get(id % regions.len()).copied().unwrap_or("us-east");
        let _ = writeln!(
            sql,
            "INSERT INTO customers (id, name, region) VALUES ({id}, 'customer-{id}', '{region}');"
        );
    }
    let statuses = ["paid", "pending", "shipped", "refunded"];
    for id in 1..=ORDER_COUNT {
        let cid = (id % CUSTOMER_COUNT) + 1;
        let amount = (id * 37) % 10_000 + 100;
        let status = statuses.get(id % statuses.len()).copied().unwrap_or("paid");
        let _ = writeln!(
            sql,
            "INSERT INTO orders (id, customer_id, amount, status) VALUES ({id}, {cid}, {amount}, '{status}');"
        );
    }
    let _ = writeln!(sql, "COMMIT;");
    sql
}

fn build_point_select_sql() -> String {
    let mut rng = Rng(0xA11C_E500_0000_0001);
    let mut sql = String::with_capacity(POINT_LOOKUPS * 44);
    for _ in 0..POINT_LOOKUPS {
        let id = rng.gen_range(ORDER_COUNT) + 1;
        let _ = writeln!(sql, "SELECT id, amount, status FROM orders WHERE id = {id};");
    }
    sql
}

fn build_range_select_sql() -> String {
    let mut rng = Rng(0xA11C_E500_0000_0002);
    let mut sql = String::with_capacity(RANGE_QUERIES * 64);
    for _ in 0..RANGE_QUERIES {
        let start = rng.gen_range(ORDER_COUNT.saturating_sub(25)) + 1;
        let end = start + 24;
        let _ = writeln!(
            sql,
            "SELECT id, amount FROM orders WHERE id BETWEEN {start} AND {end};"
        );
    }
    sql
}

fn build_join_agg_sql() -> String {
    let regions = ["us-east", "us-west", "eu-west", "ap-south"];
    let mut sql = String::with_capacity(JOIN_QUERIES * 160);
    for i in 0..JOIN_QUERIES {
        let region = regions.get(i % regions.len()).copied().unwrap_or("us-east");
        let _ = writeln!(
            sql,
            "SELECT c.region, COUNT(o.id), SUM(o.amount) \
             FROM customers c JOIN orders o ON c.id = o.customer_id \
             WHERE c.region = '{region}' GROUP BY c.region;"
        );
    }
    sql
}

fn build_update_sql() -> String {
    let mut rng = Rng(0xA11C_E500_0000_0003);
    let mut sql = String::with_capacity(UPDATES * 60 + 32);
    let _ = writeln!(sql, "BEGIN;");
    for i in 0..UPDATES {
        let id = rng.gen_range(ORDER_COUNT) + 1;
        let new_amount = (i * 19) % 20_000 + 50;
        let _ = writeln!(sql, "UPDATE orders SET amount = {new_amount} WHERE id = {id};");
    }
    let _ = writeln!(sql, "COMMIT;");
    sql
}

fn run_sable_sql_once() -> Result<EngineResult, String> {
    let dir = temp_dir("sable");
    let _ = std::fs::remove_dir_all(&dir);
    let opts = EngineOptions {
        memtable_size_bytes: 4 * 1024 * 1024,
        sync_mode: SyncMode::Buffered,
        bloom_enabled: true,
        compaction: CompactionConfig {
            l0_compaction_trigger: 4,
            l1_max_bytes: 16 * 1024 * 1024,
            level_size_multiplier: 4,
            target_file_size: 4 * 1024 * 1024,
        },
    };
    let db = Database::open(&dir, opts).map_err(|e| format!("open sable-sql: {e}"))?;
    let mut session = db.session();

    let seed_sql = build_seed_sql();
    let t0 = Instant::now();
    let _ = session
        .execute(&seed_sql)
        .map_err(|e| format!("sable-sql seed: {e}"))?;
    let bulk_insert_ms = t0.elapsed().as_secs_f64() * 1000.0;

    let (point_select_ms, p50, p95, p99) = bench_sable_points(&mut session)?;
    let range_select_ms = bench_sable_range(&mut session)?;
    let join_agg_ms = bench_sable_join(&mut session)?;
    let point_update_ms = bench_sable_updates(&mut session)?;

    drop(session);
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);

    Ok(EngineResult {
        engine: "sable-sql (embedded)".to_string(),
        bulk_insert_ms,
        point_select_ms,
        range_select_ms,
        join_agg_ms,
        point_update_ms,
        point_p50_us: Some(p50),
        point_p95_us: Some(p95),
        point_p99_us: Some(p99),
    })
}

fn bench_sable_points(session: &mut sable_sql::Session) -> Result<(f64, f64, f64, f64), String> {
    let mut rng = Rng(0xA11C_E500_0000_0001);
    let mut samples_ns = Vec::with_capacity(POINT_LOOKUPS);
    let t_all = Instant::now();
    for _ in 0..POINT_LOOKUPS {
        let id = rng.gen_range(ORDER_COUNT) + 1;
        let q = format!("SELECT id, amount, status FROM orders WHERE id = {id}");
        let t0 = Instant::now();
        let res = session.execute(&q).map_err(|e| format!("point select: {e}"))?;
        if let Some(QueryResult::Rows { rows, .. }) = res.first()
            && rows.len() != 1
        {
            return Err(format!("expected 1 row for id={id}, got {}", rows.len()));
        }
        samples_ns.push(t0.elapsed().as_nanos() as u64);
    }
    let total_ms = t_all.elapsed().as_secs_f64() * 1000.0;
    samples_ns.sort_unstable();
    Ok((
        total_ms,
        percentile_us(&samples_ns, 50),
        percentile_us(&samples_ns, 95),
        percentile_us(&samples_ns, 99),
    ))
}

fn bench_sable_range(session: &mut sable_sql::Session) -> Result<f64, String> {
    let mut rng = Rng(0xA11C_E500_0000_0002);
    let t_all = Instant::now();
    for _ in 0..RANGE_QUERIES {
        let start = rng.gen_range(ORDER_COUNT.saturating_sub(25)) + 1;
        let end = start + 24;
        let q = format!("SELECT id, amount FROM orders WHERE id BETWEEN {start} AND {end}");
        let _ = session.execute(&q).map_err(|e| format!("range select: {e}"))?;
    }
    Ok(t_all.elapsed().as_secs_f64() * 1000.0)
}

fn bench_sable_join(session: &mut sable_sql::Session) -> Result<f64, String> {
    let regions = ["us-east", "us-west", "eu-west", "ap-south"];
    let t_all = Instant::now();
    for i in 0..JOIN_QUERIES {
        let region = regions.get(i % regions.len()).copied().unwrap_or("us-east");
        let q = format!(
            "SELECT c.region, COUNT(o.id), SUM(o.amount) \
             FROM customers c JOIN orders o ON c.id = o.customer_id \
             WHERE c.region = '{region}' GROUP BY c.region"
        );
        let _ = session.execute(&q).map_err(|e| format!("join agg: {e}"))?;
    }
    Ok(t_all.elapsed().as_secs_f64() * 1000.0)
}

fn bench_sable_updates(session: &mut sable_sql::Session) -> Result<f64, String> {
    let sql = build_update_sql();
    let t_all = Instant::now();
    let _ = session.execute(&sql).map_err(|e| format!("update: {e}"))?;
    Ok(t_all.elapsed().as_secs_f64() * 1000.0)
}

fn run_cli_sql(bin: &str, args: &[String], script: &str) -> Result<f64, String> {
    let t0 = Instant::now();
    let mut child = Command::new(bin)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("spawn {bin}: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(script.as_bytes())
            .map_err(|e| format!("write stdin to {bin}: {e}"))?;
    }
    let output = child
        .wait_with_output()
        .map_err(|e| format!("wait {bin}: {e}"))?;
    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr);
        return Err(format!("{bin} failed ({}): {err}", output.status));
    }
    Ok(t0.elapsed().as_secs_f64() * 1000.0)
}

fn run_sqlite_once(sqlite_bin: &str) -> Result<EngineResult, String> {
    let dir = temp_dir("sqlite");
    std::fs::create_dir_all(&dir).map_err(|e| format!("create sqlite dir: {e}"))?;
    let db_path = dir.join("bench.db");
    let db_arg = db_path.to_string_lossy().into_owned();
    let args = vec![db_arg];

    let seed_sql = format!("PRAGMA journal_mode=WAL;\n{}", build_seed_sql());
    let bulk_insert_ms = run_cli_sql(sqlite_bin, &args, &seed_sql)?;
    let point_select_ms = run_cli_sql(sqlite_bin, &args, &build_point_select_sql())?;
    let range_select_ms = run_cli_sql(sqlite_bin, &args, &build_range_select_sql())?;
    let join_agg_ms = run_cli_sql(sqlite_bin, &args, &build_join_agg_sql())?;
    let point_update_ms = run_cli_sql(sqlite_bin, &args, &build_update_sql())?;

    let _ = std::fs::remove_dir_all(&dir);
    Ok(EngineResult {
        engine: format!("SQLite CLI ({})", file_stem(sqlite_bin)),
        bulk_insert_ms,
        point_select_ms,
        range_select_ms,
        join_agg_ms,
        point_update_ms,
        point_p50_us: None,
        point_p95_us: None,
        point_p99_us: None,
    })
}

fn run_psql_once(conninfo: &str) -> Result<EngineResult, String> {
    let args = vec![
        conninfo.to_string(),
        "-v".to_string(),
        "ON_ERROR_STOP=1".to_string(),
        "-q".to_string(),
    ];
    let bulk_insert_ms = run_cli_sql("psql", &args, &build_seed_sql())?;
    let point_select_ms = run_cli_sql("psql", &args, &build_point_select_sql())?;
    let range_select_ms = run_cli_sql("psql", &args, &build_range_select_sql())?;
    let join_agg_ms = run_cli_sql("psql", &args, &build_join_agg_sql())?;
    let point_update_ms = run_cli_sql("psql", &args, &build_update_sql())?;

    Ok(EngineResult {
        engine: "PostgreSQL (psql)".to_string(),
        bulk_insert_ms,
        point_select_ms,
        range_select_ms,
        join_agg_ms,
        point_update_ms,
        point_p50_us: None,
        point_p95_us: None,
        point_p99_us: None,
    })
}

fn file_stem(path: &str) -> String {
    Path::new(path)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(path)
        .to_string()
}

fn median(mut vals: Vec<f64>) -> f64 {
    vals.sort_by(|a, b| a.total_cmp(b));
    let mid = vals.len() / 2;
    vals.get(mid).copied().unwrap_or(0.0)
}

fn aggregate_runs(runs: &[EngineResult]) -> Option<EngineResult> {
    let first = runs.first()?;
    Some(EngineResult {
        engine: first.engine.clone(),
        bulk_insert_ms: median(runs.iter().map(|r| r.bulk_insert_ms).collect()),
        point_select_ms: median(runs.iter().map(|r| r.point_select_ms).collect()),
        range_select_ms: median(runs.iter().map(|r| r.range_select_ms).collect()),
        join_agg_ms: median(runs.iter().map(|r| r.join_agg_ms).collect()),
        point_update_ms: median(runs.iter().map(|r| r.point_update_ms).collect()),
        point_p50_us: first.point_p50_us,
        point_p95_us: first.point_p95_us,
        point_p99_us: first.point_p99_us,
    })
}

fn print_markdown(results: &[EngineResult], runs: usize) {
    println!("### Head-to-Head SQL Benchmark Results");
    println!();
    println!(
        "Workloads (median of {runs} run(s)): {CUSTOMER_COUNT} customers + {ORDER_COUNT} orders \
         bulk `INSERT` (single tx), {POINT_LOOKUPS} PK point `SELECT`, {RANGE_QUERIES} range `SELECT` \
         (25 rows each), {JOIN_QUERIES} `JOIN` + `GROUP BY`, {UPDATES} PK `UPDATE` (single tx)."
    );
    println!();
    println!(
        "| Engine | Bulk Insert (ms) | Point Select (ms) | Range Select (ms) | JOIN + GROUP BY (ms) | Point Update (ms) |"
    );
    println!("| --- | ---: | ---: | ---: | ---: | ---: |");
    for r in results {
        println!(
            "| {} | {:.1} | {:.1} | {:.1} | {:.1} | {:.1} |",
            r.engine,
            r.bulk_insert_ms,
            r.point_select_ms,
            r.range_select_ms,
            r.join_agg_ms,
            r.point_update_ms
        );
    }
    if let Some(sable) = results.first()
        && let (Some(p50), Some(p95), Some(p99)) =
            (sable.point_p50_us, sable.point_p95_us, sable.point_p99_us)
    {
        let ops_per_sec = (POINT_LOOKUPS as f64) / (sable.point_select_ms / 1000.0).max(1e-9);
        println!();
        println!(
            "- **`sable-sql` PK Point Select latency**: p50 `{p50:.1} µs`, p95 `{p95:.1} µs`, \
             p99 `{p99:.1} µs` ({ops_per_sec:.0} qps, embedded in-process)."
        );
    }
    println!(
        "- *Note*: SQLite and PostgreSQL timings include single CLI process startup & stdin parsing \
         per phase; `sable-sql` runs in-process over `sable-kv`."
    );
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cfg = parse_args()?;
    let mut results = Vec::new();

    let mut sable_runs = Vec::with_capacity(cfg.runs);
    for _ in 0..cfg.runs {
        sable_runs.push(run_sable_sql_once()?);
    }
    if let Some(agg) = aggregate_runs(&sable_runs) {
        results.push(agg);
    }

    if let Some(sqlite_bin) = cfg.sqlite_bin.as_deref() {
        let mut sqlite_runs = Vec::with_capacity(cfg.runs);
        for _ in 0..cfg.runs {
            sqlite_runs.push(run_sqlite_once(sqlite_bin)?);
        }
        if let Some(agg) = aggregate_runs(&sqlite_runs) {
            results.push(agg);
        }
    }

    if let Some(psql_conn) = cfg.psql_conn.as_deref() {
        let mut psql_runs = Vec::with_capacity(cfg.runs);
        for _ in 0..cfg.runs {
            psql_runs.push(run_psql_once(psql_conn)?);
        }
        if let Some(agg) = aggregate_runs(&psql_runs) {
            results.push(agg);
        }
    }

    if cfg.format_markdown {
        print_markdown(&results, cfg.runs);
    } else {
        for r in &results {
            println!(
                "{}: insert={:.1}ms point={:.1}ms range={:.1}ms join={:.1}ms update={:.1}ms",
                r.engine,
                r.bulk_insert_ms,
                r.point_select_ms,
                r.range_select_ms,
                r.join_agg_ms,
                r.point_update_ms
            );
        }
    }
    Ok(())
}
