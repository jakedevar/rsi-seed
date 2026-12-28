#!/bin/bash
# Tests of land.sh: a local bare repository is origin, and the commands are stand-ins.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
top=$(mktemp -d)
trap 'rm -rf "$top"' EXIT
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null RAN="$top/ran" PATH="$top/bin:$PATH"
export GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@example.invalid GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@example.invalid

mkdir -p "$top/bin"
cat >"$top/bin/cargo" <<'STUB'
#!/bin/sh
case " $* " in *' -i a '*) echo 'rsid-store v0' ;; *) echo 'b v0' ;; esac
STUB
chmod +x "$top/bin/cargo"

fixture() { # a new origin and checkout
    cd "$top" && rm -rf origin.git repo ran
    git init -q --bare origin.git
    git init -q repo && cd repo && git checkout -qb rolling
    mkdir -p .rsi scripts/seed crates/a crates/b
    cp "$here/land.sh" scripts/seed/
    touch crates/a/Cargo.toml crates/b/Cargo.toml
    printf 'verification = ["check"]\n\n[recipes.check]\nargv = ["sh", "run.sh", "check"]\n' >.rsi/project.toml
    cat >run.sh <<'STUB'
echo "$1" >>"$RAN"
[ ! -f "move-$1" ] || git push -q origin "$(git commit-tree -p origin/rolling -m other 'HEAD^{tree}'):refs/heads/rolling"
[ ! -f "hang-$1" ] || sleep 31.7
[ ! -f "fail-$1" ] || { echo "boom in $1"; exit 1; }
STUB
    printf '#!/bin/sh\ncat scripts/seed/steps\n' >scripts/seed/verify.sh
    chmod +x scripts/seed/verify.sh
    for step in helpers:x:build a-lib:a:lib b-lib:b:lib rsid-store-lib-1:rsid-store:lib; do
        IFS=: read -r name package kind <<<"$step"
        printf '{"name":"%s","package":"%s","kind":"%s","argv":["sh","run.sh","%s"]}\n' "$name" "$package" "$kind" "$name"
    done >scripts/seed/steps
    git add -A && git commit -qm base
    git remote add origin "$top/origin.git" && git push -q origin rolling
    base=$(git rev-parse HEAD)
}
commit() { # FILE...: a commit on the base that writes each file; its id in $sha
    git checkout -q --detach "$base"
    for file; do mkdir -p "$(dirname "$file")" && echo "$RANDOM$RANDOM" >"$file"; done
    git add -A && git commit -qm change && sha=$(git rev-parse HEAD)
    git checkout -q rolling
}
land() { # ARGS...: exit status in $code, result in $out
    : >"$RAN"
    code=0
    out=$(/bin/bash scripts/seed/land.sh "$@" 2>"$top/err") || code=$?
}
tip() { git -C "$top/origin.git" rev-parse rolling; }
check() { # NAME EXIT JQ-FILTER
    if [ "$code" = "$2" ] && jq -es "length == 1 and (.[0] | $3)" >/dev/null <<<"$out" &&
        [ "$(git worktree list | wc -l)" -eq 1 ]; then echo "ok $1"; return; fi
    printf 'FAIL %s: exit %s\n%s\n' "$1" "$code" "$out" >&2
    cat "$top/err" >&2
    exit 1
}
ran() { [ "$(tr '\n' ' ' <"$RAN")" = "$1 " ] || { echo "FAIL ran: $(tr '\n' ' ' <"$RAN")" >&2; exit 1; }; }

fixture; commit crates/b/new; land "$sha"
check 'clean landing' 0 ".status == \"landed\" and .commits == [\"$sha\"] and .red == [] and .tip == \"$(tip)\""
ran 'check helpers b-lib a-lib rsid-store-lib-1'
git -C "$top/origin.git" merge-base --is-ancestor "$sha" rolling

fixture; commit crates/a/new fail-b-lib; land "$sha"
check 'store steps; red after the push' 3 '.status == "landed" and .red == ["b-lib"]'
ran 'check helpers a-lib rsid-store-lib-1 b-lib'

fixture; commit same; one=$sha; commit same; land "$one" "$sha"
check 'conflict' 1 '.status == "conflict" and .files == ["same"]'
[ "$(tip)" = "$base" ]

fixture; commit fail-check; land "$sha"
check 'red' 1 '.status == "red" and .red == ["check"] and (.steps[0].log | contains("boom in check"))'
[ "$(tip)" = "$base" ]; ran check

fixture; commit hang-check; SEED_LAND_TIMEOUT=2 land "$sha"
check 'hang' 1 '.status == "red" and .steps[0].result == "timeout"'
if pgrep -f 'sleep 31.7' >/dev/null; then echo 'FAIL the hung command still runs' >&2; exit 1; fi

fixture; commit move-check; land "$sha"
check 'rolling moved' 1 '.status == "moved"'
[ "$(git -C "$top/origin.git" log -1 --format=%s rolling)" = other ]

fixture; commit scripts/seed/verify.json; land "$sha"
check 'sensitive path' 1 '.status == "sensitive" and .files == ["scripts/seed/verify.json"] and .steps == []'
[ "$(tip)" = "$base" ]
land --reviewed "$sha"; check 'sensitive path, reviewed' 0 '.status == "landed"'

fixture; commit "crates/a/tab	name"; land "$sha"
check 'a path that git quotes' 2 '.status == "error" and .steps == []'
[ "$(tip)" = "$base" ]

fixture; : >scripts/seed/steps; git commit -qam empty; git push -q origin rolling; base=$(git rev-parse HEAD)
commit note; land "$sha"
check 'an empty list' 2 '.status == "error" and .steps == []'
[ "$(tip)" = "$base" ]

for argv in '[true]' '["sh","-c","true\nfalse"]'; do
    fixture
    jq -c --argjson argv "$argv" 'if .name == "b-lib" then .argv = $argv else . end' scripts/seed/steps >"$top/steps"
    cp "$top/steps" scripts/seed/steps; git commit -qam broken; git push -q origin rolling; base=$(git rev-parse HEAD)
    commit crates/b/new; land "$sha"
    check "a broken command $argv" 2 '.status == "error" and all(.steps[]; .name != "b-lib")'
    [ "$(tip)" = "$base" ]
done

fixture; commit crates/b/new; land --check-only "$sha"
check 'check only' 0 '.status == "checked"'
[ "$(tip)" = "$base" ]; ran 'check helpers b-lib'
