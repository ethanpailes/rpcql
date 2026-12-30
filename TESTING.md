# Testing `rpcql`

## Workspace tests (no external database required)

Run the full workspace test suite from the repository root:

```bash
cargo test
```

This tests `rpcql-core`, `rpcql-compiler` (including the AST pretty-print/parse `proptest`),
`rpcql-interp`, `rpcql-sqlite` (using bundled SQLite), `rpcql-pg` (offline DDL interpreter, SQL
lowering checked with `sqlparser`, JSON argument codec, schema verification, and SQL wrapper
codegen), and `rpcql-cli`.

`rpcql-pg-ext` is excluded from the root Cargo workspace so `cargo test` runs without `cargo-pgrx`
or PostgreSQL.

## PostgreSQL extension tests (`rpcql-pg-ext`)

The PostgreSQL extension uses [`pgrx`](https://github.com/pgcentralfoundation/pgrx).

### Prerequisites

1. **System build dependencies (Debian/Ubuntu)** for building a `pgrx`-managed PostgreSQL 19
   instance and running `pgrx-pg-sys` `bindgen`:

   ```bash
   sudo apt install build-essential pkg-config perl bison flex \
     libreadline-dev zlib1g-dev libicu-dev clang libclang-dev
   ```

   *(If you skip `libicu-dev`, pass `--configure-flag=--without-icu` to `cargo pgrx init` below.
   `pgrx-bindgen` requires `clang` and `libclang` to share the same major version; if Debian has an
   older `clang-<N>` alongside a newer `libclang-dev`, either install the matching `clang` or set
   `LIBCLANG_PATH=/usr/lib/llvm-<N>/lib CLANG_PATH=/usr/bin/clang-<N>` when running `cargo pgrx`.)*

2. **`cargo-pgrx`** matching the exact `pgrx` version pinned in `rpcql-pg-ext/Cargo.toml`
   (currently `0.20.1`):

   ```bash
   cargo install --locked cargo-pgrx --version 0.20.1
   ```

### Initialize `pgrx`

Download and build a user-owned PostgreSQL 19 under `~/.pgrx`:

```bash
cargo pgrx init --pg19=download
```

Using a `pgrx`-managed build is recommended over pointing at a system `pg_config` (e.g.
`/usr/bin/pg_config`): `cargo pgrx test` runs `cargo pgrx install` into `pkglibdir`, so a system
package also requires `postgresql-server-dev-19` and write access / `sudo` for
`/usr/lib/postgresql/19/lib`.

### Run the extension tests

```bash
cd rpcql-pg-ext
cargo pgrx test pg19
```

`rpcql-pg-ext/Cargo.toml` also defines `pg15`–`pg19` features if you want to target another
supported PostgreSQL major version initialized in `~/.pgrx`.

## Fuzzing

The standalone `cargo-fuzz` package in `fuzz/` requires a nightly toolchain and `cargo-fuzz`:

```bash
cargo +nightly fuzz run ast_roundtrip
cargo +nightly fuzz run parse_no_panic
```
