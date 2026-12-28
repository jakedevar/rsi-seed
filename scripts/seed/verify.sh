#!/bin/sh
set -efu
CDPATH='' cd "$(dirname "$0")/../.."
tier=''

usage() {
    echo "usage: $0 [--list] [--tier NAME]" >&2
    exit 2
}

list() {
    jq -ec --arg tier "$tier" '
        def cargo($command): ["cargo", $command, "--locked", "-p", .package]
            + (if .features == [] then [] else ["--features", (.features | join(","))] end);
        def argv:
            if .kind == "build" then cargo("build") + [.bins[] | "--bin", .]
            elif .kind == "check" then ["cargo", "check", "--locked", "--workspace", "--all-targets"]
            elif .kind == "lib" then cargo("test") + ["--lib"]
                + (if has("filters") then ["--"] + .filters else [] end)
            elif .kind == "registry" then cargo("test") + ["--lib", .filter, "--", "--exact"]
            elif .kind == "test" or .kind == "export" then
                cargo("test") + ["--no-fail-fast"] + [.targets[] | "--test", .]
            else error("unknown step kind: " + .kind) end;
        . as $plan
        # A tier names steps of the list, or holds narrower ones of its own.
        | (if $tier == "" then .steps
           else (.tiers[$tier] // error("unknown tier: " + $tier)) | map(
               if type != "string" then . else . as $name
                   | ([$plan.steps[] | select(.name == $name)][0]
                      // error("tier names no step: " + $name)) end)
           end)[]
        | . + {argv: argv}
    ' scripts/seed/verify.json
}

listing=''
while [ $# -gt 0 ]; do
    case $1 in
        --list) listing=1 ;;
        --tier)
            [ $# -ge 2 ] && [ -n "$2" ] || usage
            tier=$2
            shift
            ;;
        *) usage ;;
    esac
    shift
done
if [ -n "$listing" ]; then
    list
    exit
fi

steps=$(list)
failed=''
# Split only on newlines with globbing disabled. Never evaluate plan data as shell code.
IFS='
'
for step in $steps; do
    name=$(printf '%s\n' "$step" | jq -r .name)
    args=$(printf '%s\n' "$step" | jq -r '.argv[]')
    printf '\n==> %s\n' "$name"
    if ! $args; then
        failed="$failed
  $name"
    fi
done
if [ -n "$failed" ]; then
    printf '\nFailed steps:%s\n' "$failed" >&2
    exit 1
fi
