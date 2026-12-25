pub const REVIEW_SCOPE_FUNCTIONS: &str = r#"scope_unavailable() { echo "scope: UNAVAILABLE: $1; no historical baseline is recorded for this source, so none is inferred. Review the source's commits (git show <commit>) and say this limit in the receipt."; }
landed_scope() {
  land=""
  for c in $(git rev-list --first-parent "$2"); do
    git merge-base --is-ancestor "$1" "$c" || break
    land=$c
  done
  [ -n "$land" ] || { scope_unavailable "no first-parent rolling commit contains the source"; return; }
  [ "$land" != "$(git rev-parse "$1^{commit}")" ] || { scope_unavailable "the source is on rolling's first-parent line itself (fast-forwarded or the tip)"; return; }
  [ "$(git rev-list --parents -n 1 "$land" | wc -w)" -eq 3 ] || { scope_unavailable "the source reached rolling without a two-parent landing merge"; return; }
  git merge-base --is-ancestor "$1" "$land^1"; rc=$?
  [ "$rc" -ne 0 ] || { scope_unavailable "the source was already on rolling before the first landing merge"; return; }
  [ "$rc" -eq 1 ] || { scope_unavailable "git merge-base --is-ancestor failed with exit $rc"; return; }
  bases=$(git merge-base --all "$land^1" "$1")
  [ -n "$bases" ] && [ "$(echo "$bases" | wc -l)" -eq 1 ] || { scope_unavailable "the accepted stack base is not a single commit"; return; }
  echo "scope: landed source; its accepted patch runs from stack base $bases (merge base of landing merge $land's first parent and the source) to the exact source tip $1; the patch below is: git diff $bases $1"
  [ "$(git rev-parse "$land^2")" = "$(git rev-parse "$1^{commit}")" ] || echo "note: the source landed through the descendant tip $(git rev-parse "$land^2"); only the commits up to the source tip are its patch"
  git diff --stat "$bases" "$1"
  git diff "$bases" "$1"
  echo "landing delta (publication evidence only, not the source patch): landing merge $land against its first parent"
  git diff --stat "$land^1" "$land"
}
conflict_scope() {
  echo "scope: merge-tree FAILED (conflicting merge): there is no aggregate delta. Below are the source's own non-merge commits (commits already on rolling are excluded) and its merge commits, each followed by its conflict resolution as a re-merge diff (git show --remerge-diff <merge>): removed lines are content the resolution dropped from the automatic merge, so a resolution that picked one parent's version of a file shows the other parent's edit being discarded. git show --cc is not that view: it omits a resolution equal to one parent's content. Rolling's own changes are not source changes."
  git log --no-merges --stat --format='commit %H %s' "$2..$1"
  echo "merge commits in the source:"
  for merge in $(git rev-list --merges "$2..$1"); do
    echo "merge $merge"
    if [ "$(git rev-list --parents -n 1 "$merge" | wc -w)" -ne 3 ]; then
      echo "resolution view UNAVAILABLE: merge $merge is not a two-parent merge and --remerge-diff supports only two-parent merges. Inspect git diff $merge^1 $merge (and ^2, ^3) and say this limit in the receipt."
    elif git show --remerge-diff --format= "$merge" >/dev/null 2>&1; then
      echo "resolution of $merge (git show --remerge-diff; empty means the automatic merge needed no manual change):"
      git show --remerge-diff --format= "$merge"
    else
      echo "resolution view UNAVAILABLE: this git lacks --remerge-diff (2.36 or newer). Inspect git diff $merge^1 $merge and git diff $merge^2 $merge and say this limit in the receipt."
    fi
  done
}
review_scope() {
  src=$(git rev-parse --verify "$1^{commit}") || { scope_unavailable "source $1 does not resolve to a commit"; return; }
  target=$(git rev-parse --verify "$2^{commit}") || { scope_unavailable "target $2 does not resolve to a commit"; return; }
  echo "scope endpoints (resolved once): source $src target $target"
  git merge-base --is-ancestor "$src" "$target"; rc=$?
  [ "$rc" -ne 0 ] || { landed_scope "$src" "$target"; return; }
  [ "$rc" -eq 1 ] || { scope_unavailable "git merge-base --is-ancestor failed with exit $rc"; return; }
  merged=$(git merge-tree --write-tree "$target" "$src" 2>/dev/null); rc=$?
  [ "$rc" -ne 1 ] || { conflict_scope "$src" "$target"; return; }
  [ "$rc" -eq 0 ] || { scope_unavailable "git merge-tree failed with exit $rc: $(git merge-tree --write-tree "$target" "$src" 2>&1 >/dev/null | head -n 3 | tr '\n' ' ')"; return; }
  tree=$(printf '%s\n' "$merged" | head -n 1)
  echo "scope: merge-tree delta of the source on top of $target"
  echo "synthesized tree: $tree; the patch below is: git diff $target $tree"
  git diff --stat "$target" "$tree"
  git diff "$target" "$tree"
}"#;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScopeBaseOrigin {
    Integration,
    RemoteHead,
    Conventional,
}

impl ScopeBaseOrigin {
    fn describe(self) -> &'static str {
        match self {
            Self::Integration => "the project's configured integration branch",
            Self::RemoteHead => "the remote default branch (origin/HEAD)",
            Self::Conventional => "the conventional default branch",
        }
    }
}

// #9413: `Explicit` carries the commit OID resolved once; the note hands only that OID to the shell.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReviewScopeBase {
    Rolling,
    Explicit {
        reference: String,
        oid: String,
        origin: ScopeBaseOrigin,
    },
}

const ROLLING_REF: &str = "origin/rolling";
const DISPLAY_REF_MAX: usize = 120;

// #9434: every read goes through the caller's bounded Git capture path, which kills and reaps a read that stalls; a failed or overrun read counts as "does not resolve".
pub type GitRead<'a> = dyn FnMut(&[&str]) -> Option<String> + 'a;

fn commit_oid(read: &mut GitRead<'_>, reference: &str) -> Option<String> {
    let oid = read(&[
        "rev-parse",
        "--verify",
        "--quiet",
        &format!("{reference}^{{commit}}"),
    ])?;
    (matches!(oid.len(), 40 | 64) && oid.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then_some(oid)
}

fn remote_head_reference(read: &mut GitRead<'_>) -> Option<String> {
    let full = read(&["symbolic-ref", "--quiet", "refs/remotes/origin/HEAD"])?;
    full.starts_with("refs/remotes/")
        .then_some(full)
        .filter(|name| name.len() > "refs/remotes/".len())
}

fn short_reference(full: &str) -> &str {
    full.strip_prefix("refs/remotes/")
        .or_else(|| full.strip_prefix("refs/heads/"))
        .unwrap_or(full)
}

fn plain_branch(branch: &str) -> bool {
    !branch.starts_with('-')
        && !branch.contains("..")
        && branch
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._/-".contains(&byte))
}

// #9413: a ref name is repository data, so it reaches the note only through this filter and never as shell text.
fn display_reference(reference: &str) -> String {
    reference
        .chars()
        .take(DISPLAY_REF_MAX)
        .map(|c| {
            if c.is_ascii_alphanumeric() || "._/@+-".contains(c) {
                c
            } else {
                '?'
            }
        })
        .collect()
}

fn explicit(full: &str, oid: String, origin: ScopeBaseOrigin) -> ReviewScopeBase {
    ReviewScopeBase::Explicit {
        reference: short_reference(full).to_string(),
        oid,
        origin,
    }
}

// #9413: origin/rolling wins when it resolves, so the RSI repository's own reviews never change; otherwise the first of the configured integration branch, origin/HEAD, then main/master that resolves, pinned to its commit OID.
// #9434: the configured branch is the branch as declared, `rolling` included: its local ref is the base when origin/rolling is absent, so a local integration branch is never skipped for the remote default one.
pub fn resolve_review_scope_base(
    read: &mut GitRead<'_>,
    configured_integration: Option<&str>,
) -> ReviewScopeBase {
    if commit_oid(read, ROLLING_REF).is_some() {
        return ReviewScopeBase::Rolling;
    }
    if let Some(branch) = configured_integration
        .map(str::trim)
        .filter(|branch| !branch.is_empty() && plain_branch(branch))
    {
        for full in [
            format!("refs/remotes/origin/{branch}"),
            format!("refs/heads/{branch}"),
        ] {
            if let Some(oid) = commit_oid(read, &full) {
                return explicit(&full, oid, ScopeBaseOrigin::Integration);
            }
        }
    }
    if let Some(full) = remote_head_reference(read)
        && let Some(oid) = commit_oid(read, &full)
    {
        return explicit(&full, oid, ScopeBaseOrigin::RemoteHead);
    }
    for full in [
        "refs/remotes/origin/main",
        "refs/heads/main",
        "refs/remotes/origin/master",
        "refs/heads/master",
    ] {
        if let Some(oid) = commit_oid(read, full) {
            return explicit(full, oid, ScopeBaseOrigin::Conventional);
        }
    }
    ReviewScopeBase::Rolling
}

pub fn review_scope_note(rev: &str) -> String {
    review_scope_note_for(rev, &ReviewScopeBase::Rolling)
}

pub fn review_scope_note_for(rev: &str, scope_base: &ReviewScopeBase) -> String {
    match scope_base {
        ReviewScopeBase::Rolling => review_scope_body(rev, ROLLING_REF),
        ReviewScopeBase::Explicit {
            reference,
            oid,
            origin,
        } => format!(
            "Review base (#9413): this repository has no origin/rolling, so the source's own change is measured against `{shown}`, chosen as {origin}, pinned at commit {oid}. \
             Wherever this review says origin/rolling (including the baseline), read commit {oid}; `review_scope` takes that exact OID and prints it. \
             No scoped-test plan is available for this repository: report scoped tests as not available, never as failed, and never end `blocked` only because origin/rolling is absent. \
             Your receipt must state that base (`{shown}` at {oid}) and that no scoped-test plan was available.\n{body}",
            shown = display_reference(reference),
            origin = origin.describe(),
            body = review_scope_body(rev, oid),
        ),
    }
}

fn review_scope_body(rev: &str, base: &str) -> String {
    format!(
        "Review scope (#1176, #1227): the source's own change is what it adds to {base}, never the difference between rolling's tip and the source. \
         Run this once in a shell inside the review sandbox, then `review_scope {rev} {base}`:\n\
         ```\n{REVIEW_SCOPE_FUNCTIONS}\n```\n\
         It resolves the source and {base} to commit OIDs once, prints them, and uses only those OIDs afterwards, so a later move of the local ref cannot change the target. \
         It picks the case itself. (1) Source not yet on rolling and merging cleanly: the merge-tree delta, exact for any ancestry; it prints the synthesized tree OID, the stat and the full patch (`git diff <target> <tree>`), which is the exact source diff to review. \
         (2) Source already an ancestor of {base}: merge-tree would show an empty delta, so the script finds the landing merge (the first first-parent rolling commit that contains the source) and prints the stat and full patch from the accepted stack base (the merge base of that merge's first parent and the source) to the exact source tip; \
         the landing merge's own delta stat is printed after it as publication evidence, never as the source patch, and a landing through a descendant tip says so; \
         a source that was fast-forwarded, is the tip, has no two-parent landing merge or has no single stack base prints `scope: UNAVAILABLE`: report that limit and never substitute a guessed baseline, a larger landing patch or an empty one. \
         (3) The merge-tree command exits 1 on a conflict: there is no aggregate delta; the script lists the source's own non-merge commits (anything already on rolling is excluded) and its merge commits, each followed by its resolution as a `git show --remerge-diff` re-merge diff (removed lines are content the resolution dropped, including a choice of one parent's version, which `git show --cc` hides); an octopus merge, or a git older than 2.36, prints `resolution view UNAVAILABLE` with the limit and plain parent diffs to read instead. \
         (4) Any other git failure, such as merge-tree refusing unrelated histories (exit 128) or a failing ancestry check, prints `scope: UNAVAILABLE` with git's diagnostic: report that limit; it is not a conflict. \
         Never use `git diff {base} {rev}`, `git diff {base}..{rev}` or the three-dot form `git diff {base}...{rev}` as the source's change: \
         {base} may hold newer commits that show as reverted by the source, and a source that merged rolling can carry rolling-side content in the three-dot diff. \
         Do not report such hunks as source changes."
    )
}

#[cfg(test)]
mod tests {
    use super::{
        REVIEW_SCOPE_FUNCTIONS, ReviewScopeBase, ScopeBaseOrigin, resolve_review_scope_base,
        review_scope_note, review_scope_note_for,
    };
    use std::path::Path;
    use std::process::Command;

    fn git(dir: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .current_dir(dir)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()
            .expect("git runs");
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    fn commit(dir: &Path, name: &str) -> String {
        std::fs::write(dir.join(name), format!("{name}\n")).expect("write file");
        git(dir, &["add", name]);
        git(dir, &["commit", "-q", "-m", name]);
        git(dir, &["rev-parse", "HEAD"])
    }

    fn repository(branch: &str) -> (tempfile::TempDir, std::path::PathBuf) {
        let root = tempfile::tempdir().expect("fixture dir");
        let dir = root.path().join("repository");
        std::fs::create_dir(&dir).expect("repository dir");
        git(&dir, &["init", "-q", "-b", branch]);
        commit(&dir, "base.txt");
        (root, dir)
    }

    fn expect(dir: &Path, reference: &str, origin: ScopeBaseOrigin) -> ReviewScopeBase {
        ReviewScopeBase::Explicit {
            reference: reference.to_string(),
            oid: git(dir, &["rev-parse", &format!("{reference}^{{commit}}")]),
            origin,
        }
    }

    // #9434: the tests supply their own reader; production passes the store's bounded Git capture.
    fn resolve(dir: &Path, declared: Option<&str>) -> ReviewScopeBase {
        let mut read = |args: &[&str]| -> Option<String> {
            let output = Command::new("git")
                .current_dir(dir)
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .args(args)
                .output()
                .expect("git runs");
            output
                .status
                .success()
                .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
        };
        resolve_review_scope_base(&mut read, declared)
    }

    #[test]
    fn scope_note_uses_requested_revision_and_includes_scope_recipe() {
        let revision = "0123456789abcdef0123456789abcdef01234567";
        let note = review_scope_note(revision);
        assert!(note.contains(&format!("review_scope {revision} origin/rolling")));
        assert!(note.contains("review_scope() {"));
        assert!(note.contains("git merge-tree --write-tree"));
        assert!(note.contains("scope: UNAVAILABLE"));
    }

    #[test]
    fn rolling_scope_note_is_byte_identical_to_the_pre_9413_note() {
        let golden = include_str!("../tests/golden/review_scope_rolling.txt");
        assert_eq!(review_scope_note("{REV}"), golden);
        assert_eq!(
            review_scope_note_for("{REV}", &ReviewScopeBase::Rolling),
            golden
        );
    }

    #[test]
    fn resolved_rolling_wins_over_every_other_base() {
        let (_root, dir) = repository("main");
        let tip = git(&dir, &["rev-parse", "HEAD"]);
        git(&dir, &["update-ref", "refs/remotes/origin/rolling", &tip]);
        git(&dir, &["update-ref", "refs/remotes/origin/develop", &tip]);
        assert_eq!(resolve(&dir, Some("develop")), ReviewScopeBase::Rolling);
    }

    #[test]
    fn configured_integration_branch_is_the_first_fallback() {
        let (_root, dir) = repository("main");
        let tip = git(&dir, &["rev-parse", "HEAD"]);
        git(&dir, &["update-ref", "refs/remotes/origin/develop", &tip]);
        git(&dir, &["update-ref", "refs/remotes/origin/trunk", &tip]);
        git(
            &dir,
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/trunk",
            ],
        );
        assert_eq!(
            resolve(&dir, Some("develop")),
            expect(&dir, "origin/develop", ScopeBaseOrigin::Integration)
        );
    }

    #[test]
    fn a_configured_branch_that_does_not_resolve_falls_through() {
        let (_root, dir) = repository("main");
        assert_eq!(
            resolve(&dir, Some("gone")),
            expect(&dir, "main", ScopeBaseOrigin::Conventional)
        );
    }

    // #9434: a declared `rolling` is the declared integration branch, so its local ref is the base even when origin/HEAD points elsewhere.
    #[test]
    fn a_declared_rolling_branch_with_no_remote_ref_reads_local_rolling() {
        let (_root, dir) = repository("main");
        git(&dir, &["checkout", "-q", "-b", "rolling"]);
        let rolling = commit(&dir, "rolling.txt");
        git(&dir, &["checkout", "-q", "main"]);
        let main = git(&dir, &["rev-parse", "main"]);
        assert_ne!(main, rolling);
        git(&dir, &["update-ref", "refs/remotes/origin/main", &main]);
        git(
            &dir,
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/main",
            ],
        );
        let resolved = resolve(&dir, Some("rolling"));
        assert!(
            matches!(&resolved, ReviewScopeBase::Explicit { reference, oid, origin }
                if reference == "rolling" && *oid == rolling && *origin == ScopeBaseOrigin::Integration),
            "{resolved:?}"
        );
        let note = review_scope_note_for("0123456789abcdef0123456789abcdef01234567", &resolved);
        assert!(
            note.contains(&format!("pinned at commit {rolling}")),
            "{note}"
        );
        assert!(!note.contains(&main), "{note}");
    }

    #[test]
    fn remote_default_branch_is_the_second_fallback() {
        let (_root, dir) = repository("main");
        let tip = git(&dir, &["rev-parse", "HEAD"]);
        git(&dir, &["update-ref", "refs/remotes/origin/trunk", &tip]);
        git(
            &dir,
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/trunk",
            ],
        );
        assert_eq!(
            resolve(&dir, None),
            expect(&dir, "origin/trunk", ScopeBaseOrigin::RemoteHead)
        );
    }

    #[test]
    fn main_is_the_third_fallback() {
        let (_root, dir) = repository("main");
        assert_eq!(
            resolve(&dir, None),
            expect(&dir, "main", ScopeBaseOrigin::Conventional)
        );
    }

    #[test]
    fn master_is_the_last_fallback() {
        let (_root, dir) = repository("master");
        assert_eq!(
            resolve(&dir, None),
            expect(&dir, "master", ScopeBaseOrigin::Conventional)
        );
    }

    #[test]
    fn a_repository_with_no_known_base_keeps_the_rolling_note() {
        let (_root, dir) = repository("work");
        assert_eq!(resolve(&dir, None), ReviewScopeBase::Rolling);
    }

    fn run_scope(dir: &Path, source: &str, target: &str) -> String {
        let script = format!("{REVIEW_SCOPE_FUNCTIONS}\nreview_scope {source} {target} 2>&1");
        let output = Command::new("sh")
            .current_dir(dir)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .args(["-c", &script])
            .output()
            .expect("sh runs");
        String::from_utf8_lossy(&output.stdout).to_string()
    }

    #[test]
    fn a_main_only_repository_scope_note_names_the_main_oid_as_base() {
        let (_root, dir) = repository("main");
        let main_oid = git(&dir, &["rev-parse", "main"]);
        git(&dir, &["checkout", "-q", "-b", "feature"]);
        let source = commit(&dir, "feature.txt");
        let base = resolve(&dir, None);
        let note = review_scope_note_for(&source, &base);
        assert!(note.contains("no origin/rolling"), "{note}");
        assert!(note.contains("No scoped-test plan is available"), "{note}");
        assert!(
            note.contains(&format!("pinned at commit {main_oid}")),
            "{note}"
        );
        assert!(
            note.contains(&format!("review_scope {source} {main_oid}")),
            "{note}"
        );
        let printed = run_scope(&dir, &source, &main_oid);
        assert!(
            printed.contains(&format!("source {source} target {main_oid}")),
            "{printed}"
        );
        assert!(printed.contains("feature.txt"), "{printed}");
        assert!(!printed.contains("scope: UNAVAILABLE"), "{printed}");
    }

    #[test]
    fn the_note_keeps_the_pinned_oid_after_the_ref_moves() {
        let (_root, dir) = repository("main");
        let pinned = git(&dir, &["rev-parse", "main"]);
        git(&dir, &["checkout", "-q", "-b", "feature"]);
        let source = commit(&dir, "feature.txt");
        let base = resolve(&dir, None);
        git(&dir, &["checkout", "-q", "main"]);
        let moved = commit(&dir, "later.txt");
        assert_ne!(pinned, moved);
        let note = review_scope_note_for(&source, &base);
        assert!(
            note.contains(&format!("review_scope {source} {pinned}")),
            "{note}"
        );
        assert!(!note.contains(&moved), "{note}");
        let printed = run_scope(&dir, &source, &pinned);
        assert!(printed.contains(&format!("target {pinned}")), "{printed}");
        assert!(!printed.contains("later.txt"), "{printed}");
    }

    #[test]
    fn a_ref_name_with_shell_metacharacters_never_reaches_the_command() {
        let (_root, dir) = repository("main");
        let tip = git(&dir, &["rev-parse", "HEAD"]);
        git(
            &dir,
            &["update-ref", "refs/remotes/origin/release;id", &tip],
        );
        git(
            &dir,
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/release;id",
            ],
        );
        git(&dir, &["checkout", "-q", "-b", "feature"]);
        let source = commit(&dir, "feature.txt");
        let base = resolve(&dir, None);
        assert!(
            matches!(&base, ReviewScopeBase::Explicit { oid, origin, .. }
                if *oid == tip && *origin == ScopeBaseOrigin::RemoteHead),
            "{base:?}"
        );
        let note = review_scope_note_for(&source, &base);
        assert!(!note.contains("release;id"), "{note}");
        assert!(note.contains("origin/release?id"), "{note}");
        assert!(
            note.contains(&format!("review_scope {source} {tip}")),
            "{note}"
        );
    }

    #[test]
    fn the_explicit_base_round_trips_through_json() {
        let (_root, dir) = repository("main");
        let base = resolve(&dir, None);
        let json = serde_json::to_string(&base).expect("serializes");
        assert_eq!(
            serde_json::from_str::<ReviewScopeBase>(&json).expect("parses"),
            base
        );
    }
}
