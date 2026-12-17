#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/../.."

if [[ ! -r /proc/self/smaps_rollup ]]; then
    echo "The runtime comparison requires Linux with /proc/self/smaps_rollup." >&2
    exit 1
fi

work=$(mktemp -d "${TMPDIR:-/tmp}/kettlecorn-compare.XXXXXX")
trap 'rm -rf -- "$work"' EXIT

export KETTLECORN_BENCH_WORK="$work"
elixir bench/compare/payload.exs
node bench/compare/timing.mjs

(
    export MIX_ENV=bench
    printf '\nIdle memory\n'
    mix run bench/memory.exs
    mix run bench/compare/memory.exs
)
MIX_ENV=bench mix run bench/compare/forks.exs
