# `sable-kv` Benchmarks

All numbers below were measured directly by running:

```sh
cargo run --release --bin bench
```

Environment: Windows (`rustc 1.100.0`), release profile (`--release`), `16B` keys, `128B` values, `SyncMode::Buffered` WAL. Each number is the median of 6 runs.

## Results

| Workload | Throughput | Bandwidth | p50 | p95 | p99 | Notes |
| --- | ---: | ---: | ---: | ---: | ---: | --- |
| Sequential Writes (20k ops) | 30,957 ops/s | 4.14 MB/s | 2.6 µs | 4.7 µs | 26.0 µs | WA `4.21x`, SA `1.14x`, 11 compactions |
| Random Writes (20k ops) | 22,376 ops/s | 2.99 MB/s | 2.6 µs | 4.5 µs | 23.4 µs | WA `4.49x`, SA `0.76x`, 8 compactions |
| WriteBatch (20k ops, 100/batch) | 100,483 ops/s | 13.42 MB/s | 66.9 µs | 234.8 µs | 27,963.4 µs | Latency measured per 100-op batch |
| Random Point Read Hits (Bloom ON, 5k) | 89,672 ops/s | — | 10.3 µs | 13.0 µs | 29.9 µs | 15k-key dataset across L0–L2 |
| Random Point Read Hits (Bloom OFF, 5k) | 87,936 ops/s | — | 10.3 µs | 13.2 µs | 32.7 µs | 15k-key dataset across L0–L2 |
| Random Point Read Misses (Bloom ON, 5k) | 3,260,746 ops/s | — | 0.2 µs | 0.2 µs | 0.3 µs | `4,957` Bloom skips, `39` false positives (`0.78%` FPR) |
| Random Point Read Misses (Bloom OFF, 5k) | 90,526 ops/s | — | 10.1 µs | 12.6 µs | 28.7 µs | Full SSTable block reads on every miss |
| Range Scan (100 keys/scan, 200 scans) | 15,640 ops/s | 208.82 MB/s | 59.8 µs | 75.8 µs | 129.8 µs | K-way merge across memtable + SSTables |

Write throughput varies a lot between runs: random writes ranged from 7,752 to 47,673 ops/s. Reads stayed within about 10% of the median, except for misses with the Bloom filter on.

## Key Takeaways

- **Open files**: SSTables stay open between reads. In alternating runs against the version that opened the file for every block, point read hits went from `30,384` to `89,672 ops/s` and range scans from `6,014` to `15,640 ops/s`, about **3x** and **2.6x**.
- **Bloom Filter Impact**: Negative point lookups within the live key range are **36x faster** with the per-SSTable Bloom filter enabled (`3,260,746 ops/s` vs `90,526 ops/s`), with an empirical false positive rate of `0.78%` (`39` false positives out of `4,996` SSTable probes) at `10` bits/key and `k = 7`.
- **WriteBatch**: Amortizing WAL writes over 100-op batches increases write throughput to `100,483 ops/s` (`13.42 MB/s`).
- **Write & Space Amplification**: Under a `128 KiB`–`256 KiB` memtable and `4x` level multiplier test configuration, write amplification is `4.21x`–`4.49x` and space amplification is `0.76x`–`1.14x`.

## Head-to-Head SQL Benchmarks (`sable-sql` vs SQLite / PostgreSQL)

Measured directly by running:

```sh
cargo run --release -p sable-sql --bin sable-sql-bench -- \
  --sqlite C:\msys64\ucrt64\bin\sqlite3.exe --runs 3 --format markdown
```

Workloads (median of 3 runs): `500` customers + `5,000` orders bulk `INSERT` (single tx), `2,000` PK point `SELECT`, `500` range `SELECT` (`25` rows each), `200` `JOIN` + `GROUP BY`, `1,000` PK `UPDATE` (single tx).

| Engine | Bulk Insert (ms) | Point Select (ms) | Range Select (ms) | JOIN + GROUP BY (ms) | Point Update (ms) |
| --- | ---: | ---: | ---: | ---: | ---: |
| `sable-sql` (embedded) | 37.2 | 18.7 | 13.2 | 936.0 | 7.6 |
| SQLite CLI (`sqlite3.exe`) | 84.0 | 46.3 | 31.9 | 98.1 | 44.8 |

- **`sable-sql` PK Point Select latency**: p50 `8.6 µs`, p95 `9.7 µs`, p99 `23.1 µs` (`106,797 qps`, embedded in-process).
- *Methodology note*: SQLite CLI timings include single process startup & stdin parsing per phase, whereas `sable-sql` runs in-process over `sable-kv`.
- **Honest takeaway**: `sable-sql` shines on point reads (`8.6 µs` p50), range scans, bulk inserts, and batched updates; `JOIN` + `GROUP BY` (`936.0 ms` vs SQLite `98.1 ms`) is the clearest optimization opportunity for the query planner/executor.
- **PostgreSQL 3-way comparison**: PostgreSQL (`psql`) was not installed on this local Windows machine; run the reproducible GitHub Actions workflow [`.github/workflows/benchmarks.yml`](.github/workflows/benchmarks.yml) (which spins up `postgres:16` alongside `sqlite3`) or pass `--psql "<conninfo>"` locally to generate the full 3-way table.
