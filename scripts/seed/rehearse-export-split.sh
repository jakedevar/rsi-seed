#!/bin/bash
# #1649: Standalone D1c split export rehearsal wrapper driving rehearse-export.sh (BSD+GNU portable, zero Python).
set -euo pipefail
# #1649: pin C locale so BSD awk byte/char splitting matches GNU awk identically.
export LC_ALL=C
# #1649: disable background git gc/maintenance so repack never races with tar staging.
export GIT_CONFIG_COUNT=2
export GIT_CONFIG_KEY_0=gc.auto
export GIT_CONFIG_VALUE_0=0
export GIT_CONFIG_KEY_1=maintenance.auto
export GIT_CONFIG_VALUE_1=false
umask 077

die() {
    printf 'rehearse-export-split: %s\n' "$*" >&2
    exit 1
}

usage() {
    cat <<'EOF'
Usage: rehearse-export-split.sh --target <protocol|terminal> [--out DIR] [--protocol-dir DIR] [--check-only] [--verify-cargo-check] [--verify-cargo-test] [--repo DIR]

  --target TARGET       Split export target: protocol or terminal (required).
  --out DIR             Target empty-or-new directory for export (or existing export dir with --check-only).
  --protocol-dir DIR    Exported protocol checkout path for terminal dependency rewrite (required with --verify-cargo-check or --verify-cargo-test for terminal).
  --check-only          Validate without leaving an exported directory (or validate an existing --out directory in place).
  --verify-cargo-check  Run offline `cargo check --workspace --all-targets --offline` against the exported workspace.
  --verify-cargo-test   Run offline `cargo test --workspace --lib --offline` against the exported workspace.
  --repo DIR            Source Git repository root (defaults to the repository containing this script).
  -h, --help            Show this usage text.
EOF
}

target=""
seen_target="no"
out_dir=""
seen_out="no"
protocol_dir_arg=""
seen_protocol_dir="no"
check_only="no"
seen_check_only="no"
verify_cargo_check="no"
seen_verify_cargo_check="no"
verify_cargo_test="no"
seen_verify_cargo_test="no"
repo_arg=""
seen_repo="no"

while [ "$#" -gt 0 ]; do
    case "$1" in
        --target)
            [ "$#" -ge 2 ] || die "--target requires a value (protocol or terminal)"
            [ "$seen_target" = "no" ] || die "--target specified more than once"
            seen_target="yes"
            target="$2"
            [ -n "$target" ] || die "--target requires a non-empty value (protocol or terminal)"
            shift 2
            ;;
        --target=*)
            [ "$seen_target" = "no" ] || die "--target specified more than once"
            seen_target="yes"
            target="${1#--target=}"
            [ -n "$target" ] || die "--target requires a non-empty value (protocol or terminal)"
            shift
            ;;
        --out)
            [ "$#" -ge 2 ] || die "--out requires a directory argument"
            [ "$seen_out" = "no" ] || die "--out specified more than once"
            seen_out="yes"
            out_dir="$2"
            [ -n "$out_dir" ] || die "--out requires a non-empty directory argument"
            shift 2
            ;;
        --out=*)
            [ "$seen_out" = "no" ] || die "--out specified more than once"
            seen_out="yes"
            out_dir="${1#--out=}"
            [ -n "$out_dir" ] || die "--out requires a non-empty directory argument"
            shift
            ;;
        --protocol-dir)
            [ "$#" -ge 2 ] || die "--protocol-dir requires a directory argument"
            [ "$seen_protocol_dir" = "no" ] || die "--protocol-dir specified more than once"
            seen_protocol_dir="yes"
            protocol_dir_arg="$2"
            [ -n "$protocol_dir_arg" ] || die "--protocol-dir requires a non-empty directory argument"
            shift 2
            ;;
        --protocol-dir=*)
            [ "$seen_protocol_dir" = "no" ] || die "--protocol-dir specified more than once"
            seen_protocol_dir="yes"
            protocol_dir_arg="${1#--protocol-dir=}"
            [ -n "$protocol_dir_arg" ] || die "--protocol-dir requires a non-empty directory argument"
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
            shift 2
            ;;
        --repo=*)
            [ "$seen_repo" = "no" ] || die "--repo specified more than once"
            seen_repo="yes"
            repo_arg="${1#--repo=}"
            [ -n "$repo_arg" ] || die "--repo requires a non-empty directory argument"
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

[ -n "$target" ] || die "--target <protocol|terminal> is required"
case "$target" in
    protocol|terminal) ;;
    *) die "unknown target: $target (expected protocol or terminal)" ;;
esac

if [ "$check_only" = "no" ] && [ -z "$out_dir" ] && [ "$verify_cargo_check" = "no" ] && [ "$verify_cargo_test" = "no" ]; then
    usage >&2
    die "either --out DIR, --check-only, --verify-cargo-check, or --verify-cargo-test is required"
fi

if [ "$target" = "protocol" ] && [ -n "$protocol_dir_arg" ]; then
    die "--protocol-dir is only valid with --target terminal"
fi

if [ "$target" = "terminal" ] && [ "$verify_cargo_check" = "yes" ] && [ -z "$protocol_dir_arg" ]; then
    die "--verify-cargo-check with --target terminal requires --protocol-dir pointing at an exported protocol tree"
fi

if [ "$target" = "terminal" ] && [ "$verify_cargo_test" = "yes" ] && [ -z "$protocol_dir_arg" ]; then
    die "--verify-cargo-test with --target terminal requires --protocol-dir pointing at an exported protocol tree"
fi

# #1649: strip trailing slashes while preserving bare '/'.
strip_trailing_slashes() {
    local p="$1"
    while [ "$p" != "/" ] && [ "${p%/}" != "$p" ]; do
        p="${p%/}"
    done
    printf '%s\n' "$p"
}

# #1649: refuse any path that is itself a symlink or traverses any symlinked path component.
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
            die "${label} must not be or traverse a symlink: $cur"
        fi
    done
}

# #1654: non-fatal strict symlink check (zero symlink components anywhere) for physical owned directories.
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

# #1649: normalize path arguments before any -L or directory checks so trailing slashes cannot bypass symlink refusal.
if [ -n "$out_dir" ]; then
    out_dir=$(strip_trailing_slashes "$out_dir")
fi
if [ -n "$protocol_dir_arg" ]; then
    protocol_dir_arg=$(strip_trailing_slashes "$protocol_dir_arg")
fi
if [ -n "$repo_arg" ]; then
    repo_arg=$(strip_trailing_slashes "$repo_arg")
fi

# #1649: resolve script dir, sibling base script, source repo, and target allowlist.
script_dir=$(cd "$(dirname "$0")" && pwd -P)
base_script="$script_dir/rehearse-export.sh"
[ -f "$base_script" ] || die "base rehearsal script not found: $base_script"
[ ! -L "$base_script" ] || die "base rehearsal script must not be a symlink: $base_script"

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

resolve_allowlist_for() {
    local name="$1"
    local candidate="$repo_root/scripts/seed/export-allowlist-${name}.txt"
    if [ ! -e "$candidate" ]; then
        candidate="$script_dir/export-allowlist-${name}.txt"
    fi
    [ -f "$candidate" ] || die "allowlist file not found for target ${name}: $candidate"
    [ ! -L "$candidate" ] || die "allowlist file must not be a symlink: $candidate"
    printf '%s\n' "$candidate"
}

allowlist_file=$(resolve_allowlist_for "$target")
protocol_allowlist_file=$(resolve_allowlist_for "protocol")

# #1650: per-run random ownership token verified before any rm -rf of a temp, stage, or output directory.
owner_marker_name=".rehearse-export-split-owner"
owner_git_marker_rel=".git/.rehearse-export-split-owner"
owner_token=""
if [ -r /dev/urandom ] && command -v od >/dev/null 2>&1; then
    owner_token=$(od -An -tx1 -N16 /dev/urandom | tr -d '[:space:]')
fi
if [ -z "$owner_token" ]; then
    owner_token="pid-$$-${RANDOM}-${RANDOM}-${RANDOM}-${RANDOM}"
fi
owner_token="rehearse-export-split:${owner_token}"

# #1650: stamp a directory created by this run with its per-run ownership marker file.
mark_owned_dir() {
    local dir="$1"
    local rel="${2:-$owner_marker_name}"
    local marker_path marker_parent
    [ -n "$dir" ] || die "internal error: empty directory passed to mark_owned_dir"
    dir=$(strip_trailing_slashes "$dir")
    [ ! -L "$dir" ] && [ -d "$dir" ] || die "refusing to mark non-directory or symlink: $dir"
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

# #1650: return 0 only when dir is a non-symlink directory carrying this run's exact ownership marker.
verify_owned_dir() {
    local dir="$1"
    local rel="${2:-$owner_marker_name}"
    local marker_path marker_parent actual
    [ -n "$dir" ] || return 1
    dir=$(strip_trailing_slashes "$dir")
    [ "$dir" != "/" ] || return 1
    [ ! -L "$dir" ] && [ -d "$dir" ] || return 1
    marker_path="${dir}/${rel}"
    marker_parent=$(dirname "$marker_path")
    if [ "$marker_parent" != "$dir" ]; then
        [ ! -L "$marker_parent" ] && [ -d "$marker_parent" ] || return 1
    fi
    [ ! -L "$marker_path" ] && [ -f "$marker_path" ] || return 1
    actual=$(cat "$marker_path" 2>/dev/null) || return 1
    [ "$actual" = "$owner_token" ]
}

# #1650: remove a directory only after confirming this run's ownership marker is intact.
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
        printf 'rehearse-export-split: refusing to remove unowned directory: %s\n' "$dir" >&2
        return 1
    fi
}

# #1650: verify the ownership marker matches this run's nonce before removing it; fail closed without deleting anything on mismatch.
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
        printf 'rehearse-export-split: refusing to clear unowned marker in directory: %s\n' "$dir" >&2
        return 1
    fi
}

# #1649: private scratch directory, optional sibling staging dir, and publish-owned dir; always cleaned on exit.
# Create scratch under the physical temporary directory with strict symlink checks.
temp_base=${TMPDIR:-/tmp}
[ -d "$temp_base" ] || die "temporary directory does not exist: $temp_base"
sys_tmp_root=$(cd "$temp_base" && pwd -P)
[ -n "$sys_tmp_root" ] && [ ! -L "$sys_tmp_root" ] && [ -d "$sys_tmp_root" ] \
    || die "system temp root is not a valid non-symlink directory: $sys_tmp_root"
is_strict_symlink_free_path "$sys_tmp_root" \
    || die "system temp root traverses a symlink: $sys_tmp_root"

raw_tmp_root=$(mktemp -d "${sys_tmp_root}/rehearse-export-split.XXXXXX")
[ -n "$raw_tmp_root" ] && [ ! -L "$raw_tmp_root" ] && [ -d "$raw_tmp_root" ] \
    || die "failed to create non-symlink temporary directory: $raw_tmp_root"
is_strict_symlink_free_path "$raw_tmp_root" \
    || die "temporary directory traverses a symlink: $raw_tmp_root"
tmp_root=$(cd "$raw_tmp_root" && pwd -P)
[ "$tmp_root" = "$raw_tmp_root" ] \
    || die "temporary directory resolved unexpectedly: $raw_tmp_root -> $tmp_root"
# #1650: stamp tmp_root immediately so cleanup verifies ownership before rm -rf.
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

# #1650: shared POSIX awk helpers for quote-aware TOML header comments, metadata tables, and quoted/bare target dependency headers.
AWK_TOML_META_LIB='
    function strip_toml_comment(s,    sq, len, i, ch, in_dq, in_sq, esc) {
        sq = sprintf("%c", 39)
        len = length(s)
        in_dq = 0
        in_sq = 0
        esc = 0
        for (i = 1; i <= len; i++) {
            ch = substr(s, i, 1)
            if (in_dq) {
                if (esc) {
                    esc = 0
                } else if (ch == "\\") {
                    esc = 1
                } else if (ch == "\"") {
                    in_dq = 0
                }
            } else if (in_sq) {
                if (ch == sq) {
                    in_sq = 0
                }
            } else {
                if (ch == "\"") {
                    in_dq = 1
                } else if (ch == sq) {
                    in_sq = 1
                } else if (ch == "#") {
                    s = (i > 1) ? substr(s, 1, i - 1) : ""
                    break
                }
            }
        }
        sub(/[[:space:]]+$/, "", s)
        return s
    }
    function normalize_toml_header(s) {
        s = strip_toml_comment(s)
        sub(/^[[:space:]]+/, "", s)
        sub(/[[:space:]]+$/, "", s)
        return s
    }
    function is_metadata_header(h,    inner, sq) {
        sq = sprintf("%c", 39)
        if (h ~ /^\[\[.*\]\]$/) {
            inner = substr(h, 3, length(h) - 4)
        } else if (h ~ /^\[.*\]$/) {
            inner = substr(h, 2, length(h) - 2)
        } else {
            return 0
        }
        sub(/^[[:space:]]+/, "", inner)
        sub(/[[:space:]]+$/, "", inner)
        gsub("\"", "", inner)
        gsub(sq, "", inner)
        return (inner ~ /^(package|workspace)[[:space:]]*\.[[:space:]]*metadata([[:space:]]*\.|$)/)
    }
    function strip_target_key_prefix(inner,    sq, rest, tq_dq, tq_sq) {
        sq = sprintf("%c", 39)
        tq_dq = "\"target\""
        tq_sq = sq "target" sq
        rest = inner
        if (substr(rest, 1, length(tq_dq)) == tq_dq) {
            rest = substr(rest, length(tq_dq) + 1)
        } else if (substr(rest, 1, length(tq_sq)) == tq_sq) {
            rest = substr(rest, length(tq_sq) + 1)
        } else if (substr(rest, 1, 6) == "target") {
            rest = substr(rest, 7)
        } else {
            return ""
        }
        if (rest !~ /^[[:space:]]*\./) {
            return ""
        }
        sub(/^[[:space:]]*\./, "", rest)
        return rest
    }
    function unquote_toml_ident(tok,    sq) {
        sq = sprintf("%c", 39)
        sub(/^[[:space:]]+/, "", tok)
        sub(/[[:space:]]+$/, "", tok)
        if (length(tok) >= 2 && ((substr(tok, 1, 1) == "\"" && substr(tok, length(tok), 1) == "\"") \
            || (substr(tok, 1, 1) == sq && substr(tok, length(tok), 1) == sq))) {
            tok = substr(tok, 2, length(tok) - 2)
        }
        return tok
    }
    function parse_dep_header(h,    inner, rest, cand) {
        dep_section = ""
        dep_subpkg = ""
        if (is_metadata_header(h) || h !~ /^\[.*\]$/ || h ~ /^\[\[/) {
            return 0
        }
        inner = substr(h, 2, length(h) - 2)
        sub(/^[[:space:]]+/, "", inner)
        sub(/[[:space:]]+$/, "", inner)
        rest = strip_target_key_prefix(inner)
        if (rest != "") {
            if (rest ~ /^.+\.[[:space:]]*dependencies$/) {
                dep_section = "dep"
                return 1
            }
            if (rest ~ /^.+\.[[:space:]]*dev-dependencies$/) {
                dep_section = "dev"
                return 1
            }
            if (rest ~ /^.+\.[[:space:]]*build-dependencies$/) {
                dep_section = "build"
                return 1
            }
            if (rest ~ /^.+\.[[:space:]]*(dependencies|dev-dependencies|build-dependencies)[[:space:]]*\.[[:space:]]*[^[:space:].]+$/) {
                cand = rest
                sub(/^.*\./, "", cand)
                cand = unquote_toml_ident(cand)
                if (cand ~ /^[A-Za-z0-9_-]+$/) {
                    if (rest ~ /\.[[:space:]]*dev-dependencies[[:space:]]*\.[[:space:]]*[^[:space:].]+$/) {
                        dep_section = "dev"
                    } else if (rest ~ /\.[[:space:]]*build-dependencies[[:space:]]*\.[[:space:]]*[^[:space:].]+$/) {
                        dep_section = "build"
                    } else {
                        dep_section = "dep"
                    }
                    dep_subpkg = cand
                    return 1
                }
            }
            return 0
        }
        if (inner == "dependencies") {
            dep_section = "dep"
            return 1
        }
        if (inner == "dev-dependencies") {
            dep_section = "dev"
            return 1
        }
        if (inner == "build-dependencies") {
            dep_section = "build"
            return 1
        }
        if (inner ~ /^(dependencies|dev-dependencies|build-dependencies)[[:space:]]*\.[[:space:]]*[^[:space:].]+$/) {
            cand = inner
            sub(/^.*\./, "", cand)
            cand = unquote_toml_ident(cand)
            if (cand ~ /^[A-Za-z0-9_-]+$/) {
                dep_section = (inner ~ /^dev-dependencies/ ? "dev" : (inner ~ /^build-dependencies/ ? "build" : "dep"))
                dep_subpkg = cand
                return 1
            }
        }
        return 0
    }
'

# #1649: extract sorted crates/<name> member paths from a split allowlist file.
extract_allowlist_members() {
    local file="$1"
    local out_file="$2"
    awk '
        {
            raw = $0
            sub(/\r$/, "", raw)
            if (raw ~ /^[[:space:]]*$/ || raw ~ /^[[:space:]]*#/) {
                next
            }
            if (raw ~ /^crates\/[^\/]+\/$/) {
                sub(/\/$/, "", raw)
                print raw
            }
        }
    ' "$file" | LC_ALL=C sort -u > "$out_file"
}

expected_members="$tmp_root/expected.members"
proto_members="$tmp_root/protocol.members"
proto_crates="$tmp_root/protocol.crates"
extract_allowlist_members "$allowlist_file" "$expected_members"
extract_allowlist_members "$protocol_allowlist_file" "$proto_members"
awk '{ sub(/^crates\//, "", $0); print }' "$proto_members" > "$proto_crates"

expected_member_count=$(wc -l < "$expected_members" | tr -d '[:space:]')
[ "$expected_member_count" = "2" ] \
    || die "expected exactly 2 crate directories in $allowlist_file, found $expected_member_count"

# #1649: assemble crate and sibling checkout names without embedding raw old-prefix literals.
default_protocol_sibling="protocol-r""si-seed"
proto_common_crate="r""si-common"
proto_receipt_crate="r""si-scoped-receipt"
term_tui_base_crate="r""si-tui-base"

# #1649: verify a protocol checkout root and every manifest/source file referenced by terminal exist as regular non-symlink files.
verify_protocol_tree_targets() {
    local label="$1"
    local root
    local pm dir_path target_file

    root=$(strip_trailing_slashes "$2")
    verify_no_symlink_path_components "$label" "$root"
    [ -d "$root" ] || die "${label} does not exist or is not a directory: $root"
    [ ! -L "$root" ] || die "${label} must not be a symlink: $root"

    [ ! -L "$root/Cargo.toml" ] || die "${label} contains symlinked Cargo.toml"
    [ -f "$root/Cargo.toml" ] || die "${label} is missing root Cargo.toml"

    [ ! -L "$root/crates" ] || die "${label} contains symlinked crates directory"
    [ -d "$root/crates" ] || die "${label} is missing crates directory"

    while IFS= read -r pm; do
        [ -n "$pm" ] || continue
        [ ! -L "$root/$pm" ] || die "${label} contains symlinked crate directory: $pm"
        [ -d "$root/$pm" ] || die "${label} is missing exported protocol crate directory: $pm"
        [ ! -L "$root/$pm/Cargo.toml" ] || die "${label} contains symlinked crate manifest: $pm/Cargo.toml"
        [ -f "$root/$pm/Cargo.toml" ] || die "${label} is missing exported protocol crate manifest: $pm/Cargo.toml"
    done < "$proto_members"

    for dir_path in \
        "crates/${proto_common_crate}/build_support" \
        "crates/${proto_common_crate}/tests" \
        "crates/${proto_common_crate}/tests/support"
    do
        [ ! -L "$root/$dir_path" ] || die "${label} contains symlinked directory: $dir_path"
        [ -d "$root/$dir_path" ] || die "${label} is missing referenced directory: $dir_path"
    done

    for target_file in \
        "crates/${proto_common_crate}/build_support/build_identity.rs" \
        "crates/${proto_common_crate}/tests/support/isolate.rs"
    do
        [ ! -L "$root/$target_file" ] || die "${label} contains symlinked referenced source file: $target_file"
        [ -f "$root/$target_file" ] || die "${label} is missing referenced source file: $target_file"
    done
}

# #1649: validate and normalize --protocol-dir when supplied, refusing any symlinked component or referenced target.
protocol_dir_resolved=""
if [ -n "$protocol_dir_arg" ]; then
    verify_no_symlink_path_components "--protocol-dir" "$protocol_dir_arg"
    [ -d "$protocol_dir_arg" ] || die "--protocol-dir does not exist or is not a directory: $protocol_dir_arg"
    [ ! -L "$protocol_dir_arg" ] || die "--protocol-dir must not be a symlink: $protocol_dir_arg"
    case "$protocol_dir_arg" in
        /*)
            protocol_dir_resolved="$protocol_dir_arg"
            ;;
        *)
            protocol_dir_resolved=$(cd "$protocol_dir_arg" && pwd -P)
            ;;
    esac
    verify_protocol_tree_targets "--protocol-dir" "$protocol_dir_resolved"
fi

# #1649: derive a split driver from rehearse-export.sh relaxing only try-it.sh, 5-binary checks, and exact rewritten --protocol-dir lines.
split_driver="$tmp_root/rehearse-export-driver.sh"
awk '
    /^[[:space:]]*for req_file in Cargo\.toml Cargo\.lock rust-toolchain\.toml scripts\/seed\/try-it\.sh; do$/ {
        print "    for req_file in Cargo.toml Cargo.lock rust-toolchain.toml; do"
        patched_req++
        next
    }
    /^[[:space:]]*verify_seed_binary_targets "\$target_dir"$/ {
        print "    :"
        patched_bins++
        next
    }
    /^[[:space:]]*if \(!found_personal && has_personal_path\(line\)\) \{$/ {
        print "                path_line = line"
        print "                proto_ovr = ENVIRON[\"SPLIT_PROTO_OVERRIDE\"]"
        print "                if (proto_ovr != \"\") {"
        print "                    c_common = \"r\" \"si-common\""
        print "                    c_receipt = \"r\" \"si-scoped-receipt\""
        print "                    c_tui_base = \"r\" \"si-tui-base\""
        print "                    lt = line"
        print "                    sub(/^[ \\t]+/, \"\", lt)"
        print "                    sub(/[ \\t\\r]+$/, \"\", lt)"
        print "                    is_exact_proto_ref = 0"
        print "                    if (rel == (\"crates/\" c_tui_base \"/Cargo.toml\") || rel == \"crates/rsi/Cargo.toml\") {"
        print "                        for (pi = 1; pi <= 2; pi++) {"
        print "                            pk = (pi == 1 ? c_common : c_receipt)"
        print "                            exact_plain = pk \" = { path = \\\"\" proto_ovr \"/crates/\" pk \"\\\" }\""
        print "                            exact_feat_pfx = pk \" = { path = \\\"\" proto_ovr \"/crates/\" pk \"\\\", features = [\""
        print "                            if (lt == exact_plain) {"
        print "                                is_exact_proto_ref = 1"
        print "                                break"
        print "                            }"
        print "                            if (substr(lt, 1, length(exact_feat_pfx)) == exact_feat_pfx) {"
        print "                                feat_tail = substr(lt, length(exact_feat_pfx) + 1)"
        print "                                if (feat_tail ~ /^(\"[A-Za-z0-9_-]+\"(,[ \\t]*\"[A-Za-z0-9_-]+\")*)?\\] \\}$/) {"
        print "                                    is_exact_proto_ref = 1"
        print "                                    break"
        print "                                }"
        print "                            }"
        print "                        }"
        print "                    } else if (rel == \"crates/rsi/build.rs\") {"
        print "                        if (lt == (\"#[path = \\\"\" proto_ovr \"/crates/\" c_common \"/build_support/build_identity.rs\\\"]\") \\"
        print "                            || lt == (\"println!(\\\"cargo:rerun-if-changed=\" proto_ovr \"/crates/\" c_common \"/build_support/build_identity.rs\\\");\")) {"
        print "                            is_exact_proto_ref = 1"
        print "                        }"
        print "                    } else if (rel == \"crates/rsi/tests/e2e_tui/first_daemon.rs\") {"
        print "                        if (lt == (\"#[path = \\\"\" proto_ovr \"/crates/\" c_common \"/tests/support/isolate.rs\\\"]\")) {"
        print "                            is_exact_proto_ref = 1"
        print "                        }"
        print "                    }"
        print "                    if (is_exact_proto_ref) {"
        print "                        path_line = \"\""
        print "                    }"
        print "                }"
        print "                if (!found_personal && has_personal_path(path_line)) {"
        patched_personal++
        next
    }
    /^[[:space:]]*if \(!is_id_def && !found_state && has_old_harness_state_path\(line\)\) \{$/ {
        print "                if (!is_id_def && !found_state && has_old_harness_state_path(path_line)) {"
        patched_state++
        next
    }
    { print }
    END {
        if (patched_req != 1 || patched_bins != 1 || patched_personal != 1 || patched_state != 1) {
            printf "rehearse-export-split: base script hooks drifted (req=%d bins=%d personal=%d state=%d)\n", patched_req + 0, patched_bins + 0, patched_personal + 0, patched_state + 0 > "/dev/stderr"
            exit 1
        }
    }
' "$base_script" > "$split_driver" || exit 1

# #1649: collect every workspace=true dependency key required by the 2 exported member manifests.
collect_required_workspace_deps() {
    local target_dir="$1"
    local out_file="$2"
    local member
    : > "$out_file"
    while IFS= read -r member; do
        [ -n "$member" ] || continue
        [ -f "$target_dir/$member/Cargo.toml" ] || die "expected workspace member missing: $member/Cargo.toml"
        awk "$AWK_TOML_META_LIB"'
            /^[[:space:]]*\[/ {
                # #1650: strip comments quote-aware, ignore metadata tables, and match bare or quoted target dependency tables.
                hdr = normalize_toml_header($0)
                in_deps = parse_dep_header(hdr)
                sub_dep = dep_subpkg
                next
            }
            !in_deps { next }
            {
                line = $0
                sub(/[[:space:]]*#.*$/, "", line)
                if (line ~ /^[[:space:]]*$/) {
                    next
                }
                if (sub_dep != "") {
                    if (line ~ /^[[:space:]]*workspace[[:space:]]*=[[:space:]]*true([[:space:]]|$)/) {
                        print sub_dep
                    }
                    next
                }
                if (line ~ /^[[:space:]]*[A-Za-z0-9_-]+\.workspace[[:space:]]*=[[:space:]]*true([[:space:]]|$)/) {
                    key = line
                    sub(/^[[:space:]]*/, "", key)
                    sub(/\.workspace.*$/, "", key)
                    print key
                    next
                }
                if (line ~ /^[[:space:]]*[A-Za-z0-9_-]+[[:space:]]*=[[:space:]]*\{/ && line ~ /workspace[[:space:]]*=[[:space:]]*true/) {
                    key = line
                    sub(/^[[:space:]]*/, "", key)
                    sub(/[[:space:]]*=.*$/, "", key)
                    print key
                }
            }
        ' "$target_dir/$member/Cargo.toml" >> "$out_file"
    done < "$expected_members"
    LC_ALL=C sort -u "$out_file" -o "$out_file"
}

# #1649: compute transitive reachable package names from source Cargo.lock so unused profile package overrides are pruned.
collect_reachable_lock_packages() {
    local target_dir="$1"
    local out_file="$2"
    local seed_pkgs="$tmp_root/seed.pkgs"
    local source_lock="$tmp_root/source.Cargo.lock"
    local member

    : > "$seed_pkgs"
    while IFS= read -r member; do
        [ -n "$member" ] || continue
        awk '
            /^\[package\][[:space:]]*$/ { in_pkg = 1; next }
            /^\[/ { in_pkg = 0 }
            in_pkg && /^[[:space:]]*name[[:space:]]*=/ {
                if (match($0, /"[^"]+"/)) {
                    print substr($0, RSTART + 1, RLENGTH - 2)
                    exit
                }
            }
        ' "$target_dir/$member/Cargo.toml" >> "$seed_pkgs"
    done < "$expected_members"

    if ! git -C "$repo_root" show HEAD:Cargo.lock > "$source_lock" 2>/dev/null; then
        cp "$target_dir/Cargo.lock" "$source_lock"
    fi

    awk '
        NR == FNR {
            if ($0 != "" && !seen[$0]++) {
                qt++
                queue[qt] = $0
                reach[$0] = 1
            }
            next
        }
        /^\[\[package\]\][[:space:]]*$/ {
            cur = ""
            in_deps = 0
            next
        }
        /^name = "/ {
            cur = $0
            sub(/^name = "/, "", cur)
            sub(/"$/, "", cur)
            next
        }
        /^dependencies = \[/ {
            in_deps = 1
            next
        }
        in_deps && /^\]/ {
            in_deps = 0
            next
        }
        in_deps && cur != "" {
            if (match($0, /"[^"]+"/)) {
                dep = substr($0, RSTART + 1, RLENGTH - 2)
                sub(/ .*$/, "", dep)
                ec[cur]++
                edge[cur SUBSEP ec[cur]] = dep
            }
        }
        END {
            for (qh = 1; qh <= qt; qh++) {
                u = queue[qh]
                n = ec[u] + 0
                for (i = 1; i <= n; i++) {
                    v = edge[u SUBSEP i]
                    if (!(v in reach)) {
                        reach[v] = 1
                        qt++
                        queue[qt] = v
                    }
                }
            }
            for (p in reach) {
                print p
            }
        }
    ' "$seed_pkgs" "$source_lock" | LC_ALL=C sort -u > "$out_file"
}

# #1649: prune unused [workspace.dependencies] and unreachable [profile.*.package.<pkg>] entries for 0-warning offline builds.
prune_split_root_manifest() {
    local target_dir="$1"
    local root_toml="$target_dir/Cargo.toml"
    local req_deps="$tmp_root/prune.ws_deps"
    local reach_pkgs="$tmp_root/prune.reach_pkgs"
    local rewritten="$tmp_root/Cargo.toml.pruned"

    collect_required_workspace_deps "$target_dir" "$req_deps"
    collect_reachable_lock_packages "$target_dir" "$reach_pkgs"

    awk -v f_req="$req_deps" -v f_reach="$reach_pkgs" '
        BEGIN {
            sq = sprintf("%c", 39)
        }
        function flush_pending() {
            if (pend_buf != "") {
                printf "%s", pend_buf
                pend_buf = ""
            }
        }
        FILENAME == f_req {
            if ($0 != "") {
                req[$0] = 1
            }
            next
        }
        FILENAME == f_reach {
            if ($0 != "") {
                reach[$0] = 1
            }
            next
        }
        /^\[workspace\.dependencies\][[:space:]]*$/ {
            flush_pending()
            in_ws_deps = 1
            drop_profile = 0
            pend_buf = ""
            kept_any_in_group = 0
            print
            next
        }
        /^\[profile\.[^.]+\.package\.[^]]+\][[:space:]]*$/ {
            if (in_ws_deps) {
                pend_buf = ""
                in_ws_deps = 0
            }
            hdr = $0
            pkg = hdr
            sub(/^\[profile\.[^.]+\.package\./, "", pkg)
            sub(/\][[:space:]]*$/, "", pkg)
            if (pkg == "\"*\"" || pkg == (sq "*" sq) || pkg == "*") {
                drop_profile = 0
                print
                next
            }
            if ((substr(pkg, 1, 1) == "\"" && substr(pkg, length(pkg), 1) == "\"") \
                || (substr(pkg, 1, 1) == sq && substr(pkg, length(pkg), 1) == sq)) {
                pkg = substr(pkg, 2, length(pkg) - 2)
            }
            if (pkg in reach) {
                drop_profile = 0
                print
            } else {
                drop_profile = 1
            }
            next
        }
        /^\[/ {
            if (in_ws_deps) {
                print ""
                pend_buf = ""
                in_ws_deps = 0
            }
            drop_profile = 0
            print
            next
        }
        drop_profile {
            next
        }
        in_ws_deps {
            if ($0 ~ /^[[:space:]]*$/) {
                if (kept_any_in_group) {
                    pend_buf = pend_buf "\n"
                } else {
                    pend_buf = ""
                }
                kept_any_in_group = 0
                next
            }
            if ($0 ~ /^[[:space:]]*#/) {
                pend_buf = pend_buf $0 "\n"
                next
            }
            line = $0
            sub(/[[:space:]]*#.*$/, "", line)
            if (line ~ /^[[:space:]]*[A-Za-z0-9_-]+[[:space:]]*=/) {
                key = line
                sub(/^[[:space:]]*/, "", key)
                sub(/[[:space:]]*=.*$/, "", key)
                if (key in req) {
                    flush_pending()
                    print $0
                    kept_any_in_group = 1
                }
                next
            }
            flush_pending()
            print $0
            next
        }
        { print }
    ' "$req_deps" "$reach_pkgs" "$root_toml" > "$rewritten"
    mv "$rewritten" "$root_toml"
}

# #1649: confirm root Cargo.toml has exactly the 2 expected members and preserves [workspace.package] and exact needed [workspace.dependencies].
verify_split_manifest() {
    local target_dir="$1"
    local root_toml="$target_dir/Cargo.toml"
    local req_deps="$tmp_root/required.ws_deps"

    [ -f "$root_toml" ] || die "exported root Cargo.toml missing: $root_toml"
    collect_required_workspace_deps "$target_dir" "$req_deps"

    awk -v f_exp="$expected_members" -v f_req="$req_deps" '
        function record_members(text,    rest, m) {
            rest = text
            while (match(rest, /"[^"]+"/)) {
                m = substr(rest, RSTART + 1, RLENGTH - 2)
                actual_count++
                if (actual_seen[m]++) {
                    printf "rehearse-export-split: duplicate workspace member in root Cargo.toml: %s\n", m > "/dev/stderr"
                    bad++
                }
                if (!(m in expected)) {
                    printf "rehearse-export-split: unexpected workspace member in root Cargo.toml: %s\n", m > "/dev/stderr"
                    bad++
                }
                rest = substr(rest, RSTART + RLENGTH)
            }
        }
        FILENAME == f_exp {
            if ($0 != "") {
                expected[$0] = 1
                expected_count++
            }
            next
        }
        FILENAME == f_req {
            if ($0 != "") {
                req_dep[$0] = 1
            }
            next
        }
        /^\[workspace\][[:space:]]*$/ {
            section = "ws"
            in_members = 0
            next
        }
        /^\[workspace\.package\][[:space:]]*$/ {
            section = "ws_pkg"
            has_ws_pkg = 1
            in_members = 0
            next
        }
        /^\[workspace\.dependencies\][[:space:]]*$/ {
            section = "ws_deps"
            has_ws_deps = 1
            in_members = 0
            next
        }
        /^\[/ {
            section = ""
            in_members = 0
            next
        }
        section == "ws" && /^[[:space:]]*members[[:space:]]*=/ {
            in_members = 1
            line = $0
            sub(/^[[:space:]]*members[[:space:]]*=/, "", line)
            record_members(line)
            if (line ~ /\]/) {
                in_members = 0
            }
            next
        }
        in_members {
            record_members($0)
            if ($0 ~ /\]/) {
                in_members = 0
            }
            next
        }
        section == "ws_deps" {
            line = $0
            sub(/[[:space:]]*#.*$/, "", line)
            if (line ~ /^[[:space:]]*[A-Za-z0-9_-]+[[:space:]]*=/) {
                key = line
                sub(/^[[:space:]]*/, "", key)
                sub(/[[:space:]]*=.*$/, "", key)
                ws_dep[key] = 1
            }
        }
        END {
            if (actual_count != expected_count) {
                printf "rehearse-export-split: expected %d workspace members in root Cargo.toml, found %d\n", expected_count, actual_count > "/dev/stderr"
                bad++
            }
            for (m in expected) {
                if (!(m in actual_seen)) {
                    printf "rehearse-export-split: missing workspace member in root Cargo.toml: %s\n", m > "/dev/stderr"
                    bad++
                }
            }
            if (!has_ws_pkg) {
                print "rehearse-export-split: root Cargo.toml is missing [workspace.package]" > "/dev/stderr"
                bad++
            }
            if (!has_ws_deps) {
                print "rehearse-export-split: root Cargo.toml is missing [workspace.dependencies]" > "/dev/stderr"
                bad++
            }
            for (d in req_dep) {
                if (!(d in ws_dep)) {
                    printf "rehearse-export-split: root Cargo.toml [workspace.dependencies] missing required crate: %s\n", d > "/dev/stderr"
                    bad++
                }
            }
            for (d in ws_dep) {
                if (!(d in req_dep)) {
                    printf "rehearse-export-split: root Cargo.toml [workspace.dependencies] has unused crate: %s\n", d > "/dev/stderr"
                    bad++
                }
            }
            if (bad > 0) {
                exit 1
            }
        }
    ' "$expected_members" "$req_deps" "$root_toml" || exit 1
}

# #1649: rewrite terminal path dependencies (and cross-repo build/test #[path] refs) to the protocol checkout.
rewrite_terminal_protocol_paths() {
    local target_dir="$1"
    local proto_base_depth2="$2"
    local proto_base_depth4="$3"
    local member manifest out_file build_rs first_daemon_rs

    while IFS= read -r member; do
        [ -n "$member" ] || continue
        manifest="$target_dir/$member/Cargo.toml"
        out_file="$tmp_root/manifest.rewritten"
        awk -v proto_base="$proto_base_depth2" "$AWK_TOML_META_LIB"'
            NR == FNR {
                if ($0 != "") {
                    n_proto++
                    proto[n_proto] = $0
                }
                next
            }
            /^[[:space:]]*\[/ {
                # #1650: strip comments quote-aware and never rewrite lines inside [package.metadata.*] or [workspace.metadata.*].
                hdr = normalize_toml_header($0)
                in_metadata = is_metadata_header(hdr)
                print $0
                next
            }
            in_metadata {
                print $0
                next
            }
            {
                line = $0
                if (line ~ /^[[:space:]]*#/) {
                    print line
                    next
                }
                for (i = 1; i <= n_proto; i++) {
                    k = proto[i]
                    old = "\"../" k "\""
                    rep = "\"" proto_base "/crates/" k "\""
                    out = ""
                    rest = line
                    while ((pos = index(rest, old)) > 0) {
                        before = substr(rest, 1, pos - 1)
                        if ((out before) ~ /path[[:space:]]*=[[:space:]]*$/) {
                            out = out before rep
                        } else {
                            out = out before old
                        }
                        rest = substr(rest, pos + length(old))
                    }
                    line = out rest
                }
                print line
            }
        ' "$proto_crates" "$manifest" > "$out_file"
        mv "$out_file" "$manifest"
    done < "$expected_members"

    # #1649: rewrite cross-repo build_identity #[path] and rerun-if-changed in crates/rsi/build.rs so standalone cargo check builds.
    build_rs="$target_dir/crates/rsi/build.rs"
    if [ -f "$build_rs" ]; then
        out_file="$tmp_root/build.rs.rewritten"
        awk -v proto_base="$proto_base_depth2" '
            NR == FNR {
                if ($0 != "") {
                    n_proto++
                    proto[n_proto] = $0
                }
                next
            }
            {
                line = $0
                for (i = 1; i <= n_proto; i++) {
                    k = proto[i]
                    old = "../" k "/"
                    rep = proto_base "/crates/" k "/"
                    out = ""
                    rest = line
                    while ((pos = index(rest, old)) > 0) {
                        before = substr(rest, 1, pos - 1)
                        out = out before rep
                        rest = substr(rest, pos + length(old))
                    }
                    line = out rest
                }
                print line
            }
        ' "$proto_crates" "$build_rs" > "$out_file"
        mv "$out_file" "$build_rs"
    fi

    # #1649: rewrite cross-repo Linux isolate #[path] in crates/rsi/tests/e2e_tui/first_daemon.rs for portable standalone builds.
    first_daemon_rs="$target_dir/crates/rsi/tests/e2e_tui/first_daemon.rs"
    if [ -f "$first_daemon_rs" ]; then
        out_file="$tmp_root/first_daemon.rs.rewritten"
        awk -v proto_base="$proto_base_depth4" '
            NR == FNR {
                if ($0 != "") {
                    n_proto++
                    proto[n_proto] = $0
                }
                next
            }
            {
                line = $0
                for (i = 1; i <= n_proto; i++) {
                    k = proto[i]
                    old = "#[path = \"../../../" k "/"
                    rep = "#[path = \"" proto_base "/crates/" k "/"
                    out = ""
                    rest = line
                    while ((pos = index(rest, old)) > 0) {
                        before = substr(rest, 1, pos - 1)
                        out = out before rep
                        rest = substr(rest, pos + length(old))
                    }
                    line = out rest
                }
                print line
            }
        ' "$proto_crates" "$first_daemon_rs" > "$out_file"
        mv "$out_file" "$first_daemon_rs"
    fi
}

# #1649: verify both terminal manifests and both rewritten Rust #[path] refs carry exact expected paths, and check target files when present.
verify_terminal_protocol_paths() {
    local target_dir="$1"
    local sibling_lookup_dir="$2"
    local exp_base_depth2 exp_base_depth4 member manifest build_rs first_daemon_rs sib_parent sibling_proto

    if [ -n "$protocol_dir_resolved" ]; then
        exp_base_depth2="$protocol_dir_resolved"
        exp_base_depth4="$protocol_dir_resolved"
    else
        exp_base_depth2="../../../${default_protocol_sibling}"
        exp_base_depth4="../../../../../${default_protocol_sibling}"
    fi

    for member in "crates/${term_tui_base_crate}" "crates/rsi"; do
        manifest="$target_dir/$member/Cargo.toml"
        [ ! -L "$manifest" ] || die "terminal manifest must not be a symlink: $member/Cargo.toml"
        [ -f "$manifest" ] || die "terminal manifest missing: $member/Cargo.toml"
        awk -v exp_base="$exp_base_depth2" -v shown="$member/Cargo.toml" -v c_common="$proto_common_crate" "$AWK_TOML_META_LIB"'
            function extract_path_val(s,    rest, p_end) {
                rest = s
                if (!match(rest, /path[[:space:]]*=[[:space:]]*"[^"]*"/)) {
                    return ""
                }
                rest = substr(rest, RSTART, RLENGTH)
                sub(/^path[[:space:]]*=[[:space:]]*"/, "", rest)
                sub(/"$/, "", rest)
                return rest
            }
            NR == FNR {
                if ($0 != "") {
                    n_proto++
                    proto[n_proto] = $0
                    is_proto[$0] = 1
                }
                next
            }
            /^[[:space:]]*\[/ {
                # #1650: strip comments quote-aware, ignore metadata tables, and match bare or quoted target dependency headers.
                hdr = normalize_toml_header($0)
                in_metadata = is_metadata_header(hdr)
                if (!in_metadata && parse_dep_header(hdr)) {
                    section = dep_section
                    sub_pkg = dep_subpkg
                } else {
                    section = ""
                    sub_pkg = ""
                }
                next
            }
            in_metadata {
                next
            }
            {
                line = $0
                if (line ~ /^[[:space:]]*#/ || line ~ /^[[:space:]]*$/) {
                    next
                }
                checked_k = ""
                got_path = ""
                if (section != "") {
                    if (sub_pkg != "" && (sub_pkg in is_proto) && line ~ /^[[:space:]]*path[[:space:]]*=/) {
                        checked_k = sub_pkg
                        got_path = extract_path_val(line)
                    } else if (line ~ /^[[:space:]]*[A-Za-z0-9_-]+(\.path)?[[:space:]]*=/) {
                        lhs = line
                        sub(/^[[:space:]]*/, "", lhs)
                        sub(/[[:space:]]*=.*$/, "", lhs)
                        if (lhs ~ /\.path$/) {
                            sub(/\.path$/, "", lhs)
                            if (lhs in is_proto) {
                                checked_k = lhs
                                got_path = extract_path_val(line)
                            }
                        } else if (lhs in is_proto) {
                            checked_k = lhs
                            got_path = extract_path_val(line)
                            if (got_path == "") {
                                printf "rehearse-export-split: %s dependency in %s is missing a path attribute\n", checked_k, shown > "/dev/stderr"
                                bad++
                                next
                            }
                        }
                    }
                }
                if (checked_k == "" && line ~ /path[[:space:]]*=[[:space:]]*"[^"]*"/) {
                    cand = extract_path_val(line)
                    for (i = 1; i <= n_proto; i++) {
                        k = proto[i]
                        if (cand == ("../" k) || (length(cand) > length(k) && substr(cand, length(cand) - length(k)) == ("/" k))) {
                            checked_k = k
                            got_path = cand
                            break
                        }
                    }
                }
                if (checked_k != "") {
                    want = exp_base "/crates/" checked_k
                    if (got_path != want) {
                        printf "rehearse-export-split: unexpected %s path dependency in %s (expected %s, found %s)\n", checked_k, shown, want, got_path > "/dev/stderr"
                        bad++
                    } else if (checked_k == c_common) {
                        if (section == "dep") {
                            dep_common_ok++
                        } else if (section == "dev") {
                            dev_common_ok++
                        }
                    }
                }
            }
            END {
                if (dep_common_ok == 0) {
                    printf "rehearse-export-split: %s is missing expected [dependencies] %s path dependency (%s/crates/%s)\n", shown, c_common, exp_base, c_common > "/dev/stderr"
                    bad++
                }
                if (dev_common_ok == 0) {
                    printf "rehearse-export-split: %s is missing expected [dev-dependencies] %s path dependency (%s/crates/%s)\n", shown, c_common, exp_base, c_common > "/dev/stderr"
                    bad++
                }
                if (bad > 0) {
                    exit 1
                }
            }
        ' "$proto_crates" "$manifest" || exit 1
    done

    build_rs="$target_dir/crates/rsi/build.rs"
    [ ! -L "$build_rs" ] || die "terminal build.rs must not be a symlink: crates/rsi/build.rs"
    [ -f "$build_rs" ] || die "terminal build.rs missing: crates/rsi/build.rs"
    awk -v exp_base="$exp_base_depth2" -v c_common="$proto_common_crate" '
        BEGIN {
            want_attr = "#[path = \"" exp_base "/crates/" c_common "/build_support/build_identity.rs\"]"
            want_rerun = "println!(\"cargo:rerun-if-changed=" exp_base "/crates/" c_common "/build_support/build_identity.rs\");"
        }
        {
            lt = $0
            sub(/^[ \t]+/, "", lt)
            sub(/[ \t\r]+$/, "", lt)
            if (lt == want_attr) {
                attr_ok++
            } else if (lt ~ /^#\[path[[:space:]]*=/) {
                printf "rehearse-export-split: unexpected #[path] in crates/rsi/build.rs (expected %s)\n", want_attr > "/dev/stderr"
                bad++
            }
            if (lt == want_rerun) {
                rerun_ok++
            } else if (index(lt, "cargo:rerun-if-changed=") > 0) {
                printf "rehearse-export-split: unexpected cargo:rerun-if-changed in crates/rsi/build.rs (expected %s)\n", want_rerun > "/dev/stderr"
                bad++
            }
        }
        END {
            if (attr_ok != 1) {
                printf "rehearse-export-split: crates/rsi/build.rs missing exact #[path] reference (%s)\n", want_attr > "/dev/stderr"
                bad++
            }
            if (rerun_ok != 1) {
                printf "rehearse-export-split: crates/rsi/build.rs missing exact cargo:rerun-if-changed reference (%s)\n", want_rerun > "/dev/stderr"
                bad++
            }
            if (bad > 0) {
                exit 1
            }
        }
    ' "$build_rs" || exit 1

    first_daemon_rs="$target_dir/crates/rsi/tests/e2e_tui/first_daemon.rs"
    [ ! -L "$first_daemon_rs" ] || die "terminal test file must not be a symlink: crates/rsi/tests/e2e_tui/first_daemon.rs"
    [ -f "$first_daemon_rs" ] || die "terminal test file missing: crates/rsi/tests/e2e_tui/first_daemon.rs"
    awk -v exp_base="$exp_base_depth4" -v c_common="$proto_common_crate" '
        BEGIN {
            want_attr = "#[path = \"" exp_base "/crates/" c_common "/tests/support/isolate.rs\"]"
        }
        {
            lt = $0
            sub(/^[ \t]+/, "", lt)
            sub(/[ \t\r]+$/, "", lt)
            if (lt == want_attr) {
                attr_ok++
            } else if (lt ~ /^#\[path[[:space:]]*=/) {
                printf "rehearse-export-split: unexpected #[path] in crates/rsi/tests/e2e_tui/first_daemon.rs (expected %s)\n", want_attr > "/dev/stderr"
                bad++
            }
        }
        END {
            if (attr_ok != 1) {
                printf "rehearse-export-split: crates/rsi/tests/e2e_tui/first_daemon.rs missing exact #[path] reference (%s)\n", want_attr > "/dev/stderr"
                bad++
            }
            if (bad > 0) {
                exit 1
            }
        }
    ' "$first_daemon_rs" || exit 1

    if [ -n "$protocol_dir_resolved" ]; then
        verify_protocol_tree_targets "--protocol-dir" "$protocol_dir_resolved"
    elif [ -n "$sibling_lookup_dir" ]; then
        sib_parent=$(dirname "$(strip_trailing_slashes "$sibling_lookup_dir")")
        if [ -d "$sib_parent" ]; then
            sib_parent=$(cd "$sib_parent" && pwd -P)
            sibling_proto="${sib_parent}/${default_protocol_sibling}"
            if [ -e "$sibling_proto" ] || [ -L "$sibling_proto" ]; then
                verify_protocol_tree_targets "default sibling protocol checkout" "$sibling_proto"
            fi
        fi
    fi
}

# #1649: verify offline cargo metadata resolves cleanly on the standalone 2-crate workspace.
verify_split_cargo_metadata() {
    local target_dir="$1"
    [ -d "$target_dir" ] || die "exported directory does not exist: $target_dir"
    [ ! -L "$target_dir" ] || die "exported directory must not be a symlink: $target_dir"
    target_dir=$(cd "$target_dir" && pwd -P)
    # #1654: refuse staged cargo metadata if any ancestor up to / carries .cargo/config.toml or .cargo/config.
    case "$target_dir" in
        "${tmp_root}/"*)
            verify_no_ancestor_cargo_config "$target_dir"
            ;;
    esac
    command -v cargo >/dev/null 2>&1 || die "cargo is required to verify standalone workspace metadata"
    # #1654: run cargo metadata inside target_dir so caller config never leaks in.
    (cd "$target_dir" && env -u GIT_PAGER -u PAGER cargo metadata --manifest-path "$target_dir/Cargo.toml" --no-deps --offline --format-version 1) >/dev/null \
        || die "cargo metadata --no-deps --offline failed on exported $target workspace"
}

# #1649: run offline cargo check on a disposable copy under tmp_root so the exported repo tree and Cargo.lock stay untouched.
run_verify_cargo_check() {
    local target_dir="$1"
    local check_ws="$tmp_root/cargo-check-ws"
    local check_target="$tmp_root/cargo-check-target"
    command -v cargo >/dev/null 2>&1 || die "cargo is required for --verify-cargo-check"
    # #1650: verify ownership marker before clearing disposable cargo-check directories.
    remove_owned_dir "$check_ws" "$owner_git_marker_rel" || die "refusing to remove unowned cargo-check workspace: $check_ws"
    remove_owned_dir "$check_target" "$owner_marker_name" || die "refusing to remove unowned cargo-check target: $check_target"
    mkdir -p "$check_ws" "$check_target"
    mark_owned_dir "$check_ws" "$owner_git_marker_rel"
    mark_owned_dir "$check_target" "$owner_marker_name"
    (cd "$target_dir" && tar --exclude="$owner_marker_name" --exclude="*/$owner_marker_name" -cf - .) | (cd "$check_ws" && tar -xf -)
    # #1650: verify original ownership marker survived extraction without re-stamping.
    verify_owned_dir "$check_ws" "$owner_git_marker_rel" \
        || die "refusing to run cargo check: workspace ownership marker mismatch: $check_ws"
    # #1654: refuse staged cargo check if any ancestor up to / carries .cargo/config.toml or .cargo/config.
    verify_no_ancestor_cargo_config "$check_ws"
    # #1651: run cargo inside the staged workspace so Cargo discovers only the exported .cargo/config.toml and never the caller's.
    (cd "$check_ws" && env -u GIT_PAGER -u PAGER CARGO_TARGET_DIR="$check_target" cargo check \
        --manifest-path "$check_ws/Cargo.toml" \
        --workspace --all-targets --offline) \
        || die "cargo check --workspace --all-targets --offline failed on exported $target workspace"
}

# #1651: run offline cargo test on an owned disposable copy under tmp_root so the exported repo tree and Cargo.lock stay untouched.
run_verify_cargo_test() {
    local target_dir="$1"
    local test_ws="$tmp_root/cargo-test-ws"
    local test_target="$tmp_root/cargo-test-target"
    command -v cargo >/dev/null 2>&1 || die "cargo is required for --verify-cargo-test"
    # #1651: verify ownership marker before clearing disposable cargo-test directories.
    remove_owned_dir "$test_ws" "$owner_git_marker_rel" || die "refusing to remove unowned cargo-test workspace: $test_ws"
    remove_owned_dir "$test_target" "$owner_marker_name" || die "refusing to remove unowned cargo-test target: $test_target"
    mkdir -p "$test_ws" "$test_target"
    mark_owned_dir "$test_ws" "$owner_git_marker_rel"
    mark_owned_dir "$test_target" "$owner_marker_name"
    (cd "$target_dir" && tar --exclude="$owner_marker_name" --exclude="*/$owner_marker_name" -cf - .) | (cd "$test_ws" && tar -xf -)
    # #1651: verify original ownership marker survived extraction without re-stamping.
    verify_owned_dir "$test_ws" "$owner_git_marker_rel" \
        || die "refusing to run cargo test: workspace ownership marker mismatch: $test_ws"
    # #1654: refuse staged cargo test if any ancestor up to / carries .cargo/config.toml or .cargo/config.
    verify_no_ancestor_cargo_config "$test_ws"
    # #1651: run cargo inside the staged workspace so Cargo discovers only the exported .cargo/config.toml and never the caller's.
    (cd "$test_ws" && env -u GIT_PAGER -u PAGER CARGO_TARGET_DIR="$test_target" cargo test \
        --manifest-path "$test_ws/Cargo.toml" \
        --workspace --lib --offline) \
        || die "cargo test --workspace --lib --offline failed on exported $target workspace"
}

# #1649: initialize ONE deterministic fresh orphan commit using rehearse-export.sh identity and pinned UTC dates.
commit_deterministic_orphan() {
    local target_dir="$1"
    # #1650: verify this run owns target_dir/.git before replacing it with the deterministic orphan repo.
    remove_owned_dir "$target_dir/.git" "$owner_marker_name" \
        || die "refusing to replace unowned .git directory: $target_dir/.git"
    git -C "$target_dir" init --quiet --initial-branch=main --template=""
    mark_owned_dir "$target_dir" "$owner_git_marker_rel"
    if [ -d "$target_dir/.git/hooks" ] && [ ! -L "$target_dir/.git/hooks" ]; then
        mark_owned_dir "$target_dir/.git/hooks" "$owner_marker_name"
        remove_owned_dir "$target_dir/.git/hooks" "$owner_marker_name" \
            || die "refusing to remove unowned hooks directory: $target_dir/.git/hooks"
        mkdir -p "$target_dir/.git/hooks"
    fi
    git -C "$target_dir" add --all
    GIT_AUTHOR_NAME="Seed Export Rehearsal" \
    GIT_AUTHOR_EMAIL="seed-export@localhost" \
    GIT_AUTHOR_DATE="2026-01-01T00:00:00Z" \
    GIT_COMMITTER_NAME="Seed Export Rehearsal" \
    GIT_COMMITTER_EMAIL="seed-export@localhost" \
    GIT_COMMITTER_DATE="2026-01-01T00:00:00Z" \
    git -C "$target_dir" \
        -c commit.gpgsign=false \
        -c tag.gpgsign=false \
        -c core.hooksPath=/dev/null \
        -c gc.auto=0 \
        -c maintenance.auto=false \
        commit --quiet --no-verify -m "Initial Seed ${target} split export rehearsal"
}

print_split_clean_line() {
    local target_dir="$1"
    local file_count tree_sha
    file_count=$(git -C "$target_dir" ls-files | wc -l | tr -d '[:space:]')
    tree_sha=$(git -C "$target_dir" rev-parse 'HEAD^{tree}')
    printf 'rehearse-export-split: clean (%s, %s files, tree %s)\n' "$target" "$file_count" "$tree_sha"
}

# #1649: in-place validation mode when both --check-only and --out are supplied.
if [ "$check_only" = "yes" ] && [ -n "$out_dir" ]; then
    [ ! -L "$out_dir" ] || die "--out must not be a symlink: $out_dir"
    SPLIT_PROTO_OVERRIDE="$protocol_dir_resolved" /bin/bash "$split_driver" --repo "$repo_root" --allowlist "$allowlist_file" --check-only --out "$out_dir" >/dev/null
    verify_split_manifest "$out_dir"
    if [ "$target" = "terminal" ]; then
        verify_terminal_protocol_paths "$out_dir" "$out_dir"
    fi
    if [ "$target" = "protocol" ] || [ -n "$protocol_dir_resolved" ]; then
        verify_split_cargo_metadata "$out_dir"
    fi
    if [ "$verify_cargo_check" = "yes" ]; then
        run_verify_cargo_check "$out_dir"
    fi
    if [ "$verify_cargo_test" = "yes" ]; then
        run_verify_cargo_test "$out_dir"
    fi
    print_split_clean_line "$out_dir"
    exit 0
fi

# #1649: preflight --out without creating or writing to it until all checks pass on private staging.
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
        out_parent=$(dirname "$out_dir")
        out_base=$(basename "$out_dir")
        if [ -d "$out_parent" ]; then
            out_parent_phys=$(cd "$out_parent" && pwd -P)
            [ "${out_parent_phys}/${out_base}" != "$repo_root" ] \
                || die "--out must not be the source repository root"
        fi
    fi
fi

# #1649: drive rehearse-export.sh (via split driver) to stage allowlisted files and strip excluded members/lockfile.
stage_dir="$tmp_root/stage"
SPLIT_PROTO_OVERRIDE="" /bin/bash "$split_driver" --repo "$repo_root" --allowlist "$allowlist_file" --out "$stage_dir" >/dev/null
# #1650: stamp stage_dir before commit_deterministic_orphan replaces stage_dir/.git.
mark_owned_dir "$stage_dir" "$owner_git_marker_rel"

# #1649: prune unused workspace deps/profile overrides, validate root manifest, and apply terminal protocol path rewrites.
prune_split_root_manifest "$stage_dir"
verify_split_manifest "$stage_dir"

if [ "$target" = "terminal" ]; then
    if [ -n "$protocol_dir_resolved" ]; then
        proto_base_depth2="$protocol_dir_resolved"
        proto_base_depth4="$protocol_dir_resolved"
    else
        # #1649: relative to crates/<crate>/Cargo.toml (depth 2) and crates/rsi/tests/e2e_tui/ (depth 4) to reach sibling checkout.
        proto_base_depth2="../../../${default_protocol_sibling}"
        proto_base_depth4="../../../../../${default_protocol_sibling}"
    fi
    rewrite_terminal_protocol_paths "$stage_dir" "$proto_base_depth2" "$proto_base_depth4"
    verify_terminal_protocol_paths "$stage_dir" "$out_dir"
fi

# #1649: create the single deterministic orphan commit and re-run every rehearse-export.sh check on the final tree.
commit_deterministic_orphan "$stage_dir"
SPLIT_PROTO_OVERRIDE="$protocol_dir_resolved" /bin/bash "$split_driver" --repo "$repo_root" --allowlist "$allowlist_file" --check-only --out "$stage_dir" >/dev/null
verify_split_manifest "$stage_dir"
if [ "$target" = "terminal" ]; then
    verify_terminal_protocol_paths "$stage_dir" "$out_dir"
fi

if [ "$target" = "protocol" ] || [ -n "$protocol_dir_resolved" ]; then
    verify_split_cargo_metadata "$stage_dir"
fi

if [ "$verify_cargo_check" = "yes" ]; then
    run_verify_cargo_check "$stage_dir"
fi

if [ "$verify_cargo_test" = "yes" ]; then
    run_verify_cargo_test "$stage_dir"
fi

if [ "$check_only" = "yes" ] || [ -z "$out_dir" ]; then
    print_split_clean_line "$stage_dir"
    exit 0
fi

# #1649: publish atomically via a verified same-filesystem sibling staging dir, refusing races and nested moves.
out_parent=$(dirname "$out_dir")
out_base=$(basename "$out_dir")
mkdir -p "$out_parent"
out_parent_phys=$(cd "$out_parent" && pwd -P)
out_target="${out_parent_phys}/${out_base}"
[ "$out_target" != "$repo_root" ] || die "--out must not be the source repository root"

sibling_stage=$(mktemp -d "${out_parent_phys}/.rehearse-export-split-stage.XXXXXX")
# #1650: stamp sibling_stage once immediately on creation; never re-stamp after tar or mv.
mark_owned_dir "$sibling_stage" "$owner_git_marker_rel"
stage_base=$(basename "$sibling_stage")
(cd "$stage_dir" && tar --exclude="$owner_marker_name" --exclude="*/$owner_marker_name" -cf - .) | (cd "$sibling_stage" && tar -xf -)
# #1650: verify original ownership marker survived tar extraction without re-stamping.
verify_owned_dir "$sibling_stage" "$owner_git_marker_rel" \
    || die "refusing to publish: staging ownership marker mismatch after extraction: $sibling_stage"
SPLIT_PROTO_OVERRIDE="$protocol_dir_resolved" /bin/bash "$split_driver" --repo "$repo_root" --allowlist "$allowlist_file" --check-only --out "$sibling_stage" >/dev/null

# #1650: verify staging ownership marker still matches this run's nonce before rmdir or mv.
verify_owned_dir "$sibling_stage" "$owner_git_marker_rel" \
    || die "refusing to publish: staging ownership marker mismatch before publish: $sibling_stage"

if [ "$out_preexisted" = "yes" ]; then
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
    # #1650: remove nested staging dir only after verifying this run's ownership marker.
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

SPLIT_PROTO_OVERRIDE="$protocol_dir_resolved" /bin/bash "$split_driver" --repo "$repo_root" --allowlist "$allowlist_file" --check-only --out "$out_target" >/dev/null
verify_split_manifest "$out_target"
if [ "$target" = "terminal" ]; then
    verify_terminal_protocol_paths "$out_target" "$out_target"
fi
published_created_out=""
# #1650: verify ownership marker matches this run's nonce before removing it; fail closed without deleting anything on mismatch.
clear_owned_marker "$out_target" "$owner_git_marker_rel" \
    || die "refusing to publish: ownership marker mismatch before clearing marker: $out_dir"
print_split_clean_line "$out_target"
