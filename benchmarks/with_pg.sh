#!/usr/bin/env bash
# Runs a command against a throwaway PostgreSQL container: benchmarks/with_pg.sh <command> [args...]
# The command sees BENCH_PG_URL, pointing at an empty database named `bench`.
set -euo pipefail

image="${BENCH_PG_IMAGE:-docker.io/library/postgres:19}"
port="${BENCH_PG_PORT:-}"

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

name="rpcql-bench-pg-$$-$(date +%s%N)"
cleanup() {
    podman rm -f -t 0 "$name" >/dev/null 2>&1 || true
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

# Durability and background maintenance are off so they do not add noise to the timings.
podman run -d --pull=never --name "$name" \
    -p "127.0.0.1:${port}:5432" \
    -e POSTGRES_HOST_AUTH_METHOD=trust \
    -e POSTGRES_USER=postgres \
    -e POSTGRES_DB=bench \
    -e POSTGRES_INITDB_ARGS="--encoding=UTF8 --locale=C --no-sync" \
    --tmpfs /var/lib/postgresql:rw,noexec,nosuid \
    "$image" \
    -c shared_buffers=256MB \
    -c fsync=off \
    -c synchronous_commit=off \
    -c full_page_writes=off \
    -c autovacuum=off >/dev/null

host_port="$(podman port "$name" 5432/tcp | head -n1 | awk -F: '{print $NF}')"

ready=0
for _ in $(seq 1 150); do
    if podman exec "$name" pg_isready -h 127.0.0.1 -U postgres -d bench >/dev/null 2>&1; then
        ready=1
        break
    fi
    if [[ "$(podman inspect -f '{{.State.Running}}' "$name" 2>/dev/null || echo false)" != "true" ]]; then
        break
    fi
    sleep 0.2
done
if [[ "$ready" -ne 1 ]]; then
    podman logs "$name" >&2 || true
    echo "error: PostgreSQL container failed to become ready" >&2
    exit 1
fi

BENCH_PG_URL="postgres://postgres@127.0.0.1:${host_port}/bench" "$@"
