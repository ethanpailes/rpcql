#!/usr/bin/env bash
# Runs the benchmark suites and appends one run to benchmarks/log.jsonl. See benchmarks/README.md.
set -euo pipefail

usage() {
    cat <<'EOF'
usage: benchmarks/record.sh [options]

  --suite <a,b,...>  only run these suites (default: all)
                     crates, interp, sql-sqlite, sql-pg, sql-mysql
  --filter <substr>  only run benchmarks whose name contains <substr>
  --quick            short measurement time, for smoke tests (implies --no-record)
  --no-record        print the records to stdout instead of appending them to the log
  -h, --help         show this help
EOF
}

die() {
    echo "error: $*" >&2
    exit 1
}

all_suites=(crates interp sql-sqlite sql-pg sql-mysql)

suite_crate() {
    case "$1" in
        crates) echo rpcql-lsp ;;
        interp) echo rpcql-interp ;;
        sql-sqlite) echo rpcql-sqlite ;;
        sql-pg | sql-mysql) echo rpcqlc ;;
        *) return 1 ;;
    esac
}

suites=("${all_suites[@]}")
harness_args=()
record=1
while [[ $# -gt 0 ]]; do
    case "$1" in
        --suite)
            [[ $# -ge 2 ]] || die "--suite needs a value"
            IFS=, read -r -a suites <<<"$2"
            shift
            ;;
        --filter)
            [[ $# -ge 2 ]] || die "--filter needs a value"
            harness_args+=(--filter "$2")
            shift
            ;;
        --quick)
            harness_args+=(--quick)
            record=0
            ;;
        --no-record) record=0 ;;
        -h | --help)
            usage
            exit 0
            ;;
        *)
            usage >&2
            exit 2
            ;;
    esac
    shift
done

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$root"
log="benchmarks/log.jsonl"

for suite in "${suites[@]}"; do
    crate="$(suite_crate "$suite")" || die "unknown suite '$suite'"
    source="$crate/examples/bench_${suite//-/_}.rs"
    [[ -f "$source" ]] || die "suite '$suite' has no harness at $source"
done

# Build everything up front so that a compile error surfaces before any measurement, and so
# that no compilation overlaps a measurement.
for suite in "${suites[@]}"; do
    cargo build --offline --release -p "$(suite_crate "$suite")" --example "bench_${suite//-/_}" >&2
done

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

for suite in "${suites[@]}"; do
    echo "== $suite" >&2
    wrapper=()
    case "$suite" in
        sql-pg) wrapper=(benchmarks/with_pg.sh) ;;
        sql-mysql) wrapper=(benchmarks/with_mariadb.sh) ;;
    esac
    "${wrapper[@]}" cargo run --quiet --offline --release -p "$(suite_crate "$suite")" \
        --example "bench_${suite//-/_}" -- "${harness_args[@]}" >"$tmp/suite.jsonl"

    # Every stdout line must be a well-formed result that belongs to this suite.
    jq -e -n --arg suite "$suite" '
        def ns: type == "number" and . >= 0;
        all(inputs;
            (keys == (["suite", "name", "iterations", "min_ns", "median_ns", "p95_ns", "mean_ns", "notes"] | sort))
            and .suite == $suite
            and (.name | type == "string" and test("^[a-z0-9_]+(/[a-z0-9_]+)+$"))
            and (.iterations | type == "number" and . > 0)
            and (.min_ns | ns) and (.median_ns | ns) and (.p95_ns | ns) and (.mean_ns | ns)
            and (.notes | type == "string"))
    ' "$tmp/suite.jsonl" >/dev/null || die "suite '$suite' printed an invalid result line"
    cat "$tmp/suite.jsonl" >>"$tmp/results.jsonl"
done

[[ -s "$tmp/results.jsonl" ]] || die "no benchmarks ran"

# The lock keeps two concurrent runs from picking the same counter.
exec 9<"$root/benchmarks/record.sh"
flock 9

commit="$(git rev-parse --short HEAD)"
touch "$log"
counter="$(jq -s --arg commit "$commit" '
    [.[] | select(.parent_commit == $commit) | .run_id | split("-") | last | tonumber]
    | (max // 0) + 1' "$log")"
run_id="$commit-$counter"

jq -c --arg run_id "$run_id" --arg commit "$commit" --arg now "$(date -u +%Y-%m-%dT%H:%M:%SZ)" '
    {run_id: $run_id, parent_commit: $commit, timestamp_utc: $now,
     suite, name, iterations, min_ns, median_ns, p95_ns, mean_ns, notes}
' "$tmp/results.jsonl" >"$tmp/records.jsonl"

if [[ "$record" -eq 1 ]]; then
    cat "$tmp/records.jsonl" >>"$log"
    echo "recorded $(wc -l <"$tmp/records.jsonl") results as $run_id in $log" >&2
else
    cat "$tmp/records.jsonl"
    echo "not recorded" >&2
fi
