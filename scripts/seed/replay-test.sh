#!/bin/bash
# #9764: replay.sh against a made-up repository, with a stand-in provider run by
# run-session.sh --stand-in. Needs a staged bundle, like smoke-session.sh.
# Usage: scripts/seed/replay-test.sh BUNDLE_DIR
set -euo pipefail
umask 077
(($# == 1)) || { echo "usage: $0 BUNDLE_DIR" >&2; exit 2; }
grep -Fq "/user@$UID.service/" /proc/self/cgroup || exec systemd-run --user --scope --collect -- "$0" "$@"
here=$(dirname "$(readlink -f "$0")")
bundle=$(realpath -e "$1")
t=$(mktemp -d /var/tmp/replay-test.XXXXXX)
runner=
trap '[[ -z $runner ]] || { kill -TERM "$runner"; wait "$runner"; } 2>/dev/null; rm -rf -- "$t"' EXIT
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1
fail() { echo "replay-test: FAIL: $*" >&2; tail -n 20 "$t/err" >&2 || :; exit 1; }
commit() { git -C "$t/repo" add -A && git -C "$t/repo" -c user.name=t -c user.email=t@example.invalid commit -qm "$1"; }

mkdir "$t/repo" "$t/work" "$t/build"
git init -q -b main "$t/repo"
echo 'echo 41' >"$t/repo/app.sh"
commit base
base=$(git -C "$t/repo" rev-parse HEAD)
echo 'echo 42' >"$t/repo/app.sh"
# shellcheck disable=SC2016
echo '[[ $(bash app.sh) == 42 ]] && echo judged' >"$t/repo/check.sh"
commit solve
solve=$(git -C "$t/repo" rev-parse HEAD)

echo 'Make app.sh print the right number.' >"$t/task.md"
jq -n --arg base "$base" --arg solve "$solve" '
  def task($n; $judge): {issue: $n, base: $base, solve: $solve, text: "task.md", tests: ["check.sh"], judge: $judge};
  {defaults: {provider: "Claude", session_timeout_secs: 60, judge_timeout_secs: 30},
   tasks: [task(1; [["bash", "check.sh"]]), task(2; [["true"]])]}' >"$t/tasks.json"

# A stand-in for the claude program: $2 is what it does in its sandbox.
stand_in() {
    cat >"$t/$1" <<SCRIPT
#!/bin/sh
case "\$1" in
    auth) echo '{"loggedIn":true,"authMethod":"stand-in"}'; exit 0 ;;
    --version) echo "0.0.0 (stand-in)"; exit 0 ;;
esac
id=11111111-2222-4333-8444-555555555555
printf '{"type":"system","subtype":"init","session_id":"%s","model":"stand-in"}\n' "\$id"
echo '{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_1","name":"Read","input":{"file_path":"app.sh"}}]}}'
echo '{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"RESULT-OF-THE-READ"}]}}'
$2
echo '{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"done"}]}}'
printf '{"type":"result","subtype":"success","is_error":false,"num_turns":3,"total_cost_usd":0.125,"usage":{"input_tokens":41,"cache_creation_input_tokens":7,"cache_read_input_tokens":100,"output_tokens":9},"result":"done","session_id":"%s"}\n' "\$id"
SCRIPT
    chmod 700 "$t/$1"
}
stand_in pass "git cat-file -e $solve 2>/dev/null && touch leaked
mkdir -p .rsi-tmp/claude-config && echo login >.rsi-tmp/claude-config/.claude.json
echo 'echo 42' >app.sh; git -c user.name=s -c user.email=s@example.invalid commit -qam fix"
stand_in fail ":"
stand_in slow "echo 'echo half' >app.sh; sleep 300"

common=(--tasks "$t/tasks.json" --repo "$t/repo" --results "$t/results.jsonl" --work-root "$t/work" --build-root "$t/build")
run=(--task 1 --bundle "$bundle" --profile lean --model stand-in --stand-in)
replay() { "$here/replay.sh" "${common[@]}" "$@" 2>"$t/err"; }
session() { replay "${run[@]}" "$t/$1" "${@:2}"; }
last() { tail -n 1 "$t/results.jsonl" | jq -e "$1" >/dev/null || fail "$2: $(tail -n 1 "$t/results.jsonl")"; }
kept() { cat "$t/results.jsonl.d/$(tail -n 1 "$t/results.jsonl" | jq -r .run).$1"; }
last_diff() { kept diff; }
calls() { # every run whose session started keeps its tool calls: names and inputs, no results
    kept calls.jsonl | jq -es 'map(select(.name == "Read" and .input.file_path == "app.sh")) | length == 1' >/dev/null ||
        fail "$1: the tool call was not kept"
    ! grep -q RESULT-OF-THE-READ <(kept calls.jsonl) || fail "$1: a tool result was kept"
}
empty() { [[ -z $(find "$t/work" "$t/build" -mindepth 1 -print -quit) ]] || fail "$1: files left in the work or build root"; }

status=0; replay --task 2 --prove || status=$?
((status == 2)) || fail "a judge that is green at the base ended with status $status"
grep -q 'not red at the base' "$t/err" || fail "a judge that is green at the base was not refused"
[[ ! -e $t/results.jsonl ]] || fail "the refused task wrote a result"
empty refusal
echo 'ok: a task whose judge is not red at the base is refused'

session pass >/dev/null || fail "pass run"
last '.passed and .exit_code == 0 and .turns == 3 and .cost_usd == 0.125' pass
last '.tokens_new == 41 and .tokens_cache_write == 7 and .tokens_cache_read == 100 and .tokens_out == 9' tokens
grep -q '^+echo 42' <(last_diff) || fail "the committed change is not in the kept diff"
! grep -q leaked <(last_diff) || fail "the solving commit was in the session's clone"
! grep -q rsi-tmp <(last_diff) || fail "the session's private temp directory is in the kept diff"
calls pass
empty pass
echo 'ok: pass'

session fail >/dev/null || fail "fail run"
last '.passed == false and .exit_code == 0' fail
calls fail
empty fail
echo 'ok: fail'

session slow --timeout 8 >/dev/null || fail "time limit run"
last '.passed == false and .exit_code == 12 and .why == "time_limit_exceeded"' 'time limit'
grep -q '^+echo half' <(last_diff) || fail "the uncommitted change is not in the kept diff"
calls 'time limit'
empty 'time limit'
echo 'ok: time limit'

"$here/replay.sh" "${common[@]}" "${run[@]}" "$t/slow" >/dev/null 2>"$t/err" & # the script itself, to signal it
runner=$!
for ((i = 0; i < 300; i++)); do
    grep -qs 'echo half' "$t"/work/*/state/sandboxes/*/app.sh && break
    sleep 0.2
done
kill -TERM "$runner"
status=0; wait "$runner" || status=$?
runner=
((status == 143)) || fail "an interrupted run ended with status $status"
last '.passed == null and .why == "interrupted"' interrupted
grep -q '^+echo half' <(last_diff) || fail "the interrupted session's diff was not kept"
calls interrupted
empty interrupted
! pgrep -f "$t" >/dev/null || fail "a program of the interrupted run is still running"
echo 'ok: interrupted'

replay --summary >"$t/summary"
grep -Eq '^all +lean +stand-in +1/3 +1 ' "$t/summary" || fail "summary: $(cat "$t/summary")"
cat "$t/summary"
echo 'replay-test: PASS'
