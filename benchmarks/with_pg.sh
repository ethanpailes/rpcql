#!/usr/bin/env bash
# Runs a command against a throwaway PostgreSQL server: benchmarks/with_pg.sh <command> [args...]
# The command sees BENCH_PG_URL, pointing at an empty database named `bench`.
set -euo pipefail

bin="${BENCH_PG_BIN:-$HOME/.pgrx/19.0/pgrx-install/bin}"
port="${BENCH_PG_PORT:-55453}"

if [[ $# -eq 0 ]]; then
    echo "usage: $0 <command> [args...]" >&2
    exit 2
fi

dir="$(mktemp -d)"
cleanup() {
    "$bin/pg_ctl" -D "$dir/data" -m immediate -w stop >/dev/null 2>&1 || true
    rm -rf "$dir"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

"$bin/initdb" -D "$dir/data" -U postgres -A trust -E UTF8 --locale=C --no-sync >"$dir/initdb.log" 2>&1 || {
    cat "$dir/initdb.log" >&2
    exit 1
}

# Durability and background maintenance are off so they do not add noise to the timings.
cat >>"$dir/data/postgresql.conf" <<EOF
listen_addresses = '127.0.0.1'
port = $port
unix_socket_directories = '$dir'
shared_buffers = '256MB'
fsync = off
synchronous_commit = off
full_page_writes = off
autovacuum = off
EOF

"$bin/pg_ctl" -D "$dir/data" -l "$dir/server.log" -w start >/dev/null || {
    cat "$dir/server.log" >&2
    exit 1
}
"$bin/createdb" -h "$dir" -p "$port" -U postgres bench

BENCH_PG_URL="postgres://postgres@127.0.0.1:$port/bench" "$@"
