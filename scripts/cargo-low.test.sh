#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
# Tests for cargo-low.sh.
set -euo pipefail

# cargo-low.sh wraps cargo in flock and ionice, both Linux-only. Skip where they are
# missing so the suite passes on non-Linux dev machines; Linux CI still covers it.
if ! command -v flock >/dev/null 2>&1 || ! command -v ionice >/dev/null 2>&1; then
  echo "SKIP: cargo-low.sh needs flock and ionice, which are not available here"
  exit 0
fi

readonly SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
readonly LOW_SCRIPT="$SCRIPT_DIR/cargo-low.sh"
readonly EXIT_OK=0
readonly EXIT_USAGE=2
readonly LOWEST_NICE=19
readonly TEST_MEMORY_MAX_BYTES=67108864
readonly TEST_SWAP_MAX_BYTES=0
readonly OVER_CAP_BYTES=268435456

work_dir="$(mktemp -d)"
trap 'rm -rf "$work_dir"' EXIT

# A stand-in for cargo: it writes its arguments and its nice value.
fake_cargo="$work_dir/fake-cargo"
cat > "$fake_cargo" <<'EOF'
#!/usr/bin/env bash
echo "args: $*"
echo "nice: $(nice)"
EOF
chmod +x "$fake_cargo"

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

actual=0
"$LOW_SCRIPT" >/dev/null 2>&1 || actual=$?
expect "no arguments is a usage error" "$([[ "$actual" -eq "$EXIT_USAGE" ]] && echo yes)"

for scope in 0 1; do
  output="$(CARGO_LOW_SCOPE="$scope" CARGO_LOW_CARGO="$fake_cargo" \
    CARGO_LOW_LOCK="$work_dir/lock" "$LOW_SCRIPT" build --release -p sim)" || actual=$?
  expect "scope $scope: the arguments pass through" \
    "$([[ "$output" == *"args: build --release -p sim"* ]] && echo yes)"
  expect "scope $scope: cargo runs at the lowest priority" \
    "$([[ "$output" == *"nice: $LOWEST_NICE"* ]] && echo yes)"
done
expect "the lock file is made" "$([[ -e "$work_dir/lock" ]] && echo yes)"

# The memory caps need a user systemd; without one the script runs with no memory group.
if systemctl --user show-environment >/dev/null 2>&1 && command -v systemd-run >/dev/null; then
  # A stand-in for cargo that writes the caps of its own memory group.
  caps_cargo="$work_dir/caps-cargo"
  cat > "$caps_cargo" <<'EOF2'
#!/usr/bin/env bash
group="/sys/fs/cgroup$(sed -n 's/^0:://p' /proc/self/cgroup)"
echo "max: $(cat "$group/memory.max")"
echo "swap: $(cat "$group/memory.swap.max")"
EOF2
  chmod +x "$caps_cargo"
  output="$(CARGO_LOW_MEMORY_MAX="$TEST_MEMORY_MAX_BYTES" CARGO_LOW_SWAP_MAX="$TEST_SWAP_MAX_BYTES" \
    CARGO_LOW_CARGO="$caps_cargo" CARGO_LOW_LOCK="$work_dir/lock" "$LOW_SCRIPT" test)"
  expect "the hard memory cap is set" \
    "$([[ "$output" == *"max: $TEST_MEMORY_MAX_BYTES"* ]] && echo yes)"
  expect "the swap cap is set" "$([[ "$output" == *"swap: $TEST_SWAP_MAX_BYTES"* ]] && echo yes)"

  # A stand-in for a hung test run that grows past the hard cap.
  greedy_cargo="$work_dir/greedy-cargo"
  cat > "$greedy_cargo" <<EOF2
#!/usr/bin/env bash
exec python3 -c 'data = bytearray($OVER_CAP_BYTES); print("not stopped")'
EOF2
  chmod +x "$greedy_cargo"
  actual=0
  output="$(CARGO_LOW_MEMORY_MAX="$TEST_MEMORY_MAX_BYTES" CARGO_LOW_SWAP_MAX="$TEST_SWAP_MAX_BYTES" \
    CARGO_LOW_CARGO="$greedy_cargo" CARGO_LOW_LOCK="$work_dir/lock" "$LOW_SCRIPT" test 2>&1)" \
    || actual=$?
  expect "a run past the hard cap is stopped" \
    "$([[ "$actual" -ne "$EXIT_OK" && "$output" != *"not stopped"* ]] && echo yes)"
else
  echo "SKIP: the memory caps (no user systemd)"
fi

if [[ "$failures" -ne 0 ]]; then
  echo "$failures test(s) failed"
  exit 1
fi
exit "$EXIT_OK"
