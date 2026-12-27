#!/bin/bash -p
# Start the demo from trusted plain builds, without installing a service.
set -euo pipefail
umask 077
login_path=$PATH
PATH=/usr/bin:/bin
export PATH

die() { printf 'try-it: %s\n' "$*" >&2; exit 1; }
usage() { echo 'Usage: try-it.sh [--stand-in] [--preflight] /path/to/plain-binaries'; }

original=("$@")
mode=real
preflight=no
bins=
for arg in "$@"; do
    case $arg in
        --stand-in) mode=stand-in ;;
        --preflight) preflight=yes ;;
        --help|-h) usage; exit 0 ;;
        -*) die "Unknown option $arg" ;;
        *) [[ -z $bins ]] || die "Expected one directory of binaries"; bins=$arg ;;
    esac
done
[[ -n $bins ]] || { usage >&2; exit 2; }
[[ $preflight == yes || ( -t 0 && -t 1 ) ]] || die "Start from an interactive terminal"

os=$(uname -s)

if [[ $os == Darwin ]]; then
    # #1625: macOS BSD realpath lacks -m and -s; fold paths lexically without Python.
    darwin_resolve_lexical() {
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
    darwin_resolve_physical() {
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
                ((hops <= 40)) || die "Too many symbolic links resolving: $1"
                target=$(readlink "$cand") || die "Cannot read symbolic link: $cand"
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
    darwin_timeout() {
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
    darwin_child_alive() {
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
    darwin_lower() {
        printf '%s\n' "$1" | tr '[:upper:]' '[:lower:]'
    }

    # #1629: BSD stat -f %Lp drops setuid/setgid/sticky bits; check all 07777 bits via %Op.
    darwin_mode_is() {
        local path=$1 want=$2 mode
        mode=$(stat -f %Op -- "$path" 2>/dev/null) || return 1
        case $mode in ""|*[!0-7]*) return 1 ;; esac
        (( (8#$mode & 8#7777) == 8#$want ))
    }

    # #1629: verify the started seedd process holds no off-limits paths open under Darwin stand-in (case-insensitive APFS).
    darwin_check_lsof() {
        local pid=$1 lsof_out line path path_lower base base_lower root_lower checked=0
        local -a bases bases_lower
        bases=("$account" "$HOME" "$(darwin_resolve_physical "$account")" "$(darwin_resolve_physical "$HOME")")
        bases_lower=()
        for base in "${bases[@]}"; do
            bases_lower+=("$(darwin_lower "$base")")
        done
        root_lower=$(darwin_lower "$root")
        lsof_out=$(/usr/sbin/lsof -nP -F n -p "$pid") || die "lsof failed for seedd ($pid)"
        while IFS= read -r line; do
            case $line in
                n/*)
                    path=${line#n}
                    path_lower=$(darwin_lower "$path")
                    checked=$((checked + 1))
                    for base_lower in "${bases_lower[@]}"; do
                        case $path_lower/ in
                            "$base_lower/.rsi/"*|"$base_lower/rsi/"*|"$base_lower/.rsi-seed/"*|"$base_lower/.cargo/"*|/srv/rsi-build/*|/private/srv/rsi-build/*)
                                die "Stand-in lsof check failed: seedd ($pid) opened off-limits path: $path" ;;
                        esac
                    done
                    if [[ -n ${SEED_DEMO_ROOT:-} && $root_lower != /private/var/tmp/seed-demo ]]; then
                        case $path_lower/ in
                            /var/tmp/seed-demo/*|/private/var/tmp/seed-demo/*)
                                die "Stand-in lsof check failed: seedd ($pid) opened default seed demo path: $path" ;;
                        esac
                    fi
                    ;;
            esac
        done <<<"$lsof_out"
        ((checked > 0)) || die "Stand-in lsof check returned no paths for seedd ($pid)"
        printf 'Stand-in lsof check clean for seedd pid %s (%s open paths, 0 off-limits).\n' "$pid" "$checked"
    }

    # #1625: /var/tmp symlinks to /private/var/tmp on macOS; allow SEED_DEMO_ROOT override.
    root=${SEED_DEMO_ROOT:-/private/var/tmp/seed-demo}
else
    root=${SEED_DEMO_ROOT:-/var/tmp/seed-demo}
fi
[[ $root == /* && $root != / ]] || die "SEED_DEMO_ROOT must be an absolute path: $root"
demo=$root/$mode
home=$demo/home
sock=$home/daemon.sock
repo=$demo/repo
logs=$demo/logs
if [[ $os == Darwin ]]; then
    # #1625: macOS has no getent; resolve the login home from Directory Services.
    account=$(dscl . -read "/Users/$(id -un)" NFSHomeDirectory |
        awk '/^NFSHomeDirectory:/ {sub(/^NFSHomeDirectory:[[:space:]]*/, ""); if (length) {print; exit} nextline=1; next} nextline {sub(/^[[:space:]]+/, ""); print; exit}')
else
    account=$(getent passwd "$UID" | cut -d: -f6)
fi
[[ $account == /* && ${HOME:-} == /* ]] || die "Cannot identify the login home"
runtime=/run/user/$UID
manager=/sys/fs/cgroup/user.slice/user-$UID.slice/user@$UID.service
for key in SEED_HOME SEED_SOCKET SEED_DAEMON_SOCKET_PATH SEED_SANDBOX_BASE; do
    [[ -z ${!key:-} ]] || die "Unset $key first. Demo paths must stay in $demo"
done

# Match identity/old_harness.rs, for the named path and its physical target.
check_path() {
    local path base parent marker
    if [[ $os == Darwin ]]; then
        # #1629: compare lowercased paths against lowercased protected bases for case-insensitive APFS, and guard default seed-demo when SEED_DEMO_ROOT is overridden.
        local path_lower base_lower root_lower
        local -a targets bases bases_lower
        targets=("$1" "$(darwin_resolve_lexical "$1")" "$(darwin_resolve_physical "$1")")
        bases=("$account" "$HOME" "$(darwin_resolve_physical "$account")" "$(darwin_resolve_physical "$HOME")")
        bases_lower=()
        for base in "${bases[@]}"; do
            bases_lower+=("$(darwin_lower "$base")")
        done
        root_lower=$(darwin_lower "$root")
        for path in "${targets[@]}"; do
            path_lower=$(darwin_lower "$path")
            for base_lower in "${bases_lower[@]}"; do
                case $path_lower/ in
                    "$base_lower/.rsi/"*|"$base_lower/rsi/"*|"$base_lower/.cargo/"*|/srv/rsi-build/*|/private/srv/rsi-build/*)
                        die "Old harness property is off limits: $1" ;;
                    "$base_lower/.rsi-seed/"*) die "The default seed home is off limits: $1" ;;
                esac
            done
            if [[ -n ${SEED_DEMO_ROOT:-} && $root_lower != /private/var/tmp/seed-demo ]]; then
                case $path_lower/ in
                    /var/tmp/seed-demo/*|/private/var/tmp/seed-demo/*)
                        die "Default seed demo root is off limits while SEED_DEMO_ROOT is overridden: $1" ;;
                esac
            fi
            parent=$path
            while [[ -n $parent && $parent != / ]]; do
                for marker in rsi.db rsid-scope.env install/rsid; do
                    [[ ! -e $parent/$marker && ! -L $parent/$marker ]] ||
                        die "Old harness marker in $parent"
                done
                parent=${parent%/*}
            done
        done
        return 0
    fi
    for path in "$1" "$(realpath -m -- "$1")"; do
        for base in "$account" "$HOME"; do
            case $path/ in
                "$base/.rsi/"*|"$base/rsi/"*|"$base/.cargo/shared-target/"*|/srv/rsi-build/*)
                    die "Old harness property is off limits: $1" ;;
                "$base/.rsi-seed/"*) die "The default seed home is off limits: $1" ;;
            esac
        done
        parent=$path
        while [[ -n $parent && $parent != / ]]; do
            for marker in rsi.db rsid-scope.env install/rsid; do
                [[ ! -e $parent/$marker && ! -L $parent/$marker ]] ||
                    die "Old harness marker in $parent"
            done
            parent=${parent%/*}
        done
    done
}

private_dir() {
    check_path "$1"
    if [[ $os == Darwin ]]; then
        # #1629: check all 07777 mode bits via stat -f %Op (catching setuid/setgid/sticky) and Darwin physical path resolution.
        [[ $(darwin_resolve_physical "$1") == "$1" && ! -L $1 ]] || die "Redirected demo directory: $1"
        [[ -e $1 ]] || mkdir -m 700 -- "$1"
        [[ -d $1 && -O $1 ]] && darwin_mode_is "$1" 0700 ||
            die "Expected a private directory owned by you (0700): $1"
        return 0
    fi
    [[ $(realpath -m -- "$1") == "$1" && ! -L $1 ]] || die "Redirected demo directory: $1"
    [[ -e $1 ]] || mkdir -m 700 -- "$1"
    [[ -d $1 && -O $1 && $(stat -c %a -- "$1") == 700 ]] ||
        die "Expected a private directory owned by you (0700): $1"
}

if [[ $os == Darwin ]]; then
    # #1625: resolve binary directory without GNU realpath -ms/-m.
    bins=$(darwin_resolve_lexical "$bins")
    check_path "$bins"
    [[ $(darwin_resolve_physical "$bins") == "$bins" ]] || die "Give the physical binary directory"
else
    bins=$(realpath -ms -- "$bins")
    check_path "$bins"
    [[ $(realpath -m -- "$bins") == "$bins" ]] || die "Give the physical binary directory"
fi
programs=(seed seedd seed-agent-mcp seed-rpc seed-turn-shim)
for name in "${programs[@]}"; do
    [[ -f $bins/$name && -x $bins/$name && ! -L $bins/$name ]] ||
        die "Expected a plain executable at $bins/$name"
done
# #1629: verify SHA256SUMS fail-closed when present on both Linux and Darwin.
if [[ -e $bins/SHA256SUMS || -L $bins/SHA256SUMS ]]; then
    [[ -f $bins/SHA256SUMS && ! -L $bins/SHA256SUMS ]] ||
        die "Expected a regular file at $bins/SHA256SUMS"
    if [[ $os == Darwin ]]; then
        sha_out=$(cd "$bins" && LC_ALL=C shasum -a 256 -c --strict -- SHA256SUMS) ||
            die "Checksum verification failed for $bins/SHA256SUMS"
    else
        sha_out=$(cd "$bins" && LC_ALL=C sha256sum -c --strict -- SHA256SUMS) ||
            die "Checksum verification failed for $bins/SHA256SUMS"
    fi
    for name in "${programs[@]}"; do
        grep -Eq "^(\./)?${name}: OK$" <<<"$sha_out" ||
            die "Missing verified checksum in $bins/SHA256SUMS for $name"
    done
fi

# The daemon finds the worker slice relative to its own user manager cgroup.
if [[ $os != Darwin ]]; then
    if ! grep -Fq "/user@$UID.service/" /proc/self/cgroup; then
        [[ $mode == real ]] || die "Run the rehearsal in a systemd user scope"
        [[ -z ${DEMO_SCOPE_ENTERED:-} ]] || die "Failed to enter the systemd user manager cgroup"
        timeout -k 2 10 systemctl --user list-units --no-pager >/dev/null ||
            die "Cannot reach the systemd user manager"
        echo "Starting the demo in a systemd user scope."
        export DEMO_SCOPE_ENTERED=1 PATH=$login_path
        exec /usr/bin/systemd-run --user --scope --collect -- "$0" "${original[@]}"
    fi
fi

private_dir "$root"
private_dir "$demo"
if [[ $os == Darwin ]]; then
    # #1625: macOS stat -f formats output instead of statfs; check mount fstype via df and /sbin/mount.
    demo_mp=$(/bin/df -P "$demo" | awk 'NR==2 {sub(/^([^[:space:]]+[[:space:]]+){5}/, ""); print}')
    demo_fs=$(/sbin/mount | awk -v mp="$demo_mp" '{
        idx = index($0, " on " mp " (")
        if (idx > 0) {
            rest = substr($0, idx + length(" on " mp " ("))
            sub(/[,)].*/, "", rest)
            print rest
            exit
        }
    }')
    [[ -n $demo_fs ]] || die "Cannot determine filesystem type for $demo"
    case $demo_fs in tmpfs|ramfs|mfs) die "$demo must be on disk" ;; esac
else
    case $(stat -f -c %T "$demo") in tmpfs|ramfs) die "$demo must be on disk" ;; esac
fi

# The stand-in uses the same worker fence and CLI stream as the real launch.
# Only the masked namespace sees substitute systemd programs and slice files.
rehearse() {
    # Keep tools in scope for the EXIT trap even when bwrap fails.
    local workers mib high limit
    local -a flags=(--stand-in)
    if [[ $preflight == yes ]]; then flags+=(--preflight); fi
    tools=$(mktemp -d "$demo/tools.XXXXXXXX")
    trap 'rm -rf -- "$tools"' EXIT
    trap 'exit 143' HUP INT QUIT TERM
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
    private_dir "$demo/user"
    if [[ $os == Darwin ]]; then
        # #1625: macOS has no bwrap and Seatbelt forbids nesting; isolate with env -i, private HOME/SEED_* under root and stand-in tools only.
        cp -- "$0" "$tools/try-it.sh"
        chmod 700 "$tools/try-it.sh"
        (
            cd "$demo"
            # #1629: exec the stand-in shell so no intermediate subshell remains holding cwd under $root.
            exec /usr/bin/env -i PATH=/usr/bin:/bin HOME="$demo/user" \
                LANG=C.UTF-8 TERM="${TERM:-xterm-256color}" \
                SEED_DEMO_ROOT="$root" DEMO_TOOLS="$tools" DEMO_STANDIN_ENTERED=1 \
                /bin/bash -p "$tools/try-it.sh" "${flags[@]}" "$bins"
        )
        exit 0
    fi
    local -a demo_root_env=()
    if [[ -n ${SEED_DEMO_ROOT:-} ]]; then demo_root_env=(SEED_DEMO_ROOT="$root"); fi
    bwrap --dev-bind / / --die-with-parent --unshare-net --unshare-pid --proc /proc \
        --tmpfs "$account" --tmpfs "$account/.rsi" --tmpfs "$account/rsi" \
        --tmpfs "$account/.cargo" --tmpfs /srv/rsi-build --tmpfs "$runtime" --tmpfs /tmp \
        --ro-bind "$tools/systemctl" /usr/bin/systemctl \
        --ro-bind "$tools/systemd-run" /usr/bin/systemd-run \
        --ro-bind "$tools/view" "$manager" --ro-bind "$(realpath "$0")" "$runtime/try-it.sh" \
        --chdir "$demo" /usr/bin/env -i PATH=/usr/bin:/bin HOME="$demo/user" \
        LANG=C.UTF-8 TERM="${TERM:-xterm-256color}" DEMO_TOOLS="$tools" \
        ${demo_root_env[@]+"${demo_root_env[@]}"} \
        /bin/bash -p "$runtime/try-it.sh" "${flags[@]}" "$bins"
    exit 0
}

if [[ $mode == stand-in ]]; then
    if [[ $os == Darwin ]]; then
        # #1625: verify Darwin stand-in env -i isolation and ensure no real provider CLI is on stand-in PATH.
        if [[ ${DEMO_STANDIN_ENTERED:-} != 1 || $0 != "$demo"/tools.*/try-it.sh ]]; then rehearse; fi
        [[ $HOME == "$demo/user" && ${DEMO_TOOLS:-} == "$demo"/tools.* ]] ||
            die "Missing stand-in isolation"
        [[ $(darwin_resolve_physical "$PWD") == "$demo" ]] || die "Stand-in must start in $demo"
        check_path "$HOME"
        check_path "$DEMO_TOOLS"
        for tool in claude systemctl systemd-run; do
            [[ -f $DEMO_TOOLS/$tool && -x $DEMO_TOOLS/$tool && ! -L $DEMO_TOOLS/$tool ]] ||
                die "Missing stand-in tool: $DEMO_TOOLS/$tool"
        done
        cli=$DEMO_TOOLS/claude
        [[ $(PATH="$DEMO_TOOLS:/usr/bin:/bin" type -P claude) == "$cli" ]] ||
            die "Stand-in claude is shadowed on PATH"
        for prov in codex agy gemini; do
            if PATH="$DEMO_TOOLS:/usr/bin:/bin" type -P "$prov" >/dev/null 2>&1; then
                die "Refusing real provider CLI on stand-in PATH: $prov"
            fi
        done
    else
        if [[ $0 != "$runtime/try-it.sh" ]]; then rehearse; fi
        [[ $HOME == "$demo/user" && ${DEMO_TOOLS:-} == "$demo"/tools.* && ! -e $runtime/bus ]] ||
            die "Missing stand-in mask"
        for mount in "$account/.rsi" "$account/rsi" "$account/.cargo" /srv/rsi-build; do
            [[ $(stat -f -c %T "$mount") == tmpfs ]] || die "Not tmpfs: $mount"
            mountpoint -q "$mount" ||
                die "Missing mask on $mount"
        done
        cli=$DEMO_TOOLS/claude
    fi
else
    [[ $HOME == "$account" ]] || die "Run from your normal login with its original HOME"
    check_path "$account/.claude"
    check_path "$account/.claude.json"
    cli=$(PATH=$login_path type -P claude) || die "Claude CLI unavailable on PATH"
fi
[[ $cli == /* && -f $cli && -x $cli ]] || die "No executable Claude CLI at $cli"
check_path "$cli"

demo_lock_dir=
exec 9<"$demo"
if [[ $os == Darwin ]]; then
    # #1625: stock macOS lacks flock in /usr/bin:/bin; use lockf on fd 9 with mkdir fallback.
    if command -v lockf >/dev/null 2>&1; then
        lockf -s -t 0 9 || die "A demo is already using $demo"
    elif command -v flock >/dev/null 2>&1; then
        flock -n 9 || die "A demo is already using $demo"
    else
        mkdir -- "$demo/.try-it.lock" 2>/dev/null || die "A demo is already using $demo"
        demo_lock_dir=$demo/.try-it.lock
    fi
else
    flock -n 9 || die "A demo is already using $demo"
fi
for path in "$home" "$logs" "$demo/tmp"; do private_dir "$path"; done
for path in "$repo" "$sock" "$home"/{seedd.lock,daemon.operator-key,seed.db,seed.db-wal,seed.db-shm,tui.log,sandboxes}; do
    [[ ! -L $path ]] || die "Refusing redirected path $path"
done

# Children get no inherited API keys, agent tokens, git redirects or settings.
if [[ $os == Darwin ]]; then
    # #1625: pin SEED_SANDBOX_BASE under demo home and keep stand-in PATH free of real provider CLIs.
    if [[ $mode == stand-in ]]; then
        child_path="${cli%/*}:/usr/bin:/bin"
    else
        child_path="${cli%/*}:/usr/local/bin:/usr/bin:/bin"
    fi
    clean=(/usr/bin/env -i HOME="$HOME" SEED_HOME="$home" SEED_DAEMON_SOCKET_PATH="$sock"
        SEED_SANDBOX_BASE="$home/sandboxes"
        TERM="${TERM:-xterm-256color}" COLORTERM="${COLORTERM:-}" LANG="${LANG:-C.UTF-8}"
        PATH="$child_path" TMPDIR="$demo/tmp")
else
    clean=(/usr/bin/env -i HOME="$HOME" SEED_HOME="$home" SEED_DAEMON_SOCKET_PATH="$sock"
        TERM="${TERM:-xterm-256color}" COLORTERM="${COLORTERM:-}" LANG="${LANG:-C.UTF-8}"
        XDG_RUNTIME_DIR="$runtime" PATH="${cli%/*}:/usr/local/bin:/usr/bin:/bin" TMPDIR="$demo/tmp")
fi
if [[ ! -e $repo ]]; then
    stage=$(mktemp -d "$demo/tmp/repo.XXXXXXXX")
    trap 'rm -rf -- "$stage"' EXIT
    printf '# Seed demo\n' >"$stage/README.md"
    git_cmd=(env -i PATH="$PATH" HOME="$stage" GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null
        git -C "$stage" -c core.hooksPath=/dev/null -c user.name="Seed demo" -c user.email=seed@example.invalid)
    "${git_cmd[@]}" init -q --initial-branch=main --template=
    "${git_cmd[@]}" add -- README.md
    "${git_cmd[@]}" commit -q --no-gpg-sign -m "Start the demo"
    if [[ $os == Darwin ]]; then
        # #1625: BSD mv has no -T flag; verify target is absent under the demo lock before moving.
        [[ ! -e $repo && ! -L $repo ]] || die "Demo repository appeared unexpectedly: $repo"
        mv -- "$stage" "$repo"
    else
        mv -T "$stage" "$repo"
    fi
    trap - EXIT
fi
private_dir "$repo"
[[ -d $repo/.git && ! -L $repo/.git ]] || die "Expected the original demo repository at $repo"
cd "$repo"
if [[ $os == Darwin ]]; then
    # #1625: use portable timeout wrapper for claude auth status on macOS.
    darwin_timeout 2 12 "${clean[@]}" "$cli" auth status --json </dev/null 9<&- | jq -e '.loggedIn == true' >/dev/null ||
        die "Claude login unavailable. Check claude auth status before starting the demo."
else
    timeout -k 2 12 "${clean[@]}" "$cli" auth status --json </dev/null 9<&- | jq -e '.loggedIn == true' >/dev/null ||
        die "Claude login unavailable. Check claude auth status before starting the demo."
fi

systemctl_user() { timeout -k 2 12 systemctl --user --no-pager "$@"; }
units() {
    [[ $os != Darwin ]] || return 0
    [[ $mode == real ]] || return 0
    systemctl_user list-units --no-legend --plain 'seed.slice' 'seed-*.slice' 'seed-*.scope' 'seed-*.service' |
        awk '{print $1}' | sort
}
before=$(units) || die "Cannot reach the systemd user manager"

check_units() {
    local name path after
    [[ $os != Darwin ]] || return 0
    [[ $mode == real ]] || return 0
    # Never stop an existing shared slice, or one with processes in it.
    for name in seed-workers.slice seed.slice; do
        grep -Fxq "$name" <<<"$before" && continue
        path=$manager/seed.slice
        [[ $name == seed.slice ]] || path+=/$name
        if [[ -e $path/cgroup.events ]] && grep -qx 'populated 0' "$path/cgroup.events"; then
            systemctl_user stop "$name" || return 1
        fi
    done
    after=$(units) || return 1
    diff -u <(printf '%s\n' "$before") <(printf '%s\n' "$after")
}

# A private socket, owned by us, whose health reply names our exact child.
rpc() {
    local key=$home/daemon.operator-key
    if [[ $os == Darwin ]]; then
        # #1629: check all 07777 mode bits via stat -f %Op for socket and key, and use portable timeout wrapper.
        [[ -S $sock && -O $sock && ! -L $sock ]] && darwin_mode_is "$sock" 0600 || return 1
        [[ -f $key && -O $key && ! -L $key ]] && darwin_mode_is "$key" 0600 || return 1
        darwin_timeout 2 12 "${clean[@]}" "$bins/seed-rpc" --operator-key-stdin --socket "$sock" "$@" \
            <"$key" 9<&- 2>>"$log" |
            jq -ce 'if .error then error(.error.message) else .result end'
        return $?
    fi
    [[ -S $sock && -O $sock && ! -L $sock && $(stat -c %a "$sock") == 600 ]] || return 1
    # Pass the file only to this request, never through argv or the environment.
    [[ -f $key && -O $key && ! -L $key && $(stat -c %a "$key") == 600 ]] || return 1
    timeout -k 2 12 "${clean[@]}" "$bins/seed-rpc" --operator-key-stdin --socket "$sock" "$@" \
        <"$key" 9<&- 2>>"$log" |
        jq -ce 'if .error then error(.error.message) else .result end'
}

health() {
    local report
    report=$(rpc GetHealthStatus) || die "No health reply from seedd. See $log"
    jq -e --argjson pid "$daemon" '.daemon_pid == $pid' <<<"$report" >/dev/null ||
        die "The socket does not belong to the daemon just started"
    if [[ $os == Darwin ]] && jq -e '.worker_fs_isolation | .mode == "enforce" and .state == "unsupported" and ((.reason // "") | contains("already runs under a Seatbelt profile"))' <<<"$report" >/dev/null; then
        # #1625: fail closed with a clear diagnostic when already inside a macOS Seatbelt profile.
        die "Worker fence cannot enforce: already running inside a Seatbelt profile (macOS forbids nested Seatbelt). Run outside Seatbelt. See $log"
    fi
    jq -e '.worker_fs_isolation | .mode == "enforce" and .state == "enforcing"' <<<"$report" >/dev/null ||
        die "Worker fence is not enforcing. See $log"
    if [[ $os == Darwin ]]; then
        # #1629: fail closed on any unfenced/unknown live session or non-zero unconfined_launches counter.
        jq -e '(.worker_fs_isolation_sessions.unfenced == 0) and (.worker_fs_isolation_sessions.unknown == 0) and ((.worker_fs_isolation.unconfined_launches // 0) == 0)' <<<"$report" >/dev/null ||
            die "Worker fence reported unfenced or unconfined launches. See $log"
    fi
    jq -e '.provider_claude_available == true' <<<"$report" >/dev/null || die "seedd cannot find Claude"
    jq -r '.startup_recovery_preserved_sessions[] | "Preserved session \(.session_id): \(.reason)"' <<<"$report" >&2
    jq -r '"Fence enforcing. Claude available. Confined launches \(.worker_fs_isolation.confined_launches)."' <<<"$report"
}

stop_child() {
    local pid=$1 limit=$2
    kill -TERM "$pid" 2>/dev/null || :
    if [[ $os == Darwin ]]; then
        # #1625: BSD tail lacks --pid; poll child liveness by pid before escalating to SIGKILL.
        local waited=0 max_ticks=$((limit * 10))
        while darwin_child_alive "$pid"; do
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

cleanup() {
    local rc=$1
    trap - EXIT
    trap '' HUP INT QUIT TERM
    set +e
    if [[ -n $terminal ]]; then stop_child "$terminal" 4; fi
    if [[ -n $tty_state ]]; then stty "$tty_state" || rc=1; fi
    if [[ -n $daemon ]]; then
        stop_child "$daemon" 30 || rc=1
        if [[ -e $sock || -L $sock ]] || ! grep -q '^seedd stopped: .*socket removed' "$log"; then
            echo "Daemon did not shut down cleanly. See $log" >&2
            rc=1
        fi
        if [[ $os == Darwin ]]; then
            # #1625: BSD pgrep lacks -s; verify by daemon pid, process group (-g) and parent (-P).
            if kill -0 "$daemon" 2>/dev/null; then
                echo "Daemon pid $daemon still exists" >&2
                rc=1
            fi
            pgrep -g "$daemon" -l
            if [[ $? != 1 ]]; then
                echo "Cannot confirm the daemon process group is empty" >&2
                rc=1
            fi
            pgrep -P "$daemon" -l
            if [[ $? != 1 ]]; then
                echo "Cannot confirm the daemon has no remaining child processes" >&2
                rc=1
            fi
            # #1629: check for reparented or setsid worker processes via pgrep -f and lsof +D before cleanup exits.
            local home_re leftover_lsof
            home_re=$(printf '%s\n' "$home" | sed 's/[.[*^$()+?{|\]/\\&/g')
            pgrep -f -l -- "$home_re"
            if [[ $? != 1 ]]; then
                echo "Cannot confirm no leftover processes reference $home" >&2
                rc=1
            fi
            if [[ ! -x /usr/sbin/lsof ]]; then
                echo "Cannot confirm no processes hold open files under $root (/usr/sbin/lsof missing)" >&2
                rc=1
            else
                leftover_lsof=$(cd / && exec 9<&- && exec /usr/sbin/lsof -nP -t +D "$root" 2>/dev/null)
                leftover_lsof=$(printf '%s\n' "$leftover_lsof" | awk -v self="$$" 'NF && $1 != self')
                if [[ -n $leftover_lsof ]]; then
                    echo "Leftover processes still hold open files under $root: $leftover_lsof" >&2
                    rc=1
                fi
            fi
        else
            pgrep -s "$daemon" -l
            if [[ $? != 1 ]]; then
                echo "Cannot confirm the daemon session is empty" >&2
                rc=1
            fi
        fi
        if ! check_units; then
            echo "Seed units changed or the user manager is unavailable" >&2
            rc=1
        fi
        if ((rc == 0)); then echo "Daemon stopped. No demo processes or new seed units remain."; fi
    fi
    if [[ -n ${demo_lock_dir:-} ]]; then rmdir -- "$demo_lock_dir" 2>/dev/null || :; fi
    printf 'Seed home %s\nLogs %s and %s/tui.log\n' "$home" "$logs" "$home"
    exit "$rc"
}

daemon=
terminal=
tty_state=
if [[ $os == Darwin ]]; then
    # #1625: BSD mktemp only randomizes trailing X characters.
    log=$(mktemp "$logs/seedd.log.XXXXXXXX")
else
    log=$(mktemp "$logs/seedd-XXXXXXXX.log")
fi
echo "Daemon log $log"
trap 'cleanup "$?"' EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 131' QUIT
trap 'exit 143' TERM
if [[ $os == Darwin ]]; then
    # #1625: stock macOS lacks setsid; use job control to give seedd its own process group (pgid == pid).
    set -m
    "${clean[@]}" "$bins/seedd" --home "$home" </dev/null >>"$log" 2>&1 9<&- &
    daemon=$!
    set +m
else
    setsid "${clean[@]}" "$bins/seedd" --home "$home" </dev/null >>"$log" 2>&1 9<&- &
    daemon=$!
fi
deadline=$((SECONDS + 30))
while [[ ! -S $sock ]]; do
    if [[ $os == Darwin ]]; then
        darwin_child_alive "$daemon" || die "seedd exited during startup. See $log"
    else
        kill -0 "$daemon" 2>/dev/null || die "seedd exited during startup. See $log"
    fi
    ((SECONDS < deadline)) || die "Timed out waiting for seedd. See $log"
    sleep 0.1
done
health
if [[ $os == Darwin && $mode == stand-in ]]; then
    # #1625: verify seedd holds no off-limits paths open during the macOS stand-in run.
    darwin_check_lsof "$daemon"
fi
project=$(rpc ListProjects | jq -c --arg dir "$repo" 'map(select(.path == $dir))[0]') ||
    die "Cannot list projects. See $log"
if [[ $project == null ]]; then
    project=$(rpc CreateProject --params "$(jq -cn --arg path "$repo" '{name:"demo",path:$path}')") ||
        die "Cannot register the demo repository. See $log"
fi
jq -er --arg dir "$repo" 'select(.path == $dir and .id) | "Project \(.name) at \(.path)"' <<<"$project" ||
    die "Unexpected project registration"
if [[ $os == Darwin && $mode == stand-in ]]; then
    # #1625: re-verify lsof after project registration (daemon_git) before shutdown.
    darwin_check_lsof "$daemon"
fi
[[ $preflight == no ]] || exit 0

# No job control here. Keep the terminal in our foreground process group
# with the real tty, while wait lets a signal to the launcher run cleanup.
tty_state=$(stty -g)
"${clean[@]}" "$bins/seed" <&0 9<&- &
terminal=$!
rc=0
if [[ $os == Darwin ]]; then
    # #1625: macOS /bin/bash is 3.2 and lacks wait -n -p; poll child liveness until either exits.
    while darwin_child_alive "$terminal" && darwin_child_alive "$daemon"; do
        sleep 0.1
    done
    if ! darwin_child_alive "$terminal"; then
        finished=$terminal
        wait "$terminal" || rc=$?
    else
        finished=$daemon
        wait "$daemon" || rc=$?
    fi
else
    wait -n -p finished "$terminal" "$daemon" || rc=$?
fi
[[ $finished == "$terminal" ]] || die "seedd stopped unexpectedly. See $log"
terminal=
health
cleanup "$rc"
