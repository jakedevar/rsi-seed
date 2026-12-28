#!/bin/bash -p
# #9666: offline Linux upgrade gate for two trusted, staged Seed bundles.
set -euo pipefail
umask 077
export PATH=/usr/bin:/bin
shopt -s dotglob
if [[ $# != 2 || $OSTYPE != linux* ]]; then
    echo "Usage: $0 OLD_BINS NEW_BINS (Linux)" >&2
    echo "U3b SKIP means no default rustup or system Rust toolchain was available. Real Cargo remains unproven." >&2
    exit 2
fi
missing=()
for tool in bwrap socat jq sqlite3; do
    [[ -x $(command -v "$tool") ]] || missing+=("$tool")
done
(( ${#missing[@]} == 0 )) || { echo "Missing required tools: ${missing[*]}" >&2; exit 2; }
old=$(realpath -e "$1")
new=$(realpath -e "$2")
[[ $old != "$new" ]]
for dir in "$old" "$new"; do (cd "$dir" && sha256sum --strict --quiet -c SHA256SUMS); done
snapshot() {
    sha256sum "$old"/* "$new"/* || return 1
    if [[ -e $HOME/try-seed ]]; then sha256sum "$HOME/try-seed"; fi
}
before=$(snapshot)
root=$(mktemp -d "${TMPDIR:-/var/tmp}/seed-upgrade.XXXXXXXX")
cleanup() {
    local rc=$?
    trap - EXIT
    if rm -rf -- "$root" && [[ ! -e $root ]] && after=$(snapshot) && [[ $after == "$before" ]]; then
        echo 'U6 PASS PID namespace closed, systemd masked, root removed, both bundles and ~/try-seed unchanged'
    else
        echo 'U6 FAIL cleanup or SHA256 comparison'
        rc=1
    fi
    exit "$rc"
}
trap cleanup EXIT

# #9666, #9681: reuse shared stand-in tools and slice fixture from seed-env.sh.
mkdir "$root"/{tools,user,tmp,repo,stand-in}
seed_self=$0
while [[ -L $seed_self ]]; do seed_link=$(readlink "$seed_self"); [[ $seed_link == /* ]] && seed_self=$seed_link || seed_self=$(dirname "$seed_self")/$seed_link; done
# shellcheck source=scripts/seed/seed-env.sh
source "$(dirname "$seed_self")/seed-env.sh"
seed_write_standin_tools Linux "$root/tools"

# #9664: like agent_tools_s4a, model the exact minted unit only for the private RPC peers.
echo '0::/' >"$root/peer"
# shellcheck disable=SC2016
sed -i '2i for arg do case "$arg" in --unit=seed-worker-*.scope) echo "0::/seed-workers.slice/${arg#--unit=}" >/var/tmp/peer ;; esac; done' "$root/tools/systemd-run"
mv "$root/tools/claude" "$root/tools/provider"
cat >"$root/tools/claude" <<'PROVIDER'
#!/bin/sh
set -eu
for prompt do :; done
case "$prompt" in
    *'source="scheduled-wake"'*) printf '%s\n' "$prompt" >>wake-prompts; exec /var/tmp/tools/provider "$@" ;;
    *submit-good*) package=good ;;
    *submit-bad*) package=bad ;;
    *submit-valid*) package=valid ;;
    *submit-invalid*) package=invalid ;;
    *submit-pending*) package=pending ;;
    *) exec /var/tmp/tools/provider "$@" ;;
esac
params=$(printf '{"kind":"build","name":"%s","idempotency_key":"%s","wake":"on_finish","params":{"command":"check","package":"%s"}}' "$package" "$package" "$package")
# #9658: keep the caller socket inside the worker fence. Only FIFOs carry the RPC to its peer.
socat "UNIX-LISTEN:$package.sock" STDIO >"$package.in" <"$package.out" &
relay=$!
while [ ! -S "$package.sock" ]; do sleep .02; done
/new/seed-rpc --seed --socket "$PWD/$package.sock" AgentSubmitJob --params "$params" >"$package.json" 2>"$package.err"
wait "$relay"
exec /var/tmp/tools/provider "$@"
PROVIDER
cat >"$root/stand-in/cargo" <<'CARGO'
#!/bin/sh
set -eu
# #9666: prove the job cannot open a known file outside its sandbox.
if ( : </var/tmp/state/seed.db ) 2>/dev/null; then exit 90; fi
test -z "${SEED_SESSION_TOKEN:-}" || exit 91
case " $* " in
    *" -p good "*) echo proof-good ;;
    *" -p bad "*) echo proof-bad >&2; exit 7 ;;
    *" -p pending "*) exec sleep 120 ;;
    *) exit 92 ;;
esac
CARGO
chmod 700 "$root/tools/claude" "$root/stand-in/cargo"

# Never run the daemon driver outside the private mount, network and PID namespaces.
cat >"$root/driver" <<'DRIVER'
set -Eeuo pipefail
umask 077
step=U1
trap 'echo "$step FAIL driver line $LINENO exit $?"; grep -v "^seedd env:" daemon.log | tail -n 5 >&2' ERR
home=/var/tmp/state
sock=$home/daemon.sock
export SEED_HOME=$home SEED_DAEMON_SOCKET_PATH=$sock
git init -q -b main --template= repo
git -C repo -c user.name=demo -c user.email=demo@example.invalid commit -qm demo --allow-empty
rpc() {
    timeout 8 "$bins/seed-rpc" --operator-key-stdin --socket "$sock" "$@" <"$home/daemon.operator-key" 2>>rpc.log |
        jq -c 'if .error then error(.error.message) else .result end'
}
sql() { sqlite3 -readonly -cmd '.timeout 3000' "$home/seed.db" "$1"; }
check() { jq -e "$@" >/dev/null; }
start() {
    bins=$1
    shift
    "$@" "$bins/seedd" --home "$home" >daemon.log 2>&1 &
    process=$!
    deadline=$((SECONDS+15))
    while [[ ! -S $sock ]]; do
        kill -0 "$process"
        (( SECONDS < deadline ))
        sleep .1
    done
    daemon=$(rpc GetHealthStatus | jq -er 'select(.worker_fs_isolation |
        .mode=="enforce" and .state=="enforcing") | .daemon_pid')
    [[ $daemon =~ ^[1-9][0-9]*$ && $(readlink "/proc/$daemon/exe") == "$bins/seedd" ]]
}
stop() {
    rpc GetHealthStatus | check '.worker_fs_isolation | .confined_launches > 0 and (.unconfined_launches // 0)==0'
    kill -TERM "$daemon"
    wait "$process"
    [[ ! -e $sock ]]
    grep -q '^seedd stopped: turns_stopped=0 socket removed' daemon.log
}
events() { rpc GetConversation --params "$session"; }
listed() { rpc ListSessions | check --arg id "$sid" 'any(.[]; .id==$id and .status=="Completed")'; }
settled() {
    deadline=$((SECONDS+12))
    while (( SECONDS < deadline )); do
        state=$(rpc GetSession --params "$session" | jq -r .status)
        [[ $state != Failed && $state != Interrupted ]]
        if [[ $state == Completed ]] && events | check --argjson n "$1" '[.[]|select(.content=="PONG from the stand-in provider")]|length==$n'; then return; fi
        sleep .2
    done
    echo "Timed out waiting for $1 replies, last state $state" >&2
    return 1
}
resume() {
    rpc ContinueSession --params "$(jq -c --arg q "$1" '.+{query:$q,idempotency_key:$q}' <<<"$session")" >/dev/null
    settled "$2"
}
gate() {
    timeout 90 "$1/seedd" --probation-gate --candidate "$2/seedd" --home "$home" >receipt 2>gate.log || { cat gate.log receipt >&2; return 1; }
    check --arg sha "$(sha256sum "$2/seedd" | cut -d' ' -f1)" '
        .passed and .candidate_sha256==$sha and .source_db_untouched and .backward_compatibility_ok and
        (.compatibility_report | .baseline_user_version==1 and .baseline_seed_version==1 and .preexisting_rows_intact)' receipt
}
start /old
rpc CreateProject --params '{"name":"demo","path":"/var/tmp/repo"}' >/dev/null
sid=$(rpc LaunchSession --params '{"query":"first","working_dir":"/var/tmp/repo","tags":["proof"]}' | jq -er .session_id)
session=$(jq -cn --arg session_id "$sid" '{session_id:$session_id}')
settled 1
sandbox=$(rpc GetSession --params "$session" | jq -er .sandbox_root)
events >first
stop
echo "U1 PASS old created home, session=$sid PONG=1 clean stop"

step=U2
gate /old /new
start_new() {
    local name PATH="$1:$PATH"
    shift
    local -a mounts=()
    for name do
        mkfifo "$sandbox/$name.in" "$sandbox/$name.out"
        socat STDIO "UNIX-CONNECT:$sock" <"$sandbox/$name.in" >"$sandbox/$name.out" &
        mounts+=(--ro-bind /var/tmp/peer "/proc/$!/cgroup")
    done
    start /new bwrap --die-with-parent --dev-bind / / "${mounts[@]}" --
}
start_new /var/tmp/stand-in good bad
[[ $(sql "PRAGMA user_version; SELECT value FROM daemon_settings WHERE key='seed_schema_baseline_version'") == $'1\n1' ]]
listed
events | cmp first -
resume second 2
echo 'U2 PASS probation accepted, schema=1 baseline=1, listed with unchanged events, PONG=2'

step=U3
job() {
    local id log=${5:-proof-$1}
    resume "submit-$1" "$4"
    id=$(sql "SELECT id FROM agent_jobs WHERE owner_session_id='$sid' AND name='$1' AND state='$2' AND exit_code=$3")
    [[ $id =~ ^[0-9a-f-]{36}$ ]]
    check --arg id "$id" --arg sid "$sid" '.result | .id==$id and .owner_session_id==$sid' "$sandbox/$1.json"
    [[ $(grep -Fc "\"id\":\"$id\"" "$sandbox/wake-prompts") == 1 ]]
    if [[ $# == 4 ]]; then
        grep -Fxq "$log" "$home/jobs/$id.log"
    else
        grep -Fq "$log" "$home/jobs/$id.log"
    fi
    events | check --arg id "$id" --arg state "$2" --argjson code "$3" --arg log "$log" '
        [.[] | select(.metadata.delivery=="scheduled_wake" and (.content|contains($id)))] |
        length==1 and (.[0].content | split("\n") | any(.[]; (fromjson? | .jobs[]? |
            .id==$id and .state==$state and .exit_code==$code and (.log_excerpt|contains($log)))))'
    echo "$step $1 job=$id $2 exit=$3 wakes=1"
}
delivered() {
    [[ $(sql "SELECT count(*) FROM operator_messages WHERE state='delivered' AND idempotency_key LIKE 'seed_wake_fire:%'") == "$1" ]]
}
job good succeeded 0 4
job bad failed 7 6
delivered 2
stop
echo 'U3 PASS fenced jobs succeeded exit=0 wakes=1, failed exit=7 wakes=1, both logs delivered, PONG=6'

step=U3b
wakes=2
if [[ -x $HOME/.cargo/bin/cargo || ( -x /usr/bin/cargo && -x /usr/bin/rustc ) ]]; then
    rustbin=$HOME/.cargo/bin
    cargo=/usr/bin/cargo
    if [[ -x $rustbin/cargo ]]; then cargo=$("$rustbin/rustup" which cargo); fi
    echo '[workspace]
members = ["valid", "invalid"]' >"$sandbox/Cargo.toml"
    for name in valid invalid; do
        mkdir -p "$sandbox/$name/src"
        printf '[package]\nname = "%s"\nversion = "0.1.0"\nedition = "2021"\n' "$name" >"$sandbox/$name/Cargo.toml"
    done
    echo 'pub fn proof() {}' >"$sandbox/valid/src/lib.rs"
    echo 'compile_error!(concat!("proof-invalid via ", env!("CARGO")));' >"$sandbox/invalid/src/lib.rs"
    start_new "$rustbin" valid invalid
    job valid succeeded 0 8 'Checking valid v0.1.0'
    job invalid failed 101 10 "error: proof-invalid via $cargo"
    wakes=4
    delivered 4
    stop
    versions=$("$cargo" -V && "${cargo%/*}/rustc" -V)
    echo "U3b $cargo ${versions//$'\n'/, }"
    echo 'U3b PASS real cargo check succeeded exit=0 wakes=1, failed exit=101 wakes=1, compiler error delivered, PONG=10'
else
    echo 'U3b SKIP no default rustup or system Rust toolchain'
fi

step=U4
start_new /var/tmp/stand-in pending
pongs=$((3+2*wakes))
resume submit-pending "$pongs"
pending_id=$(sql "SELECT id FROM agent_jobs WHERE owner_session_id='$sid' AND name='pending' AND state='running'")
[[ $pending_id =~ ^[0-9a-f-]{36}$ ]]
events >upgraded
stop
pending() {
    sql "SELECT j.state,j.exit_code,json_extract(j.result_json,'$.reason'),w.enabled,w.run_count
         FROM agent_jobs j JOIN scheduled_jobs w ON j.wake_job_id=w.id
         WHERE j.id='$pending_id' AND w.wake_mode='when'"
}
waiting='lost||daemon_shutdown|1|0'
fired='lost||daemon_shutdown|0|1'
[[ $(pending) == "$waiting" ]]
echo "U4 pending job=$pending_id lost reason=daemon_shutdown exit=NULL wakes=0"
gate /new /old
start /old

# #9678: Observe several dispatcher ticks. A daemon that evaluates "when"
# disables the wake atomically with queueing it. Its turn may still be starting.
deadline=$((SECONDS+5))
while :; do
    observed=$(pending)
    [[ $observed == "$waiting" && $SECONDS -lt $deadline ]] || break
    sleep .2
done
case "$observed" in
    "$waiting") runs=0 ;;
    "$fired") runs=1 ;;
    *) echo "U4 unexpected pending job and wake: $observed" >&2; exit 1 ;;
esac
wakes=$((wakes+runs))
pongs=$((pongs+runs))
settled "$pongs"
listed
# A startup wake can append events before the first RPC. Preserve the exact
# pre-stop prefix and check the lost-job report in the appended events.
saved=$(jq length upgraded)
events >reopened
jq -c --argjson n "$saved" '.[:$n]' reopened | cmp upgraded -
if (( runs )); then
    check --argjson n "$saved" --arg id "$pending_id" '
        [.[$n:][] | select(.metadata.delivery=="scheduled_wake")] |
        length==1 and (.[0].content | split("\n") | any(.[]; fromjson? |
            .timed_out==false and (.jobs | length==1) and
            (.jobs[0] | .id==$id and .state=="lost" and has("exit_code") and .exit_code==null)))' reopened
else
    cmp upgraded reopened
fi
resume rollback "$((pongs+1))"
# #9666: reject a busy rollback dispatcher using a full CPU second in two idle seconds.
ticks() { awk '{print $14+$15}' "/proc/$daemon/stat"; }
idle_start=$(ticks)
sleep 2
(( $(ticks) - idle_start < $(getconf CLK_TCK) ))
listed
events >rolled_back
jq -c --argjson n "$(jq length reopened)" '.[:$n]' rolled_back | cmp reopened -
check --argjson n "$wakes" '[.[]|select(.metadata.delivery=="scheduled_wake")]|length==$n' rolled_back
stop
[[ $(grep -Fc 'source="scheduled-wake"' "$sandbox/wake-prompts") == "$wakes" ]]
awk -v id="\"id\":\"$pending_id\"" -v runs="$runs" '
    index($0, id) { matches++ }
    END { exit (matches + 0 != runs) }
' "$sandbox/wake-prompts"
[[ $(sql "SELECT count(*) FROM agent_jobs j JOIN scheduled_jobs w ON j.wake_job_id=w.id
          JOIN operator_messages m ON m.idempotency_key='seed_wake_fire:'||w.id AND m.session_id=j.owner_session_id
          WHERE w.wake_mode='when' AND w.enabled=0 AND w.run_count=1 AND m.state='delivered'") == "$wakes" ]]
[[ $(pending) == "$observed" ]]
delivered "$wakes"
awk '/ERROR|panicked|refused |failed evaluating|evaluation pass failed|dispatch pass failed/ {print >"/dev/stderr"; exit 1}' daemon.log
echo "U4 PASS old probation accepted, history preserved, PONG=$((pongs+1)), $wakes disabled wakes fired once each, pending wake enabled=$((1-runs)) runs=$runs job=lost (daemon_shutdown), clean stop"

step=U5
cp -a "$home" incompatible
sqlite3 incompatible/seed.db 'PRAGMA user_version=999999'
fingerprint() { sha256sum incompatible/seed.db* && stat -c '%i %y' incompatible/seed.db*; }
before=$(fingerprint)
rc=0
SEED_HOME=$PWD/incompatible SEED_DAEMON_SOCKET_PATH=$PWD/incompatible/daemon.sock \
    timeout 10 /new/seedd --home "$PWD/incompatible" >daemon.log 2>&1 || rc=$?
[[ $rc == 1 && ! -e incompatible/daemon.sock ]]
grep -q 'schema version 999999 is newer' daemon.log
[[ $(fingerprint) == "$before" ]]
echo 'U5 PASS schema 999999 refused, database SHA256 unchanged'
DRIVER

rust=()
# #9666: reconstruct only the default proxy layout, never mount the user's Cargo or rustup home.
require_physical() {
    local path
    for path do
        [[ $(realpath -e "$path") == "$path" ]] || { echo "Refusing redirected toolchain path: $path" >&2; exit 1; }
    done
}
if [[ -x $HOME/.cargo/bin/rustup && -f $HOME/.rustup/settings.toml ]]; then
    require_physical "$HOME/.cargo/bin/rustup" "$HOME/.rustup/settings.toml"
    toolchain=$(sed -n 's/^default_toolchain = "\([a-zA-Z0-9_-][a-zA-Z0-9._-]*\)"$/\1/p' "$HOME/.rustup/settings.toml")
    src=$HOME/.rustup/toolchains/$toolchain
    if [[ -n $toolchain && -x $src/bin/cargo && -x $src/bin/rustc ]]; then
        require_physical "$src"/{bin/cargo,bin/rustc,lib}
        mkdir -p "$root/user"/{.cargo/bin,.rustup}
        printf 'version = "12"\ndefault_toolchain = "%s"\n' "$toolchain" >"$root/user/.rustup/settings.toml"
        rust+=(--ro-bind "$HOME/.cargo/bin/rustup" /var/tmp/user/.cargo/bin/rustup)
        for proxy in cargo rustc; do
            [[ $HOME/.cargo/bin/$proxy -ef $HOME/.cargo/bin/rustup ]]
            ln -s rustup "$root/user/.cargo/bin/$proxy"
        done
        for part in bin/cargo bin/rustc lib; do
            rust+=(--ro-bind "$src/$part" "/var/tmp/user/.rustup/toolchains/$toolchain/$part")
        done
    fi
fi
manager=/sys/fs/cgroup/user.slice/user-$UID.slice/user@$UID.service
masks=()
for cli in claude codex agy gemini antigravity antigravity-cli opencode; do
    if [[ -x /usr/bin/$cli ]]; then masks+=(--ro-bind /dev/null "$(realpath "/usr/bin/$cli")"); fi
done
timeout -k 5 240 bwrap --die-with-parent --unshare-pid --unshare-net --proc /proc --dev /dev \
    --ro-bind /usr /usr --symlink usr/bin /bin --symlink usr/lib /lib --symlink usr/lib /lib64 \
    --ro-bind /etc /etc --tmpfs /home --tmpfs /tmp --tmpfs /run --tmpfs /usr/local \
    --bind "$root" /var/tmp --ro-bind "$old" /old --ro-bind "$new" /new \
    --ro-bind "$root/tools/systemctl" /usr/bin/systemctl --ro-bind "$root/tools/systemd-run" /usr/bin/systemd-run \
    "${rust[@]}" --ro-bind "$root/tools/view" "$manager" "${masks[@]}" --chdir /var/tmp \
    /usr/bin/env -i HOME=/var/tmp/user PATH=/var/tmp/tools:/usr/bin:/bin TMPDIR=/var/tmp/tmp LANG=C.UTF-8 /bin/bash -p driver
