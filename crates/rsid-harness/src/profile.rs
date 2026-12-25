//! #5962 slice 1: model-family Harness profiles, identity only.
//!
//! A profile names the agent environment around a fixed model; the route adapter
//! stays responsible for a valid protocol. Every family resolves today to the base
//! behaviour (the empty override set), so the prompt, the tool body and every
//! outgoing request are exactly what they were before profiles existed; what a
//! profile adds is a stable, versioned identity (`ProfileId` plus an effective
//! digest) that a session records once and a continuation checks.
//!
//! Resolution is pure: it never reads credentials, endpoint URLs, tool policy or
//! effort (those override a profile preference and are never granted by one), and
//! it never sets a wire feature. A custom endpoint or an unrecognised model
//! resolves to the base profile whatever its name resembles.
//!
//! Slice 3 adds [`resolve_explicit`]: a bench run config may name the profile its
//! trials run under (base against a family, on one built artifact), which is the
//! only way a session gets a profile other than its resolved one.
//!
//! Slice 4 adds the first family override, `deep_seek` revision 2: the
//! [`PromptPolicy::BoundedStepOutput`] prompt seam, a short model-facing addendum
//! after the base text (evidence in its asset header). A defined revision is not a
//! promoted one: production selection uses [`ProfileId::promoted`], still revision
//! 1 (base behaviour) for every family, so only a bench run that names
//! `deep_seek:2` sends the addendum until a paired evaluation promotes it. The
//! addendum text is folded into the effective digest, so an edit to it can never
//! pass as the same profile.
//!
//! #7513 defines `base` revision 2, the [`ContextPolicy::BoundedReads`] seam: a
//! whole-file `read_file` returns a 200-line default slice. Like `deep_seek:2` it
//! is reached only by a bench run that names it until a paired run promotes it.
//!
//! #7510 adds the cache seam: each model family's newest revision (`deep_seek` 3, the
//! others 2) is [`CachePreference::Hygiene`] alone, benchmark-only like `deep_seek:2`
//! (see `cache_hygiene`).
//!
//! Mac #1385 adds [`resolve_launch`], the one call a launch makes: a bench run config's
//! choice, else the choice of the worktree's eval profile (`.rsi-eval/harness.json`), else
//! [`resolve`]. A bench choice that cannot hold refuses the launch; an eval choice that
//! cannot is not applied and is reported, because a file in a worktree must never be able
//! to make an ordinary launch fail.
//!
//! The revision table is flat: [`effective`] applies an id's overrides to revision 1 of
//! the base, never to another revision. A profile that combines two measured changes is a
//! new revision that restates both, and promoting `base:2` changes no family session until
//! that family gets a revision restating it.

use rsi_common::bench_profile::BenchProfileChoice;
use rsi_common::model_utils::{VendorFamily, vendor_family};
use rsi_common::types::{ConversationEvent, EventType, SessionProvider};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use uuid::Uuid;

/// The stream event a Harness launch emits with its selection; the monitor
/// stores it as a System row carrying [`PROFILE_METADATA_KEY`].
pub const PROFILE_SELECTED_EVENT: &str = "harness_profile_selected";
/// The metadata key of the stored System row.
pub const PROFILE_METADATA_KEY: &str = "harness_profile";
/// Layout version of a recorded selection.
pub const SELECTION_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProfileFamily {
    Base,
    Anthropic,
    OpenAi,
    DeepSeek,
    ZAi,
    Google,
}

impl ProfileFamily {
    fn of(family: VendorFamily) -> Option<Self> {
        match family {
            VendorFamily::Anthropic => Some(Self::Anthropic),
            VendorFamily::OpenAi => Some(Self::OpenAi),
            VendorFamily::DeepSeek => Some(Self::DeepSeek),
            VendorFamily::ZAi => Some(Self::ZAi),
            VendorFamily::Google => Some(Self::Google),
            VendorFamily::MoonshotAi | VendorFamily::MiniMax | VendorFamily::ThinkingMachines => {
                None
            }
        }
    }
}

/// A family and a revision of its definition; bumping a revision is how a profile
/// change stays distinguishable from the same inputs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileId {
    pub family: ProfileFamily,
    pub revision: u32,
}

impl ProfileId {
    pub const BASE: Self = Self {
        family: ProfileFamily::Base,
        revision: 1,
    };

    /// The newest revision this build defines for `family` (a bench run may name any
    /// revision up to it).
    #[must_use]
    pub const fn latest(family: ProfileFamily) -> Self {
        Self {
            family,
            revision: match family {
                // #5962 slice 4: the bounded-step-output prompt seam (r2); #7510:
                // cache hygiene (r3). Benchmark-only.
                ProfileFamily::DeepSeek => 3,
                // #7510: cache hygiene, benchmark-only.
                ProfileFamily::Anthropic
                | ProfileFamily::OpenAi
                | ProfileFamily::ZAi
                | ProfileFamily::Google => 2,
                // #7513: bounded whole-file reads, benchmark-only until a paired run.
                ProfileFamily::Base => 2,
            },
        }
    }

    /// #5962 slice 4: the revision production resolution selects for `family`. A new
    /// revision is promoted only after a paired evaluation shows it helps; until then
    /// every family resolves to revision 1, the base behaviour.
    #[must_use]
    pub const fn promoted(family: ProfileFamily) -> Self {
        Self {
            family,
            revision: 1,
        }
    }

    /// Whether this build defines the revision.
    #[must_use]
    pub fn is_known(self) -> bool {
        (1..=Self::latest(self.family).revision).contains(&self.revision)
    }

    /// #5962 slice 3: the id a bench run config names, when this build defines it.
    #[must_use]
    pub fn from_choice(choice: &BenchProfileChoice) -> Option<Self> {
        let family =
            serde_json::from_value::<ProfileFamily>(Value::String(choice.family.clone())).ok()?;
        let id = Self {
            family,
            revision: choice.revision,
        };
        id.is_known().then_some(id)
    }
}

// One closed, serializable enum per seam of the plan. Each has only `Base` until a seam
// gets evidence for a family override (slice 4: `PromptPolicy`). Written out, not generated by a
// macro: the landing test-impact scanner cannot read item-level macros.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptPolicy {
    #[default]
    Base,
    /// #5962 slice 4: a short addendum asking the model to keep each response's
    /// reasoning short and act through tool calls in small steps (deep_seek r2).
    BoundedStepOutput,
}

const BOUNDED_STEP_OUTPUT_ASSET: &str =
    include_str!("../assets/profile_prompts/bounded_step_output.md");

/// An asset without its leading HTML-comment header, with line endings normalized
/// (a Windows checkout may carry CRLF) and no surrounding blank lines.
fn asset_body(asset: &str) -> String {
    let normalized = asset.replace("\r\n", "\n");
    let body = match normalized.strip_prefix("<!--") {
        Some(rest) => rest.split_once("-->").map_or(rest, |(_, after)| after),
        None => normalized.as_str(),
    };
    body.trim().to_string()
}

impl PromptPolicy {
    /// The text this seam adds after the base system prompt; `None` for the base,
    /// which renders the prompt exactly as before profiles existed.
    #[must_use]
    pub fn addendum(self) -> Option<&'static str> {
        static BOUNDED_STEP_OUTPUT: std::sync::OnceLock<String> = std::sync::OnceLock::new();
        match self {
            Self::Base => None,
            Self::BoundedStepOutput => Some(
                BOUNDED_STEP_OUTPUT
                    .get_or_init(|| asset_body(BOUNDED_STEP_OUTPUT_ASSET))
                    .as_str(),
            ),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolPresentation {
    #[default]
    Base,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EditPreference {
    #[default]
    Base,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningPreference {
    #[default]
    Base,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextPolicy {
    #[default]
    Base,
    /// #7513: a whole-file `read_file` (no `offset`, no `limit`) returns the first
    /// [`BOUNDED_READ_DEFAULT_LINES`] lines and a note naming what was left out and
    /// how to request it; an explicit range bypasses the slice (base r2).
    BoundedReads,
}

/// #7513: the default slice of a whole-file `read_file` under
/// [`ContextPolicy::BoundedReads`] (audit pack #7505, table c: 19 of 169 long reads
/// used anything past line 200).
pub const BOUNDED_READ_DEFAULT_LINES: usize = 200;

impl ContextPolicy {
    /// The most lines a whole-file `read_file` returns by default, when this
    /// setting slices one; `None` keeps the tool's own default.
    #[must_use]
    pub const fn read_file_default_lines(self) -> Option<usize> {
        match self {
            Self::Base => None,
            Self::BoundedReads => Some(BOUNDED_READ_DEFAULT_LINES),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CachePreference {
    #[default]
    Base,
    /// #7510: cache hygiene. The loop keeps the request front whole where the
    /// route allows (the wrap-up and final-answer steps keep the tool list and
    /// tool choice; a retry keeps the effort where it is part of the cached
    /// prefix) and sends a per-session cache key where the route takes one.
    Hygiene,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostedPreference {
    #[default]
    Base,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompletionAdvice {
    #[default]
    Base,
}

/// The effective behaviour preferences of a resolved profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessProfile {
    pub id: ProfileId,
    pub prompt: PromptPolicy,
    pub tools: ToolPresentation,
    pub edits: EditPreference,
    pub reasoning: ReasoningPreference,
    pub context: ContextPolicy,
    pub cache: CachePreference,
    pub hosted: HostedPreference,
    pub completion: CompletionAdvice,
}

/// A family's per-seam overrides over the base; an unset seam inherits.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ProfileOverrides {
    pub prompt: Option<PromptPolicy>,
    pub tools: Option<ToolPresentation>,
    pub edits: Option<EditPreference>,
    pub reasoning: Option<ReasoningPreference>,
    pub context: Option<ContextPolicy>,
    pub cache: Option<CachePreference>,
    pub hosted: Option<HostedPreference>,
    pub completion: Option<CompletionAdvice>,
}

impl HarnessProfile {
    /// The base profile: today's behaviour, every seam at `Base`.
    #[must_use]
    pub fn base() -> Self {
        Self {
            id: ProfileId::BASE,
            prompt: PromptPolicy::Base,
            tools: ToolPresentation::Base,
            edits: EditPreference::Base,
            reasoning: ReasoningPreference::Base,
            context: ContextPolicy::Base,
            cache: CachePreference::Base,
            hosted: HostedPreference::Base,
            completion: CompletionAdvice::Base,
        }
    }

    /// This profile under `id` with `overrides` applied.
    #[must_use]
    pub fn apply(&self, id: ProfileId, overrides: &ProfileOverrides) -> Self {
        Self {
            id,
            prompt: overrides.prompt.unwrap_or(self.prompt),
            tools: overrides.tools.unwrap_or(self.tools),
            edits: overrides.edits.unwrap_or(self.edits),
            reasoning: overrides.reasoning.unwrap_or(self.reasoning),
            context: overrides.context.unwrap_or(self.context),
            cache: overrides.cache.unwrap_or(self.cache),
            hosted: overrides.hosted.unwrap_or(self.hosted),
            completion: overrides.completion.unwrap_or(self.completion),
        }
    }
}

/// The overrides of `id`, or `None` when this build does not define its revision.
/// Every revision 1 is the empty set (base behaviour); slice 4 defines the first
/// override, `deep_seek` revision 2 (the bounded-step-output prompt seam).
#[must_use]
pub fn overrides_for(id: ProfileId) -> Option<ProfileOverrides> {
    if !id.is_known() {
        return None;
    }
    Some(match (id.family, id.revision) {
        (ProfileFamily::DeepSeek, 2) => ProfileOverrides {
            prompt: Some(PromptPolicy::BoundedStepOutput),
            ..ProfileOverrides::default()
        },
        (ProfileFamily::Base, 2) => ProfileOverrides {
            context: Some(ContextPolicy::BoundedReads),
            ..ProfileOverrides::default()
        },
        // #7510: cache hygiene alone (base prompt), so a paired run against
        // revision 1 measures only the cache seam.
        (ProfileFamily::DeepSeek, 3)
        | (
            ProfileFamily::Anthropic
            | ProfileFamily::OpenAi
            | ProfileFamily::ZAi
            | ProfileFamily::Google,
            2,
        ) => ProfileOverrides {
            cache: Some(CachePreference::Hygiene),
            ..ProfileOverrides::default()
        },
        _ => ProfileOverrides::default(),
    })
}

/// The id's effective profile, or `None` when its revision is not defined here.
#[must_use]
pub fn effective(id: ProfileId) -> Option<HarnessProfile> {
    overrides_for(id).map(|overrides| HarnessProfile::base().apply(id, &overrides))
}

fn sha256_hex(text: &str) -> String {
    hex::encode(Sha256::digest(text.as_bytes()))
}

/// #5962 slice 4: lowercase hex SHA-256 of the profile's prompt addendum, when its
/// prompt seam adds one.
#[must_use]
pub fn prompt_addendum_digest(profile: &HarnessProfile) -> Option<String> {
    profile.prompt.addendum().map(sha256_hex)
}

/// Lowercase hex SHA-256 of the profile's JSON (fixed field order). A profile whose
/// prompt seam adds text also folds in that text's digest
/// (`<json>\0prompt_addendum:<digest>`), so editing the text changes the digest; a
/// profile with no addendum keeps the digest it had before addenda existed.
#[must_use]
pub fn digest(profile: &HarnessProfile) -> String {
    let json = serde_json::to_string(profile).unwrap_or_default();
    match prompt_addendum_digest(profile) {
        None => sha256_hex(&json),
        Some(addendum) => sha256_hex(&format!("{json}\0prompt_addendum:{addendum}")),
    }
}

/// The id and effective digest a build digest folds in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileIdentity {
    pub id: ProfileId,
    pub effective_digest: String,
    /// #5962 slice 4: the digest of the text the profile adds to the system prompt.
    /// Absent when it adds none, so such an identity serialises as it did before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_addendum_digest: Option<String>,
}

/// Non-secret facts a selection is tied to. No endpoint URL, key or prompt text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouteFacts {
    /// The backend that serves the call (`anthropic`, `openai-compatible`, ...).
    pub provider: String,
    /// The model id as the launch named it.
    pub original_model: String,
    /// The model id as sent to the route (after OpenRouter normalisation).
    pub routed_model: String,
    /// The execution route (`SessionHarnessAnthropicHttp`, ...).
    pub route: String,
    /// An explicit endpoint URL was supplied; its protocol capabilities are unverified.
    pub custom_endpoint: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SelectionReason {
    FamilyMatched,
    UnknownModel,
    CustomEndpoint,
    /// A continuation kept the recorded identity.
    Retained,
    /// A continuation's provider, model, route or endpoint differs from the record.
    RouteChanged,
    RecordedRevisionUnavailable,
    RecordedDigestMismatch,
    RecordedUnreadable,
    /// #5962 slice 3: a bench run config named the profile ([`resolve_explicit`]).
    BenchExplicit,
    /// Mac #1385: the worktree's eval profile named the profile ([`resolve_launch`]).
    EvalExplicit,
}

/// The versioned selection a session records once, before its first model request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileSelection {
    pub schema_version: u32,
    pub profile: ProfileId,
    pub effective_digest: String,
    pub reason: SelectionReason,
    pub route: RouteFacts,
}

impl ProfileSelection {
    /// The id and digest alone; [`Resolution::identity`] adds the prompt addendum.
    #[must_use]
    pub fn identity(&self) -> ProfileIdentity {
        ProfileIdentity {
            id: self.profile,
            effective_digest: self.effective_digest.clone(),
            prompt_addendum_digest: None,
        }
    }

    /// The `harness_profile_selected` stream event's data.
    #[must_use]
    pub fn event_data(&self) -> Value {
        serde_json::to_value(self).unwrap_or_default()
    }
}

/// What a session's stored rows say about an earlier selection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Recorded {
    Absent,
    Present(ProfileSelection),
    /// A selection row exists but cannot be trusted (unparseable or an unknown layout).
    Unreadable,
}

impl Recorded {
    /// The newest selection row of `events`.
    #[must_use]
    pub fn from_events(events: &[ConversationEvent]) -> Self {
        let Some(data) = events.iter().rev().find_map(|event| {
            (event.event_type == EventType::System)
                .then(|| event.metadata.as_ref()?.get(PROFILE_METADATA_KEY))
                .flatten()
        }) else {
            return Self::Absent;
        };
        match serde_json::from_value::<ProfileSelection>(data.clone()) {
            Ok(selection) if selection.schema_version == SELECTION_SCHEMA_VERSION => {
                Self::Present(selection)
            }
            _ => Self::Unreadable,
        }
    }
}

/// The outcome of a launch's resolution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolution {
    pub profile: HarnessProfile,
    pub selection: ProfileSelection,
    /// Whether the selection must be recorded: it is new or differs from the record.
    pub record: bool,
}

impl Resolution {
    /// The identity a build digest folds in: the selection's id and digest plus the
    /// digest of any prompt addendum (#5962 slice 4).
    #[must_use]
    pub fn identity(&self) -> ProfileIdentity {
        ProfileIdentity {
            prompt_addendum_digest: prompt_addendum_digest(&self.profile),
            ..self.selection.identity()
        }
    }

    /// The text this profile adds after the base system prompt, if any.
    #[must_use]
    pub fn prompt_addendum(&self) -> Option<&'static str> {
        self.profile.prompt.addendum()
    }
}

fn selection(
    profile: &HarnessProfile,
    reason: SelectionReason,
    route: &RouteFacts,
) -> ProfileSelection {
    ProfileSelection {
        schema_version: SELECTION_SCHEMA_VERSION,
        profile: profile.id,
        effective_digest: digest(profile),
        reason,
        route: route.clone(),
    }
}

/// Resolve the launch's profile from its original provider and model, the
/// independently resolved route facts and the session's recorded selection.
///
/// A fresh resolution picks the model's family at its promoted revision
/// ([`ProfileId::promoted`]) unless the endpoint is custom or the model is unknown
/// (both base). Against a record: the same route keeps the recorded
/// id when this build still defines its revision with the recorded digest, otherwise
/// it fails closed to base with the reason; a different route is a new identity.
#[must_use]
pub fn resolve(provider: SessionProvider, route: &RouteFacts, recorded: &Recorded) -> Resolution {
    let base = HarnessProfile::base();
    let fresh = || {
        if route.custom_endpoint {
            return (base, SelectionReason::CustomEndpoint);
        }
        match vendor_family(provider, &route.original_model).and_then(ProfileFamily::of) {
            Some(family) => {
                let id = ProfileId::promoted(family);
                (
                    effective(id).unwrap_or(base),
                    SelectionReason::FamilyMatched,
                )
            }
            None => (base, SelectionReason::UnknownModel),
        }
    };
    let (profile, reason, record) = match recorded {
        Recorded::Absent => {
            let (profile, reason) = fresh();
            (profile, reason, true)
        }
        Recorded::Unreadable => (base, SelectionReason::RecordedUnreadable, true),
        Recorded::Present(old) if old.route != *route => {
            let (profile, _) = fresh();
            (profile, SelectionReason::RouteChanged, true)
        }
        Recorded::Present(old) => match effective(old.profile) {
            None => (base, SelectionReason::RecordedRevisionUnavailable, true),
            Some(kept) if digest(&kept) != old.effective_digest => {
                (base, SelectionReason::RecordedDigestMismatch, true)
            }
            Some(kept) => (kept, SelectionReason::Retained, false),
        },
    };
    Resolution {
        selection: selection(&profile, reason, route),
        profile,
        record,
    }
}

/// #5962 slice 3: the profile a bench run config names, for a benchmark launch only
/// (production launches call [`resolve`]). The named id replaces the family match;
/// nothing else changes: the route facts, tool policy, effort and wire stay the
/// launch's own, so a profile still grants no capability. `None` (the launch is
/// refused, never silently run under another profile) when this build does not
/// define the revision, or when a non-base profile is named for a custom endpoint,
/// whose protocol capabilities are unverified. The selection is recorded unless the
/// session already recorded exactly this one on the same route.
#[must_use]
pub fn resolve_explicit(
    id: ProfileId,
    route: &RouteFacts,
    recorded: &Recorded,
) -> Option<Resolution> {
    explicit(id, SelectionReason::BenchExplicit, route, recorded)
}

/// An explicitly named profile under `reason`. A bench selection is recorded unless the
/// session already recorded this id and digest on this route. An eval selection also needs
/// the recorded reason to be its own, so a session that had resolved to the same id by
/// itself still records that the arm's profile was applied.
fn explicit(
    id: ProfileId,
    reason: SelectionReason,
    route: &RouteFacts,
    recorded: &Recorded,
) -> Option<Resolution> {
    if route.custom_endpoint && id.family != ProfileFamily::Base {
        return None;
    }
    let profile = effective(id)?;
    let selection = selection(&profile, reason, route);
    let record = !matches!(recorded, Recorded::Present(old) if old.route == *route
        && old.profile == id
        && old.effective_digest == selection.effective_digest
        && (reason == SelectionReason::BenchExplicit || old.reason == reason));
    Some(Resolution {
        profile,
        selection,
        record,
    })
}

/// The refusal of a bench launch whose named profile cannot hold.
pub const BENCH_PROFILE_NOT_SELECTABLE: &str = "profile_not_selectable";
/// What a launch reports when the worktree's eval profile names a profile it did not apply.
pub const EVAL_PROFILE_NOT_SELECTABLE: &str = "harness_profile_not_selectable";

/// Mac #1385: the profile of one launch. `bench` is the run config's choice (a benchmark
/// launch only) and `eval` the choice of the worktree's eval profile; with neither this is
/// [`resolve`]. The order is bench, eval, family.
///
/// A bench choice is [`resolve_explicit`]: one that cannot hold refuses the launch, which
/// never runs under another profile in its place. An eval choice is applied the same way
/// under [`SelectionReason::EvalExplicit`]. When this build does not define it, or it is a
/// family profile at a custom endpoint, it is not applied: the session keeps what
/// [`resolve`] gives it, and the second value is the reason for the launch to report
/// ([`eval_profile_invalid_event`]). The scorer then finds no `eval_explicit` selection of
/// the named id and refuses the trial.
///
/// # Errors
/// [`BENCH_PROFILE_NOT_SELECTABLE`] for a bench choice that cannot hold.
pub fn resolve_launch(
    provider: SessionProvider,
    route: &RouteFacts,
    recorded: &Recorded,
    bench: Option<&BenchProfileChoice>,
    eval: Option<&BenchProfileChoice>,
) -> Result<(Resolution, Option<&'static str>), &'static str> {
    if let Some(choice) = bench {
        return ProfileId::from_choice(choice)
            .and_then(|id| resolve_explicit(id, route, recorded))
            .map(|resolution| (resolution, None))
            .ok_or(BENCH_PROFILE_NOT_SELECTABLE);
    }
    let applied = eval.and_then(|choice| {
        let id = ProfileId::from_choice(choice)?;
        explicit(id, SelectionReason::EvalExplicit, route, recorded)
    });
    Ok(match applied {
        Some(resolution) => (resolution, None),
        None => (
            resolve(provider, route, recorded),
            eval.map(|_| EVAL_PROFILE_NOT_SELECTABLE),
        ),
    })
}

/// The system event of an eval choice a launch did not apply: the subtype an unusable eval
/// profile file already reports, with the reason.
#[must_use]
pub fn eval_profile_invalid_event(reason: &'static str) -> crate::stream::StreamEvent {
    crate::stream::StreamEvent {
        event_type: "system".into(),
        data: serde_json::json!({
            "subtype": "harness_eval_profile_invalid",
            "data": {"reason": reason},
        }),
    }
}

/// The System row the monitor stores for a `harness_profile_selected` event.
pub fn selection_row(session_id: Uuid, sequence: &mut i32, data: &Value) -> ConversationEvent {
    *sequence += 1;
    let text = |pointer: &str| data.pointer(pointer).and_then(Value::as_str).unwrap_or("?");
    ConversationEvent {
        id: 0,
        session_id,
        sequence: *sequence,
        event_type: EventType::System,
        role: None,
        content: format!(
            "Harness profile: {} r{} ({})",
            text("/profile/family"),
            data.pointer("/profile/revision")
                .and_then(Value::as_u64)
                .unwrap_or_default(),
            text("/reason"),
        ),
        tool_name: None,
        tool_input: None,
        created_at: chrono::Utc::now(),
        offload_id: None,
        tool_use_id: None,
        metadata: Some(Box::new(serde_json::json!({ PROFILE_METADATA_KEY: data }))),
    }
}

#[cfg(test)]
#[path = "profile_launch_tests.rs"]
mod launch_tests;

#[cfg(test)]
mod tests {
    use super::*;

    fn facts(model: &str, custom: bool) -> RouteFacts {
        RouteFacts {
            provider: "openai-compatible".into(),
            original_model: model.into(),
            routed_model: model.into(),
            route: "SessionHarnessOpenAiHttp".into(),
            custom_endpoint: custom,
        }
    }

    fn fresh(provider: SessionProvider, model: &str, custom: bool) -> Resolution {
        resolve(provider, &facts(model, custom), &Recorded::Absent)
    }

    fn stored(resolution: &Resolution) -> Recorded {
        let mut sequence = 0;
        let row = selection_row(
            Uuid::nil(),
            &mut sequence,
            &resolution.selection.event_data(),
        );
        assert_eq!(sequence, 1);
        Recorded::from_events(&[row])
    }

    #[test]
    fn base_applies_an_empty_override_set_to_itself() {
        let base = HarnessProfile::base();
        assert_eq!(base.apply(base.id, &ProfileOverrides::default()), base);
        for family in [
            ProfileFamily::Base,
            ProfileFamily::Anthropic,
            ProfileFamily::OpenAi,
            ProfileFamily::DeepSeek,
            ProfileFamily::ZAi,
            ProfileFamily::Google,
        ] {
            let id = ProfileId::promoted(family);
            assert_eq!(id.revision, 1, "{family:?}");
            assert_eq!(overrides_for(id), Some(ProfileOverrides::default()));
            let profile = effective(id).expect("known");
            assert_eq!(profile, HarnessProfile { id, ..base });
            // No addendum: the digest is the plain JSON digest it was before addenda.
            assert_eq!(prompt_addendum_digest(&profile), None);
            assert_eq!(
                digest(&profile),
                sha256_hex(&serde_json::to_string(&profile).unwrap())
            );
        }
        assert_eq!(
            effective(ProfileId {
                family: ProfileFamily::OpenAi,
                revision: 9
            }),
            None
        );
        assert_eq!(
            effective(ProfileId {
                family: ProfileFamily::OpenAi,
                revision: 0
            }),
            None
        );
    }

    #[test]
    fn known_models_select_their_family_and_unknown_models_select_base() {
        for (provider, model, family) in [
            (
                SessionProvider::Harness,
                "claude-opus-5-5",
                ProfileFamily::Anthropic,
            ),
            (
                SessionProvider::Harness,
                "gpt-6-astra",
                ProfileFamily::OpenAi,
            ),
            (
                SessionProvider::OpenRouter,
                "deepseek/deepseek-v4.1-flash",
                ProfileFamily::DeepSeek,
            ),
            (
                SessionProvider::OpenRouter,
                "z-ai/glm-5.3-flashx",
                ProfileFamily::ZAi,
            ),
            (
                SessionProvider::OpenRouter,
                "google/gemini-3-pro",
                ProfileFamily::Google,
            ),
        ] {
            let resolution = fresh(provider, model, false);
            assert_eq!(
                resolution.profile.id,
                ProfileId::promoted(family),
                "{model}"
            );
            assert_eq!(resolution.selection.reason, SelectionReason::FamilyMatched);
            assert!(resolution.record);
        }
        for model in ["mystery-model-1", "vendor/unknown"] {
            let resolution = fresh(SessionProvider::Harness, model, false);
            assert_eq!(resolution.profile.id, ProfileId::BASE, "{model}");
            assert_eq!(resolution.selection.reason, SelectionReason::UnknownModel);
        }
    }

    #[test]
    fn a_custom_endpoint_is_base_whatever_the_model_name_resembles() {
        let resolution = fresh(SessionProvider::Harness, "claude-opus-5-5", true);
        assert_eq!(resolution.profile.id, ProfileId::BASE);
        assert_eq!(resolution.selection.reason, SelectionReason::CustomEndpoint);
        assert!(resolution.selection.route.custom_endpoint);
    }

    #[test]
    fn the_effective_body_never_depends_on_family_route_or_policy() {
        // Resolution takes no tool policy, effort or credential, and every
        // family's seams equal the base's, so only the id differs.
        let anthropic = fresh(SessionProvider::Harness, "claude-opus-5-5", false).profile;
        let base = fresh(SessionProvider::Harness, "mystery-model-1", false).profile;
        assert_eq!(
            HarnessProfile {
                id: base.id,
                ..anthropic
            },
            base
        );
        assert_ne!(digest(&anthropic), digest(&base));
    }

    #[test]
    fn the_digest_and_event_are_stable_and_name_no_secret() {
        let a = fresh(SessionProvider::Harness, "claude-opus-5-5", false);
        let b = fresh(SessionProvider::Harness, "claude-opus-5-5", false);
        assert_eq!(a.selection.effective_digest, b.selection.effective_digest);
        assert_eq!(a.selection.effective_digest.len(), 64);
        assert_eq!(a.selection.event_data(), b.selection.event_data());
        assert_eq!(
            a.selection.event_data(),
            serde_json::json!({
                "schema_version": 1,
                "profile": {"family": "anthropic", "revision": 1},
                "effective_digest": a.selection.effective_digest,
                "reason": "family_matched",
                "route": {
                    "provider": "openai-compatible",
                    "original_model": "claude-opus-5-5",
                    "routed_model": "claude-opus-5-5",
                    "route": "SessionHarnessOpenAiHttp",
                    "custom_endpoint": false,
                },
            })
        );
        let mut sequence = 4;
        let row = selection_row(Uuid::nil(), &mut sequence, &a.selection.event_data());
        assert_eq!((row.sequence, row.event_type), (5, EventType::System));
        assert_eq!(
            row.content,
            "Harness profile: anthropic r1 (family_matched)"
        );
    }

    #[test]
    fn a_continuation_on_the_same_route_retains_the_recorded_identity() {
        let first = fresh(SessionProvider::Harness, "claude-opus-5-5", false);
        let again = resolve(
            SessionProvider::Harness,
            &facts("claude-opus-5-5", false),
            &stored(&first),
        );
        assert!(!again.record);
        assert_eq!(again.profile, first.profile);
        assert_eq!(again.selection.reason, SelectionReason::Retained);
        assert_eq!(
            again.selection.effective_digest,
            first.selection.effective_digest
        );
    }

    #[test]
    fn a_continuation_on_another_route_is_a_new_recorded_identity() {
        let first = fresh(SessionProvider::Harness, "claude-opus-5-5", false);
        for changed in [
            facts("gpt-6-astra", false),
            facts("claude-opus-5-5", true),
            RouteFacts {
                route: "SessionHarnessAnthropicHttp".into(),
                ..facts("claude-opus-5-5", false)
            },
        ] {
            let resolution = resolve(SessionProvider::Harness, &changed, &stored(&first));
            assert!(resolution.record, "{changed:?}");
            assert_eq!(resolution.selection.reason, SelectionReason::RouteChanged);
            assert_eq!(resolution.selection.route, changed);
        }
    }

    #[test]
    fn an_unavailable_or_untrustworthy_record_fails_closed_to_base_and_is_recorded() {
        let route = facts("claude-opus-5-5", false);
        let first = fresh(SessionProvider::Harness, "claude-opus-5-5", false);
        let Recorded::Present(good) = stored(&first) else {
            panic!("stored")
        };

        let future = ProfileSelection {
            profile: ProfileId {
                family: ProfileFamily::Anthropic,
                revision: 7,
            },
            ..good.clone()
        };
        let drifted = ProfileSelection {
            effective_digest: "0".repeat(64),
            ..good
        };
        for (recorded, reason) in [
            (
                Recorded::Present(future),
                SelectionReason::RecordedRevisionUnavailable,
            ),
            (
                Recorded::Present(drifted),
                SelectionReason::RecordedDigestMismatch,
            ),
            (Recorded::Unreadable, SelectionReason::RecordedUnreadable),
        ] {
            let resolution = resolve(SessionProvider::Harness, &route, &recorded);
            assert_eq!(resolution.profile.id, ProfileId::BASE);
            assert_eq!(resolution.selection.reason, reason);
            assert!(resolution.record);
        }
    }

    /// #5962 slice 3: a bench config's choice names an id only when this build
    /// defines it, spelled as the stored family names.
    #[test]
    fn a_bench_choice_names_only_a_defined_revision() {
        let choice = |family: &str, revision| BenchProfileChoice {
            family: family.into(),
            revision,
        };
        assert_eq!(
            ProfileId::from_choice(&choice("anthropic", 1)),
            Some(ProfileId::promoted(ProfileFamily::Anthropic))
        );
        assert_eq!(
            ProfileId::from_choice(&choice("anthropic", 2)),
            Some(ProfileId::latest(ProfileFamily::Anthropic))
        );
        assert_eq!(
            ProfileId::from_choice(&choice("base", 1)),
            Some(ProfileId::BASE)
        );
        assert_eq!(
            ProfileId::from_choice(&choice("deep_seek", 2)),
            Some(DEEP_SEEK_R2)
        );
        assert_eq!(
            ProfileId::from_choice(&choice("deep_seek", 3)),
            Some(ProfileId::latest(ProfileFamily::DeepSeek))
        );
        assert_eq!(
            ProfileId::from_choice(&choice("base", 2)),
            Some(ProfileId::latest(ProfileFamily::Base))
        );
        for (family, revision) in [
            ("base", 3),
            ("anthropic", 3),
            ("anthropic", 0),
            ("deep_seek", 4),
            ("OpenAi", 1),
            ("openai", 1),
            ("mystery", 1),
        ] {
            assert_eq!(
                ProfileId::from_choice(&choice(family, revision)),
                None,
                "{family}:{revision}"
            );
        }
    }

    /// #5962 slice 3: an explicit bench selection replaces only the family match.
    /// It keeps the route facts, records `bench_explicit`, may cross families (the
    /// experiment's point), and is refused for an undefined revision or a non-base
    /// profile at a custom endpoint.
    #[test]
    fn an_explicit_selection_keeps_the_route_and_is_refused_when_it_cannot_hold() {
        let route = facts("claude-opus-5-5", false);
        let automatic = resolve(SessionProvider::Harness, &route, &Recorded::Absent);
        assert_eq!(automatic.profile.id.family, ProfileFamily::Anthropic);

        let base = resolve_explicit(ProfileId::BASE, &route, &Recorded::Absent).expect("base");
        assert_eq!(base.profile, HarnessProfile::base());
        assert_eq!(base.selection.reason, SelectionReason::BenchExplicit);
        assert_eq!(base.selection.route, route);
        assert!(base.record);
        assert_eq!(
            base.selection.event_data()["reason"],
            serde_json::json!("bench_explicit")
        );

        let crossed = ProfileId::promoted(ProfileFamily::ZAi);
        let other = resolve_explicit(crossed, &route, &Recorded::Absent).expect("cross-family");
        assert_eq!(other.profile.id, crossed);
        assert_eq!(
            HarnessProfile {
                id: ProfileId::BASE,
                ..other.profile
            },
            HarnessProfile::base(),
            "z_ai defines no behaviour override"
        );

        // The same explicit selection already recorded on this route is not recorded twice.
        let again = resolve_explicit(ProfileId::BASE, &route, &stored(&base)).expect("again");
        assert!(!again.record);
        let switched = resolve_explicit(crossed, &route, &stored(&base)).expect("switched");
        assert!(switched.record);

        let undefined = ProfileId {
            family: ProfileFamily::Anthropic,
            revision: 9,
        };
        assert_eq!(resolve_explicit(undefined, &route, &Recorded::Absent), None);
        let custom = facts("claude-opus-5-5", true);
        assert_eq!(
            resolve_explicit(
                ProfileId::latest(ProfileFamily::Anthropic),
                &custom,
                &Recorded::Absent
            ),
            None
        );
        assert!(resolve_explicit(ProfileId::BASE, &custom, &Recorded::Absent).is_some());
    }

    #[test]
    fn stored_rows_are_found_newest_first_and_a_bad_row_is_unreadable() {
        let mut sequence = 0;
        let mut row = |data: Value| selection_row(Uuid::nil(), &mut sequence, &data);
        assert_eq!(Recorded::from_events(&[]), Recorded::Absent);
        let old = fresh(SessionProvider::Harness, "gpt-6-astra", false);
        let new = fresh(SessionProvider::Harness, "claude-opus-5-5", false);
        let rows = [
            row(old.selection.event_data()),
            row(new.selection.event_data()),
        ];
        assert_eq!(
            Recorded::from_events(&rows),
            Recorded::Present(new.selection.clone())
        );
        let mut bad = new.selection.event_data();
        bad["schema_version"] = 99.into();
        assert_eq!(Recorded::from_events(&[row(bad)]), Recorded::Unreadable);
        assert_eq!(
            Recorded::from_events(&[row(serde_json::json!("junk"))]),
            Recorded::Unreadable
        );
    }

    /// Pinned with `deep_seek` revision 2: an edit to the addendum asset fails this
    /// test, which is the cue to define a new revision for the new text.
    const PINNED_BOUNDED_STEP_OUTPUT_DIGEST: &str =
        "58df0cdf8415311cd016e2fe808be54aa0f8be54ede4b8e1cfba1e1511000c59";

    /// The `deep_seek` revision that carries the bounded-step-output prompt seam.
    const DEEP_SEEK_R2: ProfileId = ProfileId {
        family: ProfileFamily::DeepSeek,
        revision: 2,
    };

    /// #5962 slice 4: the one family override is `deep_seek` revision 2, and it moves
    /// only the prompt seam; every other seam inherits the base.
    #[test]
    fn deep_seek_r2_overrides_only_the_prompt_seam() {
        let id = DEEP_SEEK_R2;
        let profile = effective(id).expect("defined");
        assert_eq!(
            profile,
            HarnessProfile {
                id,
                prompt: PromptPolicy::BoundedStepOutput,
                ..HarnessProfile::base()
            }
        );
        for family in [
            ProfileFamily::Anthropic,
            ProfileFamily::OpenAi,
            ProfileFamily::ZAi,
            ProfileFamily::Google,
        ] {
            let promoted = ProfileId::promoted(family);
            assert_eq!(
                effective(promoted),
                Some(HarnessProfile {
                    id: promoted,
                    ..HarnessProfile::base()
                }),
                "{family:?}"
            );
        }
        assert_eq!(
            serde_json::to_value(profile.prompt).unwrap(),
            serde_json::json!("bounded_step_output")
        );
    }

    /// #7510: each model family's newest revision moves only the cache seam (cache
    /// hygiene), so a paired run against revision 1 measures that seam alone; production
    /// still selects revision 1, and the seam changes the effective digest.
    #[test]
    fn the_cache_hygiene_revisions_move_only_the_cache_seam() {
        for family in [
            ProfileFamily::Anthropic,
            ProfileFamily::OpenAi,
            ProfileFamily::DeepSeek,
            ProfileFamily::ZAi,
            ProfileFamily::Google,
        ] {
            let id = ProfileId::latest(family);
            let profile = effective(id).expect("defined");
            assert_eq!(
                profile,
                HarnessProfile {
                    id,
                    cache: CachePreference::Hygiene,
                    ..HarnessProfile::base()
                },
                "{family:?}"
            );
            assert_eq!(ProfileId::promoted(family).revision, 1, "{family:?}");
            let base = effective(ProfileId::promoted(family)).expect("defined");
            assert_ne!(digest(&profile), digest(&base), "{family:?}");
            assert_eq!(prompt_addendum_digest(&profile), None, "{family:?}");
        }
        assert_eq!(
            serde_json::to_value(CachePreference::Hygiene).unwrap(),
            serde_json::json!("hygiene")
        );
    }

    /// #7513: `base` revision 2 moves only the context seam to bounded reads, has a
    /// digest of its own, and production resolution never selects it.
    #[test]
    fn base_r2_overrides_only_the_context_seam_and_stays_unpromoted() {
        let id = ProfileId::latest(ProfileFamily::Base);
        assert_eq!(id.revision, 2);
        let profile = effective(id).expect("defined");
        assert_eq!(
            profile,
            HarnessProfile {
                id,
                context: ContextPolicy::BoundedReads,
                ..HarnessProfile::base()
            }
        );
        assert_eq!(
            serde_json::to_value(profile.context).unwrap(),
            serde_json::json!("bounded_reads")
        );
        assert_eq!(profile.context.read_file_default_lines(), Some(200));
        assert_eq!(ContextPolicy::Base.read_file_default_lines(), None);
        assert_ne!(digest(&profile), digest(&HarnessProfile::base()));
        assert_eq!(prompt_addendum_digest(&profile), None);
        for model in ["claude-opus-5-5", "gpt-6-astra", "mystery-model"] {
            let automatic = fresh(SessionProvider::Harness, model, false);
            assert_eq!(automatic.profile.context, ContextPolicy::Base, "{model}");
        }
        // A bench run may name it, even at a custom endpoint (it is a base profile).
        let custom = facts("claude-opus-5-5", true);
        let chosen = resolve_explicit(id, &custom, &Recorded::Absent).expect("base:2");
        assert_eq!(chosen.profile.context, ContextPolicy::BoundedReads);
    }

    /// #5962 slice 4: a defined revision is not a promoted one. Production resolution
    /// keeps every DeepSeek model on revision 1 (base behaviour, no addendum); only an
    /// explicit bench selection reaches revision 2.
    #[test]
    fn production_resolution_never_selects_the_unpromoted_revision() {
        let route = facts("deepseek/deepseek-v4.1-flash", false);
        let automatic = resolve(SessionProvider::OpenRouter, &route, &Recorded::Absent);
        assert_eq!(
            automatic.profile.id,
            ProfileId::promoted(ProfileFamily::DeepSeek)
        );
        assert_eq!(automatic.prompt_addendum(), None);
        assert_eq!(automatic.identity().prompt_addendum_digest, None);
        assert_eq!(automatic.identity(), automatic.selection.identity());

        let candidate = DEEP_SEEK_R2;
        let explicit = resolve_explicit(candidate, &route, &Recorded::Absent).expect("defined");
        assert_eq!(explicit.selection.reason, SelectionReason::BenchExplicit);
        assert!(explicit.record);
        let addendum = explicit.prompt_addendum().expect("the r2 prompt seam");
        assert!(addendum.starts_with("<model_guidance>"), "{addendum}");
        assert!(addendum.ends_with("</model_guidance>"), "{addendum}");
        assert_eq!(
            explicit.identity().prompt_addendum_digest.as_deref(),
            Some(sha256_hex(addendum).as_str())
        );
        // The recorded selection keeps its layout; the addendum is build-digest evidence.
        let data = explicit.selection.event_data();
        assert_eq!(
            data["profile"],
            serde_json::json!({"family": "deep_seek", "revision": 2})
        );
        assert!(data.get("prompt_addendum_digest").is_none(), "{data}");

        // A continuation on the same route keeps the explicit revision it recorded.
        let again = resolve(SessionProvider::OpenRouter, &route, &stored(&explicit));
        assert_eq!(again.profile.id, candidate);
        assert_eq!(again.selection.reason, SelectionReason::Retained);
        assert!(!again.record);
    }

    /// #6548: the addendum must keep the base bench contract that a reply without a tool
    /// call finishes a trial, and describe the output-limit consequence as #4028 recovers
    /// it (re-requested, ended only by repeated stops), not as a lost step.
    #[test]
    fn the_prompt_addendum_keeps_the_no_tool_call_finish_and_the_recovery_wording() {
        let addendum = PromptPolicy::BoundedStepOutput.addendum().expect("text");
        assert!(
            addendum.contains("final reply (no tool call)"),
            "the addendum must name the no-tool-call reply as the finish: {addendum}"
        );
        assert!(
            addendum.contains("requested again"),
            "a length stop is re-requested (#4028): {addendum}"
        );
        assert!(
            !addendum.contains("loses that step"),
            "a stopped step is not lost outright (#4028): {addendum}"
        );
    }

    /// #5962 slice 4: the addendum text is pinned and folded into the effective digest,
    /// so the text can never change under the same identity, and a record whose digest
    /// was taken over other text fails closed to base on continuation.
    #[test]
    fn the_prompt_addendum_is_pinned_and_folded_into_the_digest() {
        let addendum = PromptPolicy::BoundedStepOutput.addendum().expect("text");
        assert_eq!(PromptPolicy::Base.addendum(), None);
        assert!(!addendum.contains("<!--"), "the asset header is stripped");
        assert_eq!(
            sha256_hex(addendum),
            PINNED_BOUNDED_STEP_OUTPUT_DIGEST,
            "the bounded_step_output text changed: define a new deep_seek revision"
        );
        let profile = effective(DEEP_SEEK_R2).expect("defined");
        let json = serde_json::to_string(&profile).unwrap();
        assert_ne!(digest(&profile), sha256_hex(&json));
        assert_eq!(
            digest(&profile),
            sha256_hex(&format!(
                "{json}\0prompt_addendum:{PINNED_BOUNDED_STEP_OUTPUT_DIGEST}"
            ))
        );

        let route = facts("deepseek/deepseek-v4.1-flash", false);
        let explicit = resolve_explicit(profile.id, &route, &Recorded::Absent).expect("defined");
        let Recorded::Present(good) = stored(&explicit) else {
            panic!("stored")
        };
        let other_text = ProfileSelection {
            effective_digest: sha256_hex(&json),
            ..good
        };
        let resolution = resolve(
            SessionProvider::OpenRouter,
            &route,
            &Recorded::Present(other_text),
        );
        assert_eq!(resolution.profile.id, ProfileId::BASE);
        assert_eq!(
            resolution.selection.reason,
            SelectionReason::RecordedDigestMismatch
        );
    }
}
