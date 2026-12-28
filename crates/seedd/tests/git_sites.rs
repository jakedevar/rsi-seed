//! #9533. Inventory direct git and shell constructors by production function
//! and count, across the kept crates too. This is a source tripwire, not a
//! call graph. Revisit the reasons when wiring a new subsystem into seedd.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use syn::visit::{self, Visit};

// (crate/src-relative site, count, route or reason it cannot run daemon git).
const SITES: &[(&str, usize, &str)] = &[
    (
        "rsi-tui-base/git_gutter.rs:run_git_diff",
        1,
        "terminal editor diff gutter, outside the daemon dependency tree",
    ),
    (
        "rsi/todo_run.rs:cd_command",
        1,
        "terminal todo runner's fixed cd and pwd builtins",
    ),
    (
        "rsi/todo_run.rs:run_plan",
        1,
        "operator shell steps in the terminal todo runner, never run by seedd",
    ),
    (
        "rsi-worker-fence/landlock.rs:confine_scoped",
        1,
        "rebuild of the worker scope launcher, no daemon git",
    ),
    (
        "rsid-providers/worker_isolation.rs:scoped",
        1,
        "rebuild of the canary worker scope launcher",
    ),
    (
        "rsid-ops/build_budget.rs:recording_command",
        1,
        "build job wrapper, no job runner in seedd",
    ),
    (
        "rsid-store/test_support.rs:fixture_git",
        1,
        "lib.rs gates the entire file on test or test-seam",
    ),
    (
        "seedd/daemon_git.rs:harden_scope",
        1,
        "macOS git arguments for the hardener only, never spawned",
    ),
    (
        "seedd/daemon_git.rs:isolated_git",
        1,
        "startup and config queries with explicit executable and child confinement",
    ),
    (
        "seedd/probation_gate.rs:init_canary_git_repo",
        1,
        "standalone --probation-gate scratch canary repo init with env_clear",
    ),
    (
        "rsid-store/sandbox/git_worktree.rs:git_command",
        1,
        "prepare_daemon_git",
    ),
    (
        "rsid-store/sandbox/git_worktree.rs:advisory_git_command",
        1,
        "prepare_daemon_git",
    ),
    (
        "rsid-store/sandbox/custody.rs:git_command",
        1,
        "prepare_daemon_git",
    ),
    (
        "rsid-core/git_worker_identity.rs:fallback",
        1,
        "identity_hook before spawn",
    ),
    (
        "rsi-worker-fence/canary.rs:git_text",
        1,
        "setup and verification use the unscoped hook",
    ),
    (
        "rsid-core/sandbox_git/worker_exec.rs:repo_probe",
        1,
        "run_probe_reading hook on the confined thread",
    ),
    (
        "rsid-core/sandbox_git/worker_exec/exec_fence.rs:exec_path",
        1,
        "same probe hook",
    ),
    (
        "rsid-core/sandbox_git/hook_isolation.rs:command",
        1,
        "same probe hook, no trusted hook directory here",
    ),
    (
        "rsid-core/sandbox_git/hook_isolation.rs:host_git_report",
        2,
        "host diagnostic unused, queries would use run_probe",
    ),
    (
        "rsid-core/sandbox_git.rs:configured_ssh_command",
        1,
        "explicit GIT_SSH_COMMAND precludes the lookup",
    ),
    (
        "rsi-worker-fence/canary.rs:execute",
        1,
        "fixed linked worker payload under worker fence, deliberately tests worker git",
    ),
    (
        "rsi-worker-fence/canary.rs:execute_private",
        1,
        "fixed private worker payload under worker fence",
    ),
    (
        "rsi-worker-fence/landlock/mounts.rs:probe",
        1,
        "fixed shell colon builtin for the mount namespace probe, no git",
    ),
    (
        "rsi-common/custody_scan.rs:probe_git",
        1,
        "agent command guard, no agent tools",
    ),
    (
        "rsi-common/harness_source_digest.rs:git",
        1,
        "build digest, no runtime rebuild path",
    ),
    ("rsi-common/spill.rs:run_wrapped", 2, "spill CLI only"),
    (
        "rsid-core/efficiency_publications.rs:git_output",
        1,
        "efficiency reports not served",
    ),
    (
        "rsid-harness/skills.rs:run_git",
        1,
        "Harness skills not wired",
    ),
    (
        "rsid-ops/integration/git.rs:command_with_config",
        1,
        "no integration or merge queue",
    ),
    (
        "rsid-ops/project_files.rs:run_git_under",
        1,
        "no project file enumeration",
    ),
    (
        "rsid-ops/repo_guard_call.rs:tree_of",
        1,
        "no repository guard launcher",
    ),
    (
        "rsid-ops/repo_maintenance.rs:run_git",
        1,
        "no repository maintenance",
    ),
    (
        "rsid-ops/sandbox_private.rs:git",
        1,
        "no private sandbox reclaim or publication",
    ),
    (
        "rsid-providers/context_pipeline.rs:gather_git_log",
        1,
        "no ContextPipeline assembly on the CLI provider path",
    ),
    (
        "rsid-providers/harness_tools/custody_guard.rs:disarm_worker_config",
        1,
        "Harness tools not served, shadow command only",
    ),
    (
        "rsid-store/sandbox/execution_scratch.rs:sandbox_git_environment",
        1,
        "only seed_target_from_pool, no target pool",
    ),
    (
        "rsid-store/sandbox/git_worktree/pinned_sandbox.rs:command",
        1,
        "pinned settlement inspection not served",
    ),
    (
        "rsid-store/sandbox/reclaim.rs:settlement_source_is_kept",
        1,
        "no absent-root adoption",
    ),
    (
        "rsid-store/sandbox/reclaim.rs:git_stdout",
        1,
        "no absent-root adoption",
    ),
    (
        "rsid-store/sandbox/reclaim.rs:prove_absent_root_fresh",
        4,
        "no absent-root adoption",
    ),
];

fn test_only(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|attr| {
        if attr.path().is_ident("test") {
            return true;
        }
        let syn::Meta::List(list) = &attr.meta else {
            return false;
        };
        if !list.path.is_ident("cfg") {
            return false;
        }
        let condition = list.tokens.to_string().replace(' ', "");
        condition == "test"
            || condition.starts_with("all(test,")
            || condition == "any(test,feature=\"test-seam\")"
    })
}

#[derive(Default)]
struct Scan {
    function: String,
    sites: BTreeMap<String, usize>,
    aliases: Aliases,
    programs: BTreeSet<String>,
}

// Collect file-local imports and type aliases before the sites that use
// them. This remains a syntax check, without cross-file type resolution.
#[derive(Default)]
struct Aliases(BTreeSet<String>);

impl<'a> Visit<'a> for Aliases {
    fn visit_item_type(&mut self, item: &'a syn::ItemType) {
        if let syn::Type::Path(p) = item.ty.as_ref()
            && p.path
                .segments
                .last()
                .is_some_and(|s| s.ident.to_string().ends_with("Command"))
        {
            self.0.insert(item.ident.to_string());
        }
    }
    fn visit_use_rename(&mut self, item: &'a syn::UseRename) {
        if item.ident == "Command" {
            self.0.insert(item.rename.to_string());
        }
    }
}

fn relevant(arg: &syn::Expr, programs: &BTreeSet<String>) -> bool {
    match arg {
        syn::Expr::Lit(lit) => {
            let syn::Lit::Str(value) = &lit.lit else {
                return false;
            };
            let value = value.value();
            let file = value.rsplit('/').next().unwrap_or_default();
            matches!(
                file,
                "git" | "sh" | "bash" | "dash" | "zsh" | "ksh" | "fish" | "timeout" | "env"
            ) || file.starts_with("git-")
        }
        syn::Expr::Reference(r) => relevant(&r.expr, programs),
        syn::Expr::Paren(p) => relevant(&p.expr, programs),
        syn::Expr::Path(p) => p.path.segments.last().is_some_and(|s| {
            let name = s.ident.to_string().to_ascii_lowercase();
            name.contains("git")
                || name.contains("shell")
                || programs.contains(&s.ident.to_string())
        }),
        syn::Expr::Field(f) => matches!(&f.member, syn::Member::Named(name) if name == "git"),
        syn::Expr::MethodCall(m) => {
            m.method == "get_program"
                || (m.method == "join" && m.args.iter().any(|arg| relevant(arg, programs)))
                || (matches!(
                    m.method.to_string().as_str(),
                    "as_os_str" | "as_ref" | "clone" | "to_owned"
                ) && relevant(&m.receiver, programs))
        }
        syn::Expr::Call(c) => {
            relevant(&c.func, programs) || c.args.iter().any(|arg| relevant(arg, programs))
        }
        _ => false,
    }
}

impl<'a> Visit<'a> for Scan {
    fn visit_item_mod(&mut self, item: &'a syn::ItemMod) {
        if !test_only(&item.attrs) {
            visit::visit_item_mod(self, item);
        }
    }

    fn visit_item_fn(&mut self, item: &'a syn::ItemFn) {
        if test_only(&item.attrs) {
            return;
        }
        let was = std::mem::replace(&mut self.function, item.sig.ident.to_string());
        let outer = std::mem::take(&mut self.programs);
        visit::visit_item_fn(self, item);
        self.programs = outer;
        self.function = was;
    }

    fn visit_impl_item_fn(&mut self, item: &'a syn::ImplItemFn) {
        if test_only(&item.attrs) {
            return;
        }
        let was = std::mem::replace(&mut self.function, item.sig.ident.to_string());
        let outer = std::mem::take(&mut self.programs);
        visit::visit_impl_item_fn(self, item);
        self.programs = outer;
        self.function = was;
    }

    fn visit_expr_closure(&mut self, closure: &'a syn::ExprClosure) {
        // A path passed through a closure can be the resolved git binary
        // (host_git_report). Account for each such dynamic launch.
        let outer = self.programs.clone();
        for pat in &closure.inputs {
            if let syn::Pat::Ident(binding) = pat {
                self.programs.insert(binding.ident.to_string());
            }
        }
        visit::visit_expr_closure(self, closure);
        self.programs = outer;
    }

    fn visit_local(&mut self, local: &'a syn::Local) {
        if let syn::Pat::Ident(binding) = &local.pat
            && let Some(init) = &local.init
            && relevant(&init.expr, &self.programs)
        {
            self.programs.insert(binding.ident.to_string());
        }
        visit::visit_local(self, local);
    }

    fn visit_expr_call(&mut self, call: &'a syn::ExprCall) {
        if let syn::Expr::Path(p) = call.func.as_ref()
            && p.path.segments.last().is_some_and(|s| s.ident == "new")
            && let Some(owner) = p.path.segments.iter().rev().nth(1)
            && (owner.ident.to_string().ends_with("Command")
                || self.aliases.0.contains(&owner.ident.to_string()))
            && call
                .args
                .first()
                .is_some_and(|arg| relevant(arg, &self.programs))
        {
            *self.sites.entry(self.function.clone()).or_default() += 1;
        }
        visit::visit_expr_call(self, call);
    }

    fn visit_macro(&mut self, mac: &'a syn::Macro) {
        // Macros are token trees to syn, including commands inside select!.
        let text = mac.tokens.to_string().replace(' ', "");
        for program in [
            "git",
            "sh",
            "bash",
            "dash",
            "/bin/sh",
            "/bin/bash",
            "/usr/bin/git",
        ] {
            let count = text.matches(&format!("Command::new(\"{program}\"")).count();
            if count != 0 {
                *self.sites.entry(self.function.clone()).or_default() += count;
            }
        }
    }
}

fn scan(source: &str) -> BTreeMap<String, usize> {
    let file = syn::parse_file(source).expect("parse command sites");
    let mut scan = Scan::default();
    if !test_only(&file.attrs) {
        scan.aliases.visit_file(&file);
        scan.visit_file(&file);
    }
    scan.sites
}

fn walk(root: &Path, dir: &Path, found: &mut BTreeMap<String, usize>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        let kind = entry.file_type().unwrap();
        if kind.is_dir() && entry.file_name() != "tests" {
            walk(root, &path, found);
        } else if kind.is_file() && path.extension().is_some_and(|ext| ext == "rs") {
            let name = path
                .strip_prefix(root)
                .unwrap()
                .to_str()
                .unwrap()
                .replace("/src/", "/");
            if name.ends_with("_tests.rs")
                || name.ends_with("/tests.rs")
                || matches!(
                    name.as_str(),
                    "rsi-common/custody_scan_fixtures.rs"
                        | "rsid-core/sandbox_git/fake_hub.rs"
                        | "rsid-core/sandbox_git/forged_commit_graph.rs"
                )
            {
                continue; // Out-of-line fixtures gated by test or test-seam.
            }
            let source = std::fs::read_to_string(&path).unwrap();
            if !source.contains("Command") || !source.contains("new") {
                continue;
            }
            for (function, count) in scan(&source) {
                found.insert(format!("{name}:{function}"), count);
            }
        }
    }
}

#[test]
fn every_daemon_git_constructor_is_accounted_for() {
    let root = Path::new(rsi_common::manifest_dir!()).parent().unwrap();
    let mut found = BTreeMap::new();
    for entry in std::fs::read_dir(root).unwrap() {
        let src = entry.unwrap().path().join("src");
        if src.is_dir() {
            walk(root, &src, &mut found);
        }
    }
    let mut drift = Vec::new();
    for &(site, count, reason) in SITES {
        assert!(!reason.is_empty());
        let actual = found.remove(site).unwrap_or_default();
        if actual != count {
            drift.push(format!("{site} expected {count}, found {actual}"));
        }
    }
    assert!(
        found.is_empty() && drift.is_empty(),
        "route new git through daemon_git and re-audit stale entries: {found:?} {drift:?}"
    );
}

#[test]
fn the_scan_sees_multiline_and_shell_launches_but_skips_test_code() {
    let found = scan(
        r#"
        fn direct() { std::process::Command ::
            new( "git" ).arg("status"); }
        fn shell() { tokio::process::Command::new("/bin/sh").args(["-c","git status"]); }
        fn nested() { select! { _ = Command::new("git").output() => {} } }
        fn variable() { let prog = "git"; Command::new(prog); }
        fn wrapped() { Builder::new(OsStr::new("git")); }
        fn joined() { Launch::new(dir.join("git")); }
        type Builder = std::process::Command;
        use tokio::process::Command as Launch;
        #[cfg(test)] mod tests { fn fixture() { Command::new("git"); } }
    "#,
    );
    for name in ["direct", "shell", "nested", "variable", "wrapped", "joined"] {
        assert_eq!(found.get(name), Some(&1));
    }
    assert_eq!(found.len(), 6);
}
