# `sable-sql`

A pure-Rust, zero-external-dependency SQL query engine, MVCC transaction layer, secondary index manager, and PostgreSQL v3.0 wire-protocol server built on top of [`sable-kv`](..).

## Architecture

- **`types` & `encoding`**: SQL scalar types (`BOOLEAN`, `BIGINT`, `DOUBLE PRECISION`, `TEXT`, `NULL`) with 3-valued comparison semantics, canonical `KeyValue` ordering/hashing, and order-preserving (memcomparable) binary key encoding across isolated namespaces:
  - `0x01` catalog metadata, table schemas, and rowid sequences
  - `0x02` table rows keyed by primary key tuple
  - `0x03` secondary index entries (`idx_vals || pk_vals`)
  - `0x04` unique index sentinels (non-NULL keys only)
- **`mvcc`**: Snapshot Isolation (default) and Serializable Snapshot Isolation (`BEGIN ISOLATION LEVEL SERIALIZABLE`) with First-Committer-Wins write-write conflict detection, read-write point & range conflict detection (preventing write skew and phantoms), read-your-own-writes overlay, nested savepoints, and automatic commit-history GC.
- **`catalog`**: Transactional schema catalog supporting `CREATE/DROP TABLE`, `PRIMARY KEY` (with automatic hidden `_rowid` fallback), `UNIQUE` constraints, `DEFAULT`, `NOT NULL`, and `CREATE/DROP [UNIQUE] INDEX`.
- **`sql`**: Hand-written lexer, AST, recursive-descent statement parser, and Pratt precedence-climbing expression parser supporting `SELECT`, `INSERT`, `UPDATE`, `DELETE`, joins, aggregations, `GROUP BY`, `HAVING`, `DISTINCT`, `ORDER BY ... NULLS FIRST/LAST`, `LIMIT`/`OFFSET`, `CASE`, `CAST`/`::`, `LIKE`, `IN`, `BETWEEN`, `EXPLAIN [ANALYZE]`, and transaction/savepoint statements.
- **`planner`**: Binder, rule-based logical optimizer (constant folding & 3VL simplification, filter merging, outer-join-safe predicate pushdown), and physical optimizer (primary key point/range scans, secondary composite index scans, `HashJoin` vs `NestedLoopJoin`).
- **`exec`**: Pull-based Volcano iterator execution engine with 3-valued expression evaluator, iterative `LIKE` matcher, scalar functions (`LOWER`, `UPPER`, `LENGTH`, `ABS`, `COALESCE`, `NULLIF`, `SUBSTR`, `ROUND`), and Halloween-problem-safe `UPDATE`/`DELETE`.
- **`db` & `pgwire`**: Thread-safe `Database`/`Session` API (`'I'`, `'T'`, `'E'` transaction states) and multi-threaded PostgreSQL v3.0 wire-protocol server (`sable-server`) supporting Simple Query (`Q`) and Extended Query (`P`/`B`/`D`/`E`/`C`/`H`/`S`) with `$1..$N` parameters.

## Running the Server

```sh
cargo run --bin sable-server -- --host 127.0.0.1 --port 5432 --data ./sable_data
```

## Verification

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --all-targets
cargo test --workspace --doc
```

