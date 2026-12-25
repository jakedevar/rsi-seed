use super::*;
use crate::agent_contract::{Stage, parse_pipeline_handoff};

const BASE: &str = "0203b4f6a84a4fb0b390cea0c85d7a72bde31840";

fn digest() -> String {
    issue_content_digest_v1("Delete the S3 export", "Acceptance: the export is gone.")
}

fn file(path: &str, intent: PlanFileIntentV1) -> PlanTargetFileV1 {
    PlanTargetFileV1 {
        path: path.to_string(),
        intent,
    }
}

fn wave_plan(module: &str, symbol: &str) -> PlanTargetsV1 {
    PlanTargetsV1 {
        version: PLAN_TARGETS_VERSION_V1,
        base: BASE.to_string(),
        issue_digest: digest(),
        files: vec![
            file(module, PlanFileIntentV1::Delete),
            file("crates/rsid/src/lib.rs", PlanFileIntentV1::Edit),
            file("crates/rsid/AGENTS.md", PlanFileIntentV1::Reference),
        ],
        symbols: vec![PlanTargetSymbolV1 {
            name: symbol.to_string(),
            path: "crates/rsid/src/lib.rs".to_string(),
            kind: Some("mod".to_string()),
            qualified: Some(format!("rsid::{symbol}")),
            intent: PlanSymbolIntentV1::Edit,
        }],
    }
}

fn plan_handoff(extra: &str) -> String {
    format!(
        "PIPELINE HANDOFF — PLAN:\n\
         RESULT issue=#8493 deliverable=slice-plan status=green\n\
         doc_path: inline\n\
         status: complete\n\
         \n\
         **Decision.** Delete the export in one slice.\n\
         {extra}\n\
         Friction: none\n"
    )
}

fn json_block(json: &str) -> String {
    format!("```rsi-plan-targets\n{json}\n```")
}

fn problem_of(text: &str) -> PlanTargetsProblemV1 {
    match scan_plan_targets(text) {
        PlanTargetsOutcomeV1::Invalid { problem } => problem,
        other => panic!("expected an invalid block, got {other:?}"),
    }
}

fn field_problem(json: &str) -> String {
    match problem_of(&json_block(json)) {
        PlanTargetsProblemV1::InvalidField { field, .. } => field,
        other => panic!("expected an invalid field, got {other:?}"),
    }
}

fn targets_json(files: &str) -> String {
    format!(
        r#"{{"version":1,"base":"{BASE}","issue_digest":"{}","files":{files}}}"#,
        digest()
    )
}

#[test]
fn plan_handoff_round_trips_its_targets_block() {
    let targets = wave_plan("crates/rsid/src/s3_export.rs", "s3_export");
    let block = targets.render_block().expect("valid targets render");
    let handoff = parse_pipeline_handoff(&plan_handoff(&block), "").expect("plan parses");
    assert_eq!(handoff.stage, Stage::Plan);
    assert_eq!(handoff.status, "complete");
    assert_eq!(
        handoff.plan_targets,
        PlanTargetsOutcomeV1::Valid {
            targets: targets.clone()
        }
    );
    let value = serde_json::to_value(&handoff).expect("handoff serializes");
    assert_eq!(value["plan_targets"]["state"], "valid");
    let decoded: PlanTargetsOutcomeV1 =
        serde_json::from_value(value["plan_targets"].clone()).expect("outcome decodes");
    assert_eq!(decoded.targets(), Some(&targets));
}

#[test]
fn legacy_plan_handoff_parses_with_targets_unknown() {
    let handoff = parse_pipeline_handoff(&plan_handoff(""), "").expect("legacy plan parses");
    assert_eq!(handoff.doc_path, "inline");
    assert_eq!(handoff.plan_targets, PlanTargetsOutcomeV1::Unknown);
    let value = serde_json::to_value(&handoff).expect("handoff serializes");
    assert_eq!(value.get("plan_targets"), None);
}

#[test]
fn malformed_block_is_reported_and_the_plan_still_parses() {
    let reply = plan_handoff(&json_block("{\"version\":1,"));
    let handoff = parse_pipeline_handoff(&reply, "").expect("plan parses despite the block");
    assert_eq!(handoff.status, "complete");
    assert!(matches!(
        handoff.plan_targets,
        PlanTargetsOutcomeV1::Invalid {
            problem: PlanTargetsProblemV1::Malformed { .. }
        }
    ));
}

#[test]
fn only_plan_stage_reads_a_targets_block() {
    let block = wave_plan("crates/rsid/src/s3_export.rs", "s3_export")
        .render_block()
        .expect("valid targets render");
    let reply =
        format!("PIPELINE HANDOFF — RESEARCH:\ndoc_path: inline\nstatus: complete\n{block}");
    let handoff = parse_pipeline_handoff(&reply, "").expect("research parses");
    assert_eq!(handoff.plan_targets, PlanTargetsOutcomeV1::Unknown);
}

#[test]
fn wave_plans_share_the_explicit_lib_rs_path_and_a_disjoint_plan_shares_nothing() {
    let s3 = wave_plan("crates/rsid/src/s3_export.rs", "s3_export");
    let i1 = wave_plan("crates/rsid/src/i1_launch.rs", "i1_launch");
    assert_eq!(s3.shared_edit_paths(&i1), vec!["crates/rsid/src/lib.rs"]);

    let disjoint = PlanTargetsV1 {
        version: PLAN_TARGETS_VERSION_V1,
        base: BASE.to_string(),
        issue_digest: digest(),
        files: vec![
            file("desktop/src/browser.ts", PlanFileIntentV1::Create),
            file("crates/rsid/AGENTS.md", PlanFileIntentV1::Reference),
        ],
        symbols: Vec::new(),
    };
    assert_eq!(s3.shared_edit_paths(&disjoint), Vec::<String>::new());
    assert_eq!(
        disjoint.edit_path_set().into_iter().collect::<Vec<_>>(),
        vec!["desktop/src/browser.ts"]
    );
}

#[test]
fn rename_is_declared_as_delete_plus_create() {
    let json = targets_json(
        r#"[{"path":"crates/a/old.rs","intent":"delete"},{"path":"crates/a/new.rs","intent":"create"}]"#,
    );
    let targets = parse_plan_targets_json(&json).expect("rename sides parse");
    assert_eq!(
        targets.edit_path_set().into_iter().collect::<Vec<_>>(),
        vec!["crates/a/new.rs", "crates/a/old.rs"]
    );
}

#[test]
fn paths_must_be_literal_and_repository_relative() {
    for path in [
        "/etc/passwd",
        "../outside.rs",
        "crates/./lib.rs",
        "crates//lib.rs",
        "crates/rsid/src/*.rs",
        "crates/{a,b}/lib.rs",
        "C:/repo/lib.rs",
        "crates\\\\lib.rs",
        "crates/lib.rs/",
        " crates/lib.rs",
        "",
    ] {
        let json = targets_json(&format!(r#"[{{"path":"{path}","intent":"edit"}}]"#));
        assert_eq!(field_problem(&json), "files.path", "path {path:?}");
    }
}

#[test]
fn identity_fields_are_checked() {
    let bad_base = format!(
        r#"{{"version":1,"base":"HEAD","issue_digest":"{}","files":[]}}"#,
        digest()
    );
    assert_eq!(field_problem(&bad_base), "base");
    let bad_digest = format!(r#"{{"version":1,"base":"{BASE}","issue_digest":"abc","files":[]}}"#);
    assert_eq!(field_problem(&bad_digest), "issue_digest");
}

#[test]
fn unsupported_versions_and_unknown_fields_are_rejected() {
    let v2 = format!(
        r#"{{"version":2,"base":"{BASE}","issue_digest":"{}"}}"#,
        digest()
    );
    assert_eq!(
        problem_of(&json_block(&v2)),
        PlanTargetsProblemV1::UnsupportedVersion {
            version: "2".to_string()
        }
    );
    let extra = format!(
        r#"{{"version":1,"base":"{BASE}","issue_digest":"{}","files":[],"owner":"x"}}"#,
        digest()
    );
    assert!(matches!(
        problem_of(&json_block(&extra)),
        PlanTargetsProblemV1::Malformed { .. }
    ));
}

#[test]
fn conflicting_blocks_are_rejected() {
    let block = wave_plan("crates/rsid/src/s3_export.rs", "s3_export")
        .render_block()
        .expect("valid targets render");
    assert_eq!(
        problem_of(&format!("{block}\n{block}")),
        PlanTargetsProblemV1::MultipleBlocks { count: 2 }
    );
    assert_eq!(
        problem_of("```rsi-plan-targets\n{\"version\":1}\n"),
        PlanTargetsProblemV1::Unterminated
    );
    let duplicate = targets_json(
        r#"[{"path":"crates/a.rs","intent":"edit"},{"path":"crates/a.rs","intent":"reference"}]"#,
    );
    assert_eq!(
        problem_of(&json_block(&duplicate)),
        PlanTargetsProblemV1::DuplicatePath {
            path: "crates/a.rs".to_string()
        }
    );
    let mut undeclared = wave_plan("crates/rsid/src/s3_export.rs", "s3_export");
    undeclared.symbols[0].path = "crates/rsid/AGENTS.md".to_string();
    assert!(matches!(
        undeclared.validate(),
        Err(PlanTargetsProblemV1::UndeclaredSymbolPath { .. })
    ));
}

#[test]
fn bounds_are_enforced() {
    let many: Vec<String> = (0..=PLAN_TARGETS_MAX_FILES)
        .map(|index| format!(r#"{{"path":"f{index}","intent":"edit"}}"#))
        .collect();
    let json = targets_json(&format!("[{}]", many.join(",")));
    assert!(json.len() <= PLAN_TARGETS_MAX_BYTES);
    assert_eq!(
        problem_of(&json_block(&json)),
        PlanTargetsProblemV1::TooManyEntries {
            field: "files".to_string(),
            count: PLAN_TARGETS_MAX_FILES + 1,
            max: PLAN_TARGETS_MAX_FILES,
        }
    );

    let padding = "x".repeat(PLAN_TARGETS_MAX_BYTES);
    let oversized = targets_json(&format!(r#"[{{"path":"{padding}","intent":"edit"}}]"#));
    assert_eq!(
        problem_of(&json_block(&oversized)),
        PlanTargetsProblemV1::Oversized {
            bytes: oversized.len(),
            max: PLAN_TARGETS_MAX_BYTES,
        }
    );

    let long_path = "a".repeat(PLAN_TARGETS_MAX_PATH_BYTES + 1);
    let json = targets_json(&format!(r#"[{{"path":"{long_path}","intent":"edit"}}]"#));
    match problem_of(&json_block(&json)) {
        PlanTargetsProblemV1::InvalidField { field, value, .. } => {
            assert_eq!(field, "files.path");
            assert!(value.len() < long_path.len());
        }
        other => panic!("expected an invalid path, got {other:?}"),
    }
}

#[test]
fn issue_digest_ignores_targets_block_launch_notes_and_whitespace() {
    let title = "Delete the S3 export";
    let body = "Scope: delete it.\n\nAcceptance: the export is gone.";
    let original = issue_content_digest_v1(title, body);
    assert_eq!(
        Sha256Digest::parse(original.clone()).map(|d| d.as_str().len()),
        Ok(71)
    );

    let block = wave_plan("crates/rsid/src/s3_export.rs", "s3_export")
        .render_block()
        .expect("valid targets render");
    let bookkept = format!(
        "Scope: delete it.  \r\n\r\nAcceptance: the export is gone.\n\n{block}\n\n---\n\
         Worker 6e928d3a launched by manager c6571f90 for this Issue (action b6867153).\n\n---\n\
         Worker 7f00 relaunched by the daemon for manager c6571f90 after worker 6e92 failed on provider capacity (action b686, attempt 2/3, x)."
    );
    assert_eq!(
        issue_content_digest_v1(&format!(" {title} "), &bookkept),
        original
    );

    assert_ne!(
        issue_content_digest_v1(
            title,
            "Scope: delete it.\n\nAcceptance: the export and its test are gone."
        ),
        original
    );
    assert_ne!(
        issue_content_digest_v1("Keep the S3 export", body),
        original
    );
}
