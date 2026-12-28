#!/bin/bash -p
# Land finished commits on the integration branch. In a clone of its own, merge
# them onto the freshly fetched tip, run the checks the change calls for, push a
# fast-forward, then run the whole list. stdout is one JSON object and progress
# goes to stderr. Policy and limits are the `land` section of verify.json.
set -euo pipefail
umask 077

usage() {
    printf 'usage: %s [--check-only] COMMIT...\n' "$0" >&2
    printf 'exit: 0 landed or checked, 1 not landed, 2 error, 3 landed but the full list is red\n' >&2
    exit 2
}

check_only=false
requests=()
while [ $# -gt 0 ]; do
    case $1 in
        --check-only) check_only=true ;;
        -*) usage ;;
        *) requests+=("$1") ;;
    esac
    shift
done
[ ${#requests[@]} -gt 0 ] || usage

exec 3>&1 1>&2 # only the result goes to stdout
source_root=$(cd "$(dirname "$0")/../.." && pwd -P)
list_path=scripts/seed/verify.json
export GIT_TERMINAL_PROMPT=0 CARGO_TERM_COLOR=never
unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE

tmp=$(mktemp -d "${TMPDIR:-/tmp}/seed-land.XXXXXX")
jq -cn --argjson check_only "$check_only" '{check_only: $check_only}' >"$tmp/report"
: >"$tmp/races"
child='' emitted='' locked='' state=''

# --- the result ---------------------------------------------------------------

put() { # KEY JSON
    jq -c --arg key "$1" --argjson value "$2" '.[$key] = $value' "$tmp/report" >"$tmp/report.new"
    mv "$tmp/report.new" "$tmp/report"
}
put_file() { # KEY FILE-HOLDING-JSON
    jq -c --arg key "$1" --slurpfile value "$2" '.[$key] = $value[0]' "$tmp/report" >"$tmp/report.new"
    mv "$tmp/report.new" "$tmp/report"
}
quoted() { jq -cn --arg value "$1" '$value'; }
finish() { # STATUS EXIT
    put status "$(quoted "$1")"
    if [ -s "$tmp/races" ]; then
        jq -s . "$tmp/races" >"$tmp/races.json"
        put_file races "$tmp/races.json"
    else
        put races '[]'
    fi
    cat "$tmp/report" >&3
    emitted=1
    exit "$2"
}
die() {
    printf 'land: %s\n' "$*" >&2
    put error "$(quoted "$*")"
    finish error 2
}
cleanup() {
    local code=$?
    trap - EXIT
    [ -z "$child" ] || kill_tree "$child"
    if [ -z "$emitted" ]; then
        jq -c --argjson code "$code" \
            '.status = "error" | .error = (.error // "stopped unexpectedly (exit \($code))")' \
            "$tmp/report" >&3 || true
        code=2
    fi
    [ -z "$locked" ] || rm -rf -- "$state/lock"
    rm -rf -- "$tmp"
    exit "$code"
}
trap cleanup EXIT
trap 'exit 130' HUP INT TERM

# --- commands with a time limit -----------------------------------------------

descendants() {
    local pid
    for pid in $(pgrep -P "$1" 2>/dev/null); do
        descendants "$pid"
        echo "$pid"
    done
}
kill_tree() { # its process group, and what left the group
    local others
    others=$(descendants "$1" || true)
    # shellcheck disable=SC2086
    kill -TERM -- "-$1" $others 2>/dev/null || true
    sleep 1
    # shellcheck disable=SC2086
    kill -KILL -- "-$1" $others 2>/dev/null || true
}
# SECONDS LOG COMMAND...: the status of COMMAND, or 124 when it ran out of time.
limited() {
    local limit=$1 log=$2 started=$SECONDS status=0 expired=''
    shift 2
    set -m # a process group of its own, so that all of it can be stopped
    # Not the result's descriptor: what a command leaves behind would hold it open.
    "$@" </dev/null >"$log" 2>&1 3>&- &
    child=$!
    set +m
    while kill -0 "$child" 2>/dev/null; do
        if [ $((SECONDS - started)) -ge "$limit" ]; then
            expired=1
            kill_tree "$child"
            break
        fi
        sleep 0.2
    done
    wait "$child" 2>/dev/null || status=$?
    kill -KILL -- "-$child" 2>/dev/null || true
    child=''
    [ -z "$expired" ] || status=124
    return "$status"
}
remote_git() { limited "$git_timeout" "$tmp/git.log" git -C "$work" "$@"; }
remote_tip() {
    remote_git ls-remote origin "refs/heads/$branch" || die "cannot read $branch: $(tail -n 3 "$tmp/git.log")"
    tip=$(awk -v ref="refs/heads/$branch" '$2 == ref { print $1 }' "$tmp/git.log")
}

# --- the list and its policy --------------------------------------------------

valid_list() {
    jq -e '
        def str: type == "string" and length > 0;
        def strs: type == "array" and all(.[]; str);
        def count($max): type == "number" and . == floor and . >= 1 and . <= $max;
        def timed: (.name | str) and ((.timeout_seconds // 1) | count(86400));
        (.steps | type == "array" and length > 0 and all(.[]; timed and (.package | str)))
        and (.tiers.short | type == "array" and length > 0)
        and ([.tiers.short[] | objects] | all(.[]; timed))
        and (.known | type == "array" and all(.[];
            (.issue | count(1000000000)) and (.reason | str) and (.step | str) and (.tests | strs)))
        and ([.steps[].name] as $names | .land.documentation.steps | strs and all(.[]; IN($names[])))
        # A misspelt package in a rule would select nothing and say nothing.
        and ([.steps[].package] as $packages
            | [.land.paths[] | .[1] | arrays | .[]] + [.land.dependents[] | .[]]
            | all(.[]; IN($packages[])))
        and (.land
            | (.branch | str and test("^[A-Za-z0-9._/-]+$") and (startswith("refs/") | not))
            and .branch != "main" and .branch != "master"
            and (.push_attempts | count(10))
            and (.timeout_seconds | count(86400))
            and (.git_timeout_seconds | count(3600))
            and (.documentation.paths | strs)
            and (.paths | type == "array" and all(.[]; (.[0] | str) and (.[1] == "*" or (.[1] | strs))))
            and (.dependents | type == "object" and all(.[]; strs))
            and (.review
                | (.directory | str) and (.paths | strs)
                and (.families | type == "object" and length >= 2 and all(.[]; strs))
                and ((.content // []) | all(.[]; (.paths | strs) and (.pattern | str)))))
    ' "$1" >/dev/null 2>&1
}
policy() { jq -r "$1" "$tmp/trusted.json"; }

# The gate is judged by what the tip already declares, so a change cannot loosen
# it for itself. Before the tip declares one, this checkout's copy stands in.
load_trusted() { # BASE
    git -C "$work" show "$1:$list_path" >"$tmp/base.json" 2>/dev/null || : >"$tmp/base.json"
    if jq -e .land "$tmp/base.json" >/dev/null 2>&1; then
        cp "$tmp/base.json" "$tmp/trusted.json"
    else
        cp "$source_root/$list_path" "$tmp/trusted.json"
    fi
    valid_list "$tmp/trusted.json" || die "the trusted $list_path is not a valid list"
    if jq -e .known "$tmp/base.json" >/dev/null 2>&1; then
        cp "$tmp/base.json" "$tmp/known_from.json"
    else
        cp "$tmp/trusted.json" "$tmp/known_from.json"
    fi
    review_directory=$(policy .land.review.directory)
    case $review_directory in "~/"*) review_directory=$account_home/${review_directory#??} ;; esac
    case $review_directory in /*) ;; *) die "land.review.directory must be absolute or start with ~/" ;; esac
}

load_head() {
    cp "$work/$list_path" "$tmp/head.json" || die "the merged tree has no $list_path"
    valid_list "$tmp/head.json" || die "the merged $list_path is not a valid list with a short tier"
    sh "$work/scripts/seed/verify.sh" --list >"$tmp/full" || die "cannot list the steps"
    sh "$work/scripts/seed/verify.sh" --list --tier short >"$tmp/short" || die "cannot list the short tier"
    # A race is excused only while the tip and the change both name it.
    jq -n --slurpfile tip "$tmp/known_from.json" --slurpfile head "$tmp/head.json" '
        def races: . as $plan | [.known[] | . as $known | $plan.steps[] | select(.name == $known.step)
            | (if .kind == "lib" or .kind == "registry" then "lib" else "test" end) as $class
            | .package as $package | $known.tests[]
            | {package: $package, class: $class, id: ., issue: $known.issue, reason: $known.reason}];
        ($head[0] | races | map(del(.issue, .reason))) as $named
        | $tip[0] | races | map(select(del(.issue, .reason) | IN($named[])))
    ' >"$tmp/known.json"
    jq '.excluded // []' "$tmp/head.json" >"$tmp/excluded.json"
    put_file excluded "$tmp/excluded.json"
}

# --- what the change calls for ------------------------------------------------

matches() { # PATH PATTERN-FILE
    local pattern
    while IFS= read -r pattern; do
        # shellcheck disable=SC2254
        case $1 in $pattern) return 0 ;; esac
    done <"$2"
    return 1
}

changed_paths() { git -C "$work" -c core.quotePath=false diff --no-renames --name-only "$1" "$2"; }

# Writes the plan of steps to run for base..head.
select_steps() {
    local path pattern names own everything=false docs=false others=false
    jq -r '.land.documentation.paths[]' "$tmp/head.json" >"$tmp/documentation"
    jq -r '.land.paths[] | .[0], (.[1] | if type == "array" then join(" ") else . end)' \
        "$tmp/head.json" >"$tmp/rules"
    jq -r '.steps[].package' "$tmp/head.json" >"$tmp/packages"
    : >"$tmp/touched"
    : >"$tmp/unmapped"
    while IFS= read -r path <&4; do
        if matches "$path" "$tmp/documentation"; then
            docs=true
            continue
        fi
        # A rule names whose tests check the path; nobody's behaviour changed with it.
        others=true names='' own=1
        while IFS= read -r pattern <&5 && IFS= read -r names <&5; do
            # shellcheck disable=SC2254
            case $path in $pattern) break ;; esac
            names=''
        done 5<"$tmp/rules"
        if [ -z "$names" ]; then
            names='*'
            case $path in
                crates/*/*)
                    names=${path#crates/}
                    names=${names%%/*}
                    grep -qxF -- "$names" "$tmp/packages" || names='*'
                    # A package's own tests change nobody else's behaviour.
                    case $path in crates/*/tests/* | crates/*/benches/*) ;; *) own=0 ;; esac
                    ;;
            esac
        fi
        if [ "$names" = '*' ]; then
            everything=true
            printf '%s\n' "$path" >>"$tmp/unmapped"
            continue
        fi
        for pattern in $names; do
            printf '%s\t%s\n' "$pattern" "$own" >>"$tmp/touched"
        done
    done 4<"$tmp/changed"
    documentation_only=false
    [ "$others" = true ] || documentation_only=true
    plan_steps change "$docs" "$everything" >"$tmp/plan"
    jq -n --rawfile touched "$tmp/touched" --rawfile unmapped "$tmp/unmapped" \
        --slurpfile plan "$tmp/plan" --slurpfile full "$tmp/full" \
        --argjson only "$documentation_only" '
        def lines: split("\n") | map(select(. != ""));
        {documentation_only: $only,
         touched: ($touched | lines | map(split("\t")[0]) | unique),
         whole_list_for: ($unmapped | lines),
         steps: [$plan[].name],
         not_selected: ([$full[].name] - [$plan[].name])}
    ' >"$tmp/selection.json"
    put_file selection "$tmp/selection.json"
}

# SCOPE DOCS EVERYTHING: the steps in order, each after what it requires.
plan_steps() {
    jq -cn --slurpfile head "$tmp/head.json" --slurpfile full "$tmp/full" --slurpfile short "$tmp/short" \
        --rawfile touched "$tmp/touched" --arg scope "$1" --argjson docs "$2" --argjson everything "$3" \
        --argjson only "${documentation_only:-false}" '
        $head[0].land as $land
        | ($touched | split("\n") | map(select(. != "") | split("\t"))) as $t
        | ([$t[] | .[0]] + [$t[] | select(.[1] != "1") | $land.dependents[.[0]] // [] | .[]] | unique)
            as $packages
        | [$full[] | select(.name | IN($land.documentation.steps[]))] as $reading
        | (if $scope == "full" then $full
           elif $only then $reading
           else $short
               + [$full[] | select($everything or (.package | IN($packages[])))]
               + (if $docs then $reading else [] end)
           end) as $wanted
        | ($short + $full) as $all
        | def place($step):
              if .seen[$step.name] then .
              else reduce ($step.requires // [])[] as $need (.;
                       place([$all[] | select(.name == $need)][0]))
                  | .seen[$step.name] = true | .list += [$step]
              end;
          reduce $wanted[] as $step ({seen: {}, list: []}; place($step)) | .list[]
    '
}

# --- the second family's review -----------------------------------------------

content_sensitive() { # BASE HEAD PATH
    local glob pattern
    while IFS= read -r glob <&6 && IFS= read -r pattern <&6; do
        # shellcheck disable=SC2254
        case $3 in $glob) ;; *) continue ;; esac
        if git -C "$work" --literal-pathspecs diff --no-renames -U0 "$1" "$2" -- "$3" |
            LC_ALL=C grep -E '^[+-]' | LC_ALL=C grep -Ev '^(\+\+\+|---)( |$)' |
            LC_ALL=C grep -E -- "$pattern" >/dev/null; then
            return 0
        fi
    done 6<"$tmp/content"
    return 1
}
sensitive_paths() { # BASE HEAD
    local path
    changed_paths "$1" "$2" >"$tmp/between"
    while IFS= read -r path <&7; do
        if matches "$path" "$tmp/sensitive" || content_sensitive "$1" "$2" "$path"; then
            printf '%s\n' "$path"
        fi
    done 7<"$tmp/between"
}
# An accepted review of exactly this commit, by a family that did not write it.
accepted() { # COMMIT
    local record=$review_directory/$1.json
    [ -f "$record" ] && [ ! -L "$record" ] || return 1
    git -C "$work" log --format='%(trailers:key=Co-Authored-By,valueonly)' "$base..$1" >"$tmp/trailers"
    jq -e --arg commit "$1" --rawfile trailers "$tmp/trailers" --slurpfile policy "$tmp/trusted.json" '
        $policy[0].land.review.families as $families
        | ($trailers | ascii_downcase) as $named
        | .commit == $commit and .verdict == "accepted"
          and (.author_family as $author | .reviewer_family as $reviewer
               # Declared names only, so that a spelling cannot pass for a second family.
               | ($author == "human" or ($families | has($author)))
                 and ($families | has($reviewer)) and $reviewer != $author
                 and all($families[$reviewer][]; . as $word | $named | contains($word) | not))
    ' "$record" >/dev/null 2>&1
}
object_of() { git -C "$work" rev-parse --quiet --verify "$1:$2" || echo absent; }

# Sets review_ok, and reports what needs a review and which record is missing.
review_gate() {
    local sha path now reviewed found
    jq -r '.land.review.paths[]' "$tmp/trusted.json" "$tmp/head.json" "$source_root/$list_path" |
        sort -u >"$tmp/sensitive"
    jq -r '.land.review.content[]? | .pattern as $pattern | .paths[] | ., $pattern' \
        "$tmp/trusted.json" "$tmp/head.json" "$source_root/$list_path" >"$tmp/content"
    sensitive_paths "$base" "$head" >"$tmp/paths"
    review_ok=true
    if [ ! -s "$tmp/paths" ]; then
        put review '{"required": false}'
        return 0
    fi
    : >"$tmp/missing"
    : >"$tmp/records"
    : >"$tmp/combined"
    if accepted "$head"; then
        echo "$head" >"$tmp/records"
    else
        reviewed=()
        for sha in $(jq -r 'select(.already_landed | not) | .commit' "$tmp/commits"); do
            if accepted "$sha"; then
                reviewed+=("$sha")
                echo "$sha" >>"$tmp/records"
            else
                sensitive_paths "$(git -C "$work" merge-base "$base" "$sha")" "$sha" >"$tmp/own"
                [ ! -s "$tmp/own" ] || echo "$sha" >>"$tmp/missing"
            fi
        done
        # What lands must be what a reviewer saw, also where the merge combined two sides.
        while IFS= read -r path <&8; do
            now=$(object_of "$head" "$path")
            found=''
            for sha in ${reviewed[@]+"${reviewed[@]}"}; do
                [ "$(object_of "$sha" "$path")" != "$now" ] || found=1
            done
            [ -n "$found" ] || echo "$path" >>"$tmp/combined"
        done 8<"$tmp/paths"
        if [ -s "$tmp/missing" ] || [ -s "$tmp/combined" ]; then
            review_ok=false
            [ -s "$tmp/missing" ] || echo "$head" >"$tmp/missing"
        fi
    fi
    jq -n --rawfile paths "$tmp/paths" --rawfile missing "$tmp/missing" --rawfile records "$tmp/records" \
        --rawfile combined "$tmp/combined" --arg directory "$review_directory" \
        --argjson ok "$review_ok" '
        def lines: split("\n") | map(select(. != ""));
        {required: true, accepted: $ok, paths: ($paths | lines), records: ($records | lines),
         missing: (if $ok then [] else ($missing | lines) end),
         not_as_reviewed: (if $ok then [] else ($combined | lines) end),
         record: "\($directory)/<commit>.json"}
    ' >"$tmp/review.json"
    put_file review "$tmp/review.json"
}

# --- running the steps --------------------------------------------------------

checkout() {
    git -C "$work" checkout -q --force --detach "$1"
    git -C "$work" clean -qfdx
}
seconds_of() { jq -r --slurpfile head "$tmp/head.json" '.timeout_seconds // $head[0].land.timeout_seconds'; }
new_log() { # NAME
    sequence=$((sequence + 1))
    log=$logs/$1.$$.$sequence.log
}
run_argv() { # STEP-JSON LOG: runs the step's command under its limit
    local argument argv=() limit
    limit=$(printf '%s\n' "$1" | seconds_of)
    while IFS= read -r argument; do
        argv+=("$argument")
    done < <(printf '%s\n' "$1" | jq -r '.argv[]')
    limited "$limit" "$2" "${argv[@]}"
}
run_required() { # STEP-JSON: builds what the step needs at this commit
    local need step
    for need in $(printf '%s\n' "$1" | jq -r '.requires // [] | .[]'); do
        step=$(jq -c --arg name "$need" 'select(.name == $name)' "$tmp/full")
        run_required "$step"
        new_log "$need"
        run_argv "$step" "$log" || return 1
    done
}

# LOG: the test programs it ran, what failed or stalled in each, and their totals.
programs() {
    LC_ALL=C awk '
        /^ +Running (unittests )?[^ ]+ \(.*\)$/ {
            source = $0; sub(/^ +Running /, "", source)
            binary = source; sub(/^.* \(/, "", binary); sub(/\)$/, "", binary)
            sub(/^.*\//, "", binary); sub(/-[0-9a-f]+$/, "", binary)
            sub(/ \([^(]*\)$/, "", source)
            printf "program\t%s\t%s\n", source, binary; listing = 0; next
        }
        /^ +Doc-tests / { printf "program\tdoc\t%s\n", $2; listing = 0; next }
        /^test .+ has been running for over [0-9]+ seconds$/ {
            name = $0; sub(/^test /, "", name); sub(/ has been running for over [0-9]+ seconds$/, "", name)
            printf "slow\t%s\n", name; next
        }
        /^failures:$/ { listing = 1; count = 0; next }
        /^test result: / {
            if (listing) for (i = 1; i <= count; i++) printf "fail\t%s\n", names[i]
            listing = 0; passed = 0; failed = 0
            if (match($0, /[0-9]+ passed/)) passed = substr($0, RSTART, RLENGTH) + 0
            if (match($0, /[0-9]+ failed/)) failed = substr($0, RSTART, RLENGTH) + 0
            printf "done\t%d\t%d\n", passed, failed; next
        }
        listing && /^    [^ ]/ { names[++count] = substr($0, 5); next }
        listing && /^$/ { next }
        { listing = 0 }
    ' "$1" | jq -Rn '
        reduce (inputs | split("\t")) as $line ([];
            if $line[0] == "program" then
                . + [{source: $line[1], target: $line[2], failures: [], slow: [], done: false,
                      passed: 0, failed: 0}]
            elif length == 0 then .
            elif $line[0] == "fail" then .[-1].failures += [$line[1]]
            elif $line[0] == "slow" then .[-1].slow += [$line[1]]
            else .[-1].done = true | .[-1].passed += ($line[1] | tonumber)
                | .[-1].failed += ($line[2] | tonumber)
            end)'
}

# STEP-JSON EXIT LOG: {status, units}. A unit is one thing that can be run again.
judge() {
    programs "$3" >"$tmp/programs.json"
    printf '%s\n' "$1" | jq -c --argjson code "$2" \
        --slurpfile programs "$tmp/programs.json" --slurpfile known "$tmp/known.json" '
        . as $step
        | def kind: if $step.kind == "lib" or $step.kind == "registry" then "lib"
              elif .source == "doc" then "doc"
              elif .source == "unittests src/lib.rs" then "lib"
              elif .source | startswith("unittests ") then "bin"
              else "test" end;
          def unit($kind; $target; $program; $name): {
              step: $step.name, package: $step.package, kind: $kind, target: $target,
              program: $program, name: $name,
              test: (if $name != null and $kind == "test" then "\($target)::\($name)" else $name end)};
          def race: . as $unit | [$known[0][]
              | select(.package == $unit.package and .id == $unit.test
                  and .class == (if $unit.kind == "test" then "test" else "lib" end))][0];
          if $code == 0 then {status: "pass", units: []} else
              [$programs[0][] | select((.done | not) or (.failures | length > 0)) | kind as $kind
               | .target as $target
               | "\($step.package) \(if .source == "doc" then "doc tests" else .source end)" as $program
               | (if .done then .failures else (.slow + .failures | unique) end) as $names
               | if $names == [] then unit($kind; $target; $program; null)
                 else unit($kind; $target; $program; $names[]) end]
              | if . == [] then [{step: $step.name, package: $step.package, kind: "step",
                                  target: null, program: $step.name, name: null, test: null}]
                else . end
              | map(. + {race: race})
              | {units: .,
                 status: (if $code == 124 then "timeout"
                     # Excused only when every failure is accounted for and listed.
                     elif $code == 101 and ($programs[0] | length > 0 and all(.[]; .done)
                              and (map(.failed) | add) > 0
                              and (map(.failed) | add) == (map(.failures | length) | add))
                          and all(.[]; .race != null)
                     then "race" else "fail" end)}
          end
    '
}

run_step() { # STEP-JSON PHASE
    local name kind prior started status code=0 seconds
    name=$(printf '%s\n' "$1" | jq -r .name)
    kind=$(printf '%s\n' "$1" | jq -r .kind)
    # A green result of this very commit still holds. Builds run again: their
    # programs may since have been replaced by another commit's.
    prior=$(jq -c --arg name "$name" 'select(.step == $name)' "$results" | tail -n 1)
    if [ "$kind" != build ] && [ -n "$prior" ] &&
        printf '%s\n' "$prior" | jq -e '.status == "pass" or .status == "race"' >/dev/null; then
        printf '%s\n' "$prior" | jq -c '. + {cached: true}' >>"$tmp/$2.results"
        printf 'land: %s %s: already %s\n' "$2" "$name" "$(printf '%s\n' "$prior" | jq -r .status)" >&2
        return 0
    fi
    new_log "$name"
    started=$SECONDS
    run_argv "$1" "$log" || code=$?
    seconds=$((SECONDS - started))
    judge "$1" "$code" "$log" >"$tmp/judged.json"
    jq -c --arg step "$name" --arg run "$$.$sequence" --arg log "$log" --argjson exit "$code" \
        --argjson seconds "$seconds" \
        '{step: $step, run: $run, status, exit: $exit, seconds: $seconds, log: $log, units}' \
        "$tmp/judged.json" >"$tmp/line"
    cat "$tmp/line" >>"$results"
    jq -c '. + {cached: false}' "$tmp/line" >>"$tmp/$2.results"
    status=$(jq -r .status "$tmp/line")
    printf 'land: %s %s: %s (%ss)\n' "$2" "$name" "$status" "$seconds" >&2
}

# UNIT-JSON: runs it alone at the checked-out commit; prints what became of it.
outcome() {
    local step code=0 argument argv=() limit
    step=$(jq -cn --arg name "$(printf '%s\n' "$1" | jq -r .step)" \
        'first(inputs | select(.name == $name))' "$tmp/short" "$tmp/full")
    run_required "$step" || { echo error; return 0; }
    new_log "alone-$(printf '%s\n' "$1" | jq -r .step)"
    while IFS= read -r argument; do
        argv+=("$argument")
    done < <(jq -rn --argjson unit "$1" --argjson step "$step" '
        if $unit.kind == "step" then $step.argv[] else
            (["cargo", "test", "--locked", "-p", $unit.package]
             + (if $step.features == [] then [] else ["--features", ($step.features | join(","))] end)
             + (if $unit.kind == "lib" then ["--lib"] elif $unit.kind == "doc" then ["--doc"]
                else ["--\($unit.kind)", $unit.target] end)
             + (if $unit.name == null then [] else [$unit.name, "--", "--exact"] end))[]
        end')
    limit=$(printf '%s\n' "$step" | seconds_of)
    limited "$limit" "$log" "${argv[@]}" || code=$?
    if [ "$code" = 124 ]; then
        echo hang
    elif [ "$code" = 0 ]; then
        # A test that is not there at this commit matches nothing and passes.
        if printf '%s\n' "$1" | jq -e '.name != null' >/dev/null &&
            ! grep -E '^test result: .* [1-9][0-9]* passed' "$log" >/dev/null; then
            echo absent
        else
            echo pass
        fi
    elif grep -E 'no (test|bin) target named|no library targets|did not match any packages' "$log" >/dev/null; then
        echo absent
    elif printf '%s\n' "$1" | jq -e '.kind == "step" or .name == null' >/dev/null ||
        grep -E '^test result: FAILED' "$log" >/dev/null; then
        echo fail
    else
        echo error
    fi
}

# PHASE: each failure that has not been run alone yet is, at head and at rolling.
rerun() {
    local unit at commit index=0
    jq -c --slurpfile done <(jq -c 'select(.rerun) | .rerun' "$results") '
        .run as $run | .units[] | . + {run: $run}
        | select(. as $u | all($done[]; .run != $u.run or .program != $u.program or .test != $u.test))
    ' "$tmp/$1.results" >"$tmp/units"
    [ -s "$tmp/units" ] || return 0
    for at in head rolling; do
        commit=$head
        [ "$at" = head ] || commit=$base
        checkout "$commit"
        index=0
        while IFS= read -r unit <&9; do
            index=$((index + 1))
            outcome "$unit" >"$tmp/$at.$index"
            printf 'land: alone at %s: %s: %s\n' "$at" \
                "$(printf '%s\n' "$unit" | jq -r '.test // .program')" "$(cat "$tmp/$at.$index")" >&2
        done 9<"$tmp/units"
    done
    checkout "$head"
    index=0
    while IFS= read -r unit <&9; do
        index=$((index + 1))
        printf '%s\n' "$unit" | jq -c --arg head "$(cat "$tmp/head.$index")" \
            --arg rolling "$(cat "$tmp/rolling.$index")" \
            '{rerun: {run, step, program, test, head: $head, rolling: $rolling}}' >>"$results"
    done 9<"$tmp/units"
}

# PHASE PLAN: runs the plan in order and writes $tmp/PHASE.json.
run_plan() {
    local step
    : >"$tmp/$1.results"
    while IFS= read -r step <&4; do
        run_step "$step" "$1"
    done 4<"$2"
    rerun "$1"
    jq -n --arg phase "$1" --slurpfile plan "$2" --slurpfile ran "$tmp/$1.results" \
        --slurpfile all "$results" '
        def cause: if .head == "pass" then "flaky"
            elif .head != "fail" and .head != "hang" then "unknown"
            elif .rolling == "pass" or .rolling == "absent" then "caused_by_change"
            elif .rolling == "fail" or .rolling == "hang" then "also_fails_on_rolling"
            else "unknown" end;
        [$all[] | select(.rerun) | .rerun] as $alone
        | [$ran[] | . as $r | .units[] | . as $u
           | ([$alone[] | select(.run == $r.run and .program == $u.program and .test == $u.test)] | last)
               as $again
           | $u + {status: $r.status, cached: $r.cached, head: $again.head, rolling: $again.rolling}
           | . + {cause: cause}] as $units
        | {checks: [$ran[] | {step, status, seconds, cached, log}],
           # A hang holds even for a listed test: what came after it never ran.
           failures: ([$units[] | select(.status == "timeout" or (.status == "fail" and .race == null))]
               + [$ran[] | select(.status == "fail") | . as $r
                  | select(all($units[] | select(.step == $r.step); .race != null))
                  | {step, program: .step, test: null, name: null, kind: "step"}]
               | map(del(.race, .status))),
           races: [$units[] | select(.race != null)
               | {step, program, test, issue: .race.issue, reason: .race.reason, head, rolling,
                  cached, phase: $phase}],
           earlier_failures: [$all[] | select(.status == "fail" or .status == "timeout") | . as $old
               | select(any($ran[]; .step == $old.step and .run != $old.run))
               | {step, status, tests: [.units[].test // empty]}],
           missing_steps: ([$plan[].name] - [$ran[].step])}
    ' >"$tmp/$1.json"
    jq -c '.races[]' "$tmp/$1.json" >>"$tmp/races"
}
red() { jq -e '(.missing_steps != []) or any(.checks[]; .status == "fail" or .status == "timeout")' "$1" >/dev/null; }

use_results() { # HEAD
    mkdir -p "$state/results" "$state/logs/$1"
    results=$state/results/$1.jsonl
    logs=$state/logs/$1
    touch "$results"
}

# --- after the push -----------------------------------------------------------

# Runs the whole list at head, names what the change broke, and finishes.
full_list() {
    local failure merges=() commits_landed=() index culprit
    if [ "$documentation_only" = true ]; then
        put full '{"status": "skipped", "reason": "documentation only"}'
        finish landed 0
    fi
    : >"$tmp/touched"
    plan_steps full false true >"$tmp/full.plan"
    run_plan full "$tmp/full.plan"
    for index in $(jq -r 'select(.already_landed | not) | "\(.commit):\(.merge)"' "$tmp/commits"); do
        commits_landed+=("${index%:*}")
        merges+=("${index#*:}")
    done
    : >"$tmp/blamed"
    jq -c '.failures[] | select(.cause == "caused_by_change")' "$tmp/full.json" >"$tmp/broke"
    while IFS= read -r failure <&9; do
        culprit=$((${#merges[@]} - 1))
        index=0
        while [ "$index" -lt "$culprit" ]; do
            checkout "${merges[$index]}"
            outcome "$failure" >"$tmp/at-merge" # not in a subshell, which could not be stopped
            case $(cat "$tmp/at-merge") in
                fail | hang) culprit=$index ;;
                *) index=$((index + 1)) ;;
            esac
        done
        printf '%s\n' "$failure" | jq -c --arg commit "${commits_landed[$culprit]}" \
            --arg merge "${merges[$culprit]}" \
            '{commit: $commit, merge: $merge, what: (.test // .program)}' >>"$tmp/blamed"
    done 9<"$tmp/broke"
    checkout "$head"
    local state_of=green
    ! red "$tmp/full.json" || state_of=red
    jq --arg status "$state_of" --slurpfile blamed "$tmp/blamed" '
        del(.races) + {status: $status, reverts: ($blamed | group_by(.merge) | map(
            {commit: .[0].commit, merge: .[0].merge, broke: map(.what),
             command: "git revert -m 1 --no-edit \(.[0].merge)"}))}
    ' "$tmp/full.json" >"$tmp/full.report"
    put_file full "$tmp/full.report"
    [ "$state_of" = green ] || finish landed_full_red 3
    finish landed 0
}

# --- the landing --------------------------------------------------------------

commits=()
for request in "${requests[@]}"; do
    sha=$(git -C "$source_root" rev-parse --verify --quiet "$request^{commit}") ||
        die "not a commit in this repository: $request"
    commits+=("$sha")
done

valid_list "$source_root/$list_path" || die "$list_path beside this script is not a valid list"
branch=$(jq -r .land.branch "$source_root/$list_path")
git_timeout=$(jq -r .land.git_timeout_seconds "$source_root/$list_path")

user=$(id -un)
case $user in '' | *[!A-Za-z0-9._-]*) die "unusable account name" ;; esac
eval "account_home=~$user" # the account's home, whatever HOME says
url=$(git -C "$source_root" remote get-url origin) || die "this repository has no origin"
push_url=$(git -C "$source_root" remote get-url --push origin)
case $url in /* | *:*) ;; *) url=$source_root/$url ;; esac
case $push_url in /* | *:*) ;; *) push_url=$source_root/$push_url ;; esac

state=${SEED_LAND_STATE:-$account_home/.seed-land}/$(printf '%s' "$url" | cksum | cut -d' ' -f1)
mkdir -p "$state/landed"
if ! mkdir "$state/lock" 2>/dev/null; then
    owner=$(cat "$state/lock/pid" 2>/dev/null || true)
    [ -z "$owner" ] || ! kill -0 "$owner" 2>/dev/null || die "landing $owner holds $state/lock"
    rm -rf -- "$state/lock"
    mkdir "$state/lock" || die "cannot take $state/lock"
fi
locked=1
echo $$ >"$state/lock/pid"

work=$state/work
if [ ! -d "$work/.git" ]; then
    rm -rf -- "$work"
    git init -q "$work"
    git -C "$work" remote add origin "$url"
fi
git -C "$work" remote set-url origin "$url"
git -C "$work" remote set-url --push origin "$push_url"
git -C "$work" config user.name "$(git -C "$source_root" config user.name || echo seed-land)"
git -C "$work" config user.email "$(git -C "$source_root" config user.email || echo seed-land@localhost)"
git -C "$work" config commit.gpgsign false
git -C "$work" config rerere.enabled false
git -C "$work" config core.hooksPath /dev/null
rm -f "$work/.git/index.lock" # a stopped landing's; this one holds the lock
git -C "$work" merge --abort 2>/dev/null || true
# Kept under a ref, so the fetch from origin need not send their history again.
wanted=()
for sha in "${commits[@]}"; do
    wanted+=("+$sha:refs/land/$sha")
done
remote_git fetch -q --no-tags "$source_root" "${wanted[@]}" || die "cannot read the commits: $(tail -n 3 "$tmp/git.log")"
export CARGO_TARGET_DIR=$state/target
landed_record=$state/landed/$(printf '%s\n' "${commits[@]}" | sort | cksum | cut -d' ' -f1).json
sequence=0
documentation_only=false
attempt=0
attempts=$(jq -r .land.push_attempts "$source_root/$list_path")

while [ "$attempt" -lt "$attempts" ]; do
    attempt=$((attempt + 1))
    put attempts "$attempt"
    remote_git fetch -q --no-tags origin "+refs/heads/$branch:refs/remotes/origin/$branch" ||
        die "cannot fetch $branch: $(tail -n 3 "$tmp/git.log")"
    base=$(git -C "$work" rev-parse "refs/remotes/origin/$branch")
    put base "$(quoted "$base")"
    load_trusted "$base"
    attempts=$(policy .land.push_attempts)

    checkout "$base"
    cd "$work"
    : >"$tmp/commits"
    for sha in "${commits[@]}"; do
        if git -C "$work" merge-base --is-ancestor "$sha" HEAD; then
            jq -cn --arg commit "$sha" '{commit: $commit, merge: null, already_landed: true}' >>"$tmp/commits"
            continue
        fi
        # Dated by its parents, so the same inputs give the same commit, and a
        # review or a --check-only result of it still holds at the landing.
        when=$(git -C "$work" show -s --format=%ct HEAD)
        theirs=$(git -C "$work" show -s --format=%ct "$sha")
        [ "$when" -ge "$theirs" ] || when=$theirs
        subject=$(git -C "$work" show -s --format=%s "$sha")
        if ! GIT_AUTHOR_DATE="@$when +0000" GIT_COMMITTER_DATE="@$when +0000" \
            git -C "$work" merge -q --no-ff --no-log --no-verify-signatures \
            -m "Land ${sha:0:12}: $subject" "$sha"; then
            git -C "$work" -c core.quotePath=false diff --name-only --diff-filter=U >"$tmp/conflicts"
            git -C "$work" merge --abort 2>/dev/null || true
            [ -s "$tmp/conflicts" ] || die "cannot merge $sha"
            jq -Rn --arg commit "$sha" '{commit: $commit, files: [inputs]}' \
                "$tmp/conflicts" >"$tmp/conflict.json"
            put_file conflict "$tmp/conflict.json"
            finish conflict 1
        fi
        jq -cn --arg commit "$sha" --arg merge "$(git -C "$work" rev-parse HEAD)" \
            '{commit: $commit, merge: $merge, already_landed: false}' >>"$tmp/commits"
    done
    head=$(git -C "$work" rev-parse HEAD)
    jq -s . "$tmp/commits" >"$tmp/commits.json"
    put_file commits "$tmp/commits.json"
    put head "$(quoted "$head")"
    changed_paths "$base" "$head" >"$tmp/changed"

    if [ ! -s "$tmp/changed" ]; then
        # Already in the branch. If this command pushed it, finish its full list.
        if [ "$check_only" = false ] && [ "$head" = "$base" ] && [ -f "$landed_record" ] &&
            git -C "$work" merge-base --is-ancestor "$(jq -r .head "$landed_record")" "$base"; then
            head=$(jq -r .head "$landed_record")
            base=$(jq -r .base "$landed_record")
            documentation_only=$(jq -r .documentation_only "$landed_record")
            jq -c '.commits[]' "$landed_record" >"$tmp/commits"
            put_file commits <(jq .commits "$landed_record")
            put base "$(quoted "$base")"
            put head "$(quoted "$head")"
            put tip "$(quoted "$head")"
            load_trusted "$base"
            checkout "$head"
            load_head
            use_results "$head"
            full_list
        fi
        finish nothing_to_land 0
    fi

    load_head
    select_steps
    review_gate
    # Refuse before spending the checks. --check-only runs them for the review.
    [ "$review_ok" = true ] || [ "$check_only" = true ] || finish review_required 1

    use_results "$head"
    run_plan gate "$tmp/plan"
    jq -c --slurpfile gate "$tmp/gate.json" \
        '. + ($gate[0] | {checks, failures, earlier_failures, missing_steps})' \
        "$tmp/report" >"$tmp/report.new"
    mv "$tmp/report.new" "$tmp/report"
    ! red "$tmp/gate.json" || finish held 1
    if [ "$check_only" = true ]; then
        [ "$review_ok" = true ] || finish review_required 1
        finish checked 0
    fi

    remote_tip
    if [ "$tip" != "$base" ]; then
        printf 'land: %s moved during the checks\n' "$branch" >&2
        continue
    fi
    git -C "$work" merge-base --is-ancestor "$base" "$head" || die "the result is not a fast-forward"
    jq -n --arg base "$base" --arg head "$head" --argjson only "$documentation_only" \
        --slurpfile commits "$tmp/commits.json" \
        '{base: $base, head: $head, documentation_only: $only, commits: $commits[0]}' >"$landed_record"
    if ! remote_git push -q --no-follow-tags origin "$head:refs/heads/$branch"; then
        cp "$tmp/git.log" "$tmp/push.log"
        remote_tip
        if [ "$tip" != "$head" ]; then
            rm -f "$landed_record"
            [ "$tip" = "$base" ] || continue
            put error "$(quoted "$(tail -n 5 "$tmp/push.log")")"
            finish push_failed 1
        fi
    fi
    put tip "$(quoted "$head")"
    printf 'land: pushed %s to %s\n' "$head" "$branch" >&2
    full_list
done
finish rolling_moved 1
