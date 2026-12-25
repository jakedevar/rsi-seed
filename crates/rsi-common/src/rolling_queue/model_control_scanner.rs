use std::process::Output;

pub const SCANNER_BIN: &str = "rsi-model-control-validate";
pub const SCANNER_FILTER: &str = "rsid=bin:rsi-model-control-validate";
pub const SCANNER_SOURCE: &str = "crates/rsid/src/bin/rsi-model-control-validate.rs";
pub const REGISTRY_MARKDOWN: &str = "docs/reference/model-invocation-registry.md";

pub fn selects_scanner(
    base: &str,
    head: &str,
    git: impl FnOnce(&[&str]) -> Option<Output>,
) -> bool {
    let diff = git(&[
        "diff",
        "--raw",
        "-z",
        "--no-renames",
        "--ignore-submodules=none",
        "--no-ext-diff",
        base,
        head,
        "--",
    ]);
    let Some(diff) = diff.filter(|output| output.status.success()) else {
        return true;
    };
    !diff.stdout.is_empty() && !only_plain_markdown(&diff.stdout)
}

fn only_plain_markdown(raw: &[u8]) -> bool {
    let Some(raw) = raw.strip_suffix(b"\0") else {
        return false;
    };
    let mut records = raw.split(|byte| *byte == 0);
    while let Some(header) = records.next() {
        let mut fields = header.split(|byte| *byte == b' ');
        let (Some(old), Some(new), Some(status), Some(path)) =
            (fields.next(), fields.next(), fields.nth(2), records.next())
        else {
            return false;
        };
        let regular_change = matches!(
            (old, new, status),
            (b":000000", b"100644" | b"100755", b"A")
                | (b":100644" | b":100755", b"000000", b"D")
                | (b":100644", b"100644", b"M")
                | (b":100755", b"100755", b"M")
        );
        if !regular_change || !path.ends_with(b".md") || path == REGISTRY_MARKDOWN.as_bytes() {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unreadable_or_truncated_git_diff_selects_the_scanner() {
        assert!(selects_scanner("base", "head", |_| None));
        assert!(!only_plain_markdown(b":100644 100644 1234 5678 M\0"));
    }
}
