#!/bin/bash -p
# #9681: Run one Seed session from the command line and print one JSON result
# object on stdout. Supports own-daemon mode (real login or offline --stand-in)
# and --attach mode against an already-running daemon.
set -euo pipefail
umask 077
login_path=$PATH
PATH=/usr/bin:/bin
export PATH

SEED_ENV_PROG=run-session
die() { printf 'run-session: %s\n' "$*" >&2; exit 1; }
usage() {
    cat >&2 <<'USAGE'
Usage:
  run-session.sh --bundle DIR --project-dir DIR (--prompt TEXT | --prompt-file FILE)
                 [--stand-in [--stand-in-provider EXE]]
                 [--provider NAME] [--model MODEL] [--effort LEVEL] [--profile NAME]
                 [--timeout SECONDS] [--poll-ms MS] [--tag TAG] [--config FILE]
                 [--home DIR] [--keep-root]

  run-session.sh --attach (--socket PATH | --home DIR) (--bundle DIR | --seed-rpc BIN)
                 --project-dir DIR (--prompt TEXT | --prompt-file FILE)
                 [--provider NAME] [--model MODEL] [--effort LEVEL] [--profile NAME]
                 [--timeout SECONDS] [--poll-ms MS] [--tag TAG] [--config FILE]

Own-daemon mode starts seedd with try-it.sh environment rules, passes the
operator key to seed-rpc on stdin, waits for the session, prints one JSON
object on stdout, stops seedd cleanly and removes its temporary root unless
--keep-root or --home is given. If this script is killed, seedd interrupts the
session and exits by itself (config key owner_stop_secs); the temporary root
then stays. Attach mode leaves the running daemon alone.
Exit codes: 0 Completed, 10 Failed, 11 Interrupted, 12 Time limit exceeded,
1 error, including a daemon that went away before the session settled.
USAGE
}

seed_self=$0
while [[ -L $seed_self ]]; do
    seed_link=$(readlink "$seed_self")
    [[ $seed_link == /* ]] && seed_self=$seed_link || seed_self=$(dirname "$seed_self")/$seed_link
done
seed_env_lib=$(dirname "$seed_self")/seed-env.sh
# shellcheck source=scripts/seed/seed-env.sh
source "$seed_env_lib"

original=("$@")
attach=no
mode=real
keep_root=no
bins=
seed_rpc_bin=
socket_arg=
home_arg=
project_dir=
prompt_text=
has_prompt=no
prompt_file=
# F4: Leave provider empty so --config is honoured; default lives once in seed-rpc.
provider=
model=
effort=
profile=
timeout_secs=
poll_ms=
tag=
config_file=
standin_provider=

need_val() {
    (( $# >= 2 )) || { die "$1 requires a value"; }
}

while (( $# > 0 )); do
    case $1 in
        --attach) attach=yes; shift ;;
        --stand-in) mode=stand-in; shift ;;
        --keep-root) keep_root=yes; shift ;;
        --bundle) need_val "$@"; bins=$2; shift 2 ;;
        --seed-rpc) need_val "$@"; seed_rpc_bin=$2; shift 2 ;;
        --socket) need_val "$@"; socket_arg=$2; shift 2 ;;
        --home) need_val "$@"; home_arg=$2; shift 2 ;;
        --project-dir) need_val "$@"; project_dir=$2; shift 2 ;;
        --prompt) need_val "$@"; prompt_text=$2; has_prompt=yes; shift 2 ;;
        --prompt-file) need_val "$@"; prompt_file=$2; shift 2 ;;
        --provider) need_val "$@"; provider=$2; shift 2 ;;
        --model) need_val "$@"; model=$2; shift 2 ;;
        --effort) need_val "$@"; effort=$2; shift 2 ;;
        --profile) need_val "$@"; profile=$2; shift 2 ;;
        --timeout) need_val "$@"; timeout_secs=$2; shift 2 ;;
        --poll-ms) need_val "$@"; poll_ms=$2; shift 2 ;;
        --tag) need_val "$@"; tag=$2; shift 2 ;;
        --config) need_val "$@"; config_file=$2; shift 2 ;;
        --stand-in-provider) need_val "$@"; standin_provider=$2; shift 2 ;;
        -h|--help) usage; exit 0 ;;
        *) die "Unknown argument: $1" ;;
    esac
done

os=$(uname -s)
account=$(seed_resolve_login_home "$os")
[[ $account == /* && ${HOME:-} == /* ]] || die "Cannot identify the login home"
runtime=/run/user/$UID
manager=/sys/fs/cgroup/user.slice/user-$UID.slice/user@$UID.service

resolve_physical() {
    if [[ $os == Darwin ]]; then
        seed_darwin_resolve_physical "$1"
    else
        realpath -e -- "$1"
    fi
}

resolve_lexical() {
    if [[ $os == Darwin ]]; then
        seed_darwin_resolve_lexical "$1"
    else
        realpath -ms -- "$1"
    fi
}

build_rpc_args() {
    rpc_args=()
    [[ -z $config_file ]] || rpc_args+=(--config "$config_file")
    [[ -z $project_dir ]] || rpc_args+=(--project-dir "$project_dir")
    [[ $has_prompt != yes ]] || rpc_args+=(--prompt "$prompt_text")
    [[ -z $prompt_file ]] || rpc_args+=(--prompt-file "$prompt_file")
    [[ -z $provider ]] || rpc_args+=(--provider "$provider")
    [[ -z $model ]] || rpc_args+=(--model "$model")
    [[ -z $effort ]] || rpc_args+=(--effort "$effort")
    [[ -z $profile ]] || rpc_args+=(--profile "$profile")
    [[ -z $timeout_secs ]] || rpc_args+=(--timeout "$timeout_secs")
    [[ -z $poll_ms ]] || rpc_args+=(--poll-ms "$poll_ms")
    [[ -z $tag ]] || rpc_args+=(--tag "$tag")
}

# Attach mode: run one session against an already-running daemon and leave it running.
if [[ $attach == yes ]]; then
    [[ $mode == real ]] || die "--stand-in cannot be combined with --attach"
    [[ -z $standin_provider ]] || die "--stand-in-provider cannot be combined with --attach"
    [[ $keep_root == no ]] || die "--keep-root cannot be combined with --attach"
    if [[ -n $bins && -n $seed_rpc_bin ]]; then
        die "Pass either --bundle or --seed-rpc in --attach mode, not both"
    fi
    if [[ -n $bins ]]; then
        bins=$(resolve_lexical "$bins")
        seed_verify_bundle "$os" "$account" "$bins" "" seed-rpc
        seed_rpc_bin=$bins/seed-rpc
    elif [[ -n $seed_rpc_bin ]]; then
        seed_rpc_bin=$(resolve_physical "$seed_rpc_bin") || die "Cannot resolve --seed-rpc: $seed_rpc_bin"
        seed_check_path "$os" "$account" "$seed_rpc_bin" no ""
        [[ -f $seed_rpc_bin && -x $seed_rpc_bin && ! -L $seed_rpc_bin ]] ||
            die "Expected a plain executable at $seed_rpc_bin"
    else
        die "--attach requires --bundle DIR or --seed-rpc BIN"
    fi
    [[ -n $socket_arg || -n $home_arg ]] || die "--attach requires --socket PATH or --home DIR"
    [[ -z $socket_arg || -z $home_arg ]] || die "Pass either --socket or --home with --attach, not both"

    build_rpc_args
    if [[ -n $home_arg ]]; then
        home_arg=$(resolve_physical "$home_arg") || die "Cannot resolve --home: $home_arg"
        seed_check_path "$os" "$account" "$home_arg" yes ""
        sock=$home_arg/daemon.sock
        key=$home_arg/daemon.operator-key
        if [[ $os == Darwin ]]; then
            [[ -S $sock && -O $sock && ! -L $sock ]] && seed_darwin_mode_is "$sock" 0600 ||
                die "Expected private 0600 daemon socket at $sock"
            [[ -f $key && -O $key && ! -L $key ]] && seed_darwin_mode_is "$key" 0600 ||
                die "Expected private 0600 operator key at $key"
        else
            [[ -S $sock && -O $sock && ! -L $sock && $(stat -c %a -- "$sock") == 600 ]] ||
                die "Expected private 0600 daemon socket at $sock"
            [[ -f $key && -O $key && ! -L $key && $(stat -c %a -- "$key") == 600 ]] ||
                die "Expected private 0600 operator key at $key"
        fi
        exec "$seed_rpc_bin" run-session --operator-key-stdin --socket "$sock" "${rpc_args[@]}" <"$key"
    fi
    exec "$seed_rpc_bin" run-session --operator-key-stdin --socket "$socket_arg" "${rpc_args[@]}"
fi

# Own-daemon mode: validate inputs and launcher environment.
[[ -z $socket_arg ]] || die "--socket is only valid with --attach"
[[ -z $seed_rpc_bin ]] || die "--seed-rpc is only valid with --attach; pass --bundle DIR"
[[ -n $bins ]] || { usage; exit 2; }
if [[ -n $standin_provider && $mode != stand-in ]]; then
    die "--stand-in-provider requires --stand-in"
fi

if [[ ${SEED_RUN_INNER:-0} != 1 ]]; then
    for key in SEED_HOME SEED_SOCKET SEED_DAEMON_SOCKET_PATH SEED_SANDBOX_BASE; do
        [[ -z ${!key:-} ]] || die "Unset $key first. Own-daemon runs must stay isolated"
    done
fi

bins=$(resolve_lexical "$bins")
seed_verify_bundle "$os" "$account" "$bins" "" seedd seed-rpc
for opt_bin in seed-agent-mcp seed-turn-shim seed; do
    if [[ -e $bins/$opt_bin || -L $bins/$opt_bin ]]; then
        [[ -f $bins/$opt_bin && -x $bins/$opt_bin && ! -L $bins/$opt_bin ]] ||
            die "Expected a plain executable at $bins/$opt_bin"
    fi
done

if [[ -n $project_dir ]]; then
    project_dir=$(resolve_physical "$project_dir") || die "Cannot resolve --project-dir: $project_dir"
    [[ -d $project_dir ]] || die "--project-dir is not a directory: $project_dir"
    seed_check_path "$os" "$account" "$project_dir" no ""
fi
if [[ -n $prompt_file ]]; then
    prompt_file=$(resolve_physical "$prompt_file") || die "Cannot resolve --prompt-file: $prompt_file"
    [[ -f $prompt_file ]] || die "--prompt-file is not a regular file: $prompt_file"
    seed_check_path "$os" "$account" "$prompt_file" no ""
fi
if [[ -n $config_file ]]; then
    config_file=$(resolve_physical "$config_file") || die "Cannot resolve --config: $config_file"
    [[ -f $config_file ]] || die "--config is not a regular file: $config_file"
    seed_check_path "$os" "$account" "$config_file" no ""
fi
if [[ -n $standin_provider ]]; then
    standin_provider=$(resolve_physical "$standin_provider") || die "Cannot resolve --stand-in-provider: $standin_provider"
    [[ -f $standin_provider && -x $standin_provider && ! -L $standin_provider ]] ||
        die "--stand-in-provider must be a plain executable: $standin_provider"
    seed_check_path "$os" "$account" "$standin_provider" no ""
fi
if [[ -n $home_arg ]]; then
    home_arg=$(resolve_lexical "$home_arg")
    seed_private_dir "$os" "$account" "$home_arg" yes ""
    seed_assert_on_disk "$os" "$home_arg"
fi

# F4 & F11a: Resolve effective provider, primary CLI and stand-in mask list from
# the single Rust data table in seed-rpc (honouring --config and refusing unknown providers).
describe_args=(run-session --describe-provider)
[[ -z $config_file ]] || describe_args+=(--config "$config_file")
[[ -z $provider ]] || describe_args+=(--provider "$provider")
[[ -z $timeout_secs ]] || describe_args+=(--timeout "$timeout_secs")
[[ -z $profile ]] || describe_args+=(--profile "$profile")
provider_desc=$(/usr/bin/env -i PATH=/usr/bin:/bin LANG=C.UTF-8 "$bins/seed-rpc" "${describe_args[@]}") || exit $?
effective_provider=$(jq -er '.provider' <<<"$provider_desc") || die "Invalid provider description"
primary_cli=$(jq -r '.primary_cli // empty' <<<"$provider_desc")
mask_clis=()
while IFS= read -r _cli; do
    [[ -n $_cli ]] && mask_clis+=("$_cli")
done < <(jq -r '.mask_clis[]' <<<"$provider_desc")
# What the daemon needs to stop on its own when this script is gone.
daemon_run_limit=$(jq -er '.daemon_run_limit_secs' <<<"$provider_desc") || die "Invalid provider description"
daemon_stop_within=$(jq -er '.daemon_stop_within_secs' <<<"$provider_desc") || die "Invalid provider description"

# Shared own-daemon runner used identically by stand-in and real provider modes.
run_with_own_daemon() {
    local root=$1 home=$2 child_home=$3 child_path=$4 cli_check=$5
    local sock=$home/daemon.sock
    local logs=$root/logs
    local tmp=$root/tmp
    local log=$logs/seedd.log
    local result_file=$tmp/result.json
    local daemon= rpc_pid= before= key=$home/daemon.operator-key
    local -a clean

    seed_private_dir "$os" "$account" "$home" "${home_arg:+yes}" ""
    seed_private_dir "$os" "$account" "$logs" no ""
    seed_private_dir "$os" "$account" "$tmp" no ""
    for path in "$sock" "$home"/{seedd.lock,daemon.operator-key,seed.db,seed.db-wal,seed.db-shm,sandboxes}; do
        [[ ! -L $path ]] || die "Refusing redirected path $path"
    done

    if [[ $os == Darwin ]]; then
        clean=(/usr/bin/env -i HOME="$child_home" SEED_HOME="$home"
            SEED_DAEMON_SOCKET_PATH="$sock" SEED_SANDBOX_BASE="$home/sandboxes"
            LANG=C.UTF-8 PATH="$child_path" TMPDIR="$tmp")
        # #1678: the macOS CLI finds its login under USER. Pass on the caller's, if any.
        if [[ $mode == real && -n ${USER+x} ]]; then clean+=(USER="$USER"); fi
    else
        clean=(/usr/bin/env -i HOME="$child_home" SEED_HOME="$home"
            SEED_DAEMON_SOCKET_PATH="$sock" SEED_SANDBOX_BASE="$home/sandboxes"
            LANG=C.UTF-8 XDG_RUNTIME_DIR="$runtime" PATH="$child_path" TMPDIR="$tmp")
    fi

    if [[ -n $cli_check ]]; then
        if [[ $os == Darwin ]]; then
            seed_darwin_timeout 2 12 "${clean[@]}" "$cli_check" auth status --json </dev/null |
                jq -e '.loggedIn == true' >/dev/null ||
                die "Claude login unavailable. Check claude auth status before running."
        else
            timeout -k 2 12 "${clean[@]}" "$cli_check" auth status --json </dev/null |
                jq -e '.loggedIn == true' >/dev/null ||
                die "Claude login unavailable. Check claude auth status before running."
        fi
    fi

    systemctl_user() { timeout -k 2 12 systemctl --user --no-pager "$@"; }
    if [[ $os != Darwin && $mode == real ]]; then
        systemctl_user list-units --no-pager >/dev/null || die "Cannot reach the systemd user manager"
    fi
    # B1, F1, R7: Never stop shared seed.slice/seed-workers.slice (shared across
    # all Seed daemons on the login) and ignore unrelated daemons' units. Check
    # only live processes belonging to this daemon's SID or SEED_HOME.
    check_own_units() {
        local scope_dir procs pid_val sid_val
        [[ $os != Darwin && $mode == real ]] || return 0
        for scope_dir in "$manager"/seed.slice/seed-workers.slice/seed-*.scope "$manager"/seed.slice/seed-build.slice/seed-*.scope; do
            procs=$(cat -- "$scope_dir/cgroup.procs" 2>/dev/null) || continue
            while IFS= read -r pid_val; do
                [[ -n $pid_val ]] || continue
                sid_val=$(ps -o sid= -p "$pid_val" 2>/dev/null | tr -d '[:space:]') || continue
                if [[ $sid_val == "$daemon" ]] ||
                    { tr '\0' '\n' <"/proc/$pid_val/environ" | grep -Fxq "SEED_HOME=$home"; } 2>/dev/null; then
                    echo "run-session: leftover process pid=$pid_val in own scope $(basename "$scope_dir")" >&2
                    return 1
                fi
            done <<<"$procs"
        done
        return 0
    }

    inner_signal() {
        local sig=$1
        trap '' HUP INT QUIT TERM
        if [[ -n ${rpc_pid:-} ]] && kill -0 "$rpc_pid" 2>/dev/null; then
            kill -TERM "$rpc_pid" 2>/dev/null || :
            seed_stop_child "$os" "$rpc_pid" 12 || :
        fi
        exit "$sig"
    }

    inner_cleanup() {
        local rc=$1 stop_rc=0 cleanup_err=
        add_cleanup_err() {
            stop_rc=1
            cleanup_err=${cleanup_err:+$cleanup_err,}$1
        }
        trap - EXIT
        trap '' HUP INT QUIT TERM
        set +e
        if [[ -n ${rpc_pid:-} ]] && kill -0 "$rpc_pid" 2>/dev/null; then
            kill -TERM "$rpc_pid" 2>/dev/null || :
            seed_stop_child "$os" "$rpc_pid" 12 || :
        fi
        if [[ -n $daemon ]]; then
            seed_stop_child "$os" "$daemon" 30 || add_cleanup_err "daemon_stop_failed"
            if [[ -e $sock || -L $sock ]] || ! grep -q '^seedd stopped: .*socket removed' "$log"; then
                echo "run-session: daemon did not shut down cleanly" >&2
                tail -n 20 "$log" >&2 || :
                add_cleanup_err "daemon_shutdown_unclean"
            fi
            if [[ $os == Darwin ]]; then
                if kill -0 "$daemon" 2>/dev/null; then
                    echo "run-session: daemon pid $daemon still exists" >&2
                    add_cleanup_err "daemon_pid_alive"
                fi
                pgrep -g "$daemon" -l >&2
                [[ $? == 1 ]] || add_cleanup_err "daemon_pgrp_not_empty"
                pgrep -P "$daemon" -l >&2
                [[ $? == 1 ]] || add_cleanup_err "daemon_children_remaining"
            else
                pgrep -s "$daemon" -l >&2
                if [[ $? != 1 ]]; then
                    echo "run-session: daemon process session not empty" >&2
                    add_cleanup_err "daemon_session_not_empty"
                fi
            fi
            if ! check_own_units; then
                echo "run-session: own seed units did not clean up" >&2
                add_cleanup_err "own_units_leftover"
            fi
        fi
        # R4: Session state alone decides exit code (0, 10, 11, 12). Report any
        # cleanup failure in the JSON (`cleanup_ok: false`, `cleanup_error`) and stderr.
        if [[ -s $result_file ]]; then
            if (( stop_rc != 0 )); then
                jq -c --arg err "$cleanup_err" '. + {cleanup_ok: false, cleanup_error: $err}' "$result_file" 2>/dev/null || cat -- "$result_file"
            else
                jq -c '. + {cleanup_ok: true}' "$result_file" 2>/dev/null || cat -- "$result_file"
            fi
            exit "$rc"
        fi
        if (( stop_rc != 0 )); then
            exit 1
        fi
        exit "$rc"
    }

    trap 'inner_cleanup "$?"' EXIT
    trap 'inner_signal 129' HUP
    trap 'inner_signal 130' INT
    trap 'inner_signal 131' QUIT
    trap 'inner_signal 143' TERM

    # The daemon reads the owner's pipe (fd 8, see below) as its standard input.
    local -a daemon_cmd=("$bins/seedd" --home "$home" --owner-stdin
        --run-limit-secs "$daemon_run_limit" --stop-within-secs "$daemon_stop_within")
    if [[ $os == Darwin ]]; then
        set -m
        "${clean[@]}" "${daemon_cmd[@]}" <&8 8<&- >>"$log" 2>&1 &
        daemon=$!
        set +m
    else
        setsid "${clean[@]}" "${daemon_cmd[@]}" <&8 8<&- >>"$log" 2>&1 &
        daemon=$!
    fi

    # F9: Wait until THIS daemon PID has logged `seedd listening:` (printed strictly
    # after rotating daemon.operator-key and binding the fresh daemon.sock), never
    # accepting a stale socket or operator key left in --home by an earlier run.
    local deadline=$((SECONDS + 30))
    while true; do
        if [[ -S $sock && -f $key ]] && grep -Eq "^seedd listening: .* pid=$daemon " "$log" 2>/dev/null; then
            break
        fi
        if [[ $os == Darwin ]]; then
            seed_darwin_child_alive "$daemon" || {
                echo "run-session: seedd exited during startup" >&2
                tail -n 20 "$log" >&2 || :
                exit 1
            }
        else
            kill -0 "$daemon" 2>/dev/null || {
                echo "run-session: seedd exited during startup" >&2
                tail -n 20 "$log" >&2 || :
                exit 1
            }
        fi
        if (( SECONDS >= deadline )); then
            echo "run-session: timed out waiting for seedd startup" >&2
            tail -n 20 "$log" >&2 || :
            exit 1
        fi
        sleep 0.1
    done

    if [[ $os == Darwin ]]; then
        [[ -S $sock && -O $sock && ! -L $sock ]] && seed_darwin_mode_is "$sock" 0600 || die "Bad socket permissions at $sock"
        [[ -f $key && -O $key && ! -L $key ]] && seed_darwin_mode_is "$key" 0600 || die "Bad key permissions at $key"
    else
        [[ -S $sock && -O $sock && ! -L $sock && $(stat -c %a -- "$sock") == 600 ]] || die "Bad socket permissions at $sock"
        [[ -f $key && -O $key && ! -L $key && $(stat -c %a -- "$key") == 600 ]] || die "Bad key permissions at $key"
    fi

    build_rpc_args
    local run_rc=0
    # F5: Run in background and wait so trapped signals interrupt immediately.
    "${clean[@]}" "$bins/seed-rpc" run-session \
        --operator-key-stdin --socket "$sock" --expect-daemon-pid "$daemon" \
        "${rpc_args[@]}" <"$key" >"$result_file" &
    rpc_pid=$!
    wait "$rpc_pid" || run_rc=$?
    rpc_pid=
    if (( run_rc != 0 && run_rc != 10 && run_rc != 11 && run_rc != 12 )); then
        tail -n 20 "$log" >&2 || :
    fi
    exit "$run_rc"
}

# Inner stand-in execution inside bwrap (Linux) or env -i (Darwin).
if [[ $mode == stand-in && ${SEED_RUN_INNER:-0} == 1 ]]; then
    root=${SEED_RUN_ROOT:?missing SEED_RUN_ROOT}
    tools=${SEED_RUN_TOOLS:?missing SEED_RUN_TOOLS}
    home=${SEED_RUN_HOME:?missing SEED_RUN_HOME}
    if [[ $os == Darwin ]]; then
        [[ $HOME == "$root/user" ]] || die "Missing stand-in isolation"
        # macOS cannot unshare the network, so a provider with no CLI to stand
        # in for (Local, Harness) could reach a real endpoint.
        [[ -n $primary_cli ]] || die "No offline stand-in on macOS for provider $effective_provider"
        for prov in "${mask_clis[@]}"; do
            [[ $prov != "$primary_cli" ]] || continue
            found=$(PATH="$tools:/usr/bin:/bin" type -P "$prov") || continue
            # #9737: this script writes its own stand-in claude for every
            # provider; any other provider CLI is a real one.
            [[ $found == "$tools/claude" ]] ||
                die "Refusing real provider CLI on stand-in PATH: $prov"
        done
    else
        [[ $HOME == "$root/user" && ! -e $runtime/bus ]] || die "Missing stand-in mask"
        for mount in "$account/.rsi" "$account/rsi" "$account/.cargo"; do
            [[ $(stat -f -c %T "$mount") == tmpfs ]] || die "Not tmpfs: $mount"
            mountpoint -q "$mount" || die "Missing mask on $mount"
        done
        seed_check_optional_mask /srv/rsi-build
    fi
    run_with_own_daemon "$root" "$home" "$root/user" "$tools:/usr/bin:/bin" ""
fi

# Outer own-daemon stage: ensure systemd user scope on Linux.
if [[ $os != Darwin ]]; then
    if ! grep -Fq "/user@$UID.service/" /proc/self/cgroup; then
        [[ $mode == real ]] || die "Run stand-in mode in a systemd user scope"
        [[ -z ${SEED_RUN_SCOPE_ENTERED:-} ]] || die "Failed to enter the systemd user manager cgroup"
        timeout -k 2 10 systemctl --user list-units --no-pager >/dev/null ||
            die "Cannot reach the systemd user manager"
        echo "run-session: entering systemd user scope." >&2
        export SEED_RUN_SCOPE_ENTERED=1 PATH=$login_path
        exec /usr/bin/systemd-run --user --scope --collect -- "$0" "${original[@]}"
    fi
fi

if [[ $os == Darwin ]]; then
    root_base=${SEED_RUN_TMPDIR:-/private/var/tmp}
else
    root_base=${SEED_RUN_TMPDIR:-/var/tmp}
fi
root_base=$(resolve_physical "$root_base") || die "Cannot resolve temp root base: $root_base"
[[ -d $root_base && ! -L $root_base ]] || die "Temp root base must be a directory: $root_base"
seed_check_path "$os" "$account" "$root_base" no ""
seed_assert_on_disk "$os" "$root_base"

root=$(mktemp -d "$root_base/seed-run.XXXXXXXX")
chmod 700 "$root"
child_pid=
child_is_sandbox=no

# R1: Outer stop budget must exceed inner total (12s client + 30s daemon = 42s)
# so a slow daemon stop in real mode is never orphaned by an early outer SIGKILL.
outer_stop_timeout=55

# The stand-in sandbox lives as long as any process in it, also after its bwrap
# and the inner script ended: a daemon that was killed left its provider behind.
# So end its pid 1. The namespace proves that the pid is still this sandbox.
end_sandbox() {
    local pid ns i
    read -r pid ns < <(jq -r '"\(."child-pid") \(."pid-namespace")"' "$root/sandbox.json") || return 1
    [[ $pid =~ ^[0-9]+$ && $ns =~ ^[0-9]+$ ]] || { echo "run-session: bwrap did not name its sandbox" >&2; return 1; }
    for ((i = 0; i < 50; i++)); do
        [[ $(readlink "/proc/$pid/ns/pid") == "pid:[$ns]" ]] || return 0
        kill -KILL "$pid" 2>/dev/null || :
        sleep 0.1
    done
    echo "run-session: the stand-in sandbox (pid $pid) did not end" >&2
    return 1
}

stop_run_child() {
    [[ -n ${child_pid:-} ]] && kill -0 "$child_pid" 2>/dev/null || return 0
    # The stand-in sandbox outlives its bwrap, so end its pid 1 first.
    [[ $child_is_sandbox != yes ]] || pkill -KILL -P "$child_pid" 2>/dev/null || :
    kill -TERM "$child_pid" 2>/dev/null || :
    seed_stop_child "$os" "$child_pid" "$outer_stop_timeout" || :
}

outer_signal() {
    local sig=$1
    trap '' HUP INT QUIT TERM
    stop_run_child
    exit "$sig"
}

outer_cleanup() {
    local rc=$1
    trap - EXIT
    trap '' HUP INT QUIT TERM
    set +e
    stop_run_child
    if [[ $keep_root == yes ]]; then
        printf 'run-session: kept root %s\n' "$root" >&2
    else
        if ! rm -rf -- "$root" || [[ -e $root ]]; then
            echo "run-session: failed to remove temporary root $root" >&2
            rc=1
        fi
    fi
    exit "$rc"
}
trap 'outer_cleanup "$?"' EXIT
trap 'outer_signal 129' HUP
trap 'outer_signal 130' INT
trap 'outer_signal 131' QUIT
trap 'outer_signal 143' TERM

home=${home_arg:-$root/home}

# A killed script cannot stop its daemon, so the daemon watches this pipe. Only
# this shell holds the write end (fd 9): every run is started with 9>&-, and end
# of file on fd 8 means that this shell is gone, however it died.
# Written for bash 3.2 and the BSD tools too, but not yet run on macOS.
mkfifo -m 600 "$root/owner"
exec 9<>"$root/owner" 8<"$root/owner"
rm -f -- "$root/owner"

if [[ $mode == stand-in ]]; then
    tools=$root/tools
    seed_write_standin_tools "$os" "$tools"
    if [[ -n $standin_provider ]]; then
        target_cli=${primary_cli:-claude}
        cp -- "$standin_provider" "$tools/$target_cli"
        chmod 700 "$tools/$target_cli"
    fi
    seed_private_dir "$os" "$account" "$root/user" no ""
    seed_private_dir "$os" "$account" "$home" "${home_arg:+yes}" ""

    inner_args=(--stand-in --bundle "$bins")
    [[ -z $home_arg ]] || inner_args+=(--home "$home_arg")
    [[ -z $project_dir ]] || inner_args+=(--project-dir "$project_dir")
    [[ $has_prompt != yes ]] || inner_args+=(--prompt "$prompt_text")
    [[ -z $prompt_file ]] || inner_args+=(--prompt-file "$prompt_file")
    [[ -z $provider ]] || inner_args+=(--provider "$provider")
    [[ -z $model ]] || inner_args+=(--model "$model")
    [[ -z $effort ]] || inner_args+=(--effort "$effort")
    [[ -z $profile ]] || inner_args+=(--profile "$profile")
    [[ -z $timeout_secs ]] || inner_args+=(--timeout "$timeout_secs")
    [[ -z $poll_ms ]] || inner_args+=(--poll-ms "$poll_ms")
    [[ -z $tag ]] || inner_args+=(--tag "$tag")
    [[ -z $config_file ]] || inner_args+=(--config "$config_file")

    if [[ $os == Darwin ]]; then
        cp -- "$seed_self" "$tools/run-session.sh"
        cp -- "$seed_env_lib" "$tools/seed-env.sh"
        chmod 700 "$tools/run-session.sh" "$tools/seed-env.sh"
        rc=0
        /usr/bin/env -i PATH=/usr/bin:/bin HOME="$root/user" LANG=C.UTF-8 \
            SEED_RUN_INNER=1 SEED_RUN_ROOT="$root" SEED_RUN_TOOLS="$tools" SEED_RUN_HOME="$home" \
            /bin/bash -p "$tools/run-session.sh" "${inner_args[@]}" 9>&- &
        child_pid=$!
        wait "$child_pid" || rc=$?
        child_pid=
        exit "$rc"
    fi

    # F11a: Mask every provider CLI from the Rust data table (including agy).
    masks=()
    for cli in "${mask_clis[@]}"; do
        if [[ -x /usr/bin/$cli ]]; then
            masks+=(--ro-bind /dev/null "$(realpath "/usr/bin/$cli")")
        fi
    done
    extra_binds=()
    maybe_bind() {
        local bind_flag=$1 path=$2
        [[ -n $path ]] || return 0
        case $path/ in
            "$account/"*|"$runtime/"*|/tmp/*)
                extra_binds+=("$bind_flag" "$path" "$path") ;;
        esac
    }
    maybe_bind --ro-bind "$bins"
    maybe_bind --ro-bind "$project_dir"
    maybe_bind --ro-bind "$prompt_file"
    maybe_bind --ro-bind "$config_file"
    if [[ -n $home_arg ]]; then
        maybe_bind --bind "$home_arg"
    fi

    # F5: Run bwrap in background and wait so SIGTERM to this PID stops immediately.
    # No --die-with-parent: as in real mode, a killed script leaves the run
    # behind and the daemon has to notice. setsid: a signal to the script's
    # process group reaches the sandbox only through the handlers above.
    seed_optional_mask=()
    seed_optional_mask_args /srv/rsi-build
    rc=0
    child_is_sandbox=yes
    setsid bwrap --info-fd 7 --dev-bind / / --unshare-net --unshare-pid --proc /proc \
        --tmpfs "$account" --tmpfs "$account/.rsi" --tmpfs "$account/rsi" \
        --tmpfs "$account/.cargo" ${seed_optional_mask[@]+"${seed_optional_mask[@]}"} --tmpfs "$runtime" --tmpfs /tmp \
        --ro-bind "$tools/systemctl" /usr/bin/systemctl \
        --ro-bind "$tools/systemd-run" /usr/bin/systemd-run \
        --ro-bind "$tools/view" "$manager" \
        --ro-bind "$(realpath "$seed_self")" "$runtime/run-session.sh" \
        --ro-bind "$(realpath "$seed_env_lib")" "$runtime/seed-env.sh" \
        ${masks[@]+"${masks[@]}"} ${extra_binds[@]+"${extra_binds[@]}"} \
        --chdir "$root" /usr/bin/env -i PATH=/usr/bin:/bin HOME="$root/user" \
        LANG=C.UTF-8 SEED_RUN_INNER=1 SEED_RUN_ROOT="$root" \
        SEED_RUN_TOOLS="$tools" SEED_RUN_HOME="$home" \
        /bin/bash -p "$runtime/run-session.sh" "${inner_args[@]}" 7>"$root/sandbox.json" 9>&- &
    child_pid=$!
    wait "$child_pid" || rc=$?
    child_pid=
    end_sandbox || (( rc != 0 )) || rc=1
    exit "$rc"
fi

# Real provider own-daemon mode: verify normal login and provider CLI, then run the shared path.
[[ $HOME == "$account" ]] || die "Run real mode from your normal login with its original HOME"
cli_path=
cli_auth_check=
if [[ -n $primary_cli ]]; then
    if [[ $primary_cli == claude ]]; then
        seed_check_path "$os" "$account" "$account/.claude" no ""
        seed_check_path "$os" "$account" "$account/.claude.json" no ""
    fi
    cli_path=$(PATH=$login_path type -P "$primary_cli") || die "Provider CLI \`$primary_cli\` unavailable on PATH (provider $effective_provider)"
    [[ $cli_path == /* && -f $cli_path && -x $cli_path ]] || die "No executable $primary_cli CLI at $cli_path"
    seed_check_path "$os" "$account" "$cli_path" no ""
    if [[ $primary_cli == claude ]]; then
        cli_auth_check=$cli_path
    fi
fi
real_path=/usr/local/bin:/usr/bin:/bin
if [[ -n $cli_path ]]; then
    real_path="${cli_path%/*}:$real_path"
fi

rc=0
( run_with_own_daemon "$root" "$home" "$HOME" "$real_path" "$cli_auth_check" ) 9>&- &
child_pid=$!
wait "$child_pid" || rc=$?
child_pid=
exit "$rc"
