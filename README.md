# `sable-kv`

A pure-Rust, zero-dependency LSM-Tree key-value storage engine built on `std` alone.

## Architecture

- **`crc32` & `codec`**: Deterministic length-prefixed binary encoding with IEEE 802.3 CRC32 checksums on every WAL record, SSTable data block, Bloom block, sparse index, footer, and MANIFEST.
- **`wal`**: Append-only Write-Ahead Log supporting `SyncMode::SyncOnWrite` and `SyncMode::Buffered`, automatic torn-tail truncation on crash recovery, and mid-file corruption detection.
- **`memtable`**: Ordered `(user_key, Reverse(seq))` in-memory table with explicit tombstones, point-in-time `Snapshot` reads, and atomic `WriteBatch` commits.
- **`sstable` & `bloom`**: Immutable 4 KiB checksummed data blocks, binary-searched sparse key index, per-SSTable double-hashing Bloom filter (~1% FPR), and 64-byte verified footer.
- **`manifest`, `compaction`, `iter`**: Atomic temp+rename `MANIFEST` tracking L0 (overlapping) through L1–L3 (non-overlapping sorted runs with 10x size ratio), orphaned `.sst.tmp` / uncommitted `.sst` cleanup on restart, K-way merge iterator with sequence deduplication, and bottommost-level-only tombstone dropping to prevent zombie-key resurrection.
- **`engine`**: Thread-safe `Engine` API (`open`, `put`, `delete`, `get`, `scan`, `write_batch`, `snapshot`, `flush`, `compact_all`, `stats`) and live `EngineStats` telemetry.

## Quick Start

```rust
use sable_kv::{Engine, EngineOptions, WriteBatch};

let engine = Engine::open("./my_db", EngineOptions::default())?;
engine.put(b"hello", b"world")?;
assert_eq!(engine.get(b"hello")?, Some(b"world".to_vec()));

let snap = engine.snapshot();
let mut batch = WriteBatch::new();
batch.put(b"hello", b"updated");
batch.delete(b"old_key");
engine.write_batch(batch)?;

assert_eq!(snap.get(b"hello")?, Some(b"world".to_vec()));
assert_eq!(engine.get(b"hello")?, Some(b"updated".to_vec()));
# Ok::<(), sable_kv::Error>(())
```

## Workspace

This repository is a Cargo workspace containing:
- **`sable-kv`** (root): Pure-Rust LSM-Tree key-value storage engine.
- **`sable-sql`** ([`sable-sql/README.md`](sable-sql/README.md)): SQL query engine, MVCC transaction layer (Snapshot Isolation & Serializable), secondary indexes, rule-based optimizer, Volcano execution engine, and PostgreSQL v3.0 wire server (`sable-server`).

## Verification & Benchmarks

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --all-targets
cargo run --release --bin bench
```

See [BENCHMARKS.md](BENCHMARKS.md) for measured throughput, latency percentiles, Bloom filter skip rates, and write/space amplification.
