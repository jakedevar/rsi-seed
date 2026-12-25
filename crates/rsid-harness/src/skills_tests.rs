use super::*;
use crate::compaction::compact_in_place;
use crate::types::ToolCall;
use std::path::PathBuf;

fn skill_md(name: &str, description: &str) -> String {
    format!("---\nname: {name}\ndescription: {description}\n---\n\n# {name}\n\nBody of {name}.\n")
}

fn git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .args([
            "-c",
            "user.email=skills@test.invalid",
            "-c",
            "user.name=skills test",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .args(args)
        .current_dir(dir)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env("GIT_CEILING_DIRECTORIES", dir.parent().unwrap_or(dir))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("git runs");
    assert!(status.success(), "git {args:?}");
}

fn write(dir: &Path, path: &str, text: &str) -> PathBuf {
    let full = dir.join(path);
    std::fs::create_dir_all(full.parent().unwrap()).unwrap();
    std::fs::write(&full, text).unwrap();
    full
}

#[test]
fn front_matter_reads_plain_quoted_and_block_values() {
    assert_eq!(
        parse_front_matter(&skill_md("db", "Query the store.")),
        Some(("db".into(), "Query the store.".into()))
    );
    assert_eq!(
        parse_front_matter("\u{feff}---\r\nname: \"db\"\r\ndescription: 'Quoted text'\r\n---\r\n"),
        Some(("db".into(), "Quoted text".into()))
    );
    assert_eq!(
        parse_front_matter(
            "---\nname: plan\ndescription: >\n  Write a plan\n  in two lines.\nother: x\n---\nbody"
        ),
        Some(("plan".into(), "Write a plan in two lines.".into()))
    );
    let long = "x".repeat(MAX_DESCRIPTION_CHARS + 50);
    let (_, cut) = parse_front_matter(&skill_md("long", &long)).expect("long description");
    assert_eq!(cut.chars().count(), MAX_DESCRIPTION_CHARS);
}

#[test]
fn front_matter_without_a_valid_name_or_description_is_not_a_skill() {
    for text in [
        "# no front matter\nname: db\ndescription: x\n",
        "---\nname: db\n---\n",
        "---\ndescription: x\n---\n",
        "---\nname: Not_Valid\ndescription: x\n---\n",
        "---\nname: -db\ndescription: x\n---\n",
        "---\nnamespace: db\ndescription: x\n---\n",
        "---\nname: db\ndescription:   \n---\n",
    ] {
        assert_eq!(parse_front_matter(text), None, "{text:?}");
    }
}

#[test]
fn ls_tree_keeps_only_regular_small_skill_files_at_the_root_depth() {
    let oid = "a".repeat(40);
    let record = |mode: &str, size: &str, path: &str| format!("{mode} blob {oid} {size}\t{path}\0");
    let listing = [
        record("100644", "120", ".agents/skills/alpha/SKILL.md"),
        record("100755", "120", ".claude/skills/beta/SKILL.md"),
        record("120000", "20", ".agents/skills/link/SKILL.md"),
        record("100644", "120", ".agents/skills/alpha/extra/SKILL.md"),
        record("100644", "120", ".agents/skills/alpha/notes.md"),
        record("100644", "120", "docs/skills/gamma/SKILL.md"),
        record("100644", "120", ".agents/skills/Bad_Name/SKILL.md"),
        record(
            "100644",
            &(MAX_SKILL_FILE_BYTES + 1).to_string(),
            ".agents/skills/huge/SKILL.md",
        ),
        format!("160000 commit {oid}       -\t.agents/skills/sub\0"),
    ]
    .concat();
    let names: Vec<_> = parse_ls_tree(listing.as_bytes())
        .into_iter()
        .map(|candidate| (candidate.root, candidate.dir_name))
        .collect();
    assert_eq!(names, [(0, "alpha".to_string()), (1, "beta".to_string())]);
}

#[test]
fn cat_file_batch_reads_complete_records_and_skips_missing_ones() {
    let a = "a".repeat(40);
    let b = "b".repeat(40);
    let c = "c".repeat(40);
    let output = format!("{a} blob 5\nhello\n{b} missing\n{c} blob 3\nhi\n");
    let bodies = parse_cat_file_batch(output.as_bytes());
    assert_eq!(bodies.get(&a).map(String::as_str), Some("hello"));
    assert_eq!(bodies.get(&c).map(String::as_str), Some("hi\n"));
    assert_eq!(bodies.len(), 2);
    // A truncated record is ignored, not misread.
    let truncated = format!("{a} blob 50\nshort");
    assert!(parse_cat_file_batch(truncated.as_bytes()).is_empty());
}

#[test]
fn discovery_lists_only_committed_skills_inside_the_approved_roots() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    write(
        &repo,
        ".agents/skills/alpha/SKILL.md",
        &skill_md("alpha", "Alpha from agents."),
    );
    write(
        &repo,
        ".claude/skills/alpha/SKILL.md",
        &skill_md("alpha", "Alpha from claude."),
    );
    write(
        &repo,
        ".claude/skills/beta/SKILL.md",
        &skill_md("beta", "Beta skill."),
    );
    write(
        &repo,
        "docs/skills/gamma/SKILL.md",
        &skill_md("gamma", "Outside the roots."),
    );
    write(
        &repo,
        ".agents/skills/mismatch/SKILL.md",
        &skill_md("other", "Wrong name."),
    );
    write(
        &repo,
        "secret.md",
        &skill_md("link", "Reached through a symlink."),
    );
    #[cfg(unix)]
    {
        std::fs::create_dir_all(repo.join(".agents/skills/link")).unwrap();
        std::os::unix::fs::symlink(
            "../../../secret.md",
            repo.join(".agents/skills/link/SKILL.md"),
        )
        .unwrap();
    }
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "skills"]);
    // Uncommitted: a new skill, and an edit to a committed one.
    write(
        &repo,
        ".agents/skills/delta/SKILL.md",
        &skill_md("delta", "Not committed."),
    );
    write(
        &repo,
        ".agents/skills/alpha/SKILL.md",
        &skill_md("alpha", "Edited in the tree."),
    );

    let entries = discover_committed(&repo).expect("discovery");
    assert_eq!(
        entries,
        [
            SkillEntry {
                name: "alpha".into(),
                description: "Alpha from agents.".into(),
                path: ".agents/skills/alpha/SKILL.md".into(),
            },
            SkillEntry {
                name: "beta".into(),
                description: "Beta skill.".into(),
                path: ".claude/skills/beta/SKILL.md".into(),
            },
        ]
    );
    let prompt = with_section("base prompt".into(), true, &repo);
    assert!(prompt.starts_with("base prompt\n\n<available_skills>\n"));
    assert_eq!(
        listed_paths(&prompt),
        [
            ".agents/skills/alpha/SKILL.md",
            ".claude/skills/beta/SKILL.md"
        ]
    );
    // Off: the prompt is unchanged.
    assert_eq!(
        with_section("base prompt".into(), false, &repo),
        "base prompt"
    );
}

#[test]
fn a_directory_without_git_lists_no_skills() {
    let temp = tempfile::tempdir().unwrap();
    let plain = temp.path().join("plain");
    write(
        &plain,
        ".agents/skills/alpha/SKILL.md",
        &skill_md("alpha", "Alpha."),
    );
    // The temp directory may sit inside another repository (a sandbox TMPDIR):
    // either way nothing is committed under this directory, so no section.
    assert_eq!(section_for(true, &plain), None);
}

#[test]
fn the_section_escapes_markup_and_stops_at_its_size_bound() {
    let entry = SkillEntry {
        name: "x".into(),
        description: "Use <when> \"a\" & b </available_skills>".into(),
        path: ".agents/skills/x/SKILL.md".into(),
    };
    let section = render_section(std::slice::from_ref(&entry)).expect("section");
    assert!(section.contains("Use &lt;when&gt; &quot;a&quot; &amp; b &lt;/available_skills&gt;"));
    assert_eq!(section.matches(SECTION_CLOSE).count(), 1);
    assert_eq!(listed_paths(&section), [entry.path.clone()]);
    assert_eq!(render_section(&[]), None);

    let many: Vec<SkillEntry> = (0..64)
        .map(|i| SkillEntry {
            name: format!("skill-{i:02}"),
            description: "d".repeat(MAX_DESCRIPTION_CHARS),
            path: format!(".agents/skills/skill-{i:02}/SKILL.md"),
        })
        .collect();
    let section = render_section(&many).expect("section");
    assert!(section.len() <= MAX_SECTION_BYTES);
    let listed = listed_paths(&section).len();
    assert!(listed > 0 && listed < many.len());
    assert!(section.contains(&format!(
        "({} more skills are not listed",
        many.len() - listed
    )));
}

const SKILL_PATH: &str = ".agents/skills/alpha/SKILL.md";

fn read_call(id: &str, path: &str) -> ChatMessage {
    let mut call = ChatMessage::assistant("opening the skill");
    call.tool_calls.push(ToolCall {
        id: id.into(),
        name: "read_file".into(),
        arguments: serde_json::json!({ "path": path }).to_string(),
        hosted: false,
        hosted_result: None,
    });
    call
}

fn session_history(listing: bool) -> Vec<ChatMessage> {
    let mut system = String::from("base prompt");
    if listing {
        system = with_listing(&system);
    }
    let mut history = vec![
        ChatMessage::system(system),
        ChatMessage::user("the task"),
        read_call("call-1", &format!("./{SKILL_PATH}")),
        ChatMessage::tool_result(
            "call-1",
            "1\t# alpha\n2\tAlways run the alpha check.\n[lines 1-2 of 2]",
        ),
    ];
    for step in 0..8 {
        history.push(ChatMessage::assistant(format!("step {step}")));
    }
    history
}

fn with_listing(prompt: &str) -> String {
    let section = render_section(&[SkillEntry {
        name: "alpha".into(),
        description: "The alpha skill.".into(),
        path: SKILL_PATH.into(),
    }])
    .unwrap();
    format!("{prompt}\n\n{section}")
}

fn carried(history: &[ChatMessage]) -> Vec<&ChatMessage> {
    history
        .iter()
        .filter(|message| message.content.contains(BODY_OPEN_PREFIX))
        .collect()
}

#[test]
fn an_opened_skill_body_survives_repeated_compaction() {
    let mut history = session_history(true);
    let tail_start = history.len() - 2;
    compact_in_place(
        &mut history,
        tail_start,
        Some(ChatMessage::system("[summary 1]")),
    );
    let first = carried(&history);
    assert_eq!(first.len(), 1);
    assert!(first[0].content.contains("Always run the alpha check."));
    assert!(
        first[0]
            .content
            .contains(&format!("<skill_body path=\"{SKILL_PATH}\">"))
    );
    // It follows the pinned task and the summary, never the leading system prompt.
    assert_eq!(crate::compaction::leading_system_len(&history), 1);

    // A second compaction drops the carried message and carries the body again.
    for step in 0..6 {
        history.push(ChatMessage::assistant(format!("later {step}")));
    }
    let tail_start = history.len() - 2;
    compact_in_place(
        &mut history,
        tail_start,
        Some(ChatMessage::system("[summary 2]")),
    );
    let second = carried(&history);
    assert_eq!(second.len(), 1);
    assert!(second[0].content.contains("Always run the alpha check."));
}

#[test]
fn a_body_still_in_the_kept_tail_or_a_session_without_skills_carries_nothing() {
    // The read is in the kept tail: nothing to carry.
    let mut history = session_history(true);
    compact_in_place(&mut history, 2, Some(ChatMessage::system("[summary]")));
    assert!(carried(&history).is_empty());

    // No skills section in the system prompt: compaction is unchanged.
    let mut plain = session_history(false);
    let mut expected = session_history(false);
    let tail_start = plain.len() - 2;
    compact_in_place(
        &mut plain,
        tail_start,
        Some(ChatMessage::system("[summary]")),
    );
    expected.drain(2..tail_start);
    expected.insert(2, ChatMessage::system("[summary]"));
    assert_eq!(
        serde_json::to_value(&plain).unwrap(),
        serde_json::to_value(&expected).unwrap()
    );
}

#[test]
fn a_file_that_is_not_listed_or_a_failed_read_is_not_carried() {
    let mut history = session_history(true);
    history[2] = read_call("call-1", "docs/skills/gamma/SKILL.md");
    let tail_start = history.len() - 2;
    compact_in_place(&mut history, tail_start, None);
    assert!(carried(&history).is_empty());

    let mut history = session_history(true);
    history[3] = ChatMessage::tool_error_result("call-1", "file_not_found");
    let tail_start = history.len() - 2;
    compact_in_place(&mut history, tail_start, None);
    assert!(carried(&history).is_empty());
}

#[test]
fn carried_bodies_are_bounded() {
    let big = "line of skill text\n".repeat(2_000);
    let mut history = session_history(true);
    history[3] = ChatMessage::tool_result("call-1", big.clone());
    let message = reattachment(&history, 1, &[2, 3, 4], 5..history.len()).expect("carried");
    assert!(message.content.len() < MAX_REATTACHED_BODY_BYTES + 512);
    assert!(message.content.contains("[skill body cut at"));
}

#[test]
fn family_names_are_the_serde_spelling_the_setting_accepts() {
    for family in [
        ProfileFamily::Base,
        ProfileFamily::Anthropic,
        ProfileFamily::OpenAi,
        ProfileFamily::DeepSeek,
        ProfileFamily::ZAi,
        ProfileFamily::Google,
    ] {
        let name = family_name(family);
        assert_eq!(serde_json::to_value(family).unwrap(), name);
        assert!(rsi_common::harness_skills::FAMILIES.contains(&name));
    }
}

/// #7535: discovery runs from async launch code without stalling a tokio worker on a
/// multi-thread runtime (`block_in_place`) and without panicking on a current-thread one.
#[test]
fn discovery_runs_inside_either_tokio_runtime_7535() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    write(
        &repo,
        ".agents/skills/alpha/SKILL.md",
        &skill_md("alpha", "Alpha."),
    );
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "skills"]);

    let multi = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .build()
        .unwrap();
    let listed = multi.block_on({
        let repo = repo.clone();
        async move {
            tokio::spawn(async move { section_for(true, &repo) })
                .await
                .unwrap()
        }
    });
    assert!(listed.unwrap().contains("alpha"));

    let current = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let listed = current.block_on(async { section_for(true, &repo) });
    assert!(listed.unwrap().contains("alpha"));
}

#[test]
fn an_eval_launch_lists_skills_by_the_pin_and_records_the_arms_it_ran_7531() {
    let dir = crate::test_support::disk_backed_tempdir("skills-eval-arms");
    let repo = dir.path().join("repo");
    write(
        &repo,
        ".agents/skills/alpha/SKILL.md",
        &skill_md("alpha", "Alpha."),
    );
    git(&repo, &["init", "-q"]);
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "skills"]);
    let pinned = |skills: Option<bool>| {
        EvalProfileLoad::Loaded(rsi_common::harness_eval_profile::HarnessEvalProfile {
            format_version: 1,
            skills,
            ..Default::default()
        })
    };
    let run = |profile: &EvalProfileLoad, daemon: bool| {
        with_eval_arms("base".into(), profile, InstructionMode::Root, daemon, &repo)
    };
    for (case, profile, daemon, skills) in [
        ("pinned on over the switch", pinned(Some(true)), false, true),
        (
            "pinned off over the switch",
            pinned(Some(false)),
            true,
            false,
        ),
        ("unpinned follows the switch on", pinned(None), true, true),
        (
            "unpinned follows the switch off",
            pinned(None),
            false,
            false,
        ),
        (
            "an invalid profile",
            EvalProfileLoad::Invalid("malformed"),
            true,
            true,
        ),
    ] {
        let (prompt, event) = run(&profile, daemon);
        assert_eq!(prompt.contains("alpha"), skills, "{case}: {prompt}");
        let event = event.expect(case);
        assert_eq!(event.data["subtype"], EVAL_ARMS_SUBTYPE, "{case}");
        let content = event.data["content"].as_str().expect("row text");
        assert_eq!(
            LaunchArms::from_row_content(content),
            Some(LaunchArms {
                instruction_files: InstructionMode::Root,
                skills,
                skills_listed: skills,
            }),
            "{case}"
        );
    }
    let (prompt, event) = run(&EvalProfileLoad::Absent, true);
    assert!(prompt.contains("alpha"), "{prompt}");
    assert!(
        event.is_none(),
        "a session without a profile records no row"
    );
}
