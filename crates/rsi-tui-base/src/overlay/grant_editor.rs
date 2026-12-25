//! Grant editor (#2237): the one "what may this manager do" form behind both
//! places an operator creates a manager with a chosen grant.
//!
//! * The global manager's create flow (`global_manager_workspace_launch`)
//!   edits the grant it saves for itself: the launch allowlist for the project
//!   managers it appoints plus the policy body those managers receive.
//! * The new-session modal's back side (`launch_settings`) edits the policy a
//!   project manager receives when the launched session is appointed.
//!
//! The editor only edits a [`ManagerPolicyV2`] (and, for the global grant, a
//! separate launch allowlist). It never talks to the daemon: callers send the
//! result through the existing operator RPCs. The rows are bounded the way the
//! daemon bounds them (`ManagerPolicyV2::validate`), so a draft the editor
//! builds is valid by construction; [`GrantEditor::validate`] still checks it
//! before submit and names the row to fix.
//!
//! #4353: the LAUNCHES section lists the allowed provider/model pairs with no
//! per-entry effort. "Add or remove models" opens the new-session modal's
//! model picker in its check-box mode (every configured provider and model,
//! Bedrock included; Space checks, Enter confirms); `x`/`d` on a row removes
//! it. "Max effort" bounds the effort of every listed model: inherit the live
//! `orchestration_max_child_effort` setting, or an explicit override saved
//! with the grant. A legacy entry that pins an effort keeps working and shows
//! its pinned effort.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use rsi_common::harness_manager::HarnessManagerScopeModeV1;
use rsi_common::harness_manager_presets::{
    ManagerPolicyOrigin, ManagerPolicyPreset, classify_manager_policy,
};
use rsi_common::harness_manager_v2::{
    ManagerCapabilityV2, ManagerLaunchChoiceV2, ManagerOperatingModeV2, ManagerPolicyV2,
};
use rsi_common::model_control::ORCHESTRATION_MAX_CHILD_EFFORT_CHOICES;
use rsi_common::types::SessionProvider;

use crate::overlay::launch_settings::MANAGER_LAUNCH_PRESETS as PRESETS;
use crate::overlay::manager_v2::policy::{CAPABILITIES, capability_description, capability_label};
use crate::settings::CustomProviderEntry;
use crate::types::ModelDropdownState;
use crate::widget::model_dropdown::{ModelDropdownAction, handle_model_dropdown_key};

const MODES: [ManagerOperatingModeV2; 3] = [
    ManagerOperatingModeV2::Status,
    ManagerOperatingModeV2::Monitor,
    ManagerOperatingModeV2::Execute,
];

/// Daemon bounds, mirrored from `ManagerPolicyV2::validate`.
const MAX_CONTAINERS: u16 = 64;
const MAX_SESSIONS: u16 = 1024;
const MAX_ACTIVE: u16 = 100;
const SESSIONS_STEP: u16 = 4;
const SPEND_STEP: f64 = 5.0;

/// One selectable row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrantRow {
    Preset,
    Mode,
    Capability(usize),
    Containers,
    Sessions,
    Active,
    Spend,
    /// #4353: the grant's effort ceiling (inherit the setting, or a level).
    MaxEffort,
    /// One allowed launch (index into the checked launches).
    Launch(usize),
    /// #4353: opens the shared model picker in check-box mode.
    AddLaunch,
}

/// The titled sections the rows fall under, for rendering.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrantSection {
    Authority,
    Capabilities,
    Allowances,
    Launches,
}

impl GrantSection {
    #[must_use]
    pub const fn title(self) -> &'static str {
        match self {
            Self::Authority => "AUTHORITY",
            Self::Capabilities => "CAPABILITIES",
            Self::Allowances => "ALLOWANCES",
            Self::Launches => "LAUNCHES",
        }
    }
}

impl GrantRow {
    #[must_use]
    pub const fn section(self) -> GrantSection {
        match self {
            Self::Preset | Self::Mode => GrantSection::Authority,
            Self::Capability(_) => GrantSection::Capabilities,
            Self::Containers | Self::Sessions | Self::Active | Self::Spend => {
                GrantSection::Allowances
            }
            Self::MaxEffort | Self::Launch(_) | Self::AddLaunch => GrantSection::Launches,
        }
    }

    /// Rows whose value is typed as a number.
    #[must_use]
    pub const fn is_numeric(self) -> bool {
        matches!(
            self,
            Self::Containers | Self::Sessions | Self::Active | Self::Spend
        )
    }
}

/// What a key did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrantKey {
    /// Not a grant key: the caller may use it.
    Ignored,
    /// The draft or the selection changed.
    Handled,
    /// Esc: leave the editor.
    Leave,
}

#[derive(Debug, Clone)]
pub struct GrantEditor {
    policy: ManagerPolicyV2,
    /// The allowed launches, in display order (#4353: the rows).
    launches: Vec<ManagerLaunchChoiceV2>,
    /// Whether the launches live in the policy (a project manager's own
    /// allowlist) or beside it (the global grant's launch list).
    launches_in_policy: bool,
    /// A global grant must allow at least one launch.
    require_launches: bool,
    scope_mode: HarnessManagerScopeModeV1,
    preset_origin: ManagerPolicyOrigin,
    /// What the ancestor grants admit, when any ancestor restricts launches
    /// (#3270). `None`: nothing above restricts, or it is not known yet.
    ancestor_launches: Option<Vec<ManagerLaunchChoiceV2>>,
    /// #4362: the launch the seat being appointed runs on. It is always
    /// granted: its row cannot be removed and the picker cannot uncheck it.
    seat_launch: Option<ManagerLaunchChoiceV2>,
    /// #4353: the live `orchestration_max_child_effort` value, shown beside
    /// "inherit" (`None`: not known yet).
    inherited_max_effort: Option<String>,
    /// #4353: the new-session modal's model picker in check-box mode, open
    /// over the editor.
    pub launch_picker: Option<ModelDropdownState>,
    /// The custom providers and editing style the picker uses (the host sets
    /// them, `set_picker_context`).
    picker_custom_providers: Vec<CustomProviderEntry>,
    picker_standard: bool,
    /// A provider whose models the host should refresh from discovery (the
    /// picker opened on it or cycled to it).
    discovery_request: Option<SessionProvider>,
    pub selected: usize,
    /// Digits typed for the selected numeric row (Spend also holds a decimal
    /// prefix such as `0.`).
    typed: String,
    pub error: Option<String>,
}

impl PartialEq for GrantEditor {
    /// The draft and the cursor; the open picker and its context are view
    /// state.
    fn eq(&self, other: &Self) -> bool {
        self.policy == other.policy
            && self.launches == other.launches
            && self.launches_in_policy == other.launches_in_policy
            && self.require_launches == other.require_launches
            && self.scope_mode == other.scope_mode
            && self.preset_origin == other.preset_origin
            && self.ancestor_launches == other.ancestor_launches
            && self.seat_launch == other.seat_launch
            && self.selected == other.selected
            && self.typed == other.typed
            && self.error == other.error
    }
}

fn dedup(choices: impl IntoIterator<Item = ManagerLaunchChoiceV2>) -> Vec<ManagerLaunchChoiceV2> {
    let mut out: Vec<ManagerLaunchChoiceV2> = Vec::new();
    for choice in choices {
        if !out.contains(&choice) {
            out.push(choice);
        }
    }
    out
}

/// #4352: append `launch` to `launches` unless an entry already admits it
/// (`ManagerLaunchChoiceV2::allows`). Returns whether it was appended. The
/// manager appointment form sends the seat's own launch this way, so the
/// launch the operator picked is in the allowlist the seat is granted.
/// #4353: the appended entry lists the provider and model only; the grant's
/// effort ceiling bounds its effort.
pub fn admit_launch(
    launches: &mut Vec<ManagerLaunchChoiceV2>,
    launch: &ManagerLaunchChoiceV2,
) -> bool {
    if launches.iter().any(|entry| entry.allows(launch)) {
        return false;
    }
    let entry = launch.model_only();
    if launches.contains(&entry) {
        // Listed already: its effort is bounded by the grant's ceiling.
        return false;
    }
    launches.push(entry);
    true
}

/// #4353: the allowed launches a new grant starts with: the default launch
/// models, each listed once with no pinned effort.
#[must_use]
pub fn default_grant_launches() -> Vec<ManagerLaunchChoiceV2> {
    dedup(
        crate::overlay::global_manager_command::default_allowed_launches()
            .iter()
            .map(ManagerLaunchChoiceV2::model_only),
    )
}

/// #4353: "Max effort" as shown: `inherit (<setting>)` or the override.
#[must_use]
pub fn max_effort_label(max_effort: Option<&str>, inherited: Option<&str>) -> String {
    match max_effort {
        Some(effort) => effort.to_string(),
        None => format!("inherit ({})", inherited.unwrap_or("setting")),
    }
}

/// #4353: the live `orchestration_max_child_effort` value from the daemon
/// settings the TUI holds (`None` before the first daemon config arrives).
#[must_use]
pub fn live_max_effort_setting(features: &[crate::settings::DaemonFeatureEntry]) -> Option<String> {
    features
        .iter()
        .find(|entry| entry.field == "orchestration_max_child_effort")
        .and_then(|entry| match &entry.value {
            crate::settings::DaemonFeatureValue::Cycle { options, current } => {
                options.get(*current).cloned()
            }
            _ => None,
        })
}

impl GrantEditor {
    fn with(
        policy: ManagerPolicyV2,
        launches: Vec<ManagerLaunchChoiceV2>,
        launches_in_policy: bool,
        require_launches: bool,
        scope_mode: HarnessManagerScopeModeV1,
    ) -> Self {
        Self {
            policy,
            launches: dedup(launches),
            launches_in_policy,
            require_launches,
            scope_mode,
            ancestor_launches: None,
            preset_origin: ManagerPolicyOrigin::New,
            seat_launch: None,
            inherited_max_effort: None,
            launch_picker: None,
            picker_custom_providers: Vec::new(),
            picker_standard: false,
            discovery_request: None,
            selected: 0,
            typed: String::new(),
            error: None,
        }
    }

    /// The editor for the global grant: `policy` is the body its project
    /// managers receive, `launches` the allowlist it may launch them from.
    #[must_use]
    pub fn for_global(policy: ManagerPolicyV2, launches: Vec<ManagerLaunchChoiceV2>) -> Self {
        Self::with(
            policy,
            launches,
            false,
            true,
            HarnessManagerScopeModeV1::Project,
        )
    }

    /// The editor for one project manager's policy; its allowed launches are
    /// the policy's own.
    #[must_use]
    pub fn for_manager(policy: ManagerPolicyV2, scope_mode: HarnessManagerScopeModeV1) -> Self {
        let launches = policy.allowed_launches.clone();
        Self::with(policy, launches, true, false, scope_mode)
    }

    /// Every selectable row, top to bottom.
    #[must_use]
    pub fn rows(&self) -> Vec<GrantRow> {
        [GrantRow::Preset, GrantRow::Mode]
            .into_iter()
            .chain((0..CAPABILITIES.len()).map(GrantRow::Capability))
            .chain([
                GrantRow::Containers,
                GrantRow::Sessions,
                GrantRow::Active,
                GrantRow::Spend,
                GrantRow::MaxEffort,
            ])
            .chain((0..self.launches.len()).map(GrantRow::Launch))
            .chain([GrantRow::AddLaunch])
            .collect()
    }

    #[must_use]
    pub fn selected_row(&self) -> GrantRow {
        self.rows()
            .get(self.selected)
            .copied()
            .unwrap_or(GrantRow::Preset)
    }

    /// The preset the draft currently matches (`Custom` when none does).
    #[must_use]
    pub fn preset(&self) -> ManagerPolicyPreset {
        classify_manager_policy(&self.finish(), self.scope_mode).preset
    }

    #[must_use]
    pub fn policy(&self) -> &ManagerPolicyV2 {
        &self.policy
    }

    /// `Saved` keeps the draft's allowances (container and created-session
    /// caps) when a preset is applied; `New` fills in the suggested ones.
    pub fn set_preset_origin(&mut self, origin: ManagerPolicyOrigin) {
        self.preset_origin = origin;
    }

    pub(crate) fn policy_mut(&mut self) -> &mut ManagerPolicyV2 {
        &mut self.policy
    }

    /// #4352: list `launch` (the seat's own launch) unless an entry already
    /// admits it. Returns whether it was added.
    pub fn ensure_launch(&mut self, launch: &ManagerLaunchChoiceV2) -> bool {
        admit_launch(&mut self.launches, launch)
    }

    /// #4362: the launch the seat being appointed runs on: listed now, kept
    /// listed (its row is not removable) and listed again by `finish_launches`.
    pub fn require_seat_launch(&mut self, launch: Option<ManagerLaunchChoiceV2>) {
        if let Some(launch) = &launch {
            self.ensure_launch(launch);
        }
        self.seat_launch = launch;
    }

    /// The listed launches.
    #[must_use]
    pub fn launches(&self) -> &[ManagerLaunchChoiceV2] {
        &self.launches
    }

    /// The launches to send: the listed ones, with the seat's own launch
    /// (#4362) whatever the draft did.
    #[must_use]
    pub fn finish_launches(&self) -> Vec<ManagerLaunchChoiceV2> {
        let mut launches = self.launches.clone();
        if let Some(launch) = &self.seat_launch {
            admit_launch(&mut launches, launch);
        }
        launches
    }

    /// #4353: the live `orchestration_max_child_effort` value an inheriting
    /// grant shows.
    pub fn set_inherited_max_effort(&mut self, setting: Option<String>) {
        self.inherited_max_effort = setting;
    }

    /// #4353: the custom providers and editing style the model picker uses.
    pub fn set_picker_context(
        &mut self,
        custom_providers: Vec<CustomProviderEntry>,
        standard: bool,
    ) {
        self.picker_custom_providers = custom_providers;
        self.picker_standard = standard;
    }

    /// #4353: the provider whose models the host should refresh from
    /// discovery, once.
    pub fn take_discovery_request(&mut self) -> Option<SessionProvider> {
        self.discovery_request.take()
    }

    /// Whether the model picker is open over the editor.
    #[must_use]
    pub fn picker_open(&self) -> bool {
        self.launch_picker.is_some()
    }

    /// #4353: open the shared model picker in check-box mode, every listed
    /// provider/model checked.
    pub fn open_launch_picker(&mut self) {
        let provider = self
            .launches
            .first()
            .map(|launch| launch.provider)
            .filter(|provider| crate::provider_profile_view::provider_offered(*provider))
            .or_else(|| crate::model_catalog::offered_providers().first().copied())
            .unwrap_or(SessionProvider::Claude);
        let checked = dedup(self.launches.iter().map(ManagerLaunchChoiceV2::model_only))
            .into_iter()
            .map(|launch| (launch.provider, launch.model))
            .collect();
        self.launch_picker = Some(ModelDropdownState::new_multi(
            provider,
            crate::model_catalog::models_for_provider(provider),
            checked,
        ));
        self.discovery_request = Some(provider);
        self.error = None;
    }

    /// #4353: apply the picker's checked set: an unchecked model's entries
    /// leave (the seat's own launch stays), a newly checked model joins with
    /// no pinned effort, and a model still checked keeps its entries as they
    /// are (a legacy pinned effort is not rewritten).
    pub fn apply_checked_launches(&mut self, checked: &[(SessionProvider, String)]) {
        let is_checked = |launch: &ManagerLaunchChoiceV2| {
            checked
                .iter()
                .any(|(provider, model)| *provider == launch.provider && *model == launch.model)
        };
        let seat = self.seat_launch.clone();
        let kept_for_seat = |launch: &ManagerLaunchChoiceV2| {
            seat.as_ref()
                .is_some_and(|seat| seat.provider == launch.provider && seat.model == launch.model)
        };
        let refused_seat = self
            .launches
            .iter()
            .any(|launch| !is_checked(launch) && kept_for_seat(launch));
        self.launches
            .retain(|launch| is_checked(launch) || kept_for_seat(launch));
        for (provider, model) in checked {
            let entry = ManagerLaunchChoiceV2 {
                provider: *provider,
                model: model.clone(),
                effort: None,
            };
            if !self
                .launches
                .iter()
                .any(|launch| launch.provider == entry.provider && launch.model == entry.model)
            {
                self.launches.push(entry);
            }
        }
        self.error = refused_seat.then(|| SEAT_LAUNCH_KEPT.to_string());
        let last = self.rows().len().saturating_sub(1);
        self.selected = self.selected.min(last);
    }

    /// Remove the listed launch at `index` (not the seat's own launch).
    fn remove_launch(&mut self, index: usize) {
        if index >= self.launches.len() {
            return;
        }
        if self.removal_drops_seat_launch(index) {
            self.error = Some(SEAT_LAUNCH_KEPT.into());
            return;
        }
        self.launches.remove(index);
        let last = self.rows().len().saturating_sub(1);
        self.selected = self.selected.min(last);
    }

    /// #4362: whether removing the row at `index` leaves no entry that
    /// admits the seat's own launch.
    fn removal_drops_seat_launch(&self, index: usize) -> bool {
        let Some(seat) = &self.seat_launch else {
            return false;
        };
        let mut rest = self.launches.clone();
        rest.remove(index);
        admit_launch(&mut rest, seat)
    }

    /// Step the "Max effort" override: inherit, then each level, wrapping.
    fn cycle_max_effort(&mut self, delta: isize) {
        // The "unset" choice is "inherit the setting".
        let choices = ORCHESTRATION_MAX_CHILD_EFFORT_CHOICES;
        let current = self.policy.max_effort.as_deref().unwrap_or(choices[0]);
        let next = Self::cycle(choices, current, delta);
        self.policy.max_effort = (next != choices[0]).then(|| next.to_string());
    }

    /// #4353: install discovered models into the open picker when it shows
    /// `provider`.
    pub fn refresh_picker_models(
        &mut self,
        provider: SessionProvider,
        models: &[(String, String)],
    ) {
        if let Some(picker) = self
            .launch_picker
            .as_mut()
            .filter(|picker| picker.provider == provider && picker.custom_provider_index.is_none())
        {
            picker.replace_models(models.to_vec());
        }
    }

    /// Record the launches the live ancestor grants admit (`None`: no ancestor
    /// restricts). A project manager's effective launches are its own list
    /// intersected with every ancestor grant, so a checked launch outside this
    /// set is refused at launch time (#3270).
    pub fn set_ancestor_launches(&mut self, ancestor_launches: Option<Vec<ManagerLaunchChoiceV2>>) {
        self.ancestor_launches = ancestor_launches;
    }

    /// Listed launches the ancestor grants do not cover.
    #[must_use]
    pub fn uncovered_launches(&self) -> Vec<&ManagerLaunchChoiceV2> {
        let Some(ancestors) = self.ancestor_launches.as_deref() else {
            return Vec::new();
        };
        if !self.launches_in_policy {
            return Vec::new();
        }
        self.launches
            .iter()
            .filter(|launch| {
                rsi_common::grant_narrowing::intersect_launches(
                    std::slice::from_ref(*launch),
                    ancestors,
                )
                .is_empty()
            })
            .collect()
    }

    /// #7250: what this PM grant's own list removes from the launches its
    /// parent grants admit (`None`: no ancestor restricts, the list is empty
    /// and inherits, or it removes nothing).
    #[must_use]
    pub fn parent_narrowing(&self) -> Option<rsi_common::grant_layers::PmGrantNarrowingV1> {
        if !self.launches_in_policy {
            return None;
        }
        rsi_common::grant_layers::pm_grant_narrowing(
            &self.finish_launches(),
            self.ancestor_launches.as_deref(),
        )
    }

    /// Short marker after a launch row the ancestor grants do not cover.
    #[must_use]
    pub fn launch_hint(&self, row: GrantRow) -> Option<String> {
        let GrantRow::Launch(index) = row else {
            return None;
        };
        let choice = self.launches.get(index)?;
        self.uncovered_launches()
            .contains(&choice)
            .then(|| "✗ not granted by global manager".to_string())
    }

    /// Digits typed for the selected row but not yet a full value.
    #[must_use]
    pub fn typed(&self) -> &str {
        &self.typed
    }

    /// The policy to send: the draft with the launch selection folded in when
    /// the launches belong to the policy.
    #[must_use]
    pub fn finish(&self) -> ManagerPolicyV2 {
        let mut policy = self.policy.clone();
        if self.launches_in_policy {
            policy.allowed_launches = self.finish_launches();
        }
        policy
    }

    /// One launch row: provider and model; a legacy entry names its pinned
    /// effort and the seat's own launch says so.
    #[must_use]
    pub fn launch_label(&self, launch: &ManagerLaunchChoiceV2) -> String {
        let mut label = format!("{:?} {}", launch.provider, launch.model);
        if let Some(effort) = &launch.effort {
            label.push_str(&format!(" · pinned {effort} (legacy)"));
        }
        if self
            .seat_launch
            .as_ref()
            .is_some_and(|seat| launch.allows(seat))
        {
            label.push_str(" · this seat");
        }
        label
    }

    /// The row's label.
    #[must_use]
    pub fn label(&self, row: GrantRow) -> String {
        match row {
            GrantRow::Preset => "Preset".into(),
            GrantRow::Mode => "Mode".into(),
            GrantRow::Capability(index) => capability_label(CAPABILITIES[index]),
            GrantRow::Containers => "Containers".into(),
            GrantRow::Sessions => "Sessions".into(),
            GrantRow::Active => "Active".into(),
            GrantRow::Spend => "Spend".into(),
            GrantRow::MaxEffort => "Max effort".into(),
            GrantRow::Launch(index) => self
                .launches
                .get(index)
                .map_or_else(String::new, |launch| self.launch_label(launch)),
            GrantRow::AddLaunch => "Add or remove models".into(),
        }
    }

    /// The row's value as shown: a check box, a number or a label.
    #[must_use]
    pub fn value(&self, row: GrantRow) -> String {
        match row {
            GrantRow::Preset => self.preset().label().into(),
            GrantRow::Mode => format!("{:?}", self.policy.mode),
            GrantRow::Capability(index) => {
                check(self.policy.capabilities.contains(&CAPABILITIES[index]))
            }
            GrantRow::Containers => self.policy.max_created_containers.to_string(),
            GrantRow::Sessions => self.policy.max_created_sessions.to_string(),
            GrantRow::Active => self.policy.max_active_sessions.to_string(),
            GrantRow::Spend if !self.typed.is_empty() && self.selected_row() == row => {
                // The edit buffer as typed, so `0.` and `.5` read faithfully.
                format!("${}", self.typed)
            }
            GrantRow::Spend => self
                .policy
                .max_spend_usd
                .map_or_else(|| "uncapped".into(), format_usd),
            GrantRow::MaxEffort => self.max_effort_value(),
            GrantRow::Launch(index) => check(index < self.launches.len()),
            GrantRow::AddLaunch => "+".into(),
        }
    }

    /// "Max effort: inherit (<setting>)" or the override.
    #[must_use]
    pub fn max_effort_value(&self) -> String {
        max_effort_label(
            self.policy.max_effort.as_deref(),
            self.inherited_max_effort.as_deref(),
        )
    }

    /// One line saying what the selected row does.
    #[must_use]
    pub fn description(&self, row: GrantRow) -> String {
        match row {
            GrantRow::Preset => {
                "Observe watches; Execute runs work; Full grants every capability. Applying one resets the mode, capabilities and creation allowances."
                    .into()
            }
            GrantRow::Mode => {
                "Status reports only; Monitor watches the project; Execute lets the manager act."
                    .into()
            }
            GrantRow::Capability(index) => capability_description(CAPABILITIES[index]).into(),
            GrantRow::Containers => {
                format!("Groups and Epics the manager may create (0-{MAX_CONTAINERS}).")
            }
            GrantRow::Sessions => format!(
                "Sessions the manager may create over its life (0-{MAX_SESSIONS}); type a number or use h/l."
            ),
            GrantRow::Active => {
                format!("Sessions it may run at once (1-{MAX_ACTIVE}).")
            }
            GrantRow::Spend => {
                "Spend ceiling in USD; h at the lowest value lifts the cap.".into()
            }
            GrantRow::MaxEffort => {
                "Highest effort for every listed model: inherit follows Settings' orchestration max child effort live; h/l picks an override for this grant."
                    .into()
            }
            GrantRow::Launch(_) if self.launch_hint(row).is_some() => {
                "Not granted by the global manager, so launches are refused until it covers this entry: add it with :manager portfolio launch add."
                    .into()
            }
            GrantRow::Launch(_) => {
                if self.launches_in_policy {
                    "A model this manager may launch sessions on, at any effort up to Max effort; x removes it."
                        .into()
                } else {
                    "A model the global manager may start project managers on, at any effort up to Max effort; x removes it."
                        .into()
                }
            }
            GrantRow::AddLaunch => {
                "Enter opens the model picker: Space checks or unchecks a model, Tab switches provider, Enter saves the list."
                    .into()
            }
        }
    }

    /// Advisory lines (not errors) about the draft.
    #[must_use]
    pub fn warnings(&self) -> Vec<String> {
        let mut out = Vec::new();
        if self
            .policy
            .capabilities
            .contains(&ManagerCapabilityV2::SessionCreate)
            && self.policy.max_created_sessions == 0
        {
            out.push(
                "Session creation is granted with a 0 allowance: raise Sessions or the manager cannot create sessions."
                    .into(),
            );
        }
        if self.policy.mode == ManagerOperatingModeV2::Status
            && !self.policy.capabilities.is_empty()
        {
            out.push(
                "Mode Status only reports: set Execute for the capabilities to take effect.".into(),
            );
        }
        if let Some(narrowing) = self.parent_narrowing() {
            out.push(format!("{}.", narrowing.message()));
        }
        let uncovered = self.uncovered_launches();
        if !uncovered.is_empty() {
            out.push(format!(
                "Not granted by the global manager (launches stay refused; add with :manager portfolio launch add): {}.",
                uncovered
                    .iter()
                    .map(|launch| launch.display())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        if let Some(seat) = &self.seat_launch {
            let ceiling = self
                .policy
                .max_effort
                .as_deref()
                .or(self.inherited_max_effort.as_deref());
            // #4509: a relaunch pins an omitted effort under the ceiling.
            if !rsi_common::model_control::launch_fits_ceiling(
                seat.provider,
                &seat.model,
                seat.effort.as_deref(),
                ceiling,
            ) && !self
                .finish_launches()
                .iter()
                // #4564: an exact entry exempts the seat from the ceiling's
                // rank only when the provider carries that effort.
                .any(|entry| entry.effort.is_some() && entry.admits(seat, ceiling))
            {
                out.push(format!(
                    "The seat runs at {} effort, above Max effort {}: raise Max effort or the seat's relaunch is refused.",
                    rsi_common::model_control::ceiling_effort_label(
                        seat.provider,
                        &seat.model,
                        seat.effort.as_deref(),
                    ),
                    ceiling.unwrap_or("none"),
                ));
            }
        }
        out
    }

    /// One line digest of the draft, for a collapsed row.
    #[must_use]
    pub fn summary(&self) -> String {
        let capabilities = self.policy.capabilities.len();
        let launches = self.finish_launches().len();
        // An explicit Max effort override is named; inherit is the default.
        let max_effort = self
            .policy
            .max_effort
            .as_deref()
            .map(|effort| format!(" · max effort {effort}"))
            .unwrap_or_default();
        format!(
            "{} · {capabilities} capabilit{} · sessions {} · active {} · {} launch{}{max_effort}",
            self.preset().label(),
            if capabilities == 1 { "y" } else { "ies" },
            self.policy.max_created_sessions,
            self.policy.max_active_sessions,
            launches,
            if launches == 1 { "" } else { "es" },
        )
    }

    /// Check the draft the way the daemon will.
    ///
    /// # Errors
    /// The row to fix and one sentence for the operator.
    pub fn validate(&self) -> Result<(), (GrantRow, String)> {
        let launches = self.finish_launches();
        if self.require_launches && launches.is_empty() {
            return Err((
                GrantRow::AddLaunch,
                "Allow at least one launch: the global manager starts project managers from this list".into(),
            ));
        }
        if launches.len() > rsi_common::global_manager::GLOBAL_MANAGER_MAX_LAUNCHES {
            return Err((
                GrantRow::AddLaunch,
                format!(
                    "At most {} launches may be allowed",
                    rsi_common::global_manager::GLOBAL_MANAGER_MAX_LAUNCHES
                ),
            ));
        }
        self.finish().validate().map_err(|code| {
            (
                GrantRow::Preset,
                format!("The daemon would refuse this grant ({code}); apply a preset and adjust from there"),
            )
        })
    }

    /// Reset the draft's authority to `preset`, by the same rule a launch
    /// that never opened this page follows (#6938).
    pub fn apply_preset(&mut self, preset: ManagerPolicyPreset) {
        self.policy = crate::types::preset_over_grant(
            &self.policy,
            preset,
            self.preset_origin,
            self.scope_mode,
        );
        self.typed.clear();
        self.error = None;
    }

    /// The scope the manager is appointed over changed: presets that follow
    /// the scope (group creation under Full) use the new mode from now on.
    pub fn set_scope_mode(&mut self, scope_mode: HarnessManagerScopeModeV1) {
        self.scope_mode = scope_mode;
    }

    /// Put the cursor on `row` (the row a validation error names).
    pub fn select_row(&mut self, row: GrantRow) {
        if let Some(index) = self.rows().iter().position(|candidate| *candidate == row) {
            self.move_to(index);
        }
    }

    fn move_to(&mut self, index: usize) {
        let last = self.rows().len().saturating_sub(1);
        self.selected = index.min(last);
        self.typed.clear();
    }

    fn toggle_capability(&mut self, capability: ManagerCapabilityV2) {
        let capabilities = &mut self.policy.capabilities;
        if let Some(position) = capabilities.iter().position(|c| *c == capability) {
            capabilities.remove(position);
        } else {
            capabilities.push(capability);
        }
        // The daemon refuses group creation without Topology.
        if !self
            .policy
            .capabilities
            .contains(&ManagerCapabilityV2::Topology)
        {
            self.policy.allow_create_groups = false;
        }
    }

    fn cycle<T: Copy + PartialEq>(values: &[T], current: T, delta: isize) -> T {
        let len = values.len() as isize;
        let index = values.iter().position(|v| *v == current).unwrap_or(0) as isize;
        values[(index + delta).rem_euclid(len) as usize]
    }

    /// `h`/`l`: step the selected row.
    fn adjust(&mut self, delta: isize) {
        self.typed.clear();
        self.error = None;
        match self.selected_row() {
            GrantRow::Preset => {
                let current = PRESETS
                    .iter()
                    .copied()
                    .find(|preset| *preset == self.preset())
                    .unwrap_or(ManagerPolicyPreset::Execute);
                let next = Self::cycle(&PRESETS, current, delta);
                self.apply_preset(next);
            }
            GrantRow::Mode => self.policy.mode = Self::cycle(&MODES, self.policy.mode, delta),
            GrantRow::Capability(index) => self.toggle_capability(CAPABILITIES[index]),
            GrantRow::MaxEffort => self.cycle_max_effort(delta),
            // A listed launch is removed with x (or Space/Enter); h/l leave it.
            GrantRow::Launch(_) => {}
            GrantRow::AddLaunch => self.open_launch_picker(),
            GrantRow::Containers => {
                self.policy.max_created_containers = step_u16(
                    self.policy.max_created_containers,
                    delta,
                    1,
                    0,
                    MAX_CONTAINERS,
                );
            }
            GrantRow::Sessions => {
                self.policy.max_created_sessions = step_u16(
                    self.policy.max_created_sessions,
                    delta,
                    SESSIONS_STEP,
                    0,
                    MAX_SESSIONS,
                );
            }
            GrantRow::Active => {
                self.policy.max_active_sessions =
                    step_u16(self.policy.max_active_sessions, delta, 1, 1, MAX_ACTIVE);
            }
            GrantRow::Spend => {
                self.policy.max_spend_usd = match (self.policy.max_spend_usd, delta > 0) {
                    (None, true) => Some(SPEND_STEP),
                    (None, false) => None,
                    (Some(usd), true) => Some(usd + SPEND_STEP),
                    (Some(usd), false) if usd - SPEND_STEP >= SPEND_STEP => Some(usd - SPEND_STEP),
                    (Some(_), false) => None,
                };
            }
        }
    }

    /// Space / Enter: toggle a check box, remove a listed launch, open the
    /// picker, otherwise step forward.
    fn activate(&mut self) {
        match self.selected_row() {
            GrantRow::Launch(index) => {
                self.error = None;
                self.remove_launch(index);
            }
            _ => self.adjust(1),
        }
    }

    /// Type into the selected numeric row. Every keystroke that makes a valid
    /// in-bounds value applies at once; others are dropped.
    fn type_char(&mut self, ch: char) {
        let row = self.selected_row();
        if !row.is_numeric() || !(ch.is_ascii_digit() || (ch == '.' && row == GrantRow::Spend)) {
            return;
        }
        let mut next = self.typed.clone();
        next.push(ch);
        if self.apply_typed(row, &next) {
            self.typed = next;
            self.error = None;
        } else {
            self.error = Some(format!(
                "{} must be {}",
                self.label(row),
                match row {
                    GrantRow::Containers => format!("0-{MAX_CONTAINERS}"),
                    GrantRow::Sessions => format!("0-{MAX_SESSIONS}"),
                    GrantRow::Active => format!("1-{MAX_ACTIVE}"),
                    _ => "a positive number".into(),
                }
            ));
        }
    }

    fn backspace(&mut self) {
        let row = self.selected_row();
        if !row.is_numeric() {
            return;
        }
        self.typed.pop();
        let text = self.typed.clone();
        if text.is_empty() {
            match row {
                GrantRow::Containers => self.policy.max_created_containers = 0,
                GrantRow::Sessions => self.policy.max_created_sessions = 0,
                GrantRow::Active => self.policy.max_active_sessions = 1,
                GrantRow::Spend => self.policy.max_spend_usd = None,
                _ => {}
            }
        } else {
            self.apply_typed(row, &text);
        }
        self.error = None;
    }

    /// Apply `text` to a numeric row when it parses inside the row's bounds.
    fn apply_typed(&mut self, row: GrantRow, text: &str) -> bool {
        let within =
            |max: u16, min: u16| text.parse::<u16>().ok().filter(|n| (min..=max).contains(n));
        match row {
            GrantRow::Containers => within(MAX_CONTAINERS, 0)
                .map(|n| self.policy.max_created_containers = n)
                .is_some(),
            GrantRow::Sessions => within(MAX_SESSIONS, 0)
                .map(|n| self.policy.max_created_sessions = n)
                .is_some(),
            GrantRow::Active => within(MAX_ACTIVE, 1)
                .map(|n| self.policy.max_active_sessions = n)
                .is_some(),
            GrantRow::Spend => match parse_spend(text) {
                SpendText::Invalid => false,
                // `0`, `0.` and `.` are prefixes of a value: they stay in the
                // edit buffer and the last complete value stands.
                SpendText::Incomplete => true,
                SpendText::Value(usd) => {
                    self.policy.max_spend_usd = Some(usd);
                    true
                }
            },
            _ => false,
        }
    }

    /// #4353: a key while the model picker is open: the new-session modal's
    /// dropdown handler in check-box mode. Enter applies the checked models,
    /// Esc closes the picker unchanged. Every key stays with the picker.
    fn handle_picker_key(&mut self, key: KeyEvent) -> GrantKey {
        let Some(picker) = self.launch_picker.as_mut() else {
            return GrantKey::Ignored;
        };
        match handle_model_dropdown_key(
            picker,
            &key,
            &self.picker_custom_providers,
            self.picker_standard,
        ) {
            ModelDropdownAction::Confirmed => {
                let checked = picker.checked.clone().unwrap_or_default();
                self.launch_picker = None;
                self.apply_checked_launches(&checked);
            }
            ModelDropdownAction::Dismissed => self.launch_picker = None,
            ModelDropdownAction::ProviderCycled => {
                self.discovery_request =
                    Some(picker.provider).filter(|_| picker.custom_provider_index.is_none());
            }
            ModelDropdownAction::Selected(_)
            | ModelDropdownAction::Consumed
            | ModelDropdownAction::Ignored => {}
        }
        GrantKey::Handled
    }

    /// Route one key. Navigation: `j`/`k`/arrows/`g`/`G`. Change: `h`/`l`/arrows
    /// step, `Space`/`Enter` toggle (or open the model picker on "Add or
    /// remove models"), `x`/`d` remove a listed launch, digits type a number,
    /// `Esc` leaves. While the picker is open it takes every key.
    pub fn handle_key(&mut self, key: KeyEvent) -> GrantKey {
        if self.launch_picker.is_some() {
            return self.handle_picker_key(key);
        }
        let plain = key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT;
        if !plain {
            return GrantKey::Ignored;
        }
        match key.code {
            KeyCode::Esc => return GrantKey::Leave,
            KeyCode::Char('j') | KeyCode::Down => self.move_to(self.selected + 1),
            KeyCode::Char('k') | KeyCode::Up => self.move_to(self.selected.saturating_sub(1)),
            KeyCode::Char('g') | KeyCode::Home => self.move_to(0),
            KeyCode::Char('G') | KeyCode::End => self.move_to(usize::MAX),
            KeyCode::Char('h') | KeyCode::Left => self.adjust(-1),
            KeyCode::Char('l') | KeyCode::Right => self.adjust(1),
            KeyCode::Char(' ') | KeyCode::Enter => self.activate(),
            KeyCode::Char('x' | 'd') if matches!(self.selected_row(), GrantRow::Launch(_)) => {
                self.activate();
            }
            KeyCode::Char(ch) if ch.is_ascii_digit() || ch == '.' => self.type_char(ch),
            KeyCode::Backspace => self.backspace(),
            _ => return GrantKey::Ignored,
        }
        GrantKey::Handled
    }
}

/// #4362: the refusal when the seat's own launch would leave the grant.
pub const SEAT_LAUNCH_KEPT: &str =
    "The seat's own launch stays allowed: it is the launch this manager runs on.";

/// What the Spend edit buffer holds.
#[derive(Debug, Clone, Copy, PartialEq)]
enum SpendText {
    /// Not a dollar amount, or past the ceiling.
    Invalid,
    /// A valid prefix with no positive value yet (`0`, `0.`, `.`, `0.0`).
    Incomplete,
    Value(f64),
}

/// Parse a dollar amount typed with at most two decimals.
fn parse_spend(text: &str) -> SpendText {
    let (whole, cents) = text.split_once('.').unwrap_or((text, ""));
    if whole.len() > 7
        || cents.len() > 2
        || !whole.chars().all(|ch| ch.is_ascii_digit())
        || !cents.chars().all(|ch| ch.is_ascii_digit())
    {
        return SpendText::Invalid;
    }
    let whole: f64 = if whole.is_empty() {
        0.0
    } else {
        whole.parse().unwrap_or(f64::NAN)
    };
    let cents: f64 = if cents.is_empty() {
        0.0
    } else {
        cents.parse::<f64>().unwrap_or(f64::NAN) / 10f64.powi(cents.len() as i32)
    };
    let usd = whole + cents;
    if !usd.is_finite() || usd > 1_000_000.0 {
        SpendText::Invalid
    } else if usd > 0.0 {
        SpendText::Value(usd)
    } else {
        SpendText::Incomplete
    }
}

/// Dollars as shown: whole amounts bare, anything else with its cents.
fn format_usd(usd: f64) -> String {
    if (usd - usd.round()).abs() < 0.005 {
        format!("${usd:.0}")
    } else {
        format!("${usd:.2}")
    }
}

fn check(on: bool) -> String {
    String::from(if on { "[x]" } else { "[ ]" })
}

fn step_u16(value: u16, delta: isize, step: u16, min: u16, max: u16) -> u16 {
    let next = i64::from(value) + i64::from(step) * delta.signum() as i64;
    u16::try_from(next.clamp(i64::from(min), i64::from(max))).unwrap_or(min)
}

#[cfg(test)]
#[path = "grant_editor_tests.rs"]
mod tests;
