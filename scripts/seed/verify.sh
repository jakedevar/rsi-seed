#!/bin/sh
set -efu
CDPATH='' cd "$(dirname "$0")/../.."

list() {
    jq -ec '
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
        .steps[] | . + {argv: argv}
    ' scripts/seed/verify.json
}

case "$#:${1-}" in
    1:--list) list; exit ;;
    0:) ;;
    *) echo "usage: $0 [--list]" >&2; exit 2 ;;
esac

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
