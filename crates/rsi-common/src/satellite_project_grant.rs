//! #1258: operator-granted hub project to local project mappings on a satellite.

use crate::satellite::SatelliteUuidV1;
use crate::types::SessionProvider;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use uuid::Uuid;

pub const SATELLITE_PROJECT_GRANT_INVALID: &str = "satellite_project_grant_invalid";
pub const SATELLITE_PROJECT_GRANTS_MAX: usize = 8;
pub const SATELLITE_GRANT_NAME_MAX_CHARS: usize = 64;
pub const SATELLITE_GRANT_LAUNCH_TUPLES_MAX: usize = 4;
pub const SATELLITE_GRANT_MODEL_MAX_BYTES: usize = 128;
pub const SATELLITE_GRANT_EFFORT_MAX_BYTES: usize = 32;
pub const SATELLITE_GRANT_MAX_CONCURRENT_SESSIONS: u8 = 4;
pub const SATELLITE_GRANT_MAX_BUDGET_CENTS: u32 = 10_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SatelliteGrantStarterV1 {
    IssuePipeline,
    IssuePipelineReviewed,
    IssuePipelinePostReview,
    IssueImplementReviewLand,
}

impl SatelliteGrantStarterV1 {
    pub const ALL: [Self; 4] = [
        Self::IssuePipeline,
        Self::IssuePipelineReviewed,
        Self::IssuePipelinePostReview,
        Self::IssueImplementReviewLand,
    ];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::IssuePipeline => "issue_pipeline",
            Self::IssuePipelineReviewed => "issue_pipeline_reviewed",
            Self::IssuePipelinePostReview => "issue_pipeline_post_review",
            Self::IssueImplementReviewLand => "issue_implement_review_land",
        }
    }

    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|starter| starter.as_str() == text)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SatelliteLaunchTupleV1 {
    pub provider: SessionProvider,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SatelliteProjectGrantV1 {
    pub name: String,
    pub hub_installation_id: SatelliteUuidV1,
    pub hub_project_id: SatelliteUuidV1,
    pub local_project_id: SatelliteUuidV1,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub revision: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub launch_tuples: Vec<SatelliteLaunchTupleV1>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub starters: Vec<SatelliteGrantStarterV1>,
    #[serde(default)]
    pub max_concurrent_sessions: u8,
    #[serde(default)]
    pub budget_cents: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<DateTime<Utc>>,
}

impl SatelliteProjectGrantV1 {
    #[must_use]
    pub const fn key(&self) -> (Uuid, Uuid) {
        (self.hub_installation_id.0, self.hub_project_id.0)
    }

    #[must_use]
    pub fn same_terms(&self, other: &Self) -> bool {
        let mut left = self.clone();
        left.revision = other.revision;
        left == *other
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SatelliteProjectLaunchRefusalV1 {
    NotGranted,
    HubNotAllowed,
    Disabled,
    Expired,
    GrantEmpty,
    NoAppointedSeat,
}

impl SatelliteProjectLaunchRefusalV1 {
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::NotGranted => "satellite_project_not_granted",
            Self::HubNotAllowed => "satellite_project_hub_not_allowed",
            Self::Disabled => "satellite_project_grant_disabled",
            Self::Expired => "satellite_project_grant_expired",
            Self::GrantEmpty => "satellite_project_grant_empty",
            Self::NoAppointedSeat => "satellite_project_no_appointed_seat",
        }
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::NotGranted => "not granted",
            Self::HubNotAllowed => "hub not allowed",
            Self::Disabled => "disabled",
            Self::Expired => "expired",
            Self::GrantEmpty => "no launch bound",
            Self::NoAppointedSeat => "no appointed seat",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SatelliteProjectGrantStatusV1 {
    pub name: String,
    pub hub_installation_id: SatelliteUuidV1,
    pub hub_project_id: SatelliteUuidV1,
    pub local_project_id: SatelliteUuidV1,
    pub revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusal: Option<SatelliteProjectLaunchRefusalV1>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seat_session_id: Option<SatelliteUuidV1>,
}

/// # Errors
/// [`SATELLITE_PROJECT_GRANT_INVALID`] when a grant or the list breaks a bound.
pub fn validate_project_grants(grants: &[SatelliteProjectGrantV1]) -> Result<(), &'static str> {
    if grants.len() > SATELLITE_PROJECT_GRANTS_MAX {
        return Err(SATELLITE_PROJECT_GRANT_INVALID);
    }
    let mut names = HashSet::new();
    let mut keys = HashSet::new();
    let mut locals = HashSet::new();
    for grant in grants {
        grant.validate()?;
        let fresh = names.insert(grant.name.as_str())
            && keys.insert(grant.key())
            && locals.insert(grant.local_project_id.0);
        if !fresh {
            return Err(SATELLITE_PROJECT_GRANT_INVALID);
        }
    }
    Ok(())
}

fn valid_name(name: &str) -> bool {
    let count = name.chars().count();
    (1..=SATELLITE_GRANT_NAME_MAX_CHARS).contains(&count)
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

fn valid_token(text: &str, max_bytes: usize) -> bool {
    (1..=max_bytes).contains(&text.len())
        && text
            .chars()
            .all(|c| !c.is_control() && !c.is_whitespace() && c != ';')
}

impl SatelliteLaunchTupleV1 {
    fn is_valid(&self) -> bool {
        valid_token(&self.model, SATELLITE_GRANT_MODEL_MAX_BYTES)
            && self.effort.as_deref().is_none_or(|effort| {
                valid_token(effort, SATELLITE_GRANT_EFFORT_MAX_BYTES)
                    && effort
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
            })
    }
}

fn all_unique<T: Eq + std::hash::Hash>(items: &[T]) -> bool {
    let mut seen = HashSet::new();
    items.iter().all(|item| seen.insert(item))
}

impl SatelliteProjectGrantV1 {
    /// # Errors
    /// [`SATELLITE_PROJECT_GRANT_INVALID`] when a field breaks its bound.
    pub fn validate(&self) -> Result<(), &'static str> {
        let ids_valid = [
            self.hub_installation_id,
            self.hub_project_id,
            self.local_project_id,
        ]
        .iter()
        .all(|id| !id.0.is_nil());
        let valid = valid_name(&self.name)
            && ids_valid
            && self.launch_tuples.len() <= SATELLITE_GRANT_LAUNCH_TUPLES_MAX
            && self
                .launch_tuples
                .iter()
                .all(SatelliteLaunchTupleV1::is_valid)
            && all_unique(&self.launch_tuples)
            && all_unique(&self.starters)
            && self.max_concurrent_sessions <= SATELLITE_GRANT_MAX_CONCURRENT_SESSIONS
            && self.budget_cents <= SATELLITE_GRANT_MAX_BUDGET_CENTS;
        if valid {
            Ok(())
        } else {
            Err(SATELLITE_PROJECT_GRANT_INVALID)
        }
    }

    #[must_use]
    pub fn has_every_bound(&self) -> bool {
        self.max_concurrent_sessions > 0
            && self.budget_cents > 0
            && !self.launch_tuples.is_empty()
            && !self.starters.is_empty()
    }
}

/// # Errors
/// Why the mapping permits nothing, before the local seat is checked.
pub fn evaluate_project_grant<'a>(
    allowed_hubs: &[SatelliteUuidV1],
    grants: &'a [SatelliteProjectGrantV1],
    hub_installation_id: Uuid,
    hub_project_id: Uuid,
    now: DateTime<Utc>,
) -> Result<&'a SatelliteProjectGrantV1, SatelliteProjectLaunchRefusalV1> {
    let grant = grants
        .iter()
        .find(|grant| grant.key() == (hub_installation_id, hub_project_id))
        .ok_or(SatelliteProjectLaunchRefusalV1::NotGranted)?;
    if !allowed_hubs.iter().any(|hub| hub.0 == hub_installation_id) {
        return Err(SatelliteProjectLaunchRefusalV1::HubNotAllowed);
    }
    if !grant.enabled {
        return Err(SatelliteProjectLaunchRefusalV1::Disabled);
    }
    if grant.expires_at.is_some_and(|expires_at| expires_at <= now) {
        return Err(SatelliteProjectLaunchRefusalV1::Expired);
    }
    if !grant.has_every_bound() {
        return Err(SatelliteProjectLaunchRefusalV1::GrantEmpty);
    }
    Ok(grant)
}

/// Format:
/// ```text
/// <name> hub=<uuid> project=<uuid> local=<uuid> [enabled=true] [max=<n>] [budget_cents=<n>]
///   [launch=<Provider>:<effort>:<model>]... [starter=<kind>]... [expires=<rfc3339>] [rev=<n>]
/// entries are joined by "; "
/// ```
///
/// # Errors
/// The first entry or token that does not parse.
pub fn parse_project_grants_text(text: &str) -> Result<Vec<SatelliteProjectGrantV1>, String> {
    text.split(';')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .map(parse_grant_entry)
        .collect()
}

fn parse_uuid_value(name: &str, key: &str, value: &str) -> Result<SatelliteUuidV1, String> {
    Uuid::parse_str(value)
        .ok()
        .filter(|id| id.hyphenated().to_string() == value)
        .map(SatelliteUuidV1)
        .ok_or_else(|| format!("grant `{name}`: invalid {key} `{value}`"))
}

fn parse_number<T: std::str::FromStr>(name: &str, key: &str, value: &str) -> Result<T, String> {
    value
        .parse()
        .map_err(|_| format!("grant `{name}`: invalid {key} `{value}`"))
}

fn parse_launch(name: &str, value: &str) -> Result<SatelliteLaunchTupleV1, String> {
    let invalid = || format!("grant `{name}`: invalid launch `{value}`");
    let mut parts = value.splitn(3, ':');
    let (Some(provider), Some(effort), Some(model)) = (parts.next(), parts.next(), parts.next())
    else {
        return Err(invalid());
    };
    let provider = SessionProvider::parse_name(provider).ok_or_else(invalid)?;
    Ok(SatelliteLaunchTupleV1 {
        provider,
        model: model.to_string(),
        effort: (!effort.is_empty()).then(|| effort.to_string()),
    })
}

#[derive(Default)]
struct GrantFields {
    hub: Option<SatelliteUuidV1>,
    project: Option<SatelliteUuidV1>,
    local: Option<SatelliteUuidV1>,
}

fn parse_grant_entry(entry: &str) -> Result<SatelliteProjectGrantV1, String> {
    let mut tokens = entry.split_whitespace();
    let name = tokens.next().unwrap_or_default().to_string();
    if name.contains('=') {
        return Err(format!("grant entry `{name}` must start with its name"));
    }
    let mut ids = GrantFields::default();
    let mut grant = SatelliteProjectGrantV1 {
        name: name.clone(),
        hub_installation_id: SatelliteUuidV1(Uuid::nil()),
        hub_project_id: SatelliteUuidV1(Uuid::nil()),
        local_project_id: SatelliteUuidV1(Uuid::nil()),
        enabled: false,
        revision: 0,
        launch_tuples: Vec::new(),
        starters: Vec::new(),
        max_concurrent_sessions: 0,
        budget_cents: 0,
        expires_at: None,
    };
    for token in tokens {
        let (key, value) = token
            .split_once('=')
            .ok_or_else(|| format!("grant `{name}`: expected key=value, found `{token}`"))?;
        apply_grant_token(&mut grant, &mut ids, key, value)?;
    }
    let missing = |key: &str| format!("grant `{name}`: missing {key}=");
    grant.hub_installation_id = ids.hub.ok_or_else(|| missing("hub"))?;
    grant.hub_project_id = ids.project.ok_or_else(|| missing("project"))?;
    grant.local_project_id = ids.local.ok_or_else(|| missing("local"))?;
    Ok(grant)
}

fn apply_grant_token(
    grant: &mut SatelliteProjectGrantV1,
    ids: &mut GrantFields,
    key: &str,
    value: &str,
) -> Result<(), String> {
    let name = grant.name.clone();
    match key {
        "hub" => ids.hub = Some(parse_uuid_value(&name, key, value)?),
        "project" => ids.project = Some(parse_uuid_value(&name, key, value)?),
        "local" => ids.local = Some(parse_uuid_value(&name, key, value)?),
        "enabled" => grant.enabled = parse_number(&name, key, value)?,
        "max" => grant.max_concurrent_sessions = parse_number(&name, key, value)?,
        "budget_cents" => grant.budget_cents = parse_number(&name, key, value)?,
        "rev" => grant.revision = parse_number(&name, key, value)?,
        "expires" => grant.expires_at = Some(parse_number(&name, key, value)?),
        "launch" => grant.launch_tuples.push(parse_launch(&name, value)?),
        "starter" => grant.starters.push(
            SatelliteGrantStarterV1::parse(value)
                .ok_or_else(|| format!("grant `{name}`: invalid starter `{value}`"))?,
        ),
        _ => return Err(format!("grant `{name}`: unknown key `{key}`")),
    }
    Ok(())
}

fn provider_name(provider: SessionProvider) -> String {
    serde_json::to_value(provider)
        .ok()
        .and_then(|value| value.as_str().map(str::to_string))
        .unwrap_or_default()
}

fn format_grant(grant: &SatelliteProjectGrantV1) -> String {
    let mut parts = vec![
        grant.name.clone(),
        format!("hub={}", grant.hub_installation_id.0),
        format!("project={}", grant.hub_project_id.0),
        format!("local={}", grant.local_project_id.0),
        format!("enabled={}", grant.enabled),
        format!("max={}", grant.max_concurrent_sessions),
        format!("budget_cents={}", grant.budget_cents),
    ];
    parts.extend(grant.launch_tuples.iter().map(|tuple| {
        format!(
            "launch={}:{}:{}",
            provider_name(tuple.provider),
            tuple.effort.as_deref().unwrap_or_default(),
            tuple.model
        )
    }));
    parts.extend(
        grant
            .starters
            .iter()
            .map(|starter| format!("starter={}", starter.as_str())),
    );
    if let Some(expires_at) = grant.expires_at {
        parts.push(format!(
            "expires={}",
            expires_at.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true)
        ));
    }
    parts.push(format!("rev={}", grant.revision));
    parts.join(" ")
}

#[must_use]
pub fn format_project_grants_text(grants: &[SatelliteProjectGrantV1]) -> String {
    grants
        .iter()
        .map(format_grant)
        .collect::<Vec<_>>()
        .join("; ")
}

#[cfg(test)]
#[path = "satellite_project_grant_tests.rs"]
mod tests;
