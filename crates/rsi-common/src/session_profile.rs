// #9764: Typed per-launch session prompt and tool-list profiles loaded from
// #9764: embedded JSON data (`assets/session_profiles.json`), with a default
// #9764: per provider and safe no-follow loading of the project's `AGENTS.md`.

use std::collections::{BTreeMap, HashSet};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use serde::{Deserialize, Serialize};

use crate::types::SessionProvider;

/// Flag passed to `seed-agent-mcp` alongside `--seed` when a profile selects
/// `ControlToolsMode::OnDemand`.
pub const ON_DEMAND_MCP_ARG: &str = "--on-demand";

/// Compact MCP dispatcher tool advertised in `--on-demand` mode alongside
/// `rsi_control_authority_catalog`.
pub const ON_DEMAND_CALL_TOOL: &str = "rsi_control_call";

/// Upper bound on reading a project's `AGENTS.md` into a profile system prompt.
pub const MAX_AGENTS_MD_BYTES: usize = 128 * 1024;

const EMBEDDED_PROFILES_JSON: &str = include_str!("../assets/session_profiles.json");

/// Typed identifier of a session launch profile.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Ord, PartialOrd, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum SessionProfileId {
    #[default]
    Default,
    Lean,
}

impl SessionProfileId {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Lean => "lean",
        }
    }

    #[must_use]
    pub fn parse_exact(raw: &str) -> Option<Self> {
        match raw {
            "default" => Some(Self::Default),
            "lean" => Some(Self::Lean),
            _ => None,
        }
    }
}

impl std::fmt::Display for SessionProfileId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Built-in tools named by a profile's explicit tool list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum BuiltinTool {
    Bash,
    Read,
    Edit,
    Write,
}

impl BuiltinTool {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Bash => "Bash",
            Self::Read => "Read",
            Self::Edit => "Edit",
            Self::Write => "Write",
        }
    }
}

/// How Seed's own control tools (`seed-agent-mcp`) are exposed to the session.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ControlToolsMode {
    #[default]
    Full,
    OnDemand,
}

/// Resolved data definition of one provider's profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderSessionProfile {
    pub id: SessionProfileId,
    pub prompt: Option<String>,
    pub include_agents_md: bool,
    pub builtin_tools: Option<Vec<BuiltinTool>>,
    pub control_tools: ControlToolsMode,
    pub trim_optional_tools: bool,
}

/// Refusal returned when a launch or CLI flag names an unknown profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownSessionProfileError {
    pub provider: SessionProvider,
    pub requested: String,
    pub known: Vec<&'static str>,
}

impl std::fmt::Display for UnknownSessionProfileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "unknown profile `{}` for {:?}; known profiles: {}",
            self.requested,
            self.provider,
            self.known.join(", ")
        )
    }
}

impl std::error::Error for UnknownSessionProfileError {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCatalog {
    version: u32,
    prompts: BTreeMap<String, String>,
    providers: Vec<RawProviderCatalog>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawProviderCatalog {
    provider: SessionProvider,
    default: SessionProfileId,
    profiles: Vec<RawProfile>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawProfile {
    id: SessionProfileId,
    prompt: Option<String>,
    include_agents_md: bool,
    builtin_tools: Option<Vec<BuiltinTool>>,
    control_tools: ControlToolsMode,
    trim_optional_tools: bool,
}

struct ProviderEntry {
    provider: SessionProvider,
    default: SessionProfileId,
    profiles: Vec<ProviderSessionProfile>,
}

struct ValidatedCatalog {
    providers: Vec<ProviderEntry>,
    fallback_default: ProviderSessionProfile,
}

impl ValidatedCatalog {
    fn parse_and_validate(src: &str) -> Result<Self, String> {
        let raw: RawCatalog =
            serde_json::from_str(src).map_err(|e| format!("session_profiles.json parse: {e}"))?;
        if raw.version != 1 {
            return Err(format!("expected version 1, found {}", raw.version));
        }
        for (key, prompt) in &raw.prompts {
            if key.trim().is_empty() || prompt.trim().is_empty() || prompt.contains('\0') {
                return Err(format!("invalid prompt entry `{key}`"));
            }
        }
        let mut seen_providers = HashSet::new();
        let mut providers = Vec::with_capacity(raw.providers.len());
        for entry in raw.providers {
            if !seen_providers.insert(entry.provider) {
                return Err(format!("duplicate provider {:?}", entry.provider));
            }
            let mut seen_ids = HashSet::new();
            let mut profiles = Vec::with_capacity(entry.profiles.len());
            for prof in entry.profiles {
                if !seen_ids.insert(prof.id) {
                    return Err(format!(
                        "duplicate profile `{}` for {:?}",
                        prof.id, entry.provider
                    ));
                }
                if let Some(tools) = &prof.builtin_tools {
                    if tools.is_empty()
                        || tools.iter().copied().collect::<HashSet<_>>().len() != tools.len()
                    {
                        return Err(format!(
                            "builtin_tools for {:?}/`{}` must be non-empty and unique",
                            entry.provider, prof.id
                        ));
                    }
                }
                let prompt = match prof.prompt {
                    Some(key) => Some(
                        raw.prompts
                            .get(&key)
                            .ok_or_else(|| {
                                format!(
                                    "unknown prompt `{key}` in {:?}/`{}`",
                                    entry.provider, prof.id
                                )
                            })?
                            .clone(),
                    ),
                    None => None,
                };
                profiles.push(ProviderSessionProfile {
                    id: prof.id,
                    prompt,
                    include_agents_md: prof.include_agents_md,
                    builtin_tools: prof.builtin_tools,
                    control_tools: prof.control_tools,
                    trim_optional_tools: prof.trim_optional_tools,
                });
            }
            if !profiles.iter().any(|p| p.id == entry.default) {
                return Err(format!(
                    "default profile `{}` missing from {:?}",
                    entry.default, entry.provider
                ));
            }
            providers.push(ProviderEntry {
                provider: entry.provider,
                default: entry.default,
                profiles,
            });
        }
        Ok(Self {
            providers,
            fallback_default: ProviderSessionProfile {
                id: SessionProfileId::Default,
                prompt: None,
                include_agents_md: false,
                builtin_tools: None,
                control_tools: ControlToolsMode::Full,
                trim_optional_tools: false,
            },
        })
    }

    fn entry(&self, provider: SessionProvider) -> Option<&ProviderEntry> {
        self.providers.iter().find(|e| e.provider == provider)
    }
}

static CATALOG: LazyLock<ValidatedCatalog> = LazyLock::new(|| {
    ValidatedCatalog::parse_and_validate(EMBEDDED_PROFILES_JSON)
        .expect("embedded session_profiles.json must be valid")
});

/// Configured default profile for `provider`.
#[must_use]
pub fn default_profile_for(provider: SessionProvider) -> SessionProfileId {
    CATALOG
        .entry(provider)
        .map_or(SessionProfileId::Default, |e| e.default)
}

/// Known profile names for `provider`, in declaration order.
#[must_use]
pub fn known_profile_names(provider: SessionProvider) -> Vec<&'static str> {
    match CATALOG.entry(provider) {
        Some(entry) => entry.profiles.iter().map(|p| p.id.as_str()).collect(),
        None => vec![SessionProfileId::Default.as_str()],
    }
}

/// Resolve an optional caller-supplied profile name against `provider`'s
/// declared profiles, refusing unknown names with the known list.
pub fn resolve_profile(
    provider: SessionProvider,
    requested: Option<&str>,
) -> Result<SessionProfileId, UnknownSessionProfileError> {
    let Some(raw) = requested else {
        return Ok(default_profile_for(provider));
    };
    let known = known_profile_names(provider);
    if let Some(id) = SessionProfileId::parse_exact(raw)
        && known.contains(&id.as_str())
    {
        return Ok(id);
    }
    Err(UnknownSessionProfileError {
        provider,
        requested: raw.to_string(),
        known,
    })
}

/// Look up the resolved profile data for `(provider, id)`.
#[must_use]
pub fn profile_spec(provider: SessionProvider, id: SessionProfileId) -> &'static ProviderSessionProfile {
    CATALOG
        .entry(provider)
        .and_then(|e| e.profiles.iter().find(|p| p.id == id))
        .unwrap_or(&CATALOG.fallback_default)
}

fn project_search_dirs_and_root(working_dir: &Path) -> (Vec<PathBuf>, PathBuf) {
    let mut dirs = Vec::new();
    let mut found_git = false;
    for dir in working_dir.ancestors() {
        dirs.push(dir.to_path_buf());
        if std::fs::symlink_metadata(dir.join(".git")).is_ok() {
            found_git = true;
            break;
        }
    }
    if !found_git {
        dirs.truncate(1);
    }
    let root = dirs
        .last()
        .cloned()
        .unwrap_or_else(|| working_dir.to_path_buf());
    (dirs, root)
}

fn read_regular_file_no_follow(path: &Path, root: &Path) -> Option<String> {
    let sym = std::fs::symlink_metadata(path).ok()?;
    if !sym.file_type().is_file() {
        return None;
    }
    let canonical_root = std::fs::canonicalize(root).ok()?;
    let canonical_path = std::fs::canonicalize(path).ok()?;
    if !canonical_path.starts_with(&canonical_root) {
        return None;
    }
    #[cfg(unix)]
    let file = {
        use std::os::unix::fs::OpenOptionsExt as _;
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
            .open(path)
            .ok()?
    };
    #[cfg(not(unix))]
    let file = std::fs::File::open(path).ok()?;
    if !file.metadata().ok()?.file_type().is_file() {
        return None;
    }
    let mut buf = Vec::new();
    file.take((MAX_AGENTS_MD_BYTES as u64).saturating_add(1))
        .read_to_end(&mut buf)
        .ok()?;
    if buf.len() > MAX_AGENTS_MD_BYTES {
        return None;
    }
    let text = String::from_utf8(buf).ok()?;
    if text.contains('\0') {
        return None;
    }
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// Safely read the project's `AGENTS.md` from `working_dir` (up to the
/// enclosing `.git` root) without following symlinks or escaping the tree.
#[must_use]
pub fn load_project_agents_md(working_dir: &Path) -> Option<String> {
    let (dirs, root) = project_search_dirs_and_root(working_dir);
    for dir in dirs {
        if let Some(content) = read_regular_file_no_follow(&dir.join("AGENTS.md"), &root) {
            return Some(content);
        }
    }
    None
}

/// Compose the system prompt contributed by `(provider, id)` for `working_dir`.
/// Returns `None` when the profile specifies no custom prompt (such as `default`).
#[must_use]
pub fn compose_profile_system_prompt(
    provider: SessionProvider,
    id: SessionProfileId,
    working_dir: Option<&Path>,
) -> Option<String> {
    let spec = profile_spec(provider, id);
    let base = spec.prompt.as_deref()?;
    if spec.include_agents_md
        && let Some(agents) = working_dir.and_then(load_project_agents_md)
    {
        return Some(format!("{base}\n\n{agents}"));
    }
    Some(base.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_catalog_resolves_defaults_and_refuses_unknown_names() {
        for provider in [
            SessionProvider::Claude,
            SessionProvider::Codex,
            SessionProvider::Antigravity,
            SessionProvider::Harness,
        ] {
            assert_eq!(default_profile_for(provider), SessionProfileId::Default);
            assert_eq!(
                resolve_profile(provider, None),
                Ok(SessionProfileId::Default)
            );
            assert_eq!(
                resolve_profile(provider, Some("default")),
                Ok(SessionProfileId::Default)
            );
        }

        for provider in [
            SessionProvider::Claude,
            SessionProvider::Codex,
            SessionProvider::Antigravity,
        ] {
            assert_eq!(
                known_profile_names(provider),
                vec!["default", "lean"],
                "{provider:?}"
            );
            assert_eq!(
                resolve_profile(provider, Some("lean")),
                Ok(SessionProfileId::Lean)
            );
            let err = resolve_profile(provider, Some("bogus")).unwrap_err();
            let msg = err.to_string();
            assert!(
                msg.contains("bogus") && msg.contains("default, lean"),
                "{msg}"
            );
        }

        assert_eq!(known_profile_names(SessionProvider::Harness), vec!["default"]);
        let harness_err = resolve_profile(SessionProvider::Harness, Some("lean")).unwrap_err();
        assert!(harness_err.to_string().contains("known profiles: default"));

        let claude_lean = profile_spec(SessionProvider::Claude, SessionProfileId::Lean);
        assert_eq!(
            claude_lean.builtin_tools,
            Some(vec![
                BuiltinTool::Bash,
                BuiltinTool::Read,
                BuiltinTool::Edit,
                BuiltinTool::Write,
            ])
        );
        assert_eq!(claude_lean.control_tools, ControlToolsMode::OnDemand);
        assert!(claude_lean.include_agents_md);
    }

    #[test]
    fn compose_profile_prompt_loads_repo_agents_md_and_refuses_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        let sub = repo.join("sub");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(repo.join("AGENTS.md"), "# Rules\nKeep core in Rust.\n").unwrap();

        assert_eq!(
            compose_profile_system_prompt(
                SessionProvider::Claude,
                SessionProfileId::Default,
                Some(&sub),
            ),
            None
        );

        let composed = compose_profile_system_prompt(
            SessionProvider::Claude,
            SessionProfileId::Lean,
            Some(&sub),
        )
        .expect("claude lean prompt");
        assert!(composed.contains("Bash, Read, Edit and Write"));
        assert!(composed.contains("# Rules\nKeep core in Rust."));

        #[cfg(unix)]
        {
            let outside = dir.path().join("secret.txt");
            std::fs::write(&outside, "DO_NOT_READ").unwrap();
            std::fs::remove_file(repo.join("AGENTS.md")).unwrap();
            std::os::unix::fs::symlink(&outside, repo.join("AGENTS.md")).unwrap();
            assert_eq!(load_project_agents_md(&repo), None);
        }
    }
}
