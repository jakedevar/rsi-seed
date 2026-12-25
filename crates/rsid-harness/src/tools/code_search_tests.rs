use super::*;
use crate::tools::ToolPolicy;
use serde_json::json;

/// A small repository: a definition, two callers in other files, a doc and an
/// agent prompt that repeat the wording, an ignored build directory.
fn repo() -> tempfile::TempDir {
    let dir = crate::test_support::disk_backed_tempdir("session-harness-code-search-");
    let root = dir.path();
    let write = |path: &str, content: &str| {
        let full = root.join(path);
        std::fs::create_dir_all(full.parent().unwrap()).unwrap();
        std::fs::write(full, content).unwrap();
    };
    write(".git/config", "spawn_polling_loop in git\n");
    write(".gitignore", "build/\n");
    write(
        "src/poller.rs",
        "use std::time::Duration;\n\
         \n\
         /// Starts the background poll.\n\
         pub fn spawn_polling_loop(interval: Duration) {\n\
         \x20   let _ = interval;\n\
         }\n",
    );
    write(
        "src/main.rs",
        "mod poller;\n\
         fn main() {\n\
         \x20   poller::spawn_polling_loop(std::time::Duration::from_secs(1));\n\
         }\n",
    );
    write(
        "src/daemon.rs",
        "pub fn start() {\n\
         \x20   crate::poller::spawn_polling_loop(Default::default());\n\
         }\n",
    );
    write(
        "docs/polling.md",
        "The spawn polling loop starts the polling loop: spawn_polling_loop spawns polling.\n",
    );
    write(
        "AGENTS.md",
        "Agents: spawn polling loop, spawn polling loop, spawn polling loop.\n",
    );
    write("build/out.rs", "fn spawn_polling_loop() {}\n");
    dir
}

async fn search(dir: &Path, args: serde_json::Value) -> ToolResult {
    CodeSearchTool.execute(args, dir).await
}

/// Paths of the file blocks, in output order.
fn file_blocks(output: &str) -> Vec<&str> {
    output
        .lines()
        .filter(|line| {
            !line.starts_with('[')
                && !line.starts_with("code_search:")
                && !line.starts_with("--")
                && !line.starts_with(|c: char| c.is_ascii_digit())
        })
        .map(|line| line.split(" [").next().unwrap())
        .collect()
}

#[tokio::test]
async fn one_call_runs_every_kind_and_groups_hits_by_file() {
    let repo = repo();
    let result = search(
        repo.path(),
        json!({"queries": [
            {"query": "spawn_polling_loop", "kind": "symbol"},
            {"query": "poller", "kind": "file"},
            {"query": "fn start", "kind": "regex"},
            "background poll interval"
        ]}),
    )
    .await;
    assert!(result.success, "{:?}", result.error_msg);
    let out = &result.output;
    let mut lines = out.lines();
    assert_eq!(
        lines.next(),
        Some("code_search: 4 queries, 6 files searched")
    );
    assert_eq!(
        lines.next(),
        Some("[1] symbol \"spawn_polling_loop\": 4 shown of 4 matching lines, 1 defining")
    );
    assert_eq!(
        lines.next(),
        Some("[2] file \"poller\": 1 shown of 1 matching files")
    );
    assert_eq!(
        lines.next(),
        Some("[3] regex \"fn start\": 1 shown of 1 matching lines")
    );
    assert!(
        lines
            .next()
            .unwrap()
            .starts_with("[4] text \"background poll interval\": "),
        "{out}"
    );
    // The definition ranks first; its file carries the file-name tag too, and
    // the ignored build/ copy is not searched.
    let files = file_blocks(out);
    assert_eq!(files[0], "src/poller.rs", "{out}");
    assert!(out.contains("src/poller.rs [2]\n"), "{out}");
    assert!(
        out.contains("2-\n3:[4] /// Starts the background poll.\n4:[1] pub fn spawn_polling_loop(interval: Duration) {"),
        "{out}"
    );
    assert!(out.contains("1:[3] pub fn start() {"), "{out}");
    assert!(!out.contains("build/"), "{out}");
    // Callers in both other files are listed under the symbol query.
    for caller in ["src/main.rs", "src/daemon.rs"] {
        assert!(files.contains(&caller), "{caller}: {out}");
    }
}

#[tokio::test]
async fn definitions_and_code_outrank_docs_and_agent_prompts() {
    let repo = repo();
    let result = search(
        repo.path(),
        json!({"queries": ["spawn polling loop"], "per_query": 10}),
    )
    .await;
    assert!(result.success, "{:?}", result.error_msg);
    let files = file_blocks(&result.output);
    assert_eq!(files[0], "src/poller.rs", "{}", result.output);
    let doc = files.iter().position(|f| *f == "docs/polling.md").unwrap();
    let prompt = files.iter().position(|f| *f == "AGENTS.md").unwrap();
    for code in ["src/main.rs", "src/daemon.rs"] {
        let at = files.iter().position(|f| f == &code).unwrap();
        assert!(at < doc && at < prompt, "{code}: {}", result.output);
    }
}

#[tokio::test]
async fn absent_identifiers_are_named_and_parts_still_search() {
    let repo = repo();
    let result = search(
        repo.path(),
        json!({"queries": [
            "spawn_polling_worker",
            {"query": "pm_seat_blocked", "kind": "symbol"},
            {"query": "zz_absent_[0-9]", "kind": "regex"},
            {"query": "nothing_here.rs", "kind": "file"}
        ]}),
    )
    .await;
    assert!(result.success, "{:?}", result.error_msg);
    let out = &result.output;
    // The whole word occurs nowhere: the line says so, and its parts
    // (`spawn`, `polling`, `worker`) still find the nearest code.
    assert!(
        out.contains("[1] text \"spawn_polling_worker\": ")
            && out.contains("; no exact match: spawn_polling_worker"),
        "{out}"
    );
    assert_eq!(file_blocks(out)[0], "src/poller.rs", "{out}");
    assert!(
        out.contains("[2] symbol \"pm_seat_blocked\": no exact match\n"),
        "{out}"
    );
    assert!(
        out.contains("[3] regex \"zz_absent_[0-9]\": no match\n"),
        "{out}"
    );
    assert!(
        out.contains("[4] file \"nothing_here.rs\": no match\n"),
        "{out}"
    );
}

#[tokio::test]
async fn a_text_query_abstains_when_no_line_holds_half_its_words() {
    let dir = crate::test_support::disk_backed_tempdir("session-harness-code-search-");
    for (name, word) in [
        ("a.rs", "alphaword"),
        ("b.rs", "betaword"),
        ("c.rs", "gammaword"),
    ] {
        std::fs::write(dir.path().join(name), format!("// {word}\n")).unwrap();
    }
    std::fs::write(dir.path().join("d.rs"), "// unrelated\n").unwrap();
    let result = search(
        dir.path(),
        json!({"queries": ["alphaword betaword gammaword"]}),
    )
    .await;
    assert!(result.success, "{:?}", result.error_msg);
    assert!(
        result.output.contains(
            "0 shown of 3 matching lines; no confident match (no line holds half the query's words)"
        ),
        "{}",
        result.output
    );
    assert!(file_blocks(&result.output).is_empty(), "{}", result.output);
}

#[tokio::test]
async fn the_size_limit_is_never_exceeded() {
    let dir = crate::test_support::disk_backed_tempdir("session-harness-code-search-");
    for n in 0..60 {
        let body: String = (0..40)
            .map(|line| format!("fn needle_{n}_{line}() {{ needle(); haystack(); }}\n"))
            .collect();
        std::fs::write(dir.path().join(format!("f{n:02}.rs")), body).unwrap();
    }
    let queries: Vec<serde_json::Value> = (0..8)
        .map(|n| json!({"query": format!("needle haystack {n} {}", "word ".repeat(30)), "kind": "text"}))
        .collect();
    let args = json!({"queries": queries, "per_query": 20, "context": 4, "max_bytes": 2000});
    let result = search(dir.path(), args.clone()).await;
    assert!(result.success, "{:?}", result.error_msg);
    assert!(result.output.len() <= 2000, "{}", result.output.len());
    assert!(
        result.output.contains("[size limit 2000 bytes: "),
        "{}",
        result.output
    );

    // The session's tool policy can lower the limit further.
    let context = ToolContext {
        session_id: None,
        working_dir: dir.path().to_path_buf(),
        cancel: CancellationToken::new(),
        event_sink: None,
        policy: ToolPolicy {
            max_output_bytes: 700,
            ..ToolPolicy::default()
        },
    };
    let small = CodeSearchTool.execute_with_context(args, &context).await;
    assert!(small.success, "{:?}", small.error_msg);
    assert!(small.output.len() <= 700, "{}", small.output.len());

    // The default limit holds with every knob at its widest.
    let wide = search(
        dir.path(),
        json!({"queries": [{"query": "needle", "kind": "symbol"}, "needle haystack"],
               "per_query": 20, "context": 4, "max_bytes": 100000}),
    )
    .await;
    assert!(wide.output.len() <= HARD_MAX_BYTES, "{}", wide.output.len());
}

#[tokio::test]
async fn context_zero_gives_pointers_only() {
    let repo = repo();
    let result = search(
        repo.path(),
        json!({"queries": [{"query": "spawn_polling_loop", "kind": "symbol"}], "context": 0}),
    )
    .await;
    assert!(result.success, "{:?}", result.error_msg);
    assert!(!result.output.contains("- "), "{}", result.output);
    assert!(
        result
            .output
            .contains("src/poller.rs\n4:[1] pub fn spawn_polling_loop"),
        "{}",
        result.output
    );
}

#[tokio::test]
async fn bad_arguments_are_refused_with_a_code() {
    let repo = repo();
    let nine: Vec<&str> = vec!["word"; 9];
    for (args, code) in [
        (json!({}), "invalid_arguments"),
        (json!({"queries": []}), "invalid_arguments"),
        (json!({"queries": nine}), "invalid_arguments"),
        (
            json!({"queries": [{"query": "x", "kind": "fuzzy"}]}),
            "invalid_arguments",
        ),
        (
            json!({"queries": [{"kind": "symbol"}]}),
            "invalid_arguments",
        ),
        (json!({"queries": ["the and of"]}), "invalid_arguments"),
        (
            json!({"queries": [{"query": "(", "kind": "regex"}]}),
            "invalid_pattern",
        ),
        (
            json!({"queries": [{"query": "[", "kind": "file"}]}),
            "invalid_glob",
        ),
        (
            json!({"queries": ["word"], "per_query": 0}),
            "invalid_arguments",
        ),
        (json!({"queries": [7]}), "invalid_arguments"),
    ] {
        let result = search(repo.path(), args.clone()).await;
        assert!(!result.success, "{args}");
        let error = result.error_msg.unwrap();
        assert!(error.starts_with(code), "{args}: {error}");
    }
    let escape = search(repo.path(), json!({"queries": ["word"], "path": "../.."})).await;
    assert!(!escape.success);
}

/// #7300: a credential config file is refused when named and never read.
#[tokio::test]
async fn credential_config_files_are_refused_and_skipped() {
    use rsi_common::credential_file_guard::CREDENTIAL_FILE_REFUSAL;
    let repo = repo();
    std::fs::write(
        repo.path().join(".npmrc"),
        "//registry.example.invalid/:_authToken=[REDACTED:registry-credential] spawn_polling_loop\n",
    )
    .unwrap();
    for args in [
        json!({"queries": [{"query": ".npmrc", "kind": "file"}]}),
        json!({"queries": ["spawn"], "path": ".npmrc"}),
    ] {
        let result = search(repo.path(), args.clone()).await;
        assert_eq!(
            result.error_msg.as_deref(),
            Some(CREDENTIAL_FILE_REFUSAL),
            "{args}"
        );
    }
    let result = search(
        repo.path(),
        json!({"queries": [{"query": "spawn_polling_loop", "kind": "symbol"}], "per_query": 20}),
    )
    .await;
    assert!(!result.output.contains(".npmrc"), "{}", result.output);
    assert!(
        result.output.contains("1 credential config (never read)"),
        "{}",
        result.output
    );
}

#[test]
fn word_helpers_follow_the_baseline() {
    assert_eq!(
        text_terms("Where does the spawn_polling_loop start for SEED_JOB_ID 7498?"),
        ["spawn_polling_loop", "start", "SEED_JOB_ID", "7498"]
    );
    assert_eq!(
        exact_tokens("Socket::pair and spawnPolling, SEED_JOB_ID x_y"),
        ["Socket::pair", "spawnPolling", "SEED_JOB_ID"]
    );
    assert_eq!(word_parts("spawnPollingLoop"), ["spawn", "Polling", "Loop"]);
    // Every part is under four characters. `SEED_JOB_ID` would not do here:
    // `SEED` is a part of four.
    assert_eq!(word_parts("MAX_JOB_ID"), Vec::<String>::new());
    assert!(word_parts("plain").is_empty());
    assert!(defines(b"pub(crate) fn guard_base(x: u8)", "guard_base"));
    assert!(defines(b"struct GuardReport {", "GuardReport"));
    assert!(defines(b"const MAX: usize = 3;", "MAX"));
    assert!(!defines(b"let y = guard_base(x);", "guard_base"));
    assert!(!defines(b"fn guard_base_more()", "guard_base"));
    assert!(looks_like_definition(b"    pub(super) async fn run() {"));
    assert!(!looks_like_definition(b"    run();"));
    for aside in [
        "docs/a.rs",
        "README.md",
        ".claude/commands/x.md",
        "a/b.json",
        "crates/rsid/vendor/x.c",
    ] {
        assert!(is_aside(aside), "{aside}");
    }
    for code in ["src/lib.rs", "crates/rsi/src/commands/mod.rs"] {
        assert!(!is_aside(code), "{code}");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn symlinked_files_and_directories_are_not_searched_7514() {
    use std::os::unix::fs::symlink;
    let outside = crate::test_support::disk_backed_tempdir("session-harness-code-search-");
    std::fs::create_dir_all(outside.path().join("vault")).unwrap();
    std::fs::write(outside.path().join("single.rs"), "fn linked_needle() {}\n").unwrap();
    std::fs::write(
        outside.path().join("vault/nested.rs"),
        "fn linked_needle() {}\n",
    )
    .unwrap();
    let dir = crate::test_support::disk_backed_tempdir("session-harness-code-search-");
    std::fs::write(dir.path().join("inside.rs"), "fn linked_needle() {}\n").unwrap();
    symlink(
        outside.path().join("single.rs"),
        dir.path().join("single.rs"),
    )
    .unwrap();
    symlink(outside.path().join("vault"), dir.path().join("vault")).unwrap();

    let result = search(
        dir.path(),
        json!({"queries": [
            "linked_needle",
            {"query": "linked_needle", "kind": "symbol"},
            {"query": "linked_needle", "kind": "regex"},
            {"query": "*.rs", "kind": "file"}
        ]}),
    )
    .await;
    assert!(result.success, "{:?}", result.error_msg);
    assert_eq!(
        file_blocks(&result.output),
        ["inside.rs"],
        "{}",
        result.output
    );
    for summary in [
        "[1] text \"linked_needle\": 1 shown of 1 ",
        "[4] file \"*.rs\": 1 shown of 1 ",
    ] {
        assert!(result.output.contains(summary), "{}", result.output);
    }

    for path in ["single.rs", "vault"] {
        let refused = search(
            dir.path(),
            json!({"queries": ["linked_needle"], "path": path}),
        )
        .await;
        assert!(!refused.success, "{path}: {}", refused.output);
        let error = refused.error_msg.unwrap();
        assert!(error.starts_with("Invalid path: "), "{path}: {error}");
    }
}

#[tokio::test]
async fn a_refused_query_is_echoed_clipped_7514() {
    let repo = repo();
    let stopwords = "the and for ".repeat(1_000);
    let result = search(repo.path(), json!({"queries": [stopwords]})).await;
    assert!(!result.success);
    let error = result.error_msg.unwrap();
    assert!(
        error.starts_with("invalid_arguments: text query 'the and for ")
            && error.contains("...' has no searchable word"),
        "{error}"
    );
    assert!(error.len() < 200, "{}", error.len());

    let broken = "(".repeat(20_000);
    let result = search(
        repo.path(),
        json!({"queries": [{"query": broken, "kind": "regex"}]}),
    )
    .await;
    assert!(!result.success);
    let error = result.error_msg.unwrap();
    assert!(error.starts_with("invalid_pattern: "), "{error}");
    assert!(error.len() <= MIN_MAX_BYTES, "{}", error.len());
}
