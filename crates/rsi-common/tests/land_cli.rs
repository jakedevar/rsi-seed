//! `scripts/seed/land.sh` against a local bare `origin` and a stand-in Cargo.
//!
//! The stand-in reads `crates/<package>/behaviour` of the tree it runs in, so
//! the head, the old `rolling` tip and each merge between them can differ. A
//! line is `<program> <directive> <test>`; the program is `lib` or a test target.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const CARGO: &str = r#"#!/bin/bash
set -eu
fixture=$(cd "$(dirname "$0")/.." && pwd -P)
sub=$1
shift
printf '%s %s %s\n' "$(git rev-parse HEAD)" "$sub" "$*" >>"$fixture/cargo.log"
pkg='' targets='' lib='' name='' exact=''
while [ $# -gt 0 ]; do
    case $1 in
        -p) pkg=$2; shift ;;
        --lib) lib=1 ;;
        --test) targets="$targets $2"; shift ;;
        --features|--bin) shift ;;
        --exact) exact=1 ;;
        --*) ;;
        *) name=$1 ;;
    esac
    shift
done
if [ -x "$fixture/hook" ]; then "$fixture/hook" "$sub" "$pkg"; fi
[ "$sub" = test ] || exit 0
status=0
run() { # program label
    program=$1
    passed=0 count=0 failed=''
    printf '     Running %s (target/debug/deps/%s-0123456789abcdef)\n' "$2" "$3" >&2
    while read -r owner directive test word; do
        [ "$owner" = "$program" ] || continue
        if [ -n "$exact" ]; then
            [ "$test" = "$name" ] || continue
        elif [ -n "$name" ]; then
            case $test in *"$name"*) ;; *) continue ;; esac
        fi
        ok=1
        case $directive in
            fail) ok='' ;;
            racy) [ -n "$exact" ] || ok='' ;;
            broken-by) ! grep -qr "$word" crates/*/src || ok='' ;;
            hang)
                echo "test $test has been running for over 60 seconds"
                sleep 60 ;;
            linger) perl -MPOSIX -e 'POSIX::setsid(); sleep 30' & ;;
        esac
        if [ -n "$ok" ]; then
            echo "test $test ... ok"
            passed=$((passed + 1))
        else
            echo "test $test ... FAILED"
            failed="$failed    $test
"
            count=$((count + 1))
        fi
    done <"crates/$pkg/behaviour"
    result=ok
    if [ "$count" -gt 0 ]; then
        result=FAILED status=101
        printf '\nfailures:\n\n---- a stdout ----\nboom\n\nfailures:\n%s\n' "$failed"
    fi
    printf 'test result: %s. %s passed; %s failed; 0 ignored; 0 measured; 0 filtered out\n\n' \
        "$result" "$passed" "$count"
}
[ -z "$lib" ] || run lib 'unittests src/lib.rs' "$pkg"
for target in $targets; do run "$target" "tests/$target.rs" "$target"; done
exit $status
"#;

struct Fixture {
    temp: tempfile::TempDir,
}

struct Landing {
    code: Option<i32>,
    report: Value,
    stderr: String,
}

fn seed_root() -> PathBuf {
    Path::new(rsi_common::manifest_dir!()).join("../..")
}

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn executable(path: &Path, text: &str) {
    write(path, text);
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn isolated(command: &mut Command) -> &mut Command {
    for part in ["AUTHOR", "COMMITTER"] {
        for field in ["NAME", "EMAIL", "DATE"] {
            command.env_remove(format!("GIT_{part}_{field}"));
        }
    }
    command
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = isolated(Command::new("git").current_dir(dir).args(args))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn plan(reviews: &Path) -> Value {
    let step = |name: &str, package: &str, kind: &str| json!({"name": name, "package": package, "kind": kind, "features": []});
    let mut beta_tests = step("beta-tests", "beta", "test");
    beta_tests["targets"] = json!(["first", "second"]);
    let mut docs = step("docs", "gamma", "test");
    docs["targets"] = json!(["docs"]);
    let mut alpha = step("alpha-lib", "alpha", "lib");
    alpha["timeout_seconds"] = json!(5);
    json!({
        "steps": [
            step("workspace", "workspace", "check"),
            alpha,
            step("beta-lib", "beta", "lib"),
            beta_tests,
            step("gamma-lib", "gamma", "lib"),
            docs,
        ],
        "tiers": {"short": [
            "workspace",
            {"name": "quick", "package": "gamma", "kind": "lib", "features": [], "filters": ["x::works"]},
        ]},
        "excluded": [
            {"package": "gamma", "kind": "test", "targets": ["old"], "issue": 7, "reason": "gone"},
        ],
        "known": [
            {"issue": 42, "step": "alpha-lib", "reason": "a race", "tests": ["known::race"]},
        ],
        "land": {
            "branch": "rolling",
            "push_attempts": 3,
            "timeout_seconds": 60,
            "git_timeout_seconds": 30,
            "documentation": {"paths": ["README.md", "docs/*"], "steps": ["docs"]},
            "paths": [["shared/*", ["beta"]], ["tools/*", ["alpha"]]],
            "dependents": {"alpha": ["beta"]},
            "review": {
                "directory": reviews,
                "families": {"anthropic": ["claude"], "openai": ["gpt"]},
                "paths": ["crates/alpha/src/fence*", "scripts/seed/*"],
                "content": [{"paths": ["crates/*/src/*"], "pattern": "CREATE TABLE"}],
            },
        },
    })
}

impl Fixture {
    fn new() -> Self {
        let fixture = Self {
            temp: tempfile::tempdir().unwrap(),
        };
        let checkout = fixture.checkout();
        fs::create_dir_all(&checkout).unwrap();
        git(&checkout, &["init", "-q", "-b", "work"]);
        git(&checkout, &["config", "user.name", "Fixture"]);
        git(
            &checkout,
            &["config", "user.email", "fixture@example.invalid"],
        );
        for script in ["land.sh", "verify.sh"] {
            let source = seed_root().join("scripts/seed").join(script);
            let text =
                fs::read_to_string(&source).unwrap_or_else(|e| panic!("{}: {e}", source.display()));
            executable(&checkout.join("scripts/seed").join(script), &text);
        }
        write(
            &checkout.join("scripts/seed/verify.json"),
            &serde_json::to_string_pretty(&plan(&fixture.path("reviews"))).unwrap(),
        );
        for (path, text) in [
            ("README.md", "read me\n"),
            ("crates/alpha/src/lib.rs", "// alpha\n"),
            (
                "crates/alpha/behaviour",
                "lib ok alpha::works\nlib ok known::race\n",
            ),
            ("crates/beta/src/lib.rs", "// beta\n"),
            (
                "crates/beta/behaviour",
                "lib ok beta::works\nfirst ok one\nsecond ok two\n",
            ),
            ("crates/gamma/src/lib.rs", "// gamma\n"),
            ("crates/gamma/behaviour", "lib ok x::works\ndocs ok reads\n"),
        ] {
            write(&checkout.join(path), text);
        }
        git(&checkout, &["add", "."]);
        git(&checkout, &["commit", "-qm", "base"]);
        let origin = fixture.path("origin.git");
        git(
            fixture.temp.path(),
            &["init", "-q", "--bare", "-b", "main", "origin.git"],
        );
        git(
            &checkout,
            &["remote", "add", "origin", origin.to_str().unwrap()],
        );
        git(
            &checkout,
            &["push", "-q", "origin", "work:rolling", "work:main"],
        );
        executable(&fixture.path("bin/cargo"), CARGO);
        fs::create_dir(fixture.path("reviews")).unwrap();
        fixture
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.temp.path().canonicalize().unwrap().join(relative)
    }

    fn checkout(&self) -> PathBuf {
        self.path("checkout")
    }

    fn origin_tip(&self, branch: &str) -> String {
        git(&self.path("origin.git"), &["rev-parse", branch])
    }

    /// A commit on a new branch off the first commit, with these files.
    fn commit(&self, subject: &str, files: &[(&str, &str)]) -> String {
        let checkout = self.checkout();
        git(&checkout, &["checkout", "-q", "-B", "topic", "work"]);
        for (path, text) in files {
            write(&checkout.join(path), text);
        }
        git(&checkout, &["add", "."]);
        git(&checkout, &["commit", "-qm", subject]);
        let sha = git(&checkout, &["rev-parse", "HEAD"]);
        git(
            &checkout,
            &["branch", "-q", &format!("keep-{}", &sha[..12])],
        );
        git(&checkout, &["checkout", "-q", "work"]);
        sha
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(self.checkout().join("scripts/seed/land.sh"));
        let path = std::env::var("PATH").unwrap();
        isolated(&mut command)
            .args(args)
            .current_dir(self.checkout())
            .env("PATH", format!("{}:{path}", self.path("bin").display()))
            .env("SEED_LAND_STATE", self.path("state"))
            .env_remove("CARGO_TARGET_DIR");
        command
    }

    fn land(&self, args: &[&str]) -> Landing {
        let output = self.command(args).output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let report = serde_json::from_str(&stdout)
            .unwrap_or_else(|e| panic!("stdout is not one JSON object ({e}):\n{stdout}\n{stderr}"));
        Landing {
            code: output.status.code(),
            report,
            stderr,
        }
    }

    /// The stand-in's runs, as `<commit> <arguments>`.
    fn runs(&self) -> Vec<String> {
        fs::read_to_string(self.path("cargo.log"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn forget_runs(&self) {
        let _ = fs::remove_file(self.path("cargo.log"));
    }

    fn review(&self, commit: &str, reviewer: &str) {
        write(
            &self.path(&format!("reviews/{commit}.json")),
            &json!({
                "commit": commit,
                "verdict": "accepted",
                "author_family": "anthropic",
                "reviewer_family": reviewer,
            })
            .to_string(),
        );
    }

    /// Before a test run, push `pushes` unrelated commits to `rolling`, one per run.
    fn move_rolling(&self, pushes: u32) {
        let other = self.path("other");
        git(
            self.temp.path(),
            &["clone", "-q", "-b", "rolling", "origin.git", "other"],
        );
        git(&other, &["config", "user.name", "Other"]);
        git(&other, &["config", "user.email", "other@example.invalid"]);
        write(&self.path("moves"), &pushes.to_string());
        executable(
            &self.path("hook"),
            r#"#!/bin/bash
set -eu
fixture=$(cd "$(dirname "$0")" && pwd -P)
[ "$1" = test ] || exit 0
left=$(cat "$fixture/moves")
[ "$left" -gt 0 ] || exit 0
echo $((left - 1)) >"$fixture/moves"
cd "$fixture/other"
echo "$left" >"moved-$left"
git add .
git commit -qm "moved $left"
git push -q origin HEAD:rolling
"#,
        );
    }
}

fn names<'a>(report: &'a Value, pointer: &str, key: &str) -> Vec<&'a str> {
    report
        .pointer(pointer)
        .and_then(Value::as_array)
        .unwrap_or_else(|| panic!("no array at {pointer}: {report:#}"))
        .iter()
        .map(|entry| entry[key].as_str().unwrap())
        .collect()
}

const GOOD: (&str, &str) = ("crates/alpha/src/lib.rs", "// alpha, changed\n");

#[test]
fn a_clean_landing_pushes_a_merge_and_runs_the_whole_list() {
    let fixture = Fixture::new();
    let main = fixture.origin_tip("main");
    let base = fixture.origin_tip("rolling");
    let change = fixture.commit("change alpha", &[GOOD]);
    let landing = fixture.land(&[&change]);
    assert_eq!(
        landing.code,
        Some(0),
        "{:#}{}",
        landing.report,
        landing.stderr
    );
    assert_eq!(landing.report["status"], "landed");
    let tip = fixture.origin_tip("rolling");
    assert_eq!(landing.report["tip"], tip);
    assert_eq!(landing.report["base"], base);
    assert_eq!(fixture.origin_tip("main"), main);
    let origin = fixture.path("origin.git");
    git(&origin, &["merge-base", "--is-ancestor", &base, &tip]);
    assert_eq!(git(&origin, &["rev-parse", &format!("{tip}^2")]), change);
    assert_eq!(landing.report["commits"][0]["commit"], change);
    assert_eq!(landing.report["commits"][0]["merge"], tip);
    // The short list, the touched package and its declared dependent.
    assert_eq!(
        names(&landing.report, "/checks", "step"),
        ["workspace", "quick", "alpha-lib", "beta-lib", "beta-tests"]
    );
    assert!(landing.report["checks"][0]["seconds"].is_u64());
    assert_eq!(landing.report["full"]["status"], "green");
    assert_eq!(
        names(&landing.report, "/full/checks", "step"),
        [
            "workspace",
            "alpha-lib",
            "beta-lib",
            "beta-tests",
            "gamma-lib",
            "docs"
        ]
    );
    assert_eq!(landing.report["excluded"][0]["issue"], 7);
    // Steps already green at this commit are not run a second time.
    let alpha = fixture
        .runs()
        .iter()
        .filter(|run| run.contains("-p alpha"))
        .count();
    assert_eq!(alpha, 1, "{:#?}", fixture.runs());
}

#[test]
fn check_only_pushes_nothing_and_a_later_landing_reuses_its_results() {
    let fixture = Fixture::new();
    let base = fixture.origin_tip("rolling");
    let change = fixture.commit("change alpha", &[GOOD]);
    let checked = fixture.land(&["--check-only", &change]);
    assert_eq!(
        checked.code,
        Some(0),
        "{:#}{}",
        checked.report,
        checked.stderr
    );
    assert_eq!(checked.report["status"], "checked");
    assert!(checked.report.get("full").is_none());
    assert_eq!(fixture.origin_tip("rolling"), base);
    fixture.forget_runs();
    let landed = fixture.land(&[&change]);
    assert_eq!(landed.report["status"], "landed", "{}", landed.stderr);
    assert_eq!(landed.report["head"], checked.report["head"]);
    assert!(
        landed.report["checks"]
            .as_array()
            .unwrap()
            .iter()
            .all(|check| check["cached"] == true),
        "{:#}",
        landed.report
    );
    assert!(!fixture.runs().iter().any(|run| run.contains("-p alpha")));
}

#[test]
fn a_conflict_stops_and_names_the_files() {
    let fixture = Fixture::new();
    let base = fixture.origin_tip("rolling");
    let first = fixture.commit("one way", &[("crates/alpha/src/lib.rs", "// one\n")]);
    let second = fixture.commit("another way", &[("crates/alpha/src/lib.rs", "// two\n")]);
    let landing = fixture.land(&[&first, &second]);
    assert_eq!(landing.code, Some(1), "{}", landing.stderr);
    assert_eq!(landing.report["status"], "conflict");
    assert_eq!(landing.report["conflict"]["commit"], second);
    assert_eq!(
        landing.report["conflict"]["files"],
        json!(["crates/alpha/src/lib.rs"])
    );
    assert_eq!(fixture.origin_tip("rolling"), base);
    assert!(fixture.runs().is_empty());
}

#[test]
fn a_red_check_holds_the_landing_and_is_run_again_at_both_commits() {
    let fixture = Fixture::new();
    let base = fixture.origin_tip("rolling");
    let change = fixture.commit(
        "break beta",
        &[(
            "crates/beta/behaviour",
            "lib ok beta::works\nfirst fail one\nsecond ok two\n",
        )],
    );
    let landing = fixture.land(&[&change]);
    assert_eq!(landing.code, Some(1), "{}", landing.stderr);
    assert_eq!(landing.report["status"], "held");
    assert_eq!(fixture.origin_tip("rolling"), base);
    let failure = &landing.report["failures"][0];
    assert_eq!(
        failure["program"], "beta tests/first.rs",
        "{:#}",
        landing.report
    );
    assert_eq!(failure["test"], "first::one");
    assert_eq!(failure["head"], "fail");
    assert_eq!(failure["rolling"], "pass");
    assert_eq!(failure["cause"], "caused_by_change");
    let head = landing.report["head"].as_str().unwrap();
    for commit in [head, &base] {
        let alone = format!("{commit} test --locked -p beta --test first one -- --exact");
        assert!(fixture.runs().contains(&alone), "{:#?}", fixture.runs());
    }
}

#[test]
fn a_known_race_is_reported_and_does_not_hold() {
    let fixture = Fixture::new();
    let change = fixture.commit(
        "meet the race",
        &[(
            "crates/alpha/behaviour",
            "lib ok alpha::works\nlib racy known::race\n",
        )],
    );
    let landing = fixture.land(&[&change]);
    assert_eq!(
        landing.code,
        Some(0),
        "{:#}{}",
        landing.report,
        landing.stderr
    );
    assert_eq!(landing.report["status"], "landed");
    let races = landing.report["races"].as_array().unwrap();
    assert_eq!(races[0]["test"], "known::race");
    assert_eq!(races[0]["issue"], 42);
    assert_eq!(races[0]["head"], "pass");
    assert!(landing.report["failures"].as_array().unwrap().is_empty());
    // Met again from the stored result, it is reported again.
    let again = fixture.land(&[&change]);
    assert_eq!(again.report["races"][0]["issue"], 42, "{:#}", again.report);
}

#[test]
fn an_unlisted_flaky_test_holds_and_a_rerun_still_shows_it() {
    let fixture = Fixture::new();
    let change = fixture.commit(
        "flake",
        &[("crates/alpha/behaviour", "lib racy alpha::works\n")],
    );
    let landing = fixture.land(&["--check-only", &change]);
    assert_eq!(landing.report["status"], "held", "{}", landing.stderr);
    assert_eq!(landing.report["failures"][0]["cause"], "flaky");
    let again = fixture.land(&["--check-only", &change]);
    assert_eq!(
        again.report["earlier_failures"][0]["step"], "alpha-lib",
        "{:#}",
        again.report
    );
}

#[test]
fn a_hang_is_the_failure_of_the_named_test_program() {
    let fixture = Fixture::new();
    let base = fixture.origin_tip("rolling");
    let change = fixture.commit(
        "hang alpha",
        &[("crates/alpha/behaviour", "lib hang alpha::stuck\n")],
    );
    let started = Instant::now();
    let landing = fixture.land(&[&change]);
    assert!(
        started.elapsed() < Duration::from_secs(45),
        "{}",
        landing.stderr
    );
    assert_eq!(landing.report["status"], "held", "{}", landing.stderr);
    assert_eq!(fixture.origin_tip("rolling"), base);
    let failure = &landing.report["failures"][0];
    assert_eq!(
        failure["program"], "alpha unittests src/lib.rs",
        "{:#}",
        landing.report
    );
    assert_eq!(failure["test"], "alpha::stuck");
    assert_eq!(failure["head"], "hang");
    let check = &landing.report["checks"][2];
    assert_eq!(
        (&check["step"], &check["status"]),
        (&json!("alpha-lib"), &json!("timeout"))
    );
}

#[test]
fn a_process_a_check_leaves_behind_does_not_hold_the_report_open() {
    let fixture = Fixture::new();
    let change = fixture.commit(
        "leave a daemon",
        &[("crates/alpha/behaviour", "lib linger alpha::spawns\n")],
    );
    let started = Instant::now();
    let landing = fixture.land(&["--check-only", &change]);
    assert_eq!(landing.report["status"], "checked", "{}", landing.stderr);
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "{:?}",
        started.elapsed()
    );
}

#[test]
fn a_moved_rolling_starts_again_from_the_new_tip() {
    let fixture = Fixture::new();
    let change = fixture.commit("change alpha", &[GOOD]);
    fixture.move_rolling(1);
    let landing = fixture.land(&[&change]);
    assert_eq!(landing.report["status"], "landed", "{}", landing.stderr);
    assert_eq!(landing.report["attempts"], 2);
    let tip = fixture.origin_tip("rolling");
    let origin = fixture.path("origin.git");
    assert_eq!(git(&origin, &["show", &format!("{tip}:moved-1")]), "1");
    assert_eq!(git(&origin, &["rev-parse", &format!("{tip}^2")]), change);
}

#[test]
fn a_rolling_that_keeps_moving_gives_up() {
    let fixture = Fixture::new();
    let change = fixture.commit("change alpha", &[GOOD]);
    // Every attempt runs several test commands, so each one sees a new tip.
    fixture.move_rolling(100);
    let landing = fixture.land(&[&change]);
    assert_eq!(landing.code, Some(1), "{}", landing.stderr);
    assert_eq!(landing.report["status"], "rolling_moved");
    assert_eq!(landing.report["attempts"], 3);
    assert_eq!(
        git(
            &fixture.path("origin.git"),
            &["log", "-1", "--format=%an", "rolling"]
        ),
        "Other"
    );
}

#[test]
fn a_sensitive_path_needs_a_second_family_review_of_the_exact_commit() {
    let fixture = Fixture::new();
    let base = fixture.origin_tip("rolling");
    let change = fixture.commit(
        "open the fence",
        &[("crates/alpha/src/fence.rs", "// gate\n")],
    );
    let refused = fixture.land(&[&change]);
    assert_eq!(refused.code, Some(1), "{}", refused.stderr);
    assert_eq!(refused.report["status"], "review_required");
    assert_eq!(
        refused.report["review"]["paths"],
        json!(["crates/alpha/src/fence.rs"])
    );
    assert_eq!(refused.report["review"]["missing"], json!([change]));
    assert!(
        fixture.runs().is_empty(),
        "refuse before spending the checks"
    );

    // The same family, another commit's record and a rejection do not count.
    fixture.review(&change, "anthropic");
    assert_eq!(fixture.land(&[&change]).report["status"], "review_required");
    fs::remove_file(fixture.path(&format!("reviews/{change}.json"))).unwrap();
    fixture.review(&base, "openai");
    assert_eq!(fixture.land(&[&change]).report["status"], "review_required");
    write(
        &fixture.path(&format!("reviews/{change}.json")),
        &json!({"commit": change, "verdict": "rejected",
                "author_family": "anthropic", "reviewer_family": "openai"})
        .to_string(),
    );
    assert_eq!(fixture.land(&[&change]).report["status"], "review_required");
    assert_eq!(fixture.origin_tip("rolling"), base);

    fixture.review(&change, "openai");
    let landed = fixture.land(&[&change]);
    assert_eq!(landed.report["status"], "landed", "{:#}", landed.report);
}

#[test]
fn a_reviewer_of_the_authors_family_is_refused_and_content_can_be_sensitive() {
    let fixture = Fixture::new();
    let change = fixture.commit(
        "add a table\n\nCo-Authored-By: GPT <gpt@example.invalid>",
        &[("crates/alpha/src/lib.rs", "// CREATE TABLE t (id)\n")],
    );
    // The record claims another author, the commit's trailer says otherwise.
    fixture.review(&change, "openai");
    let refused = fixture.land(&["--check-only", &change]);
    assert_eq!(
        refused.report["status"], "review_required",
        "{:#}",
        refused.report
    );
    assert_eq!(
        refused.report["review"]["paths"],
        json!(["crates/alpha/src/lib.rs"])
    );
    // --check-only still runs the checks, so the review can follow them.
    assert!(!fixture.runs().is_empty());
}

#[test]
fn a_candidate_cannot_drop_its_own_review_requirement() {
    let fixture = Fixture::new();
    let mut weakened = plan(&fixture.path("mine"));
    weakened["land"]["review"]["paths"] = json!([]);
    let change = fixture.commit(
        "drop the gate",
        &[("scripts/seed/verify.json", &weakened.to_string())],
    );
    write(
        &fixture.path(&format!("mine/{change}.json")),
        &json!({"commit": change, "verdict": "accepted",
                "author_family": "anthropic", "reviewer_family": "openai"})
        .to_string(),
    );
    let refused = fixture.land(&[&change]);
    assert_eq!(
        refused.report["status"], "review_required",
        "{:#}",
        refused.report
    );
}

#[test]
fn an_author_family_must_be_one_that_is_declared() {
    let fixture = Fixture::new();
    let change = fixture.commit(
        "open the fence",
        &[("crates/alpha/src/fence.rs", "// gate\n")],
    );
    write(
        &fixture.path(&format!("reviews/{change}.json")),
        &json!({"commit": change, "verdict": "accepted",
                "author_family": "Anthropic", "reviewer_family": "anthropic"})
        .to_string(),
    );
    let refused = fixture.land(&["--check-only", &change]);
    assert_eq!(
        refused.report["status"], "review_required",
        "{:#}",
        refused.report
    );
}

#[test]
fn main_is_never_the_branch_it_lands_on() {
    let fixture = Fixture::new();
    let change = fixture.commit("change alpha", &[GOOD]);
    let main = fixture.origin_tip("main");
    let mut aimed = plan(&fixture.path("reviews"));
    aimed["land"]["branch"] = json!("main");
    write(
        &fixture.checkout().join("scripts/seed/verify.json"),
        &aimed.to_string(),
    );
    let refused = fixture.land(&[&change]);
    assert_eq!(refused.code, Some(2), "{:#}", refused.report);
    assert_eq!(fixture.origin_tip("main"), main);
    assert!(fixture.runs().is_empty());
}

#[test]
fn a_rule_for_a_path_outside_the_crates_runs_only_the_tests_it_names() {
    let fixture = Fixture::new();
    let change = fixture.commit("change a tool", &[("tools/build.sh", "true\n")]);
    let landing = fixture.land(&["--check-only", &change]);
    assert_eq!(
        names(&landing.report, "/checks", "step"),
        ["workspace", "quick", "alpha-lib"],
        "{}",
        landing.stderr
    );
}

#[test]
fn documentation_alone_runs_only_the_checks_that_read_it() {
    let fixture = Fixture::new();
    let change = fixture.commit("docs", &[("README.md", "read me again\n")]);
    let landing = fixture.land(&[&change]);
    assert_eq!(landing.report["status"], "landed", "{}", landing.stderr);
    assert_eq!(names(&landing.report, "/checks", "step"), ["docs"]);
    assert_eq!(landing.report["full"]["status"], "skipped");
    assert_eq!(fixture.runs().len(), 1, "{:#?}", fixture.runs());
}

#[test]
fn a_full_list_failure_names_the_commit_and_its_revert() {
    let fixture = Fixture::new();
    // gamma is not selected for an alpha change, so only the full list sees it.
    let checkout = fixture.checkout();
    write(
        &checkout.join("crates/gamma/behaviour"),
        "lib ok x::works\nlib broken-by x::later BREAKS\ndocs ok reads\n",
    );
    git(&checkout, &["commit", "-qam", "gamma reads alpha"]);
    git(&checkout, &["push", "-q", "origin", "work:rolling"]);
    let harmless = fixture.commit("harmless", &[("crates/alpha/src/a.rs", "// a\n")]);
    let breaking = fixture.commit("breaking", &[("crates/alpha/src/b.rs", "// BREAKS\n")]);
    let after = fixture.commit("after", &[("crates/alpha/src/c.rs", "// c\n")]);
    let landing = fixture.land(&[&harmless, &breaking, &after]);
    assert_eq!(
        landing.code,
        Some(3),
        "{:#}{}",
        landing.report,
        landing.stderr
    );
    assert_eq!(landing.report["status"], "landed_full_red");
    assert_eq!(landing.report["full"]["status"], "red");
    assert_eq!(
        landing.report["full"]["failures"][0]["cause"],
        "caused_by_change"
    );
    let revert = &landing.report["full"]["reverts"][0];
    assert_eq!(revert["commit"], breaking);
    let merge = landing.report["commits"][1]["merge"].as_str().unwrap();
    assert_eq!(
        revert["command"],
        format!("git revert -m 1 --no-edit {merge}")
    );
}

#[test]
fn a_bad_request_is_a_usage_error() {
    let fixture = Fixture::new();
    let output = fixture.command(&[]).output().unwrap();
    assert_eq!(output.status.code(), Some(2));
    let landing = fixture.land(&["no-such-commit"]);
    assert_eq!(landing.code, Some(2));
    assert_eq!(landing.report["status"], "error");
}
