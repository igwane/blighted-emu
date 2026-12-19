#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
# Runs the sim tests (bins/sim and crates/nw-sim-core, with their local-data tests) in one of
# two groups, each test in its own process (cargo-nextest, profile `sim` of
# .config/nextest.toml), through cargo-low.sh: one build at a time, at the lowest priority, under
# a hard memory cap with no swap, and with a time limit for the whole run.
#   fast  every test but the slow group: the unit tests, the movement tests on the installed
#         runner tables and on the real level's player ground, and the live replays.
#   slow  the slow group (test group `sim-slow`): mob AI on the real ground, quest walks and the
#         retail data scans; once with the mobs' walk map off and once with it on.
# On 2026-12-15 one run of all sim tests took 518 to 4781 s, and one ran 5 h at 16 GB of memory
# and 25 GB of swap: every test read the level files for itself, side by side.
#
# Usage: scripts/sim-tests.sh fast|slow [filterset], for example
#   scripts/sim-tests.sh fast 'test(/rail_jump/)'
# A filterset narrows the group to the tests it also matches.
# The test build runs first, under its own time limit; then the tests run under the limit of
# their group. The owner's limits (2026-12-15): the fast group runs in at most 2 minutes, the
# slow group in at most 15 minutes for each walk map mode.
# Environment:
#   SIM_TESTS_BUILD_LIMIT_S  the most seconds the test build may take (default 900)
#   SIM_TESTS_LIMIT_S        the most seconds one test run may take, the build not included
#                            (default 120 for fast, 900 for slow)
#   CARGO_LOW_*        the settings of cargo-low.sh; the memory cap defaults to 8G with no swap
set -euo pipefail

readonly EXIT_USAGE=2
readonly DEFAULT_BUILD_LIMIT_S=900
readonly FAST_LIMIT_S=120
readonly SLOW_LIMIT_S=900
readonly KILL_AFTER_S=30
readonly MEMORY_HIGH="7G"
readonly MEMORY_MAX="8G"
readonly SWAP_MAX="0"
readonly TEST_THREADS=12
readonly BUILD_JOBS=12
readonly CARGO_PROFILE="sim-test"
readonly NEXTEST_PROFILE="sim"
readonly SLOW_GROUP="group(sim-slow)"
readonly WALK_MAP_VARIABLE="NW_TEST_WALK_MAP"
readonly SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

usage() {
  echo "usage: scripts/sim-tests.sh fast|slow [filterset]" >&2
  exit "$EXIT_USAGE"
}

[[ $# -ge 1 && $# -le 2 ]] || usage
group="$1"
narrow="${2:-all()}"

build_limit_s="${SIM_TESTS_BUILD_LIMIT_S:-$DEFAULT_BUILD_LIMIT_S}"
case "$group" in
  fast) limit_s="${SIM_TESTS_LIMIT_S:-$FAST_LIMIT_S}" ;;
  slow) limit_s="${SIM_TESTS_LIMIT_S:-$SLOW_LIMIT_S}" ;;
  *) usage ;;
esac
export CARGO_LOW_MEMORY_HIGH="${CARGO_LOW_MEMORY_HIGH:-$MEMORY_HIGH}"
export CARGO_LOW_MEMORY_MAX="${CARGO_LOW_MEMORY_MAX:-$MEMORY_MAX}"
export CARGO_LOW_SWAP_MAX="${CARGO_LOW_SWAP_MAX:-$SWAP_MAX}"

# Runs `nextest run` on the sim tests with the extra arguments, stopped after `seconds`.
nextest_run() {
  local seconds="$1"
  shift
  timeout --kill-after="$KILL_AFTER_S" "$seconds" \
    "$SCRIPT_DIR/cargo-low.sh" nextest run \
    -p sim -p nw-sim-core --features sim/local-data --features nw-sim-core/local-data \
    --cargo-profile "$CARGO_PROFILE" --profile "$NEXTEST_PROFILE" \
    --build-jobs "$BUILD_JOBS" "$@"
}

# Builds the test programs, under the build limit.
build_tests() {
  echo "sim-tests: build" >&2
  nextest_run "$build_limit_s" --no-run
}

# Runs the tests of the filterset `filter` that `narrow` matches too, with the mobs' walk map
# `walk_map` (on or off), under the group's limit.
run_tests() {
  local filter="$1" walk_map="$2"
  echo "sim-tests: $filter, walk map $walk_map" >&2
  (
    unset "$WALK_MAP_VARIABLE"
    [[ "$walk_map" == on ]] && export "$WALK_MAP_VARIABLE=1"
    nextest_run "$limit_s" -j "$TEST_THREADS" --no-fail-fast -E "($filter) & ($narrow)"
  )
}

build_tests
case "$group" in
  fast) run_tests "not $SLOW_GROUP" off ;;
  slow)
    status=0
    run_tests "$SLOW_GROUP" off || status=$?
    run_tests "$SLOW_GROUP" on || status=$?
    exit "$status"
    ;;
esac
