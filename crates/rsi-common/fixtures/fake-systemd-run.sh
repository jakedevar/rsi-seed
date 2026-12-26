#!/bin/sh
# #8721: a systemd-run stand-in. FAKE_SYSTEMD_VERSION (default 257) is the version it reports.
version=${FAKE_SYSTEMD_VERSION:-257}
if [ "${1:-}" = --version ]; then
    echo "systemd $version (fake)"
    exit 0
fi
[ -z "${FAKE_SYSTEMD_RUN_LOG:-}" ] || printf '%s\n' "$@" >"$FAKE_SYSTEMD_RUN_LOG"

fail() {
    echo "fake systemd-run: $*" >&2
    exit 1
}

set_unit_env() {
    case $1 in
    *=*)
        name=${1%%=*}
        value=${1#*=}
        ;;
    *)
        name=$1
        eval "value=\${$name-}"
        ;;
    esac
    case $name in
    '' | *[!A-Za-z0-9_]*) fail "invalid environment name in $1" ;;
    esac
    eval "UENV_$name=\$value"
    export "$name=$value"
}

expand_word() {
    rest=$1
    expanded=
    while [ -n "$rest" ]; do
        case $rest in
        '$$'*)
            expanded=$expanded'$'
            rest=${rest#??}
            ;;
        '${'*)
            tail=${rest#??}
            case $tail in
            *'}'*)
                name=${tail%%\}*}
                rest=${tail#*\}}
                case $name in
                '' | *[!A-Za-z0-9_]*) expanded=$expanded'${'$name'}' ;;
                *)
                    eval "value=\${UENV_$name-}"
                    expanded=$expanded$value
                    ;;
                esac
                ;;
            *)
                expanded=$expanded$rest
                rest=
                ;;
            esac
            ;;
        '$'[A-Za-z_]*)
            tail=${rest#?}
            name=
            while :; do
                case $tail in
                [A-Za-z0-9_]*)
                    name=$name${tail%"${tail#?}"}
                    tail=${tail#?}
                    ;;
                *) break ;;
                esac
            done
            rest=$tail
            eval "value=\${UENV_$name-}"
            expanded=$expanded$value
            ;;
        *)
            expanded=$expanded${rest%"${rest#?}"}
            rest=${rest#?}
            ;;
        esac
    done
}

scope=0
flag=0
while [ $# -gt 0 ]; do
    case $1 in
    --)
        shift
        break
        ;;
    --expand-environment=*)
        [ "$version" -ge 254 ] || fail "unrecognized option '$1'"
        flag=1
        ;;
    --scope) scope=1 ;;
    --setenv=*) set_unit_env "${1#--setenv=}" ;;
    -E)
        shift
        set_unit_env "$1"
        ;;
    esac
    shift
done
[ $# -gt 0 ] || fail "no command after --"

program=$1
shift
case $program in
*/*) [ -x "$program" ] || fail "Failed to find executable $program: No such file or directory" ;;
*) command -v "$program" >/dev/null 2>&1 || fail "Failed to find executable $program: No such file or directory" ;;
esac
if [ "$scope" = 0 ] && [ "$flag" = 0 ]; then
    count=$#
    while [ "$count" -gt 0 ]; do
        expand_word "$1"
        shift
        set -- "$@" "$expanded"
        count=$((count - 1))
    done
fi
if [ -n "${FAKE_SYSTEMD_RUN_PRINT0:-}" ]; then
    printf '%s\000' "$program" "$@"
    exit 0
fi
exec "$program" "$@"
