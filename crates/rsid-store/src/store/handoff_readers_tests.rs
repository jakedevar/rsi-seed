use std::path::{Path, PathBuf};

const SQL_CRATES: [&str; 4] = [
    "rsid-ops",
    "rsid-store",
    "rsid-store-archive",
    "rsid-store-dag",
];
const INTAKE_CLASSIFIED: &str = "intake_evidence_key_sql!()";
const INTAKE_MACRO: &str = "macro_rules! intake_evidence_key_sql {";
const OPERATOR_RECORD_LIST: [&str; 2] = [
    "FROM issue_handoffs WHERE project_id=?1 AND issue_id=?2\"",
    "FROM issue_handoffs\n                 WHERE project_id=?1 AND issue_id=?2 AND sequence>?3",
];

fn sources(dir: &Path, found: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if path.is_dir() {
            if !matches!(
                name.as_str(),
                "target" | "tests" | "migrations" | "node_modules"
            ) {
                sources(&path, found);
            }
        } else if name.ends_with(".rs") && !name.ends_with("tests.rs") {
            found.push(path);
        }
    }
}

fn production(text: &str) -> &str {
    let mut search = 0;
    while let Some(at) = text[search..].find("\n#[cfg(test)]\n") {
        let start = search + at;
        let item = text[start + "\n#[cfg(test)]\n".len()..]
            .lines()
            .find(|line| !line.starts_with("#["))
            .unwrap_or("");
        if ["mod ", "pub mod ", "pub(crate) mod "]
            .iter()
            .any(|prefix| item.starts_with(prefix))
        {
            return &text[..start];
        }
        search = start + 1;
    }
    text
}

fn statement_rest(text: &str, at: usize) -> &str {
    let bytes = text.as_bytes();
    let mut end = at;
    while end < bytes.len() && !(bytes[end] == b'"' && bytes[end - 1] != b'\\') {
        end += 1;
    }
    &text[at..end.min(bytes.len())]
}

// #8227: a model intake record is filer evidence; a reader that takes handoffs as a verdict, result or coverage must classify it.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
#[test]
fn every_production_handoff_reader_classifies_model_intake_8227() {
    let crates = Path::new(rsi_common::manifest_dir!()).join("..");
    let mut files = Vec::new();
    for krate in SQL_CRATES {
        let src = crates.join(krate).join("src");
        assert!(src.is_dir(), "{}", src.display());
        sources(&src, &mut files);
    }
    let mut unclassified = Vec::new();
    let mut operator_reads = 0;
    let mut replacement_guards = 0;
    let mut readers = 0;
    for file in files {
        let text = std::fs::read_to_string(&file).unwrap_or_default();
        let text = production(&text);
        for needle in ["FROM issue_handoffs", "JOIN issue_handoffs"] {
            for (at, _) in text.match_indices(needle) {
                readers += 1;
                let rest = statement_rest(text, at);
                let from = (0..=at.saturating_sub(48))
                    .rev()
                    .find(|index| text.is_char_boundary(*index))
                    .unwrap_or(0);
                let before = &text[from..at];
                // #9145: The rowid watermark invalidates dispatch caches without reading handoff evidence.
                let dispatch_watermark = before.ends_with("\"SELECT COALESCE(MAX(rowid),0) ")
                    && rest == "FROM issue_handoffs";
                // #1668: The append-only trigger must reject duplicate keys even when the original row is intake evidence.
                if file.ends_with("rsid-store/src/store/seed_schema.rs")
                    && text[..at].ends_with(
                        "CREATE TRIGGER issue_handoffs_no_replace BEFORE INSERT ON issue_handoffs\nWHEN EXISTS(SELECT 1 ",
                    )
                    && text[at..].starts_with(
                        "FROM issue_handoffs
    WHERE (issue_id=NEW.issue_id AND sequence=NEW.sequence)
       OR (author_session_id=NEW.author_session_id
           AND idempotency_key=NEW.idempotency_key))
BEGIN SELECT RAISE(ABORT,'issue handoffs are never replaced'); END;",
                    )
                {
                    replacement_guards += 1;
                    continue;
                }
                if text[at + rest.len()..]
                    .strip_prefix("\",")
                    .is_some_and(|tail| tail.trim_start().starts_with(INTAKE_CLASSIFIED))
                    || rest.contains("idempotency_key=?")
                    || before.contains("MAX(sequence),0)+1")
                    || dispatch_watermark
                {
                    continue;
                }
                if OPERATOR_RECORD_LIST
                    .iter()
                    .any(|listed| text[at..].starts_with(listed))
                {
                    operator_reads += 1;
                    continue;
                }
                let line = text[..at].lines().count();
                unclassified.push(format!("{}:{line}", file.display()));
            }
        }
    }
    assert!(
        readers > 20,
        "the scan found the handoff readers: {readers}"
    );
    assert_eq!(
        replacement_guards, 1,
        "only the Seed append-only trigger checks both unique keys"
    );
    assert_eq!(
        operator_reads, 2,
        "the operator record list is the only unfiltered content reader"
    );
    assert!(
        unclassified.is_empty(),
        "filter `NOT \", intake_evidence_key_sql!(), \"` before ordering or limiting: {unclassified:#?}"
    );
}

// #8215: every crate's SQL copy is the rsi-common classification, and SQLite agrees with the Rust predicate.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
#[test]
fn every_intake_evidence_sql_copy_matches_the_shared_classification_8215() {
    let canonical = rsi_common::types::intake_evidence_key_sql_v1();
    let crates = Path::new(rsi_common::manifest_dir!()).join("..");
    let mut files = Vec::new();
    for krate in SQL_CRATES {
        sources(&crates.join(krate).join("src"), &mut files);
    }
    let mut copies = Vec::new();
    for file in files {
        let text = std::fs::read_to_string(&file).unwrap_or_default();
        for (at, _) in text.match_indices(INTAKE_MACRO) {
            let body = &text[at..];
            let open = body.find('"').unwrap() + 1;
            let close = open + body[open..].find('"').unwrap();
            copies.push((file.display().to_string(), body[open..close].to_string()));
        }
    }
    let defining: Vec<&str> = copies
        .iter()
        .map(|(file, _)| file.rsplit("/crates/").next().unwrap_or(file))
        .collect();
    assert_eq!(copies.len(), 2, "{defining:?}");
    for (file, copy) in &copies {
        assert_eq!(copy, &canonical, "{file}");
    }
    assert_eq!(intake_evidence_key_sql!(), canonical);
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    let sql = format!("SELECT {canonical} FROM (SELECT ?1 AS idempotency_key)");
    for key in [
        "kaizen-intake:v1:report:1",
        "kaizen-intake:v1:decision-attach:id:1",
        "decision-attach:v1:id:1",
        "decision-attach:v2:id:1",
        "kaizen-intake:v2:id:1",
        "worker-final",
    ] {
        let classified: bool = conn.query_row(&sql, [key], |row| row.get(0)).unwrap();
        assert_eq!(
            classified,
            rsi_common::types::is_intake_evidence_key_v1(key),
            "{key}"
        );
    }
    assert!(rsi_common::types::is_intake_evidence_key_v1(
        "decision-attach:v1:id:1"
    ));
}
