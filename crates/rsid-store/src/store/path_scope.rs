use std::path::{Component, Path};

use serde::{Deserialize, Serialize};

pub const MAX_SCOPE_PATHS: usize = 64;
pub const MAX_SCOPE_PATH_BYTES: usize = 512;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct PathScopeError(pub String);

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PathScope {
    #[serde(default)]
    include: Vec<String>,
    #[serde(default)]
    exclude: Vec<String>,
}

impl PathScope {
    /// # Errors
    /// Refuses an absolute path, `..`, an empty or oversized entry or too many entries.
    pub fn new(include: &[String], exclude: &[String]) -> Result<Self, PathScopeError> {
        Ok(Self {
            include: normalize_list("include", include)?,
            exclude: normalize_list("exclude", exclude)?,
        })
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.include.is_empty() && self.exclude.is_empty()
    }

    #[must_use]
    pub fn include(&self) -> &[String] {
        &self.include
    }

    #[must_use]
    pub fn exclude(&self) -> &[String] {
        &self.exclude
    }

    pub fn hash_into(&self, hasher: &mut blake3::Hasher) {
        if self.is_empty() {
            return;
        }
        for (label, list) in [
            (&b"include"[..], &self.include),
            (b"exclude", &self.exclude),
        ] {
            hasher.update(label);
            hasher.update(&(list.len() as u64).to_le_bytes());
            for path in list {
                hasher.update(&(path.len() as u64).to_le_bytes());
                hasher.update(path.as_bytes());
            }
        }
    }

    #[must_use]
    pub fn excludes_file(&self, relative: &Path) -> bool {
        if relative.as_os_str().is_empty() {
            return false;
        }
        under_any(&self.exclude, relative)
            || (!self.include.is_empty() && !under_any(&self.include, relative))
    }

    #[must_use]
    pub fn excludes_dir(&self, relative: &Path) -> bool {
        if relative.as_os_str().is_empty() {
            return false;
        }
        if under_any(&self.exclude, relative) {
            return true;
        }
        !self.include.is_empty()
            && !self
                .include
                .iter()
                .any(|path| relative.starts_with(path) || Path::new(path).starts_with(relative))
    }

    #[must_use]
    pub fn pathspecs(&self, base: &Path) -> Option<Vec<String>> {
        let mut specs = Vec::new();
        if self.include.is_empty() {
            specs.push(".".to_string());
        } else {
            for path in &self.include {
                let path = Path::new(path);
                if let Ok(inside) = path.strip_prefix(base) {
                    specs.push(literal_spec(inside));
                } else if base.starts_with(path) {
                    specs.push(".".to_string());
                }
            }
            specs.sort();
            specs.dedup();
            if specs.is_empty() {
                return None;
            }
        }
        for path in &self.exclude {
            let path = Path::new(path);
            if base.starts_with(path) {
                return None;
            }
            if let Ok(inside) = path.strip_prefix(base) {
                specs.push(format!(":(exclude,literal){}", spec_text(inside)));
            }
        }
        Some(specs)
    }
}

fn literal_spec(relative: &Path) -> String {
    if relative.as_os_str().is_empty() {
        ".".to_string()
    } else {
        format!(":(literal){}", spec_text(relative))
    }
}

fn spec_text(relative: &Path) -> String {
    relative.to_string_lossy().replace('\\', "/")
}

fn under_any(list: &[String], relative: &Path) -> bool {
    list.iter().any(|path| relative.starts_with(path))
}

fn normalize_list(label: &str, raw: &[String]) -> Result<Vec<String>, PathScopeError> {
    if raw.len() > MAX_SCOPE_PATHS {
        return Err(PathScopeError(format!(
            "{label}: at most {MAX_SCOPE_PATHS} paths"
        )));
    }
    let mut out = Vec::with_capacity(raw.len());
    for entry in raw {
        out.push(normalize_path(label, entry)?);
    }
    out.sort();
    out.dedup();
    Ok(out)
}

fn normalize_path(label: &str, raw: &str) -> Result<String, PathScopeError> {
    let bad = |why: &str| PathScopeError(format!("{label} path {raw:?}: {why}"));
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(bad("empty"));
    }
    if trimmed.len() > MAX_SCOPE_PATH_BYTES {
        return Err(bad("longer than 512 bytes"));
    }
    if trimmed.contains('\\') || trimmed.chars().any(char::is_control) {
        return Err(bad("use `/` separators and no control characters"));
    }
    let mut parts = Vec::new();
    for component in Path::new(trimmed).components() {
        match component {
            Component::Normal(name) => {
                parts.push(name.to_str().ok_or_else(|| bad("not UTF-8"))?.to_string())
            }
            Component::CurDir => {}
            Component::ParentDir => return Err(bad("`..` is not allowed")),
            Component::RootDir | Component::Prefix(_) => {
                return Err(bad("must be relative to the project root"));
            }
        }
    }
    if parts.is_empty() {
        return Err(bad("names the project root itself"));
    }
    Ok(parts.join("/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scope(include: &[&str], exclude: &[&str]) -> PathScope {
        PathScope::new(
            &include.iter().map(|s| (*s).to_string()).collect::<Vec<_>>(),
            &exclude.iter().map(|s| (*s).to_string()).collect::<Vec<_>>(),
        )
        .unwrap()
    }

    #[test]
    fn paths_normalise_and_unsafe_forms_are_refused_8003() {
        let normal = scope(&["./src/", "src", "docs//guide"], &[]);
        assert_eq!(normal.include(), ["docs/guide", "src"]);
        for bad in ["", "/etc", "../x", "a/../b", ".", "./", "a\\b", "a\nb"] {
            assert!(
                PathScope::new(&[bad.to_string()], &[]).is_err(),
                "{bad:?} must be refused"
            );
        }
        let many = vec!["a".to_string(); MAX_SCOPE_PATHS + 1];
        assert!(PathScope::new(&many, &[]).is_err());
    }

    #[test]
    fn include_and_exclude_decide_files_and_directories_8003() {
        let scoped = scope(&["crates/a", "tools"], &["crates/a/gen"]);
        assert!(!scoped.excludes_file(Path::new("crates/a/src/lib.rs")));
        assert!(!scoped.excludes_file(Path::new("tools/x.rs")));
        assert!(scoped.excludes_file(Path::new("crates/b/lib.rs")));
        assert!(scoped.excludes_file(Path::new("README.md")));
        assert!(scoped.excludes_file(Path::new("crates/a/gen/out.rs")));
        assert!(!scoped.excludes_dir(Path::new("crates")));
        assert!(!scoped.excludes_dir(Path::new("crates/a/src")));
        assert!(scoped.excludes_dir(Path::new("crates/b")));
        assert!(scoped.excludes_dir(Path::new("crates/a/gen")));
        assert!(scoped.excludes_dir(Path::new("crates/a/gen/deep")));
        assert!(scoped.excludes_dir(Path::new("docs")));
        let only_exclude = scope(&[], &["big"]);
        assert!(!only_exclude.excludes_file(Path::new("src/lib.rs")));
        assert!(only_exclude.excludes_file(Path::new("big/x.rs")));
        assert!(scope(&[], &[]).is_empty());
    }

    #[test]
    fn pathspecs_follow_the_listed_base_8003() {
        let scoped = scope(&["crates/a", "tools"], &["crates/a/gen"]);
        assert_eq!(
            scoped.pathspecs(Path::new("")).unwrap(),
            [
                ":(literal)crates/a",
                ":(literal)tools",
                ":(exclude,literal)crates/a/gen"
            ]
        );
        assert_eq!(scoped.pathspecs(Path::new("crates/a/sub")).unwrap(), ["."]);
        assert!(scoped.pathspecs(Path::new("docs")).is_none());
        assert!(scoped.pathspecs(Path::new("crates/a/gen")).is_none());
        assert_eq!(scope(&[], &[]).pathspecs(Path::new("")).unwrap(), ["."]);
    }

    #[test]
    fn the_scope_changes_the_hash_only_when_present_8003() {
        let hash = |scope: &PathScope| {
            let mut hasher = blake3::Hasher::new();
            hasher.update(b"base");
            scope.hash_into(&mut hasher);
            hasher.finalize()
        };
        let base = blake3::hash(b"base");
        assert_eq!(hash(&PathScope::default()), base);
        assert_ne!(hash(&scope(&["src"], &[])), base);
        assert_ne!(hash(&scope(&["src"], &[])), hash(&scope(&[], &["src"])));
    }
}
