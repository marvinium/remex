#!/usr/bin/env bash
set -euo pipefail

print_usage() {
    cat <<'EOF'

real-model-smoke.sh — run Remex's console against a REAL model, once, on purpose.

What a PASS means here
----------------------
Exactly the two checks this script runs, no more. Every check prints the claim it is making before it runs
and the evidence it accepted afterwards, so a PASS can be audited line by line in the transcript.

What this covers
----------------
A real turn and a real tool call, each in the console under a pseudo-terminal. The prompt goes
in as the first message; once the console reports the turn settled (OSC 7501), the driver sends
Ctrl-D so the console quits.

Nothing is faked and nothing is inferred: check 2 checks the file itself. A check whose evidence
is only the model's own report that it finished would be the same silent non-verification this
script exists to prevent.

Isolation
---------
The project is a throwaway git repo under a temp directory; `XDG_DATA_HOME` is redirected there
too, so sessions and input history live under the temp root and the user's real data is never
touched.
`XDG_CONFIG_HOME` is deliberately NOT redirected: the user's own config (provider, `base_url`)
still applies, because the point is to reach the provider the user actually has.

Which model
-----------
Remex runs the default model from the user's config and reads its key itself; --model ID passes
through as Remex's --model, for example PROVIDER/ID.

Cost
----
Real tokens on the user's real key: two short tasks.

Usage
-----
  scripts/real-model-smoke.sh [--model ID] [--out DIR] [--no-build]

Exit codes: 0 = every check passed · 1 = a check failed.
EOF
}

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
TIMESTAMP="$(date +%Y%m%d-%H%M%S)"
OUT_DIR="${TMPDIR:-/tmp}/remex-real-model-smoke-$TIMESTAMP"

MODEL=""
DO_BUILD=1

while [ $# -gt 0 ]; do
    case "$1" in
        --model)    MODEL="${2:-}"; shift 2 ;;
        --out)      OUT_DIR="${2:-}"; shift 2 ;;
        --no-build) DO_BUILD=0; shift ;;
        -h|--help)
            print_usage
            exit 0
            ;;
        *) echo "unknown argument: $1 (try --help)" >&2; exit 1 ;;
    esac
done

mkdir -p "$OUT_DIR"
TRANSCRIPT="$OUT_DIR/transcript.txt"
SUMMARY="$OUT_DIR/summary.txt"
: >"$TRANSCRIPT"

say() { printf '%s\n' "$*" | tee -a "$TRANSCRIPT"; }
rule() { say "-----------------------------------------------------------------------------"; }

PASSED=(); FAILED=()
pass() { PASSED+=("$1"); say "  RESULT: PASS — $2"; }
fail() { FAILED+=("$1"); say "  RESULT: FAIL — $2"; }

check_header() {
    rule
    say "CHECK $1: $2"
    say "  CLAIM: $3"
}

CONSOLE_DRIVER='
import os, pty, select, signal, sys, time
argv = sys.argv[2:]
deadline = time.time() + float(sys.argv[1])
pid, fd = pty.fork()
if pid == 0:
    os.execv(argv[0], argv)
working = b"\x1b]7501;state=working"
settled = [b"\x1b]7501;state=" + s for s in (b"done", b"blocked", b"error", b"idle")]
seen = b""
quit_sent = False
while True:
    ready, _, _ = select.select([fd], [], [], 0.2)
    if ready:
        try:
            chunk = os.read(fd, 65536)
        except OSError:
            break
        if not chunk:
            break
        seen += chunk
        sys.stdout.buffer.write(chunk)
        sys.stdout.flush()
    after = seen.partition(working)[2]
    if not quit_sent and any(m in after for m in settled):
        os.write(fd, b"\x04")
        quit_sent = True
    if time.time() > deadline:
        sys.stderr.write("the console did not settle in time\n")
        os.kill(pid, signal.SIGTERM)
        deadline = float("inf")
_, status = os.waitpid(pid, 0)
sys.exit(os.waitstatus_to_exitcode(status))
'
CONSOLE_DEADLINE_SECONDS=600

console() {
    python3 -I -c "$CONSOLE_DRIVER" "$CONSOLE_DEADLINE_SECONDS" "$@"
}

capture() {
    local label="$1"; shift
    local rc=0
    say "  \$ $*"
    { "$@" >"$OUT_DIR/$label.out" 2>"$OUT_DIR/$label.err"; } || rc=$?
    sed 's/^/  | /' "$OUT_DIR/$label.out" >>"$TRANSCRIPT" 2>/dev/null || true
    sed 's/^/  ! /' "$OUT_DIR/$label.err" >>"$TRANSCRIPT" 2>/dev/null || true
    say "  exit: $rc"
    return "$rc"
}

say "Remex real-model smoke — $TIMESTAMP"
say "repo:   $REPO_ROOT"
say "output: $OUT_DIR"

rule
say "STEP 0: choose the model"

MODEL_ARGS=()
TARGET="the default model in the user's config"
if [ -n "$MODEL" ]; then
    MODEL_ARGS=(--model "$MODEL")
    TARGET="$MODEL"
fi

say "  model: $TARGET"

REMEX="$REPO_ROOT/target/release/remex"

rule
say "STEP 1: build --release"
if [ "$DO_BUILD" -eq 1 ]; then
    if ! capture build cargo build --release --manifest-path "$REPO_ROOT/Cargo.toml"; then
        say "  the release build failed; nothing below can be trusted, so the run stops here."
        printf 'RESULT: FAIL (release build failed)\n' | tee -a "$SUMMARY"
        exit 1
    fi
else
    say "  --no-build: using the existing binary"
fi
if [ ! -x "$REMEX" ]; then
    say "  missing binary: $REMEX"
    printf 'RESULT: FAIL (missing binary %s)\n' "$REMEX" | tee -a "$SUMMARY"
    exit 1
fi
say "  binary: $REMEX"

rule
say "STEP 2: throwaway project"

PROJECT="$OUT_DIR/project"
DATA_ROOT="$OUT_DIR/data"
mkdir -p "$PROJECT" "$DATA_ROOT"
export XDG_DATA_HOME="$DATA_ROOT"

git -C "$PROJECT" init -q
git -C "$PROJECT" config user.email smoke@example.invalid
git -C "$PROJECT" config user.name "Remex smoke"
printf '# smoke\n\nA throwaway project for scripts/real-model-smoke.sh.\n' >"$PROJECT/README.md"
git -C "$PROJECT" add README.md
git -C "$PROJECT" commit -qm "seed"

say "  project:       $PROJECT"
say "  XDG_DATA_HOME: $XDG_DATA_HOME  (the user's real sessions are untouched)"

cd "$PROJECT"

DONE_REPORT=$'\e]7501;state=done'

check_header 1 "the console reaches the provider and streams a reply" \
    "A real request to $TARGET completes, its text reaches the terminal, the console reports \
done and exits 0 on Ctrl-D. No tool is needed, so this isolates the transport, the key, the model \
id and the turn loop from everything else."

rc=0
capture check1 console "$REMEX" "${MODEL_ARGS[@]+"${MODEL_ARGS[@]}"}" \
    "Reply with exactly this word and nothing else: REMEX_SMOKE_OK" || rc=$?
if [ "$rc" -eq 0 ] && grep -q "REMEX_SMOKE_OK" "$OUT_DIR/check1.out" \
    && grep -qF "$DONE_REPORT" "$OUT_DIR/check1.out"; then
    pass 1 "the model replied, the console reported done and exited 0"
else
    fail 1 "expected exit 0, REMEX_SMOKE_OK and a done report on the terminal; got exit $rc"
fi

check_header 2 "the console drives a real tool call to a verifiable effect" \
    "Given an objective with a trivially checkable completion condition, the model picks a tool and \
done.txt exists afterwards. The \
completion condition is checked by this script (test -f done.txt), never by the model's own report \
that it finished."

rm -f "$PROJECT/done.txt"
rc=0
capture check2 console "$REMEX" "${MODEL_ARGS[@]+"${MODEL_ARGS[@]}"}" \
    "Create a file named done.txt in the current directory containing the single word DONE. Use your tools. Do not ask questions." || rc=$?
if [ -f "$PROJECT/done.txt" ]; then
    say "  done.txt contents: $(tr -d '\n' <"$PROJECT/done.txt")"
    pass 2 "done.txt exists — a real tool call really ran (console exit was $rc)"
else
    fail 2 "done.txt was not created; the tool loop did not reach a verifiable effect (exit $rc)"
fi

rule
{
    echo "Remex real-model smoke — $TIMESTAMP"
    echo "model:    $TARGET"
    echo "repo:     $REPO_ROOT"
    echo "project:  $PROJECT"
    echo "output:   $OUT_DIR"
    echo
    echo "passed:  ${#PASSED[@]} (${PASSED[*]+${PASSED[*]}})"
    echo "failed:  ${#FAILED[@]} (${FAILED[*]+${FAILED[*]}})"
    echo
    if [ "${#FAILED[@]}" -eq 0 ]; then
        echo "RESULT: PASS — every check passed."
    else
        echo "RESULT: FAIL — ${#FAILED[@]} check(s) failed."
    fi
} | tee "$SUMMARY" | tee -a "$TRANSCRIPT"

rule
say "transcript: $TRANSCRIPT"
say "summary:    $SUMMARY"

[ "${#FAILED[@]}" -eq 0 ] || exit 1
exit 0
