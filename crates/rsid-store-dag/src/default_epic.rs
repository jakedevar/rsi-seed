use super::Store;
use crate::error::{DaemonError, Result};
use rsi_common::harness_manager::{HarnessManagerConfigV1, HarnessManagerScopeModeV1};
use rsi_common::rpc::CreateContainerParams;
use rsi_common::types::{
    ContextUsageConfidence, Session, SessionKind, SessionProvider, SessionStatus,
};
use uuid::Uuid;

const DEFAULT_GROUP_NAME: &str = "Managed work";
const DEFAULT_GROUP_TAG: &str = "managed-work";
const DEFAULT_EPIC_NAME: &str = "Issue workers";
const DEFAULT_EPIC_TAG: &str = "issue-workers";

pub fn build_container_session(
    id: Uuid,
    params: CreateContainerParams,
    working_dir: std::path::PathBuf,
    normalized_tags: Vec<String>,
) -> Session {
    let now = chrono::Utc::now();
    Session {
        context_fill_pct: None,
        id,
        status: SessionStatus::Completed,
        session_kind: params.kind,
        provider: SessionProvider::default(),
        context_usage_confidence: ContextUsageConfidence::default(),
        rotation_depth: 0,
        retry_attempt: None,
        max_retries: None,
        created_at: now,
        updated_at: now,
        pinned_at: None,
        testing_needed_at: None,
        rotation_disabled_at: None,
        query: params.name.clone(),
        title: Some(params.name),
        agent_role: None,
        epic_spawn_ordinal: None,
        description: None,
        short_summary: None,
        working_dir,
        git_branch: None,
        model: None,
        claude_session_id: None,
        project_id: params.project_id,
        continued_from: None,
        tag: normalized_tags.first().cloned().unwrap_or_default(),
        tags: normalized_tags.clone(),
        parent_id: params.parent_id,
        lead_session_id: None,
        handoff_filepath: None,
        active_task: None,
        group_id: None,
        scheduled_job_id: None,
        stop_reason: None,
        cost_usd: None,
        duration_ms: None,
        num_turns: None,
        input_tokens: None,
        output_tokens: None,
        context_window: None,
        resolved_context_budget: None,
        usage_limit_hold_until: None,
        total_input_tokens: None,
        total_prompt_tokens: None,
        total_output_tokens: None,
        total_cache_creation_tokens: None,
        total_cache_read_tokens: None,
        daemon_input_tokens: None,
        daemon_output_tokens: None,
        pipeline_artifact: None,
        workflow_id: params.topology_id,
        workflow_id_override: None,
        pending_question: None,
        pending_archive: false,
        effort: None,
        issue_identifier: None,
        issue_url: None,
        issue_tracker_id: None,
        rating: None,
        harness_version_hash: None,
        test_passed: None,
        clippy_passed: None,
        turn_count: None,
        retry_count: None,
        approval_wait_ms: None,
        approval_started_at: None,
        work_time_ms: None,
        sandbox_kind: None,
        sandbox_root: None,
        sandbox_branch: None,
        sandbox_cleanup_state: None,
        is_eval: false,
        capability_class: None,
        topology_node_id: None,
        topology_iteration: 0,
        provider_cli_version: None,
        provider_capabilities: Vec::new(),
        thinking_tokens: None,
        service_tier: None,
        cache_creation_1h_tokens: None,
        cache_creation_5m_tokens: None,
        permission_denial_count: None,
        subagent_stats_json: None,
        queued_turn_count: None,
        terminal_reason: None,
        provider_model_mismatch: None,
    }
}

#[rsid_store_ext::store_ext(DefaultEpicStore)]
impl Store {
    pub fn manager_default_epic(
        &self,
        config: &HarnessManagerConfigV1,
        epic_id: Uuid,
    ) -> Result<Option<Vec<Session>>> {
        let project = config.project_id;
        // #8731: a selected scope is the operator's limit; any live Epic, delegated or paused, stays.
        if config.scope_mode != HarnessManagerScopeModeV1::Project
            || self.project_has_live_epic(project)?
        {
            return Ok(None);
        }
        let working_dir = self
            .get_project(project)?
            .and_then(|project| project.path)
            .unwrap_or_default();
        let container = |id, kind, name: &str, parent_id, tag: &str| {
            build_container_session(
                id,
                CreateContainerParams {
                    kind,
                    name: name.into(),
                    parent_id,
                    project_id: Some(project),
                    tags: vec![tag.into()],
                    topology_id: None,
                },
                working_dir.clone(),
                vec![tag.into()],
            )
        };
        let groups = self
            .conn
            .prepare(
                "SELECT id FROM sessions
                 WHERE project_id=?1 AND session_kind='Group' AND parent_id IS NULL
                   AND status NOT IN ('Archived','Deleted')
                 ORDER BY created_at, id",
            )?
            .query_map([project.to_string()], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut containers = Vec::new();
        let mut parent = None;
        for group in groups {
            let group = Uuid::parse_str(&group)
                .map_err(|_| DaemonError::InvalidParam("manager_invalid_stored_scope".into()))?;
            if self.manager_owns_epic_under(config, epic_id, group)? {
                parent = Some(group);
                break;
            }
        }
        let group = match parent {
            Some(group) => group,
            None => {
                let group = Uuid::new_v4();
                if !self.manager_owns_epic_under(config, epic_id, group)? {
                    return Ok(None);
                }
                containers.push(container(
                    group,
                    SessionKind::Group,
                    DEFAULT_GROUP_NAME,
                    None,
                    DEFAULT_GROUP_TAG,
                ));
                group
            }
        };
        containers.push(container(
            epic_id,
            SessionKind::Epic,
            DEFAULT_EPIC_NAME,
            Some(group),
            DEFAULT_EPIC_TAG,
        ));
        Ok(Some(containers))
    }

    fn project_has_live_epic(&self, project: Uuid) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sessions WHERE project_id=?1 AND session_kind='Epic'
             AND status NOT IN ('Archived','Deleted'))",
            [project.to_string()],
            |row| row.get(0),
        )?)
    }

    pub fn insert_containers_in_transaction(&self, containers: &[Session]) -> Result<()> {
        for session in containers {
            self.insert_session(session)?;
            for tag in &session.tags {
                self.conn.execute(
                    "INSERT INTO session_tags(session_id,tag) VALUES(?1,?2)",
                    rusqlite::params![session.id.to_string(), tag],
                )?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsi_common::harness_manager::ConfigureHarnessManagerRequestV1;
    use rsi_common::types::Project;
    use rsid_store::test_support::test_session;

    fn seat() -> (Store, HarnessManagerConfigV1) {
        let store = Store::open_in_memory().unwrap();
        let (project, manager) = (Uuid::new_v4(), Uuid::new_v4());
        let path = std::path::PathBuf::from("/tmp/default-epic");
        let now = chrono::Utc::now();
        store
            .insert_project(&Project {
                id: project,
                name: "Epic-less".into(),
                path: Some(path.clone()),
                description: None,
                color: Project::DEFAULT_COLOR.into(),
                context_files: None,
                created_at: now,
                updated_at: now,
            })
            .unwrap();
        let mut row = test_session(manager, path);
        row.project_id = Some(project);
        row.status = SessionStatus::Running;
        store.insert_session(&row).unwrap();
        let config = store
            .configure_harness_manager(&ConfigureHarnessManagerRequestV1 {
                group_ids: vec![],
                project_id: project,
                session_id: manager,
                epic_ids: None,
                expected_row_version: 0,
            })
            .unwrap();
        (store, config)
    }

    #[test]
    fn an_epicless_project_scope_gets_a_group_and_an_epic_once_8731() {
        let (store, config) = seat();
        let epic_id = Uuid::new_v4();
        let containers = store
            .manager_default_epic(&config, epic_id)
            .unwrap()
            .unwrap();
        let [group, epic] = containers.as_slice() else {
            panic!("expected a Group and an Epic: {containers:?}");
        };
        assert_eq!(group.session_kind, SessionKind::Group);
        assert_eq!((epic.id, epic.parent_id), (epic_id, Some(group.id)));

        store.insert_containers_in_transaction(&containers).unwrap();

        let stored = store.get_session(epic_id).unwrap().unwrap();
        assert_eq!(stored.tags, vec![DEFAULT_EPIC_TAG.to_owned()]);
        let scope = store
            .get_harness_manager(config.project_id)
            .unwrap()
            .unwrap();
        assert_eq!(scope.epic_ids, vec![epic_id]);
        assert!(
            store
                .manager_default_epic(&config, Uuid::new_v4())
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn a_live_root_group_is_reused_and_a_selected_scope_is_not_provisioned_8731() {
        let (store, mut config) = seat();
        let mut group = test_session(Uuid::new_v4(), "/tmp/default-epic".into());
        group.project_id = Some(config.project_id);
        group.session_kind = SessionKind::Group;
        store.insert_session(&group).unwrap();

        let containers = store
            .manager_default_epic(&config, Uuid::new_v4())
            .unwrap()
            .unwrap();
        assert_eq!(containers.len(), 1);
        assert_eq!(containers[0].parent_id, Some(group.id));

        config.scope_mode = HarnessManagerScopeModeV1::Selected;
        assert!(
            store
                .manager_default_epic(&config, Uuid::new_v4())
                .unwrap()
                .is_none()
        );
    }
}
