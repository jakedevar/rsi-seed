//! #8807: the sandbox branch-prefix validator shared by the daemon (`rsid-core`) and the TUI, so both recognise the same `<prefix>/<session uuid>` branches (#8741).

pub const DEFAULT_BRANCH_PREFIX: &str = crate::identity::BRANCH_PREFIX;

const RESERVED_ROOTS: &[&str] = &[
    "main", "master", "rolling", "HEAD", "refs", "heads", "tags", "remotes",
];

pub fn branch_component_is_plain(component: &str) -> bool {
    !component.is_empty()
        && component.len() <= 128
        && !component.starts_with(['.', '-'])
        && !component.ends_with('.')
        && !component.ends_with(".lock")
        && !component.contains("..")
        && component
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

pub fn branch_prefix_is_valid(prefix: &str) -> bool {
    let components: Vec<&str> = prefix.split('/').collect();
    let first = components.first().copied().unwrap_or_default();
    prefix.len() <= 64
        && !RESERVED_ROOTS.contains(&first)
        && components.len() <= 3
        && !(first == DEFAULT_BRANCH_PREFIX && components.len() > 1)
        && components.iter().all(|component| {
            branch_component_is_plain(component) && uuid::Uuid::parse_str(component).is_err()
        })
}

pub fn sandbox_branch_prefix<'a>(branch: &'a str, session_leaf: &str) -> Option<&'a str> {
    if session_leaf.is_empty() {
        return None;
    }
    let prefix = branch.strip_suffix(session_leaf)?.strip_suffix('/')?;
    branch_prefix_is_valid(prefix).then_some(prefix)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sandbox_branch_is_a_valid_prefix_then_the_session_leaf_8807() {
        let uuid = "c3ddb5b9-653b-4c17-8cdf-e00ede098be2";
        for (branch, prefix) in [
            (format!("seed/{uuid}"), Some("seed")),
            (format!("acme/{uuid}"), Some("acme")),
            (format!("acme/bot/{uuid}"), Some("acme/bot")),
            (format!("main/{uuid}"), None),
            (format!("a/b/c/d/{uuid}"), None),
            (format!("seed/x/{uuid}"), None),
            (format!("acme{uuid}"), None),
            (format!("/{uuid}"), None),
            (uuid.to_string(), None),
            ("acme/other".to_string(), None),
        ] {
            assert_eq!(sandbox_branch_prefix(&branch, uuid), prefix, "{branch}");
        }
        assert_eq!(sandbox_branch_prefix("acme/", ""), None);
    }
}
