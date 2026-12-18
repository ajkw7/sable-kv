# `sable-kv` Benchmarks

All numbers below were measured directly by running:

```sh
cargo run --release --bin bench
```

Environment: Windows (`rustc 1.100.1`), release profile (`--release`), `16B` keys, `128B` values, `SyncMode::Buffered` WAL.

## Results

| Workload | Throughput | Bandwidth | p50 | p95 | p99 | Notes |
| --- | ---: | ---: | ---: | ---: | ---: | --- |
| Sequential Writes (20k ops) | 21,730 ops/s | 2.90 MB/s | 2.6 µs | 6.7 µs | 23.0 µs | WA `4.21x`, SA `1.14x`, 11 compactions |
| Random Writes (20k ops) | 7,910 ops/s | 1.06 MB/s | 2.7 µs | 6.3 µs | 22.7 µs | WA `4.49x`, SA `0.76x`, 8 compactions |
| WriteBatch (20k ops, 100/batch) | 61,477 ops/s | 8.21 MB/s | 74.9 µs | 489.9 µs | 27,426.7 µs | Latency measured per 100-op batch |
| Random Point Read Hits (Bloom ON, 5k) | 4,774 ops/s | — | 101.7 µs | 362.9 µs | 1,000.4 µs | 15k-key dataset across L0–L2 |
| Random Point Read Hits (Bloom OFF, 5k) | 7,472 ops/s | — | 83.3 µs | 262.7 µs | 672.2 µs | 15k-key dataset across L0–L2 |
| Random Point Read Misses (Bloom ON, 5k) | 1,177,108 ops/s | — | 0.2 µs | 0.2 µs | 0.3 µs | `4,961` Bloom skips, `33` false positives (`0.66%` FPR) |
| Random Point Read Misses (Bloom OFF, 5k) | 6,807 ops/s | — | 80.9 µs | 257.2 µs | 636.9 µs | Full SSTable block reads on every miss |
| Range Scan (100 keys/scan, 200 scans) | 1,108 ops/s | 14.79 MB/s | 495.1 µs | 1,866.2 µs | 13,469.5 µs | K-way merge across memtable + SSTables |

## Key Takeaways

- **Bloom Filter Impact**: Negative point lookups within the live key range are **173x faster** with the per-SSTable Bloom filter enabled (`1,177,108 ops/s` vs `6,807 ops/s`), achieving an empirical false positive rate of `0.66%` (`33` false positives out of `4,994` SSTable probes) with `10` bits/key and `k = 7`.
- **WriteBatch**: Amortizing WAL writes over 100-op batches increases write throughput to `61,477 ops/s` (`8.21 MB/s`).
- **Write & Space Amplification**: Under a `128 KiB`–`256 KiB` memtable and `4x` level multiplier test configuration, write amplification is `4.21x`–`4.49x` and space amplification is `0.76x`–`1.14x`.
