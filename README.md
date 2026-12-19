# `sable-kv`

LSM-tree key-value store in Rust (`std` only) with CRC32-checksummed WAL and SSTables, Bloom filters, leveled compaction (L0–L3), write batches, and point-in-time snapshots.

Workspace:
- `sable-kv` (root) — LSM-tree storage engine (`crc32`, `codec`, `wal`, `memtable`, `sstable`, `bloom`, `manifest`, `compaction`, `iter`, `engine`).
- [`sable-sql`](sable-sql/README.md) — SQL engine, MVCC transactions, secondary indexes, optimizer, and PostgreSQL v3.0 wire server (`sable-server`).

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --all-targets
cargo run --release --bin bench
```

Benchmarks: [BENCHMARKS.md](BENCHMARKS.md).
