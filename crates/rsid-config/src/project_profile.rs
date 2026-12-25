use crate::settlement_declaration::SettlementDeclaration;
use rsi_common::agent_jobs::{
    JOB_MAX_TOKEN_BYTES, JOB_TEST_TIMEOUT_MAX_MINS, JOB_TEST_TIMEOUT_MIN_MINS,
    PROJECT_MAX_JOB_FEATURES, cargo_feature_name,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const PROFILE_PATH: &str = rsi_common::identity::PROJECT_PROFILE_PATH;
pub const INTEGRATION_BRANCH_PROTECTED: &str = "integration_branch_protected";
pub const INTEGRATION_TARGET_UNRESOLVED: &str = "integration_target_unresolved";
pub const MAX_MANIFEST_BYTES: u64 = 64 * 1024;
pub const MAX_RECIPES: usize = 64;
const MAX_CPU_QUOTA_PERCENT: u64 = 1600;
const MAX_RESOURCES: usize = 32;
const MAX_REVIEW_PATHS: usize = 128;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Recipe {
    pub runner: Runner,
    #[serde(default)]
    pub target: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub argv: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub python: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_only: Option<bool>,
    pub timeout_minutes: u32,
    pub cpu_quota_percent: u64,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Runner {
    Just,
    Make,
    Go,
    Pytest,
    Unittest,
    Npm,
    Pnpm,
    Yarn,
    Bun,
    NodeTest,
    Exec,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ProjectProfile {
    pub version: u32,
    #[serde(default)]
    pub recipes: BTreeMap<String, Recipe>,
    #[serde(default)]
    pub verification: Vec<String>,
    pub build: Option<String>,
    pub integration: Option<Integration>,
    #[serde(default)]
    pub warnings: WarningPolicy,
    #[serde(default)]
    pub resources: BTreeMap<String, Resource>,
    pub cleanup: Option<String>,
    #[serde(default)]
    pub settlement: SettlementDeclaration,
    #[serde(default)]
    pub review: ReviewDeclaration,
    #[serde(default)]
    pub job_features: Vec<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ReviewDeclaration {
    #[serde(default)]
    pub paths: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Integration {
    pub branch: String,
    pub mode: LandingMode,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LandingMode {
    Queue,
    FastForward,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WarningPolicy {
    #[default]
    Generic,
    NoNewRustWarnings,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Resource {
    pub path: String,
    pub setup: Option<String>,
    pub cleanup: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProfileError {
    Io,
    Invalid(String),
    UnknownVersion(u32),
    UnsafePath(String),
    AmbiguousOwnership(String),
    ConflictingRecipe(String),
    UnknownRecipe(String),
    MissingRecipeFile(String),
    Detection(String),
}

impl std::fmt::Display for ProfileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io => write!(f, "the project declarations cannot be read"),
            Self::Invalid(detail) => f.write_str(detail),
            Self::UnknownVersion(version) => write!(
                f,
                "{PROFILE_PATH}: version {version} is not supported (use version = 1)"
            ),
            Self::UnsafePath(path) => write!(
                f,
                "{path}: unsafe path (a symlink, traversal, non-directory or reserved name)"
            ),
            Self::AmbiguousOwnership(path) => write!(
                f,
                "resources path {path}: overlaps another resource or a nested repository"
            ),
            Self::ConflictingRecipe(name) => write!(
                f,
                "recipes.{name}: {PROFILE_PATH} and .rsi/jobs.toml declare it differently"
            ),
            Self::UnknownRecipe(name) => write!(
                f,
                "{PROFILE_PATH}: role {name:?} names no [recipes.{name}] declaration"
            ),
            Self::MissingRecipeFile(file) => {
                write!(
                    f,
                    "{file}: a declared role's recipe runner needs this local file"
                )
            }
            Self::Detection(detail) => f.write_str(detail),
        }
    }
}

#[must_use]
pub fn toml_detail(error: &toml::de::Error, text: &str) -> String {
    let message = error.message().trim();
    match error.span() {
        Some(span) => {
            let line = text
                .get(..span.start)
                .map_or(0, |head| head.matches('\n').count())
                + 1;
            format!("line {line}: {message}")
        }
        None => message.to_owned(),
    }
}

#[must_use]
pub fn target_token(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= JOB_MAX_TOKEN_BYTES
        && !value.starts_with('-')
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

/// # Errors
/// Returns the first recipe field outside the allowlist.
pub fn validate_recipes(recipes: &BTreeMap<String, Recipe>) -> std::result::Result<(), String> {
    if recipes.len() > MAX_RECIPES {
        return Err(format!(
            "recipes: {} recipes is over the {MAX_RECIPES} limit",
            recipes.len()
        ));
    }
    let token = format!(
        "1-{JOB_MAX_TOKEN_BYTES} ASCII letters, digits, '_', '-' or '.', not starting with '-'"
    );
    for (name, recipe) in recipes {
        if !target_token(name) {
            return Err(format!("recipes.{name:?}: a recipe name must be {token}"));
        }
        let has_target = matches!(
            recipe.runner,
            Runner::Make | Runner::Just | Runner::Npm | Runner::Pnpm | Runner::Yarn | Runner::Bun
        );
        if (has_target && !target_token(&recipe.target))
            || (!has_target && !recipe.target.is_empty())
        {
            return Err(format!(
                "recipes.{name}.target {:?}: a target must be {token}",
                recipe.target
            ));
        }
        if recipe.args.len() > 32
            || recipe.argv.len() > 32
            || recipe
                .args
                .iter()
                .chain(&recipe.argv)
                .any(|arg| arg.len() > 256 || arg.contains(['\0', '\n', '\r']))
        {
            return Err(format!(
                "recipes.{name}: args and argv must contain at most 32 bounded literal tokens"
            ));
        }
        if matches!(recipe.runner, Runner::Exec) != !recipe.argv.is_empty()
            || recipe
                .argv
                .first()
                .is_some_and(|program| !target_token(program))
        {
            return Err(format!(
                "recipes.{name}.argv: exec requires a bare program on PATH"
            ));
        }
        if let Some(python) = &recipe.python
            && (!matches!(recipe.runner, Runner::Pytest | Runner::Unittest)
                || python.is_empty()
                || python.starts_with('-')
                || python.contains(['\\', '\0', '\n', '\r'])
                || python
                    .split('/')
                    .any(|part| part == "." || part == ".." || !target_token(part)))
        {
            return Err(format!(
                "recipes.{name}.python: expected a bare name or tree-relative path"
            ));
        }
        if let Some(report) = &recipe.report {
            let path = report
                .strip_prefix("junit:")
                .or_else(|| report.strip_prefix("tap:"));
            if path.is_none_or(|path| relative_directory(path).is_err()) {
                return Err(format!(
                    "recipes.{name}.report: expected junit:<relative path> or tap:<relative path>"
                ));
            }
        }
        if !(JOB_TEST_TIMEOUT_MIN_MINS..=JOB_TEST_TIMEOUT_MAX_MINS)
            .contains(&recipe.timeout_minutes)
        {
            return Err(format!(
                "recipes.{name}.timeout_minutes {} is outside {JOB_TEST_TIMEOUT_MIN_MINS}-{JOB_TEST_TIMEOUT_MAX_MINS}",
                recipe.timeout_minutes
            ));
        }
        if !(1..=MAX_CPU_QUOTA_PERCENT).contains(&recipe.cpu_quota_percent) {
            return Err(format!(
                "recipes.{name}.cpu_quota_percent {} is outside 1-{MAX_CPU_QUOTA_PERCENT}",
                recipe.cpu_quota_percent
            ));
        }
    }
    Ok(())
}

fn invalid(detail: impl std::fmt::Display) -> ProfileError {
    ProfileError::Invalid(format!("{PROFILE_PATH}: {detail}"))
}

/// # Errors
/// Returns a typed [`ProfileError`] when the declaration is oversized, malformed, unsupported or fails schema validation.
pub fn parse(text: &str) -> Result<ProjectProfile, ProfileError> {
    if text.len() as u64 > MAX_MANIFEST_BYTES {
        return Err(invalid(format!("over the {MAX_MANIFEST_BYTES}-byte limit")));
    }
    let value: toml::Value = toml::from_str(text).map_err(|e| invalid(toml_detail(&e, text)))?;
    let version = value
        .get("version")
        .and_then(toml::Value::as_integer)
        .and_then(|v| u32::try_from(v).ok())
        .ok_or_else(|| invalid("version: missing or not an integer (use version = 1)"))?;
    if version != 1 {
        return Err(ProfileError::UnknownVersion(version));
    }
    let profile: ProjectProfile =
        toml::from_str(text).map_err(|e| invalid(toml_detail(&e, text)))?;
    validate_recipes(&profile.recipes).map_err(invalid)?;
    if profile.verification.len() > 64 {
        return Err(invalid("verification: more than 64 recipe names"));
    }
    if profile.resources.len() > MAX_RESOURCES {
        return Err(invalid(format!("resources: more than {MAX_RESOURCES}")));
    }
    profile.settlement.validate().map_err(invalid)?;
    validate_job_features(&profile.job_features).map_err(invalid)?;
    if profile.review.paths.len() > MAX_REVIEW_PATHS {
        return Err(invalid(format!(
            "review.paths: more than {MAX_REVIEW_PATHS}"
        )));
    }
    for path in &profile.review.paths {
        let literal = !path.contains(['*', '?', '[', '\\'])
            && path
                .strip_suffix('/')
                .unwrap_or(path)
                .split('/')
                .all(|part| !matches!(part, "" | "." | ".."));
        if !literal {
            return Err(invalid(format!(
                "review.paths {path:?}: name a repository-relative file or directory, without globs"
            )));
        }
    }
    if let Some(integration) = &profile.integration
        && !branch_name(&integration.branch)
    {
        return Err(invalid(format!(
            "integration.branch {:?}: not a portable branch name",
            integration.branch
        )));
    }
    for (name, resource) in &profile.resources {
        if !target_token(name) {
            return Err(invalid(format!(
                "resources.{name:?}: not a valid resource name"
            )));
        }
        relative_directory(&resource.path)?;
    }
    for name in role_names(&profile) {
        if !target_token(name) || matches!(name, "scoped-test" | "scoped-test-tmpfs") {
            return Err(invalid(format!(
                "role {name:?}: must name a recipe, never the retired scoped-test roles"
            )));
        }
    }
    Ok(profile)
}

pub fn validate_job_features(features: &[String]) -> std::result::Result<(), String> {
    if features.len() > PROJECT_MAX_JOB_FEATURES {
        return Err(format!(
            "job_features: more than {PROJECT_MAX_JOB_FEATURES} entries"
        ));
    }
    for (i, feature) in features.iter().enumerate() {
        if !cargo_feature_name(feature) {
            return Err(format!(
                "job_features[{i}] {feature:?}: not a plain cargo feature name (letters, digits, `_`, `-`, `.`; no leading `-`, space, comma or path)"
            ));
        }
        if features[..i].contains(feature) {
            return Err(format!("job_features[{i}] {feature:?}: listed twice"));
        }
    }
    Ok(())
}

#[must_use]
pub fn branch_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 200
        && name != "HEAD"
        && !name.starts_with('-')
        && !name.starts_with("refs/")
        && !name.contains("..")
        && name.split('/').all(|part| {
            !part.is_empty()
                && !part.starts_with('.')
                && !part.ends_with('.')
                && !(part.len() >= 5
                    && part.as_bytes()[part.len() - 5..].eq_ignore_ascii_case(b".lock"))
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        })
}

/// # Errors
/// Returns the queue's refusal for a nonportable or protected integration branch.
pub fn check_integration_branch(branch: &str, default_branch: Option<&str>) -> Result<(), String> {
    if !branch_name(branch) {
        return Err(format!(
            "{INTEGRATION_TARGET_UNRESOLVED}: integration branch {branch:?} is not a portable branch name"
        ));
    }
    if matches!(branch, "main" | "master") || Some(branch) == default_branch {
        return Err(format!(
            "{INTEGRATION_BRANCH_PROTECTED}: integration branch {branch:?} is main, master or the remote default branch; declare another [integration] branch in {PROFILE_PATH} on the default branch"
        ));
    }
    Ok(())
}

#[must_use]
pub fn role_names(profile: &ProjectProfile) -> Vec<&str> {
    profile
        .verification
        .iter()
        .map(String::as_str)
        .chain(profile.build.as_deref())
        .chain(profile.cleanup.as_deref())
        .chain(profile.resources.values().flat_map(|r| {
            [r.setup.as_deref(), r.cleanup.as_deref()]
                .into_iter()
                .flatten()
        }))
        .collect()
}

/// # Errors
/// Returns [`ProfileError::UnsafePath`] when `path` is not a safe portable relative directory.
pub fn relative_directory(path: &str) -> Result<(), ProfileError> {
    if path.is_empty()
        || path.len() > 512
        || path.split('/').any(|part| {
            part.is_empty()
                || matches!(part, "." | "..")
                || part.starts_with('.')
                || part.ends_with('.')
                || part
                    .bytes()
                    .any(|b| !b.is_ascii_alphanumeric() && !matches!(b, b'-' | b'_' | b'.'))
                || matches!(
                    part.split('.')
                        .next()
                        .unwrap_or("")
                        .to_ascii_uppercase()
                        .as_str(),
                    "CON"
                        | "PRN"
                        | "AUX"
                        | "NUL"
                        | "COM1"
                        | "COM2"
                        | "COM3"
                        | "COM4"
                        | "COM5"
                        | "COM6"
                        | "COM7"
                        | "COM8"
                        | "COM9"
                        | "LPT1"
                        | "LPT2"
                        | "LPT3"
                        | "LPT4"
                        | "LPT5"
                        | "LPT6"
                        | "LPT7"
                        | "LPT8"
                        | "LPT9"
                )
        })
    {
        return Err(ProfileError::UnsafePath(path.into()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_validates_schema_integration_and_branch_names_8736() {
        let parsed = parse(
            "version = 1\n\
             verification = ['test']\n\
             [integration]\n\
             branch = 'ci/develop'\n\
             mode = 'fast_forward'\n\
             [recipes.test]\n\
             runner = 'make'\n\
             target = 'test'\n\
             timeout_minutes = 20\n\
             cpu_quota_percent = 200\n",
        )
        .expect("valid profile");
        assert_eq!(
            parsed.integration,
            Some(Integration {
                branch: "ci/develop".into(),
                mode: LandingMode::FastForward,
            })
        );
        assert_eq!(role_names(&parsed), vec!["test"]);
        assert_eq!(parse("version = 2\n"), Err(ProfileError::UnknownVersion(2)));

        for invalid in [
            "version = 1\nunknown_top = true\n[integration]\nbranch = 'develop'\nmode = 'queue'\n",
            "version = 1\n[integration]\nbranch = 'feat.lock'\nmode = 'queue'\n",
            "version = 1\n[integration]\nbranch = 'feat.LOCK'\nmode = 'queue'\n",
            "version = 1\n[integration]\nbranch = 'HEAD'\nmode = 'queue'\n",
            "version = 1\n[integration]\nbranch = 'refs/heads/main'\nmode = 'queue'\n",
            "version = 1\n[review]\npaths = ['src/*.rs']\n",
        ] {
            assert!(
                matches!(parse(invalid), Err(ProfileError::Invalid(_))),
                "{invalid}"
            );
        }
        assert!(branch_name("develop"));
        assert!(branch_name("ci/integ"));
        assert!(!branch_name("feat.lock"));
        assert!(!branch_name("feat.LOCK"));
        assert!(!branch_name("a/b.LoCk"));
        assert!(!branch_name("refs/heads/develop"));
        assert!(!branch_name("../bad"));
        assert_eq!(relative_directory("build/out"), Ok(()));
        assert_eq!(
            relative_directory("../escape"),
            Err(ProfileError::UnsafePath("../escape".into()))
        );
        assert!(target_token("check-cpu"));
        assert!(!target_token("--eval"));
    }
}
