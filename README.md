# ClickHouseRT — ClickHouse rewritten in Rattle

> **Scope first:** this is **not** a full rewrite of ClickHouse. ClickHouse is a multi-million-line C++ analytical DBMS (MergeTree family, replication, distributed queries, the native protocol, dozens of table engines and functions, a server binary, ...), which no single workspace session could reproduce.
>
> ClickHouseRT is a from-scratch implementation of **ClickHouse's architectural core** — columnar storage, vectorized block-at-a-time execution, a SQL front end, and a `MergeTree`-style storage engine with parts, a sparse primary-key index, min/max pruning, merges and `EXPLAIN` — written in [Rattle](https://github.com/anthropics/rattle), Anthropic's Rust-like systems language open-sourced as a research preview in December 2026. Everything is std-only Rust (~8.6k lines including tests), so it builds and runs today with `cargo`.

## Project status and honest caveats

- Rattle is a research preview: x86-64 Linux only (with AVX2), a bootstrapping build of the compiler is resource-heavy, and it is explicitly not recommended for production.
- The development machine for this project is Windows, so the **Rattle toolchain cannot be built locally**. ClickHouseRT therefore uses Rattle's **Rust dialect** (`.rs` files, which implicitly carry `#![dialect(Rust)]`). The same sources are a valid Rattle crate and plain Rust, so every test and demo below was actually executed with `cargo` / rustc 1.99.1.
- **Rattle-side compilation and verification verdicts have not been run against a real Rattle toolchain yet.** [BUILD.bazel](BUILD.bazel) and `crate_features = ["rattle"]` are prepared according to the official docs and are ready for a Linux + Rattle environment.
- The database is **in-process and in-memory only**: there is no on-disk storage, no server, no client protocol. It is a library (`clickhouse_rt`) plus a demo/shell binary (`clickhouse-rt`).

## What is implemented

### SQL statements

| Statement | Notes |
|---|---|
| `CREATE TABLE [IF NOT EXISTS] [default.]t (col Type, ...) ENGINE = Memory` | Catalog is a single `default` database |
| `CREATE TABLE ... ENGINE = MergeTree() ORDER BY col / (a, b) / tuple() [SETTINGS index_granularity = N, max_parts_before_merge = M]` | `max_parts_before_merge` is ClickHouseRT's synchronous stand-in for ClickHouse's background merge trigger |
| `DROP TABLE [IF EXISTS] t` | |
| `INSERT INTO t [(cols)] VALUES (...), (...)` | Omitted columns receive ClickHouse default values (`0`, `''`) |
| `INSERT INTO t [(cols)] SELECT ...` | Reuses the full SELECT engine |
| `SELECT [DISTINCT] ... FROM ... [INNER JOIN ... ON ...] [WHERE] [GROUP BY] [HAVING] [ORDER BY] [LIMIT ... [OFFSET ...]]` | Also supports `SELECT` without `FROM` |
| `EXPLAIN [PLAN] SELECT ...` | Prints the plan plus pruning statistics and predicate bounds |
| `SHOW TABLES`, `DESCRIBE [TABLE] t` / `DESC t` | `DESCRIBE` returns `name`, `type` |
| `OPTIMIZE TABLE t [FINAL]` | Merges all active MergeTree parts into one |

Multiple statements can be separated with `;` (`Database::execute_script`, `--sql`).

### Types and values

`UInt8/16/32/64`, `Int8/16/32/64`, `Float32/64`, `String` — stored in typed contiguous columns. Casting follows ClickHouse's permissive conversions (`toUInt8`, `toInt64`, ..., `toString`, `CAST(x AS T)`, numeric strings): float-to-integer truncates, out-of-range integers are rejected.

### Expressions and functions

- Operators: `+ - * / %`, unary `+`/`-`, `= != <> < <= > >=`, `AND OR NOT`, `LIKE` (`%`, `_`).
- Scalar functions (vectorized, case-insensitive names): `to<Type>` casts, `toString`, `length`, `lengthUTF8`, `lower`, `upper`, `concat`, `substring` (positive/negative offsets), `position`, `startsWith`, `endsWith`, `like`, `if`, `abs`, `round(x[, digits])`, `floor`, `ceil`, `intdiv`, `modulo`.
- Aggregate functions: `count()`, `count(x)`, `count(DISTINCT x)`, `sum`, `avg`, `min`, `max`, `uniq`, `uniqExact`, `any`, `anyLast`.
- Aliases work in the select list (left to right), `GROUP BY`, `HAVING` and `ORDER BY`; `ORDER BY` also accepts 1-based ordinals.

### Query pipeline

- **Planning:** star expansion (`*`, `t.*`), identifier resolution and normalisation (`alias.column`), alias expansion with cycle detection, aggregate extraction/rewriting, validation (`column is not under an aggregate function and not in GROUP BY`, nested aggregates, unknown functions, ...), join analysis, column pruning, scan planning.
- **Execution:**
  - **Scan** — reads only required columns, emits blocks of at most `max_block_size` rows (default 65536).
  - **Hash join** — `INNER JOIN` on one or more equality keys; additional non-equi `ON` conjuncts become residual filters on joined rows; keys are unified across integer widths/signedness (or `Float64` when mixed with floats).
  - **Filter** — `WHERE` (and non-aggregate `HAVING`) evaluated as a boolean column per block.
  - **Hash aggregation** — group keys are canonical `KeyValue` tuples (all integers normalised to `i128`, floats by canonical bits, `-0.0 == 0.0`, NaN canonicalised); groups are emitted in first-seen order.
  - **HAVING / DISTINCT / ORDER BY / LIMIT / projection** — `DISTINCT` deduplicates projected rows and restricts `ORDER BY` to selected expressions, like ClickHouse; sorts are stable and multi-key with `ASC`/`DESC`.
- **EXPLAIN** prints the expression list, source plan (`ReadFromMergeTree` / `ReadFromMemory` / `HashJoin`), predicate bounds, filters, aggregation, sorting and limit, together with `parts: selected / total`, `granules: selected / total`, `rows_to_read: n / total`.

### Storage engines

| Engine | Behaviour |
|---|---|
| `Memory` | Each INSERT appends one in-memory block; scans read all blocks |
| `MergeTree`-style | Each INSERT creates an immutable **part** sorted by the `ORDER BY` key |

The MergeTree-style engine reproduces the mechanics that make ClickHouse fast to scan:

- **Parts** carry a name like `all_1_5_1` (min block, max block, merge level), full schema columns, per-column `(min, max)` statistics, a sparse primary index (`offsets` = first row of every granule, `marks` = first `ORDER BY` key tuple of every granule, one granule per `index_granularity` rows).
- **Pruning** (driven by `WHERE` conjuncts of the form `column <op> constant`, with literal on either side):
  - *Part pruning* via per-column min/max statistics for any column;
  - *Granule pruning* via binary search over the sparse index marks for the leading `ORDER BY` column;
  - Contradictory bounds read nothing; pruning is conservative (hints over-approximate) and the full `WHERE` filter always runs afterwards;
  - *Column pruning*: scan tasks only carry the columns referenced by the query (e.g. `count()` reads zero columns, `sum(ts)` reads only `ts`).
- **Merges:** when active parts exceed `max_parts_before_merge` (default 4), all parts are merged synchronously into one part with `level = max(level) + 1`, re-sorting rows and rebuilding marks/minmax; `OPTIMIZE TABLE t FINAL` forces the same merge.
- **`ORDER BY tuple()`** keeps insertion order and disables granule pruning, as in ClickHouse.

### Run it

```sh
cargo test          # 70 tests: sql_basic 22, sql_queries 18, storage 14, types_columns 16
cargo run           # scripted showcase demo (hits/users dataset, 240 rows)
cargo run -- --repl # interactive shell over the demo dataset (one statement per line)
cargo run -- --sql "SELECT region, count() AS c FROM hits GROUP BY region ORDER BY c DESC"
```

Sample output from `cargo run` (abridged):

```
ClickHouseRT — a ClickHouse subset written in Rattle's Rust dialect
engines: Memory + MergeTree | vectorised execution | hash aggregation | hash join
...
clickhouse-rt> SELECT region, count() AS requests, sum(bytes) AS total_bytes, round(avg(duration), 1) AS avg_ms FROM hits WHERE status = 200 GROUP BY region ORDER BY total_bytes DESC LIMIT 3
┌─region───┬─requests─┬─total_bytes─┬─avg_ms─┐
│ us-west  │       42 │      292308 │   25.4 │
│ us-east  │       42 │      290526 │   22.9 │
│ ap-south │       42 │      283584 │   26.8 │
└──────────┴──────────┴─────────────┴────────┘
3 row(s) in set  (read 240/240 rows, 4/4 parts, 31/31 granules)
...
clickhouse-rt> EXPLAIN SELECT count() AS rows, sum(bytes) AS total_bytes FROM hits WHERE user_id >= 100 AND user_id < 106
┌─explain────────────────────────────────────────────────────────────────────┐
│ ExpressionList                                                             │
│   rows: UInt64                                                             │
│   total_bytes: UInt64                                                      │
│ ReadFromMergeTree (hits)                                                   │
│   columns: user_id, bytes                                                  │
│   parts: 1 / 4 selected, granules: 2 / 31 selected, rows_to_read: 16 / 240 │
│   predicate_bounds: hits.user_id >= 100 AND hits.user_id < 106             │
│ Filter: hits.user_id >= 100 AND hits.user_id < 106                         │
│ Aggregating                                                                │
│   group_by: (global)                                                       │
│   count(*) -> UInt64                                                       │
│   sum(hits.bytes) -> UInt64                                                │
└────────────────────────────────────────────────────────────────────────────┘
```

### Building with the Rattle compiler

All sources are `.rs` files (Rust dialect) with crate root `src/lib.rs` and binary `src/main.rs`. [BUILD.bazel](BUILD.bazel) declares a `rattle_library` and a `rattle_binary`:

```python
load("@rattle//bazel:rules.bzl", "rattle_binary", "rattle_library")

rattle_library(
    name = "clickhouse_rt",
    deps = ["@rattle//library/std"],
)

rattle_binary(
    name = "clickhouse_rt_bin",
    deps = [":clickhouse_rt"],
    crate_features = ["rattle"],
)
```

1. Build the Rattle compiler from the official `rattle/README.md`.
2. Following the official `rattle/tests/outside/MODULE.bazel`, reference `@rattle` from a Bazel module via `local_path_override`.
3. Run `bazel build //:clickhouse_rt` / `bazel build --output_groups=code //:clickhouse_rt_bin`, or build directly with the `rattle` binary.
4. Run the resulting binary for the showcase demo.

The `rattle` Cargo feature is currently a no-op reserved for Rattle-specific std glue; the code avoids the thread-join API difference that Rattle's std has (execution is single-threaded and deterministic).

## Architecture and source map

| File | ClickHouse concept it corresponds to |
|---|---|
| [src/sql/lexer.rs](src/sql/lexer.rs) | SQL tokenizer (comments, quoted identifiers, escapes) |
| [src/sql/ast.rs](src/sql/ast.rs), [src/sql/parser.rs](src/sql/parser.rs) | SQL AST and recursive-descent parser |
| [src/types.rs](src/types.rs) | `DataType`, `Value`, casts, total ordering, canonical `KeyValue` |
| [src/column.rs](src/column.rs) | `IColumn` family: typed vectors, compare/arithmetic/neg/not, filter/take/slice/concat/cast |
| [src/block.rs](src/block.rs) | `Block`: column names + columns + row count, block operations, identifier resolution |
| [src/eval.rs](src/eval.rs), [src/functions.rs](src/functions.rs) | Expression type inference, vectorized evaluation, scalar function implementations |
| [src/aggregate.rs](src/aggregate.rs) | Aggregate states (`AggState`) and hash `Aggregator` |
| [src/storage/mergetree.rs](src/storage/mergetree.rs) | MergeTree-style parts, sparse primary index marks, min/max stats, pruning, merges, `OPTIMIZE` |
| [src/storage/memory.rs](src/storage/memory.rs) | `Memory` engine blocks |
| [src/storage/mod.rs](src/storage/mod.rs) | `Table`, `Engine`, `ScanTask`/`ScanHints`, columnar scan reader |
| [src/exec/plan.rs](src/exec/plan.rs) | SELECT planner: alias/aggregate rewriting, join planning, column pruning, EXPLAIN rendering |
| [src/exec/hints.rs](src/exec/hints.rs) | Predicate extraction from `WHERE` into `ColumnBound`s |
| [src/exec/join.rs](src/exec/join.rs) | Hash join |
| [src/exec/runner.rs](src/exec/runner.rs) | Pipeline execution: scan → filter → aggregate → distinct/sort → project → limit |
| [src/exec/mod.rs](src/exec/mod.rs) | Statement dispatch, DDL, INSERT VALUES/SELECT, EXPLAIN |
| [src/result.rs](src/result.rs), [src/format.rs](src/format.rs) | `QueryResult`/`QueryStats`, `PrettyCompact`-style rendering |
| [src/lib.rs](src/lib.rs) | `Database` facade (`execute`, `execute_script`, `query`) |
| [src/main.rs](src/main.rs) | Showcase demo, `--repl`, `--sql` |
| [tests/sql_basic.rs](tests/sql_basic.rs), [tests/sql_queries.rs](tests/sql_queries.rs), [tests/storage.rs](tests/storage.rs), [tests/types_columns.rs](tests/types_columns.rs) | Behavioural tests |

### Deliberate simplifications

- Arithmetic result types: `/` always yields `Float64` (like ClickHouse), mixed floats yield `Float64`, any signed integer yields `Int64`, otherwise `UInt64`. Integer overflow wraps instead of raising; integer `%` by zero raises `Division by zero`, float `/` by zero yields `inf`/`nan`.
- `count(x)` equals `count()` because there are no `Nullable` columns.
- `min`/`max` over an empty non-nullable input return the type's default (`0`, `''`); `avg` returns `nan`; `sum` returns `0` — matching ClickHouse.
- `GROUP BY`/`ORDER BY`/`HAVING` expand aliases; `WHERE` does not (use base columns or expressions there).
- Query results are materialised in memory; there is no streaming output, spill, or memory limit.
- MergeTree pruning only extracts conjunctive `column <op> constant` bounds (no `IN`, `BETWEEN`, `OR`, or functions on columns), and granule pruning uses only the leading `ORDER BY` column.
- Reserved words in expressions must be avoided as column names (quoted identifiers are accepted by the lexer but do not bypass this restriction).

## Major gaps compared with ClickHouse

- **No persistence**: no on-disk parts, no WAL, no `data/` directory, no compression/codecs, no storage policy, no backup/restore.
- **No server**: no native/HTTP protocol, no `clickhouse-client`, no users/quotas/access control, no concurrency control or transactions.
- **No distribution**: single process, no clusters, no sharding, no replication, no `Distributed` engine, no ZooKeeper/Keeper coordination.
- **MergeTree family gaps**: only one generic MergeTree-style engine; no `ReplacingMergeTree`, `SummingMergeTree`, `AggregatingMergeTree`, `CollapsingMergeTree`, `ReplicatedMergeTree`, etc.; no `PARTITION BY`, `PRIMARY KEY`, `SAMPLE BY`, `TTL`, projections, skip indexes, mutations (`ALTER TABLE ... UPDATE/DELETE`), lightweight deletes, asynchronous background merges or part-level replication checksums.
- **SQL gaps**: no `ALTER`, `TRUNCATE`, `RENAME`, views, dictionaries, `UNION`, subqueries, CTEs, window functions, `CASE`, `IN`, `BETWEEN`, `IS NULL`, `EXISTS`, `PREWHERE`, `SAMPLE`, `FORMAT`, `SETTINGS` on queries, `WITH ROLLUP/TOTALS`, `LIMIT BY`, `ARRAY JOIN`; only one `INNER JOIN` per query; no `LEFT/RIGHT/FULL/CROSS JOIN`; no `INSERT ... FORMAT`; `EXPLAIN` has a single text form.
- **Type system gaps**: no `Nullable`, `LowCardinality`, `Array`, `Tuple`, `Map`, `Nested`, `Decimal`, `FixedString`, `Date`/`Date32`/`DateTime`/`DateTime64`, `Enum`, `UUID`, `IPv4/IPv6`, `Int128/256`, `UInt128/256`, `Bool` alias, `AggregateFunction`, `SimpleAggregateFunction`.
- **Function library gaps**: ClickHouse ships hundreds of functions; ClickHouseRT implements the small set listed above. No `toString`-style date formatting, no JSON, no regex, no encodings, no hashing, no UDFs.
- **No optimizer beyond predicate/column pruning**: no cost-based planning, no join reordering, no common subexpression elimination, no runtime filters, no `max_threads`-style parallel execution.
- **No system tables** (`system.parts`, `system.query_log`, ...) and no natural/positional join shorthand.

## License

Apache-2.0 (see `Cargo.toml`). ClickHouse itself is Apache-2.0; this project is an independent educational subset and not affiliated with ClickHouse, Inc.
