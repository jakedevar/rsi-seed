//! Instantiate a manager from the global manager workspace (#1231): one form
//! that picks the seat (the global seat or a project's PM), a launch (any
//! provider and model the new-session picker offers, #4352), the scope and
//! the first instruction, then launches a fresh session and appoints it
//! through the existing operator RPCs
//! (`ConfigureGlobalManager`, or `ConfigureHarnessManager` plus its policy).
//!
//! Appointment needs an existing live leaf session, so the flow launches
//! first. A launch that succeeds but whose appointment is refused keeps the
//! launched session id: Enter retries only the appointment.
//!
//! #2237: the form has a Grant field. Enter on it opens the grant editor
//! (`overlay::grant_editor`) in place of the form: the global seat's launch
//! allowlist and the policy it saves for its project managers, or a project
//! manager's own policy. The editor starts from the grant the seat holds (or
//! the defaults), is checked before submit and goes out with the appointment.

//!
//! #4228 slice 4: the form state lives here; `rsi::overlay::
//! global_manager_workspace_launch` re-exports it and keeps the launch RPCs.
//!
//! #4352: Provider, Model and Effort use the new-session modal's picker and
//! its data source: every provider the provider profile offers
//! (`model_catalog::offered_providers`), each provider's models through the
//! shared model dropdown (`m`, or Enter on Model; the rsi side refreshes it
//! from discovery) and the model's effort ladder (`model_catalog::next_effort`).
//! The old catalog (the grant's launches, then the operator defaults) only
//! seeds the first launch and each provider's default model and effort. The
//! launch the operator picks is added to the allowlist the appointment sends
//! when no entry admits it, and the Grant field says so before submit.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use rsi_common::global_manager::GlobalManagerGrantV1;
use rsi_common::harness_manager::HarnessManagerScopeModeV1;
use rsi_common::harness_manager_v2::{ManagerLaunchChoiceV2, ManagerPolicyV2};
use rsi_common::types::{Project, SessionProvider};
use uuid::Uuid;

use crate::model_catalog::{models_for_provider, next_effort, offered_providers};
use crate::overlay::global_manager_command::{default_allowed_launches, default_project_policy};
use crate::overlay::grant_editor::{GrantEditor, GrantKey, admit_launch, default_grant_launches};
use crate::provider_profile_view::{model_offered, provider_offered};
use crate::settings::CustomProviderEntry;
use crate::types::ModelDropdownState;
use crate::widget::model_dropdown::{ModelDropdownAction, handle_model_dropdown_key};

/// The most projects one global grant may hold (`ConfigureGlobalManager`).
pub const MAX_SCOPE_PROJECTS: usize = 64;

/// Which manager seat the form fills.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchRole {
    /// The global seat above every project.
    Global,
    /// The project manager (PM) seat of one project.
    Project(Uuid),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchField {
    Role,
    Provider,
    Model,
    Effort,
    Scope,
    /// The project the global seat's session lives in (global role only).
    Host,
    /// #2237: what the manager may do; Enter opens the grant editor.
    Grant,
    Prompt,
    Submit,
}

impl LaunchField {
    pub const ORDER: [Self; 9] = [
        Self::Role,
        Self::Provider,
        Self::Model,
        Self::Effort,
        Self::Scope,
        Self::Host,
        Self::Grant,
        Self::Prompt,
        Self::Submit,
    ];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Role => "Seat",
            Self::Provider => "Provider",
            Self::Model => "Model",
            Self::Effort => "Effort",
            Self::Scope => "Scope",
            Self::Host => "Host",
            Self::Grant => "Grant",
            Self::Prompt => "Prompt",
            Self::Submit => "",
        }
    }
}

/// One project in the global scope checklist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopeEntry {
    pub project_id: Uuid,
    pub name: String,
    pub checked: bool,
}

/// A validated request, ready to launch and appoint.
#[derive(Debug, Clone, PartialEq)]
pub struct LaunchRequest {
    pub role: LaunchRole,
    pub launch: ManagerLaunchChoiceV2,
    /// The launched session's project.
    pub home_project: Uuid,
    /// The global grant's projects (empty for a PM).
    pub scope: Vec<Uuid>,
    pub prompt: String,
    pub title: String,
    /// #2237: the grant the operator edited; `None` keeps the grant the seat
    /// holds (or the defaults), exactly as before the editor existed.
    pub grant: Option<GrantChoice>,
}

/// The grant an operator chose in the editor.
#[derive(Debug, Clone, PartialEq)]
pub struct GrantChoice {
    /// The global grant's launch allowlist (a project manager's launches
    /// live inside `policy`).
    pub launches: Vec<ManagerLaunchChoiceV2>,
    /// The policy body: the global grant's `project_policy`, or the project
    /// manager's own policy.
    pub policy: ManagerPolicyV2,
}

#[derive(Debug, Clone)]
pub struct LaunchForm {
    pub role: LaunchRole,
    /// Seats the form can fill: the global seat, then each project's PM.
    pub roles: Vec<(LaunchRole, String)>,
    /// The suggested launches: the grant's allowed launches, then the
    /// operator defaults. They seed the first launch and a provider's default
    /// model and effort; the picker offers every configured provider (#4352).
    pub catalog: Vec<ManagerLaunchChoiceV2>,
    pub launch: ManagerLaunchChoiceV2,
    /// #4352: the new-session modal's model dropdown, open over the form.
    pub model_dropdown: Option<ModelDropdownState>,
    /// #4352: the effort levels offered for the launch's model: the compiled
    /// ladder, replaced by the live one the rsi side installs.
    pub effort_ladder: Vec<String>,
    pub scope: Vec<ScopeEntry>,
    pub scope_cursor: usize,
    /// #1627: the operator's explicit host project for the global seat; `None`
    /// takes the default (`default_host`). Always one of the checked scope.
    pub host: Option<Uuid>,
    pub prompt: String,
    /// The operator edited the prompt: stop regenerating it.
    pub prompt_edited: bool,
    pub field: LaunchField,
    /// Inline validation or RPC error.
    pub error: Option<String>,
    /// Launched but not yet appointed: Enter retries only the appointment.
    pub launched: Option<Uuid>,
    /// #1544: the daemon refused the appointment because it lowers project
    /// caps and `error` holds the preview: `y` resends with
    /// `confirm_cap_reductions:true`; Enter does not retry the refused request.
    pub cap_confirm: bool,
    /// The tab's project when the form opened: the global seat's home when
    /// it is in scope.
    pub active_project: Option<Uuid>,
    /// #1902: "Prefilled from grant vN ..." with the diff from defaults when
    /// the global appointment will start from the last revoked root grant.
    pub prefill_note: Option<String>,
    /// #2237: the grant editor for the current seat.
    pub grant: GrantEditor,
    /// The editor the global seat starts from (the held grant, else the last
    /// revoked one, else the defaults), kept so a role round trip returns to
    /// it instead of the defaults (#2335).
    global_seed: GrantEditor,
    /// The grant editor shows in place of the form.
    pub grant_open: bool,
    /// The operator opened the editor: its draft is what is granted.
    pub grant_visited: bool,
}

/// The editor a seat starts with: the grant the global seat holds (when one
/// is active), else the defaults; a project manager starts from the defaults.
pub fn seed_grant(role: LaunchRole, grant: Option<&GlobalManagerGrantV1>) -> GrantEditor {
    match role {
        LaunchRole::Global => match grant.filter(|grant| grant.state == "active") {
            Some(grant) => GrantEditor::for_global(
                grant.project_policy.clone(),
                grant.allowed_launches.clone(),
            ),
            // #4353: a new grant lists the default models, each with no
            // pinned effort (Max effort bounds them).
            None => GrantEditor::for_global(default_project_policy(), default_grant_launches()),
        },
        LaunchRole::Project(_) => {
            GrantEditor::for_manager(default_project_policy(), HarnessManagerScopeModeV1::Project)
        }
    }
}

pub fn dedup_catalog(
    choices: impl IntoIterator<Item = ManagerLaunchChoiceV2>,
) -> Vec<ManagerLaunchChoiceV2> {
    let mut out: Vec<ManagerLaunchChoiceV2> = Vec::new();
    for choice in choices {
        if !out.contains(&choice) {
            out.push(choice);
        }
    }
    out
}

pub fn provider_name(provider: SessionProvider) -> String {
    format!("{provider:?}")
}

/// The compiled effort ladder of `model` (the live one replaces it on the
/// rsi side).
#[must_use]
pub fn compiled_effort_ladder(model: &str) -> Vec<String> {
    rsi_common::model_utils::effort_ladder(model)
        .iter()
        .map(|level| (*level).to_string())
        .collect()
}

/// The first launch the form shows: the first suggested launch the provider
/// profile offers, else the first offered provider's first model.
#[must_use]
pub fn initial_launch(catalog: &[ManagerLaunchChoiceV2]) -> ManagerLaunchChoiceV2 {
    let offered = |launch: &&ManagerLaunchChoiceV2| {
        provider_offered(launch.provider) && model_offered(launch.provider, &launch.model)
    };
    if let Some(launch) = catalog.iter().find(offered) {
        return launch.clone();
    }
    offered_providers()
        .into_iter()
        .find_map(|provider| {
            models_for_provider(provider)
                .into_iter()
                .next()
                .map(|(model, _)| ManagerLaunchChoiceV2 {
                    provider,
                    model,
                    effort: None,
                })
        })
        .or_else(|| catalog.first().cloned())
        .unwrap_or(ManagerLaunchChoiceV2 {
            provider: SessionProvider::Claude,
            model: String::new(),
            effort: None,
        })
}

/// `Provider model effort` for one launch.
#[must_use]
pub fn launch_label(launch: &ManagerLaunchChoiceV2) -> String {
    format!(
        "{} {} {}",
        provider_name(launch.provider),
        launch.model,
        launch.effort.as_deref().unwrap_or("default")
    )
}

/// Step `current` through `values` by `delta`, wrapping.
pub fn step<T: PartialEq + Clone>(values: &[T], current: &T, delta: isize) -> Option<T> {
    if values.is_empty() {
        return None;
    }
    let len = values.len() as isize;
    let index = values
        .iter()
        .position(|value| value == current)
        .unwrap_or(0) as isize;
    Some(values[((index + delta).rem_euclid(len)) as usize].clone())
}

impl LaunchForm {
    /// A form for `role`. The catalog is the grant's allowed launches plus
    /// the operator's default manager launch; the scope defaults to the
    /// grant's projects, else every project.
    #[must_use]
    pub fn new(
        role: LaunchRole,
        projects: &[Project],
        grant: Option<&GlobalManagerGrantV1>,
        active_project: Option<Uuid>,
    ) -> Self {
        let catalog = dedup_catalog(
            grant
                .map(|grant| grant.allowed_launches.clone())
                .unwrap_or_default()
                .into_iter()
                .chain(default_allowed_launches()),
        );
        let granted: Vec<Uuid> = grant
            .filter(|grant| grant.state == "active")
            .map(|grant| grant.project_ids.clone())
            .unwrap_or_default();
        let scope = projects
            .iter()
            .map(|project| ScopeEntry {
                project_id: project.id,
                name: project.name.clone(),
                checked: granted.is_empty() || granted.contains(&project.id),
            })
            .collect();
        let roles = std::iter::once((LaunchRole::Global, "Global manager".to_string()))
            .chain(projects.iter().map(|project| {
                (
                    LaunchRole::Project(project.id),
                    format!("Project manager · {}", project.name),
                )
            }))
            .collect();
        let launch = initial_launch(&catalog);
        let effort_ladder = compiled_effort_ladder(&launch.model);
        let mut form = Self {
            role,
            roles,
            catalog,
            launch,
            model_dropdown: None,
            effort_ladder,
            scope,
            scope_cursor: 0,
            host: None,
            prompt: String::new(),
            prompt_edited: false,
            field: LaunchField::Role,
            error: None,
            launched: None,
            cap_confirm: false,
            active_project,
            prefill_note: None,
            grant: seed_grant(role, grant),
            global_seed: seed_grant(LaunchRole::Global, grant),
            grant_open: false,
            grant_visited: false,
        };
        form.regenerate_prompt();
        form
    }

    /// Start the global grant editor from `policy` and `launches` (the last
    /// revoked grant, #1902) instead of the defaults.
    pub fn reseed_global_grant(
        &mut self,
        policy: ManagerPolicyV2,
        launches: Vec<ManagerLaunchChoiceV2>,
    ) {
        self.global_seed = GrantEditor::for_global(policy, launches);
        if self.role == LaunchRole::Global && !self.grant_visited {
            self.grant = self.global_seed.clone();
        }
    }

    /// The grant to send, once the operator has opened the editor; the seat's
    /// own launch is in its allowlist (#4352).
    #[must_use]
    pub fn grant_choice(&self) -> Option<GrantChoice> {
        self.grant_visited.then(|| {
            let grant = self.grant_with_launch();
            GrantChoice {
                launches: grant.finish_launches(),
                policy: grant.finish(),
            }
        })
    }

    /// #4352: the grant editor with the seat's own launch allowed: the global
    /// seat's launch allowlist, or a project manager's policy launches.
    #[must_use]
    pub fn grant_with_launch(&self) -> GrantEditor {
        let mut grant = self.grant.clone();
        grant.require_seat_launch(Some(self.launch.clone()));
        grant
    }

    /// Whether the grant gains the seat's launch on submit (no entry the
    /// editor checks admits it yet).
    #[must_use]
    pub fn grant_adds_launch(&self) -> bool {
        let mut launches = self.grant.launches().to_vec();
        admit_launch(&mut launches, &self.launch)
    }

    /// Open the grant editor in place of the form; the seat's launch is
    /// checked in it (#4352).
    pub fn open_grant(&mut self) {
        // #4362: the seat's launch stays granted while the editor is open.
        self.grant.require_seat_launch(Some(self.launch.clone()));
        self.grant_open = true;
        self.grant_visited = true;
        self.error = None;
    }

    /// The seat's grant editor, rebuilt when the seat changes.
    pub fn reseed_for_role(&mut self) {
        self.grant = match self.role {
            LaunchRole::Global => self.global_seed.clone(),
            LaunchRole::Project(_) => seed_grant(self.role, None),
        };
        self.grant_open = false;
        self.grant_visited = false;
    }

    /// One line digest of the grant for the Grant field.
    #[must_use]
    pub fn grant_summary(&self) -> String {
        let summary = self.grant_with_launch().summary();
        let mut summary = if self.grant_visited {
            summary
        } else {
            format!("{summary} (defaults)")
        };
        if self.grant_adds_launch() {
            summary.push_str(&format!(
                " · adds {} {}",
                provider_name(self.launch.provider),
                self.launch.model
            ));
        }
        summary
    }

    /// The project ids the scope currently checks.
    #[must_use]
    pub fn checked_projects(&self) -> Vec<Uuid> {
        self.checked()
            .iter()
            .map(|entry| entry.project_id)
            .collect()
    }

    /// The fields shown for the current role (scope is global-only).
    #[must_use]
    pub fn fields(&self) -> Vec<LaunchField> {
        LaunchField::ORDER
            .into_iter()
            .filter(|field| {
                !matches!(field, LaunchField::Scope | LaunchField::Host)
                    || self.role == LaunchRole::Global
            })
            .collect()
    }

    #[must_use]
    pub fn role_label(&self) -> String {
        self.roles
            .iter()
            .find(|(role, _)| *role == self.role)
            .map_or_else(
                || "Project manager · (unknown project)".into(),
                |(_, label)| label.clone(),
            )
    }

    pub fn project_name(&self, id: Uuid) -> Option<&str> {
        self.scope
            .iter()
            .find(|entry| entry.project_id == id)
            .map(|entry| entry.name.as_str())
    }

    pub fn checked(&self) -> Vec<&ScopeEntry> {
        self.scope.iter().filter(|entry| entry.checked).collect()
    }

    /// #1627: the host project when the operator does not pick one: the
    /// tab's project if it is in scope, else the first project in scope.
    #[must_use]
    pub fn default_host(&self) -> Option<Uuid> {
        let checked = self.checked();
        self.active_project
            .filter(|id| checked.iter().any(|e| e.project_id == *id))
            .or_else(|| checked.first().map(|e| e.project_id))
    }

    /// The host the global seat will launch in: the explicit choice, else
    /// the default.
    #[must_use]
    pub fn effective_host(&self) -> Option<Uuid> {
        self.host
            .filter(|id| self.scope.iter().any(|e| e.checked && e.project_id == *id))
            .or_else(|| self.default_host())
    }

    /// Drop an explicit host that left the scope.
    pub fn drop_stale_host(&mut self) {
        if self.host != self.effective_host() && self.host.is_some() {
            self.host = None;
        }
    }

    /// The default first instruction for the current role and scope.
    #[must_use]
    pub fn default_prompt(&self) -> String {
        match self.role {
            LaunchRole::Global => {
                let names: Vec<&str> = self.checked().iter().map(|e| e.name.as_str()).collect();
                global_manager_prompt(&names.join(", "))
            }
            LaunchRole::Project(id) => {
                project_manager_prompt(self.project_name(id).unwrap_or("this project"))
            }
        }
    }

    pub fn regenerate_prompt(&mut self) {
        if !self.prompt_edited {
            self.prompt = self.default_prompt();
        }
    }

    /// The providers the Provider field cycles: the new-session modal's
    /// list, filtered by the provider profile (#4352).
    #[must_use]
    pub fn providers(&self) -> Vec<SessionProvider> {
        offered_providers()
    }

    /// The models `h`/`l` step through on Model: the provider's picker list
    /// (`m` opens the dropdown with the discovered list).
    #[must_use]
    pub fn models(&self) -> Vec<String> {
        models_for_provider(self.launch.provider)
            .into_iter()
            .map(|(model, _)| model)
            .collect()
    }

    /// The effort levels Effort cycles (`None`, the model's default, sits
    /// past either end).
    #[must_use]
    pub fn efforts(&self) -> &[String] {
        &self.effort_ladder
    }

    /// Switch to `provider`: its first suggested launch (model and effort)
    /// when the catalog has one, else its first picker model at the default
    /// effort.
    pub fn select_provider(&mut self, provider: SessionProvider) {
        if provider == self.launch.provider {
            return;
        }
        self.launch = self
            .catalog
            .iter()
            .find(|choice| choice.provider == provider)
            .cloned()
            .unwrap_or_else(|| ManagerLaunchChoiceV2 {
                provider,
                model: models_for_provider(provider)
                    .into_iter()
                    .next()
                    .map(|(model, _)| model)
                    .unwrap_or_default(),
                effort: None,
            });
        self.effort_ladder = compiled_effort_ladder(&self.launch.model);
    }

    /// Pick `model` on `provider` (the dropdown may have switched provider);
    /// an effort the model does not support falls back to the default.
    pub fn select_model(&mut self, provider: SessionProvider, model: String) {
        self.launch.provider = provider;
        self.launch.model = model;
        rsi_common::model_utils::reconcile_effort(&self.launch.model, &mut self.launch.effort);
        self.effort_ladder = compiled_effort_ladder(&self.launch.model);
    }

    /// Install the effort levels the rsi side resolved for the launch's
    /// model (the live ladder, else the compiled one).
    pub fn set_effort_ladder(&mut self, ladder: Vec<String>) {
        self.effort_ladder = ladder;
    }

    /// Open the new-session modal's model dropdown on the launch's provider.
    pub fn open_model_picker(&mut self) {
        let provider = self.launch.provider;
        self.model_dropdown = Some(ModelDropdownState::new(
            provider,
            models_for_provider(provider),
            Some(&self.launch.model),
        ));
        self.error = None;
    }

    /// The display value of `field`.
    #[must_use]
    pub fn value(&self, field: LaunchField) -> String {
        match field {
            LaunchField::Role => self.role_label(),
            LaunchField::Provider => provider_name(self.launch.provider),
            LaunchField::Model if self.launch.model.is_empty() => "(none: m picks a model)".into(),
            LaunchField::Model => self.launch.model.clone(),
            LaunchField::Effort => self
                .launch
                .effort
                .clone()
                .unwrap_or_else(|| "default".into()),
            LaunchField::Scope => {
                let checked = self.checked().len();
                format!("{checked} of {} projects", self.scope.len())
            }
            LaunchField::Host => match self.effective_host() {
                Some(id) => {
                    let name = self.project_name(id).unwrap_or("project");
                    if self.host.is_some() {
                        name.to_string()
                    } else {
                        format!("{name} (default)")
                    }
                }
                None => "(no project in scope)".into(),
            },
            LaunchField::Grant => self.grant_summary(),
            LaunchField::Prompt => self.prompt.clone(),
            LaunchField::Submit => if self.launched.is_some() {
                "[ Retry the appointment ]"
            } else {
                "[ Launch and appoint ]"
            }
            .into(),
        }
    }

    /// Cycle the focused field's value (`h`/`l`, Left/Right).
    pub fn cycle(&mut self, delta: isize) {
        match self.field {
            LaunchField::Role => {
                if self.launched.is_some() {
                    self.error = Some(
                        "The session is already launched for this seat; Esc to start over".into(),
                    );
                    return;
                }
                let roles: Vec<LaunchRole> = self.roles.iter().map(|(role, _)| *role).collect();
                if let Some(role) = step(&roles, &self.role, delta) {
                    let previous = self.role;
                    self.role = role;
                    // The grant is per seat: a global grant is not a PM's.
                    if role != previous
                        && ((previous == LaunchRole::Global) != (role == LaunchRole::Global)
                            || self.grant_visited)
                    {
                        self.reseed_for_role();
                    }
                    self.regenerate_prompt();
                }
            }
            LaunchField::Provider => self.cycle_provider(delta),
            LaunchField::Model => {
                if let Some(model) = step(&self.models(), &self.launch.model, delta) {
                    self.select_model(self.launch.provider, model);
                }
            }
            LaunchField::Effort => self.cycle_effort(delta > 0),
            LaunchField::Scope => {
                let len = self.scope.len();
                if len > 0 {
                    self.scope_cursor =
                        ((self.scope_cursor as isize + delta).rem_euclid(len as isize)) as usize;
                }
            }
            LaunchField::Host => {
                let ids: Vec<Uuid> = self.checked().iter().map(|e| e.project_id).collect();
                if let Some(current) = self.effective_host() {
                    if let Some(next) = step(&ids, &current, delta) {
                        self.host = Some(next);
                    }
                }
            }
            LaunchField::Grant => self.open_grant(),
            LaunchField::Prompt | LaunchField::Submit => {}
        }
    }

    /// Step the provider through the picker's providers (`h`/`l` on
    /// Provider, Ctrl-p / Ctrl-Shift-p anywhere, as in the new-session modal).
    pub fn cycle_provider(&mut self, delta: isize) {
        let providers = self.providers();
        let next = if providers.contains(&self.launch.provider) {
            step(&providers, &self.launch.provider, delta)
        } else {
            providers.first().copied()
        };
        if let Some(provider) = next {
            self.select_provider(provider);
        }
    }

    /// Step the effort along the model's ladder (`h`/`l` on Effort, `e`/`E`
    /// anywhere, as in the new-session modal).
    pub fn cycle_effort(&mut self, forward: bool) {
        self.launch.effort =
            next_effort(self.launch.effort.as_deref(), &self.effort_ladder, forward);
    }

    pub fn move_field(&mut self, delta: isize) {
        let fields = self.fields();
        if let Some(field) = step(&fields, &self.field, delta) {
            self.field = field;
        }
    }

    pub fn toggle_scope(&mut self) {
        if let Some(entry) = self.scope.get_mut(self.scope_cursor) {
            entry.checked = !entry.checked;
            self.drop_stale_host();
            self.regenerate_prompt();
        }
    }

    pub fn toggle_all_scope(&mut self) {
        let all = self.scope.iter().all(|entry| entry.checked);
        for entry in &mut self.scope {
            entry.checked = !all;
        }
        self.drop_stale_host();
        self.regenerate_prompt();
    }

    /// Validate the form; the error is shown inline.
    ///
    /// # Errors
    /// One actionable sentence naming the field to fix.
    pub fn validate(&self, projects: &[Project]) -> Result<LaunchRequest, String> {
        let launch = &self.launch;
        if launch.model.trim().is_empty() {
            return Err("Pick a model: m opens the model picker".into());
        }
        if !provider_offered(launch.provider) || !model_offered(launch.provider, &launch.model) {
            return Err(format!(
                "The provider profile does not offer {}; pick another Provider or Model (m)",
                launch_label(launch)
            ));
        }
        let prompt = self.prompt.trim().to_string();
        if prompt.is_empty() {
            return Err("Write the manager's first instruction in Prompt".into());
        }
        let exists = |id: Uuid| projects.iter().any(|project| project.id == id);
        match self.role {
            LaunchRole::Global => {
                let scope: Vec<Uuid> = self.checked().iter().map(|e| e.project_id).collect();
                if scope.is_empty() {
                    return Err(
                        "Choose at least one project in Scope (Space toggles, a toggles all)"
                            .into(),
                    );
                }
                if scope.len() > MAX_SCOPE_PROJECTS {
                    return Err(format!(
                        "A global grant holds at most {MAX_SCOPE_PROJECTS} projects; uncheck {}",
                        scope.len() - MAX_SCOPE_PROJECTS
                    ));
                }
                if let Some(gone) = scope.iter().find(|id| !exists(**id)) {
                    return Err(format!(
                        "Project {} no longer exists; uncheck it or press r",
                        &gone.to_string()[..8]
                    ));
                }
                let home = self.effective_host().unwrap_or(scope[0]);
                Ok(LaunchRequest {
                    role: self.role,
                    launch: self.launch.clone(),
                    home_project: home,
                    scope,
                    prompt,
                    title: "Global manager".into(),
                    grant: self.grant_choice(),
                })
            }
            LaunchRole::Project(id) => {
                if !exists(id) {
                    return Err("That project no longer exists; pick another Seat".into());
                }
                Ok(LaunchRequest {
                    role: self.role,
                    launch: self.launch.clone(),
                    home_project: id,
                    scope: Vec::new(),
                    prompt,
                    title: format!(
                        "Project manager · {}",
                        self.project_name(id).unwrap_or("project")
                    ),
                    grant: self.grant_choice(),
                })
            }
        }
    }
}

/// What a form key asks the workspace to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormOutcome {
    Stay,
    Cancel,
    Submit,
    /// `y` while a cap-reduction preview is shown (#1544).
    ConfirmCaps,
}

/// Edit the form. Tab/Shift-Tab and Up/Down move between fields; h/l and
/// Left/Right cycle a value; Space toggles a scope project; Enter submits.
/// On Prompt, printable keys type and Backspace deletes.
pub fn handle_form_key(form: &mut LaunchForm, key: KeyEvent) -> FormOutcome {
    let plain = key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT;
    if form.grant_open {
        // The editor takes every key; Esc returns to the form.
        if form.grant.handle_key(key) == GrantKey::Leave {
            form.grant_open = false;
        }
        return FormOutcome::Stay;
    }
    if form.cap_confirm {
        // The preview is a modal step: Enter would only repeat the refused
        // request, so only y (confirm), n (back to the form) and Esc act.
        return match key.code {
            KeyCode::Char('y') if plain => FormOutcome::ConfirmCaps,
            KeyCode::Char('n') if plain => {
                form.cap_confirm = false;
                form.error = None;
                FormOutcome::Stay
            }
            KeyCode::Esc => FormOutcome::Cancel,
            _ => FormOutcome::Stay,
        };
    }
    if form.model_dropdown.is_some() {
        // The rsi side routes keys to `handle_model_picker_key` while the
        // picker is open; nothing here acts under it.
        return FormOutcome::Stay;
    }
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    match key.code {
        KeyCode::Esc => return FormOutcome::Cancel,
        KeyCode::Enter if form.field == LaunchField::Grant => form.open_grant(),
        KeyCode::Enter if form.field == LaunchField::Model => form.open_model_picker(),
        // #4352: the new-session modal's keys. Ctrl-p / Ctrl-Shift-p cycle the
        // provider; on Prompt these chords stay with the prompt.
        KeyCode::Char('p') if ctrl && form.field != LaunchField::Prompt => form.cycle_provider(1),
        KeyCode::Char('P') if ctrl && form.field != LaunchField::Prompt => {
            form.cycle_provider(-1);
        }
        KeyCode::Enter => return FormOutcome::Submit,
        KeyCode::Tab | KeyCode::Down => form.move_field(1),
        KeyCode::BackTab | KeyCode::Up => form.move_field(-1),
        KeyCode::Left => form.cycle(-1),
        KeyCode::Right => form.cycle(1),
        KeyCode::Backspace if form.field == LaunchField::Prompt => {
            form.prompt.pop();
            form.prompt_edited = true;
        }
        KeyCode::Char('u') if key.modifiers == KeyModifiers::CONTROL => {
            if form.field == LaunchField::Prompt {
                form.prompt.clear();
                form.prompt_edited = true;
            }
        }
        KeyCode::Char(ch) if plain && form.field == LaunchField::Prompt => {
            form.prompt.push(ch);
            form.prompt_edited = true;
        }
        // #4352: `m` opens the model picker, `e`/`E` step the effort, as in
        // the new-session modal (Prompt types them, above).
        KeyCode::Char('m') if plain => {
            form.field = LaunchField::Model;
            form.open_model_picker();
        }
        KeyCode::Char('e') if plain => {
            form.field = LaunchField::Effort;
            form.cycle_effort(true);
        }
        KeyCode::Char('E') if plain => {
            form.field = LaunchField::Effort;
            form.cycle_effort(false);
        }
        KeyCode::Char('h') if plain => form.cycle(-1),
        KeyCode::Char('l') if plain => form.cycle(1),
        KeyCode::Char('j') if plain => form.move_field(1),
        KeyCode::Char('k') if plain => form.move_field(-1),
        KeyCode::Char(' ') if form.field == LaunchField::Scope => form.toggle_scope(),
        KeyCode::Char('a') if form.field == LaunchField::Scope => form.toggle_all_scope(),
        _ => return FormOutcome::Stay,
    }
    if !matches!(key.code, KeyCode::Enter | KeyCode::Esc) && form.launched.is_none() {
        form.error = None;
    }
    FormOutcome::Stay
}

/// #4352: a key while the model dropdown is open, through the new-session
/// modal's dropdown handler (j/k, `/` filter, 1-9, Tab cycles the provider,
/// Enter picks, Esc closes). A pick sets the launch's provider and model.
/// Returns the dropdown's action so the caller can refresh discovery after
/// `ProviderCycled`.
pub fn handle_model_picker_key(
    form: &mut LaunchForm,
    key: KeyEvent,
    custom_providers: &[CustomProviderEntry],
    standard: bool,
) -> ModelDropdownAction {
    let Some(state) = form.model_dropdown.as_mut() else {
        return ModelDropdownAction::Ignored;
    };
    let action = handle_model_dropdown_key(state, &key, custom_providers, standard);
    match &action {
        ModelDropdownAction::Selected(model) => {
            let provider = state.provider;
            form.model_dropdown = None;
            form.select_model(provider, model.clone());
            if form.launched.is_none() {
                form.error = None;
            }
        }
        ModelDropdownAction::Dismissed => form.model_dropdown = None,
        _ => {}
    }
    action
}

/// #6972: a global manager's default first instruction over the projects
/// `names` (comma-joined). It points the seat at the playbook the daemon
/// serves from its own build, never at a harness skill file. The desktop
/// `defaultLaunchPrompt` (`desktop/src/managers-model.ts`) carries the same
/// text; a test keeps the two in step.
#[must_use]
pub fn global_manager_prompt(names: &str) -> String {
    format!(
        "You are the operator-appointed global manager for: {names}. Call AgentGetAuthorityCatalog to confirm your seat and {{\"playbook\": \"index\"}} for the daemon-served playbook, then report a short portfolio digest."
    )
}

/// #6965/#6972: a project manager's default first instruction for project
/// `name`; it fits the 80x24 launch form (#7031). Mirrored by the desktop
/// `defaultLaunchPrompt`.
#[must_use]
pub fn project_manager_prompt(name: &str) -> String {
    format!(
        "You are the operator-appointed project manager for {name}. Call AgentGetAuthorityCatalog to verify your seat and {{\"playbook\": \"index\"}} for the daemon-served playbook, then start the integrator loop."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn step_wraps_around_the_choices() {
        let values = [1, 2, 3];
        assert_eq!(step(&values, &2, 1), Some(3));
        assert_eq!(step(&values, &1, -1), Some(3));
        assert_eq!(step::<i32>(&[], &1, 1), None);
    }
}
