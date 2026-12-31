#!/usr/bin/env bash
# Runs a command against a throwaway MariaDB container: benchmarks/with_mariadb.sh <command> [args...]
# The command sees BENCH_MYSQL_URL, pointing at an empty database named `bench`.
set -euo pipefail

image="${BENCH_MARIADB_IMAGE:-docker.io/library/mariadb:11.8}"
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

name="rpcql-bench-mariadb-$$-$(date +%s%N)"
cleanup() {
    # Shut down via SQL first so hosts whose AppArmor `mariadbd` profile blocks external signals
    # still exit cleanly before `podman rm`.
    podman exec "$name" mariadb --socket=/run/mysqld/mysqld.sock -u root -e 'SHUTDOWN;' >/dev/null 2>&1 || true
    for _ in $(seq 1 50); do
        if [[ "$(podman inspect -f '{{.State.Running}}' "$name" 2>/dev/null || echo false)" != "true" ]]; then
            break
        fi
        sleep 0.1
    done
    podman rm -f -t 0 "$name" >/dev/null 2>&1 || true
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

# Initialize directly and exec mariadbd (avoids the entrypoint's temporary-server restart and
# matches the direct rootless invocation). Durability is relaxed so commit flushes do not add noise.
boot='set -e
mkdir -p /var/lib/mysql /run/mysqld
chown -R mysql:mysql /var/lib/mysql /run/mysqld
mariadb-install-db --user=mysql --datadir=/var/lib/mysql --auth-root-authentication-method=normal --skip-test-db >/dev/null
cat >/run/mysqld/init.sql <<"SQL"
CREATE USER IF NOT EXISTS '\''root'\''@'\''%'\'' IDENTIFIED BY '\'''\'';
GRANT ALL PRIVILEGES ON *.* TO '\''root'\''@'\''%'\'' WITH GRANT OPTION;
CREATE DATABASE IF NOT EXISTS bench;
FLUSH PRIVILEGES;
SQL
chown mysql:mysql /run/mysqld/init.sql
exec mariadbd --user=mysql --datadir=/var/lib/mysql --socket=/run/mysqld/mysqld.sock \
    --bind-address=0.0.0.0 --port=3306 --skip-name-resolve \
    --character-set-server=utf8mb4 --innodb-buffer-pool-size=256M \
    --innodb-flush-log-at-trx-commit=0 --skip-log-bin --init-file=/run/mysqld/init.sql'

podman run -d --pull=never --name "$name" \
    -p "127.0.0.1:${port}:3306" \
    --tmpfs /var/lib/mysql:rw,noexec,nosuid \
    --tmpfs /run/mysqld:rw,noexec,nosuid \
    --entrypoint bash \
    "$image" -c "$boot" >/dev/null

host_port="$(podman port "$name" 3306/tcp | head -n1 | awk -F: '{print $NF}')"

ready=0
for _ in $(seq 1 150); do
    if podman exec "$name" mariadb --skip-ssl -h 127.0.0.1 -u root -e 'SELECT 1' bench >/dev/null 2>&1; then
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
    echo "error: MariaDB container failed to become ready" >&2
    exit 1
fi

BENCH_MYSQL_URL="mysql://root@127.0.0.1:${host_port}/bench" "$@"
