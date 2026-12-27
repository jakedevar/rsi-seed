#!/bin/bash
# #9592: Pure-Bash/POSIX fresh-history export rehearsal gate (Linux + macOS Darwin, zero Python).
set -euo pipefail
# #1648: BSD awk splits bytes but matches wide chars in UTF-8 locales; pin bytes everywhere.
export LC_ALL=C
# #1653: disable background git gc/maintenance so repack never races with tar staging.
export GIT_CONFIG_COUNT=2
export GIT_CONFIG_KEY_0=gc.auto
export GIT_CONFIG_VALUE_0=0
export GIT_CONFIG_KEY_1=maintenance.auto
export GIT_CONFIG_VALUE_1=false
umask 077

die() {
    printf 'rehearse-export: %s\n' "$*" >&2
    exit 1
}

usage() {
    cat <<'EOF'
Usage: rehearse-export.sh [--out DIR] [--check-only] [--verify-cargo-check] [--verify-cargo-test] [--repo DIR] [--allowlist FILE]

  --out DIR             Target empty-or-new directory for fresh export (or existing export dir with --check-only).
  --check-only          Validate without leaving an exported directory (or validate an existing --out directory in place).
  --verify-cargo-check  Run offline locked `cargo check --workspace --all-targets --offline --locked` against a staged copy of the exported tree.
  --verify-cargo-test   Run offline locked `cargo test --workspace --lib --offline --locked` against a staged copy of the exported tree.
  --repo DIR            Source Git repository root (defaults to the repository containing this script).
  --allowlist FILE      Allowlist file (defaults to <repo>/scripts/seed/export-allowlist.txt).
  -h, --help            Show this usage text.
EOF
}

out_dir=""
seen_out="no"
check_only="no"
seen_check_only="no"
verify_cargo_check="no"
seen_verify_cargo_check="no"
verify_cargo_test="no"
seen_verify_cargo_test="no"
repo_arg=""
seen_repo="no"
allowlist_arg=""
seen_allowlist="no"

while [ "$#" -gt 0 ]; do
    case "$1" in
        --out)
            [ "$#" -ge 2 ] || die "--out requires a directory argument"
            [ "$seen_out" = "no" ] || die "--out specified more than once"
            seen_out="yes"
            out_dir="$2"
            [ -n "$out_dir" ] || die "--out requires a non-empty directory argument"
            # #1653: refuse flag-like option values beginning with '-'.
            case "$out_dir" in
                -*) die "--out value must not start with '-': $out_dir" ;;
            esac
            shift 2
            ;;
        --out=*)
            [ "$seen_out" = "no" ] || die "--out specified more than once"
            seen_out="yes"
            out_dir="${1#--out=}"
            [ -n "$out_dir" ] || die "--out requires a non-empty directory argument"
            case "$out_dir" in
                -*) die "--out value must not start with '-': $out_dir" ;;
            esac
            shift
            ;;
        --check-only)
            [ "$seen_check_only" = "no" ] || die "--check-only specified more than once"
            seen_check_only="yes"
            check_only="yes"
            shift
            ;;
        --verify-cargo-check)
            [ "$seen_verify_cargo_check" = "no" ] || die "--verify-cargo-check specified more than once"
            seen_verify_cargo_check="yes"
            verify_cargo_check="yes"
            shift
            ;;
        --verify-cargo-test)
            [ "$seen_verify_cargo_test" = "no" ] || die "--verify-cargo-test specified more than once"
            seen_verify_cargo_test="yes"
            verify_cargo_test="yes"
            shift
            ;;
        --repo)
            [ "$#" -ge 2 ] || die "--repo requires a directory argument"
            [ "$seen_repo" = "no" ] || die "--repo specified more than once"
            seen_repo="yes"
            repo_arg="$2"
            [ -n "$repo_arg" ] || die "--repo requires a non-empty directory argument"
            case "$repo_arg" in
                -*) die "--repo value must not start with '-': $repo_arg" ;;
            esac
            shift 2
            ;;
        --repo=*)
            [ "$seen_repo" = "no" ] || die "--repo specified more than once"
            seen_repo="yes"
            repo_arg="${1#--repo=}"
            [ -n "$repo_arg" ] || die "--repo requires a non-empty directory argument"
            case "$repo_arg" in
                -*) die "--repo value must not start with '-': $repo_arg" ;;
            esac
            shift
            ;;
        --allowlist)
            [ "$#" -ge 2 ] || die "--allowlist requires a file argument"
            [ "$seen_allowlist" = "no" ] || die "--allowlist specified more than once"
            seen_allowlist="yes"
            allowlist_arg="$2"
            [ -n "$allowlist_arg" ] || die "--allowlist requires a non-empty file argument"
            case "$allowlist_arg" in
                -*) die "--allowlist value must not start with '-': $allowlist_arg" ;;
            esac
            shift 2
            ;;
        --allowlist=*)
            [ "$seen_allowlist" = "no" ] || die "--allowlist specified more than once"
            seen_allowlist="yes"
            allowlist_arg="${1#--allowlist=}"
            [ -n "$allowlist_arg" ] || die "--allowlist requires a non-empty file argument"
            case "$allowlist_arg" in
                -*) die "--allowlist value must not start with '-': $allowlist_arg" ;;
            esac
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            die "unknown option: $1"
            ;;
    esac
done

if [ "$check_only" = "no" ] && [ -z "$out_dir" ] && [ "$verify_cargo_check" = "no" ] && [ "$verify_cargo_test" = "no" ]; then
    usage >&2
    die "either --out DIR, --check-only, --verify-cargo-check, or --verify-cargo-test is required"
fi

# #1653: strip trailing slashes while preserving bare '/'.
strip_trailing_slashes() {
    local p="$1"
    while [ "$p" != "/" ] && [ "${p%/}" != "$p" ]; do
        p="${p%/}"
    done
    printf '%s\n' "$p"
}

# #1653: allow Darwin's root-owned /tmp, /var, /etc aliases to /private/* only when traversed as an ancestor.
is_darwin_root_os_alias() {
    local cur="$1"
    local rest="$2"
    [ -n "$rest" ] || return 1
    case "$cur" in
        /tmp|/var|/etc)
            [ ! -L "/private" ] && [ -d "/private" ] || return 1
            [ ! -L "/private${cur}" ] && [ -d "/private${cur}" ] || return 1
            [ "$(cd "$cur" 2>/dev/null && pwd -P)" = "/private${cur}" ]
            ;;
        *)
            return 1
            ;;
    esac
}

# #1653: refuse any path that is itself a symlink or traverses any symlinked path component.
verify_no_symlink_path_components() {
    local label="$1"
    local raw="$2"
    local cur="" rest="$raw" part
    case "$rest" in
        /*)
            rest="${rest#/}"
            ;;
    esac
    while [ -n "$rest" ]; do
        case "$rest" in
            */*)
                part="${rest%%/*}"
                rest="${rest#*/}"
                ;;
            *)
                part="$rest"
                rest=""
                ;;
        esac
        [ -n "$part" ] || continue
        if [ -n "$cur" ]; then
            cur="${cur}/${part}"
        elif [ "${raw#/}" != "$raw" ]; then
            cur="/${part}"
        else
            cur="$part"
        fi
        if [ -L "$cur" ]; then
            if ! is_darwin_root_os_alias "$cur" "$rest"; then
                die "${label} must not be or traverse a symlink: $cur"
            fi
        fi
    done
}

# #1653: non-fatal strict symlink check (zero symlink components anywhere) for physical owned directories.
is_strict_symlink_free_path() {
    local raw="$1"
    local cur="" rest="$raw" part
    [ -n "$raw" ] || return 1
    case "$rest" in
        /*)
            rest="${rest#/}"
            ;;
    esac
    while [ -n "$rest" ]; do
        case "$rest" in
            */*)
                part="${rest%%/*}"
                rest="${rest#*/}"
                ;;
            *)
                part="$rest"
                rest=""
                ;;
        esac
        [ -n "$part" ] || continue
        if [ -n "$cur" ]; then
            cur="${cur}/${part}"
        elif [ "${raw#/}" != "$raw" ]; then
            cur="/${part}"
        else
            cur="$part"
        fi
        if [ -L "$cur" ]; then
            return 1
        fi
    done
    return 0
}

# #1654: refuse staged verification cargo if any strict ancestor up to / carries .cargo/config.toml, .cargo/config, or symlinked/unreadable .cargo.
verify_no_ancestor_cargo_config() {
    local target_dir="$1"
    local phys_dir cur cargo_dir
    [ -n "$target_dir" ] || die "internal error: empty directory passed to verify_no_ancestor_cargo_config"
    target_dir=$(strip_trailing_slashes "$target_dir")
    [ -d "$target_dir" ] || die "refusing staged cargo: workspace directory does not exist: $target_dir"
    [ ! -L "$target_dir" ] || die "refusing staged cargo: workspace directory must not be a symlink: $target_dir"
    phys_dir=$(cd "$target_dir" && pwd -P)
    [ -n "$phys_dir" ] || die "refusing staged cargo: cannot resolve workspace directory: $target_dir"
    if [ "$phys_dir" = "/" ]; then
        return 0
    fi
    cur=$(dirname "$phys_dir")
    while :; do
        if [ "$cur" = "/" ]; then
            cargo_dir="/.cargo"
        else
            cargo_dir="${cur}/.cargo"
        fi
        if [ -L "$cargo_dir" ]; then
            die "refusing staged cargo: ancestor .cargo symlink found at ${cargo_dir}"
        fi
        if [ -e "${cargo_dir}/config.toml" ] || [ -L "${cargo_dir}/config.toml" ]; then
            die "refusing staged cargo: ancestor Cargo config found at ${cargo_dir}/config.toml"
        fi
        if [ -e "${cargo_dir}/config" ] || [ -L "${cargo_dir}/config" ]; then
            die "refusing staged cargo: ancestor Cargo config found at ${cargo_dir}/config"
        fi
        if [ -d "$cargo_dir" ] && { [ ! -r "$cargo_dir" ] || [ ! -x "$cargo_dir" ]; }; then
            die "refusing staged cargo: unreadable ancestor .cargo directory at ${cargo_dir}"
        fi
        [ "$cur" != "/" ] || break
        cur=$(dirname "$cur")
    done
}

# #1653: normalize path arguments and refuse symlinked leaves or ancestors before any git, mktemp, or cargo call.
if [ -n "$out_dir" ]; then
    out_dir=$(strip_trailing_slashes "$out_dir")
    verify_no_symlink_path_components "--out" "$out_dir"
fi
if [ -n "$repo_arg" ]; then
    repo_arg=$(strip_trailing_slashes "$repo_arg")
    verify_no_symlink_path_components "--repo" "$repo_arg"
fi
if [ -n "$allowlist_arg" ]; then
    allowlist_arg=$(strip_trailing_slashes "$allowlist_arg")
    verify_no_symlink_path_components "--allowlist" "$allowlist_arg"
fi

# #9592: resolve the default source repository from this script's own physical location (portable across GNU and BSD).
script_dir=$(cd "$(dirname "$0")" && pwd -P)
if [ -n "$repo_arg" ]; then
    [ ! -L "$repo_arg" ] || die "--repo must not be a symlink: $repo_arg"
    [ -d "$repo_arg" ] || die "source repository does not exist: $repo_arg"
    repo_root=$(git -C "$repo_arg" rev-parse --show-toplevel 2>/dev/null) \
        || die "not a Git repository: $repo_arg"
else
    repo_root=$(git -C "$script_dir" rev-parse --show-toplevel 2>/dev/null) \
        || die "cannot locate source Git repository from $script_dir"
fi
repo_root=$(cd "$repo_root" && pwd -P)

if [ -n "$allowlist_arg" ]; then
    allowlist_file="$allowlist_arg"
else
    allowlist_file="$repo_root/scripts/seed/export-allowlist.txt"
fi

[ -f "$allowlist_file" ] || die "allowlist file not found: $allowlist_file"
[ ! -L "$allowlist_file" ] || die "allowlist file must not be a symlink: $allowlist_file"

# #1653: per-run random ownership token verified before any rm -rf of a temp, stage, or output directory.
owner_marker_name=".rehearse-export-owner"
owner_git_marker_rel=".git/.rehearse-export-owner"
owner_token=""
if [ -r /dev/urandom ] && command -v od >/dev/null 2>&1; then
    owner_token=$(od -An -tx1 -N16 /dev/urandom | tr -d '[:space:]')
fi
if [ -z "$owner_token" ]; then
    owner_token="pid-$$-${RANDOM}-${RANDOM}-${RANDOM}-${RANDOM}"
fi
owner_token="rehearse-export:${owner_token}"

# #1653: stamp a directory created by this run with its per-run ownership marker file.
mark_owned_dir() {
    local dir="$1"
    local rel="${2:-$owner_marker_name}"
    local marker_path marker_parent
    [ -n "$dir" ] || die "internal error: empty directory passed to mark_owned_dir"
    dir=$(strip_trailing_slashes "$dir")
    [ ! -L "$dir" ] && [ -d "$dir" ] || die "refusing to mark non-directory or symlink: $dir"
    is_strict_symlink_free_path "$dir" || die "refusing to mark path traversing a symlink: $dir"
    marker_path="${dir}/${rel}"
    marker_parent=$(dirname "$marker_path")
    if [ "$marker_parent" != "$dir" ]; then
        [ ! -L "$marker_parent" ] || die "refusing to mark through symlinked directory: $marker_parent"
        mkdir -p "$marker_parent"
        [ ! -L "$marker_parent" ] && [ -d "$marker_parent" ] || die "refusing to mark non-directory: $marker_parent"
    fi
    [ ! -L "$marker_path" ] || die "refusing to overwrite symlinked ownership marker: $marker_path"
    printf '%s\n' "$owner_token" > "$marker_path"
}

# #1653: return 0 only when dir is a non-symlink directory carrying this run's exact ownership marker.
verify_owned_dir() {
    local dir="$1"
    local rel="${2:-$owner_marker_name}"
    local marker_path marker_parent actual
    [ -n "$dir" ] || return 1
    dir=$(strip_trailing_slashes "$dir")
    [ "$dir" != "/" ] || return 1
    [ ! -L "$dir" ] && [ -d "$dir" ] || return 1
    is_strict_symlink_free_path "$dir" || return 1
    marker_path="${dir}/${rel}"
    marker_parent=$(dirname "$marker_path")
    if [ "$marker_parent" != "$dir" ]; then
        [ ! -L "$marker_parent" ] && [ -d "$marker_parent" ] || return 1
    fi
    [ ! -L "$marker_path" ] && [ -f "$marker_path" ] || return 1
    actual=$(cat "$marker_path" 2>/dev/null) || return 1
    [ "$actual" = "$owner_token" ]
}

# #1653: remove a directory only after confirming this run's ownership marker is intact.
remove_owned_dir() {
    local dir="$1"
    local rel="${2:-$owner_marker_name}"
    [ -n "$dir" ] || return 0
    dir=$(strip_trailing_slashes "$dir")
    if [ ! -e "$dir" ] && [ ! -L "$dir" ]; then
        return 0
    fi
    if verify_owned_dir "$dir" "$rel"; then
        rm -rf "$dir"
    else
        printf 'rehearse-export: refusing to remove unowned directory: %s\n' "$dir" >&2
        return 1
    fi
}

# #1653: verify the ownership marker matches this run's nonce before removing it; fail closed without deleting anything on mismatch.
clear_owned_marker() {
    local dir="$1"
    local rel="${2:-$owner_marker_name}"
    local marker_path
    [ -n "$dir" ] || return 1
    dir=$(strip_trailing_slashes "$dir")
    marker_path="${dir}/${rel}"
    if verify_owned_dir "$dir" "$rel"; then
        rm -f "$marker_path"
    else
        printf 'rehearse-export: refusing to clear unowned marker in directory: %s\n' "$dir" >&2
        return 1
    fi
}

# #9592: private scratch directory and optional same-filesystem sibling staging dir; always removed on exit.
# #1653: create scratch and cargo verification staging under physical /tmp (never caller TMPDIR) and validate raw mktemp output before resolution or stamping.
[ -d /tmp ] || die "system temp directory /tmp does not exist"
sys_tmp_root=$(cd /tmp && pwd -P)
[ -n "$sys_tmp_root" ] && [ ! -L "$sys_tmp_root" ] && [ -d "$sys_tmp_root" ] \
    || die "system temp root is not a valid non-symlink directory: $sys_tmp_root"
is_strict_symlink_free_path "$sys_tmp_root" \
    || die "system temp root traverses a symlink: $sys_tmp_root"

raw_tmp_root=$(mktemp -d "${sys_tmp_root}/rehearse-export.XXXXXX")
[ -n "$raw_tmp_root" ] && [ ! -L "$raw_tmp_root" ] && [ -d "$raw_tmp_root" ] \
    || die "failed to create non-symlink temporary directory: $raw_tmp_root"
is_strict_symlink_free_path "$raw_tmp_root" \
    || die "temporary directory traverses a symlink: $raw_tmp_root"
tmp_root=$(cd "$raw_tmp_root" && pwd -P)
[ "$tmp_root" = "$raw_tmp_root" ] \
    || die "temporary directory resolved unexpectedly: $raw_tmp_root -> $tmp_root"
mark_owned_dir "$tmp_root" "$owner_marker_name"
sibling_stage=""
published_created_out=""
cleanup() {
    if [ -n "$published_created_out" ]; then
        remove_owned_dir "$published_created_out" "$owner_git_marker_rel" || true
    fi
    if [ -n "$sibling_stage" ]; then
        remove_owned_dir "$sibling_stage" "$owner_git_marker_rel" || true
    fi
    if [ -n "$tmp_root" ]; then
        remove_owned_dir "$tmp_root" "$owner_marker_name" || true
    fi
}
trap cleanup EXIT INT TERM

parsed_allowlist="$tmp_root/allowlist.clean"
selected_entries="$tmp_root/selected.entries"
selected_paths="$tmp_root/selected.paths"
excluded_members="$tmp_root/excluded.members"
excluded_pkgs="$tmp_root/excluded.pkgs"

# #9592: shared POSIX awk redaction library so no rejection diagnostic leaks tokens or personal usernames.
AWK_REDACT_LIB='
    function is_word_char(ch) {
        return (ch ~ /^[A-Za-z0-9_]$/)
    }
    function is_placeholder_user(u) {
        return (u == "user" || u == "user2" || u == "you" || u == "operator" || u == "op" || u == "rsi-test")
    }
    function has_prefixed_token(line, prefix, body_re, min_total_len, exact_total_len,    rest, pos, prev_ch, tail, after_ch, body_len) {
        rest = line
        while ((pos = index(rest, prefix)) > 0) {
            prev_ch = (pos > 1) ? substr(rest, pos - 1, 1) : ""
            tail = substr(rest, pos + length(prefix))
            if ((prev_ch == "" || !is_word_char(prev_ch)) && match(tail, body_re)) {
                body_len = RLENGTH
                after_ch = substr(tail, body_len + 1, 1)
                if (exact_total_len > 0) {
                    if (length(prefix) + body_len == exact_total_len && (after_ch == "" || !is_word_char(after_ch))) {
                        return 1
                    }
                } else if (length(prefix) + body_len >= min_total_len) {
                    return 1
                }
            }
            rest = substr(rest, pos + 1)
        }
        return 0
    }
    function has_secret_token(line) {
        if (line ~ /-----BEGIN ([A-Z ]* )?PRIVATE KEY-----/) {
            return 1
        }
        if (has_prefixed_token(line, "sk-ant-", "^[A-Za-z0-9_-]+", 17, 0)) {
            return 1
        }
        if (has_prefixed_token(line, "sk-proj-", "^[A-Za-z0-9_-]+", 16, 0)) {
            return 1
        }
        if (has_prefixed_token(line, "ghp_", "^[A-Za-z0-9_]+", 16, 0)) {
            return 1
        }
        if (has_prefixed_token(line, "github_pat_", "^[A-Za-z0-9_]+", 27, 0)) {
            return 1
        }
        if (has_prefixed_token(line, "AKIA", "^[0-9A-Z]+", 0, 20)) {
            return 1
        }
        return 0
    }
    function redact_rel(rel,    lead_slash, clean, n, i, parts, out) {
        lead_slash = (substr(rel, 1, 1) == "/")
        clean = rel
        sub(/^\.\//, "", clean)
        sub(/^\/+/, "", clean)
        n = split(clean, parts, "/")
        out = ""
        for (i = 1; i <= n; i++) {
            if (has_secret_token(parts[i])) {
                parts[i] = "[REDACTED-NAME]"
            }
        }
        # #1650: redact personal usernames after any home/ or Users/ segment, not only at the root.
        for (i = 1; i < n; i++) {
            if ((parts[i] == "home" || parts[i] == "Users") && parts[i + 1] != "" && !is_placeholder_user(parts[i + 1])) {
                parts[i + 1] = "[REDACTED-NAME]"
            }
        }
        for (i = 1; i <= n; i++) {
            out = (i == 1 ? parts[i] : out "/" parts[i])
        }
        if (lead_slash) {
            return "/" out
        }
        return out
    }
'

redact_path_lines() {
    awk "$AWK_REDACT_LIB"'
        { print redact_rel($0) }
    '
}

# #9592: validate the allowlist strictly before touching any output directory.
validate_allowlist() {
    awk "$AWK_REDACT_LIB"'
        function fail(msg) {
            printf "rehearse-export: invalid allowlist line %d: %s\n", NR, msg > "/dev/stderr"
            exit 1
        }
        function is_forbidden_component(comp) {
            return (comp == ".claude" || comp == ".agents" || comp == ".github" \
                || comp == ".git" || comp == ".rsi" || comp == ".rsi-seed" \
                || comp == "CLAUDE.md" || comp == "GEMINI.md" || comp == "AGENTS.md" \
                || comp == "TERMINAL-LANE.md" || comp == "SEED_STATE_INVENTORY.md")
        }
        function has_forbidden_ext(path,    low) {
            low = tolower(path)
            return (low ~ /\.(db|sqlite|sqlite3|db-wal|db-shm|log|key|pem)$/)
        }
        {
            raw = $0
            sub(/\r$/, "", raw)
            if (raw ~ /^[[:space:]]*$/ || raw ~ /^[[:space:]]*#/) {
                next
            }
            shown = redact_rel(raw)
            if (raw ~ /^[[:space:]]/ || raw ~ /[[:space:]]$/) {
                fail("leading or trailing whitespace is forbidden")
            }
            if (raw ~ /[[:space:]]/) {
                fail("whitespace inside allowlist path is forbidden: " shown)
            }
            if (raw ~ /^\//) {
                fail("leading slash is forbidden: " shown)
            }
            if (raw ~ /\\/) {
                fail("backslash is forbidden: " shown)
            }
            if (raw ~ /[*?\[\]]/) {
                fail("wildcards are forbidden: " shown)
            }
            if (raw ~ /\/\//) {
                fail("empty path segment is forbidden: " shown)
            }
            if (raw == "." || raw == ".." || raw ~ /(^|\/)\.\.?(\/|$)/) {
                fail("dot or parent-directory traversal is forbidden: " shown)
            }
            if (raw ~ /^(docs|infra|desktop|remote)(\/|$)/) {
                fail("non-Seed top-level directory is forbidden: " shown)
            }
            if (raw ~ /^scripts\// && raw !~ /^scripts\/seed(\/|$)/) {
                fail("legacy scripts/ path outside scripts/seed/ is forbidden: " shown)
            }
            if (raw == "scripts" || raw == "scripts/") {
                fail("whole scripts/ directory is forbidden; enumerate scripts/seed/ entries")
            }
            if (raw == "crates" || raw == "crates/") {
                fail("whole crates/ directory is forbidden; enumerate required crate dirs explicitly")
            }
            n = split(raw, parts, "/")
            for (i = 1; i <= n; i++) {
                if (raw != "AGENTS.md" && parts[i] != "" && is_forbidden_component(parts[i])) {
                    fail("forbidden path component `" parts[i] "` in " shown)
                }
            }
            if (has_forbidden_ext(raw)) {
                fail("forbidden state/key/log extension in " shown)
            }
            if (seen[raw]++) {
                fail("duplicate entry: " shown)
            }
            count++
            print raw
        }
        END {
            if (count == 0) {
                print "rehearse-export: allowlist contains zero entries" > "/dev/stderr"
                exit 1
            }
        }
    ' "$allowlist_file" > "$parsed_allowlist" || exit 1
}

# #9592: collect every existing Cargo.toml relative path in a target tree (avoids per-path shell forks in awk).
collect_manifests() {
    local target_dir="$1"
    local out_file="$2"
    (
        cd "$target_dir"
        find . -path './.git' -prune -o -type f -name Cargo.toml -print
    ) | sed 's|^\./||' | LC_ALL=C sort > "$out_file"
}

# #9592: check exported file contents and paths for PEM private keys, provider/cloud tokens,
# #9592: hardcoded personal paths, and prohibited old-harness local-state path leaks.
# #9592: avoids {n,m} regex intervals so this runs identically on GNU awk, mawk, and macOS BSD awk.
scan_tree_content() {
    local target_dir="$1"
    local file_list="$2"

    awk -v root="$target_dir" "$AWK_REDACT_LIB"'
        function is_test_only_rust_file(rel,    base) {
            if (rel !~ /\.rs$/) {
                return 0
            }
            if (rel ~ /(^|\/)(tests|benches|examples)\//) {
                return 1
            }
            base = rel
            sub(/^.*\//, "", base)
            if (base == "tests.rs" || base == "test.rs" || base ~ /_tests\.rs$/ || base ~ /_test\.rs$/ || base ~ /_fixture\.rs$/) {
                return 1
            }
            return 0
        }
        # #9592: aligned with export_scan.rs::IDENTITY_DEFINITION_FILES.
        function is_identity_def_file(rel) {
            return (rel == "crates/rsi-common/src/identity.rs" \
                || rel == "crates/rsi-common/src/identity/old_harness.rs" \
                || rel == "crates/rsi-scoped-receipt/tests/golden/receipts.jsonl")
        }
        # #1650: allow documented $DEMO/home/<seed-state> paths in scripts/seed/TRY-IT.md without relaxing personal-path detection.
        function is_demo_home_path(before, prefix, u) {
            return (prefix ~ /^\/home\// \
                && before ~ /(^|[^A-Za-z0-9_])\$DEMO$/ \
                && (u == "daemon.sock" || u == "grown" || u == "seed.db"))
        }
        # #1650: catch /Users/<handle> and /home/<handle> regardless of preceding character, keeping placeholder allowances.
        function has_personal_path(line,    rest, pos, before, prefix, u) {
            rest = line
            pos = 1
            while (match(rest, /\/(home|Users)\/[A-Za-z0-9._-]+/)) {
                before = (pos + RSTART > 2) ? substr(line, 1, pos + RSTART - 2) : ""
                prefix = substr(rest, RSTART, RLENGTH)
                u = prefix
                sub(/^\/(home|Users)\//, "", u)
                if (!is_placeholder_user(u) && !is_demo_home_path(before, prefix, u)) {
                    return 1
                }
                pos += RSTART + RLENGTH - 1
                rest = substr(rest, RSTART + RLENGTH)
            }
            return 0
        }
        function has_bounded_literal(line, needle,    rest, pos, prev_ch, after_ch) {
            rest = line
            while ((pos = index(rest, needle)) > 0) {
                prev_ch = (pos > 1) ? substr(rest, pos - 1, 1) : ""
                after_ch = substr(rest, pos + length(needle), 1)
                if ((prev_ch == "" || !is_word_char(prev_ch)) && (after_ch == "" || !is_word_char(after_ch))) {
                    return 1
                }
                rest = substr(rest, pos + 1)
            }
            return 0
        }
        # #9592: aligned with export_scan.rs::contains_old_harness_state_path; assemble old_home so this script never self-matches.
        function has_old_harness_state_path(line,    old_home, rest, prefix, u, prev_char) {
            old_home = ".r" "si"
            if (index(line, "~/" old_home "/sandboxes") > 0) {
                return 1
            }
            if (has_bounded_literal(line, old_home "/rsi.db") \
                || has_bounded_literal(line, old_home "/rsid-scope.env") \
                || has_bounded_literal(line, old_home "/install/rsid") \
                || has_bounded_literal(line, old_home "/daemon.sock") \
                || has_bounded_literal(line, old_home "/vault") \
                || has_bounded_literal(line, old_home "/backups") \
                || has_bounded_literal(line, old_home "/turns")) {
                return 1
            }
            rest = line
            while (match(rest, /\/(home|Users)\/[A-Za-z0-9._-]+\/(\.rsi-seed|\.rsi|\.claude|\.agents)(\/|$|[^A-Za-z0-9._-])/)) {
                if (RSTART > 1) {
                    prev_char = substr(rest, RSTART - 1, 1)
                    if (prev_char ~ /[A-Za-z0-9_.\-\/\\]/) {
                        rest = substr(rest, RSTART + 1)
                        continue
                    }
                }
                prefix = substr(rest, RSTART, RLENGTH)
                u = prefix
                sub(/^\/(home|Users)\//, "", u)
                sub(/\/.*$/, "", u)
                if (!is_placeholder_user(u)) {
                    return 1
                }
                rest = substr(rest, RSTART + RLENGTH)
            }
            return 0
        }
        function leading_indent(s,    trimmed) {
            trimmed = s
            sub(/^[ \t]*/, "", trimmed)
            return substr(s, 1, length(s) - length(trimmed))
        }
        function strip_comment_and_trim(s,    c) {
            c = s
            sub(/\/\/.*$/, "", c)
            sub(/^[ \t]+/, "", c)
            sub(/[ \t]+$/, "", c)
            return c
        }
        function is_block_item_header(code) {
            return (code ~ /^(pub(\([^)]*\))?[ \t]+)?(async[ \t]+)?(mod|fn)[ \t]/)
        }
        function is_single_line_item(code) {
            return (code ~ /;$/ || (index(code, "{") > 0 && code ~ /\}$/))
        }
        # #9592: returns 1 if trimmed starts with #[cfg(test)] or #[cfg(all(test,...))], setting cfg_tail to any same-line text after ].
        function match_strict_test_cfg(trimmed,    close_pos) {
            cfg_tail = ""
            if (substr(trimmed, 1, 12) == "#[cfg(test)]") {
                cfg_tail = substr(trimmed, 13)
                return 1
            }
            if (trimmed ~ /^#\[cfg\(all\(test[,)]/) {
                close_pos = index(trimmed, "]")
                if (close_pos > 0) {
                    cfg_tail = substr(trimmed, close_pos + 1)
                    return 1
                }
            }
            return 0
        }
        {
            rel = $0
            if (rel == "") {
                next
            }
            shown = redact_rel(rel)
            found_secret = 0
            found_personal = 0
            found_state = 0
            if (has_secret_token(rel)) {
                printf "rehearse-export: hygiene violation: %s: secret or private key\n", shown > "/dev/stderr"
                found_secret = 1
                violations++
            }
            # #9592: check leading relative home/<user>/ and Users/<user>/ paths as well as /home/<user>/.
            if (has_personal_path("/" rel)) {
                printf "rehearse-export: hygiene violation: %s: personal path\n", shown > "/dev/stderr"
                found_personal = 1
                violations++
            }
            if (is_test_only_rust_file(rel)) {
                next
            }
            full = root "/" rel
            is_rs = (rel ~ /\.rs$/)
            is_id_def = is_identity_def_file(rel)
            pending_test = 0
            skip_close = ""
            while ((rc = (getline line < full)) > 0) {
                if (is_rs) {
                    if (skip_close != "") {
                        if (substr(line, 1, length(skip_close)) == skip_close) {
                            tail = substr(line, length(skip_close) + 1)
                            sub(/^[ \t]*/, "", tail)
                            if (tail == "" || tail ~ /^\/\//) {
                                skip_close = ""
                            }
                        }
                        continue
                    }
                    trimmed = line
                    sub(/^[ \t]*/, "", trimmed)
                    # #9592: exempt only strictly test-only cfg gates; consume one-line items and never exempt #[cfg(any(test, ...))].
                    if (match_strict_test_cfg(trimmed)) {
                        code = strip_comment_and_trim(cfg_tail)
                        if (code == "") {
                            pending_test = 1
                            continue
                        }
                        pending_test = 0
                        if (is_single_line_item(code)) {
                            continue
                        }
                        if (is_block_item_header(code) && code ~ /\{$/) {
                            skip_close = leading_indent(line) "}"
                            continue
                        }
                    } else if (pending_test) {
                        if (trimmed ~ /^#\[cfg\(any\(/) {
                            pending_test = 0
                        } else if (trimmed ~ /^\/\// || trimmed == "") {
                            continue
                        } else if (trimmed ~ /^#\[/) {
                            code = strip_comment_and_trim(trimmed)
                            if (code ~ /\]$/) {
                                continue
                            }
                            pending_test = 0
                            close_pos = index(code, "]")
                            if (close_pos > 0) {
                                attr_tail = strip_comment_and_trim(substr(code, close_pos + 1))
                                if (is_single_line_item(attr_tail)) {
                                    continue
                                }
                                if (is_block_item_header(attr_tail) && attr_tail ~ /\{$/) {
                                    skip_close = leading_indent(line) "}"
                                    continue
                                }
                            }
                        } else {
                            pending_test = 0
                            code = strip_comment_and_trim(trimmed)
                            if (is_single_line_item(code)) {
                                continue
                            }
                            if (is_block_item_header(code) && code ~ /\{$/) {
                                skip_close = leading_indent(line) "}"
                                continue
                            }
                        }
                    }
                }
                if (!found_secret && has_secret_token(line)) {
                    printf "rehearse-export: hygiene violation: %s: secret or private key\n", shown > "/dev/stderr"
                    found_secret = 1
                    violations++
                }
                if (!found_personal && has_personal_path(line)) {
                    printf "rehearse-export: hygiene violation: %s: personal path\n", shown > "/dev/stderr"
                    found_personal = 1
                    violations++
                }
                if (!is_id_def && !found_state && has_old_harness_state_path(line)) {
                    printf "rehearse-export: hygiene violation: %s: local state or harness reference\n", shown > "/dev/stderr"
                    found_state = 1
                    violations++
                }
            }
            close(full)
            if (rc < 0) {
                printf "rehearse-export: cannot read exported file: %s\n", shown > "/dev/stderr"
                exit 1
            }
        }
        END {
            if (violations > 0) {
                printf "rehearse-export: refused export (%d hygiene violation(s); matched values omitted)\n", violations > "/dev/stderr"
                exit 1
            }
        }
    ' "$file_list" || exit 1
}

# #9592: verify all 5 mandatory Seed binary targets resolve via offline cargo metadata.
# #9592: uses jq when present, or a depth-tracked POSIX awk JSON parser strictly scoped to packages[].targets[].
verify_seed_binary_targets() {
    local target_dir="$1"
    local meta_json="$tmp_root/cargo-metadata.json"
    local bins_file="$tmp_root/cargo-bins.txt"

    [ -d "$target_dir" ] || die "exported directory does not exist: $target_dir"
    [ ! -L "$target_dir" ] || die "exported directory must not be a symlink: $target_dir"
    # #1653: canonicalize target_dir and pass ./Cargo.toml so relative paths never resolve twice.
    target_dir=$(cd "$target_dir" && pwd -P)
    # #1654: refuse staged cargo metadata if any ancestor up to / carries .cargo/config.toml or .cargo/config.
    case "$target_dir" in
        "${tmp_root}/"*)
            verify_no_ancestor_cargo_config "$target_dir"
            ;;
    esac

    command -v cargo >/dev/null 2>&1 || die "cargo is required to verify workspace metadata and Seed binary targets"
    # #1653: run cargo metadata inside target_dir so caller's .cargo/config.toml never leaks in.
    (cd "$target_dir" && env -u GIT_PAGER -u PAGER cargo metadata \
        --manifest-path ./Cargo.toml --no-deps --offline --format-version 1) > "$meta_json" \
        || die "cargo metadata --no-deps --offline failed on exported Cargo.toml"

    if command -v jq >/dev/null 2>&1; then
        jq -r '.packages[].targets[] | select(.kind | index("bin")) | .name' "$meta_json" | LC_ALL=C sort -u > "$bins_file"
    else
        awk '
            # #9592: scan JSON tokens strictly inside top-level packages[].targets[] so description/metadata text cannot spoof binaries.
            BEGIN {
                depth = 0
                in_packages = 0; packages_depth = 0
                in_targets = 0; targets_depth = 0
                in_target_obj = 0; target_obj_depth = 0
                in_kind_arr = 0; kind_arr_depth = 0
                t_is_bin = 0; t_name = ""
                pending_key = ""
                expect_val = 0
            }
            {
                s = $0
                len = length(s)
                i = 1
                while (i <= len) {
                    ch = substr(s, i, 1)
                    if (ch == " " || ch == "\t" || ch == "\r" || ch == "\n") {
                        i++
                        continue
                    }
                    if (ch == "\"") {
                        # #9592: parse JSON string literal honoring backslash escapes.
                        j = i + 1
                        val = ""
                        while (j <= len) {
                            c = substr(s, j, 1)
                            if (c == "\\") {
                                val = val substr(s, j, 2)
                                j += 2
                                continue
                            }
                            if (c == "\"") {
                                break
                            }
                            val = val c
                            j++
                        }
                        # #9592: peek next non-whitespace char to distinguish object key from value.
                        k = j + 1
                        while (k <= len && substr(s, k, 1) ~ /[ \t\r\n]/) {
                            k++
                        }
                        if (k <= len && substr(s, k, 1) == ":") {
                            pending_key = val
                            expect_val = 1
                            i = k + 1
                            continue
                        }
                        if (in_kind_arr && depth == kind_arr_depth && val == "bin") {
                            t_is_bin = 1
                        } else if (in_target_obj && depth == target_obj_depth && expect_val && pending_key == "name") {
                            t_name = val
                        }
                        expect_val = 0
                        pending_key = ""
                        i = j + 1
                        continue
                    }
                    if (ch == "{") {
                        depth++
                        if (in_targets && !in_target_obj && depth == targets_depth + 1) {
                            in_target_obj = 1
                            target_obj_depth = depth
                            t_is_bin = 0
                            t_name = ""
                        }
                        expect_val = 0
                        pending_key = ""
                        i++
                        continue
                    }
                    if (ch == "}") {
                        if (in_target_obj && depth == target_obj_depth) {
                            if (t_is_bin && t_name != "") {
                                print t_name
                            }
                            in_target_obj = 0
                            t_is_bin = 0
                            t_name = ""
                        }
                        depth--
                        expect_val = 0
                        pending_key = ""
                        i++
                        continue
                    }
                    if (ch == "[") {
                        depth++
                        if (!in_packages && depth == 2 && expect_val && pending_key == "packages") {
                            in_packages = 1
                            packages_depth = depth
                        } else if (in_packages && !in_targets && depth == packages_depth + 2 && expect_val && pending_key == "targets") {
                            in_targets = 1
                            targets_depth = depth
                        } else if (in_target_obj && !in_kind_arr && depth == target_obj_depth + 1 && expect_val && pending_key == "kind") {
                            in_kind_arr = 1
                            kind_arr_depth = depth
                        }
                        expect_val = 0
                        pending_key = ""
                        i++
                        continue
                    }
                    if (ch == "]") {
                        if (in_kind_arr && depth == kind_arr_depth) {
                            in_kind_arr = 0
                        } else if (in_targets && depth == targets_depth) {
                            in_targets = 0
                        } else if (in_packages && depth == packages_depth) {
                            in_packages = 0
                        }
                        depth--
                        expect_val = 0
                        pending_key = ""
                        i++
                        continue
                    }
                    if (ch == ",") {
                        expect_val = 0
                        pending_key = ""
                    }
                    i++
                }
            }
        ' "$meta_json" | LC_ALL=C sort -u > "$bins_file"
    fi

    for req_bin in seed seedd seed-agent-mcp seed-rpc seed-turn-shim; do
        if ! grep -qx "$req_bin" "$bins_file"; then
            die "required Seed binary target missing from exported cargo metadata: $req_bin"
        fi
    done
}

# #9627: verify every compile-time include_str!/include_bytes! literal across all exported .rs files
# #9627: (production and test targets alike) resolves to an existing non-symlink file inside target_dir.
# #9627: portable POSIX awk (no {n,m} intervals, no ARGIND); skips comments, char literals, and string literals.
verify_rust_compile_time_includes() {
    local target_dir="$1"
    local file_list="$2"
    local includes_file="$tmp_root/verify.rust_includes"
    local bad=0
    local src_rel inc_line inc_macro norm_rel shown_src shown_norm

    awk -v root="$target_dir" -v out_file="$includes_file" "$AWK_REDACT_LIB"'
        function is_ident_start(ch) {
            return (ch ~ /^[A-Za-z_]$/)
        }
        function is_ident_char(ch) {
            return (ch ~ /^[A-Za-z0-9_]$/)
        }
        function is_ws(ch) {
            return (ch == " " || ch == "\t" || ch == "\r" || ch == "\n")
        }
        # #9627: normalize dirname(src_rel)/raw_inc relative to export root; sets norm_err and returns "" on .git, root escape, or invalid path.
        function normalize_include_path(src_rel, raw_inc,    dir, combined, n, i, parts, sp, seg, out) {
            norm_err = ""
            if (raw_inc == "" || substr(raw_inc, 1, 1) == "/" || index(raw_inc, "\\") > 0) {
                norm_err = "invalid"
                return ""
            }
            if (index(raw_inc, "\t") > 0 || index(raw_inc, "\n") > 0 || index(raw_inc, "\r") > 0) {
                norm_err = "invalid"
                return ""
            }
            dir = src_rel
            if (index(dir, "/") > 0) {
                sub(/\/[^\/]*$/, "", dir)
                combined = dir "/" raw_inc
            } else {
                combined = raw_inc
            }
            n = split(combined, parts, "/")
            sp = 0
            for (i = 1; i <= n; i++) {
                if (parts[i] == "" || parts[i] == ".") {
                    continue
                }
                if (parts[i] == ".git") {
                    norm_err = "git"
                    return ""
                }
                if (parts[i] == "..") {
                    if (sp == 0) {
                        norm_err = "escape"
                        return ""
                    }
                    sp--
                } else {
                    sp++
                    seg[sp] = parts[i]
                }
            }
            if (sp == 0) {
                norm_err = "invalid"
                return ""
            }
            out = seg[1]
            for (i = 2; i <= sp; i++) {
                out = out "/" seg[i]
            }
            return out
        }
        function emit_include(src_rel, inc_line, inc_macro, inc_path,    norm, shown_src, shown_inc, in_verified) {
            shown_src = redact_rel(src_rel)
            shown_inc = redact_rel(inc_path)
            if (inc_path == "" || substr(inc_path, 1, 1) == "/" || index(inc_path, "\\") > 0 \
                || index(inc_path, "\t") > 0 || index(inc_path, "\n") > 0 || index(inc_path, "\r") > 0) {
                printf "rehearse-export: invalid compile-time include path: %s:%d (%s! -> %s)\n", \
                    shown_src, inc_line, inc_macro, shown_inc > "/dev/stderr"
                bad++
                return
            }
            norm = normalize_include_path(src_rel, inc_path)
            if (norm == "") {
                if (norm_err == "git") {
                    printf "rehearse-export: compile-time include references forbidden .git path: %s:%d (%s! -> %s)\n", \
                        shown_src, inc_line, inc_macro, shown_inc > "/dev/stderr"
                } else if (norm_err == "escape") {
                    printf "rehearse-export: compile-time include escapes export root: %s:%d (%s! -> %s)\n", \
                        shown_src, inc_line, inc_macro, shown_inc > "/dev/stderr"
                } else {
                    printf "rehearse-export: invalid compile-time include path: %s:%d (%s! -> %s)\n", \
                        shown_src, inc_line, inc_macro, shown_inc > "/dev/stderr"
                }
                bad++
                return
            }
            in_verified = (norm in verified_file) ? 1 : 0
            printf "%s\t%d\t%s\t%s\t%s\t%s\t%d\n", \
                src_rel, inc_line, inc_macro, norm, shown_src, redact_rel(norm), in_verified > out_file
        }
        BEGIN {
            bad = 0
            rs_count = 0
            sq = sprintf("%c", 39)
            printf "" > out_file
        }
        {
            # #9627: record every verified non-symlink exported file outside .git before scanning .rs files.
            if ($0 != "") {
                verified_file[$0] = 1
                if ($0 ~ /\.rs$/) {
                    rs_count++
                    rs_list[rs_count] = $0
                }
            }
        }
        END {
            for (rs_idx = 1; rs_idx <= rs_count; rs_idx++) {
                rel = rs_list[rs_idx]
                full = root "/" rel
                # #9627: fast line scan skips files with zero include_str/include_bytes mentions.
                has_inc = 0
                while ((rc = (getline line < full)) > 0) {
                    if (index(line, "include_str") > 0 || index(line, "include_bytes") > 0) {
                        has_inc = 1
                        break
                    }
                }
                close(full)
                if (rc < 0) {
                    printf "rehearse-export: cannot read exported Rust file: %s\n", redact_rel(rel) > "/dev/stderr"
                    exit 1
                }
                if (!has_inc) {
                    continue
                }

                # #9627: stateful Rust lexer skips line comments, nested block comments, char literals,
                # #9627: normal strings (honoring Rust backslash line-continuation whitespace elision),
                # #9627: and raw strings while capturing single-line and multi-line include_str!/include_bytes!.
                state = 0
                bc_depth = 0
                raw_hashes = 0
                cap_str = 0
                cont_skip_ws = 0
                inc_stage = 0
                inc_macro = ""
                inc_line = 0
                inc_close = ""
                inc_path = ""
                line_no = 0
                while ((rc = (getline line < full)) > 0) {
                    line_no++
                    len = length(line)
                    i = 1
                    while (i <= len) {
                        if (state == 1) {
                            two = substr(line, i, 2)
                            if (two == "/*") {
                                bc_depth++
                                i += 2
                            } else if (two == "*/") {
                                bc_depth--
                                i += 2
                                if (bc_depth == 0) {
                                    state = 0
                                }
                            } else {
                                i++
                            }
                            continue
                        }
                        if (state == 2) {
                            ch = substr(line, i, 1)
                            # #9627: after a trailing unescaped backslash in a non-raw string literal, skip all leading ASCII whitespace across continuation lines.
                            if (cont_skip_ws) {
                                if (ch == " " || ch == "\t" || ch == "\r") {
                                    i++
                                    continue
                                }
                                cont_skip_ws = 0
                            }
                            if (ch == "\\") {
                                if (i == len || (i + 1 == len && substr(line, i + 1, 1) == "\r")) {
                                    cont_skip_ws = 1
                                    i = len + 1
                                    continue
                                }
                                if (cap_str) {
                                    nxt = substr(line, i + 1, 1)
                                    if (nxt == "\"" || nxt == "\\") {
                                        inc_path = inc_path nxt
                                    } else if (nxt == "n") {
                                        inc_path = inc_path "\n"
                                    } else if (nxt == "t") {
                                        inc_path = inc_path "\t"
                                    } else if (nxt == "r") {
                                        inc_path = inc_path "\r"
                                    } else {
                                        inc_path = inc_path "\\" nxt
                                    }
                                }
                                i += 2
                                continue
                            }
                            if (ch == "\"") {
                                state = 0
                                cont_skip_ws = 0
                                if (cap_str) {
                                    cap_str = 0
                                    inc_stage = 4
                                }
                                i++
                                continue
                            }
                            if (cap_str) {
                                inc_path = inc_path ch
                            }
                            i++
                            continue
                        }
                        if (state == 3) {
                            ch = substr(line, i, 1)
                            if (ch == "\"") {
                                h = 0
                                while (h < raw_hashes && substr(line, i + 1 + h, 1) == "#") {
                                    h++
                                }
                                if (h == raw_hashes) {
                                    state = 0
                                    if (cap_str) {
                                        cap_str = 0
                                        inc_stage = 4
                                    }
                                    i += 1 + raw_hashes
                                    continue
                                }
                            }
                            if (cap_str) {
                                inc_path = inc_path ch
                            }
                            i++
                            continue
                        }

                        ch = substr(line, i, 1)
                        if (is_ws(ch)) {
                            i++
                            continue
                        }
                        two = substr(line, i, 2)
                        if (two == "//") {
                            break
                        }
                        if (two == "/*") {
                            state = 1
                            bc_depth = 1
                            i += 2
                            continue
                        }
                        if (ch == "\"") {
                            state = 2
                            cont_skip_ws = 0
                            if (inc_stage == 3) {
                                cap_str = 1
                                inc_path = ""
                            } else {
                                cap_str = 0
                                inc_stage = 0
                            }
                            i++
                            continue
                        }
                        if (ch == sq) {
                            # #9627: skip char/byte literals while leaving Rust lifetimes intact.
                            nxt = substr(line, i + 1, 1)
                            if (nxt == "\\") {
                                inc_stage = 0
                                j = i + 2
                                if (j <= len) {
                                    j++
                                }
                                while (j <= len && substr(line, j, 1) != sq) {
                                    j++
                                }
                                i = (j <= len) ? j + 1 : len + 1
                                continue
                            }
                            if (i + 2 <= len && substr(line, i + 2, 1) == sq) {
                                inc_stage = 0
                                i += 3
                                continue
                            }
                            inc_stage = 0
                            i++
                            continue
                        }
                        if (is_ident_start(ch)) {
                            j = i + 1
                            while (j <= len && is_ident_char(substr(line, j, 1))) {
                                j++
                            }
                            tok = substr(line, i, j - i)
                            if ((tok == "r" || tok == "br" || tok == "cr") && j <= len) {
                                k = j
                                while (k <= len && substr(line, k, 1) == "#") {
                                    k++
                                }
                                if (k <= len && substr(line, k, 1) == "\"") {
                                    raw_hashes = k - j
                                    state = 3
                                    if (inc_stage == 3 && tok == "r") {
                                        cap_str = 1
                                        inc_path = ""
                                    } else {
                                        cap_str = 0
                                        inc_stage = 0
                                    }
                                    i = k + 1
                                    continue
                                }
                            }
                            if (tok == "include_str" || tok == "include_bytes") {
                                inc_stage = 1
                                inc_macro = tok
                                inc_line = line_no
                            } else {
                                inc_stage = 0
                            }
                            i = j
                            continue
                        }

                        if (inc_stage == 1 && ch == "!") {
                            inc_stage = 2
                            i++
                            continue
                        }
                        if (inc_stage == 2 && (ch == "(" || ch == "[" || ch == "{")) {
                            inc_stage = 3
                            inc_close = (ch == "(" ? ")" : (ch == "[" ? "]" : "}"))
                            i++
                            continue
                        }
                        if (inc_stage == 4 && ch == ",") {
                            inc_stage = 5
                            i++
                            continue
                        }
                        if ((inc_stage == 4 || inc_stage == 5) && ch == inc_close) {
                            emit_include(rel, inc_line, inc_macro, inc_path)
                            inc_stage = 0
                            inc_path = ""
                            i++
                            continue
                        }
                        inc_stage = 0
                        i++
                    }
                    # #9627: preserve newline only when not inside a backslash line continuation.
                    if (state == 2 && cap_str && !cont_skip_ws) {
                        inc_path = inc_path "\n"
                    } else if (state == 3 && cap_str) {
                        inc_path = inc_path "\n"
                    }
                }
                close(full)
                if (rc < 0) {
                    printf "rehearse-export: cannot read exported Rust file: %s\n", redact_rel(rel) > "/dev/stderr"
                    exit 1
                }
            }
            close(out_file)
            if (bad > 0) {
                exit 1
            }
        }
    ' "$file_list" || exit 1

    local in_verified
    while IFS=$'\t' read -r src_rel inc_line inc_macro norm_rel shown_src shown_norm in_verified; do
        [ -n "$src_rel" ] || continue
        if [ -L "$target_dir/$norm_rel" ]; then
            printf 'rehearse-export: compile-time include target is a symlink: %s:%s (%s! -> %s)\n' \
                "$shown_src" "$inc_line" "$inc_macro" "$shown_norm" >&2
            bad=$((bad + 1))
        elif [ ! -f "$target_dir/$norm_rel" ]; then
            printf 'rehearse-export: compile-time include target missing in exported tree: %s:%s (%s! -> %s)\n' \
                "$shown_src" "$inc_line" "$inc_macro" "$shown_norm" >&2
            bad=$((bad + 1))
        elif [ "$in_verified" != "1" ]; then
            # #9627: require membership in the verified non-symlink file list outside .git (blocks intermediate symlinks).
            printf 'rehearse-export: compile-time include target is outside verified exported files: %s:%s (%s! -> %s)\n' \
                "$shown_src" "$inc_line" "$inc_macro" "$shown_norm" >&2
            bad=$((bad + 1))
        fi
    done < "$includes_file"

    if [ "$bad" -gt 0 ]; then
        die "refused export ($bad compile-time include violation(s))"
    fi
}

# #9592: verify paths, symlinks, bidirectional allowlist completeness, mandatory Seed workspace files,
# #9592: content hygiene, workspace members, all 5 Seed binary targets, and optional cargo check.
# #9627: also verifies compile-time Rust include closure unconditionally and checks --workspace --all-targets when requested.
# #9592: runs on private staging BEFORE git init/commit or publishing --out, and in-place for --check-only.
verify_tree_contents() {
    local target_dir="$1"
    local special_entries redacted_special found_dirs found_files manifests_file

    [ -d "$target_dir" ] || die "exported directory does not exist: $target_dir"
    [ ! -L "$target_dir" ] || die "exported directory must not be a symlink: $target_dir"
    # #1653: canonicalize target_dir early so relative paths never double-resolve in subshells.
    target_dir=$(cd "$target_dir" && pwd -P)

    # #9592: reject a symlinked or non-directory .git explicitly BEFORE pruning ./.git in find.
    if [ -L "$target_dir/.git" ]; then
        die "refused symlinked .git in exported tree"
    fi
    if [ -e "$target_dir/.git" ] && [ ! -d "$target_dir/.git" ]; then
        die "refused non-directory .git in exported tree"
    fi

    # #9592: reject any symlink or special non-regular file (FIFO, socket, device) anywhere outside top-level .git.
    special_entries=$(
        cd "$target_dir"
        find . -path './.git' -prune -o ! -path '.' ! -type d ! -type f -print
    )
    if [ -n "$special_entries" ]; then
        redacted_special=$(printf '%s\n' "$special_entries" | redact_path_lines)
        printf 'rehearse-export: refused symlink or special file(s) in exported tree:\n%s\n' "$redacted_special" >&2
        exit 1
    fi

    found_dirs="$tmp_root/verify.dirs"
    found_files="$tmp_root/verify.files"
    (
        cd "$target_dir"
        find . -path './.git' -prune -o -type d ! -path '.' -print
    ) | sed 's|^\./||' | LC_ALL=C sort > "$found_dirs"
    (
        cd "$target_dir"
        find . -path './.git' -prune -o -type f -print
    ) | sed 's|^\./||' | LC_ALL=C sort > "$found_files"

    # #9592: verify bidirectional allowlist membership (no unlisted/forbidden entries AND every allowlisted entry present).
    # #9592: match by FILENAME (not gawk-only ARGIND) and redact any path printed to stderr.
    awk -v f_allow="$parsed_allowlist" -v f_dirs="$found_dirs" "$AWK_REDACT_LIB"'
        function is_forbidden_component(comp) {
            return (comp == ".claude" || comp == ".agents" || comp == ".github" \
                || comp == ".git" || comp == ".rsi" || comp == ".rsi-seed" \
                || comp == "CLAUDE.md" || comp == "GEMINI.md" || comp == "AGENTS.md" \
                || comp == "TERMINAL-LANE.md" || comp == "SEED_STATE_INVENTORY.md")
        }
        function has_forbidden_ext(path,    low) {
            low = tolower(path)
            return (low ~ /\.(db|sqlite|sqlite3|db-wal|db-shm|log|key|pem)$/)
        }
        function match_allowed_file(path,    i) {
            if (path in exact_allow) {
                exact_seen[path] = 1
                return 1
            }
            for (i = 1; i <= dir_count; i++) {
                if (substr(path, 1, length(dir_allow[i])) == dir_allow[i]) {
                    dir_seen[i] = 1
                    return 1
                }
            }
            return 0
        }
        function is_allowed_dir(path,    i, pslash, f) {
            pslash = path "/"
            for (i = 1; i <= dir_count; i++) {
                if (pslash == dir_allow[i] || substr(pslash, 1, length(dir_allow[i])) == dir_allow[i]) {
                    return 1
                }
                if (substr(dir_allow[i], 1, length(pslash)) == pslash) {
                    return 1
                }
            }
            for (f in exact_allow) {
                if (substr(f, 1, length(pslash)) == pslash) {
                    return 1
                }
            }
            return 0
        }
        function check_forbidden(p,    shown, n, i, parts) {
            shown = redact_rel(p)
            if (p ~ /^(docs|infra|desktop|remote)(\/|$)/) {
                printf "rehearse-export: forbidden top-level path in exported tree: %s\n", shown > "/dev/stderr"
                return 1
            }
            if (p ~ /^scripts\// && p !~ /^scripts\/seed(\/|$)/) {
                printf "rehearse-export: forbidden legacy scripts path in exported tree: %s\n", shown > "/dev/stderr"
                return 1
            }
            n = split(p, parts, "/")
            for (i = 1; i <= n; i++) {
                if (parts[i] != "" && is_forbidden_component(parts[i])) {
                    printf "rehearse-export: forbidden path component `%s` in exported tree: %s\n", parts[i], shown > "/dev/stderr"
                    return 1
                }
            }
            if (has_forbidden_ext(p)) {
                printf "rehearse-export: forbidden file extension in exported tree: %s\n", shown > "/dev/stderr"
                return 1
            }
            return 0
        }
        FILENAME == f_allow {
            if ($0 ~ /\/$/) {
                dir_count++
                dir_allow[dir_count] = $0
                dir_seen[dir_count] = 0
            } else {
                exact_allow[$0] = 1
                exact_seen[$0] = 0
            }
            next
        }
        FILENAME == f_dirs {
            p = $0
            if (p == "") {
                next
            }
            if (check_forbidden(p)) {
                bad++
                next
            }
            if (!is_allowed_dir(p)) {
                printf "rehearse-export: unlisted directory in exported tree: %s\n", redact_rel(p) > "/dev/stderr"
                bad++
            }
            next
        }
        {
            p = $0
            if (p == "") {
                next
            }
            if (p != "AGENTS.md" && check_forbidden(p)) {
                bad++
                next
            }
            if (!match_allowed_file(p)) {
                printf "rehearse-export: unlisted file in exported tree: %s\n", redact_rel(p) > "/dev/stderr"
                bad++
            }
            file_total++
        }
        END {
            for (f in exact_allow) {
                if (!exact_seen[f]) {
                    printf "rehearse-export: allowlisted file missing from exported tree: %s\n", redact_rel(f) > "/dev/stderr"
                    bad++
                }
            }
            for (i = 1; i <= dir_count; i++) {
                if (!dir_seen[i]) {
                    printf "rehearse-export: allowlisted directory matched zero files in exported tree: %s\n", redact_rel(dir_allow[i]) > "/dev/stderr"
                    bad++
                }
            }
            if (file_total == 0) {
                print "rehearse-export: exported tree contains zero files" > "/dev/stderr"
                bad++
            }
            if (bad > 0) {
                exit 1
            }
        }
    ' "$parsed_allowlist" "$found_dirs" "$found_files" || exit 1

    # #9592: require mandatory Seed workspace files unconditionally (in both --check-only and --out).
    for req_file in Cargo.toml Cargo.lock rust-toolchain.toml scripts/seed/try-it.sh; do
        [ -f "$target_dir/$req_file" ] || die "mandatory Seed workspace file missing from exported tree: $req_file"
    done

    # #9592: verify content hygiene (PEM keys, provider/cloud tokens, personal paths, old-harness local-state leaks).
    scan_tree_content "$target_dir" "$found_files"

    # #9627: verify every compile-time include_str!/include_bytes! across all exported .rs files resolves inside target_dir.
    verify_rust_compile_time_includes "$target_dir" "$found_files"

    # #9592: verify every exported Cargo.toml [workspace].members path exists and all 5 Seed binaries resolve offline.
    manifests_file="$tmp_root/verify.manifests"
    collect_manifests "$target_dir" "$manifests_file"
    awk '
        function process_members(text,    rest, m) {
            rest = text
            while (match(rest, /"[^"]+"/)) {
                m = substr(rest, RSTART + 1, RLENGTH - 2)
                member_count++
                if (!((m "/Cargo.toml") in manifests)) {
                    printf "rehearse-export: workspace member missing in exported tree: %s\n", m > "/dev/stderr"
                    missing++
                }
                rest = substr(rest, RSTART + RLENGTH)
            }
        }
        NR == FNR {
            manifests[$0] = 1
            next
        }
        /^\[workspace\][[:space:]]*$/ { in_ws = 1; next }
        /^\[/ { in_ws = 0; in_members = 0 }
        in_ws && /^[[:space:]]*members[[:space:]]*=/ {
            in_members = 1
            line = $0
            sub(/^[[:space:]]*members[[:space:]]*=/, "", line)
            process_members(line)
            if (line ~ /\]/) {
                in_members = 0
            }
            next
        }
        in_members {
            process_members($0)
            if ($0 ~ /\]/) {
                in_members = 0
            }
        }
        END {
            if (member_count == 0) {
                print "rehearse-export: exported Cargo.toml has zero workspace members" > "/dev/stderr"
                exit 1
            }
            if (missing > 0) {
                exit 1
            }
        }
    ' "$manifests_file" "$target_dir/Cargo.toml" || exit 1

    verify_seed_binary_targets "$target_dir"
}

# #1653: run offline locked cargo check on an owned disposable copy under tmp_root so stage_dir and --out stay untouched.
run_verify_cargo_check() {
    local target_dir="$1"
    local check_ws="$tmp_root/cargo-check-ws"
    local check_target="$tmp_root/cargo-check-target"
    command -v cargo >/dev/null 2>&1 || die "cargo is required for --verify-cargo-check"
    remove_owned_dir "$check_ws" "$owner_git_marker_rel" \
        || die "refusing to remove unowned cargo-check workspace: $check_ws"
    remove_owned_dir "$check_target" "$owner_marker_name" \
        || die "refusing to remove unowned cargo-check target: $check_target"
    mkdir -p "$check_ws" "$check_target"
    mark_owned_dir "$check_ws" "$owner_git_marker_rel"
    mark_owned_dir "$check_target" "$owner_marker_name"
    (cd "$target_dir" && tar --exclude="$owner_marker_name" --exclude="*/$owner_marker_name" -cf - .) | (cd "$check_ws" && tar -xf -)
    verify_owned_dir "$check_ws" "$owner_git_marker_rel" \
        || die "refusing to run cargo check: workspace ownership marker mismatch: $check_ws"
    # #1654: refuse staged cargo check if any ancestor up to / carries .cargo/config.toml or .cargo/config.
    verify_no_ancestor_cargo_config "$check_ws"
    # #1653: run cargo inside the staged workspace under physical /tmp with ./Cargo.toml so no caller config leaks in.
    (cd "$check_ws" && env -u GIT_PAGER -u PAGER CARGO_TARGET_DIR="$check_target" cargo check \
        --workspace --all-targets --offline --locked \
        --manifest-path ./Cargo.toml) \
        || die "cargo check --workspace --all-targets --offline --locked failed on exported tree"
}

# #1653: run offline locked cargo test on an owned disposable copy under tmp_root so stage_dir and --out stay untouched.
run_verify_cargo_test() {
    local target_dir="$1"
    local test_ws="$tmp_root/cargo-test-ws"
    local test_target="$tmp_root/cargo-test-target"
    command -v cargo >/dev/null 2>&1 || die "cargo is required for --verify-cargo-test"
    remove_owned_dir "$test_ws" "$owner_git_marker_rel" \
        || die "refusing to remove unowned cargo-test workspace: $test_ws"
    remove_owned_dir "$test_target" "$owner_marker_name" \
        || die "refusing to remove unowned cargo-test target: $test_target"
    mkdir -p "$test_ws" "$test_target"
    mark_owned_dir "$test_ws" "$owner_git_marker_rel"
    mark_owned_dir "$test_target" "$owner_marker_name"
    (cd "$target_dir" && tar --exclude="$owner_marker_name" --exclude="*/$owner_marker_name" -cf - .) | (cd "$test_ws" && tar -xf -)
    verify_owned_dir "$test_ws" "$owner_git_marker_rel" \
        || die "refusing to run cargo test: workspace ownership marker mismatch: $test_ws"
    # #1654: refuse staged cargo test if any ancestor up to / carries .cargo/config.toml or .cargo/config.
    verify_no_ancestor_cargo_config "$test_ws"
    # #1653: run cargo inside the staged workspace under physical /tmp with ./Cargo.toml so no caller config leaks in.
    (cd "$test_ws" && env -u GIT_PAGER -u PAGER CARGO_TARGET_DIR="$test_target" cargo test \
        --workspace --lib --offline --locked \
        --manifest-path ./Cargo.toml) \
        || die "cargo test --workspace --lib --offline --locked failed on exported tree"
}

# #9592: verify fresh single-commit orphan Git repository invariants after initialization/commit.
verify_git_repo() {
    local target_dir="$1"
    local commit_count parent_words branch_name remotes hook_files commit_msg status_out

    if [ -L "$target_dir/.git" ]; then
        die "refused symlinked .git in exported tree"
    fi
    [ -d "$target_dir/.git" ] || die "exported directory is missing .git: $target_dir"

    commit_count=$(git -C "$target_dir" rev-list --count HEAD 2>/dev/null) \
        || die "exported repository has no HEAD commit"
    [ "$commit_count" = "1" ] || die "expected exactly 1 commit in fresh export, found $commit_count"

    parent_words=$(git -C "$target_dir" rev-list --parents -n 1 HEAD | wc -w | tr -d '[:space:]')
    [ "$parent_words" = "1" ] || die "exported HEAD commit must have zero parents"

    branch_name=$(git -C "$target_dir" symbolic-ref --short HEAD 2>/dev/null || true)
    [ "$branch_name" = "main" ] || die "expected branch main in fresh export, found '${branch_name}'"

    remotes=$(git -C "$target_dir" remote)
    [ -z "$remotes" ] || die "expected zero remotes in fresh export, found: $remotes"

    if [ -d "$target_dir/.git/hooks" ]; then
        hook_files=$(find "$target_dir/.git/hooks" -mindepth 1 -print)
        [ -z "$hook_files" ] || die "expected zero Git hooks in fresh export, found: $hook_files"
    fi

    commit_msg=$(git -C "$target_dir" log -1 --format=%B)
    if printf '%s\n' "$commit_msg" | grep -qiE '^(Co-Authored-By|Signed-off-by|Generated with):?'; then
        die "exported commit message must not contain attribution footers"
    fi

    status_out=$(git -C "$target_dir" status --porcelain)
    [ -z "$status_out" ] || die "exported Git working tree is not clean:\n$status_out"
}

print_clean_line() {
    local target_dir="$1"
    local file_count tree_sha
    file_count=$(git -C "$target_dir" ls-files | wc -l | tr -d '[:space:]')
    tree_sha=$(git -C "$target_dir" rev-parse 'HEAD^{tree}')
    printf 'rehearse-export: clean (%s files, tree %s)\n' "$file_count" "$tree_sha"
}

validate_allowlist

# #9592: in-place validation mode when both --check-only and --out are supplied.
if [ "$check_only" = "yes" ] && [ -n "$out_dir" ]; then
    verify_no_symlink_path_components "--out" "$out_dir"
    [ -d "$out_dir" ] || die "exported directory does not exist: $out_dir"
    [ ! -L "$out_dir" ] || die "exported directory must not be a symlink: $out_dir"
    # #1653: canonicalize --out early so relative --check-only --out paths resolve once everywhere.
    out_dir=$(cd "$out_dir" && pwd -P)
    verify_tree_contents "$out_dir"
    verify_git_repo "$out_dir"
    if [ "$verify_cargo_check" = "yes" ]; then
        run_verify_cargo_check "$out_dir"
    fi
    if [ "$verify_cargo_test" = "yes" ]; then
        run_verify_cargo_test "$out_dir"
    fi
    print_clean_line "$out_dir"
    exit 0
fi

# #9592: preflight target --out WITHOUT creating or writing to it until private staging passes all checks.
out_preexisted="no"
if [ "$check_only" = "no" ] && [ -n "$out_dir" ]; then
    if [ -L "$out_dir" ]; then
        die "--out must not be a symlink: $out_dir"
    fi
    if [ -e "$out_dir" ]; then
        [ -d "$out_dir" ] || die "--out exists and is not a directory: $out_dir"
        out_phys=$(cd "$out_dir" && pwd -P)
        [ "$out_phys" != "$repo_root" ] || die "--out must not be the source repository root"
        if [ -n "$(find "$out_dir" -mindepth 1 -maxdepth 1 -print)" ]; then
            die "--out directory must be empty or new: $out_dir"
        fi
        out_preexisted="yes"
    else
        # #9592: resolve parent if it exists so we never accept a path aliasing repo_root.
        out_parent=$(dirname "$out_dir")
        out_base=$(basename "$out_dir")
        if [ -d "$out_parent" ]; then
            out_parent_phys=$(cd "$out_parent" && pwd -P)
            [ "${out_parent_phys}/${out_base}" != "$repo_root" ] \
                || die "--out must not be the source repository root"
        fi
    fi
fi

# #9592: read tracked HEAD tree entries and filter strictly against the validated allowlist.
# #9592: check Git-quoted lines (leading '"') BEFORE allowlist matching so quoted symlinks/paths cannot be silently skipped.
git -C "$repo_root" rev-parse --verify HEAD >/dev/null 2>&1 \
    || die "source repository has no HEAD commit: $repo_root"

git -C "$repo_root" -c core.quotePath=false ls-tree -r --full-tree HEAD | awk -v out_entries="$selected_entries" -v out_paths="$selected_paths" "$AWK_REDACT_LIB"'
    function is_excluded_crate_doc(path,    base) {
        base = path
        sub(/^.*\//, "", base)
        return (base == "CLAUDE.md" || base == "GEMINI.md" || base == "AGENTS.md")
    }
    function is_forbidden_component(comp) {
        return (comp == ".claude" || comp == ".agents" || comp == ".github" \
            || comp == ".git" || comp == ".rsi" || comp == ".rsi-seed" \
            || comp == "CLAUDE.md" || comp == "GEMINI.md" || comp == "AGENTS.md" \
            || comp == "TERMINAL-LANE.md" || comp == "SEED_STATE_INVENTORY.md")
    }
    function has_forbidden_ext(path,    low) {
        low = tolower(path)
        return (low ~ /\.(db|sqlite|sqlite3|db-wal|db-shm|log|key|pem)$/)
    }
    function matches_allowlist_prefix(candidate,    i) {
        if (candidate in exact_allow) {
            return 1
        }
        for (i = 1; i <= dir_count; i++) {
            if (substr(candidate, 1, length(dir_allow[i])) == dir_allow[i]) {
                return 1
            }
        }
        return 0
    }
    NR == FNR {
        if ($0 ~ /\/$/) {
            dir_count++
            dir_allow[dir_count] = $0
            dir_matched[dir_count] = 0
        } else {
            exact_allow[$0] = 1
            exact_matched[$0] = 0
        }
        next
    }
    {
        tab = index($0, "\t")
        if (tab == 0) {
            next
        }
        meta = substr($0, 1, tab - 1)
        path = substr($0, tab + 1)
        split(meta, m, " ")
        mode = m[1]
        obj_type = m[2]
        oid = m[3]

        # #9592: fail closed on Git-quoted paths BEFORE allowlist matching so quoted symlinks/files are never dropped.
        if (substr(path, 1, 1) == "\"") {
            unquoted_head = substr(path, 2)
            if (matches_allowlist_prefix(unquoted_head)) {
                printf "rehearse-export: refused quoted/control-char path in allowlisted tree (mode %s): %s\n", mode, redact_rel(unquoted_head) > "/dev/stderr"
                exit 1
            }
            next
        }

        matched = 0
        if (path in exact_allow) {
            matched = 1
            exact_matched[path] = 1
        } else {
            for (i = 1; i <= dir_count; i++) {
                if (substr(path, 1, length(dir_allow[i])) == dir_allow[i]) {
                    # #9592: omit local crate-level agent instruction docs (including CLAUDE.md symlinks) inside crate dirs.
                    if (is_excluded_crate_doc(path)) {
                        matched = 0
                        break
                    }
                    matched = 1
                    dir_matched[i] = 1
                    break
                }
            }
        }
        if (!matched) {
            next
        }
        shown = redact_rel(path)
        if (mode == "120000") {
            printf "rehearse-export: refused symlink in allowlisted path: %s\n", shown > "/dev/stderr"
            exit 1
        }
        if (mode != "100644" && mode != "100755") {
            printf "rehearse-export: refused non-regular git mode %s at allowlisted path: %s\n", mode, shown > "/dev/stderr"
            exit 1
        }
        if (obj_type != "blob") {
            printf "rehearse-export: refused non-blob object type %s at allowlisted path: %s\n", obj_type, shown > "/dev/stderr"
            exit 1
        }
        if (path ~ /^(docs|infra|desktop|remote)(\/|$)/ || (path ~ /^scripts\// && path !~ /^scripts\/seed(\/|$)/)) {
            printf "rehearse-export: refused forbidden path: %s\n", shown > "/dev/stderr"
            exit 1
        }
        n = split(path, parts, "/")
        for (i = 1; i <= n; i++) {
            if (path != "AGENTS.md" && parts[i] != "" && is_forbidden_component(parts[i])) {
                printf "rehearse-export: refused forbidden path component `%s` at %s\n", parts[i], shown > "/dev/stderr"
                exit 1
            }
        }
        if (has_forbidden_ext(path)) {
            printf "rehearse-export: refused forbidden file extension at %s\n", shown > "/dev/stderr"
            exit 1
        }
        printf "%s %s %s\t%s\n", mode, obj_type, oid, path > out_entries
        print path > out_paths
        total++
    }
    END {
        missing = 0
        for (f in exact_allow) {
            if (!exact_matched[f]) {
                printf "rehearse-export: allowlisted file missing from HEAD: %s\n", redact_rel(f) > "/dev/stderr"
                missing++
            }
        }
        for (i = 1; i <= dir_count; i++) {
            if (!dir_matched[i]) {
                printf "rehearse-export: allowlisted directory matched zero files in HEAD: %s\n", redact_rel(dir_allow[i]) > "/dev/stderr"
                missing++
            }
        }
        if (missing > 0) {
            exit 1
        }
        if (total == 0) {
            print "rehearse-export: allowlist selected zero files from HEAD" > "/dev/stderr"
            exit 1
        }
    }
' "$parsed_allowlist" - || exit 1

# #9592: materialize ONLY selected HEAD blobs into private staging dir BEFORE touching --out or initializing Git.
stage_dir="$tmp_root/stage"
mkdir -p "$stage_dir"
export_index="$tmp_root/export.index"
GIT_INDEX_FILE="$export_index" git -C "$repo_root" update-index --index-info < "$selected_entries"
GIT_INDEX_FILE="$export_index" git -C "$repo_root" checkout-index --all --force --prefix="$stage_dir/"

# #9592: deterministically rewrite staged root Cargo.toml to strip workspace members excluded from the allowlist.
if [ -f "$stage_dir/Cargo.toml" ]; then
    exported_manifests="$tmp_root/export.manifests"
    collect_manifests "$stage_dir" "$exported_manifests"
    rewritten_toml="$tmp_root/Cargo.toml.new"
    : > "$excluded_members"
    awk -v excluded_file="$excluded_members" '
        NR == FNR {
            manifests[$0] = 1
            next
        }
        /^\[workspace\][[:space:]]*$/ { in_ws = 1; print; next }
        /^\[/ { in_ws = 0; in_members = 0; print; next }
        in_ws && /^[[:space:]]*members[[:space:]]*=/ {
            # #9592: handle single-line members = ["a", "b"] as well as multi-line lists.
            if ($0 ~ /\]/) {
                line = $0
                prefix = line
                sub(/\[.*$/, "[", prefix)
                suffix = line
                sub(/^.*\]/, "]", suffix)
                inner = line
                sub(/^[^[]*\[/, "", inner)
                sub(/\].*$/, "", inner)
                out_list = ""
                rest = inner
                while (match(rest, /"[^"]+"/)) {
                    m = substr(rest, RSTART + 1, RLENGTH - 2)
                    if ((m "/Cargo.toml") in manifests) {
                        out_list = (out_list == "" ? "\"" m "\"" : out_list ", \"" m "\"")
                    } else {
                        print m >> excluded_file
                    }
                    rest = substr(rest, RSTART + RLENGTH)
                }
                print prefix out_list suffix
                next
            }
            in_members = 1
            print
            next
        }
        in_members {
            if ($0 ~ /^[[:space:]]*\]/) {
                in_members = 0
                print
                next
            }
            if (match($0, /"[^"]+"/)) {
                m = substr($0, RSTART + 1, RLENGTH - 2)
                if ((m "/Cargo.toml") in manifests) {
                    print
                } else {
                    print m >> excluded_file
                }
                next
            }
            print
            next
        }
        { print }
    ' "$exported_manifests" "$stage_dir/Cargo.toml" > "$rewritten_toml"
    mv "$rewritten_toml" "$stage_dir/Cargo.toml"

    # #9592: deterministically keep staged Cargo.lock consistent whenever excluded workspace members were stripped.
    if [ -s "$excluded_members" ] && [ -f "$stage_dir/Cargo.lock" ]; then
        : > "$excluded_pkgs"
        while IFS= read -r member_rel; do
            [ -n "$member_rel" ] || continue
            if git -C "$repo_root" cat-file -e "HEAD:$member_rel/Cargo.toml" 2>/dev/null; then
                git -C "$repo_root" show "HEAD:$member_rel/Cargo.toml" | awk '
                    /^\[package\][[:space:]]*$/ { in_pkg = 1; next }
                    /^\[/ { in_pkg = 0 }
                    in_pkg && /^[[:space:]]*name[[:space:]]*=/ {
                        if (match($0, /"[^"]+"/)) {
                            print substr($0, RSTART + 1, RLENGTH - 2)
                            exit
                        }
                    }
                ' >> "$excluded_pkgs"
            fi
        done < "$excluded_members"
        if [ -s "$excluded_pkgs" ]; then
            rewritten_lock="$tmp_root/Cargo.lock.new"
            awk '
                NR == FNR { drop[$0] = 1; next }
                BEGIN { block = ""; pkg_name = ""; has_source = 0 }
                function flush_block() {
                    if (block == "") {
                        return
                    }
                    if (!(pkg_name in drop && !has_source)) {
                        printf "%s", block
                    }
                    block = ""
                    pkg_name = ""
                    has_source = 0
                }
                /^\[\[package\]\][[:space:]]*$/ {
                    flush_block()
                    block = $0 "\n"
                    next
                }
                {
                    if (block == "") {
                        print
                        next
                    }
                    block = block $0 "\n"
                    if ($0 ~ /^name = "/) {
                        pkg_name = $0
                        sub(/^name = "/, "", pkg_name)
                        sub(/"$/, "", pkg_name)
                    } else if ($0 ~ /^source = /) {
                        has_source = 1
                    }
                }
                END { flush_block() }
            ' "$excluded_pkgs" "$stage_dir/Cargo.lock" > "$rewritten_lock"
            mv "$rewritten_lock" "$stage_dir/Cargo.lock"
        fi
    fi
fi

# #9592: run ALL path, symlink, completeness, hygiene, manifest, and cargo-metadata checks on private staging
# #9592: BEFORE initializing Git or creating/committing --out. Any failure exits cleanly leaving zero --out/.git history.
verify_tree_contents "$stage_dir"

# #9592: initialize fresh single-commit orphan Git repository inside staging and verify Git invariants before publishing.
git -C "$stage_dir" init --quiet --initial-branch=main --template=""
if [ -d "$stage_dir/.git/hooks" ] && [ ! -L "$stage_dir/.git/hooks" ]; then
    # #1653: clear hooks under per-run ownership discipline without leaving any marker inside stage_dir.
    mark_owned_dir "$stage_dir/.git/hooks" "$owner_marker_name"
    remove_owned_dir "$stage_dir/.git/hooks" "$owner_marker_name" \
        || die "refusing to remove unowned hooks directory: $stage_dir/.git/hooks"
    mkdir -p "$stage_dir/.git/hooks"
fi
git -C "$stage_dir" add --all
GIT_AUTHOR_NAME="Seed Export Rehearsal" \
GIT_AUTHOR_EMAIL="seed-export@localhost" \
GIT_COMMITTER_NAME="Seed Export Rehearsal" \
GIT_COMMITTER_EMAIL="seed-export@localhost" \
git -C "$stage_dir" \
    -c commit.gpgsign=false \
    -c tag.gpgsign=false \
    -c core.hooksPath=/dev/null \
    -c gc.auto=0 \
    -c maintenance.auto=false \
    commit --quiet --no-verify -m "Initial Seed export rehearsal"

verify_git_repo "$stage_dir"

# #1653: run optional cargo check/test on owned disposable copies before publishing --out.
if [ "$verify_cargo_check" = "yes" ]; then
    run_verify_cargo_check "$stage_dir"
fi

if [ "$verify_cargo_test" = "yes" ]; then
    run_verify_cargo_test "$stage_dir"
fi

if [ "$check_only" = "yes" ] || [ -z "$out_dir" ]; then
    print_clean_line "$stage_dir"
    exit 0
fi

# #9592: build a verified sibling staging dir on --out's own parent filesystem, then publish via atomic mv.
out_parent=$(dirname "$out_dir")
out_base=$(basename "$out_dir")
# #1653: re-verify --out ancestors before and after mkdir -p so swapped symlinks never slip in.
verify_no_symlink_path_components "--out" "$out_dir"
mkdir -p "$out_parent"
verify_no_symlink_path_components "--out" "$out_dir"
out_parent_phys=$(cd "$out_parent" && pwd -P)
is_strict_symlink_free_path "$out_parent_phys" \
    || die "--out parent resolved through a symlink: $out_parent_phys"
out_target="${out_parent_phys}/${out_base}"
[ "$out_target" != "$repo_root" ] || die "--out must not be the source repository root"

raw_sibling_stage=$(mktemp -d "${out_parent_phys}/.rehearse-export-stage.XXXXXX")
# #1653: validate raw mktemp -d output before stamping or using sibling_stage.
[ -n "$raw_sibling_stage" ] && [ ! -L "$raw_sibling_stage" ] && [ -d "$raw_sibling_stage" ] \
    || die "failed to create non-symlink sibling staging directory: $raw_sibling_stage"
is_strict_symlink_free_path "$raw_sibling_stage" \
    || die "sibling staging directory traverses a symlink: $raw_sibling_stage"
[ "$(cd "$raw_sibling_stage" && pwd -P)" = "$raw_sibling_stage" ] \
    || die "sibling staging directory resolved unexpectedly: $raw_sibling_stage"
sibling_stage="$raw_sibling_stage"
# #1653: stamp sibling_stage once immediately on creation; never re-stamp after tar or mv.
mark_owned_dir "$sibling_stage" "$owner_git_marker_rel"
stage_base=$(basename "$sibling_stage")
(cd "$stage_dir" && tar --exclude="$owner_marker_name" --exclude="*/$owner_marker_name" -cf - .) | (cd "$sibling_stage" && tar -xf -)
# #1653: verify original ownership marker survived tar extraction without re-stamping.
verify_owned_dir "$sibling_stage" "$owner_git_marker_rel" \
    || die "refusing to publish: staging ownership marker mismatch after extraction: $sibling_stage"
verify_git_repo "$sibling_stage"
verify_owned_dir "$sibling_stage" "$owner_git_marker_rel" \
    || die "refusing to publish: staging ownership marker mismatch before publish: $sibling_stage"

if [ "$out_preexisted" = "yes" ]; then
    # #9592: rmdir succeeds only while --out remains empty, allowing an atomic same-fs mv into place.
    rmdir "$out_target" 2>/dev/null || die "--out directory must remain empty until publication: $out_dir"
fi

if [ -e "$out_target" ] || [ -L "$out_target" ]; then
    die "refusing to publish: --out already exists at publish time: $out_dir"
fi

mv -n "$sibling_stage" "$out_target"
if [ -e "$sibling_stage" ] || [ -L "$sibling_stage" ]; then
    die "refusing to publish: --out appeared during publication: $out_dir"
fi

if [ -e "$out_target/$stage_base" ] || [ -L "$out_target/$stage_base" ]; then
    remove_owned_dir "$out_target/$stage_base" "$owner_git_marker_rel" || true
    sibling_stage=""
    die "refusing to publish: --out existed at publish time (prevented nested move): $out_dir"
fi

sibling_stage=""
if [ ! -d "$out_target/.git" ] || [ -L "$out_target/.git" ]; then
    die "publish verification failed: top-level .git missing at $out_dir"
fi

if [ "$out_preexisted" = "no" ]; then
    published_created_out="$out_target"
fi

verify_git_repo "$out_target"
published_created_out=""
# #1653: verify ownership marker matches this run's nonce before removing it so --out carries zero marker files.
clear_owned_marker "$out_target" "$owner_git_marker_rel" \
    || die "refusing to publish: ownership marker mismatch before clearing marker: $out_dir"
print_clean_line "$out_target"
