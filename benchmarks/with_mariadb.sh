#!/usr/bin/env bash
# Runs a command against a throwaway MariaDB server: benchmarks/with_mariadb.sh <command> [args...]
# The command sees BENCH_MYSQL_URL, pointing at an empty database named `bench`.
set -euo pipefail

port="${BENCH_MYSQL_PORT:-33453}"
export PATH="$PATH:/usr/sbin"

if [[ $# -eq 0 ]]; then
    echo "usage: $0 <command> [args...]" >&2
    exit 2
fi

dir="$(mktemp -d)"
server=""
cleanup() {
    if [[ -n "$server" ]]; then
        kill "$server" 2>/dev/null || true
        wait "$server" 2>/dev/null || true
    fi
    rm -rf "$dir"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

mariadb-install-db --no-defaults --datadir="$dir/data" --auth-root-authentication-method=normal \
    --skip-test-db >"$dir/install.log" 2>&1 || {
    cat "$dir/install.log" >&2
    exit 1
}

# Durability is relaxed so commit flushes do not add noise to the timings.
mariadbd --no-defaults --datadir="$dir/data" --socket="$dir/mysql.sock" --pid-file="$dir/mysql.pid" \
    --bind-address=127.0.0.1 --port="$port" --skip-name-resolve \
    --character-set-server=utf8mb4 --innodb-buffer-pool-size=256M \
    --innodb-flush-log-at-trx-commit=0 --skip-log-bin >"$dir/server.log" 2>&1 &
server=$!

client=(mariadb --no-defaults --socket="$dir/mysql.sock" --user=root)
for _ in $(seq 1 150); do
    if "${client[@]}" -e 'SELECT 1' >/dev/null 2>&1; then
        break
    fi
    if ! kill -0 "$server" 2>/dev/null; then
        break
    fi
    sleep 0.2
done
"${client[@]}" -e 'CREATE DATABASE bench' || {
    cat "$dir/server.log" >&2
    exit 1
}

BENCH_MYSQL_URL="mysql://root@127.0.0.1:$port/bench" "$@"
