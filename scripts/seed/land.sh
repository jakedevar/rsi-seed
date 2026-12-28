#!/bin/bash
# Land finished commits on `rolling`: merge them in a fresh worktree, run the
# checks, push a fast-forward, run the rest of the list. Prints one JSON object.
# Exit: 0 green, 1 not landed, 2 error, 3 landed and something is red.
set -euo pipefail
check_only='' reviewed='' code=0
while :; do
    case ${1-} in --check-only) check_only=1 ;; --reviewed) reviewed=1 ;; *) break ;; esac
    shift
done
case ${1-} in '' | -*) echo "usage: $0 [--check-only] [--reviewed] COMMIT..." >&2; exit 2 ;; esac
limit=${SEED_LAND_TIMEOUT:-3600} # seconds, for each command
case $limit in *[!0-9]* | 0*) echo 'land: SEED_LAND_TIMEOUT must be whole seconds' >&2; exit 2 ;; esac
root=$(git -C "$(dirname "$0")" rev-parse --show-toplevel)
tmp=$(mktemp -d) tree="$tmp/tree" child='' base='' head=''
export GIT_TERMINAL_PROMPT=0 CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$root/target/land}"
touch "$tmp/commits" "$tmp/steps"
finish() { # STATUS EXIT [MESSAGE-OR-FILE-LINES]
    trap - EXIT
    jq -n --arg status "$1" --arg base "$base" --arg tip "$head" --arg detail "${3-}" \
        --rawfile commits "$tmp/commits" --slurpfile steps "$tmp/steps" \
        '{status: $status, commits: ($commits | split("\n") | map(select(. != ""))),
          base: $base, tip: $tip, steps: $steps, red: [$steps[] | select(.result != "ok").name]}
         + if $detail == "" then {} elif $status == "error" then {error: $detail}
           else {files: ($detail | split("\n"))} end'
    [ -z "$child" ] || kill_tree "$child"
    cd "$root" && git worktree remove --force "$tree" 2>/dev/null || true
    rm -rf "$tmp"
    exit "$2"
}
die() { echo "land: $*" >&2; finish error 2 "$*"; }
trap 'finish error 2 "stopped unexpectedly"' EXIT
trap 'exit 130' HUP INT TERM
descendants() {
    local pid
    for pid in $(pgrep -P "$1" 2>/dev/null); do descendants "$pid"; echo "$pid"; done
}
kill_tree() { # its process group, and what left the group
    local others signal
    others=$(descendants "$1" || true)
    for signal in TERM KILL; do
        # shellcheck disable=SC2086
        kill "-$signal" -- "-$1" $others 2>/dev/null || true
        [ "$signal" = KILL ] || sleep 1
    done
}
# LOG COMMAND...: the status of COMMAND, or 124 when it ran out of time.
limited() {
    local log=$1 started=$SECONDS status=0 expired=''
    shift
    set -m # a process group of its own, so that all of it can be stopped
    "$@" </dev/null >"$log" 2>&1 &
    child=$!
    set +m
    while kill -0 "$child" 2>/dev/null; do
        if [ $((SECONDS - started)) -ge "$limit" ]; then
            expired=1
            kill_tree "$child"
            break
        fi
        sleep 0.2
    done
    wait "$child" 2>/dev/null || status=$?
    kill -KILL -- "-$child" 2>/dev/null || true
    child=''
    [ -z "$expired" ] || status=124
    return "$status"
}
must() { limited "$tmp/log" "$@" || die "$* failed or timed out: $(tail -n 20 "$tmp/log")"; }
step() { # NAME ARGV-AS-JSON: run one check and record it
    local word argv=() started=$SECONDS status=0 result=ok log=''
    while IFS= read -r word; do argv+=("$word"); done < <(jq -r '.[]' <<<"$2")
    [ ${#argv[@]} -gt 0 ] || die "no command for $1"
    echo "land: $1" >&2
    limited "$tmp/log" "${argv[@]}" || status=$?
    if [ "$status" != 0 ]; then
        result=failed
        [ "$status" != 124 ] || result='timeout'
        log=$(tail -n 20 "$tmp/log")
        printf 'land: %s: %s\n%s\n' "$1" "$result" "$log" >&2
    fi
    jq -nc --arg name "$1" --argjson seconds $((SECONDS - started)) --arg result "$result" --arg log "$log" \
        '{$name, $seconds, $result} + if $log == "" then {} else {$log} end' >>"$tmp/steps"
    [ "$result" = ok ]
}
step_line() { step "$(jq -r .name <<<"$1")" "$(jq -c .argv <<<"$1")"; } # a verify.sh line
cd "$root"
for commit; do
    git rev-parse --verify -q "$commit^{commit}" >>"$tmp/commits" || die "unknown commit $commit"
done
must git fetch -q origin rolling
base=$(git rev-parse FETCH_HEAD)
must git worktree add -q --detach "$tree" "$base"
cd "$tree"
while read -r commit; do
    if ! limited "$tmp/log" git merge -q --no-ff --no-edit "$commit"; then
        conflicts=$(git -c core.quotePath=false diff --name-only --diff-filter=U)
        [ -n "$conflicts" ] || die "cannot merge $commit: $(tail -n 5 "$tmp/log")"
        finish conflict 1 "$conflicts"
    fi
done <"$tmp/commits"
head=$(git rev-parse HEAD)
git -c core.quotePath=false diff --name-only --no-renames "$base" "$head" >"$tmp/changed"
! grep '^"' "$tmp/changed" >&2 || die 'a changed path has a character that git quotes'
sensitive=$(grep -E '^(\.rsi|\.cargo|crates/rsi-worker-fence|crates/rsi-scoped-receipt)/|^rust-toolchain|^scripts/seed/(land\.sh|verify\.)|^crates/.*(auth|credential|custody|fence|grant|identity|isolation|keychain|keys|login|migration|sandbox|schema|secret|token|vault|_v[0-9])' "$tmp/changed" || true)
[ -z "$sensitive" ] || [ -n "$reviewed" ] || finish sensitive 1 "$sensitive"
# The full list, then what the changed paths select from it: the builds, every
# step of a changed package, and the store's library steps.
must scripts/seed/verify.sh --list
cp "$tmp/log" "$tmp/full"
jq -es 'length > 0 and all(.name and .package and (.argv | length > 0))' "$tmp/full" >/dev/null || die 'the list of steps is empty or broken'
packages=$(sed -n 's|^crates/\([^/]*\)/.*|\1|p' "$tmp/changed" | sort -u)
store=false
for package in $packages; do
    if [ ! -f "crates/$package/Cargo.toml" ]; then
        store=true # removed: what depended on it is unknown here
        continue
    fi
    jq -es --arg p "$package" 'any(.package == $p)' "$tmp/full" >/dev/null || die "no step tests $package"
    must cargo tree --locked --target all -e normal,build,dev -i "$package" --prefix none
    ! grep -q '^rsid-store ' "$tmp/log" || store=true
done
jq -c --arg packages "$packages" --argjson store "$store" \
    '($packages | split("\n") | map(select(. != ""))) as $p
     | select(($p != [] and .kind == "build") or (.package | IN($p[]))
              or ($store and (.name | startswith("rsid-store-lib-"))))' "$tmp/full" >"$tmp/selected"
# The short list that .rsi/project.toml declares.
short=$(sed -n 's/^verification *= *\(\[.*\]\) *$/\1/p' .rsi/project.toml | jq -r '.[]')
[ -n "$short" ] || die 'no verification list in .rsi/project.toml'
for name in $short; do
    command=$(awk -v section="[recipes.$name]" '$0 == section {f = 1; next} /^\[/ {f = 0} f && sub(/^argv *= */, "")' .rsi/project.toml)
    jq -e 'length > 0 and all(type == "string")' <<<"$command" >/dev/null || die "no argv for recipe $name"
    step "$name" "$command" || finish red 1
done
while read -r line <&4; do
    step_line "$line" || finish red 1
done 4<"$tmp/selected"
[ -z "$check_only" ] || finish checked 0
must git ls-remote origin refs/heads/rolling
[ "$(cut -f1 "$tmp/log")" = "$base" ] || finish moved 1
if ! limited "$tmp/log" git push -q origin "$head^{commit}:refs/heads/rolling"; then # never forced
    error=$(tail -n 5 "$tmp/log")
    must git ls-remote origin refs/heads/rolling
    [ "$(cut -f1 "$tmp/log")" != "$base" ] || die "push failed: $error"
    finish moved 1
fi
while read -r line <&4; do
    grep -qxF -- "$line" "$tmp/selected" || step_line "$line" || code=3
done 4<"$tmp/full"
finish landed "$code"
