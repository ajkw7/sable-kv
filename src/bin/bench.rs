#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use sable_kv::{CompactionConfig, Engine, EngineOptions, SyncMode, WriteBatch};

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
        (self.next_u64() as usize) % upper
    }
}

struct LatencyStats {
    ops_per_sec: f64,
    mb_per_sec: f64,
    p50_us: f64,
    p95_us: f64,
    p99_us: f64,
}

fn summarize_latencies(
    mut samples_ns: Vec<u64>,
    total_elapsed: Duration,
    total_bytes: u64,
) -> LatencyStats {
    samples_ns.sort_unstable();
    let n = samples_ns.len().max(1);
    let p50_us = samples_ns[n * 50 / 100] as f64 / 1000.0;
    let p95_us = samples_ns[(n * 95 / 100).min(n - 1)] as f64 / 1000.0;
    let p99_us = samples_ns[(n * 99 / 100).min(n - 1)] as f64 / 1000.0;
    let secs = total_elapsed.as_secs_f64().max(1e-9);
    let ops_per_sec = samples_ns.len() as f64 / secs;
    let mb_per_sec = (total_bytes as f64 / (1024.0 * 1024.0)) / secs;
    LatencyStats {
        ops_per_sec,
        mb_per_sec,
        p50_us,
        p95_us,
        p99_us,
    }
}

fn dir_size(path: &Path) -> u64 {
    std::fs::read_dir(path)
        .unwrap()
        .filter_map(Result::ok)
        .filter_map(|e| e.metadata().ok())
        .map(|m| m.len())
        .sum()
}

fn bench_writes(dir: &Path, sequential: bool, num_keys: usize, val_size: usize) {
    let _ = std::fs::remove_dir_all(dir);
    let opts = EngineOptions {
        memtable_size_bytes: 256 * 1024,
        sync_mode: SyncMode::Buffered,
        bloom_enabled: true,
        compaction: CompactionConfig {
            l0_compaction_trigger: 4,
            l1_max_bytes: 1024 * 1024,
            level_size_multiplier: 4,
            target_file_size: 256 * 1024,
        },
    };
    let engine = Engine::open(dir, opts).unwrap();
    let val = vec![b'v'; val_size];
    let mut rng = Rng(0x1234_5678_9ABC_DEF0);
    let mut lats = Vec::with_capacity(num_keys);
    let mut total_bytes = 0u64;

    let t_all = Instant::now();
    for i in 0..num_keys {
        let idx = if sequential {
            i
        } else {
            rng.gen_range(num_keys)
        };
        let key = format!("key-{idx:08}").into_bytes();
        total_bytes += (key.len() + val.len()) as u64;
        let t0 = Instant::now();
        engine.put(&key, &val).unwrap();
        lats.push(t0.elapsed().as_nanos() as u64);
    }
    engine.flush().unwrap();
    let elapsed = t_all.elapsed();
    let stats = engine.stats();
    let disk_bytes = dir_size(dir);
    let logical_bytes = (num_keys * (12 + val_size)) as u64;
    let space_amp = disk_bytes as f64 / logical_bytes.max(1) as f64;
    let summary = summarize_latencies(lats, elapsed, total_bytes);

    let label = if sequential {
        "Sequential Writes"
    } else {
        "Random Writes"
    };
    println!(
        "{label:<22} | {:>10.0} ops/s | {:>6.2} MB/s | p50 {:>6.1} us | p95 {:>6.1} us | p99 {:>6.1} us | WA {:.2}x | SA {:.2}x | compactions {}",
        summary.ops_per_sec,
        summary.mb_per_sec,
        summary.p50_us,
        summary.p95_us,
        summary.p99_us,
        stats.write_amplification,
        space_amp,
        stats.compactions_total,
    );

    drop(engine);
    let _ = std::fs::remove_dir_all(dir);
}

fn bench_batch_writes(dir: &Path, num_ops: usize, batch_size: usize, val_size: usize) {
    let _ = std::fs::remove_dir_all(dir);
    let opts = EngineOptions {
        memtable_size_bytes: 512 * 1024,
        sync_mode: SyncMode::Buffered,
        bloom_enabled: true,
        compaction: CompactionConfig::default(),
    };
    let engine = Engine::open(dir, opts).unwrap();
    let val = vec![b'b'; val_size];
    let mut total_bytes = 0u64;
    let num_batches = num_ops / batch_size;
    let mut lats = Vec::with_capacity(num_batches);

    let t_all = Instant::now();
    for b in 0..num_batches {
        let mut batch = WriteBatch::new();
        for j in 0..batch_size {
            let idx = b * batch_size + j;
            let key = format!("bkey-{idx:07}").into_bytes();
            total_bytes += (key.len() + val.len()) as u64;
            batch.put(key, val.clone());
        }
        let t0 = Instant::now();
        engine.write_batch(batch).unwrap();
        lats.push(t0.elapsed().as_nanos() as u64);
    }
    let elapsed = t_all.elapsed();
    let summary = summarize_latencies(lats, elapsed, total_bytes);
    let op_throughput = num_ops as f64 / elapsed.as_secs_f64();
    println!(
        "{:<22} | {:>10.0} ops/s | {:>6.2} MB/s | p50 {:>6.1} us | p95 {:>6.1} us | p99 {:>6.1} us (per {batch_size}-op batch)",
        "WriteBatch (100/batch)",
        op_throughput,
        summary.mb_per_sec,
        summary.p50_us,
        summary.p95_us,
        summary.p99_us,
    );

    drop(engine);
    let _ = std::fs::remove_dir_all(dir);
}

fn bench_reads_and_scans(dir: &Path, num_keys: usize, val_size: usize, bloom_enabled: bool) {
    let _ = std::fs::remove_dir_all(dir);
    let opts = EngineOptions {
        memtable_size_bytes: 128 * 1024,
        sync_mode: SyncMode::Buffered,
        bloom_enabled,
        compaction: CompactionConfig {
            l0_compaction_trigger: 4,
            l1_max_bytes: 512 * 1024,
            level_size_multiplier: 4,
            target_file_size: 128 * 1024,
        },
    };
    let engine = Engine::open(dir, opts).unwrap();
    let val = vec![b'r'; val_size];
    for i in 0..num_keys {
        let key = format!("rkey-{i:07}").into_bytes();
        engine.put(&key, &val).unwrap();
    }
    engine.flush().unwrap();

    let probes = 5_000usize;
    let mut rng = Rng(0xCAFE_BABE_1234_5678);

    // Random Point Read Hits
    let mut hit_lats = Vec::with_capacity(probes);
    let t_hits = Instant::now();
    for _ in 0..probes {
        let idx = rng.gen_range(num_keys);
        let key = format!("rkey-{idx:07}").into_bytes();
        let t0 = Instant::now();
        let v = engine.get(&key).unwrap();
        hit_lats.push(t0.elapsed().as_nanos() as u64);
        assert!(v.is_some());
    }
    let hit_elapsed = t_hits.elapsed();
    let hit_summary = summarize_latencies(hit_lats, hit_elapsed, (probes * val_size) as u64);

    // Random Point Read Misses (keys interleaved within the SSTable key range)
    let mut miss_lats = Vec::with_capacity(probes);
    let t_miss = Instant::now();
    for i in 0..probes {
        let idx = (i * 3) % (num_keys.saturating_sub(1).max(1));
        let key = format!("rkey-{idx:07}-m").into_bytes();
        let t0 = Instant::now();
        let v = engine.get(&key).unwrap();
        miss_lats.push(t0.elapsed().as_nanos() as u64);
        assert!(v.is_none());
    }
    let miss_elapsed = t_miss.elapsed();
    let miss_summary = summarize_latencies(miss_lats, miss_elapsed, 0);
    let stats = engine.stats();

    let bloom_tag = if bloom_enabled {
        "Bloom ON "
    } else {
        "Bloom OFF"
    };
    println!(
        "Read Hits  ({bloom_tag}) | {:>10.0} ops/s | p50 {:>6.1} us | p95 {:>6.1} us | p99 {:>6.1} us",
        hit_summary.ops_per_sec, hit_summary.p50_us, hit_summary.p95_us, hit_summary.p99_us,
    );
    println!(
        "Read Miss  ({bloom_tag}) | {:>10.0} ops/s | p50 {:>6.1} us | p95 {:>6.1} us | p99 {:>6.1} us | skips {} | fp {}",
        miss_summary.ops_per_sec,
        miss_summary.p50_us,
        miss_summary.p95_us,
        miss_summary.p99_us,
        stats.bloom_skips,
        stats.bloom_false_positives,
    );

    if bloom_enabled {
        // Range Scan (100 keys per scan)
        let scan_probes = 200usize;
        let mut scan_lats = Vec::with_capacity(scan_probes);
        let t_scan = Instant::now();
        let mut scan_bytes = 0u64;
        for _ in 0..scan_probes {
            let start_idx = rng.gen_range(num_keys.saturating_sub(100));
            let s = format!("rkey-{start_idx:07}").into_bytes();
            let e = format!("rkey-{:07}", start_idx + 100).into_bytes();
            let t0 = Instant::now();
            let res = engine.scan(Some(&s), Some(&e)).unwrap();
            scan_lats.push(t0.elapsed().as_nanos() as u64);
            scan_bytes += (res.len() * (12 + val_size)) as u64;
        }
        let scan_elapsed = t_scan.elapsed();
        let scan_summary = summarize_latencies(scan_lats, scan_elapsed, scan_bytes);
        println!(
            "Range Scan (100 keys)  | {:>10.0} ops/s | {:>6.2} MB/s | p50 {:>6.1} us | p95 {:>6.1} us | p99 {:>6.1} us",
            scan_summary.ops_per_sec,
            scan_summary.mb_per_sec,
            scan_summary.p50_us,
            scan_summary.p95_us,
            scan_summary.p99_us,
        );
    }

    drop(engine);
    let _ = std::fs::remove_dir_all(dir);
}

fn main() {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let base = std::env::temp_dir().join(format!("sable_bench_{nanos}"));
    std::fs::create_dir_all(&base).unwrap();

    println!("=== sable-kv Release Benchmark (16B keys, 128B values, Buffered WAL) ===");
    bench_writes(&base.join("seq"), true, 20_000, 128);
    bench_writes(&base.join("rnd"), false, 20_000, 128);
    bench_batch_writes(&base.join("batch"), 20_000, 100, 128);
    bench_reads_and_scans(&base.join("read_bloom_on"), 15_000, 128, true);
    bench_reads_and_scans(&base.join("read_bloom_off"), 15_000, 128, false);

    let _ = std::fs::remove_dir_all(&base);
}
