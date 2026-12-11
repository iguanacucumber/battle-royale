#!/bin/sh
# Low-end target bench (UHD 620-class / 2-core): run ON the target machine.
# Dev-machine numbers are recorded in docs/PERF.md and are NOT a substitute.
#
# Usage:  tools/bench_lowend.sh [seconds] [aa_mode]
#   seconds  bench duration (default 10)
#   aa_mode  smaa|taa|fsr1|fxaa|off (default smaa)
#
# Pins to 2 cores (target CPU class), forces Low preset, prints the
# client's [bench] summary (avg/p50/p95/max ms + fps). Fill the GPU-ms
# cells in docs/AA_TEST_PLAN.md from a GPU profiler; this script gives
# frame-time evidence only.
set -eu
cd "$(dirname "$0")/.."
SECONDS_BENCH="${1:-10}"
AA_MODE="${2:-smaa}"
cargo build -q -p client
echo "== bench: ${SECONDS_BENCH}s Low AA=${AA_MODE} (2 cores) =="
if command -v taskset >/dev/null 2>&1; then
  taskset -c 0,1 env BR_PRESET=low BR_AA="$AA_MODE" BR_BENCH_SECONDS="$SECONDS_BENCH" ./target/debug/client
else
  env BR_PRESET=low BR_AA="$AA_MODE" BR_BENCH_SECONDS="$SECONDS_BENCH" ./target/debug/client
fi
