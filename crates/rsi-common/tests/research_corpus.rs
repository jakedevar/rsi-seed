use std::path::PathBuf;

use rsi_common::research_schema::validate_research_json;

#[test]
fn every_research_json_sidecar_validates() {
    let dir = PathBuf::from(rsi_common::manifest_dir!()).join("tests/fixtures/research");
    let mut sidecars: Vec<PathBuf> = Vec::new();
    for entry in std::fs::read_dir(&dir).expect("read research fixture directory") {
        let entry = entry.expect("read entry");
        let path = entry.path();
        if path.extension().is_some_and(|ext| ext == "json") {
            sidecars.push(path);
        }
    }
    assert!(
        !sidecars.is_empty(),
        "no research fixtures in {}",
        dir.display()
    );

    let mut failures: Vec<String> = Vec::new();
    for path in &sidecars {
        let content = match std::fs::read_to_string(path) {
            Ok(c) => c,
            Err(e) => {
                failures.push(format!("{}: read error: {}", path.display(), e));
                continue;
            }
        };
        let v = validate_research_json(&content);
        if !v.valid {
            let first = v
                .errors
                .first()
                .map(|e| format!("{} [{}]: {}", e.field, e.rule, e.message))
                .unwrap_or_else(|| "<no first error>".to_string());
            failures.push(format!("{}: {}", path.display(), first));
        }
    }

    if !failures.is_empty() {
        for f in &failures {
            eprintln!("corpus failure: {}", f);
        }
        panic!("{} sidecar(s) failed validation", failures.len());
    }
}
