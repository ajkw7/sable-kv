# sable-sql

A SQL query engine, MVCC transaction layer, secondary index manager, and PostgreSQL v3.0 wire-protocol server built on top of [`sable-kv`](..). The only external dependencies are for authentication and TLS (`rustls`, `aws-lc-rs` and small helper crates) and for regular expressions (`regex`). `aws-lc-rs` compiles C code, so a C compiler is needed to build.

## Quick start

```sh
cargo run --bin sable-server -- --host 127.0.0.1 --port 5432 --data ./sable_data
```

The server accepts 100 connections at a time, or the number given with `--max-connections <n>` (`PgServer::with_max_connections` in Rust). Further clients get the error `53300`.

## Access

### Users and passwords

Without `--users` the server lets everybody in, so it then only listens on loopback addresses. `--allow-no-auth` overrides this. In Rust, `PgServer::serve` refuses in the same way unless `allow_unauthenticated` was called.

```sh
printf '%s' "$PASSWORD" | cargo run --bin sable-server -- hash-password alice >> users.txt
cargo run --bin sable-server -- --host 0.0.0.0 --users users.txt --tls-cert cert.pem --tls-key key.pem --require-tls
```

The file has one user per line and holds no passwords, only SCRAM-SHA-256 verifiers. It is read at startup. All users have the same rights. Clients have 60 seconds to log in.

### TLS

`--tls-cert` (a PEM chain) and `--tls-key` offer TLS to clients that ask for it, and `--require-tls` refuses the others. SCRAM channel binding is not supported.

## Architecture

- **`types` & `encoding`**: SQL scalar types (`BOOLEAN`, `BIGINT`, `DOUBLE PRECISION`, `TEXT`, `DATE`, `TIME`, `TIMESTAMP`, `TIMESTAMPTZ`, `NULL`) and arrays of them, with 3-valued comparison semantics, canonical `KeyValue` ordering/hashing, and order-preserving (memcomparable) binary key encoding across isolated namespaces:
  - `0x01` catalog metadata, table schemas, and rowid sequences
  - `0x02` table rows keyed by primary key tuple
  - `0x03` secondary index entries (`idx_vals || pk_vals`)
  - `0x04` unique index sentinels (non-NULL keys only)
- **`mvcc`**: Snapshot Isolation (default) and Serializable Snapshot Isolation (`BEGIN ISOLATION LEVEL SERIALIZABLE`) with First-Committer-Wins write-write conflict detection, read-write point & range conflict detection (preventing write skew and phantoms), read-your-own-writes overlay, nested savepoints, and automatic commit-history GC.
- **`catalog` & `pg_catalog`**: Transactional schema catalog, with read-only views of it as in PostgreSQL's `pg_catalog` and `information_schema`, supporting `CREATE/DROP TABLE`, `PRIMARY KEY` (with automatic hidden `_rowid` fallback), `UNIQUE` constraints, `DEFAULT`, `NOT NULL`, `ALTER TABLE`, and `CREATE/DROP [UNIQUE] INDEX`.
- **`sql`**: Hand-written lexer, AST, recursive-descent statement parser, and Pratt precedence-climbing expression parser supporting `SELECT`, `INSERT` (with `VALUES` or a query), `UPDATE`, `DELETE`, `RETURNING`, `ON CONFLICT`, `UNION [ALL]`, subqueries, `WITH [RECURSIVE]`, joins, aggregations, `GROUP BY`, `HAVING`, `DISTINCT`, `ORDER BY ... NULLS FIRST/LAST` (by column, expression, aggregate or select-list position), `LIMIT`/`OFFSET`, `CASE`, `CAST`/`::`, `LIKE`, `ILIKE`, regular expressions, `IN`, `ANY`/`ALL`, `BETWEEN`, `EXPLAIN [ANALYZE]`, and transaction/savepoint statements.
- **`planner`**: Binder, rule-based logical optimizer (constant folding & 3VL simplification, filter merging, outer-join-safe predicate pushdown), and physical optimizer (primary key point/range scans, secondary composite index scans, `HashJoin` vs `NestedLoopJoin`).
- **`exec`**: Pull-based Volcano iterator execution engine with 3-valued expression evaluator, iterative `LIKE` matcher, scalar functions (`LOWER`, `UPPER`, `LENGTH`, `ABS`, `COALESCE`, `NULLIF`, `SUBSTR`, `ROUND`, `EXTRACT`, `NOW`), and Halloween-problem-safe `UPDATE`/`DELETE` that use the primary key and secondary indexes to find rows.
- **`db` & `pgwire`**: Thread-safe `Database`/`Session` API (`'I'`, `'T'`, `'E'` transaction states) and multi-threaded PostgreSQL v3.0 wire-protocol server (`sable-server`) supporting Simple Query (`Q`) and Extended Query (`P`/`B`/`D`/`E`/`C`/`H`/`S`) with `$1..$N` parameters, password authentication, TLS and query cancellation.

## SQL and protocol support

### Extended query details

- `Parse` accepts one statement. Parameter types can be declared by OID or left open, in which case they are inferred from the statement (default: `TEXT`), and `Describe` reports them.
- Parameters are read as their type, so `'5.5'` is refused for a `BIGINT` parameter.
- Binary format works for `bool`, `int8`, `float8`, `text`, `date`, `time`, `timestamp`, `timestamptz`, `interval`, `oid`, `name`, `"char"` and arrays of them in both directions, and also for `int2`, `int4`, `float4` and `varchar` parameters and arrays of them. Other declared types can only be sent as text.
- `Execute` can fetch the rows of a portal in parts. The whole result is computed by the first one. What a limited `Execute` leaves is kept like the rows of a cursor, see below. Portals end with their transaction, and with a `ROLLBACK TO` a savepoint from before they were opened.
- Outside of a transaction block, the statements of a pipeline are one transaction, which is committed at `Sync`. An error undoes all of them, and one that only shows at the commit, such as a write conflict (`40001`), is reported in place of the last statement's success or, if the client got that with `Flush` before, at `Sync` and before `ReadyForQuery`. PostgreSQL reports an error at `Sync` in the same way, for example for a deferred foreign key, but psycopg 3 leaves the rest of the answer unread and cannot use the connection again. This happens with PostgreSQL 18 and psycopg 3.3 too, and a server cannot avoid it: the success was already sent, as `Flush` demands. It only concerns connections with `autocommit=True`, since others send `BEGIN`. To fetch results in the middle of its pipelines, use `conn.transaction()`. In a transaction block, any error in the pipeline fails the block.

### COPY and cursors

- `COPY ... FROM STDIN` and `COPY ... TO STDOUT` work with tables, column lists and, for `TO`, queries (also `INSERT`, `UPDATE` and `DELETE` with `RETURNING`). The formats are text, CSV and binary, with the options `FORMAT`, `DELIMITER`, `NULL`, `HEADER [MATCH]`, `QUOTE`, `ESCAPE` and `ENCODING 'UTF8'`, in parentheses or in the older style. Files and programs on the server, `WHERE`, `FREEZE`, `FORCE_*`, `DEFAULT` and `ON_ERROR` are refused (`0A000`).
- `COPY FROM` adds all rows or none. They are held in memory until the commit, and one `COPY` may take about 512 MiB by estimate (`54000`), so larger data has to be split. A single row may have 64 MiB. In Rust, `Session` cannot run `COPY`, because it needs a client.
- `DECLARE name [[NO] SCROLL] CURSOR [WITH | WITHOUT HOLD] FOR query`, `FETCH`, `MOVE` and `CLOSE` work with all directions of PostgreSQL. Only cursors declared with `NO SCROLL` cannot go back (`55000`). `BINARY` is refused (`0A000`). `DECLARE` computes the whole result, so it does not show later changes, also not those of its own transaction.
- Cursors `WITH HOLD` stay after the commit of their transaction, until `CLOSE`, `DISCARD ALL` or the end of the connection.
- A result stays in memory if it takes up to about 4 MiB, and all cursors together up to 64 MiB in one session and 512 MiB in all of them. Other results go to a temporary file as they are computed, see [below](#memory-and-temporary-files).
- So a cursor needs little memory at any time, apart from the transaction with its own changes. The rows that one `FETCH` returns are in memory until they are sent.
- `FETCH`, `MOVE` and `CLOSE` also work on the named portals of the extended protocol, as `forward()` of asyncpg's cursors needs. Portals and cursors share their names (`42P03`), in which upper case only matters in quotes. As in PostgreSQL, portals cannot go back (`55000`). Those of statements without rows are refused (`55000`) and not executed, and so are those of a `FETCH` that has not been executed itself (`0A000`).

### Memory and temporary files

- Each sort, join, `GROUP BY`, `DISTINCT` and recursive query of a statement may take `work_mem` of memory by estimate, and goes on with temporary files if that is not enough. As in PostgreSQL, the default is 4 MB, and one statement can use it several times over: a join that does not fit takes up to about four times as much, and so does a `GROUP BY` with `DISTINCT` or `array_agg` inside.
- `SET work_mem = '64MB'` changes it for a session, `SET LOCAL` for a transaction, and `--work-mem <MB>` of the server or `Database::with_work_mem` in Rust for all sessions. The least is 64 kB. `set_config` refuses it (`0A000`).
- Results are the same with any `work_mem`, including the order of the rows. `EXPLAIN ANALYZE` shows how much a query wrote to temporary files, if anything. `ORDER BY` with a small `LIMIT` needs none.
- The most affected are `WITH RECURSIVE` queries with `UNION` that find many rows more than once, since each of these has to be looked up in the files. If they are slow, raise `work_mem`.
- These still stay in memory: the result of a query that is neither a cursor, a portal that is read in parts nor `COPY TO`, the rows of an `IN (SELECT ...)` or `ARRAY(SELECT ...)`, the elements of a single `array_agg`, and what a transaction changes.
- Temporary files are called `cursor-<number>.tmp`, for queries too, and are in the directory of the database. Only the server can open them, and they go away with the cursor or statement, also if it fails or the server crashes. What a power loss leaves is deleted when the database is opened. Like the database, they are not encrypted. They may take 4 GiB in one session and 16 GiB in all of them, and there can be 64 of them in one session and 256 in all (`54000`). A full disk is reported as `53100`.

### Clients

These drivers were tried for connecting, queries with parameters, transactions, errors and dates: psycopg 3, psycopg2, asyncpg, pg8000 and SQLAlchemy (Python), `pg` and `postgres` (Node.js), pgx and lib/pq (Go), and Npgsql (.NET).

- asyncpg can send and receive arrays of all types here, because it can look up their types. SQLAlchemy with psycopg needs no `use_native_hstore=False` any more, and can list schemas, create and reflect tables with keys, foreign keys, identity columns and indexes, and insert many ORM objects at once. Npgsql was only tried with `Server Compatibility Mode=NoTypeLoading`. The queries that `psql` 16 and 17 send for `\d`, `\dt`, `\di`, `\dn`, `\l` and `\du` are part of the tests, written from knowledge of `psql`, which itself was not tried. Its headings appear in lower case, like all column names in results.
- `SHOW` knows the settings that the server reports on connecting, `work_mem`, and `transaction_isolation`, `transaction_read_only` and their `default_` versions. `work_mem` and the `default_` ones can also be set, with `SET`, `SET SESSION CHARACTERISTICS` or when connecting. `SET` accepts other settings without effect.
- Statements sent together as one simple query are one transaction, unless they contain `BEGIN`, `COMMIT` or `ROLLBACK`. The same goes for a pipeline in the extended protocol, up to `Sync`.
- Transactions can be `READ ONLY`. `READ COMMITTED` and `REPEATABLE READ` both mean Snapshot Isolation.

### System catalogs

- `pg_catalog` has `pg_namespace`, `pg_type`, `pg_class`, `pg_attribute`, `pg_attrdef`, `pg_index`, `pg_constraint`, `pg_sequence`, `pg_sequences`, `pg_depend` (only what is about sequences), `pg_database`, `pg_roles`, `pg_am`, `pg_opclass`, `pg_collation`, `pg_proc` (only the functions of array types), `pg_tables`, `pg_views`, `pg_indexes`, `pg_settings` and `pg_tablespace`. `pg_range`, `pg_enum`, `pg_description`, `pg_inherits`, `pg_auth_members`, `pg_policy`, `pg_statistic_ext`, `pg_publication`, `pg_publication_rel` and `pg_publication_namespace` are always empty. `information_schema` has `schemata`, `tables`, `columns`, `views`, `table_constraints`, `key_column_usage`, `constraint_column_usage`, `referential_constraints` and `sequences`. Some columns of PostgreSQL are missing.
- They are computed when a query reads them, and show the tables that its transaction sees. Writing to them is refused (`42501`).
- Tables of users are in the schema `public`, the only one that can hold them. Names without a schema mean a table of the user, or else one in `pg_catalog`. New tables cannot have the name of a table in `pg_catalog` (`42501`), but one from an older version keeps working. `information_schema` always has to be written.
- Integers in the catalogs are `BIGINT`, and vectors such as `indkey` are arrays that start at 1. Column numbers have no gaps, so they change when an earlier column is dropped. Tables have no row types (`reltype` is 0).
- There is one database and one role, both shown as `sable`. All users can read all catalogs, as they can read all tables.
- These functions exist: `current_schema`, `current_schemas`, `current_setting`, `set_config` (without effect), `format_type`, `to_regclass`, `to_regtype`, `to_regnamespace`, `pg_table_is_visible`, `pg_type_is_visible`, `pg_collation_is_visible`, `pg_get_expr`, `pg_get_indexdef`, `pg_get_constraintdef`, `pg_get_userbyid`, `pg_get_serial_sequence`, `nextval`, `currval`, `lastval`, `setval`, `json_build_object`, `pg_encoding_to_char`, `obj_description`, `col_description`, `shobj_description`, `quote_ident`, `has_database_privilege`, `pg_relation_is_publishable` and `pg_size_pretty`. `pg_table_size`, `pg_database_size`, `pg_get_viewdef` and `pg_get_statisticsobjdef_columns` always return NULL, for "not known". The types `oid`, `name`, `"char"`, `regclass`, `regtype` and `regnamespace` work in expressions, but columns of tables cannot have them. Results of the last three are sent as `TEXT`.

### Arrays

- Columns, parameters and results can be arrays such as `BIGINT[]` of each type that a column can have, with up to 6 dimensions. As in PostgreSQL, the number of dimensions in the type of a column, as in `BIGINT[][]`, has no effect.
- They can be primary keys, `UNIQUE` and indexed, in the order in which they compare: element by element with NULL last, then the shorter one first, then the one with fewer dimensions. Indexes find whole arrays, and do not help `@>`, `&&` or `ANY`.
- They are written `ARRAY[1, NULL]` or `'{1,NULL}'`. An empty `ARRAY[]` needs a cast. Elements are numbered from 1, and literals with other bounds are refused.
- `a[1]`, slices such as `a[2:]`, comparisons, `||`, `@>`, `<@`, `&&`, `ANY` and `ALL` with the six comparison operators, `LIKE`, `ILIKE` and `~`, `ARRAY(SELECT ...)`, `array_length`, `array_ndims`, `array_dims`, `array_lower`, `array_upper`, `cardinality`, `array_append`, `array_prepend`, `array_cat`, `array_remove`, `array_position`, `array_positions`, `array_to_string`, `unnest`, `generate_subscripts`, `array_agg(x ORDER BY y)` and `string_agg` work.
- `UPDATE t SET a[2] = 5` changes one element, and makes the array longer if needed, up to 1,000,000 elements. `SET a[2:3] = '{5,6}'` changes a slice in the same way.
- An untyped literal or NULL next to `||` is an array, as in PostgreSQL, so write `a || 'x'::TEXT`. A parameter there that is NULL adds nothing unless it has a cast.
- `unnest`, `generate_subscripts` and `generate_series` (of integers, up to 1,000,000 rows) can stand in `FROM` with constant arguments, or as a whole item of the select list.
- Older versions cannot read tables with arrays, or arrays in keys, and refuse them with an error. Those that can still refuse a table once a primary key or index of it has held an array with more than one dimension. The first such array changes the definition of the table, so transactions that write to the table at the same time can fail with a conflict (`40001`) that one time. All other tables stay readable. Older versions also fail to list the tables of the database, and to write to those with foreign keys, until the table that they refuse is dropped.

### SQL details

- `INSERT ... ON CONFLICT` takes a column list, `ON CONSTRAINT <index name>` or, for `DO NOTHING`, no target. `DO UPDATE` can use `excluded` and a `WHERE` clause.
- A string literal takes the type of what it is compared with, so `id = '5'` works for a `BIGINT` column and `id = 'x'` is an error (`22P02`). Other comparisons between types that do not fit, such as `BIGINT` with a `TEXT` column or `BOOLEAN` with a number, are refused (`42804`) when the statement is planned.
- `LIKE` and `ILIKE` take `ESCAPE`. Without it the escape character is the backslash, as in PostgreSQL. Older versions had none.
- `~`, `~*`, `!~` and `!~*` read the syntax of PostgreSQL's advanced regular expressions. The time to match grows linearly with the text. Back references, lookahead, lookbehind and the options for other syntaxes are refused (`0A000`), as are patterns of more than 32 KiB or that compile to more than 1 MiB (`2201B`). Letter classes follow Unicode, and `\d` only stands for ASCII digits.
- Operators can be written `OPERATOR(pg_catalog.~)`. `COLLATE` takes `"default"`, `"C"`, `"POSIX"` and `ucs_basic`, which are all the order of the bytes.
- `SERIAL` and `BIGSERIAL` columns and `GENERATED { ALWAYS | BY DEFAULT } AS IDENTITY` get their numbers from a sequence, which is not part of any transaction. So there can be gaps after a rollback, and after a crash, since 32 numbers are reserved at a time. All of these columns are `BIGINT`. Identity columns take options, as in `AS IDENTITY (START 10 INCREMENT 5)`. `OVERRIDING SYSTEM VALUE` and `OVERRIDING USER VALUE` work as in PostgreSQL.
- Foreign keys work with `NO ACTION`, `RESTRICT`, `CASCADE`, `SET NULL` and `SET DEFAULT`, and can be `DEFERRABLE`. `SET CONSTRAINTS` only takes `ALL`. An index on the columns that refer to another table makes changes of that table faster, and is not made automatically. Of two transactions at the same time, one that adds a reference and one that removes its target, one fails with a conflict (`40001`).
- `CREATE`, `ALTER` and `DROP SEQUENCE` work with all options of PostgreSQL, and `ALTER SEQUENCE` with `RENAME TO` too. These statements are part of their transaction, the numbers are not. `ALTER SEQUENCE` also works for the sequences of `SERIAL` and identity columns. `CACHE` only makes the sequence reserve more numbers at a time: sessions do not keep numbers for themselves. After a `RESTART`, transactions that began before it go on with the old numbers. `TEMP` and `UNLOGGED` sequences, `OWNER TO` and `SET` are refused (`0A000`).
- A column can have `DEFAULT nextval('name')`, but not as part of a larger expression, and not with the sequence of an identity column (`0A000`). `DROP SEQUENCE` fails while a default uses the sequence (`2BP01`), and `CASCADE` drops the default. Dropping a table or column also drops the sequences that are `OWNED BY` it. If the default of a `SERIAL` column is dropped or replaced, its sequence stays until the column goes.
- Tables, indexes and sequences share their names (`42P07`). Names that are taken twice in the database of an older version keep working.
- Older versions refuse to read tables with sequences or foreign keys, with an error. Once a database has a sequence made with `CREATE SEQUENCE`, versions without that statement also fail to list its tables. They refuse tables with a `DEFAULT nextval(...)`, and those whose `SERIAL` or identity column has a sequence with options or one that was restarted. A table with a plain `SERIAL` or identity column is stored as before, and older versions can use the whole database again once the new sequences are dropped.
- `VALUES (1, 'a'), (2, 'b')` works as a query of its own, with the columns `column1`, `column2` and so on.
- `INSERT` without a column list can leave out columns at the end, which get their default or NULL.
- `INSERT ... SELECT` reads all its rows before it writes the first one, so it can read from the table that it writes to. The rows are held in memory.
- `x = ANY (...)` and `x <> ALL (...)` take a subquery, `ARRAY[...]`, or an array as a parameter or literal such as `'{1,2,NULL}'`, whose elements are read as the type of `x` unless it has a cast such as `$1::BIGINT[]`. An array can also come from a column.
- Subqueries work as values, in `EXISTS` and `[NOT] IN`, and in `FROM`, and can use columns of the queries around them. One that uses such columns is planned once and runs once for each row. They are refused (`0A000`) in `RETURNING`, `ON CONFLICT` and `DEFAULT`.
- A `WITH` query is planned and run anew at each place that uses it. `WITH` queries that use each other in a chain of more than about 30, or grow too large together, are refused (`54001`). Recursive ones cannot have `ORDER BY` or `LIMIT` inside, or refer to themselves within a subquery. `INSERT`, `UPDATE` and `DELETE` can follow `WITH`, but not be inside it.
- `ALTER TABLE` can `ADD`, `DROP` and `RENAME` columns, `RENAME TO`, and `SET`/`DROP` `DEFAULT` and `NOT NULL`. Adding or dropping a column rewrites all rows in one transaction, which is held in memory. Dropping a column also drops the indexes that contain it. Column types and primary keys cannot be changed.
- `NUMERIC` and `DECIMAL` are still stored as `DOUBLE PRECISION`. So they are also rounded like it when they become integers, with ties going to the even number: `2.5::NUMERIC::INT` is 2, but 3 in PostgreSQL. Only a literal that is cast or stored directly, such as `2.5::INT`, is rounded away from zero as there. Numbers beyond the range of a double, such as `1e400` and `1e-400`, are refused (`22003`), and so are products and quotients that are too small for one.

### Dates and times

- `DATE`, `TIME`, `TIMESTAMP` and `TIMESTAMPTZ` (`TIMESTAMP WITH TIME ZONE`) hold the years 1 to 9999 in microseconds. A precision such as `TIMESTAMP(3)` is accepted but has no effect. `TIME WITH TIME ZONE` is not supported.
- `TIMESTAMPTZ` is stored and shown in UTC. Literals can have `Z`, `UTC` or a fixed offset such as `+02:00`. Named time zones such as `Europe/Paris` are not supported, neither in literals nor in `SET TIME ZONE` (`22023`). A client that asks for another zone when it connects gets a warning, and its session uses UTC. The server also reports `TimeZone` as `UTC`.
- Literals are written in ISO style, `2024-01-31 10:20:30.5+02`. `infinity`, `today` and dates such as `1/31/2024` are not supported.
- `INTERVAL` works in expressions (`now() - INTERVAL '1 day'`), but columns cannot have this type. Intervals can be multiplied by integers only.
- `now()`, `CURRENT_TIMESTAMP`, `LOCALTIMESTAMP`, `CURRENT_DATE`, `CURRENT_TIME` and `LOCALTIME` give the time at which the transaction began, in UTC. `CURRENT_TIME` has no time zone. As a `DEFAULT` they are evaluated at each insert, but cannot be part of a larger expression there.
- `EXTRACT(field FROM x)` and `date_part` return `DOUBLE PRECISION`.
- Databases of older versions open as before. Older versions cannot read tables that use these types.

### Cancelling a query

Cancel requests (Ctrl+C in `psql`) end the running statement with the error `57014`. In Rust, use `Session::cancel_handle`. A statement stops between rows, not in the middle of a single large read from storage, such as the one of `UPDATE` and `DELETE`.

## Testing

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --all-targets
cargo test --workspace --doc
```
