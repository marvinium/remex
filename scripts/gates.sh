#!/usr/bin/env bash
set -uo pipefail
cd "$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

fail=0
step() { printf '\n\033[1m### %s\033[0m\n' "$*"; }
run()  { echo "\$ $*"; "$@" || { fail=1; echo "!!! the gate above is red"; }; }
sum()  { awk '/^test result:/ {p+=$4; f+=$6; if ($0 ~ /FAILED/) bad++} END {printf "passed=%d failed=%d red_binaries=%d\n", p, f, bad+0}'; }

test_gate() {
  cargo test --test "$1" 2>&1 | tail -n 30
  return "${PIPESTATUS[0]}"
}

measure_gate() {
  REMEX_STARTUP_BASELINE=1 cargo test --test startup the_release_binary_ -- --nocapture --test-threads=1 2>&1 \
    | grep -Ev '^ *(Compiling|Finished|Running) |^running |^$'
  return "${PIPESTATUS[0]}"
}

clippy_gate() {
  cargo clippy --all-targets --workspace -- -D warnings -D unreachable_pub
}

if [ "${1:-}" = "--quick" ]; then
  step "quick: zero comments"
  run test_gate no_comments
  step "quick: docs"
  run test_gate doc_lint
  step "quick: cargo check --workspace --all-targets"
  run cargo check --workspace --all-targets
  step "quick: clippy -D warnings -D unreachable_pub"
  run clippy_gate
  if [ -n "${2:-}" ]; then
    step "quick: filtered tests '$2'"
    run cargo test --workspace "$2"
  fi
  echo; echo "quick done (fail=${fail}). Run the full suite without --quick before committing."
  exit $fail
fi

step "0/7 zero comments"
run test_gate no_comments

step "1/7 rustfmt"
run cargo fmt --check

step "2/7 docs"
run test_gate doc_lint

step "3/7 build, release included for the measurements"
run cargo build --workspace
run cargo build --release

step "4/7 test --workspace"
cargo test --workspace -- --skip the_release_binary_ 2>&1 | tee /tmp/remex-gates-workspace.log | sum
workspace_status=${PIPESTATUS[0]}
grep -q 'test result: FAILED' /tmp/remex-gates-workspace.log && { fail=1; echo "!!! red test binaries:"; grep -B2 'test result: FAILED' /tmp/remex-gates-workspace.log | head -20; }
[ "$workspace_status" -ne 0 ] && { fail=1; echo "!!! cargo test exited ${workspace_status}; its last lines:"; tail -n 20 /tmp/remex-gates-workspace.log; }

step "5/7 release binary measurements: startup, RSS, binary size, turn cost, prefix bytes"
run measure_gate

step "6/7 redaction false-positive corpus"
run cargo test --test redaction_corpus

step "7/7 clippy --all-targets --workspace -D warnings -D unreachable_pub"
run clippy_gate

step "per-binary test counts (from the workspace run above)"
awk '
  /^ +Running .*\(.+\) *$/ { n = $0; sub(/.*\(/, "", n); sub(/\) *$/, "", n); sub(/.*\//, "", n); bin = n; next }
  /^test result: / && bin != "" {
    passed = $4; failed = $6; total += passed
    if (passed + failed > 0) { flag = ($3 == "ok.") ? "" : "   <<< RED"; printf "  %-44s %5d passed  %d failed%s\n", bin, passed, failed, flag; rows++ }
    bin = ""
  }
  END { printf "  total %d passed across %d non-empty binaries\n", total, rows }
' /tmp/remex-gates-workspace.log

echo
if [ $fail -eq 0 ]; then echo "==== all gates passed ===="; else echo "==== a gate is red (see above) ===="; fi
exit $fail
