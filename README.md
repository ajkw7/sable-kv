# sable-kv

LSM-tree key-value store in Rust (`std` only) with CRC32-checksummed WAL and SSTables, Bloom filters, leveled compaction (L0–L3), write batches, and point-in-time snapshots.

## Background work and recovery

Flushes and compactions run on a background thread. Reads and writes go on meanwhile; writes wait only when a second memtable fills up before the first one is on disk. If this work fails, it is tried again, no confirmed write is lost, and `Engine::background_error()` and `EngineStats::flush_failures` report it. `Engine::flush()` and `Engine::compact_all()` still do the work before they return.

After a crash there can be more than one WAL file. All of them are replayed, so do not open such a database with an older version of this crate before the current one has opened and closed it: the older version would read only the first file.

## Open files

SSTables stay open after their first read. One process keeps at most 8192 of them open on Windows, 512 on Linux and 128 on macOS and other Unix systems. Tables beyond that still work, but are opened again for each block read, which is slower.

## Layout

- `sable-kv` (root) — LSM-tree storage engine (`crc32`, `codec`, `wal`, `memtable`, `sstable`, `bloom`, `manifest`, `compaction`, `iter`, `engine`).
- [`sable-sql`](sable-sql/README.md) — SQL engine, MVCC transactions, secondary indexes, optimizer, and PostgreSQL v3.0 wire server (`sable-server`).

## Testing

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --all-targets
```

## Benchmarks

```sh
cargo run --release --bin bench
cargo run --release -p sable-sql --bin sable-sql-bench -- --sqlite sqlite3 --runs 3 --format markdown
```

Full KV and head-to-head SQL results (`sable-sql` vs SQLite, plus CI workflow for PostgreSQL 16) are in [BENCHMARKS.md](BENCHMARKS.md).

## License

Apache-2.0. See [LICENSE](LICENSE) and [NOTICE](NOTICE).
