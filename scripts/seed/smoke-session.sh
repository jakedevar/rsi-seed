#!/bin/bash -p
# #9681: One-session smoke check built on scripts/seed/run-session.sh.
# Defaults to offline --stand-in mode (runs wherever prove-upgrade.sh runs).
# Pass --real to run the exact same check against a real provider login on a
# throwaway home before pointing a launcher at a new staged bundle.
set -euo pipefail
umask 077

SEED_ENV_PROG=smoke-session
usage() {
    cat >&2 <<'USAGE'
Usage: smoke-session.sh [--stand-in | --real] [--provider NAME] [--model MODEL]
                        [--effort LEVEL] [--timeout SECONDS] /path/to/staged-bundle
USAGE
}

seed_self=$0
while [[ -L $seed_self ]]; do
    seed_link=$(readlink "$seed_self")
    [[ $seed_link == /* ]] && seed_self=$seed_link || seed_self=$(dirname "$seed_self")/$seed_link
done
script_dir=$(cd "$(dirname "$seed_self")" && pwd -P)
# shellcheck source=scripts/seed/seed-env.sh
source "$script_dir/seed-env.sh"

mode=stand-in
provider=
model=
effort=
timeout_secs=60
bins=

while (( $# > 0 )); do
    case $1 in
        --stand-in) mode=stand-in; shift ;;
        --real) mode=real; shift ;;
        --provider) (( $# >= 2 )) || { usage; exit 2; }; provider=$2; shift 2 ;;
        --model) (( $# >= 2 )) || { usage; exit 2; }; model=$2; shift 2 ;;
        --effort) (( $# >= 2 )) || { usage; exit 2; }; effort=$2; shift 2 ;;
        --timeout) (( $# >= 2 )) || { usage; exit 2; }; timeout_secs=$2; shift 2 ;;
        -h|--help) usage; exit 0 ;;
        -*) echo "smoke-session: unknown option $1" >&2; usage; exit 2 ;;
        *) [[ -z $bins ]] || { echo "smoke-session: expected one bundle directory" >&2; exit 2; }; bins=$1; shift ;;
    esac
done
[[ -n $bins ]] || { usage; exit 2; }

os=$(uname -s)
account=$(seed_resolve_login_home "$os")
[[ $account == /* && ${HOME:-} == /* ]] || seed_env_die "Cannot identify the login home"

# F7: Refuse any bundle try-it.sh would refuse (same shared 5-executable list + SHA256SUMS).
if [[ $os == Darwin ]]; then
    bins=$(seed_darwin_resolve_lexical "$bins")
else
    bins=$(realpath -ms -- "$bins")
fi
seed_verify_bundle "$os" "$account" "$bins" "" "${SEED_BUNDLE_PROGRAMS[@]}"

if [[ $os == Darwin ]]; then
    tmp_base=${SEED_RUN_TMPDIR:-/private/var/tmp}
else
    tmp_base=${SEED_RUN_TMPDIR:-/var/tmp}
fi
work=$(mktemp -d "$tmp_base/seed-smoke.XXXXXXXX")
chmod 700 "$work"
runner_pid=

# R5: Forward signals immediately to the background run-session.sh child and clean up.
smoke_signal() {
    local sig=$1
    trap '' HUP INT QUIT TERM
    if [[ -n ${runner_pid:-} ]] && kill -0 "$runner_pid" 2>/dev/null; then
        kill -TERM "$runner_pid" 2>/dev/null || :
        seed_stop_child "$os" "$runner_pid" 60 || :
    fi
    exit "$sig"
}

smoke_cleanup() {
    local rc=$1
    trap - EXIT
    trap '' HUP INT QUIT TERM
    set +e
    if [[ -n ${runner_pid:-} ]] && kill -0 "$runner_pid" 2>/dev/null; then
        kill -TERM "$runner_pid" 2>/dev/null || :
        seed_stop_child "$os" "$runner_pid" 60 || :
    fi
    rm -rf -- "$work"
    exit "$rc"
}

trap 'smoke_cleanup "$?"' EXIT
trap 'smoke_signal 129' HUP
trap 'smoke_signal 130' INT
trap 'smoke_signal 131' QUIT
trap 'smoke_signal 143' TERM

repo=$work/repo
mkdir -m 700 "$repo"
printf '# Seed smoke repo\n' >"$repo/README.md"
git_cmd=(env -i PATH=/usr/bin:/bin HOME="$repo" GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null
    git -C "$repo" -c core.hooksPath=/dev/null -c user.name="Seed smoke" -c user.email=seed@example.invalid)
"${git_cmd[@]}" init -q --initial-branch=main --template=
"${git_cmd[@]}" add -- README.md
"${git_cmd[@]}" commit -q --no-gpg-sign -m "Init smoke repo"

args=(--bundle "$bins" --project-dir "$repo" --prompt "Reply with just PONG." --timeout "$timeout_secs")
[[ $mode != stand-in ]] || args+=(--stand-in)
[[ -z $provider ]] || args+=(--provider "$provider")
[[ -z $model ]] || args+=(--model "$model")
[[ -z $effort ]] || args+=(--effort "$effort")

# F6, R5: Run in background and wait so SIGTERM interrupts promptly; never exit silently under set -e.
out_file=$work/out.json
"$script_dir/run-session.sh" "${args[@]}" >"$out_file" &
runner_pid=$!
rc=0
wait "$runner_pid" || rc=$?
runner_pid=
out=$(cat -- "$out_file" 2>/dev/null || true)
if (( rc != 0 )); then
    if [[ -n $out ]]; then
        printf '%s\n' "$out"
    fi
    printf 'smoke-session: run-session failed with exit %s\n' "$rc" >&2
    exit "$rc"
fi

jq -e '.status == "Completed" and .reason == "completed" and .timed_out == false and (.session_id | type == "string" and length > 0)' <<<"$out" >/dev/null || {
    printf '%s\n' "$out"
    echo "smoke-session: unexpected JSON result" >&2
    exit 1
}
if [[ $mode == stand-in ]]; then
    jq -e '.last_reply == "PONG from the stand-in provider"' <<<"$out" >/dev/null || {
        printf '%s\n' "$out"
        echo "smoke-session: unexpected stand-in reply" >&2
        exit 1
    }
else
    jq -e '.last_reply | type == "string" and (gsub("^[[:space:]]+|[[:space:]]+$"; "") | length > 0)' <<<"$out" >/dev/null || {
        printf '%s\n' "$out"
        echo "smoke-session: empty real-provider reply" >&2
        exit 1
    }
fi
# R4: Treat a reported cleanup failure as a failed smoke with its own exit code (13).
if jq -e 'has("cleanup_ok") and .cleanup_ok == false' <<<"$out" >/dev/null; then
    printf '%s\n' "$out"
    echo "smoke-session: session completed but cleanup failed" >&2
    exit 13
fi
printf '%s\n' "$out"
