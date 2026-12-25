use super::*;
use rsi_common::issue_workspace::IssueWorkspaceErrorV1;
use rsi_common::types::{NewIssue, Project};
use rsid_store::store::d04_test_project_id;

fn make_test_project(name: &str) -> Project {
    Project {
        id: Uuid::new_v4(),
        name: name.to_string(),
        path: None,
        description: None,
        color: Project::DEFAULT_COLOR.to_string(),
        context_files: None,
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
    }
}

fn make_new_issue(title: &str) -> NewIssue {
    NewIssue {
        project_id: d04_test_project_id(),
        title: title.to_string(),
        body: String::new(),
        priority: None,
        labels: Vec::new(),
        created_by_session_id: None,
        assignee: None,
        idea_id: None,
        source_event_id: None,
        source_finding_ref: None,
    }
}
fn issue_workspace_page_request(project_id: Uuid) -> ListIssuesPageRequestV1 {
    ListIssuesPageRequestV1 {
        project_id,
        statuses: Vec::new(),
        priorities: Vec::new(),
        readiness: IssueWorkspaceReadinessFilterV1::Any,
        assignee: None,
        unassigned: false,
        labels_all: Vec::new(),
        labels_any: Vec::new(),
        provenance: Vec::new(),
        query: None,
        archive: rsi_common::types::IssueArchiveFilterV1::Active,
        sort: IssueWorkspaceSortV1::DisplayNumberAsc,
        direction: PageDirectionV1::Forward,
        cursor: None,
        limit: 2,
        initiative_id: None,
    }
}

#[test]
fn issue_workspace_search_matches_number_title_labels_and_body() {
    let store = Store::open_in_memory().unwrap();
    let project_id = d04_test_project_id();
    let target = store
        .create_issue(&NewIssue {
            title: "Cache warmup".into(),
            labels: vec!["operator-request".into()],
            ..make_new_issue("unused")
        })
        .unwrap();
    let mention = store
        .create_issue(&NewIssue {
            title: "Unrelated".into(),
            body: format!("see issue {} for the cache", target.display_number),
            ..make_new_issue("unused")
        })
        .unwrap();
    let closed = store
        .update_issue_status(target.id, IssueStatus::Closed)
        .unwrap();
    assert_eq!(closed.status, IssueStatus::Closed);

    let search = |query: &str| {
        store
            .list_issue_workspace_page(&ListIssuesPageRequestV1 {
                query: Some(query.to_string()),
                archive: rsi_common::types::IssueArchiveFilterV1::All,
                limit: 64,
                ..issue_workspace_page_request(project_id)
            })
            .unwrap()
            .rows
            .into_iter()
            .map(|row| row.issue.id)
            .collect::<Vec<_>>()
    };

    assert_eq!(
        search(&format!("#{}", target.display_number)),
        vec![target.id]
    );
    assert_eq!(
        search(&target.display_number.to_string()),
        vec![target.id, mention.id]
    );
    assert_eq!(search("operator-request"), vec![target.id]);
    assert_eq!(search("warmup"), vec![target.id]);
    assert_eq!(search("for the cache"), vec![mention.id]);
    assert!(search("#99999").is_empty());
}

#[test]
fn issue_workspace_labels_any_keeps_issues_carrying_one_of_the_labels() {
    let store = Store::open_in_memory().unwrap();
    let project_id = d04_test_project_id();
    let make = |title: &str, labels: &[&str]| {
        store
            .create_issue(&NewIssue {
                title: title.into(),
                labels: labels.iter().map(|label| label.to_string()).collect(),
                ..make_new_issue("unused")
            })
            .unwrap()
    };
    let request = make("Operator asked", &["operator-request", "tui"]);
    let decision = make("Operator must decide", &["operator-decision"]);
    let _other = make("Plain bug", &["bug"]);
    let _unlabeled = make("No labels", &[]);

    let page = store
        .list_issue_workspace_page(&ListIssuesPageRequestV1 {
            labels_any: vec!["operator-request".into(), "operator-decision".into()],
            limit: 64,
            ..issue_workspace_page_request(project_id)
        })
        .unwrap();
    assert_eq!(
        page.rows.iter().map(|row| row.issue.id).collect::<Vec<_>>(),
        vec![request.id, decision.id]
    );
    let narrowed = store
        .list_issue_workspace_page(&ListIssuesPageRequestV1 {
            labels_any: vec!["operator-request".into(), "operator-decision".into()],
            labels_all: vec!["tui".into()],
            limit: 64,
            ..issue_workspace_page_request(project_id)
        })
        .unwrap();
    assert_eq!(
        narrowed
            .rows
            .iter()
            .map(|row| row.issue.id)
            .collect::<Vec<_>>(),
        vec![request.id]
    );
}

fn issue_workspace_cursor_for_test(
    issue: &Issue,
    sort: IssueWorkspaceSortV1,
) -> IssueWorkspaceCursorV1 {
    match sort {
        IssueWorkspaceSortV1::UpdatedDesc => IssueWorkspaceCursorV1::UpdatedDesc {
            updated_at: issue.updated_at,
            display_number: issue.display_number,
            issue_id: issue.id,
        },
        IssueWorkspaceSortV1::DisplayNumberAsc => IssueWorkspaceCursorV1::DisplayNumberAsc {
            display_number: issue.display_number,
            issue_id: issue.id,
        },
        IssueWorkspaceSortV1::PriorityAsc => IssueWorkspaceCursorV1::PriorityAsc {
            priority: issue.priority,
            display_number: issue.display_number,
            issue_id: issue.id,
        },
    }
}

fn issue_workspace_cursor_with_issue_id(
    cursor: &IssueWorkspaceCursorV1,
    issue_id: Uuid,
) -> IssueWorkspaceCursorV1 {
    match cursor {
        IssueWorkspaceCursorV1::UpdatedDesc {
            updated_at,
            display_number,
            ..
        } => IssueWorkspaceCursorV1::UpdatedDesc {
            updated_at: *updated_at,
            display_number: *display_number,
            issue_id,
        },
        IssueWorkspaceCursorV1::DisplayNumberAsc { display_number, .. } => {
            IssueWorkspaceCursorV1::DisplayNumberAsc {
                display_number: *display_number,
                issue_id,
            }
        }
        IssueWorkspaceCursorV1::PriorityAsc {
            priority,
            display_number,
            ..
        } => IssueWorkspaceCursorV1::PriorityAsc {
            priority: *priority,
            display_number: *display_number,
            issue_id,
        },
    }
}

fn tamper_issue_workspace_cursor(cursor: &IssueWorkspaceCursorV1) -> IssueWorkspaceCursorV1 {
    match cursor {
        IssueWorkspaceCursorV1::UpdatedDesc {
            updated_at,
            display_number,
            issue_id,
        } => IssueWorkspaceCursorV1::UpdatedDesc {
            updated_at: *updated_at + chrono::Duration::seconds(1),
            display_number: *display_number,
            issue_id: *issue_id,
        },
        IssueWorkspaceCursorV1::DisplayNumberAsc {
            display_number,
            issue_id,
        } => IssueWorkspaceCursorV1::DisplayNumberAsc {
            display_number: display_number + 1_000,
            issue_id: *issue_id,
        },
        IssueWorkspaceCursorV1::PriorityAsc {
            priority,
            display_number,
            issue_id,
        } => IssueWorkspaceCursorV1::PriorityAsc {
            priority: match priority {
                Some(1) => Some(2),
                Some(_) => Some(1),
                None => Some(1),
            },
            display_number: *display_number,
            issue_id: *issue_id,
        },
    }
}

#[test]
fn issue_workspace_pages_are_bounded_stable_and_project_scoped() {
    let store = Store::open_in_memory().unwrap();
    let project_id = d04_test_project_id();
    let visible = [
        store
            .create_issue(&NewIssue {
                title: "Workspace alpha".into(),
                priority: Some(2),
                labels: vec!["workspace".into()],
                assignee: Some("jake".into()),
                ..make_new_issue("unused")
            })
            .unwrap(),
        store
            .create_issue(&NewIssue {
                title: "Workspace beta".into(),
                priority: Some(1),
                labels: vec!["workspace".into(), "beta".into()],
                ..make_new_issue("unused")
            })
            .unwrap(),
        store
            .create_issue(&NewIssue {
                title: "Workspace gamma".into(),
                priority: None,
                labels: vec!["workspace".into()],
                ..make_new_issue("unused")
            })
            .unwrap(),
    ];
    let other_project = make_test_project("Issue workspace other project");
    store.insert_project(&other_project).unwrap();
    let hidden = store
        .create_issue(&NewIssue {
            project_id: other_project.id,
            title: "Other project issue".into(),
            ..make_new_issue("unused")
        })
        .unwrap();

    let first = store
        .list_issue_workspace_page(&issue_workspace_page_request(project_id))
        .unwrap();
    assert_eq!(
        first
            .rows
            .iter()
            .map(|row| (row.issue.id, row.issue.title.as_str()))
            .collect::<Vec<_>>(),
        vec![
            (visible[0].id, "Workspace alpha"),
            (visible[1].id, "Workspace beta")
        ]
    );
    assert!(first.previous_cursor.is_none());
    assert!(first.next_cursor.is_some());

    let mut second_request = issue_workspace_page_request(project_id);
    second_request.cursor = first.next_cursor.clone();
    let second = store.list_issue_workspace_page(&second_request).unwrap();
    assert_eq!(
        second
            .rows
            .iter()
            .map(|row| row.issue.id)
            .collect::<Vec<_>>(),
        vec![visible[2].id]
    );
    assert!(second.previous_cursor.is_some());
    assert!(second.next_cursor.is_none());

    let mut previous_request = issue_workspace_page_request(project_id);
    previous_request.direction = PageDirectionV1::Backward;
    previous_request.cursor = second.previous_cursor;
    let previous = store.list_issue_workspace_page(&previous_request).unwrap();
    assert_eq!(
        previous
            .rows
            .iter()
            .map(|row| row.issue.id)
            .collect::<Vec<_>>(),
        vec![visible[0].id, visible[1].id]
    );

    let foreign = store
        .get_issue_workspace_in_project(&GetIssueInProjectRequestV1 {
            project_id,
            issue_id: hidden.id,
        })
        .unwrap_err();
    assert_eq!(
        issue_workspace_error_code(foreign).code,
        IssueWorkspaceErrorCodeV1::NotFoundInProject
    );
    let missing = store
        .get_issue_workspace_in_project(&GetIssueInProjectRequestV1 {
            project_id,
            issue_id: Uuid::new_v4(),
        })
        .unwrap();
    assert_eq!(missing, None);
    let selected = store
        .get_issue_workspace_in_project(&GetIssueInProjectRequestV1 {
            project_id,
            issue_id: visible[1].id,
        })
        .unwrap()
        .unwrap();
    assert_eq!(selected.issue.title, "Workspace beta");
    assert_eq!(selected.issue.labels, vec!["workspace", "beta"]);
}

#[test]
fn issue_workspace_local_cursors_authenticate_project_uuid_and_all_sort_tuples() {
    let store = Store::open_in_memory().unwrap();
    let project_id = d04_test_project_id();
    let visible = [
        store
            .create_issue(&NewIssue {
                title: "Cursor alpha identity".into(),
                priority: Some(3),
                ..make_new_issue("unused")
            })
            .unwrap(),
        store
            .create_issue(&NewIssue {
                title: "Cursor beta identity".into(),
                priority: Some(1),
                ..make_new_issue("unused")
            })
            .unwrap(),
        store
            .create_issue(&NewIssue {
                title: "Cursor gamma identity".into(),
                priority: None,
                ..make_new_issue("unused")
            })
            .unwrap(),
    ];
    let foreign_project = make_test_project("Cursor foreign project");
    store.insert_project(&foreign_project).unwrap();
    let foreign = store
        .create_issue(&NewIssue {
            project_id: foreign_project.id,
            title: "Foreign cursor identity".into(),
            priority: Some(2),
            ..make_new_issue("unused")
        })
        .unwrap();

    for sort in [
        IssueWorkspaceSortV1::UpdatedDesc,
        IssueWorkspaceSortV1::DisplayNumberAsc,
        IssueWorkspaceSortV1::PriorityAsc,
    ] {
        let mut first_request = issue_workspace_page_request(project_id);
        first_request.sort = sort;
        first_request.limit = 1;
        let first = store.list_issue_workspace_page(&first_request).unwrap();
        assert_eq!(first.rows.len(), 1);
        let forward_cursor = first.next_cursor.clone().expect("server forward cursor");

        let mut second_request = first_request.clone();
        second_request.cursor = Some(forward_cursor.clone());
        let second = store.list_issue_workspace_page(&second_request).unwrap();
        assert_eq!(second.rows.len(), 1);
        let backward_cursor = second
            .previous_cursor
            .clone()
            .expect("server backward cursor");
        let mut backward_request = first_request.clone();
        backward_request.direction = PageDirectionV1::Backward;
        backward_request.cursor = Some(backward_cursor);
        let backward = store.list_issue_workspace_page(&backward_request).unwrap();
        assert_eq!(
            backward
                .rows
                .iter()
                .map(|row| (row.issue.id, row.issue.title.as_str()))
                .collect::<Vec<_>>(),
            first
                .rows
                .iter()
                .map(|row| (row.issue.id, row.issue.title.as_str()))
                .collect::<Vec<_>>()
        );

        let mut tampered_request = first_request.clone();
        tampered_request.cursor = Some(tamper_issue_workspace_cursor(&forward_cursor));
        assert_eq!(
            issue_workspace_error_code(
                store
                    .list_issue_workspace_page(&tampered_request)
                    .unwrap_err()
            )
            .code,
            IssueWorkspaceErrorCodeV1::StaleCursor
        );

        let boundary_id = match &forward_cursor {
            IssueWorkspaceCursorV1::UpdatedDesc { issue_id, .. }
            | IssueWorkspaceCursorV1::DisplayNumberAsc { issue_id, .. }
            | IssueWorkspaceCursorV1::PriorityAsc { issue_id, .. } => *issue_id,
        };
        let mismatched_id = visible
            .iter()
            .find(|issue| issue.id != boundary_id)
            .unwrap()
            .id;
        let mut mismatched_request = first_request.clone();
        mismatched_request.cursor = Some(issue_workspace_cursor_with_issue_id(
            &forward_cursor,
            mismatched_id,
        ));
        assert_eq!(
            issue_workspace_error_code(
                store
                    .list_issue_workspace_page(&mismatched_request)
                    .unwrap_err()
            )
            .code,
            IssueWorkspaceErrorCodeV1::StaleCursor
        );

        let mut foreign_request = first_request;
        foreign_request.cursor = Some(issue_workspace_cursor_for_test(&foreign, sort));
        assert_eq!(
            issue_workspace_error_code(
                store
                    .list_issue_workspace_page(&foreign_request)
                    .unwrap_err()
            )
            .code,
            IssueWorkspaceErrorCodeV1::StaleCursor
        );
    }
}

#[test]
fn issue_workspace_projects_authoritative_readiness_dependencies_and_events() {
    let store = Store::open_in_memory().unwrap();
    let project_id = d04_test_project_id();
    let dependent = store
        .create_issue(&NewIssue {
            title: "Workspace dependent".into(),
            labels: vec!["graph".into()],
            ..make_new_issue("unused")
        })
        .unwrap();
    let blocker = store
        .create_issue(&NewIssue {
            title: "Workspace blocker".into(),
            labels: vec!["graph".into()],
            ..make_new_issue("unused")
        })
        .unwrap();
    store.add_issue_dep(dependent.id, blocker.id).unwrap();

    let page = store
        .list_issue_workspace_page(&ListIssuesPageRequestV1 {
            readiness: IssueWorkspaceReadinessFilterV1::Blocked,
            labels_all: vec!["graph".into()],
            limit: 64,
            ..issue_workspace_page_request(project_id)
        })
        .unwrap();
    assert_eq!(page.rows.len(), 1);
    assert_eq!(page.rows[0].issue.id, dependent.id);
    assert_eq!(page.rows[0].readiness, IssueWorkspaceReadinessV1::Blocked);
    assert_eq!(page.rows[0].open_blocker_count, 1);

    let blocked_by = store
        .list_issue_workspace_dependencies(&ListIssueDependenciesRequestV1 {
            project_id,
            issue_id: dependent.id,
            direction: IssueDependencyDirectionV1::BlockedBy,
            page_direction: PageDirectionV1::Forward,
            cursor: None,
            limit: 64,
        })
        .unwrap();
    assert_eq!(blocked_by.items.len(), 1);
    assert_eq!(blocked_by.items[0].dependency.issue_id, dependent.id);
    assert_eq!(blocked_by.items[0].related_issue.id, blocker.id);
    assert_eq!(blocked_by.items[0].related_issue.title, "Workspace blocker");

    let blocks = store
        .list_issue_workspace_dependencies(&ListIssueDependenciesRequestV1 {
            project_id,
            issue_id: blocker.id,
            direction: IssueDependencyDirectionV1::Blocks,
            page_direction: PageDirectionV1::Forward,
            cursor: None,
            limit: 64,
        })
        .unwrap();
    assert_eq!(blocks.items[0].related_issue.id, dependent.id);

    let events = store
        .list_issue_workspace_events(&ListIssueEventsV2RequestV1 {
            project_id,
            issue_id: dependent.id,
            after_sequence: None,
            limit: 1,
        })
        .unwrap();
    assert_eq!(events.events.len(), 1);
    assert_eq!(events.events[0].issue.title, "Workspace dependent");
    assert_eq!(events.events[0].issue.id, dependent.id);
}

#[test]
fn issue_workspace_dependency_cursors_authenticate_edge_direction_project_and_tuple() {
    let store = Store::open_in_memory().unwrap();
    let project_id = d04_test_project_id();
    let origin = store
        .create_issue(&NewIssue {
            title: "Dependency cursor origin".into(),
            ..make_new_issue("unused")
        })
        .unwrap();
    let blockers = (0..3)
        .map(|index| {
            store
                .create_issue(&NewIssue {
                    title: format!("Authenticated blocker {index}"),
                    ..make_new_issue("unused")
                })
                .unwrap()
        })
        .collect::<Vec<_>>();
    let dependents = (0..3)
        .map(|index| {
            store
                .create_issue(&NewIssue {
                    title: format!("Authenticated dependent {index}"),
                    ..make_new_issue("unused")
                })
                .unwrap()
        })
        .collect::<Vec<_>>();
    for blocker in &blockers {
        store.add_issue_dep(origin.id, blocker.id).unwrap();
    }
    for dependent in &dependents {
        store.add_issue_dep(dependent.id, origin.id).unwrap();
    }
    let foreign_project = make_test_project("Dependency cursor foreign project");
    store.insert_project(&foreign_project).unwrap();
    let foreign = store
        .create_issue(&NewIssue {
            project_id: foreign_project.id,
            title: "Foreign dependency cursor identity".into(),
            ..make_new_issue("unused")
        })
        .unwrap();

    for (direction, related) in [
        (IssueDependencyDirectionV1::BlockedBy, &blockers),
        (IssueDependencyDirectionV1::Blocks, &dependents),
    ] {
        let first_request = ListIssueDependenciesRequestV1 {
            project_id,
            issue_id: origin.id,
            direction,
            page_direction: PageDirectionV1::Forward,
            cursor: None,
            limit: 2,
        };
        let first = store
            .list_issue_workspace_dependencies(&first_request)
            .unwrap();
        assert_eq!(
            first
                .items
                .iter()
                .map(|item| (item.related_issue.id, item.related_issue.title.as_str()))
                .collect::<Vec<_>>(),
            related[..2]
                .iter()
                .map(|issue| (issue.id, issue.title.as_str()))
                .collect::<Vec<_>>()
        );
        let forward_cursor = first.next_cursor.clone().expect("server forward cursor");
        let mut second_request = first_request.clone();
        second_request.cursor = Some(forward_cursor.clone());
        let second = store
            .list_issue_workspace_dependencies(&second_request)
            .unwrap();
        assert_eq!(
            second
                .items
                .iter()
                .map(|item| (item.related_issue.id, item.related_issue.title.as_str()))
                .collect::<Vec<_>>(),
            vec![(related[2].id, related[2].title.as_str())]
        );
        let mut backward_request = first_request.clone();
        backward_request.page_direction = PageDirectionV1::Backward;
        backward_request.cursor = second.previous_cursor.clone();
        let backward = store
            .list_issue_workspace_dependencies(&backward_request)
            .unwrap();
        assert_eq!(
            backward
                .items
                .iter()
                .map(|item| (item.related_issue.id, item.related_issue.title.as_str()))
                .collect::<Vec<_>>(),
            first
                .items
                .iter()
                .map(|item| (item.related_issue.id, item.related_issue.title.as_str()))
                .collect::<Vec<_>>()
        );

        let mut tampered_request = first_request.clone();
        tampered_request.cursor = Some(IssueDependencyCursorV1 {
            display_number: forward_cursor.display_number + 1_000,
            issue_id: forward_cursor.issue_id,
        });
        assert_eq!(
            issue_workspace_error_code(
                store
                    .list_issue_workspace_dependencies(&tampered_request)
                    .unwrap_err()
            )
            .code,
            IssueWorkspaceErrorCodeV1::InvalidRequest
        );

        let mismatched = related
            .iter()
            .find(|issue| issue.id != forward_cursor.issue_id)
            .unwrap();
        let mut mismatched_request = first_request.clone();
        mismatched_request.cursor = Some(IssueDependencyCursorV1 {
            display_number: forward_cursor.display_number,
            issue_id: mismatched.id,
        });
        assert_eq!(
            issue_workspace_error_code(
                store
                    .list_issue_workspace_dependencies(&mismatched_request)
                    .unwrap_err()
            )
            .code,
            IssueWorkspaceErrorCodeV1::InvalidRequest
        );

        let mut foreign_request = first_request.clone();
        foreign_request.cursor = Some(IssueDependencyCursorV1 {
            display_number: foreign.display_number,
            issue_id: foreign.id,
        });
        assert_eq!(
            issue_workspace_error_code(
                store
                    .list_issue_workspace_dependencies(&foreign_request)
                    .unwrap_err()
            )
            .code,
            IssueWorkspaceErrorCodeV1::InvalidRequest
        );

        let mut wrong_direction_request = first_request;
        wrong_direction_request.direction = match direction {
            IssueDependencyDirectionV1::BlockedBy => IssueDependencyDirectionV1::Blocks,
            IssueDependencyDirectionV1::Blocks => IssueDependencyDirectionV1::BlockedBy,
        };
        wrong_direction_request.cursor = Some(forward_cursor);
        assert_eq!(
            issue_workspace_error_code(
                store
                    .list_issue_workspace_dependencies(&wrong_direction_request)
                    .unwrap_err()
            )
            .code,
            IssueWorkspaceErrorCodeV1::InvalidRequest
        );
    }
}

fn issue_workspace_error_code(error: DaemonError) -> IssueWorkspaceErrorV1 {
    let DaemonError::StructuredRpc { data, .. } = error else {
        panic!("expected typed Issue workspace error, got {error}");
    };
    serde_json::from_value(data).expect("valid Issue workspace error envelope")
}
