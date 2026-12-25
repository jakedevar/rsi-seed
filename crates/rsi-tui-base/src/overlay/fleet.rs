//! Fleet workspace state (#4228 slice 4): the filtered, sorted agent and group
//! rows. `rsi::overlay::fleet` re-exports it and keeps the key handlers.
use rsi_common::fleet::{FleetAgent, FleetGroup, FleetOverview};
use std::time::Instant;

#[derive(Debug, Default)]
pub struct FleetState {
    pub snapshot: Option<FleetOverview>,
    pub error: Option<String>,
    pub last_attempt: Option<Instant>,
    pub selected: usize,
    pub selected_group: usize,
    pub focus_groups: bool,
    pub group_sort: usize,
    pub filter: String,
    pub editing: bool,
    pub sorting: bool,
    pub group: usize,
    pub window: usize,
    pub sort: usize,
    pub reverse: bool,
    pub pending_y: bool,
}
impl FleetState {
    pub fn dimension(&self) -> &'static str {
        ["project", "provider", "model"][self.group]
    }
    pub fn sort_label(&self) -> &'static str {
        if self.focus_groups {
            ["group", "active", "tokens", "cost", "errors"][self.group_sort]
        } else {
            ["project", "provider", "model", "status", "context"][self.sort]
        }
    }
    pub fn agents(&self) -> Vec<&FleetAgent> {
        let mut rows: Vec<_> = self
            .snapshot
            .iter()
            .flat_map(|s| &s.agents)
            .filter(|a| {
                format!(
                    "{} {} {:?} {} {} {:?} {}",
                    a.project,
                    a.role,
                    a.session.provider,
                    a.session.model.as_deref().unwrap_or("Unknown"),
                    a.session.effort.as_deref().unwrap_or("default"),
                    a.session.status,
                    a.session.title.as_deref().unwrap_or(&a.session.query)
                )
                .to_lowercase()
                .contains(&self.filter.to_lowercase())
            })
            .collect();
        rows.sort_by(|a, b| {
            let order = match self.sort {
                0 => a.project.cmp(&b.project),
                1 => format!("{:?}", a.session.provider).cmp(&format!("{:?}", b.session.provider)),
                2 => a.session.model.cmp(&b.session.model),
                3 => format!("{:?}", a.session.status).cmp(&format!("{:?}", b.session.status)),
                _ => a
                    .session
                    .context_fill_pct
                    .partial_cmp(&b.session.context_fill_pct)
                    .unwrap_or(std::cmp::Ordering::Equal),
            }
            .then(a.session.id.cmp(&b.session.id));
            if self.reverse { order.reverse() } else { order }
        });
        rows
    }
    pub fn groups(&self) -> Vec<&FleetGroup> {
        let mut rows: Vec<_> = self
            .snapshot
            .iter()
            .flat_map(|s| &s.groups)
            .filter(|g| {
                g.dimension == self.dimension()
                    && g.label.to_lowercase().contains(&self.filter.to_lowercase())
            })
            .collect();
        rows.sort_by(|a, b| {
            let au = &a.windows[self.window];
            let bu = &b.windows[self.window];
            let order = match self.group_sort {
                0 => a.label.cmp(&b.label),
                1 => b.active.cmp(&a.active),
                2 => bu
                    .tokens_per_minute(300)
                    .total_cmp(&au.tokens_per_minute(300)),
                3 => bu.cost.total_cmp(&au.cost),
                _ => bu.error_pct().total_cmp(&au.error_pct()),
            }
            .then(a.key.cmp(&b.key));
            if self.reverse { order.reverse() } else { order }
        });
        rows
    }
    pub fn install(&mut self, snapshot: FleetOverview) {
        let id = self.agents().get(self.selected).map(|a| a.session.id);
        let group = self
            .groups()
            .get(self.selected_group)
            .map(|g| g.key.clone());
        self.snapshot = Some(snapshot);
        self.selected_group = group
            .and_then(|key| self.groups().iter().position(|g| g.key == key))
            .unwrap_or(self.selected_group)
            .min(self.groups().len().saturating_sub(1));
        self.error = None;
        self.selected = id
            .and_then(|id| self.agents().iter().position(|a| a.session.id == id))
            .unwrap_or(self.selected)
            .min(self.agents().len().saturating_sub(1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeZone, Utc};
    use rsi_common::{
        fleet::FleetUsage,
        types::{SessionKind, SessionProvider, SessionStatus},
    };
    use uuid::Uuid;

    fn snapshot() -> FleetOverview {
        let agents = [(2, "Beacon"), (1, "Atlas")]
            .into_iter()
            .map(|(id, project)| {
                let mut session = crate::test_support::baseline_session(
                    Uuid::from_u128(id),
                    SessionKind::Standard,
                );
                session.provider = if id == 1 {
                    SessionProvider::Codex
                } else {
                    SessionProvider::Claude
                };
                session.model = Some(if id == 1 { "alpha" } else { "zeta" }.into());
                session.status = if id == 1 {
                    SessionStatus::Running
                } else {
                    SessionStatus::Completed
                };
                session.context_fill_pct = Some(if id == 1 { 80.0 } else { 10.0 });
                session.title = Some(format!("Research {project}"));
                session.effort = Some("high".into());
                FleetAgent {
                    session,
                    project: project.into(),
                    role: "worker".into(),
                    turn_started_at: None,
                }
            })
            .collect();
        let groups = [("atlas", "Atlas", 1), ("beacon", "Beacon", 3)]
            .into_iter()
            .map(|(key, label, active)| FleetGroup {
                dimension: "project".into(),
                key: key.into(),
                label: label.into(),
                active,
                windows: std::array::from_fn(|window| FleetUsage {
                    invocations: 10,
                    errors: if key == "atlas" { 1 } else { 2 },
                    input: if (key == "atlas") == (window == 1) {
                        1000
                    } else {
                        100
                    },
                    cost: if (key == "atlas") == (window == 1) {
                        2.0
                    } else {
                        1.0
                    },
                    ..Default::default()
                }),
            })
            .collect();
        FleetOverview {
            as_of: Utc.with_ymd_and_hms(2026, 10, 5, 12, 0, 0).unwrap(),
            agents,
            groups,
            totals: Default::default(),
            plan_windows: vec![],
            plan_usage_by_role: vec![],
            agents_truncated: false,
            usage_truncated: false,
        }
    }
    fn ids(state: &FleetState) -> Vec<u128> {
        state
            .agents()
            .iter()
            .map(|agent| agent.session.id.as_u128())
            .collect()
    }
    fn keys(state: &FleetState) -> Vec<&str> {
        state
            .groups()
            .iter()
            .map(|group| group.key.as_str())
            .collect()
    }

    #[test]
    fn default_dimensions_and_focus_sort_labels_match_the_controls() {
        let mut state = FleetState::default();
        assert!(state.snapshot.is_none());
        assert!(state.agents().is_empty());
        assert!(state.groups().is_empty());
        assert_eq!(
            (state.selected, state.selected_group, state.window),
            (0, 0, 0)
        );
        for (index, dimension) in ["project", "provider", "model"].into_iter().enumerate() {
            state.group = index;
            assert_eq!(state.dimension(), dimension);
        }
        for (index, label) in ["project", "provider", "model", "status", "context"]
            .into_iter()
            .enumerate()
        {
            state.sort = index;
            assert_eq!(state.sort_label(), label);
        }
        state.focus_groups = true;
        for (index, label) in ["group", "active", "tokens", "cost", "errors"]
            .into_iter()
            .enumerate()
        {
            state.group_sort = index;
            assert_eq!(state.sort_label(), label);
        }
    }

    #[test]
    fn agent_filter_searches_identity_provider_status_and_optional_fallbacks() {
        let mut state = FleetState::default();
        state.install(snapshot());
        for filter in ["ATLAS", "ReSeArCh AtLaS", "CoDeX", "alpha", "running"] {
            state.filter = filter.into();
            assert_eq!(ids(&state), [1], "{filter}");
        }
        for filter in ["worker", "HIGH"] {
            state.filter = filter.into();
            assert_eq!(ids(&state), [1, 2]);
        }
        let agent = &mut state.snapshot.as_mut().unwrap().agents[0];
        agent.session.title = None;
        agent.session.query = "Query fallback".into();
        agent.session.model = None;
        agent.session.effort = None;
        for filter in ["QUERY FALLBACK", "unknown", "default"] {
            state.filter = filter.into();
            assert_eq!(ids(&state), [2], "{filter}");
        }
        state.filter = "unmatched filter".into();
        assert!(state.agents().is_empty());
    }

    #[test]
    fn agent_columns_sort_with_uuid_ties_and_reverse_the_complete_order() {
        let mut state = FleetState::default();
        state.install(snapshot());
        for (sort, expected) in [[1, 2], [2, 1], [1, 2], [2, 1], [2, 1]]
            .into_iter()
            .enumerate()
        {
            state.sort = sort;
            state.reverse = false;
            assert_eq!(ids(&state), expected, "sort {sort}");
            state.reverse = true;
            assert_eq!(ids(&state), expected.into_iter().rev().collect::<Vec<_>>());
        }
        let snapshot = state.snapshot.as_mut().unwrap();
        snapshot.agents[0].project = "Atlas".into();
        state.sort = 0;
        state.reverse = false;
        assert_eq!(ids(&state), [1, 2]);
        state.reverse = true;
        assert_eq!(ids(&state), [2, 1]);
        let snapshot = state.snapshot.as_mut().unwrap();
        snapshot.agents[0].session.context_fill_pct = None;
        state.sort = 4;
        state.reverse = false;
        assert_eq!(ids(&state), [2, 1]);
        // Unordered floating-point comparisons retain the UUID tie breaker.
        state.snapshot.as_mut().unwrap().agents[0]
            .session
            .context_fill_pct = Some(f64::NAN);
        assert_eq!(ids(&state), [1, 2]);
    }

    #[test]
    fn groups_filter_by_dimension_and_label_and_sort_the_selected_window() {
        let mut state = FleetState::default();
        let mut snapshot = snapshot();
        for (dimension, key) in [("provider", "codex"), ("model", "alpha")] {
            snapshot.groups.push(FleetGroup {
                dimension: dimension.into(),
                key: key.into(),
                label: key.into(),
                ..Default::default()
            });
        }
        state.install(snapshot);
        for (group, expected) in [
            (0, vec!["atlas", "beacon"]),
            (1, vec!["codex"]),
            (2, vec!["alpha"]),
        ] {
            state.group = group;
            assert_eq!(keys(&state), expected);
        }
        state.group = 0;
        state.filter = "ATLAS".into();
        assert_eq!(keys(&state), ["atlas"]);
        state.filter = "unmatched filter".into();
        assert!(state.groups().is_empty());
        state.filter.clear();
        for (sort, expected) in [
            (0, vec!["atlas", "beacon"]),
            (1, vec!["beacon", "atlas"]),
            (2, vec!["beacon", "atlas"]),
            (3, vec!["beacon", "atlas"]),
            (4, vec!["beacon", "atlas"]),
        ] {
            state.group_sort = sort;
            state.reverse = false;
            assert_eq!(keys(&state), expected, "sort {sort}");
            state.reverse = true;
            assert_eq!(keys(&state), expected.into_iter().rev().collect::<Vec<_>>());
        }
        state.reverse = false;
        state.window = 1;
        for sort in [2, 3] {
            state.group_sort = sort;
            assert_eq!(keys(&state), ["atlas", "beacon"]);
        }
        state.window = 2;
        assert_eq!(keys(&state), ["beacon", "atlas"]);
        let groups = &mut state.snapshot.as_mut().unwrap().groups;
        groups[1].active = groups[0].active;
        state.group_sort = 1;
        assert_eq!(keys(&state), ["atlas", "beacon"]);
        state.reverse = true;
        assert_eq!(keys(&state), ["beacon", "atlas"]);
    }

    #[test]
    fn install_preserves_session_and_group_keys_across_reordered_refresh() {
        let mut state = FleetState::default();
        state.install(snapshot());
        state.selected = 1;
        state.selected_group = 1;
        state.error = Some("Refresh failed".into());
        let attempt = Instant::now();
        state.last_attempt = Some(attempt);
        let mut next = snapshot();
        next.agents.reverse();
        next.groups.reverse();
        next.agents
            .iter_mut()
            .find(|a| a.session.id == Uuid::from_u128(2))
            .unwrap()
            .project = "Aardvark".into();
        next.groups
            .iter_mut()
            .find(|g| g.key == "beacon")
            .unwrap()
            .label = "Aardvark".into();
        state.install(next);
        assert_eq!((state.selected, state.selected_group), (0, 0));
        assert_eq!(
            state.agents()[state.selected].session.id,
            Uuid::from_u128(2)
        );
        assert_eq!(state.groups()[state.selected_group].key, "beacon");
        assert!(state.error.is_none());
        assert_eq!(state.last_attempt, Some(attempt));
    }

    #[test]
    fn install_clamps_missing_selections_and_handles_empty_filtered_results() {
        let mut state = FleetState::default();
        state.install(snapshot());
        state.selected = 1;
        state.selected_group = 1;
        let mut next = snapshot();
        next.agents.retain(|a| a.session.id == Uuid::from_u128(1));
        next.groups.retain(|g| g.key == "atlas");
        state.install(next);
        assert_eq!((state.selected, state.selected_group), (0, 0));
        assert_eq!(ids(&state), [1]);
        assert_eq!(keys(&state), ["atlas"]);
        state.filter = "beacon".into();
        state.selected = 99;
        state.selected_group = 99;
        state.install(snapshot());
        assert_eq!((state.selected, state.selected_group), (0, 0));
        assert_eq!(ids(&state), [2]);
        assert_eq!(keys(&state), ["beacon"]);
        let mut empty = snapshot();
        empty.agents.clear();
        empty.groups.clear();
        state.install(empty);
        assert_eq!((state.selected, state.selected_group), (0, 0));
        assert!(state.agents().is_empty());
        assert!(state.groups().is_empty());
        state.filter.clear();
        state.install(snapshot());
        assert_eq!(ids(&state), [1, 2]);
        assert_eq!(keys(&state), ["atlas", "beacon"]);
    }

    #[test]
    fn dimension_and_sort_label_follow_the_selected_indices() {
        let mut state = FleetState::default();
        assert_eq!(state.dimension(), "project");
        assert_eq!(state.sort_label(), "project");
        state.group = 2;
        state.sort = 4;
        assert_eq!(state.dimension(), "model");
        assert_eq!(state.sort_label(), "context");
        state.focus_groups = true;
        state.group_sort = 3;
        assert_eq!(state.sort_label(), "cost");
        assert!(state.agents().is_empty());
        assert!(state.groups().is_empty());
    }
}
