//! #5432 (#5430 K1): the Issue board read and MoveIssue.

use super::*;
use crate::prelude::IssueWorkspaceStore;
use rsi_common::issue_workspace::{
    IssueBoardColumnV1, IssueBoardLiveSourceKindV1, IssueBoardMoveTargetV1, IssueBoardStageV1,
    IssueWorkspaceErrorV1, default_issue_board_rank,
};
use rsi_common::rolling_queue::{RollingQueueBinding, RollingQueueGate};
use rsi_common::types::{Issue, NewIssue};
use rsi_common::types::{Project, SessionProvider, SessionStatus};
use rsid_store::store::rolling_queue::NewQueueEntry;
use rsid_store::test_support::test_session;
use std::path::{Path, PathBuf};

const ACTION_KIND: &str = "lifecycle_action";

fn vm_ops_during<R>(store: &mut Store, work: impl FnOnce(&mut Store) -> R) -> (R, u64) {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};

    let counter = Arc::new(AtomicU64::new(0));
    let handle = Arc::clone(&counter);
    store
        .conn
        .progress_handler(
            1,
            Some(move || {
                handle.fetch_add(1, Ordering::Relaxed);
                false
            }),
        )
        .unwrap();
    let result = work(store);
    store
        .conn
        .progress_handler(1, None::<fn() -> bool>)
        .unwrap();
    (result, counter.load(Ordering::Relaxed))
}

#[test]
fn exact_issue_number_search_stays_within_remote_budget_at_ten_thousand() {
    use rsi_common::issue_workspace::{
        IssueWorkspaceSortV1, ListIssuesPageRequestV1, PageDirectionV1,
    };
    let mut board = Board::new();
    let now = canonical_timestamp(Utc::now());
    let tx = board.store.conn.unchecked_transaction().unwrap();
    for n in 1..=10_000u128 {
        tx.execute("INSERT INTO issues(id,project_id,display_number,title,status,labels,created_at,updated_at) VALUES(?1,?2,?3,'fixture','Open','[]',?4,?4)", params![Uuid::from_u128(n).to_string(),board.project.to_string(),n as i64,now]).unwrap();
    }
    tx.commit().unwrap();
    for sort in [
        IssueWorkspaceSortV1::UpdatedDesc,
        IssueWorkspaceSortV1::DisplayNumberAsc,
        IssueWorkspaceSortV1::PriorityAsc,
    ] {
        for direction in [PageDirectionV1::Forward, PageDirectionV1::Backward] {
            let request = ListIssuesPageRequestV1 {
                project_id: board.project,
                statuses: vec![],
                priorities: vec![],
                readiness: Default::default(),
                assignee: None,
                unassigned: false,
                labels_all: vec![],
                labels_any: vec![],
                provenance: vec![],
                query: Some("#9999".into()),
                archive: Default::default(),
                sort,
                direction,
                cursor: None,
                limit: 25,
                initiative_id: None,
            };
            let (page, steps) = vm_ops_during(&mut board.store, |store| {
                store.list_issue_workspace_page(&request).unwrap()
            });
            assert_eq!(
                page.rows
                    .iter()
                    .map(|row| row.issue.display_number)
                    .collect::<Vec<_>>(),
                vec![9999]
            );
            assert!(steps < 100_000, "{sort:?} {direction:?}: {steps} VM steps");
        }
    }
}

#[test]
fn board_and_list_share_number_query_semantics() {
    use rsi_common::issue_workspace::ListIssuesPageRequestV1;
    let board = Board::new();
    board.issue("first", Some(1));
    board.issue("literal #+1", Some(1));
    for query in [
        "#1",
        "1",
        "#+1",
        "+1",
        "#0001",
        "#9999999999999999999999999999",
    ] {
        let list = ListIssuesPageRequestV1 {
            project_id: board.project,
            statuses: vec![],
            priorities: vec![],
            readiness: Default::default(),
            assignee: None,
            unassigned: false,
            labels_all: vec![],
            labels_any: vec![],
            provenance: vec![],
            query: Some(query.into()),
            archive: Default::default(),
            sort: Default::default(),
            direction: Default::default(),
            cursor: None,
            limit: 25,
            initiative_id: None,
        };
        let list_ids: std::collections::HashSet<_> = board
            .store
            .list_issue_workspace_page(&list)
            .unwrap()
            .rows
            .into_iter()
            .map(|row| row.issue.id)
            .collect();
        let request = GetIssueBoardRequestV1 {
            project_id: board.project,
            column: Some(IssueBoardColumnV1::Ready),
            after: None,
            limit: Some(25),
            done_window_hours: None,
            initiative_id: None,
            filters: Some(IssueBoardFiltersV1 {
                query: Some(query.into()),
                ..Default::default()
            }),
        };
        let board_ids: std::collections::HashSet<_> =
            board.store.get_issue_board(&request).unwrap().columns[0]
                .cards
                .iter()
                .map(|card| card.issue_id)
                .collect();
        assert_eq!(list_ids, board_ids, "{query}");
    }
}

#[test]
fn board_filters_before_counting_and_paging() {
    let board = Board::new();
    let first = board.issue("needle first", Some(1));
    let second = board.issue("needle second", Some(1));
    board.issue("needle other priority", Some(2));
    board.issue("different", Some(1));
    let mut request = GetIssueBoardRequestV1 {
        project_id: board.project,
        column: Some(IssueBoardColumnV1::Ready),
        after: None,
        limit: Some(1),
        done_window_hours: None,
        initiative_id: None,
        filters: Some(IssueBoardFiltersV1 {
            statuses: vec![IssueStatus::Open],
            priorities: vec![1],
            labels_any: vec!["kanban".into()],
            query: Some("needle".into()),
        }),
    };
    let page = board.store.get_issue_board(&request).unwrap();
    assert_eq!(page.columns[0].total, 2);
    assert_eq!(page.columns[0].cards[0].issue_id, first.id);
    request.after = page.columns[0].next_cursor.clone();
    let next = board.store.get_issue_board(&request).unwrap();
    assert_eq!(next.columns[0].cards[0].issue_id, second.id);
    assert!(next.columns[0].next_cursor.is_none());
}

#[test]
fn board_filter_combinations_count_and_page_the_visible_set() {
    let board = Board::new();
    let target = board.issue("needle", Some(1));
    let status = board.issue("needle", Some(1));
    let priority = board.issue("needle", Some(2));
    let label = board.issue("needle", Some(1));
    let text = board.issue("different", Some(1));
    board
        .store
        .conn
        .execute(
            "UPDATE issues SET status='InProgress' WHERE id=?1",
            [status.id.to_string()],
        )
        .unwrap();
    board
        .store
        .conn
        .execute(
            "UPDATE issues SET labels='[\"other\"]' WHERE id=?1",
            [label.id.to_string()],
        )
        .unwrap();
    for mask in 0..16 {
        let filters = IssueBoardFiltersV1 {
            statuses: if mask & 1 != 0 {
                vec![IssueStatus::Open]
            } else {
                vec![]
            },
            priorities: if mask & 2 != 0 { vec![1] } else { vec![] },
            labels_any: if mask & 4 != 0 {
                vec!["kanban".into()]
            } else {
                vec![]
            },
            query: if mask & 8 != 0 {
                Some("needle".into())
            } else {
                None
            },
        };
        let mut request = GetIssueBoardRequestV1 {
            project_id: board.project,
            column: Some(IssueBoardColumnV1::Ready),
            after: None,
            limit: Some(1),
            done_window_hours: None,
            initiative_id: None,
            filters: Some(filters),
        };
        let mut ids = Vec::new();
        loop {
            let page = board.store.get_issue_board(&request).unwrap();
            assert_eq!(
                page.columns[0].total,
                5 - u64::from((mask as u32).count_ones())
            );
            ids.extend(page.columns[0].cards.iter().map(|card| card.issue_id));
            request.after = page.columns[0].next_cursor.clone();
            if request.after.is_none() {
                break;
            }
        }
        assert!(ids.contains(&target.id));
        assert_eq!(ids.contains(&status.id), mask & 1 == 0);
        assert_eq!(ids.contains(&priority.id), mask & 2 == 0);
        assert_eq!(ids.contains(&label.id), mask & 4 == 0);
        assert_eq!(ids.contains(&text.id), mask & 8 == 0);
    }
}

#[test]
fn board_large_column_pages_measure_cost_and_advance() {
    let mut board = Board::new();
    for index in 0..1000 {
        board.issue(&format!("large board {index}"), Some(1));
    }
    let mut request = GetIssueBoardRequestV1 {
        project_id: board.project,
        column: Some(IssueBoardColumnV1::Ready),
        after: None,
        limit: Some(25),
        done_window_hours: None,
        initiative_id: None,
        filters: None,
    };
    let (first, first_ops) = vm_ops_during(&mut board.store, |store| {
        store.get_issue_board(&request).unwrap()
    });
    request.after = first.columns[0].next_cursor.clone();
    let (second, second_ops) = vm_ops_during(&mut board.store, |store| {
        store.get_issue_board(&request).unwrap()
    });
    assert_eq!(first.columns[0].total, 1000);
    assert_eq!(first.columns[0].cards.len(), 25);
    assert_eq!(second.columns[0].cards.len(), 25);
    assert_ne!(
        first.columns[0].cards[0].issue_id,
        second.columns[0].cards[0].issue_id
    );
    assert!(second.columns[0].next_cursor.is_some());
    eprintln!(
        "1000-card board 25-card pages: first={first_ops} VM operations, second={second_ops} VM operations"
    );
}

#[test]
fn remote_large_project_board_cost() {
    let mut board = Board::new();
    let now = canonical_timestamp(Utc::now());
    let project = board.project.to_string();
    let tx = board.store.conn.unchecked_transaction().unwrap();
    for n in 1..=9000u128 {
        let id = Uuid::from_u128(n).to_string();
        let status = if n <= 3000 { "Open" } else { "Closed" };
        let priority = if (1002..=1027).contains(&n) { 3 } else { 1 };
        let assignee = (1028..=1053).contains(&n).then_some("satellite:fixture");
        tx.execute("INSERT INTO issues(id, project_id, display_number, title, status, priority, labels, assignee, created_at, updated_at, closed_at) VALUES(?1,?2,?3,'fixture',?4,?5,'[]',?6,?7,?7,?8)", params![id, project, n as i64, status, priority, assignee, now, (n > 3000).then_some(&now)]).unwrap();
        if (2..=1001).contains(&n) {
            tx.execute("INSERT INTO issue_deps(project_id,issue_id,depends_on_id,created_at) VALUES(?1,?2,?3,?4)", params![project, id, Uuid::from_u128(1).to_string(), now]).unwrap();
        }
    }
    tx.commit().unwrap();
    let worker = board.session(SessionStatus::Running);
    for n in 1054..=1079u128 {
        let issue = board.store.get_issue(Uuid::from_u128(n)).unwrap().unwrap();
        board.bind(&issue, worker);
    }
    board.job(worker, true, "running");
    for n in 1080..=1105u128 {
        board.store.conn.execute("INSERT INTO rolling_queue_entries(id,project_id,repo_path,source_commit,source_session_id,binding,hot_files_json,test_filters_json,state,idempotency_key,enqueued_at,row_version,issue) VALUES(?1,?2,'/tmp/repo',?3,?4,'unbound','[]','[]','queued',?5,?6,1,?7)", params![Uuid::new_v4().to_string(), project, format!("{n:040x}"), Uuid::new_v4().to_string(), format!("fixture-{n}"), now, n as i64]).unwrap();
    }
    let mut request = GetIssueBoardRequestV1 {
        project_id: board.project,
        column: Some(IssueBoardColumnV1::Ready),
        after: None,
        limit: Some(25),
        done_window_hours: None,
        initiative_id: None,
        filters: None,
    };
    let mut measurements = Vec::new();
    for column in IssueBoardColumnV1::ALL {
        request.column = Some(column);
        request.after = None;
        let started = std::time::Instant::now();
        let (first, steps) = vm_ops_during(&mut board.store, |store| {
            store.get_issue_board(&request).unwrap()
        });
        let first_ms = started.elapsed().as_millis();
        assert_eq!(first.columns[0].cards.len(), 25, "{column:?}");
        request.after = Some(
            first.columns[0]
                .next_cursor
                .clone()
                .expect("first page advances"),
        );
        let started = std::time::Instant::now();
        let (second, next_steps) = vm_ops_during(&mut board.store, |store| {
            store.get_issue_board(&request).unwrap()
        });
        let next_ms = started.elapsed().as_millis();
        assert!(!second.columns[0].cards.is_empty(), "{column:?}");
        assert_ne!(
            first.columns[0].cards[0].issue_id,
            second.columns[0].cards[0].issue_id
        );
        measurements.push((column, steps, next_steps, first_ms, next_ms));
    }
    assert!(
        measurements
            .iter()
            .all(|(_, first, next, _, _)| *first < 10_000_000 && *next < 10_000_000),
        "measurements: {measurements:?}"
    );
    use rsi_common::issue_workspace::{IssueWorkspaceSortV1, ListIssuesPageRequestV1};
    for sort in [
        IssueWorkspaceSortV1::UpdatedDesc,
        IssueWorkspaceSortV1::DisplayNumberAsc,
        IssueWorkspaceSortV1::PriorityAsc,
    ] {
        let mut list = ListIssuesPageRequestV1 {
            project_id: board.project,
            statuses: vec![],
            priorities: vec![],
            readiness: Default::default(),
            assignee: None,
            unassigned: false,
            labels_all: vec![],
            labels_any: vec![],
            provenance: vec![],
            query: None,
            archive: Default::default(),
            sort,
            direction: Default::default(),
            cursor: None,
            limit: 25,
            initiative_id: None,
        };
        let (first, steps) = vm_ops_during(&mut board.store, |store| {
            store.list_issue_workspace_page(&list).unwrap()
        });
        list.cursor = first.next_cursor.clone();
        assert!(list.cursor.is_some(), "{sort:?}");
        let (second, next_steps) = vm_ops_during(&mut board.store, |store| {
            store.list_issue_workspace_page(&list).unwrap()
        });
        assert_eq!(second.rows.len(), 25);
        assert_ne!(first.rows[0].issue.id, second.rows[0].issue.id);
        assert!(
            steps < 100_000 && next_steps < 100_000,
            "{sort:?}: {steps}, {next_steps}"
        );
    }
}

#[test]
fn issue_page_indexes_support_deep_position_range_seeks() {
    let board = Board::new();
    for (sql, index) in [
        (
            "EXPLAIN QUERY PLAN SELECT * FROM (SELECT i.id,i.updated_at,i.display_number FROM issues i WHERE i.project_id=?1 AND i.updated_at=?2 AND (i.display_number,i.id)>(?3,?4) UNION ALL SELECT i.id,i.updated_at,i.display_number FROM issues i WHERE i.project_id=?1 AND i.updated_at<?2) ORDER BY updated_at DESC,display_number,id LIMIT 25",
            "issues_remote_updated_seek",
        ),
        (
            "EXPLAIN QUERY PLAN SELECT i.id,i.priority,i.display_number FROM issues i WHERE i.project_id=?1 AND (i.priority IS NULL)=?2 AND COALESCE(i.priority,0)=?3 AND (i.display_number,i.id)>(?4,?5) ORDER BY display_number,id LIMIT 25",
            "issues_remote_priority_seek",
        ),
    ] {
        let mut stmt = board.store.conn.prepare(sql).unwrap();
        let values = vec![rusqlite::types::Value::Null; stmt.parameter_count()];
        let plan = stmt
            .query_map(rusqlite::params_from_iter(values), |row| {
                row.get::<_, String>(3)
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert!(
            plan.iter().any(|line| line.contains("SEARCH")
                && line.contains(index)
                && line.contains("display_number")),
            "{plan:?}"
        );
    }
}

#[test]
fn issue_priority_cursor_seeks_deep_into_equal_priorities() {
    use rsi_common::issue_workspace::{
        IssueWorkspaceCursorV1, IssueWorkspaceSortV1, ListIssuesPageRequestV1,
    };
    let mut board = Board::new();
    let issues: Vec<_> = (0..2000)
        .map(|n| board.issue(&format!("deep {n}"), Some(1)))
        .collect();
    let after = &issues[1899];
    let request = ListIssuesPageRequestV1 {
        project_id: board.project,
        statuses: vec![],
        priorities: vec![],
        readiness: Default::default(),
        assignee: None,
        unassigned: false,
        labels_all: vec![],
        labels_any: vec![],
        provenance: vec![],
        query: None,
        archive: rsi_common::types::IssueArchiveFilterV1::Active,
        sort: IssueWorkspaceSortV1::PriorityAsc,
        direction: Default::default(),
        cursor: Some(IssueWorkspaceCursorV1::PriorityAsc {
            priority: after.priority,
            display_number: after.display_number,
            issue_id: after.id,
        }),
        limit: 25,
        initiative_id: None,
    };
    let (page, operations) = vm_ops_during(&mut board.store, |store| {
        store.list_issue_workspace_page(&request).unwrap()
    });
    assert_eq!(page.rows.len(), 25);
    assert_eq!(page.rows[0].issue.id, issues[1900].id);
    assert!(
        operations < 100_000,
        "deep priority page used {operations} operations"
    );
}

struct Board {
    store: Store,
    project: Uuid,
    manager: Uuid,
}

impl Board {
    fn new() -> Self {
        Self::on(Store::open_in_memory().unwrap())
    }

    fn on(store: Store) -> Self {
        let project = Uuid::new_v4();
        let now = Utc::now();
        store
            .insert_project(&Project {
                id: project,
                name: format!("board {project}"),
                path: None,
                description: None,
                color: Project::DEFAULT_COLOR.into(),
                context_files: None,
                created_at: now,
                updated_at: now,
            })
            .unwrap();
        let manager = Uuid::new_v4();
        let mut seat = test_session(manager, PathBuf::from("/tmp/board-manager"));
        seat.project_id = Some(project);
        seat.status = SessionStatus::Completed;
        store.insert_session(&seat).unwrap();
        Self {
            store,
            project,
            manager,
        }
    }

    fn issue(&self, title: &str, priority: Option<u8>) -> Issue {
        self.store
            .create_issue(&NewIssue {
                project_id: self.project,
                title: title.into(),
                body: String::new(),
                priority,
                labels: vec!["kanban".into()],
                created_by_session_id: None,
                assignee: None,
                idea_id: None,
                source_event_id: None,
                source_finding_ref: None,
            })
            .unwrap()
    }

    fn current(&self, issue: &Issue) -> Issue {
        self.store.get_issue(issue.id).unwrap().unwrap()
    }

    fn session(&self, status: SessionStatus) -> Uuid {
        let id = Uuid::new_v4();
        let mut row = test_session(id, PathBuf::from("/tmp/board-worker"));
        row.project_id = Some(self.project);
        row.status = status;
        row.provider = SessionProvider::Claude;
        row.model = Some("claude-opus-5-5".into());
        self.store.insert_session(&row).unwrap();
        id
    }

    /// An `AgentManagerLaunchIssueWorker` launch of `issue` onto `worker`,
    /// the operation shape the live binding read uses.
    fn bind(&self, issue: &Issue, worker: Uuid) {
        let payload = serde_json::json!({
            "request": {"operation": {"action": "create_session"}},
            "issue_binding": {"issue_id": issue.id.to_string()},
        });
        let id = Uuid::new_v4().to_string();
        self.store
            .conn
            .execute(
                "INSERT INTO harness_manager_v2_operations(id,project_id,manager_session_id,
                    scope_version,policy_version,idempotency_key,fingerprint,kind,payload_json,
                    state,target_session_id,outcome_json,not_before,created_at,updated_at)
                 VALUES(?1,?2,?3,1,1,?1,'fixture',?4,?5,'succeeded',?6,'{}',?7,?7,?7)",
                params![
                    id,
                    self.project.to_string(),
                    self.manager.to_string(),
                    ACTION_KIND,
                    payload.to_string(),
                    worker.to_string(),
                    "2026-10-29T00:00:00.000000000Z",
                ],
            )
            .unwrap();
    }

    fn job(&self, owner: Uuid, scoped: bool, state: &str) -> Uuid {
        let id = Uuid::new_v4();
        let params = if scoped {
            r#"{"scoped_test":{"base":"origin/rolling"}}"#
        } else {
            r#"{"package":"rsid","filters":[]}"#
        };
        self.store
            .conn
            .execute(
                "INSERT INTO agent_jobs(id,owner_session_id,project_id,kind,params_json,cwd,unit_name,
                    log_path,status_path,state,created_at,row_version)
                 VALUES(?1,?2,?3,'test',?4,'/tmp',?5,'/tmp/l','/tmp/s',?6,
                    '2026-10-29T00:00:00.000000000Z',1)",
                params![
                    id.to_string(),
                    owner.to_string(),
                    self.project.to_string(),
                    params,
                    format!("unit-{id}"),
                    state,
                ],
            )
            .unwrap();
        id
    }

    fn enqueue(&self, source: Uuid, commit: char, issue: Option<i64>) -> Uuid {
        let new = NewQueueEntry {
            project_id: Some(self.project),
            repo_path: "/tmp/board".into(),
            source_commit: commit.to_string().repeat(40),
            source_session_id: source,
            owner_epic_id: None,
            binding: RollingQueueBinding::Unbound,
            work_key: None,
            migration_version: None,
            hot_files: Vec::new(),
            test_filters: vec!["rsid=issue_board".into()],
            fixes_tests: Vec::new(),
            idempotency_key: format!("board-{commit}"),
        };
        self.store
            .enqueue_rolling_queue_source_gated(
                &new,
                None,
                None,
                false,
                issue,
                &[],
                None,
                false,
                RollingQueueGate::Rsi,
                None,
                Utc::now(),
            )
            .unwrap()
            .0
            .id
    }

    fn read(&self, column: Option<IssueBoardColumnV1>, limit: Option<u32>) -> IssueBoardV1 {
        self.store
            .get_issue_board(&GetIssueBoardRequestV1 {
                project_id: self.project,
                column,
                after: None,
                limit,
                done_window_hours: None,
                initiative_id: None,
                filters: None,
            })
            .unwrap()
    }

    fn column_of(&self, board: &IssueBoardV1, issue: &Issue) -> Option<IssueBoardColumnV1> {
        board
            .columns
            .iter()
            .find(|page| page.cards.iter().any(|card| card.issue_id == issue.id))
            .map(|page| page.column)
    }

    fn card(&self, board: &IssueBoardV1, issue: &Issue) -> IssueBoardCardV1 {
        board
            .columns
            .iter()
            .flat_map(|page| page.cards.iter())
            .find(|card| card.issue_id == issue.id)
            .cloned()
            .expect("card on the board")
    }

    fn ready_order(&self) -> Vec<Uuid> {
        self.read(Some(IssueBoardColumnV1::Ready), Some(200))
            .columns[0]
            .cards
            .iter()
            .map(|card| card.issue_id)
            .collect()
    }

    fn request(
        &self,
        issue: &Issue,
        to: IssueBoardMoveTargetV1,
        after: Option<Uuid>,
        before: Option<Uuid>,
        key: &str,
    ) -> MoveIssueRequestV1 {
        MoveIssueRequestV1 {
            project_id: self.project,
            issue_id: issue.id,
            expected_row_version: self.current(issue).row_version,
            idempotency_key: key.into(),
            to,
            after_issue_id: after,
            before_issue_id: before,
        }
    }

    fn move_to(
        &self,
        issue: &Issue,
        to: IssueBoardMoveTargetV1,
        after: Option<Uuid>,
        before: Option<Uuid>,
    ) -> Result<MoveIssueResultV1> {
        let key = format!("move-{}", Uuid::new_v4());
        self.store
            .move_issue_on_board(&self.request(issue, to, after, before, &key))
    }

    fn positions(&self) -> Vec<(String, Option<String>, Option<String>, String)> {
        let mut statement = self
            .store
            .conn
            .prepare(
                "SELECT issue_id, rank, stage, updated_at FROM issue_board_positions ORDER BY issue_id",
            )
            .unwrap();
        statement
            .query_map([], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }
}

fn refusal(error: DaemonError) -> IssueBoardMoveRefusalV1 {
    let DaemonError::StructuredRpc { message, data, .. } = error else {
        panic!("expected a typed board refusal, got {error}");
    };
    assert_eq!(message, "issue_board_move_refused");
    serde_json::from_value(data).expect("board refusal envelope")
}

fn workspace_code(error: DaemonError) -> IssueWorkspaceErrorCodeV1 {
    let DaemonError::StructuredRpc { data, .. } = error else {
        panic!("expected a typed Issue workspace error, got {error}");
    };
    serde_json::from_value::<IssueWorkspaceErrorV1>(data)
        .expect("workspace error envelope")
        .code
}

#[test]
fn each_board_column_derives_from_live_fixture_state() {
    let board = Board::new();
    let backlog = board.issue("unprioritised", None);
    let ready = board.issue("urgent and unblocked", Some(1));
    let blocker = board.issue("open blocker", Some(4));
    let blocked = board.issue("waits on the blocker", Some(1));
    board.store.add_issue_dep(blocked.id, blocker.id).unwrap();

    let in_progress = board.issue("worker running", Some(2));
    let running = board.session(SessionStatus::Running);
    board.bind(&in_progress, running);

    let verifying = board.issue("worker parked on scoped_test", Some(2));
    let parked = board.session(SessionStatus::Completed);
    board.bind(&verifying, parked);
    board.job(parked, false, "succeeded");
    let gating_job = board.job(parked, true, "running");

    let landing_by_issue = board.issue("queued by Issue link", Some(3));
    let lander = Uuid::new_v4();
    let entry = board.enqueue(lander, 'a', Some(landing_by_issue.display_number));
    let landing_by_worker = board.issue("queued from its worker", Some(3));
    let finished = board.session(SessionStatus::Completed);
    board.bind(&landing_by_worker, finished);
    board.job(finished, true, "succeeded");
    board.enqueue(finished, 'b', None);

    // A newer launch supersedes a still-running older worker.
    let relaunched = board.issue("relaunched after a running worker", Some(3));
    let older = board.session(SessionStatus::Running);
    board.bind(&relaunched, older);
    let newer = board.session(SessionStatus::Failed);
    board.bind(&relaunched, newer);

    let done = board.issue("closed today", Some(2));
    board
        .store
        .update_issue_status(done.id, IssueStatus::Closed)
        .unwrap();
    let stale = board.issue("closed long ago", Some(2));
    board
        .store
        .update_issue_status(stale.id, IssueStatus::Closed)
        .unwrap();
    board
        .store
        .conn
        .execute(
            "UPDATE issues SET closed_at='2026-01-01T00:00:00.000000000Z' WHERE id=?1",
            [stale.id.to_string()],
        )
        .unwrap();
    let cancelled = board.issue("cancelled", Some(2));
    board
        .store
        .update_issue_status(cancelled.id, IssueStatus::Cancelled)
        .unwrap();

    let read = board.read(None, None);
    assert_eq!(
        read.columns
            .iter()
            .map(|page| page.column)
            .collect::<Vec<_>>(),
        IssueBoardColumnV1::ALL.to_vec()
    );
    let expect = [
        (&backlog, IssueBoardColumnV1::Backlog),
        (&blocker, IssueBoardColumnV1::Backlog),
        (&ready, IssueBoardColumnV1::Ready),
        (&blocked, IssueBoardColumnV1::Blocked),
        (&in_progress, IssueBoardColumnV1::InProgress),
        (&verifying, IssueBoardColumnV1::Verifying),
        (&landing_by_issue, IssueBoardColumnV1::Landing),
        (&landing_by_worker, IssueBoardColumnV1::Landing),
        (&relaunched, IssueBoardColumnV1::Backlog),
        (&done, IssueBoardColumnV1::Done),
    ];
    for (issue, column) in expect {
        assert_eq!(
            board.column_of(&read, issue),
            Some(column),
            "{} belongs in {column:?}",
            issue.title
        );
    }
    let on_board: usize = read.columns.iter().map(|page| page.cards.len()).sum();
    assert_eq!(
        on_board,
        expect.len(),
        "closed-long-ago and cancelled stay off"
    );

    let card = board.card(&read, &in_progress);
    let worker = card.worker.expect("live worker on the card");
    assert_eq!(worker.session_id, running);
    assert_eq!(worker.provider, "Claude");
    assert_eq!(worker.model.as_deref(), Some("claude-opus-5-5"));
    assert_eq!(worker.status, "Running");
    let card = board.card(&read, &verifying);
    let job = card.job.expect("gating job on the card");
    assert_eq!((job.job_id, job.scoped_test), (gating_job, true));
    assert_eq!(job.state, "running");
    let card = board.card(&read, &landing_by_issue);
    assert_eq!(card.queue.expect("queue entry").entry_id, entry);
    let card = board.card(&read, &blocked);
    assert_eq!(card.open_blockers, 1);
    assert_eq!(
        card.rank,
        default_issue_board_rank(Some(1), blocked.display_number)
    );
    assert!(!card.rank_explicit);
    let card = board.card(&read, &relaunched);
    assert_eq!(card.worker.expect("newest bound worker").session_id, newer);

    // The column follows live state with no manual edit: the job settles.
    board
        .store
        .conn
        .execute(
            "UPDATE agent_jobs SET state='succeeded', finished_at='2026-10-29T01:00:00.000000000Z',
                 row_version=row_version+1 WHERE id=?1",
            [gating_job.to_string()],
        )
        .unwrap();
    let read = board.read(None, None);
    assert_eq!(
        board.column_of(&read, &verifying),
        Some(IssueBoardColumnV1::Ready)
    );
}

#[test]
fn rank_moves_write_one_row_stay_ordered_and_persist_across_reopen() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("issue-board.sqlite");
    let board = Board::on(Store::open(&path).unwrap());
    let issues: Vec<Issue> = (0..10)
        .map(|n| board.issue(&format!("ready {n}"), Some(2)))
        .collect();
    let mut expected: Vec<Uuid> = issues.iter().map(|issue| issue.id).collect();
    assert_eq!(
        board.ready_order(),
        expected,
        "default order is display number"
    );

    let mut seed: u64 = 0x5432;
    let mut next = |bound: usize| {
        seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        ((seed >> 33) as usize) % bound
    };
    for step in 0..120 {
        let moved = expected.remove(next(expected.len()));
        let slot = next(expected.len() + 1);
        let after = slot.checked_sub(1).map(|index| expected[index]);
        let before = expected.get(slot).copied();
        expected.insert(slot, moved);
        let issue = issues.iter().find(|issue| issue.id == moved).unwrap();
        let positions_before = board.positions();
        let result = board
            .move_to(issue, IssueBoardMoveTargetV1::Ready, after, before)
            .unwrap_or_else(|error| panic!("step {step}: {error}"));
        assert_eq!(result.from_column, IssueBoardColumnV1::Ready);
        let positions_after = board.positions();
        let changed: Vec<_> = positions_after
            .iter()
            .filter(|row| !positions_before.contains(row))
            .collect();
        assert_eq!(changed.len(), 1, "step {step}: one row written");
        assert_eq!(changed[0].0, moved.to_string());
        assert!(
            positions_before
                .iter()
                .filter(|row| row.0 != moved.to_string())
                .all(|row| positions_after.contains(row)),
            "step {step}: no other card renumbered"
        );
        assert_eq!(board.ready_order(), expected, "step {step}");
    }
    let event: (String, String) = board
        .store
        .conn
        .query_row(
            "SELECT operation, json_extract(request_json,'$.board_move.to') FROM issue_events
              WHERE actor_label='seed-rpc:MoveIssue' ORDER BY occurred_at DESC LIMIT 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(event, ("content_updated".to_string(), "ready".to_string()));

    let project = board.project;
    drop(board);
    let reopened = Board {
        store: Store::open(Path::new(&path)).unwrap(),
        project,
        manager: Uuid::new_v4(),
    };
    assert_eq!(reopened.ready_order(), expected, "order survives a restart");
}

#[test]
fn allowed_moves_stage_close_cancel_and_replay_by_key() {
    let board = Board::new();
    let first = board.issue("first", Some(3));
    let second = board.issue("second", Some(3));
    let promoted = board.issue("promote me", Some(4));

    // Backlog -> Ready between nothing: stage only, rank kept.
    let result = board
        .move_to(&promoted, IssueBoardMoveTargetV1::Ready, None, None)
        .unwrap();
    assert_eq!(
        (result.from_column, result.stage),
        (IssueBoardColumnV1::Backlog, IssueBoardStageV1::Ready)
    );
    assert_eq!(result.mutation.issue.row_version, promoted.row_version + 1);
    let read = board.read(None, None);
    assert_eq!(
        board.column_of(&read, &promoted),
        Some(IssueBoardColumnV1::Ready)
    );
    assert!(board.card(&read, &promoted).stage_explicit);

    // Back to Backlog, between the two backlog cards.
    let result = board
        .move_to(
            &promoted,
            IssueBoardMoveTargetV1::Backlog,
            Some(first.id),
            Some(second.id),
        )
        .unwrap();
    let read = board.read(Some(IssueBoardColumnV1::Backlog), None);
    let order: Vec<Uuid> = read.columns[0]
        .cards
        .iter()
        .map(|card| card.issue_id)
        .collect();
    assert_eq!(order, vec![first.id, promoted.id, second.id]);
    assert_eq!(result.rank, board.card(&read, &promoted).rank);

    // Done closes, Cancelled leaves the board.
    let result = board
        .move_to(&first, IssueBoardMoveTargetV1::Done, None, None)
        .unwrap();
    assert_eq!(result.mutation.issue.status, IssueStatus::Closed);
    assert_eq!(
        result.mutation.event.operation,
        IssueEventOperationV1::StatusUpdated
    );
    let read = board.read(None, None);
    assert_eq!(
        board.column_of(&read, &first),
        Some(IssueBoardColumnV1::Done)
    );
    board
        .move_to(&second, IssueBoardMoveTargetV1::Cancelled, None, None)
        .unwrap();
    assert_eq!(board.current(&second).status, IssueStatus::Cancelled);
    assert_eq!(board.column_of(&board.read(None, None), &second), None);

    // Replay: same key and request is deduplicated; a different request is a conflict.
    let request = board.request(
        &promoted,
        IssueBoardMoveTargetV1::Ready,
        None,
        None,
        "replayed-move",
    );
    let first_receipt = board.store.move_issue_on_board(&request).unwrap();
    let replay = board.store.move_issue_on_board(&request).unwrap();
    assert!(replay.mutation.deduplicated);
    assert_eq!(replay.mutation.event.id, first_receipt.mutation.event.id);
    assert_eq!(replay.stage, IssueBoardStageV1::Ready);
    let conflicting = MoveIssueRequestV1 {
        to: IssueBoardMoveTargetV1::Done,
        ..request
    };
    assert_eq!(
        workspace_code(board.store.move_issue_on_board(&conflicting).unwrap_err()),
        IssueWorkspaceErrorCodeV1::IdempotencyConflict
    );
}

#[test]
fn moves_that_contradict_live_state_are_refused_with_a_reason() {
    let board = Board::new();
    let backlog = board.issue("backlog", None);
    let ready = board.issue("ready", Some(1));
    let blocker = board.issue("blocker", None);
    let blocked = board.issue("blocked", Some(1));
    board.store.add_issue_dep(blocked.id, blocker.id).unwrap();
    let working = board.issue("working", Some(2));
    let worker = board.session(SessionStatus::Running);
    board.bind(&working, worker);
    let landing = board.issue("landing", Some(2));
    board.enqueue(Uuid::new_v4(), 'c', Some(landing.display_number));
    let closed = board.issue("closed", Some(2));
    board
        .move_to(&closed, IssueBoardMoveTargetV1::Done, None, None)
        .unwrap();

    let refused = refusal(
        board
            .move_to(&ready, IssueBoardMoveTargetV1::Landing, None, None)
            .unwrap_err(),
    );
    assert_eq!(refused.code, IssueBoardMoveRefusalCodeV1::DerivedColumn);
    assert_eq!(refused.from_column, Some(IssueBoardColumnV1::Ready));
    assert!(refused.reason.contains("landing"), "{}", refused.reason);

    let refused = refusal(
        board
            .move_to(&working, IssueBoardMoveTargetV1::Done, None, None)
            .unwrap_err(),
    );
    assert_eq!(refused.code, IssueBoardMoveRefusalCodeV1::LivePipelineState);
    assert!(
        refused.reason.contains(&worker.to_string()),
        "{}",
        refused.reason
    );

    let refused = refusal(
        board
            .move_to(&landing, IssueBoardMoveTargetV1::Backlog, None, None)
            .unwrap_err(),
    );
    assert_eq!(refused.code, IssueBoardMoveRefusalCodeV1::LivePipelineState);
    assert!(
        refused.reason.contains("merge queue entry"),
        "{}",
        refused.reason
    );

    let refused = refusal(
        board
            .move_to(&blocked, IssueBoardMoveTargetV1::Ready, None, None)
            .unwrap_err(),
    );
    assert_eq!(
        refused.code,
        IssueBoardMoveRefusalCodeV1::BlockedByOpenDependency
    );

    let refused = refusal(
        board
            .move_to(&closed, IssueBoardMoveTargetV1::Ready, None, None)
            .unwrap_err(),
    );
    assert_eq!(refused.code, IssueBoardMoveRefusalCodeV1::IssueClosed);

    let refused = refusal(
        board
            .move_to(&ready, IssueBoardMoveTargetV1::Ready, None, None)
            .unwrap_err(),
    );
    assert_eq!(refused.code, IssueBoardMoveRefusalCodeV1::NoChange);

    let refused = refusal(
        board
            .move_to(
                &backlog,
                IssueBoardMoveTargetV1::Ready,
                Some(working.id),
                None,
            )
            .unwrap_err(),
    );
    assert_eq!(
        refused.code,
        IssueBoardMoveRefusalCodeV1::NeighbourNotInColumn
    );

    let second_ready = board.issue("second ready", Some(1));
    let refused = refusal(
        board
            .move_to(
                &backlog,
                IssueBoardMoveTargetV1::Ready,
                Some(second_ready.id),
                Some(ready.id),
            )
            .unwrap_err(),
    );
    assert_eq!(
        refused.code,
        IssueBoardMoveRefusalCodeV1::NeighbourOrderInvalid
    );

    let stale = MoveIssueRequestV1 {
        expected_row_version: board.current(&backlog).row_version + 1,
        ..board.request(&backlog, IssueBoardMoveTargetV1::Ready, None, None, "stale")
    };
    assert_eq!(
        workspace_code(board.store.move_issue_on_board(&stale).unwrap_err()),
        IssueWorkspaceErrorCodeV1::StaleVersion
    );
    assert!(
        board.positions().is_empty(),
        "no refused move wrote a position"
    );
    assert_eq!(board.current(&backlog).row_version, backlog.row_version);
}

#[test]
fn board_read_is_bounded_by_its_page_size_and_pages_by_cursor() {
    let board = Board::new();
    let ready: Vec<Issue> = (0..7)
        .map(|n| board.issue(&format!("ready {n}"), Some(1)))
        .collect();
    board.issue("backlog", None);

    let read = board.read(None, Some(3));
    assert_eq!(read.limit, 3);
    for page in &read.columns {
        assert!(
            page.cards.len() <= 3,
            "{:?} over the page size",
            page.column
        );
    }
    let page = &read.columns[1];
    assert_eq!(page.column, IssueBoardColumnV1::Ready);
    assert_eq!((page.cards.len(), page.total), (3, 7));
    assert!(page.next_cursor.is_some());

    let mut seen = Vec::new();
    let mut after = None;
    loop {
        let read = board
            .store
            .get_issue_board(&GetIssueBoardRequestV1 {
                project_id: board.project,
                column: Some(IssueBoardColumnV1::Ready),
                after: after.clone(),
                limit: Some(3),
                done_window_hours: None,
                initiative_id: None,
                filters: None,
            })
            .unwrap();
        assert_eq!(read.columns.len(), 1);
        let page = &read.columns[0];
        assert!(page.cards.len() <= 3);
        assert_eq!(page.total, 7);
        seen.extend(page.cards.iter().map(|card| card.issue_id));
        match &page.next_cursor {
            Some(cursor) => after = Some(cursor.clone()),
            None => break,
        }
    }
    assert_eq!(seen, ready.iter().map(|issue| issue.id).collect::<Vec<_>>());

    let invalid = board.store.get_issue_board(&GetIssueBoardRequestV1 {
        project_id: board.project,
        column: None,
        after: None,
        limit: Some(rsi_common::issue_workspace::ISSUE_BOARD_MAX_LIMIT + 1),
        done_window_hours: None,
        initiative_id: None,
        filters: None,
    });
    assert_eq!(
        workspace_code(invalid.unwrap_err()),
        IssueWorkspaceErrorCodeV1::InvalidRequest
    );
}

/// #5459: the read's work follows the visible board, not retained launch
/// history. A fixed board is read, then many old launches are added on
/// Issues closed long ago, on archived Issues and on the bound Issue itself
/// (all onto the same worker, so the board does not change). The same cards
/// come back for the same VM work, and the plan seeks both history indexes.
#[test]
fn board_read_work_does_not_grow_with_retained_launch_history() {
    let mut board = Board::new();
    let bound = board.issue("bound to a running worker", Some(2));
    let worker = board.session(SessionStatus::Running);
    board.bind(&bound, worker);
    board.issue("ready", Some(1));
    board.issue("backlog", None);
    let done = board.issue("closed today", Some(3));
    board
        .store
        .update_issue_status(done.id, IssueStatus::Closed)
        .unwrap();
    let request = GetIssueBoardRequestV1 {
        project_id: board.project,
        column: None,
        after: None,
        limit: None,
        done_window_hours: None,
        initiative_id: None,
        filters: None,
    };
    let (before, small) = vm_ops_during(&mut board.store, |store| {
        store.get_issue_board(&request).unwrap()
    });

    for n in 0..300 {
        let closed = board.issue(&format!("closed long ago {n}"), Some(2));
        let finished = board.session(SessionStatus::Completed);
        for _ in 0..3 {
            board.bind(&closed, finished);
        }
        // #7211: settled pipeline history does not widen the board read.
        board.pipeline(&closed, "succeeded", finished);
        board
            .store
            .update_issue_status(closed.id, IssueStatus::Closed)
            .unwrap();
    }
    board
        .store
        .conn
        .execute(
            "UPDATE issues SET closed_at='2026-01-01T00:00:00.000000000Z'
              WHERE project_id=?1 AND title LIKE 'closed long ago %'",
            [board.project.to_string()],
        )
        .unwrap();
    for n in 0..50 {
        let archived = board.issue(&format!("archived {n}"), Some(1));
        let finished = board.session(SessionStatus::Completed);
        for _ in 0..3 {
            board.bind(&archived, finished);
        }
    }
    board
        .store
        .conn
        .execute(
            "UPDATE issues SET archived_at='2026-01-01T00:00:00.000000000Z'
              WHERE project_id=?1 AND title LIKE 'archived %'",
            [board.project.to_string()],
        )
        .unwrap();
    for _ in 0..200 {
        board.bind(&bound, worker);
    }
    let launches: i64 = board
        .store
        .conn
        .query_row(
            "SELECT COUNT(*) FROM harness_manager_v2_operations WHERE kind=?1",
            [ACTION_KIND],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(launches, 1 + 900 + 150 + 200);

    let (after, large) = vm_ops_during(&mut board.store, |store| {
        store.get_issue_board(&request).unwrap()
    });
    let cards = |read: &IssueBoardV1| {
        read.columns
            .iter()
            .map(|page| (page.column, page.total, page.cards.clone()))
            .collect::<Vec<_>>()
    };
    assert_eq!(cards(&after), cards(&before), "history changes no card");
    assert_eq!(
        board
            .card(&after, &bound)
            .worker
            .map(|worker| worker.session_id),
        Some(worker)
    );
    eprintln!("Issue board read vm ops: {small} -> {large} with {launches} launches");
    assert!(
        large <= small + small / 10,
        "board read work grew with retained launch history: {small} -> {large}"
    );

    let plan: Vec<String> = board
        .store
        .conn
        .prepare(&format!("EXPLAIN QUERY PLAN {BOARD_SQL}"))
        .unwrap()
        .query_map(
            params![
                board.project.to_string(),
                "2026-10-01T00:00:00.000000000Z",
                None::<String>,
                None::<String>,
                None::<i64>,
                51,
                None::<String>,
                None::<String>,
                None::<String>,
                None::<String>,
                None::<String>,
                "[]",
                "[]",
                "[]",
                None::<String>,
                None::<i64>,
                false,
            ],
            |row| row.get::<_, String>(3),
        )
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert!(
        plan.iter()
            .any(|step| step.starts_with("SEARCH o USING INDEX issue_board_operation_binding (")),
        "the newest launch is one index seek: {plan:#?}"
    );
    assert!(
        plan.iter()
            .any(|step| step.contains("USING INDEX idx_topology_executions_active")),
        "live executions come from the partial live index, never a table scan: {plan:#?}"
    );
    assert!(
        plan.iter().all(
            |step| !step.starts_with("SCAN topology_executions") && !step.starts_with("SCAN x")
        ),
        "no scan of execution history: {plan:#?}"
    );
    assert!(
        plan.iter().any(
            |step| step.starts_with("SEARCH i USING INDEX issue_board_closed_window")
                && step.contains("closed_at>?")
        ),
        "Closed Issues come from the Done window range: {plan:#?}"
    );
}

#[test]
fn issues_without_a_position_row_get_a_default_order() {
    let board = Board::new();
    let low = board.issue("low priority", Some(4));
    let high = board.issue("high priority", Some(1));
    let read = board.read(None, None);
    assert_eq!(
        board.column_of(&read, &high),
        Some(IssueBoardColumnV1::Ready)
    );
    assert_eq!(
        board.column_of(&read, &low),
        Some(IssueBoardColumnV1::Backlog)
    );
    assert_eq!(
        board.card(&read, &low).rank,
        default_issue_board_rank(Some(4), low.display_number)
    );
    assert!(board.positions().is_empty(), "no backfill rows are needed");
}

/// #6311: a store with a bus tells it which project's board may have changed,
/// per write family. These tests run outside a Tokio runtime, where the bus
/// publishes at once; the coalescing window is pinned in `rsid-config`.
/// A board over a database file: the bus is routed by file, so an in-memory
/// store (which has none) never notes a change.
fn file_board() -> (Board, tempfile::TempDir) {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::open_test_fixture(&directory.path().join("seed.db")).unwrap();
    (Board::on(store), directory)
}

struct BoardEvents {
    bus: std::sync::Arc<rsid_store::bus::EventBus>,
    rx: tokio::sync::broadcast::Receiver<std::sync::Arc<rsid_store::bus::DaemonEvent>>,
}

impl BoardEvents {
    fn on(board: &Board) -> Self {
        let bus = std::sync::Arc::new(rsid_store::bus::EventBus::new(64));
        let rx = bus.subscribe();
        board
            .store
            .set_issue_board_notifier(std::sync::Arc::clone(&bus));
        Self { bus, rx }
    }

    /// The projects named by the `IssueBoardChanged` events since the last call.
    fn projects(&mut self) -> Vec<Uuid> {
        let mut projects = Vec::new();
        while let Ok(event) = self.rx.try_recv() {
            if let rsid_store::bus::DaemonEvent::IssueBoardChanged { project_id } = &*event {
                projects.push(*project_id);
            }
        }
        projects
    }
}

#[test]
fn an_issue_write_publishes_a_board_change_for_its_project() {
    let (board, _dir) = file_board();
    let mut events = BoardEvents::on(&board);
    let issue = board.issue("ready work", Some(2));
    assert_eq!(events.projects(), vec![board.project]);

    let (other, _other_dir) = file_board();
    other
        .store
        .set_issue_board_notifier(std::sync::Arc::clone(&events.bus));
    other.issue("other project", None);
    assert_eq!(events.projects(), vec![other.project]);

    board
        .move_to(&issue, IssueBoardMoveTargetV1::Backlog, None, None)
        .unwrap();
    assert_eq!(events.projects(), vec![board.project]);
    board
        .store
        .update_issue_status(issue.id, IssueStatus::InProgress)
        .unwrap();
    assert_eq!(events.projects(), vec![board.project]);
}

#[test]
fn an_agent_job_state_change_publishes_a_board_change_for_its_project() {
    use rsi_common::agent_jobs::{
        AgentJobResultV1, BuildCommand, BuildJobParams, JobParams, JobState, JobWake,
    };
    use rsid_store::store::agent_jobs::NewAgentJob;
    let (board, _dir) = file_board();
    let mut events = BoardEvents::on(&board);
    let worker = board.session(SessionStatus::Running);
    let id = Uuid::new_v4();
    let new = NewAgentJob {
        id,
        owner_session_id: worker,
        project_id: Some(board.project),
        name: Some("check".into()),
        params: JobParams::Build(BuildJobParams {
            release_members: Vec::new(),
            command: BuildCommand::Check,
            package: None,
            workspace: true,
            all_targets: false,
            release: false,
            no_default_features: false,
            features: Vec::new(),
            shards: Vec::new(),
            bins: Vec::new(),
            cpu_quota_percent: None,
            sha: None,
        }),
        cwd: "/tmp/board".into(),
        unit_name: format!("seed-job-{id}"),
        log_path: format!("/tmp/jobs/{id}.log"),
        status_path: format!("/tmp/jobs/{id}.status"),
        idempotency_key: None,
        wake: JobWake::Owner,
    };
    board
        .store
        .insert_agent_job_in_state(&new, Utc::now(), JobState::Queued)
        .unwrap();
    assert_eq!(events.projects(), vec![board.project], "a job is recorded");
    assert!(board.store.start_queued_agent_job(id, Utc::now()).unwrap());
    assert_eq!(events.projects(), vec![board.project], "a job starts");
    board
        .store
        .settle_agent_job(
            id,
            JobState::Succeeded,
            &AgentJobResultV1::default(),
            false,
            Utc::now(),
        )
        .unwrap();
    assert_eq!(events.projects(), vec![board.project], "a job settles");
}
#[test]
fn a_rolling_queue_entry_transition_publishes_a_board_change_for_its_project() {
    let (board, _dir) = file_board();
    let mut events = BoardEvents::on(&board);
    let worker = board.session(SessionStatus::Running);
    board.enqueue(worker, 'a', None);
    assert_eq!(events.projects(), vec![board.project]);
    let claimed = board
        .store
        .claim_next_rolling_queue_entry(Utc::now())
        .unwrap();
    assert!(claimed.is_some(), "the entry is claimable");
    assert_eq!(events.projects(), vec![board.project]);
}

/// #5437: an initiative row and its live Issue links, written directly (the
/// initiative handler lives in `rsid-ops`, above this crate).
fn initiative_row(board: &Board, title: &str, parent: Option<Uuid>) -> Uuid {
    let id = Uuid::new_v4();
    let now = canonical_timestamp(Utc::now());
    board
        .store
        .conn
        .execute(
            "INSERT INTO initiatives(id,project_id,parent_id,title,strategy,owner,target_date,status,
                update_cadence_days,idempotency_key,creation_fingerprint,row_version,created_at,updated_at)
             VALUES(?1,?2,?3,?4,'why','operator',NULL,'Active',7,?1,?5,1,?6,?6)",
            params![
                id.to_string(),
                board.project.to_string(),
                parent.map(|parent| parent.to_string()),
                title,
                "0".repeat(64),
                now,
            ],
        )
        .unwrap();
    id
}

fn link_row(board: &Board, initiative: Uuid, issue: &Issue) {
    board
        .store
        .conn
        .execute(
            "INSERT INTO initiative_issues(id,project_id,initiative_id,issue_id,linked_at)
             VALUES(?1,?2,?3,?4,?5)",
            params![
                Uuid::new_v4().to_string(),
                board.project.to_string(),
                initiative.to_string(),
                issue.id.to_string(),
                canonical_timestamp(Utc::now()),
            ],
        )
        .unwrap();
}

/// #5437: the board filtered by an initiative shows only the Issues linked to
/// it or to a sub-initiative, counts only those in the column totals, pages by
/// cursor inside the filter, and an unlinked Issue leaves it.
#[test]
fn board_filters_by_initiative_across_sub_initiatives() {
    let board = Board::new();
    let root = initiative_row(&board, "root", None);
    let child = initiative_row(&board, "child", Some(root));
    let other = initiative_row(&board, "other", None);
    let direct = board.issue("linked to root", Some(1));
    let nested: Vec<Issue> = (0..3)
        .map(|n| board.issue(&format!("linked to child {n}"), Some(1)))
        .collect();
    let elsewhere = board.issue("linked to other", Some(1));
    let unlinked = board.issue("unlinked", Some(1));
    let finished = board.issue("closed under child", Some(3));
    board
        .store
        .update_issue_status(finished.id, IssueStatus::Closed)
        .unwrap();
    link_row(&board, root, &direct);
    for issue in &nested {
        link_row(&board, child, issue);
    }
    link_row(&board, child, &finished);
    link_row(&board, other, &elsewhere);

    let read = |initiative: Option<Uuid>, column, after| {
        board
            .store
            .get_issue_board(&GetIssueBoardRequestV1 {
                project_id: board.project,
                column,
                after,
                limit: Some(2),
                done_window_hours: None,
                initiative_id: initiative,
                filters: None,
            })
            .unwrap()
    };
    let page_of = |read: &IssueBoardV1, column| {
        read.columns
            .iter()
            .find(|page| page.column == column)
            .cloned()
            .unwrap()
    };

    // The root's subtree: its own Issue, the child's three and the child's Done card.
    let filtered = read(Some(root), None, None);
    let ready = page_of(&filtered, IssueBoardColumnV1::Ready);
    assert_eq!(
        ready.total, 4,
        "linked Issues only, not the 6 Ready overall"
    );
    assert_eq!(
        ready.cards.len(),
        2,
        "the page size holds inside the filter"
    );
    let done = page_of(&filtered, IssueBoardColumnV1::Done);
    assert_eq!(
        done.cards
            .iter()
            .map(|card| card.issue_id)
            .collect::<Vec<_>>(),
        vec![finished.id]
    );
    // The keyset cursor walks the filtered column.
    let second = read(
        Some(root),
        Some(IssueBoardColumnV1::Ready),
        ready.next_cursor.clone(),
    );
    let mut seen: Vec<Uuid> = ready.cards.iter().map(|card| card.issue_id).collect();
    seen.extend(
        page_of(&second, IssueBoardColumnV1::Ready)
            .cards
            .iter()
            .map(|card| card.issue_id),
    );
    seen.sort();
    let mut expected: Vec<Uuid> = std::iter::once(direct.id)
        .chain(nested.iter().map(|issue| issue.id))
        .collect();
    expected.sort();
    assert_eq!(seen, expected);
    assert!(!seen.contains(&elsewhere.id) && !seen.contains(&unlinked.id));

    // A child filter excludes the parent's own Issue; another initiative shows its own.
    assert_eq!(
        page_of(&read(Some(child), None, None), IssueBoardColumnV1::Ready).total,
        3
    );
    let only_other = read(Some(other), None, None);
    assert_eq!(
        page_of(&only_other, IssueBoardColumnV1::Ready)
            .cards
            .iter()
            .map(|card| card.issue_id)
            .collect::<Vec<_>>(),
        vec![elsewhere.id]
    );
    // No filter reads the whole board, and an unknown initiative reads nothing.
    assert_eq!(
        page_of(&read(None, None, None), IssueBoardColumnV1::Ready).total,
        6
    );
    let unknown = read(Some(Uuid::new_v4()), None, None);
    assert!(
        unknown
            .columns
            .iter()
            .all(|page| page.total == 0 && page.cards.is_empty())
    );

    // Unlinking drops the Issue from the filter (the link is soft-deleted).
    board
        .store
        .conn
        .execute(
            "UPDATE initiative_issues SET unlinked_at=?1 WHERE issue_id=?2",
            params![canonical_timestamp(Utc::now()), direct.id.to_string()],
        )
        .unwrap();
    assert_eq!(
        page_of(&read(Some(root), None, None), IssueBoardColumnV1::Ready).total,
        3
    );
}

/// #6477: the Issues table (ListIssuesPage) filtered by an initiative lists the
/// Issues linked to it or a sub-initiative, every status included, walks them
/// by cursor inside the filter, composes with the other filters, and drops an
/// unlinked Issue, with the board's semantics (#5437).
#[test]
fn issue_table_filters_by_initiative_across_sub_initiatives() {
    use rsi_common::issue_workspace::{
        IssueWorkspaceReadinessFilterV1, IssueWorkspaceSortV1, ListIssuesPageRequestV1,
        PageDirectionV1,
    };
    let board = Board::new();
    let root = initiative_row(&board, "root", None);
    let child = initiative_row(&board, "child", Some(root));
    let other = initiative_row(&board, "other", None);
    let direct = board.issue("linked to root", Some(1));
    let nested: Vec<Issue> = (0..3)
        .map(|n| board.issue(&format!("linked to child {n}"), Some(2)))
        .collect();
    let elsewhere = board.issue("linked to other", Some(1));
    let unlinked = board.issue("unlinked", Some(1));
    let finished = board.issue("closed under child", Some(3));
    board
        .store
        .update_issue_status(finished.id, IssueStatus::Closed)
        .unwrap();
    link_row(&board, root, &direct);
    for issue in &nested {
        link_row(&board, child, issue);
    }
    link_row(&board, child, &finished);
    link_row(&board, other, &elsewhere);

    let request = |initiative: Option<Uuid>| ListIssuesPageRequestV1 {
        project_id: board.project,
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
        initiative_id: initiative,
    };
    // Every row of a filter, page by page; also the number of pages read.
    let walk = |first: ListIssuesPageRequestV1| {
        let mut seen = Vec::new();
        let mut pages = 0;
        let mut next = Some(first);
        while let Some(page_request) = next.take() {
            let page = board
                .store
                .list_issue_workspace_page(&page_request)
                .unwrap();
            pages += 1;
            assert!(
                page.rows.len() <= 2,
                "the page size holds inside the filter"
            );
            seen.extend(page.rows.iter().map(|row| row.issue.id));
            next = page.next_cursor.map(|cursor| ListIssuesPageRequestV1 {
                cursor: Some(cursor),
                ..page_request.clone()
            });
        }
        seen.sort();
        (seen, pages)
    };
    let sorted = |ids: Vec<Uuid>| {
        let mut ids = ids;
        ids.sort();
        ids
    };

    // The root's subtree: its own Issue, the child's three and the closed one,
    // over three pages of two (the cursor walks the filtered rows only).
    let (seen, pages) = walk(request(Some(root)));
    let mut expected: Vec<Uuid> = std::iter::once(direct.id)
        .chain(nested.iter().map(|issue| issue.id))
        .chain(std::iter::once(finished.id))
        .collect();
    expected = sorted(expected);
    assert_eq!(seen, expected);
    assert_eq!(
        pages, 3,
        "5 filtered rows, not the 7 overall, in pages of 2"
    );

    // A child filter excludes the parent's own Issue; another initiative shows its own.
    let child_rows: Vec<Uuid> = nested
        .iter()
        .map(|issue| issue.id)
        .chain(std::iter::once(finished.id))
        .collect();
    assert_eq!(walk(request(Some(child))).0, sorted(child_rows));
    assert_eq!(walk(request(Some(other))).0, vec![elsewhere.id]);

    // No filter lists every Issue, and an unknown initiative lists none.
    let (all, _) = walk(request(None));
    assert_eq!(all.len(), 7);
    assert!(all.contains(&unlinked.id));
    assert_eq!(walk(request(Some(Uuid::new_v4()))).0, Vec::<Uuid>::new());

    // It composes with the other filters: Closed under the root is the one Issue.
    assert_eq!(
        walk(ListIssuesPageRequestV1 {
            statuses: vec![IssueStatus::Closed],
            ..request(Some(root))
        })
        .0,
        vec![finished.id]
    );
    assert_eq!(
        walk(ListIssuesPageRequestV1 {
            priorities: vec![2],
            ..request(Some(root))
        })
        .0,
        sorted(nested.iter().map(|issue| issue.id).collect())
    );

    // Unlinking drops the Issue from the filter (the link is soft-deleted).
    board
        .store
        .conn
        .execute(
            "UPDATE initiative_issues SET unlinked_at=?1 WHERE issue_id=?2",
            params![canonical_timestamp(Utc::now()), direct.id.to_string()],
        )
        .unwrap();
    let (after_unlink, _) = walk(request(Some(root)));
    assert_eq!(after_unlink.len(), 4);
    assert!(after_unlink.contains(&finished.id));
}

impl Board {
    /// A topology execution (`status`) whose `inputs.issue` names `issue` as
    /// `resolve_issue_input` writes it, with one running session node
    /// `implement` on `node`. Returns the execution id.
    fn pipeline(&self, issue: &Issue, status: &str, node: Uuid) -> Uuid {
        self.pipeline_in(issue, status, node, self.project)
    }

    fn pipeline_in(&self, issue: &Issue, status: &str, node: Uuid, project: Uuid) -> Uuid {
        let execution = Uuid::new_v4();
        let input = serde_json::json!({"issue": {
            "display_number": issue.display_number,
            "title": issue.title,
            "body": issue.body,
            "project_id": project,
        }});
        let now = canonical_timestamp(Utc::now());
        self.store
            .conn
            .execute(
                "INSERT INTO topology_executions (id,topology_name_snapshot,workflow_id,
                    definition_json,definition_digest,project_id,requested_by_kind,repo_root,
                    base_commit,custody_plan_json,status,input_json,created_at,updated_at)
                 VALUES (?1,'issue-pipeline','wf','{}','d',?2,'manager','/tmp/repo',
                    '0000000000000000000000000000000000000000','{}',?3,?4,?5,?5)",
                params![
                    execution.to_string(),
                    self.project.to_string(),
                    status,
                    input.to_string(),
                    now
                ],
            )
            .unwrap();
        self.store
            .conn
            .execute(
                "INSERT INTO topology_node_attempts (id,execution_id,node_id,iteration,attempt_no,
                    node_kind,status,dedup_key,session_id,input_json,created_at,updated_at)
                 VALUES (?1,?2,'implement',0,1,'session','running',?3,?4,'{}',?5,?5)",
                params![
                    Uuid::new_v4().to_string(),
                    execution.to_string(),
                    format!("dedup-{execution}"),
                    node.to_string(),
                    now
                ],
            )
            .unwrap();
        execution
    }

    fn held(&self, title: &str, assignee: &str) -> Issue {
        self.store
            .create_issue(&NewIssue {
                project_id: self.project,
                title: title.into(),
                body: String::new(),
                priority: Some(2),
                labels: vec!["kanban".into()],
                created_by_session_id: None,
                assignee: Some(assignee.into()),
                idea_id: None,
                source_event_id: None,
                source_finding_ref: None,
            })
            .unwrap()
    }
}

/// #7211: an execution-driven Issue moves In progress -> Verifying -> Landing
/// -> Done with no Issue-bound launch, and the card names the execution.
#[test]
fn a_live_topology_execution_drives_the_card_through_the_board_7211() {
    let board = Board::new();
    let issue = board.issue("worked by a pipeline", Some(2));
    let idle = board.issue("no pipeline", Some(2));
    let settled = board.issue("pipeline already succeeded", Some(2));
    let node = board.session(SessionStatus::Completed);
    let execution = board.pipeline(&issue, "running", node);
    board.pipeline(
        &settled,
        "succeeded",
        board.session(SessionStatus::Completed),
    );
    let label = format!("pipeline {} · implement", &execution.to_string()[..8]);

    let read = board.read(None, None);
    assert_eq!(
        board.column_of(&read, &issue),
        Some(IssueBoardColumnV1::InProgress)
    );
    let card = board.card(&read, &issue);
    let source = card.source.expect("the card names its execution");
    assert_eq!(source.kind, IssueBoardLiveSourceKindV1::Pipeline);
    assert_eq!(source.label, label);
    assert_eq!(source.execution_id, Some(execution));
    assert_eq!(source.node.as_deref(), Some("implement"));
    assert_eq!(
        board.column_of(&read, &idle),
        Some(IssueBoardColumnV1::Ready)
    );
    assert_eq!(
        board.column_of(&read, &settled),
        Some(IssueBoardColumnV1::Ready)
    );
    assert!(board.card(&read, &idle).source.is_none());

    // A move out of the live column is refused and names the execution.
    let refused = refusal(
        board
            .move_to(&issue, IssueBoardMoveTargetV1::Backlog, None, None)
            .unwrap_err(),
    );
    assert!(refused.reason.contains(&label), "{}", refused.reason);

    // The node session parks on its own scoped_test.
    let job = board.job(node, true, "running");
    let read = board.read(None, None);
    assert_eq!(
        board.column_of(&read, &issue),
        Some(IssueBoardColumnV1::Verifying)
    );
    board
        .store
        .conn
        .execute(
            "UPDATE agent_jobs SET state='succeeded', finished_at='2026-10-29T01:00:00.000000000Z',
                 row_version=row_version+1 WHERE id=?1",
            [job.to_string()],
        )
        .unwrap();
    let read = board.read(None, None);
    assert_eq!(
        board.column_of(&read, &issue),
        Some(IssueBoardColumnV1::InProgress)
    );

    // The land node's entry is sourced from the node session (an entry
    // enqueued before #7211 names no Issue) and, from now on, names the Issue.
    board.enqueue(node, 'a', None);
    let read = board.read(None, None);
    assert_eq!(
        board.column_of(&read, &issue),
        Some(IssueBoardColumnV1::Landing)
    );
    assert_eq!(
        board.column_of(&read, &idle),
        Some(IssueBoardColumnV1::Ready)
    );

    // Done follows the Issue's close.
    board
        .store
        .update_issue_status(issue.id, IssueStatus::Closed)
        .unwrap();
    let read = board.read(None, None);
    assert_eq!(
        board.column_of(&read, &issue),
        Some(IssueBoardColumnV1::Done)
    );
    assert!(board.card(&read, &issue).source.is_none());
}

/// #7211: a land entry that names the Issue (what the topology land node now
/// passes) puts the card in Landing with no session link to the execution.
#[test]
fn a_queue_entry_naming_the_issue_lands_the_pipeline_card_7211() {
    let board = Board::new();
    let issue = board.issue("worked by a pipeline", Some(2));
    let node = board.session(SessionStatus::Completed);
    board.pipeline(&issue, "running", node);
    board.enqueue(
        board.session(SessionStatus::Completed),
        'b',
        Some(issue.display_number),
    );
    let read = board.read(None, None);
    assert_eq!(
        board.column_of(&read, &issue),
        Some(IssueBoardColumnV1::Landing)
    );
    assert!(board.card(&read, &issue).source.is_some());
}

/// #7211: an execution that names another project's Issue snapshot, or a
/// blocked or cancelling one, never moves a card.
#[test]
fn only_a_live_execution_of_the_same_project_moves_a_card_7211() {
    let board = Board::new();
    let foreign = board.issue("foreign snapshot", Some(2));
    let blocked = board.issue("blocked execution", Some(2));
    let cancelling = board.issue("cancelling execution", Some(2));
    let accepted = board.issue("accepted execution", Some(2));
    let node = || board.session(SessionStatus::Completed);
    board.pipeline_in(&foreign, "running", node(), Uuid::new_v4());
    board.pipeline(&blocked, "blocked", node());
    board.pipeline(&cancelling, "cancelling", node());
    board.pipeline(&accepted, "accepted", node());
    let read = board.read(None, None);
    for issue in [&foreign, &blocked, &cancelling] {
        assert_eq!(
            board.column_of(&read, issue),
            Some(IssueBoardColumnV1::Ready),
            "{}",
            issue.title
        );
    }
    assert_eq!(
        board.column_of(&read, &accepted),
        Some(IssueBoardColumnV1::InProgress)
    );
}

/// #7211: a satellite hold (`assignee` `satellite:<label> ...`) with no hub
/// work shows In progress with a satellite marker; other assignees do not.
#[test]
fn a_satellite_hold_shows_in_progress_with_its_marker_7211() {
    let board = Board::new();
    let held = board.held("held by a satellite", "satellite:arch-laptop implementing");
    let bare = board.held("bare label, mixed case", " Satellite:lap2 ");
    let human = board.held("assigned to a person", "satellite-ish owner");
    let ready = board.issue("unassigned", Some(2));
    let read = board.read(None, None);
    for issue in [&held, &bare] {
        assert_eq!(
            board.column_of(&read, issue),
            Some(IssueBoardColumnV1::InProgress),
            "{}",
            issue.title
        );
    }
    let marker = |issue: &Issue| board.card(&read, issue).source.expect("satellite marker");
    assert_eq!(marker(&held).kind, IssueBoardLiveSourceKindV1::Satellite);
    assert_eq!(marker(&held).label, "satellite arch-laptop");
    assert_eq!(marker(&held).satellite.as_deref(), Some("arch-laptop"));
    assert_eq!(marker(&bare).label, "satellite lap2");
    for issue in [&human, &ready] {
        assert_eq!(
            board.column_of(&read, issue),
            Some(IssueBoardColumnV1::Ready)
        );
        assert!(board.card(&read, issue).source.is_none());
    }

    // The hold gives way to hub-side live work: the execution names the card.
    let node = board.session(SessionStatus::Completed);
    let execution = board.pipeline(&held, "running", node);
    let read = board.read(None, None);
    let source = board.card(&read, &held).source.unwrap();
    assert_eq!(source.kind, IssueBoardLiveSourceKindV1::Pipeline);
    assert_eq!(source.execution_id, Some(execution));
}
