use std::path::PathBuf;

use rsi_common::handoff_schema::{ValidationMode, validate};

#[test]
fn lenient_mode_accepts_seventy_five_percent_of_corpus() {
    let dir = PathBuf::from(rsi_common::manifest_dir!()).join("tests/fixtures/handoffs");

    let mut total = 0usize;
    let mut passed = 0usize;
    let mut failures: Vec<(PathBuf, String)> = Vec::new();

    for entry in std::fs::read_dir(&dir).expect("read handoff fixture directory") {
        let entry = entry.expect("read entry");
        let path = entry.path();
        if !path.extension().is_some_and(|ext| ext == "md") {
            continue;
        }
        let content = std::fs::read_to_string(&path)
            .unwrap_or_else(|err| panic!("read handoff fixture {}: {err}", path.display()));
        total += 1;
        let v = validate(&content, ValidationMode::Lenient);
        if v.valid {
            passed += 1;
        } else {
            let summary = v
                .errors
                .iter()
                .take(3)
                .map(|e| format!("{}:{}", e.field, e.rule))
                .collect::<Vec<_>>()
                .join(", ");
            failures.push((path, summary));
        }
    }

    assert!(total > 0, "no handoff fixtures in {}", dir.display());

    eprintln!(
        "corpus: {passed}/{total} valid in lenient mode ({}%)",
        (passed * 100) / total
    );
    if !failures.is_empty() {
        eprintln!("--- failures (first 20) ---");
        for (path, summary) in failures.iter().take(20) {
            eprintln!("  {}: {summary}", path.display());
        }
    }

    let threshold = (total as f64 * 0.75).ceil() as usize;
    assert!(
        passed >= threshold,
        "corpus pass rate {passed}/{total} below 75% threshold ({threshold})"
    );
}
