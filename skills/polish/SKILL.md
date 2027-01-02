---
name: polish
description: >-
  Run a multi-agent polish pass on rpcql using the native swarm message board:
  isolated-clone crate and cross-crate testers, a type theorist, a language
  designer, Rust/interpreter/SQL performance engineers, a test captain, and a
  perf captain. Expands test coverage, captures reproducible bugs as
  `#[ignore = "BUG: ..."]` tests without fixing them, and records baseline
  benchmarks in `benchmarks/log.jsonl`.
---

# rpcql Polish Pass (Swarm Playbook)

Use this skill to run a repeatable, **read-and-measure-only** polish pass (no bug fixes, no optimizations, no new features). After reviewing the resulting bug inventory, design critiques, and benchmark baseline with the user, fix the chosen batch in a separate pass and re-run this skill to verify progress.

## Core Rules (Repeat in Every Worker Brief)

1. **No fixes, no optimizations, no new features.** Only add tests, benchmarks, or read-only audit reports.
2. **Never modify top-level `README.md`** (human-authored).
3. **Read-only source control only.** Never run `git add`, `git commit`, `git merge`, `git cherry-pick`, `git push`, `git checkout`, or `git reset` in any workspace.
4. **Isolated clones for authors (`workspace: "branch"`).** Every crate tester, interaction tester, and perf engineer gets `workspace: "branch"` so they cannot stomp on one another. Each author still writes to a **disjoint, dedicated file path** (e.g. `<crate>/tests/polish_<scope>_tests.rs`) so captains can synthesize by copying directly into the main workspace (`workspace: "inherit"`) with zero merge conflicts and zero git writes.
   - **Never `kill` a `workspace: "branch"` worker before its captain has copied and verified its files** (`kill` permanently deletes the worker's workspace).
   - If disk is tight or cold builds are slow, point `CARGO_TARGET_DIR` at the main workspace's `target/` directory so workers reuse cached dependency artifacts (builds are always `--offline`).
5. **Failing tests must be `#[ignore = "BUG: ..."]` and compile cleanly.**
   - Every new test representing a real bug must compile without errors, include `#[ignore = "BUG: <concise expected vs actual>"]`, and be **verified to actually fail** under `cargo test --offline ... -- --ignored`.
   - Passing coverage tests stay un-ignored (so `cargo test --offline --workspace` stays green).
   - Never guess away a test bug as a product bug; verify against `SYNTAX.md`, `SEMANTICS.md`, and `ARCHITECTURE.md`.
6. **Zero-dependency benchmarks (offline).** Use `std::time::Instant` and `std::hint::black_box` (no `criterion` or new crates). Emit structured JSON matching `perf-captain`'s schema, and record runs in `benchmarks/log.jsonl` keyed by `<parent_short_commit>-<counter>` (via `benchmarks/record.sh`).
7. **Board etiquette (single shared board).**
   - `@name` is a wakeup doorbell, never a CC. Never spam `@all`.
   - Start final completion posts with `@<next-peer> [done]` (or `@coordinator [done]`).
   - Reference earlier posts by sequence number (`#14`); never copy-paste another worker's report.
8. **Ephemeral Podman containers for live databases.** Use `podman run -d --rm --pull=never -p 127.0.0.1::... --tmpfs ...` (or `benchmarks/with_{pg,mariadb,mysql}.sh`) with a `trap 'podman rm -f ...' EXIT` cleanup handler so runs are reproducible and never collide on ports:
   - PostgreSQL 19: `docker.io/library/postgres:19`
   - MariaDB 11.8: `docker.io/library/mariadb:11.8`
   - MySQL 8.4: `docker.io/library/mysql:8.4`
   - `rpcql-pg-ext` checks still require `LIBCLANG_PATH=/usr/lib/llvm-19/lib CLANG_PATH=/usr/bin/clang-19` and `cargo-pgrx`.

## Pre-Flight Check

Before starting the swarm:
1. Check `git status --short` (confirm the working tree is clean so `workspace: "branch"` clones start from the same state as the main workspace) and record `git rev-parse --short HEAD` for `perf-captain`.
2. Check available models with `swarm{action:"models", all:true}` if mixing models/effort levels (respect the user's explicit model preferences).
3. Load `swarm_pane` if available, name the swarm via `swarm{action:"title", title:"rpcql polish pass"}`, and always spawn `monitor` (loading `swarm_monitor`) if `swarm_monitor` is available. Do not spawn `narrator` when `swarm_pane` is active.

## Wave 1 — Foundation, Design & Crate Testers

Spawn in parallel (readers/captains/monitor on `workspace: "inherit"`; authors on `workspace: "branch"`):

- **`monitor`** (`inherit`, default model): loads `swarm_monitor`; wakes stalled workers only.
- **`type-theorist`** (`inherit`, high/xhigh cross-review model, read-only): audits `rpcql-compiler/src/{infer,checker,exhaust}.rs` and `SEMANTICS.md` for soundness gaps, `Maybe` flattening issues, HM inference/occurs-check/generalization bugs, `InfType::Materialized`, `cast`, `*T` pointers, `First`/`One`, row locking, and `unknown` coercion. Posts `[done]` with severity-ranked findings and concrete repro snippets.
- **`lang-designer`** (`inherit`, high cross-review model, read-only): audits `SEMANTICS.md`, `SYNTAX.md`, `rpcql-compiler/src/{parser,checker}.rs` for orthogonality gaps, accidental feature overlap, inconsistent naming/patterns, `suite` ergonomics, and `query` vs `modify` asymmetries. Include the **Design Taste** principles below in its brief so findings and recommendations align with established repo preferences (do not re-litigate settled tradeoffs unless a new bug breaks them). Posts `[done]` with severity-ranked findings.
- **`perf-captain`** (`inherit`, high model): owns `benchmarks/record.sh`, `benchmarks/README.md`, `benchmarks/log.jsonl`, and any workspace/crate `[[bench]]` wiring. First defines and posts the benchmark JSONL schema (`run_id` = `<parent_short_hash>-<counter>`, `parent_commit`, `timestamp_utc`, `suite`, `name`, `iterations`, `min_ns`, `median_ns`, `p95_ns`, `mean_ns`, optional `notes`) and how harnesses are invoked, then waits for Wave 2 perf engineers.
- **Crate testers** (`branch`, 1 per workspace crate):
  - `test-compiler` → `rpcql-compiler/tests/polish_compiler_tests.rs`
  - `test-interp` → `rpcql-interp/tests/polish_interp_tests.rs`
  - `test-lsp` → `rpcql-lsp/tests/polish_lsp_tests.rs`
  - `test-pg` → `rpcql-pg/tests/polish_pg_tests.rs` (PG port `55450`)
  - `test-mysql` → `rpcql-mysql/tests/polish_mysql_tests.rs` (MariaDB port `33450`; covers `mysql` & `mariadb`)
  - `test-sqlite` → `rpcql-sqlite/tests/polish_sqlite_tests.rs`
  - `test-core` → `rpcql-core/tests/polish_core_tests.rs`
  - `test-gen` → `rpcql-gen/tests/polish_gen_tests.rs`
  - `test-rpcqlc` → `rpcqlc/tests/polish_rpcqlc_tests.rs` (PG `55451`, MariaDB `33451`)
  - `test-rpcql` → `rpcql/tests/polish_rpcql_tests.rs`

Each tester posts a short `[done]` message listing:
- Its clone's absolute path and the exact file(s) it created.
- Coverage areas added (bullet list, for interaction testers to avoid duplication).
- Count of passing tests and count of `#[ignore = "BUG: ..."]` tests (with one line per bug).

### Design Taste (Include in `lang-designer` Brief)

Carry these established design principles forward when evaluating tradeoffs and proposing fixes (do not re-litigate settled tradeoffs unless a real bug breaks them):

- **Stay faithful to the host engine; don't trade away optimal SQL performance for uniformity.** Avoid injecting fixup SQL to paper over dialect differences (e.g. `cast("abc", int)` returning `0` on SQLite/MySQL/MariaDB, MySQL's `affected_rows` = `2` on upsert updates, and default `CLIENT_FOUND_ROWS` off). Gate dialect-specific restrictions via `Capabilities` (e.g. `row_lock_outer_join = false` on PostgreSQL while allowing it on MySQL/MariaDB) rather than clamping every backend to the lowest common denominator. *Exception:* silent error/constraint swallowing (like MySQL `INSERT IGNORE` hiding FK errors) is not acceptable when a direct, clean lowering exists (`ON DUPLICATE KEY UPDATE col = t.col`).
- **Protect query-plan expressibility, especially ordering.** Flag semantics that force unnecessary sorts or subqueries. Preserving `q1`'s order across `filter_join`/`exclude_join` (like `filter`) is accepted because `ORDER BY` stays flat when there is no `limit`/`offset`.
- **Prefer orthogonality over convenience overloads.** Keep the surface small even when a shorthand would save typing (e.g. no `inner_join(o, :id)` overload — keep inline 2-arg predicates + 3-arg projections, and improve the diagnostic instead).
- **Keep names explicit; no wildcards or silent shadowing.** Prefer explicit `import schema::table;` or inline `schema::table` (wildcard `import schema::*;` is intentionally excluded). Reject top-level collisions between explicit imports and `fn`/`query`/`modify`. Apply lookup and alias rules uniformly everywhere (user `type` aliases before dialect scalars in `cast`; module aliases in `suite` `using`/`from`/`import` paths).
- **One uniform syntax rule over context-sensitive hacks.** Prefer uniform raw identifiers (`r#ident`) everywhere rather than allowing bare keywords only in select field positions. Reject ambiguous syntax instead of adding subtle lookahead exceptions: require parentheses when mixing `??` with `||`/`&&`/comparisons, and keep `fn(v) -> Type { ... }` strictly as return type + block (with a helpful hint).
- **Syntax shouldn't mislead about what it accepts.** Avoid empty container syntax when nothing can go inside (e.g. `mod::noop`, not `mod {}`). Reuse existing reserved keywords (`mod::noop`, `schema::...`) or unambiguous contextual keywords (`rowof(expr)` in type position) rather than reserving new words or polluting the global value namespace.
- **Pragmatic ergonomics for scripting, refactoring, and symmetry:**
  - Extracting an expression to a `let` should keep working via usage-site inference when practical (e.g. deferred nullable callback fields like `let p = \u -> u.age > 5;`).
  - Callbacks take a tuple: eta-equivalence `p == \x -> p(x)` should hold (including pair forwarding and tuple indexing).
  - Keep `struct`/`record`/`insert`/`seed` forms symmetric (`table.insert(struct_value)`, `{ ident }` shorthand), and match `modify` returning cardinality to `query` (`.first()` / `.one()`, plus polymorphic `mod::noop` where valid, rejected at compile time for `mod One<S>`).
  - Script-phase vs. query-phase divergence is acceptable when ergonomics strongly justify it: structural 2-valued `==`/`!=` (`unknown == unknown` is `true`) applies in script phase for `struct`, `enum`, `tuple`, `List`, and `()` (rejecting `rel`, `First`, `One`, `mod`, `fn`, `\`), while query-phase `==`/`!=` stays strictly scalar (3VL). In query phase, dialect `scalar_fn_sig` (e.g. MySQL `concat`) may be called even when a script-only list builtin shares the name.
  - Reject obviously invalid literals/types at compile time (e.g. negative literal offsets in `lag`/`lead`, `mod::noop` as `mod One<S>`).
- **Subprocess protocol:** Prefer explicit, session-cached RPCs for pure per-dialect metadata (like `can_cast`) over ignoring dialect restrictions or inflating `info` with eager full-matrix dumps.

## Wave 2 — Interaction Testers & Perf Engineers

Launch once `perf-captain` has posted its schema (`#seq`) and Wave 1 crate testers have posted their coverage summaries (cite those `#seq` numbers in Wave 2 briefs so workers can read them without duplication):

- **Interaction testers** (`branch`):
  - `ix-compiler-interp` → `rpcql-interp/tests/polish_ix_compiler_interp_tests.rs`
  - `ix-interp-backends` → `rpcqlc/tests/polish_ix_backends_tests.rs` (PG `55452`, MariaDB `33452`)
  - `ix-compiler-lsp` → `rpcql-lsp/tests/polish_ix_compiler_lsp_tests.rs`
  - `ix-subprocess` → `rpcqlc/tests/polish_ix_subprocess_tests.rs`
  - `ix-cli-gen` → `rpcql/tests/polish_ix_cli_gen_tests.rs`
  - `ix-ffi-pgext` → `rpcql-pg/tests/polish_ix_pg_ext_tests.rs` and `rpcql-mysql/tests/polish_ix_ffi_tests.rs`
- **Perf engineers** (`branch`, implementing against `perf-captain`'s `#seq` contract):
  - `perf-crates` → Rust crate benchmarks (focus on **LSP latency** + lex/parse/typecheck/lower/codegen)
  - `perf-interp` → `rpcql-interp` execution speed benchmarks
  - `perf-sql-sqlite` → lowered SQL benchmarks on SQLite
  - `perf-sql-pg` → lowered SQL benchmarks on live PG 19 (port `55453`)
  - `perf-sql-mysql` → lowered SQL benchmarks on live MariaDB (port `33453`, covering `mysql` & `mariadb` SQL)

## Wave 3 — Captains' Synthesis & Baseline Recording

- **`test-captain`** (`inherit`, xhigh cross-review model):
  1. Reads all tester `[done]` posts (`#seq`) and inspects every `polish_*_tests.rs` across the clones.
  2. Copies the accepted files into the main workspace (no git writes), checks for duplication or non-orthogonal tests, and removes/deduplicates overlaps (or asks the owning `@tester` if a test is wrong/ambiguous).
  3. Verifies every `#[ignore = "BUG: ..."]` test is a genuine bug (not a test bug or spec misunderstanding).
  4. Runs `cargo test --offline --workspace` (confirming green) and `cargo test --offline --workspace -- --ignored` (confirming every ignored bug test reproduces), or delegates the check if faster.
  5. Posts `@coordinator [done]` with a deduplicated, severity-ranked bug inventory (file, test name, severity, short summary) and a list of files landed.
- **`perf-captain`** (wake with the 5 perf engineers' `#seq` posts):
  1. Inspects all 5 benchmark harnesses in their clones, copies them into the main workspace, and wires them into `benchmarks/record.sh` (and `Cargo.toml` if needed, using zero new dependencies).
  2. Runs `benchmarks/record.sh` once to append the baseline run (`<parent_short_hash>-1`) to `benchmarks/log.jsonl`.
  3. Posts `@coordinator [done]` with the `run_id`, how to re-run, and headline numbers.

## Wrap-Up

1. After both captains confirm `[done]` and all files are copied and verified in the main workspace, `kill` the finished `workspace: "branch"` workers (leaving `monitor` until the end, and posting a plain `[done] <summary>` line with no `@` so `monitor` goes quiet).
2. Present the user with:
   - The deduplicated bug inventory (severity-ranked, linked to `#[ignore = "BUG: ..."]` tests).
   - Key findings from `type-theorist` and `lang-designer`.
   - The recorded benchmark baseline (`run_id` and headline numbers).
   - Wait for the user's decision on which bugs to fix next (never fix them in the polish pass).

## Re-Running After Fixes

In subsequent iterations:
- Fix the user-approved bugs and remove their `#[ignore = "BUG: ..."]` attributes.
- Run `benchmarks/record.sh` to record the next `<parent_short_hash>-<counter>` baseline.
- Re-run this skill; tell testers to inspect existing `polish_*_tests.rs` files first so they push into newly exposed or remaining edge cases rather than repeating prior coverage.
