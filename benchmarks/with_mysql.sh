#!/usr/bin/env bash
# Runs a command against a throwaway MySQL container: benchmarks/with_mysql.sh <command> [args...]
# The command sees BENCH_MYSQL_URL, pointing at an empty database named `bench`.
set -euo pipefail

image="${BENCH_MYSQL_IMAGE:-docker.io/library/mysql:8.4}"
port="${BENCH_MYSQL_PORT:-}"

if [[ $# -eq 0 ]]; then
    echo "usage: $0 <command> [args...]" >&2
    exit 2
fi

if ! command -v podman >/dev/null 2>&1; then
    echo "error: podman is required (see TESTING.md)" >&2
    exit 1
fi
if ! podman image exists "$image"; then
    echo "error: container image '$image' not found; run: podman pull $image" >&2
    exit 1
fi

name="rpcql-bench-mysql-$$-$(date +%s%N)"
cleanup() {
    podman rm -f -t 0 "$name" >/dev/null 2>&1 || true
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

# Durability is relaxed so commit flushes do not add noise to the timings.
podman run -d --pull=never --name "$name" \
    -p "127.0.0.1:${port}:3306" \
    -e MYSQL_ALLOW_EMPTY_PASSWORD=1 \
    -e MYSQL_DATABASE=bench \
    --tmpfs /var/lib/mysql:rw,noexec,nosuid \
    "$image" \
    --skip-name-resolve \
    --character-set-server=utf8mb4 \
    --innodb-buffer-pool-size=256M \
    --innodb-flush-log-at-trx-commit=0 \
    --skip-log-bin >/dev/null

host_port="$(podman port "$name" 3306/tcp | head -n1 | awk -F: '{print $NF}')"

ready=0
for _ in $(seq 1 200); do
    if podman exec "$name" mysql -h 127.0.0.1 -u root -e 'SELECT 1' bench >/dev/null 2>&1; then
        ready=1
        break
    fi
    if [[ "$(podman inspect -f '{{.State.Running}}' "$name" 2>/dev/null || echo false)" != "true" ]]; then
        break
    fi
    sleep 0.25
done
if [[ "$ready" -ne 1 ]]; then
    podman logs "$name" >&2 || true
    echo "error: MySQL container failed to become ready" >&2
    exit 1
fi

BENCH_MYSQL_URL="mysql://root@127.0.0.1:${host_port}/bench" "$@"
