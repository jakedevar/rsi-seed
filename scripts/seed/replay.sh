#!/bin/bash
# #9764: a session gets a finished Issue's text in a fresh clone at the base; hidden tests then judge what
# it left, outside the session. Judging runs its code with your rights: use it on tasks you trust.
set -euo pipefail
umask 077
die() { echo "replay: $*" >&2; exit 2; }
usage() { die "usage: replay.sh --task ISSUE --bundle DIR --profile NAME --model MODEL [--provider NAME] [--timeout S] [--stand-in EXE]
  | --task ISSUE --prove | --summary; also: [--results FILE] [--tasks FILE] [--repo DIR] [--work-root DIR] [--build-root DIR]"; }
here=$(dirname "$(readlink -f "$0")")
mode=run issue='' bundle='' profile='' model='' provider='' timeout_secs='' standin=''
results=replay-results.jsonl tasks=$here/replay-tasks.json repo=$here/../.. work_root=/var/tmp build_root=''
while (($#)); do
    case $1 in --prove | --summary) mode=${1#--}; shift; continue ;; esac
    (($# >= 2)) || usage
    case $1 in
        --task) issue=$2 ;; --bundle) bundle=$2 ;; --profile) profile=$2 ;; --model) model=$2 ;; --provider) provider=$2 ;;
        --timeout) timeout_secs=$2 ;; --stand-in) standin=$2 ;; --results) results=$2 ;; --tasks) tasks=$2 ;;
        --repo) repo=$2 ;; --work-root) work_root=$2 ;; --build-root) build_root=$2 ;; *) usage ;;
    esac
    shift 2
done
if [[ $mode == summary ]]; then
    jq -rs 'def r: (. * 10000 | round) / 10000;
      def spread: map(select(. != null)) | sort | if length == 0 then "-" else
        "\((.[(length - 1) / 2 | floor] + .[length / 2 | floor]) / 2 | r) [\(.[0] | r)..\(.[-1] | r)]" end;
      def tokens: if .tokens_new == null then null else .tokens_new + (.tokens_cache_write // 0) + (.tokens_cache_read // 0) end;
      def row($task): map(select(.passed != null)) as $j | [$task, .[0].profile, .[0].model,
        "\($j | map(select(.passed)) | length)/\($j | length)", length - ($j | length), ($j | map(.cost_usd) | spread),
        ($j | map(tokens) | spread), ($j | map(.tokens_out) | spread), ($j | map(.seconds) | spread)];
      ["task", "profile", "model", "passed", "unjudged", "cost_usd median [range]", "tokens_in", "tokens_out", "seconds"], (group_by([.model, .profile])[] | row("all")), (group_by([.model, .profile, .task])[] | row(.[0].task)) | @tsv' \
        "$results" | column -t -s $'\t'
    exit; fi
[[ $issue =~ ^[0-9]+$ ]] || usage
task=$(jq -ec --argjson n "$issue" '.tasks[] | select(.issue == $n)' "$tasks") || die "no task #$issue in $tasks"
jq -e '([.base, .solve] | all(test("^[0-9a-f]{40}$"))) and (.tests | length > 0) and (.judge | length > 0)' \
    <<<"$task" >/dev/null || die "a task needs full base and solve commit ids, tests and judge"
base=$(jq -r .base <<<"$task") solve=$(jq -r .solve <<<"$task") text=$(dirname "$tasks")/$(jq -r .text <<<"$task")
[[ -s $text ]] || die "no Issue text at $text"
default() { jq -er ".defaults.$1" "$tasks" || die "defaults.$1 is missing in $tasks"; }; judge_timeout=$(default judge_timeout_secs)
mapfile -t judge_env < <(jq -r '.defaults.judge_env // {} | to_entries[] | "\(.key)=\(.value)"' "$tasks")
[[ -n $provider ]] || provider=$(default provider); [[ -n $timeout_secs ]] || timeout_secs=$(default session_timeout_secs)
[[ $mode == prove || (-n $bundle && -n $profile && -n $model) ]] || usage
unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE; export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1
repo=$(realpath -e "$repo") results=$(realpath -m "$results") out=$results.d child='' group='' started='' rc=null
run=$(date -u +%Y%m%dT%H%M%SZ)-$issue-${profile:-prove}-$$
mktree() { # one commit and its history, no remote: a solution is not in the session's clone
    git init -q -b main "$1" && git -C "$1" fetch -q --no-tags "$repo" "$2" &&
        git -C "$1" reset -q --hard FETCH_HEAD && rm -f "$1/.git/FETCH_HEAD"
}
overlay() { # copy the hidden tests from the solving commit
    local file
    git -C "$1" fetch -q --no-tags "$repo" "$solve" || return 1
    while IFS= read -r file; do
        [[ $(realpath -m "$1/$file") == "$1/$file" ]] || return 1 # never through a link the session made
        mkdir -p "$(dirname "$1/$file")" && git -C "$1" show "$solve:$file" >"$1/$file" || return 1
    done < <(jq -r '.tests[]' <<<"$task")
}
judge() { # tree log: returns the status of the first command that fails
    local line argv status
    while IFS= read -r line; do
        mapfile -t argv < <(jq -r '.[]' <<<"$line")
        (cd "$1" && exec setsid env -i HOME="$HOME" PATH="$HOME/.cargo/bin:/usr/local/bin:/usr/bin:/bin" \
            LANG=C.UTF-8 XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-}" TMPDIR="$work/tmp" CARGO_TARGET_DIR="$build/${1##*/}" \
            "${judge_env[@]}" timeout -k 30 "$judge_timeout" "${argv[@]}") </dev/null >>"$2" 2>&1 &
        child=$! group=yes status=0
        wait "$child" || status=$?; child=
        ((status == 0)) || return "$status"
    done < <(jq -c '.judge[]' <<<"$task")
}
prove() {
    local status=0
    mktree "$work/base" "$base"; overlay "$work/base"
    judge "$work/base" "$out/$run.base.log" || status=$?
    ((status != 0)) || die "refused: #$issue judge is not red at the base"
    ((status != 124 && status != 137)) || die "refused: #$issue judge ran out of time at the base"
    rm -rf "$build/base"
    mktree "$work/solved" "$solve"; overlay "$work/solved"
    judge "$work/solved" "$out/$run.solved.log" ||
        die "refused: #$issue judge is not green at the solving commit, see $out/$run.solved.log"
    rm -rf "$work/base" "$work/solved" "$build/solved"
    echo "$proof_key" >>"$results.proved"
    echo "replay: #$issue proved: red at $base (status $status), green at $solve" >&2
}
keep_diff() { # against the base, through our own Git directory; .rsi-tmp is the session's temp and holds its login state
    local id tree; id=$(jq -r '.session_id // empty' "$work/session.json" 2>/dev/null) || id=
    tree=$work/state/sandboxes/$id
    [[ -n $id ]] || tree=$(find "$work/state/sandboxes" -mindepth 1 -maxdepth 1 -type d -print -quit 2>/dev/null)
    [[ -d $tree ]] || return 1
    local own=(env GIT_INDEX_FILE="$work/diff.index" git --git-dir="$work/judge/.git" --work-tree="$tree")
    "${own[@]}" read-tree "$base" && "${own[@]}" add -A -- . ':(exclude).rsi-tmp' && "${own[@]}" diff --cached --binary "$base" >"$out/$run.diff"
}
keep_calls() { # before the home goes: each tool call's name and input (never a result), and the session's result object
    cp "$work/session.json" "$out/$run.session.json" 2>/dev/null || :
    sqlite3 -readonly -json "$work/state/seed.db" "SELECT session_id, tool_name, tool_input FROM conversation_events
        WHERE event_type = 'ToolUse' ORDER BY id" | jq -c '.[] | {session: .session_id, name: .tool_name,
        input: (.tool_input | fromjson? // .)}' >"$out/$run.calls.jsonl" || echo "replay: tool calls of $run not kept" >&2
}
record() { # passed why
    local s; s=$(jq -ec . "$work/session.json" 2>/dev/null) || s='{}'
    jq -cn --argjson s "$s" --arg run "$run" --argjson task "$issue" --arg profile "$profile" \
        --arg provider "$provider" --arg model "$model" --argjson passed "$1" --argjson code "$rc" --arg why "$2" \
        '{run: $run, task: $task, profile: $profile, provider: $provider, model: $model, passed: $passed,
          exit_code: $code, turns: $s.num_turns, tokens_new: (if $s.input_tokens == null then null else
            $s.input_tokens - ($s.cache_creation_tokens // 0) - ($s.cache_read_tokens // 0) end),
          tokens_cache_write: $s.cache_creation_tokens, tokens_cache_read: $s.cache_read_tokens,
          tokens_out: $s.output_tokens, cost_usd: $s.cost_usd,
          seconds: (if $s.wall_time_ms == null then null else $s.wall_time_ms / 1000 end),
          why: (if $why == "" then $s.reason else $why end)}' | tee -a "$results"; started=
}
cleanup() {
    local status=$?
    trap - EXIT; trap '' HUP INT TERM; set +e
    if [[ -n $child ]]; then # run-session.sh stops its own daemon on TERM; a judge is a process group
        if [[ -n $group ]]; then kill -TERM -- "-$child"; else kill -TERM "$child"; fi 2>/dev/null
        wait "$child" 2>/dev/null
    fi
    [[ -z $started ]] || { keep_calls; keep_diff; record null interrupted; }
    chmod -R u+w "$work" "$build" 2>/dev/null
    rm -rf -- "$work" "$build" || status=1; exit "$status"
}
mkdir -p "$out"
work=$(mktemp -d "$(realpath -e "$work_root")/seed-replay.XXXXXXXX") build=$work/build
trap cleanup EXIT; trap 'exit 129' HUP; trap 'exit 130' INT; trap 'exit 143' TERM
[[ -z $build_root ]] || build=$(mktemp -d "$(realpath -e "$build_root")/seed-replay-build.XXXXXXXX")
mkdir -p "$work/tmp" "$build"
proof_key=$({ jq -cS . <<<"$task"; printf '%s\n' "${judge_env[@]}"; } | sha256sum | cut -d' ' -f1)
if [[ $mode == prove ]] || ! grep -qxF "$proof_key" "$results.proved" 2>/dev/null; then prove; fi
[[ $mode == run ]] || exit 0

mktree "$work/clone" "$base"; mktree "$work/judge" "$base"; cp -- "$text" "$work/prompt.md"
session=("$here/run-session.sh" --bundle "$bundle" --home "$work/state" --project-dir "$work/clone"
    --prompt-file "$work/prompt.md" --provider "$provider" --model "$model" --profile "$profile" --timeout "$timeout_secs")
[[ -z $standin ]] || session+=(--stand-in --stand-in-provider "$standin")
"${session[@]}" >"$work/session.json" &
child=$! group='' started=yes status=0
wait "$child" || status=$?
child='' rc=$status
keep_calls
if ! jq -e .session_id "$work/session.json" >/dev/null 2>&1 || [[ ! $rc =~ ^(0|10|11|12)$ ]]; then
    record null no_session
    exit 1
fi
keep_diff || { record null no_diff; exit 1; }
passed=false why=''
if [[ -s $out/$run.diff ]] && ! git -C "$work/judge" apply --whitespace=nowarn "$out/$run.diff"; then
    why=diff_did_not_apply
elif overlay "$work/judge" && judge "$work/judge" "$out/$run.judge.log"; then
    passed=true
fi
record "$passed" "$why"
