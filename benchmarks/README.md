# Benchmarks

`benchmarks/record.sh` builds and runs every benchmark suite, then appends the results to
`benchmarks/log.jsonl`.

```bash
benchmarks/record.sh                                # run everything and record it
benchmarks/record.sh --suite interp,sql-pg          # record only some suites
benchmarks/record.sh --suite interp --quick         # smoke test, prints instead of recording
benchmarks/record.sh --filter lsp/ --no-record      # full-length run, prints instead of recording
```

Requirements: `jq`, `flock`, and for the live suites `podman` with the pinned database images
pulled (see [TESTING.md](../TESTING.md)). Cargo always runs `--offline`. If any suite fails,
nothing is recorded.

Run on an otherwise idle machine, and only compare runs from the same machine.

## Suites

| Suite | Harness | Measures |
| --- | --- | --- |
| `crates` | `rpcql-lsp/examples/bench_crates.rs` | LSP request latency; lex, parse, typecheck, compile, codegen |
| `interp` | `rpcql-interp/examples/bench_interp.rs` | script phase execution |
| `sql-sqlite` | `rpcql-sqlite/examples/bench_sql_sqlite.rs` | lowering and lowered SQL on in-memory SQLite |
| `sql-pg` | `rpcqlc/examples/bench_sql_pg.rs` | lowering and lowered SQL on PostgreSQL 19 |
| `sql-mysql` | `rpcqlc/examples/bench_sql_mysql.rs` | lowering and lowered `mysql` and `mariadb` SQL on MariaDB |

Each harness lives in a crate that already depends on everything it needs, so none of them
require `Cargo.toml` changes.

`sql-pg` and `sql-mysql` need a server. `benchmarks/with_pg.sh`, `benchmarks/with_mariadb.sh`, and
`benchmarks/with_mysql.sh` start throwaway Podman containers (`postgres:19`, `mariadb:11.8`, and
`mysql:8.4` with `--tmpfs` data dirs), run a command with `BENCH_PG_URL` or `BENCH_MYSQL_URL` set,
and remove the container on exit:

```bash
cargo run --offline --release -p rpcql-interp --example bench_interp -- --quick
benchmarks/with_pg.sh cargo run --offline --release -p rpcqlc --example bench_sql_pg -- --quick
benchmarks/with_mariadb.sh cargo run --offline --release -p rpcqlc --example bench_sql_mysql -- --quick
```

Host ports default to ephemeral loopback ports, overridable with `BENCH_PG_PORT` and
`BENCH_MYSQL_PORT`. Images are overridable with `BENCH_PG_IMAGE`, `BENCH_MARIADB_IMAGE`, and
`BENCH_MYSQL_IMAGE`.

## Log format

`log.jsonl` is append-only, with one JSON object per benchmark per run and no comment lines.

| Field | Type | Meaning |
| --- | --- | --- |
| `run_id` | string | `<parent_commit>-<counter>`, shared by every record of one `record.sh` run |
| `parent_commit` | string | `git rev-parse --short HEAD` when the run was recorded |
| `timestamp_utc` | string | when the run was recorded, `YYYY-MM-DDTHH:MM:SSZ` |
| `suite` | string | suite name from the table above |
| `name` | string | `group/case` or `group/case/size`, using `[a-z0-9_]` in each part |
| `iterations` | integer | timed operations in total |
| `min_ns` | number | fastest sample |
| `median_ns` | number | median sample |
| `p95_ns` | number | 95th percentile sample (nearest rank) |
| `mean_ns` | number | mean of all samples |
| `notes` | string | input size, server version, or `""` |

All times are nanoseconds per operation. Fast operations are timed in batches, and then a sample
is the batch average, so `min_ns` and `p95_ns` describe batches rather than single calls.

A run is keyed by the parent commit because a patch cannot contain its own hash. The counter
starts at 1 for each parent commit. A run therefore measures the parent commit plus whatever was
uncommitted at the time, which is normally the patch that adds the records.

Compare two runs:

```bash
jq -rs --arg a e23ae97-1 --arg b e23ae97-2 '
  (map(select(.run_id == $a)) | INDEX("\(.suite) \(.name)")) as $old
  | .[] | select(.run_id == $b) | "\(.suite) \(.name)" as $key
  | select($old[$key])
  | [$key, $old[$key].median_ns, .median_ns, (.median_ns / $old[$key].median_ns * 100 | round)]
  | @tsv' benchmarks/log.jsonl | sort -t"$(printf '\t')" -k4,4n
```

The last column is the new median as a percentage of the old one.

## Writing a harness

Include the shared helper, which has no dependencies and handles arguments, sampling, and output:

```rust
#[path = "../../benchmarks/harness.rs"]
mod harness;

fn main() {
    let mut suite = harness::Suite::from_args("interp");

    // Fast, repeatable work. Batched automatically.
    suite.bench("group/case", "notes", || work());

    // Work that needs untimed setup or teardown around every call.
    suite.bench_with(
        "group/other_case",
        "notes",
        &mut conn,
        |conn| begin(conn),
        |conn, input| execute(conn, input),
        |conn, output| rollback(conn, output),
    );
}
```

The contract `record.sh` relies on:

- Arguments are `[--quick] [--filter <substring>]`.
- Stdout has only result lines: one JSON object with exactly `suite`, `name`, `iterations`,
  `min_ns`, `median_ns`, `p95_ns`, `mean_ns`, and `notes`. `record.sh` adds `run_id`,
  `parent_commit`, and `timestamp_utc`. Everything else goes to stderr.
- A failure exits nonzero.

Conventions:

- Names are permanent, since they are the key for comparing runs. If a benchmark's input or
  workload changes, give it a new name.
- Inputs are deterministic and do not depend on `--quick`.
- Check each benchmark's result once (e.g. the row count) before timing it.

### SQL suites

The three SQL suites share a dataset and case names so their results line up. Load the tables with
these values, for `id` starting at 1, then run `ANALYZE`:

| Table | Rows | Columns |
| --- | --- | --- |
| `customers` | 10,000 | `id` primary key, `name` = `'customer ' + id`, nullable `region` = null if `id % 10 = 0`, else `'r' + (id % 8)` |
| `orders` | 100,000 | `id` primary key, `customer_id` = `(id * 31) % 10000 + 1` (indexed), `status` = `open`, `paid`, `shipped`, `cancelled` for `id % 13` = 0, 1–6, 7–10, 11–12, `total` = `(id * 7919) % 10007` |

Groups:

- `lower/<case>`: from a compiled module and arguments to SQL text and parameters, with no database.
- `exec/<case>`: executing the lowered SQL and fetching every row. The statement is prepared once,
  outside the measurement.
- `raw/<case>`: the same for equivalent handwritten SQL, as the reference for `exec/<case>`.

`sql-mysql` uses the `mariadb` dialect for these, and `exec_mysql/<case>` and `lower_mysql/<case>`
for cases where the `mysql` dialect lowers to different SQL.

Cases:

| Case | Query |
| --- | --- |
| `point_lookup` | one order by `id` |
| `filter_sort_limit` | `paid` orders with `total >= 5000`, sorted by `total` descending then `id`, limit 50 |
| `in_list_100` | orders whose `id` is in a list of 100 |
| `join_group` | order count and sum of `total` per customer `region` |
| `window_top3` | the 3 highest-`total` orders of each customer |
| `filter_join` | customers with at least one `open` order |
| `exclude_join` | customers with no `open` order |
| `insert_one` | insert one order |
| `update_by_id` | update one order's `status` |
| `update_from_join` | set `status` on orders of customers in one `region` |
| `delete_by_customer` | delete one customer's orders |

Writes run in a transaction that starts in `setup` and rolls back in `teardown`. Suites may add
cases of their own.
