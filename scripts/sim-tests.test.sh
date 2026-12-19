#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
# Tests for sim-tests.sh.
set -euo pipefail

# sim-tests.sh runs cargo through cargo-low.sh, which wraps it in flock and ionice (both
# Linux-only), under timeout. Skip where any is missing so the suite passes on non-Linux dev
# machines; Linux CI still covers it.
if ! command -v flock >/dev/null 2>&1 || ! command -v ionice >/dev/null 2>&1 || ! command -v timeout >/dev/null 2>&1; then
  echo "SKIP: sim-tests.sh needs flock, ionice and timeout, which are not available here"
  exit 0
fi

readonly SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
readonly SIM_TESTS="$SCRIPT_DIR/sim-tests.sh"
readonly EXIT_USAGE=2
readonly EXIT_TIMEOUT=124
readonly SHORT_LIMIT_S=1
readonly FAST_LIMIT_S=120
readonly SLOW_LIMIT_S=900
readonly BUILD_LIMIT_S=900
readonly HANG_S=30
readonly DEFAULT_MEMORY_MAX="8G"
readonly DEFAULT_SWAP_MAX="0"

work_dir="$(mktemp -d)"
trap 'rm -rf "$work_dir"' EXIT

# A stand-in for cargo: it writes its arguments, the walk map variable and the memory caps.
fake_cargo="$work_dir/fake-cargo"
cat > "$fake_cargo" <<'EOF'
#!/usr/bin/env bash
echo "args: $*"
echo "walk map: ${NW_TEST_WALK_MAP:-off}"
echo "caps: ${CARGO_LOW_MEMORY_MAX} ${CARGO_LOW_SWAP_MAX}"
EOF
chmod +x "$fake_cargo"

# A stand-in for a hung test run.
hung_cargo="$work_dir/hung-cargo"
cat > "$hung_cargo" <<EOF
#!/usr/bin/env bash
sleep $HANG_S
EOF
chmod +x "$hung_cargo"

# A stand-in for cargo whose build ends at once and whose test run hangs.
hung_run_cargo="$work_dir/hung-run-cargo"
cat > "$hung_run_cargo" <<EOF
#!/usr/bin/env bash
[[ " \$* " == *" --no-run "* ]] && exit 0
sleep $HANG_S
EOF
chmod +x "$hung_run_cargo"

# A stand-in for timeout that writes its time limit, then runs the real one.
fake_bin="$work_dir/bin"
mkdir -p "$fake_bin"
real_timeout="$(command -v timeout)"
cat > "$fake_bin/timeout" <<EOF
#!/usr/bin/env bash
limit="\${@: -\$((\$# - 1)):1}"
echo "limit: \$limit"
exec "$real_timeout" "\$@"
EOF
chmod +x "$fake_bin/timeout"

failures=0

expect() {
  local name="$1" ok="$2"
  if [[ "$ok" == yes ]]; then
    echo "PASS: $name"
  else
    echo "FAIL: $name"
    failures=$((failures + 1))
  fi
}

run() {
  CARGO_LOW_SCOPE=0 CARGO_LOW_LOCK="$work_dir/lock" "$SIM_TESTS" "$@"
}

actual=0
run >/dev/null 2>&1 || actual=$?
expect "no group is a usage error" "$([[ "$actual" -eq "$EXIT_USAGE" ]] && echo yes)"

actual=0
run medium >/dev/null 2>&1 || actual=$?
expect "an unknown group is a usage error" "$([[ "$actual" -eq "$EXIT_USAGE" ]] && echo yes)"

actual=0
run fast 'test(/a/)' 'test(/b/)' >/dev/null 2>&1 || actual=$?
expect "more than one filterset is a usage error" \
  "$([[ "$actual" -eq "$EXIT_USAGE" ]] && echo yes)"

output="$(NW_TEST_WALK_MAP=1 CARGO_LOW_CARGO="$fake_cargo" run fast 2>/dev/null)"
expect "fast runs every test but the slow group" \
  "$([[ "$output" == *"--profile sim"*"-E (not group(sim-slow)) & (all())"* ]] && echo yes)"

output="$(CARGO_LOW_CARGO="$fake_cargo" run fast 'test(/jump/)' 2>/dev/null)"
expect "a filterset narrows the group" \
  "$([[ "$output" == *"-E (not group(sim-slow)) & (test(/jump/))"* ]] && echo yes)"
expect "fast runs with the walk map off" "$([[ "$output" == *"walk map: off"* ]] && echo yes)"
expect "fast runs on the sim-test build" \
  "$([[ "$output" == *"nextest run"*"--cargo-profile sim-test"* ]] && echo yes)"
expect "the memory cap defaults to 8G with no swap" \
  "$([[ "$output" == *"caps: $DEFAULT_MEMORY_MAX $DEFAULT_SWAP_MAX"* ]] && echo yes)"

output="$(CARGO_LOW_CARGO="$fake_cargo" run slow 2>/dev/null)"
expect "slow runs the slow group" \
  "$([[ "$output" == *"-E (group(sim-slow)) & (all())"* ]] && echo yes)"
expect "slow runs with the walk map off, then on" \
  "$([[ "$output" == *"walk map: off"*"walk map: 1"* ]] && echo yes)"

output="$(CARGO_LOW_CARGO="$fake_cargo" run fast 2>/dev/null)"
expect "the test build runs before the tests" \
  "$([[ "$output" == *"nextest run"*"--no-run"*"-E (not group(sim-slow))"* ]] && echo yes)"

output="$(PATH="$fake_bin:$PATH" CARGO_LOW_CARGO="$fake_cargo" run fast 2>/dev/null)"
expect "the build and the fast run have their own limits" \
  "$([[ "$output" == *"limit: $BUILD_LIMIT_S"*"limit: $FAST_LIMIT_S"* ]] && echo yes)"

output="$(PATH="$fake_bin:$PATH" CARGO_LOW_CARGO="$fake_cargo" run slow 2>/dev/null)"
expect "each slow run has the slow limit" \
  "$([[ "$output" == *"limit: $BUILD_LIMIT_S"*"limit: $SLOW_LIMIT_S"*"limit: $SLOW_LIMIT_S"* ]] \
    && echo yes)"

actual=0
SIM_TESTS_LIMIT_S="$SHORT_LIMIT_S" CARGO_LOW_CARGO="$hung_run_cargo" run fast >/dev/null 2>&1 \
  || actual=$?
expect "a test run past its time limit is stopped" \
  "$([[ "$actual" -eq "$EXIT_TIMEOUT" ]] && echo yes)"

actual=0
SIM_TESTS_BUILD_LIMIT_S="$SHORT_LIMIT_S" CARGO_LOW_CARGO="$hung_cargo" run fast >/dev/null 2>&1 \
  || actual=$?
expect "a build past its time limit is stopped" \
  "$([[ "$actual" -eq "$EXIT_TIMEOUT" ]] && echo yes)"

if [[ "$failures" -ne 0 ]]; then
  echo "$failures failed"
  exit 1
fi
echo "all passed"
