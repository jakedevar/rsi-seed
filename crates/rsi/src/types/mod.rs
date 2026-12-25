//! TUI-local types (not shared with daemon).

pub mod row;
pub mod session_inspector;

pub use row::{
    ContextCell, CostCell, ModelCell, ProjectCell, SessionRowViewModel, TimeCell,
    compute_session_row,
};
pub use rsi_tui_base::types::*;
pub use session_inspector::{
    FailureEvidenceSource, InspectorDescendant, InspectorSignal, SessionInspectorBody,
    SessionInspectorViewModel, SessionRuntimeFacts, WaitingRequirement, compute_session_inspector,
    usage_limit_reset_text, usage_limit_stop_label,
};

// === Notification System ===

#[cfg(test)]
mod tests {
    use super::*;
    use rsi_common::types::ContextUsageConfidence;

    #[test]
    fn settings_state_and_storage_reexports_share_base_identity() {
        use crate::settings_staging::{
            LocalPref, LocalPrefLive, PendingSettings, PendingSettingsLive, StagedValue,
        };
        use rsi_tui_base::{settings_staging as base_staging, types as base};
        let mut state: SettingsState = base::SettingsState::default();
        let pending: &mut PendingSettings = &mut state.pending;
        let pref: LocalPref = base_staging::LocalPref::SubmitOnEnter;
        let real = crate::settings::UserSettings::default();
        let live = pref.read(&real).staged();
        let next = match live {
            StagedValue::Bool(on) => StagedValue::Bool(!on),
            _ => unreachable!(),
        };
        pending.stage_local(pref, next, &real);
        let base_pending: &base_staging::PendingSettings = pending;
        assert_eq!(base_pending.local_staged(pref), Some(next));
        assert_eq!(pending.count(&[], &real), 1);
        let navigation: SettingsNavigation = state.navigation();
        let base_navigation: base::SettingsNavigation =
            serde_json::from_value(serde_json::to_value(navigation).unwrap()).unwrap();
        let restored: SettingsState = base::SettingsState::from_navigation(base_navigation);
        assert_eq!(restored.section, state.section);
        assert!(restored.pending.is_empty());
    }

    // Relocated from the deleted `ui::vitals` module (ST-DEADCODE). These pin the
    // live `compute_recent_files` helper, whose only test coverage previously
    // lived in that dead UI module.
    mod data_helpers {
        use chrono::Utc;
        use rsi_common::types::{ConversationEvent, EventType};

        fn make_event(seq: i32, ev_type: EventType, tool_name: Option<&str>) -> ConversationEvent {
            ConversationEvent {
                id: 0,
                session_id: uuid::Uuid::nil(),
                sequence: seq,
                event_type: ev_type,
                role: None,
                content: String::new(),
                created_at: Utc::now(),
                tool_name: tool_name.map(String::from),
                tool_input: None,
                offload_id: None,
                tool_use_id: None,
                metadata: None,
            }
        }

        #[test]
        fn compute_recent_files_returns_distinct_newest_first() {
            use crate::types::{RECENT_FILES_CAP, compute_recent_files};
            use serde_json::json;
            use std::path::PathBuf;

            fn ev_with_path(seq: i32, tool: &str, path: &str) -> ConversationEvent {
                let mut e = make_event(seq, EventType::ToolUse, Some(tool));
                e.tool_input = Some(Box::new(json!({ "file_path": path })));
                e
            }

            let events = vec![
                ev_with_path(1, "Read", "/a.rs"),
                ev_with_path(2, "Edit", "/b.rs"),
                ev_with_path(3, "Edit", "/a.rs"), // duplicate of /a.rs (older)
                ev_with_path(4, "Write", "/c.rs"),
                ev_with_path(5, "MultiEdit", "/d.rs"),
                ev_with_path(6, "Read", "/e.rs"),
                ev_with_path(7, "Read", "/f.rs"),
                ev_with_path(8, "Read", "/g.rs"),
                ev_with_path(9, "Read", "/h.rs"),
                ev_with_path(10, "Read", "/i.rs"),
                ev_with_path(11, "Read", "/j.rs"),
            ];
            let files = compute_recent_files(&events);
            assert_eq!(files.len(), RECENT_FILES_CAP);
            // /a.rs appears once at its latest occurrence (seq 3); /b.rs is
            // the tenth distinct file and falls beyond the nine bindings.
            assert_eq!(
                files,
                ["j", "i", "h", "g", "f", "e", "d", "c", "a"]
                    .map(|stem| PathBuf::from(format!("/{stem}.rs")))
            );
            assert_eq!(files[5], PathBuf::from("/e.rs")); // gf6
            assert_eq!(files[8], PathBuf::from("/a.rs")); // gf9
        }

        #[test]
        fn compute_recent_files_ignores_non_file_tools() {
            use crate::types::compute_recent_files;
            use serde_json::json;

            let mut bash_ev = make_event(1, EventType::ToolUse, Some("Bash"));
            bash_ev.tool_input = Some(Box::new(json!({ "command": "ls" })));
            let mut grep_ev = make_event(2, EventType::ToolUse, Some("Grep"));
            grep_ev.tool_input = Some(Box::new(json!({ "pattern": "foo", "path": "/x.rs" })));

            let files = compute_recent_files(&[bash_ev, grep_ev]);
            assert!(files.is_empty(), "non-file tools should be ignored");
        }
    }

    #[test]
    fn test_session_state_system_events_default_hidden() {
        let session = rsi_common::types::Session {
            context_fill_pct: None,
            id: uuid::Uuid::new_v4(),
            provider: rsi_common::types::SessionProvider::Claude,
            claude_session_id: None,
            query: "test".to_string(),
            title: None,
            agent_role: None,
            epic_spawn_ordinal: None,
            description: None,
            short_summary: None,
            pending_question: None,
            pending_archive: false,
            working_dir: std::path::PathBuf::from("/tmp"),
            git_branch: None,
            status: rsi_common::types::SessionStatus::Running,
            project_id: None,
            session_kind: rsi_common::types::SessionKind::Standard,
            pinned_at: None,
            testing_needed_at: None,
            rotation_disabled_at: None,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            cost_usd: None,
            duration_ms: None,
            num_turns: None,
            model: None,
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
            stop_reason: None,
            context_usage_confidence: ContextUsageConfidence::default(),
            continued_from: None,
            handoff_filepath: None,
            active_task: None,
            group_id: None,
            scheduled_job_id: None,
            pipeline_artifact: None,
            workflow_id: None,
            workflow_id_override: None,
            rotation_depth: 0,
            retry_attempt: None,
            max_retries: None,
            daemon_input_tokens: None,
            daemon_output_tokens: None,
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
            work_time_ms: None,
            approval_started_at: None,
            sandbox_kind: None,
            sandbox_root: None,
            sandbox_branch: None,
            sandbox_cleanup_state: None,
            tag: String::new(),
            tags: Vec::new(),
            parent_id: None,
            lead_session_id: None,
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
        };
        // Cold-start seeding is display-only: SessionState::new copies the
        // daemon-stamped `context_fill_pct` into the live counter verbatim and
        // never recomputes pct from token/window fields.
        let mut seeded = session.clone();
        seeded.context_fill_pct = Some(63.0);
        let seeded_state = SessionState::new(seeded);
        assert_eq!(
            seeded_state.live_context_pct,
            Some(63.0),
            "SessionState::new must seed live_context_pct from session.context_fill_pct"
        );

        // Absent daemon value → blank bar (no TUI-side fallback computation).
        let mut blank = session.clone();
        blank.context_fill_pct = None;
        blank.total_input_tokens = Some(100_000);
        blank.context_window = Some(200_000);
        let blank_state = SessionState::new(blank);
        assert_eq!(
            blank_state.live_context_pct, None,
            "TUI must not derive pct from token/window fields when the daemon value is absent"
        );

        let state = SessionState::new(session);
        assert!(
            !state.show_system_events,
            "system events should be hidden by default"
        );
    }

    #[test]
    fn test_split_node_serde_roundtrip() {
        let tree = SplitNode::Split {
            direction: SplitDirection::Vertical,
            first: Box::new(SplitNode::Leaf {
                pane: Pane::SessionList {
                    selected_index: 2,
                    selected_session: Some(uuid::Uuid::nil()),
                    scroll_offset: 0,
                    active_zone: Default::default(),
                    archive_selected_index: 0,
                    jobs_selected_index: 0,
                },
                id: PaneId(0),
            }),
            second: Box::new(SplitNode::Split {
                direction: SplitDirection::Horizontal,
                first: Box::new(SplitNode::Leaf {
                    pane: Pane::SessionDetail {
                        session_id: uuid::Uuid::nil(),
                    },
                    id: PaneId(1),
                }),
                second: Box::new(SplitNode::Leaf {
                    pane: Pane::SessionList {
                        selected_index: 0,
                        selected_session: None,
                        scroll_offset: 0,
                        active_zone: Default::default(),
                        archive_selected_index: 0,
                        jobs_selected_index: 0,
                    },
                    id: PaneId(2),
                }),
                id: PaneId(3),
            }),
            id: PaneId(4),
        };

        let json = serde_json::to_string(&tree).unwrap();
        let deserialized: SplitNode = serde_json::from_str(&json).unwrap();

        // Verify structure preserved
        assert_eq!(deserialized.leaf_ids().len(), 3);
        assert_eq!(deserialized.id(), PaneId(4));
        assert!(deserialized.find_pane(PaneId(1)).is_some());
    }

    #[test]
    fn test_tab_serde_with_project_id() {
        let project_id = uuid::Uuid::new_v4();
        let tab = Tab {
            name: "test".to_string(),
            session_list_state: Tab::default_session_list_state(),
            layout: SplitNode::Leaf {
                pane: Pane::SessionList {
                    selected_index: 0,
                    selected_session: None,
                    scroll_offset: 0,
                    active_zone: Default::default(),
                    archive_selected_index: 0,
                    jobs_selected_index: 0,
                },
                id: PaneId(0),
            },
            focused_pane: PaneId(0),
            project_id: Some(project_id),
            detail_split_offset: 0,
            layout_x_offset_adj: 0,
            session_list_width_pct: 0,
            descent_path: Vec::new(),
            bottom_focus_target: BottomZone::Off,
            mini_dag_focus: None,
        };

        let json = serde_json::to_string(&tab).unwrap();
        let restored: Tab = serde_json::from_str(&json).unwrap();
        assert_eq!(restored.project_id, Some(project_id));
    }

    #[test]
    fn test_tab_serde_backward_compat_no_project_id() {
        // Old state without project_id field should deserialize to None
        let json = r#"{"name":"[1]","layout":{"Leaf":{"pane":{"SessionList":{"selected_index":0,"selected_session":null}},"id":0}},"focused_pane":0}"#;
        let tab: Tab = serde_json::from_str(json).unwrap();
        assert_eq!(tab.project_id, None);
        assert_eq!(tab.name, "[1]");
    }

    // ========================
    // IndentStyle detection tests
    // ========================

    #[test]
    fn test_detect_indent_style_tabs() {
        let lines: Vec<String> = vec![
            "fn main() {".into(),
            "\tprintln!(\"hello\");".into(),
            "\tif true {".into(),
            "\t\tdo_thing();".into(),
            "\t}".into(),
            "}".into(),
        ];
        let style = detect_indent_style(&lines, 100);
        assert_eq!(
            style,
            IndentStyle {
                use_tabs: true,
                width: 4
            }
        );
    }

    #[test]
    fn test_detect_indent_style_2_spaces() {
        let lines: Vec<String> = vec![
            "fn main() {".into(),
            "  let x = 1;".into(),
            "  if true {".into(),
            "    do_thing();".into(),
            "  }".into(),
            "}".into(),
        ];
        let style = detect_indent_style(&lines, 100);
        assert_eq!(
            style,
            IndentStyle {
                use_tabs: false,
                width: 2
            }
        );
    }

    #[test]
    fn test_detect_indent_style_4_spaces() {
        let lines: Vec<String> = vec![
            "fn main() {".into(),
            "    let x = 1;".into(),
            "    if true {".into(),
            "        do_thing();".into(),
            "    }".into(),
            "}".into(),
        ];
        let style = detect_indent_style(&lines, 100);
        assert_eq!(
            style,
            IndentStyle {
                use_tabs: false,
                width: 4
            }
        );
    }

    #[test]
    fn test_detect_indent_style_empty_file() {
        let lines: Vec<String> = vec!["".into()];
        let style = detect_indent_style(&lines, 100);
        assert_eq!(style, IndentStyle::default());
    }

    #[test]
    fn test_detect_indent_style_no_indentation() {
        let lines: Vec<String> = vec!["hello".into(), "world".into()];
        let style = detect_indent_style(&lines, 100);
        assert_eq!(style, IndentStyle::default());
    }
}

#[cfg(test)]
mod graph_view_origin_tests {
    use super::*;
    use uuid::Uuid;

    #[test]
    fn graph_view_origin_serde_backward_compat_and_round_trip() {
        // (a) Backward-compat: a GraphDraft serialized WITHOUT a `view_origin`
        // key must still deserialize, defaulting the field to AuthoredWorkflow.
        let workflow = rsi_graph::format::WorkflowDefinition::new("v1-view-origin-test");
        let draft = GraphDraft::new(workflow, None, None);

        let mut value = serde_json::to_value(&draft).expect("serialize GraphDraft to value");
        let removed = value
            .as_object_mut()
            .expect("GraphDraft serializes as a JSON object")
            .remove("view_origin");
        assert!(
            removed.is_some(),
            "serialized GraphDraft must contain a view_origin key to strip",
        );
        let legacy: GraphDraft =
            serde_json::from_value(value).expect("deserialize GraphDraft missing view_origin");
        assert_eq!(
            legacy.view_origin,
            GraphViewOrigin::AuthoredWorkflow,
            "a missing view_origin key must default to AuthoredWorkflow",
        );

        // (b) Every GraphViewOrigin variant round-trips through serde_json.
        let topology_id = Uuid::from_u128(1);
        let recursive_graph_id = Uuid::from_u128(2);
        for origin in [
            GraphViewOrigin::AuthoredWorkflow,
            GraphViewOrigin::BridgedTopology { topology_id },
            GraphViewOrigin::BridgedRecursive { recursive_graph_id },
        ] {
            let json = serde_json::to_string(&origin).expect("serialize GraphViewOrigin");
            let round: GraphViewOrigin =
                serde_json::from_str(&json).expect("deserialize GraphViewOrigin");
            assert_eq!(
                origin, round,
                "GraphViewOrigin variant must round-trip: {}",
                json
            );
        }

        // (c) A default-constructed GraphDraft (and the enum default) is
        // AuthoredWorkflow, preserving today's behavior byte-for-byte.
        assert_eq!(draft.view_origin, GraphViewOrigin::AuthoredWorkflow);
        assert_eq!(
            GraphViewOrigin::default(),
            GraphViewOrigin::AuthoredWorkflow
        );
    }
}
