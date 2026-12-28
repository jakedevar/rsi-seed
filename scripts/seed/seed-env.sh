#!/bin/bash -p
# #9681: Shared launcher environment, path guards, bundle checks and stand-in
# provider fixtures reused by try-it.sh, prove-upgrade.sh, run-session.sh and smoke-session.sh.

# Single shared list of executables required in a staged Seed bundle (F7).
SEED_BUNDLE_PROGRAMS=(seed seedd seed-agent-mcp seed-rpc seed-turn-shim)

seed_optional_mask_args() {
    local path=$1
    seed_optional_mask=()
    if [[ -e $path || -L $path ]]; then
        [[ -d $path && ! -L $path ]] || seed_env_die "Expected a directory: $path"
        seed_optional_mask=(--tmpfs "$path")
    fi
}

seed_check_optional_mask() {
    local path=$1
    [[ -e $path || -L $path ]] || return 0
    [[ -d $path && ! -L $path ]] || seed_env_die "Expected a directory: $path"
    [[ $(stat -f -c %T "$path") == tmpfs ]] || seed_env_die "Not tmpfs: $path"
    mountpoint -q "$path" || seed_env_die "Missing mask on $path"
}

seed_env_die() {
    printf '%s: %s\n' "${SEED_ENV_PROG:-seed-env}" "$*" >&2
    exit 1
}

# #1625: macOS BSD realpath lacks -m and -s; fold paths lexically without Python.
seed_darwin_resolve_lexical() {
    local input=$1 rest comp out=
    [[ $input == /* ]] || input=$PWD/$input
    rest=$input
    while [[ -n $rest ]]; do
        while [[ $rest == /* ]]; do rest=${rest#/}; done
        [[ -n $rest ]] || break
        if [[ $rest == */* ]]; then
            comp=${rest%%/*}
            rest=${rest#*/}
        else
            comp=$rest
            rest=
        fi
        case $comp in
            ""|.) continue ;;
            ..) out=${out%/*}; continue ;;
        esac
        out=$out/$comp
    done
    printf '%s\n' "${out:-/}"
}

# #1625: walk components and follow symlinks (including dangling links and /var->/private/var) like realpath -m.
seed_darwin_resolve_physical() {
    local input=$1 rest comp out= cand target hops=0
    [[ $input == /* ]] || input=$PWD/$input
    rest=$input
    while [[ -n $rest ]]; do
        while [[ $rest == /* ]]; do rest=${rest#/}; done
        [[ -n $rest ]] || break
        if [[ $rest == */* ]]; then
            comp=${rest%%/*}
            rest=${rest#*/}
        else
            comp=$rest
            rest=
        fi
        case $comp in
            ""|.) continue ;;
            ..) out=${out%/*}; continue ;;
        esac
        cand=$out/$comp
        if [[ -L $cand ]]; then
            hops=$((hops + 1))
            ((hops <= 40)) || seed_env_die "Too many symbolic links resolving: $1"
            target=$(readlink "$cand") || seed_env_die "Cannot read symbolic link: $cand"
            if [[ $target == /* ]]; then
                out=
            fi
            if [[ -n $rest ]]; then
                rest=$target/$rest
            else
                rest=$target
            fi
            continue
        fi
        out=$cand
    done
    printf '%s\n' "${out:-/}"
}

# #1625: provide a portable timeout fallback when stock macOS lacks timeout(1).
seed_darwin_timeout() {
    local grace=$1 limit=$2
    shift 2
    if command -v timeout >/dev/null 2>&1; then
        timeout -k "$grace" "$limit" "$@"
        return $?
    fi
    local child watchdog rc=0
    "$@" &
    child=$!
    (
        sp=
        trap '[[ -n $sp ]] && kill -TERM "$sp" 2>/dev/null || :; exit 0' TERM
        sleep "$limit" &
        sp=$!
        wait "$sp" 2>/dev/null || exit 0
        kill -TERM "$child" 2>/dev/null || :
        sleep "$grace" &
        sp=$!
        wait "$sp" 2>/dev/null || exit 0
        kill -KILL "$child" 2>/dev/null || :
    ) </dev/null >/dev/null 2>&1 &
    watchdog=$!
    wait "$child" || rc=$?
    kill -TERM "$watchdog" 2>/dev/null || :
    wait "$watchdog" 2>/dev/null || :
    return "$rc"
}

# #1625: treat exited/zombie children as stopped on macOS where BSD tail lacks --pid.
seed_darwin_child_alive() {
    local pid=$1 st
    kill -0 "$pid" 2>/dev/null || return 1
    st=$(ps -o stat= -p "$pid" 2>/dev/null) || return 1
    st=${st//[[:space:]]/}
    case $st in
        ""|Z*) return 1 ;;
    esac
    return 0
}

# #1629: lowercase paths for case-insensitive APFS comparisons on Darwin.
seed_darwin_lower() {
    printf '%s\n' "$1" | tr '[:upper:]' '[:lower:]'
}

# #1629: BSD stat -f %Lp drops setuid/setgid/sticky bits; check all 07777 bits via %Op.
seed_darwin_mode_is() {
    local path=$1 want=$2 mode
    mode=$(stat -f %Op -- "$path" 2>/dev/null) || return 1
    case $mode in ""|*[!0-7]*) return 1 ;; esac
    (( (8#$mode & 8#7777) == 8#$want ))
}

seed_resolve_login_home() {
    local os=$1
    if [[ $os == Darwin ]]; then
        dscl . -read "/Users/$(id -un)" NFSHomeDirectory |
            awk '/^NFSHomeDirectory:/ {sub(/^NFSHomeDirectory:[[:space:]]*/, ""); if (length) {print; exit} nextline=1; next} nextline {sub(/^[[:space:]]+/, ""); print; exit}'
    else
        getent passwd "$UID" | cut -d: -f6
    fi
}

# Match identity/old_harness.rs, for the named path and its physical target.
# Arguments: os account path [allow_seed_home=no] [override_root=""]
seed_check_path() {
    local os=$1 account=$2 target_path=$3 allow_seed_home=${4:-no} override_root=${5:-}
    local path base parent marker
    if [[ $os == Darwin ]]; then
        local path_lower base_lower root_lower
        local -a targets bases bases_lower
        targets=("$target_path" "$(seed_darwin_resolve_lexical "$target_path")" "$(seed_darwin_resolve_physical "$target_path")")
        bases=("$account" "${HOME:-$account}" "$(seed_darwin_resolve_physical "$account")" "$(seed_darwin_resolve_physical "${HOME:-$account}")")
        bases_lower=()
        for base in "${bases[@]}"; do
            bases_lower+=("$(seed_darwin_lower "$base")")
        done
        root_lower=$(seed_darwin_lower "$override_root")
        for path in "${targets[@]}"; do
            path_lower=$(seed_darwin_lower "$path")
            for base_lower in "${bases_lower[@]}"; do
                case $path_lower/ in
                    "$base_lower/.rsi/"*|"$base_lower/rsi/"*|"$base_lower/.cargo/"*|/srv/rsi-build/*|/private/srv/rsi-build/*)
                        seed_env_die "Old harness property is off limits: $target_path" ;;
                    "$base_lower/.rsi-seed/"*)
                        [[ $allow_seed_home == yes ]] || seed_env_die "The default seed home is off limits: $target_path" ;;
                esac
            done
            if [[ -n $override_root && $root_lower != /private/var/tmp/seed-demo ]]; then
                case $path_lower/ in
                    /var/tmp/seed-demo/*|/private/var/tmp/seed-demo/*)
                        seed_env_die "Default seed demo root is off limits while SEED_DEMO_ROOT is overridden: $target_path" ;;
                esac
            fi
            parent=$path
            while [[ -n $parent && $parent != / ]]; do
                for marker in rsi.db rsid-scope.env install/rsid; do
                    [[ ! -e $parent/$marker && ! -L $parent/$marker ]] ||
                        seed_env_die "Old harness marker in $parent"
                done
                parent=${parent%/*}
            done
        done
        return 0
    fi
    for path in "$target_path" "$(realpath -m -- "$target_path")"; do
        for base in "$account" "${HOME:-$account}"; do
            case $path/ in
                "$base/.rsi/"*|"$base/rsi/"*|"$base/.cargo/shared-target/"*|/srv/rsi-build/*)
                    seed_env_die "Old harness property is off limits: $target_path" ;;
                "$base/.rsi-seed/"*)
                    [[ $allow_seed_home == yes ]] || seed_env_die "The default seed home is off limits: $target_path" ;;
            esac
        done
        parent=$path
        while [[ -n $parent && $parent != / ]]; do
            for marker in rsi.db rsid-scope.env install/rsid; do
                [[ ! -e $parent/$marker && ! -L $parent/$marker ]] ||
                    seed_env_die "Old harness marker in $parent"
            done
            parent=${parent%/*}
        done
    done
}

seed_private_dir() {
    local os=$1 account=$2 dir=$3 allow_seed_home=${4:-no} override_root=${5:-}
    seed_check_path "$os" "$account" "$dir" "$allow_seed_home" "$override_root"
    if [[ $os == Darwin ]]; then
        [[ $(seed_darwin_resolve_physical "$dir") == "$dir" && ! -L $dir ]] || seed_env_die "Redirected directory: $dir"
        [[ -e $dir ]] || mkdir -m 700 -- "$dir"
        [[ -d $dir && -O $dir ]] && seed_darwin_mode_is "$dir" 0700 ||
            seed_env_die "Expected a private directory owned by you (0700): $dir"
        return 0
    fi
    [[ $(realpath -m -- "$dir") == "$dir" && ! -L $dir ]] || seed_env_die "Redirected directory: $dir"
    [[ -e $dir ]] || mkdir -m 700 -- "$dir"
    [[ -d $dir && -O $dir && $(stat -c %a -- "$dir") == 700 ]] ||
        seed_env_die "Expected a private directory owned by you (0700): $dir"
}

seed_assert_on_disk() {
    local os=$1 dir=$2
    if [[ $os == Darwin ]]; then
        local mp fs
        mp=$(/bin/df -P "$dir" | awk 'NR==2 {sub(/^([^[:space:]]+[[:space:]]+){5}/, ""); print}')
        fs=$(/sbin/mount | awk -v mp="$mp" '{
            idx = index($0, " on " mp " (")
            if (idx > 0) {
                rest = substr($0, idx + length(" on " mp " ("))
                sub(/[,)].*/, "", rest)
                print rest
                exit
            }
        }')
        [[ -n $fs ]] || seed_env_die "Cannot determine filesystem type for $dir"
        case $fs in tmpfs|ramfs|mfs) seed_env_die "$dir must be on disk" ;; esac
    else
        case $(stat -f -c %T "$dir") in tmpfs|ramfs) seed_env_die "$dir must be on disk" ;; esac
    fi
}

# Verify a staged physical bundle directory and its SHA256SUMS (when present).
# Arguments: os account bins_dir override_root required_program...
seed_verify_bundle() {
    local os=$1 account=$2 bins=$3 override_root=$4
    shift 4
    local -a required=("$@")
    local name sha_out
    seed_check_path "$os" "$account" "$bins" no "$override_root"
    if [[ $os == Darwin ]]; then
        [[ $(seed_darwin_resolve_physical "$bins") == "$bins" ]] || seed_env_die "Give the physical binary directory"
    else
        [[ $(realpath -m -- "$bins") == "$bins" ]] || seed_env_die "Give the physical binary directory"
    fi
    for name in "${required[@]}"; do
        [[ -f $bins/$name && -x $bins/$name && ! -L $bins/$name ]] ||
            seed_env_die "Expected a plain executable at $bins/$name"
    done
    if [[ -e $bins/SHA256SUMS || -L $bins/SHA256SUMS ]]; then
        [[ -f $bins/SHA256SUMS && ! -L $bins/SHA256SUMS ]] ||
            seed_env_die "Expected a regular file at $bins/SHA256SUMS"
        if [[ $os == Darwin ]]; then
            sha_out=$(cd "$bins" && LC_ALL=C shasum -a 256 -c --strict -- SHA256SUMS) ||
                seed_env_die "Checksum verification failed for $bins/SHA256SUMS"
        else
            sha_out=$(cd "$bins" && LC_ALL=C sha256sum -c --strict -- SHA256SUMS) ||
                seed_env_die "Checksum verification failed for $bins/SHA256SUMS"
        fi
        for name in "${required[@]}"; do
            grep -Eq "^(\./)?${name}: OK$" <<<"$sha_out" ||
                seed_env_die "Missing verified checksum in $bins/SHA256SUMS for $name"
        done
    fi
}

# Write the stand-in claude, systemctl, systemd-run binaries and the cgroup
# worker slice fixture into <tools_dir>. Reused by try-it.sh, prove-upgrade.sh,
# and run-session.sh.
seed_write_standin_tools() {
    local os=$1 tools=$2 workers mib high limit
    mkdir -p "$tools"
    if [[ $os == Darwin ]]; then
        # #1625: macOS has no /proc/sys/kernel/random/uuid; generate session ids with uuidgen.
        cat >"$tools/claude" <<'CLAUDE'
#!/bin/sh
case "$1" in
    auth) echo '{"loggedIn":true,"authMethod":"stand-in"}'; exit 0 ;;
    --version) echo "0.0.0 (stand-in)"; exit 0 ;;
esac
model=stand-in
id=$(/usr/bin/uuidgen | /usr/bin/tr '[:upper:]' '[:lower:]')
# #1666: accept --resume=ID (claude.rs) and --resume ID, stopping option parsing at --.
while [ "$#" -gt 0 ]; do
    case "$1" in
        --) break ;;
        --model) model=$2; shift ;;
        --resume) id=$2; shift ;;
        --resume=*) id=${1#--resume=} ;;
    esac
    shift
done
printf '{"type":"system","subtype":"init","session_id":"%s","model":"%s","claude_code_version":"0.0.0-stand-in"}\n' "$id" "$model"
echo '{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"PONG from the stand-in provider"}]}}'
printf '{"type":"result","subtype":"success","is_error":false,"num_turns":1,"total_cost_usd":0,"result":"PONG","session_id":"%s"}\n' "$id"
CLAUDE
    else
        cat >"$tools/claude" <<'CLAUDE'
#!/bin/sh
case "$1" in
    auth) echo '{"loggedIn":true,"authMethod":"stand-in"}'; exit 0 ;;
    --version) echo "0.0.0 (stand-in)"; exit 0 ;;
esac
model=stand-in
id=$(cat /proc/sys/kernel/random/uuid)
# #1666: accept --resume=ID (claude.rs) and --resume ID, stopping option parsing at --.
while [ "$#" -gt 0 ]; do
    case "$1" in
        --) break ;;
        --model) model=$2; shift ;;
        --resume) id=$2; shift ;;
        --resume=*) id=${1#--resume=} ;;
    esac
    shift
done
printf '{"type":"system","subtype":"init","session_id":"%s","model":"%s","claude_code_version":"0.0.0-stand-in"}\n' "$id" "$model"
echo '{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"PONG from the stand-in provider"}]}}'
printf '{"type":"result","subtype":"success","is_error":false,"num_turns":1,"total_cost_usd":0,"result":"PONG","session_id":"%s"}\n' "$id"
CLAUDE
    fi
    printf '#!/bin/sh\nexit 0\n' >"$tools/systemctl"
    cat >"$tools/systemd-run" <<'RUN'
#!/bin/sh
if [ "$1" = --version ]; then echo 'systemd 257 (stand-in)'; exit 0; fi
while [ "$#" -gt 0 ] && [ "$1" != -- ]; do shift; done
shift
exec "$@"
RUN
    chmod 700 "$tools"/{claude,systemctl,systemd-run}
    workers=$tools/view/seed.slice/seed-workers.slice
    mkdir -p "$workers"
    if [[ $os == Darwin ]]; then
        # #1625: macOS has no /proc/meminfo; read physical memory via sysctl hw.memsize.
        mib=$(($(/usr/sbin/sysctl -n hw.memsize) / 1048576))
    else
        # rsi-common::worker_memory and seedd::daemon::worker_limits
        read -r _ mib _ </proc/meminfo
        mib=$((mib / 1024))
    fi
    high=$((mib * 55 / 100))
    limit=$((mib * 70 / 100))
    high=$((high < 256 ? 256 : high > 1048575 ? 1048575 : high))
    limit=$((limit <= high ? high + 1 : limit > 1048576 ? 1048576 : limit))
    echo $((high << 20)) >"$workers/memory.high"
    echo $((limit << 20)) >"$workers/memory.max"
    echo 0 >"$workers/memory.swap.max"
    echo 20 >"$workers/cpu.weight"
    echo 'oom_kill 0' >"$workers/memory.events"
}

seed_stop_child() {
    local os=$1 pid=$2 limit=$3
    kill -TERM "$pid" 2>/dev/null || :
    if [[ $os == Darwin ]]; then
        local waited=0 max_ticks=$((limit * 10))
        while seed_darwin_child_alive "$pid"; do
            if ((waited >= max_ticks)); then
                echo "Child $pid did not stop in time" >&2
                kill -KILL "$pid" 2>/dev/null || :
                break
            fi
            sleep 0.1
            waited=$((waited + 1))
        done
    elif ! timeout -k 2 "$limit" tail --pid="$pid" -s 0.1 -f /dev/null; then
        echo "Child $pid did not stop in time" >&2
        kill -KILL "$pid" 2>/dev/null || :
    fi
    wait "$pid"
}
