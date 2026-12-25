use super::Store;
use crate::error::{DaemonError, Result, issue_workspace_error};
use rsi_common::issue_workspace::{
    GetIssueInProjectRequestV1, IssueDependencyCursorV1, IssueDependencyDirectionV1,
    IssueDependencyItemV1, IssueDependencyPageV1, IssueWorkspaceCursorV1,
    IssueWorkspaceErrorCodeV1, IssueWorkspacePageV1, IssueWorkspaceProvenanceV1,
    IssueWorkspaceReadinessFilterV1, IssueWorkspaceReadinessV1, IssueWorkspaceRowV1,
    IssueWorkspaceSortV1, ListIssueDependenciesRequestV1, ListIssueEventsV2RequestV1,
    ListIssueHandoffsRequestV1, ListIssueHandoffsResultV1, ListIssuesPageRequestV1,
    PageDirectionV1,
};
use rsi_common::types::{Issue, IssueArchiveFilterV1, IssueEventPageV1, IssueStatus};
use rsid_store::store::row_mappers::{IssueRow, dep_from_row, issue_event_from_row, map_issue_row};
use rsid_store::store::{canonical_timestamp, issue_query_number, parse_timestamp};
use rusqlite::{OptionalExtension, params};
use uuid::Uuid;

#[path = "issue_workspace_queries.rs"]
mod workspace_queries;

const ISSUE_COLUMNS: &str = "id, project_id, display_number, title, body, status, priority, labels, \
     created_by_session_id, assignee, idea_id, source_event_id, source_finding_ref, created_at, updated_at, closed_at, \
     row_version, archived_at";

const QUALIFIED_ISSUE_COLUMNS: &str = "i.id, i.project_id, i.display_number, i.title, i.body, i.status, i.priority, i.labels, \
     i.created_by_session_id, i.assignee, i.idea_id, i.source_event_id, i.source_finding_ref, i.created_at, i.updated_at, \
     i.closed_at, i.row_version, i.archived_at";

const ISSUE_EVENT_COLUMNS: &str = "id, project_id, issue_id, sequence, operation, actor_kind, actor_session_id, \
     owning_epic_id, actor_label, expected_row_version, resulting_row_version, idempotency_key, request_fingerprint, \
     request_json, result_json, occurred_at";

fn bind_value(
    values: &mut Vec<rusqlite::types::Value>,
    value: impl Into<rusqlite::types::Value>,
) -> String {
    values.push(value.into());
    format!("?{}", values.len())
}

fn issue_workspace_cursor(issue: &Issue, sort: IssueWorkspaceSortV1) -> IssueWorkspaceCursorV1 {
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

fn dependency_cursor(item: &IssueDependencyItemV1) -> IssueDependencyCursorV1 {
    IssueDependencyCursorV1 {
        display_number: item.related_issue.display_number,
        issue_id: item.related_issue.id,
    }
}

#[rsid_store_ext::store_ext(IssueWorkspaceStore)]
impl Store {
    pub fn list_issue_workspace_page(
        &self,
        request: &ListIssuesPageRequestV1,
    ) -> Result<IssueWorkspacePageV1> {
        Self::list_issue_workspace_page_on(&self.conn, request)
    }

    pub fn list_issue_workspace_page_on(
        conn: &rusqlite::Connection,
        request: &ListIssuesPageRequestV1,
    ) -> Result<IssueWorkspacePageV1> {
        request.validate().map_err(|_| {
            issue_workspace_error(IssueWorkspaceErrorCodeV1::InvalidRequest, None, None, None)
        })?;
        if let Some(cursor) = &request.cursor {
            let cursor_issue = conn
                .query_row(
                    &format!("SELECT {ISSUE_COLUMNS} FROM issues WHERE id=?1 AND project_id=?2"),
                    params![
                        match cursor {
                            IssueWorkspaceCursorV1::UpdatedDesc { issue_id, .. }
                            | IssueWorkspaceCursorV1::DisplayNumberAsc { issue_id, .. }
                            | IssueWorkspaceCursorV1::PriorityAsc { issue_id, .. } => {
                                issue_id.to_string()
                            }
                        },
                        request.project_id.to_string()
                    ],
                    map_issue_row,
                )
                .optional()?
                .map(IssueRow::into_issue)
                .transpose()?;
            if cursor_issue
                .as_ref()
                .map(|issue| issue_workspace_cursor(issue, request.sort))
                .as_ref()
                != Some(cursor)
            {
                return Err(issue_workspace_error(
                    IssueWorkspaceErrorCodeV1::StaleCursor,
                    None,
                    None,
                    None,
                ));
            }
        }
        let archive = match request.archive {
            IssueArchiveFilterV1::Active => 0,
            IssueArchiveFilterV1::Archived => 1,
            IssueArchiveFilterV1::All => 2,
        };
        let statuses = serde_json::to_string(
            &request
                .statuses
                .iter()
                .map(|status| status.as_str())
                .collect::<Vec<_>>(),
        )?;
        let priorities = serde_json::to_string(&request.priorities)?;
        let labels_all = serde_json::to_string(&request.labels_all)?;
        let labels_any = serde_json::to_string(&request.labels_any)?;
        let provenance = request.provenance.iter().fold(0, |flags, item| {
            flags
                | match item {
                    IssueWorkspaceProvenanceV1::Operator => 1,
                    IssueWorkspaceProvenanceV1::Session => 2,
                    IssueWorkspaceProvenanceV1::Idea => 4,
                    IssueWorkspaceProvenanceV1::Finding => 8,
                }
        });
        let pattern = request.query.as_ref().map(|query| format!("%{query}%"));
        let (number, exact) = issue_query_number(request.query.as_deref());
        let readiness = match request.readiness {
            IssueWorkspaceReadinessFilterV1::Any => 0,
            IssueWorkspaceReadinessFilterV1::Ready => 1,
            IssueWorkspaceReadinessFilterV1::Blocked => 2,
        };
        let forward = request.direction == PageDirectionV1::Forward;
        let sql = match (request.sort, forward, exact) {
            (IssueWorkspaceSortV1::UpdatedDesc, true, true) => {
                workspace_queries::EXACT_UPDATED_FORWARD
            }
            (IssueWorkspaceSortV1::UpdatedDesc, false, true) => {
                workspace_queries::EXACT_UPDATED_BACKWARD
            }
            (IssueWorkspaceSortV1::DisplayNumberAsc, true, true) => {
                workspace_queries::EXACT_NUMBER_FORWARD
            }
            (IssueWorkspaceSortV1::DisplayNumberAsc, false, true) => {
                workspace_queries::EXACT_NUMBER_BACKWARD
            }
            (IssueWorkspaceSortV1::PriorityAsc, true, true) => {
                workspace_queries::EXACT_PRIORITY_FORWARD
            }
            (IssueWorkspaceSortV1::PriorityAsc, false, true) => {
                workspace_queries::EXACT_PRIORITY_BACKWARD
            }
            (IssueWorkspaceSortV1::UpdatedDesc, true, false) => workspace_queries::UPDATED_FORWARD,
            (IssueWorkspaceSortV1::UpdatedDesc, false, false) => {
                workspace_queries::UPDATED_BACKWARD
            }
            (IssueWorkspaceSortV1::DisplayNumberAsc, true, false) => {
                workspace_queries::NUMBER_FORWARD
            }
            (IssueWorkspaceSortV1::DisplayNumberAsc, false, false) => {
                workspace_queries::NUMBER_BACKWARD
            }
            (IssueWorkspaceSortV1::PriorityAsc, true, false) => workspace_queries::PRIORITY_FORWARD,
            (IssueWorkspaceSortV1::PriorityAsc, false, false) => {
                workspace_queries::PRIORITY_BACKWARD
            }
        };
        use rusqlite::types::Value;
        let (position, null_rank, display_number, issue_id) = match &request.cursor {
            Some(IssueWorkspaceCursorV1::UpdatedDesc {
                updated_at,
                display_number,
                issue_id,
            }) => (
                Value::Text(canonical_timestamp(*updated_at)),
                0,
                *display_number,
                issue_id.to_string(),
            ),
            Some(IssueWorkspaceCursorV1::DisplayNumberAsc {
                display_number,
                issue_id,
            }) => (Value::Null, 0, *display_number, issue_id.to_string()),
            Some(IssueWorkspaceCursorV1::PriorityAsc {
                priority,
                display_number,
                issue_id,
            }) => (
                Value::Integer(i64::from(priority.unwrap_or(0))),
                i64::from(priority.is_none()),
                *display_number,
                issue_id.to_string(),
            ),
            None => (
                match request.sort {
                    IssueWorkspaceSortV1::UpdatedDesc => Value::Text(
                        if forward {
                            "9999-12-31T23:59:59.999999999Z"
                        } else {
                            ""
                        }
                        .into(),
                    ),
                    IssueWorkspaceSortV1::PriorityAsc => Value::Integer(0),
                    IssueWorkspaceSortV1::DisplayNumberAsc => Value::Null,
                },
                i64::from(!forward),
                if forward { 0 } else { i64::MAX },
                if forward {
                    Uuid::nil().to_string()
                } else {
                    Uuid::from_u128(u128::MAX).to_string()
                },
            ),
        };
        let rows = conn
            .prepare(sql)?
            .query_map(
                params![
                    request.project_id.to_string(),
                    archive,
                    statuses,
                    priorities,
                    request.assignee,
                    request.unassigned,
                    labels_all,
                    labels_any,
                    provenance,
                    pattern,
                    number,
                    exact,
                    readiness,
                    request.initiative_id.map(|id| id.to_string()),
                    position,
                    null_rank,
                    display_number,
                    issue_id,
                    i64::from(request.limit) + 1,
                ],
                |row| {
                    Ok((
                        map_issue_row(row)?,
                        row.get::<_, i64>(18)?,
                        row.get::<_, i64>(19)?,
                    ))
                },
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut result = rows
            .into_iter()
            .map(|(row, open_blocker_count, dependent_count)| {
                let issue = row.into_issue()?;
                let readiness = if issue.archived_at.is_some() || issue.status != IssueStatus::Open
                {
                    IssueWorkspaceReadinessV1::NotEligible
                } else if open_blocker_count > 0 {
                    IssueWorkspaceReadinessV1::Blocked
                } else {
                    IssueWorkspaceReadinessV1::Ready
                };
                Ok(IssueWorkspaceRowV1 {
                    issue,
                    readiness,
                    open_blocker_count: u32::try_from(open_blocker_count).map_err(|_| {
                        DaemonError::Store("Issue blocker count is out of range".into())
                    })?,
                    dependent_count: u32::try_from(dependent_count).map_err(|_| {
                        DaemonError::Store("Issue dependent count is out of range".into())
                    })?,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let has_more = result.len() > request.limit as usize;
        if has_more {
            result.pop();
        }
        if !forward {
            result.reverse();
        }
        let first = result
            .first()
            .map(|row| issue_workspace_cursor(&row.issue, request.sort));
        let last = result
            .last()
            .map(|row| issue_workspace_cursor(&row.issue, request.sort));
        let (previous_cursor, next_cursor) = if forward {
            (
                request.cursor.as_ref().and(first),
                has_more.then_some(last).flatten(),
            )
        } else {
            (
                has_more.then_some(first).flatten(),
                request.cursor.as_ref().and(last),
            )
        };
        Ok(IssueWorkspacePageV1 {
            rows: result,
            previous_cursor,
            next_cursor,
        })
    }

    pub fn get_issue_workspace_in_project(
        &self,
        request: &GetIssueInProjectRequestV1,
    ) -> Result<Option<IssueWorkspaceRowV1>> {
        let tx = self.conn.unchecked_transaction()?;
        let result = Self::get_issue_workspace_in_project_on(&tx, request)?;
        tx.commit()?;
        Ok(result)
    }

    pub fn get_issue_workspace_in_project_on(
        conn: &rusqlite::Connection,
        request: &GetIssueInProjectRequestV1,
    ) -> Result<Option<IssueWorkspaceRowV1>> {
        request.validate().map_err(|_| {
            issue_workspace_error(
                IssueWorkspaceErrorCodeV1::InvalidRequest,
                Some(request.issue_id),
                None,
                None,
            )
        })?;
        let Some(issue) =
            Self::get_issue_in_project_tx(conn, request.project_id, request.issue_id)?
        else {
            let exists: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM issues WHERE id=?1)",
                params![request.issue_id.to_string()],
                |row| row.get(0),
            )?;
            if exists {
                return Err(issue_workspace_error(
                    IssueWorkspaceErrorCodeV1::NotFoundInProject,
                    Some(request.issue_id),
                    None,
                    None,
                ));
            }
            return Ok(None);
        };
        let open_blocker_count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM issue_deps d
             JOIN issues b ON b.id=d.depends_on_id AND b.project_id=d.project_id
             WHERE d.project_id=?1 AND d.issue_id=?2 AND b.archived_at IS NULL
               AND b.status IN ('Open','InProgress')",
            params![request.project_id.to_string(), request.issue_id.to_string()],
            |row| row.get(0),
        )?;
        let dependent_count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM issue_deps WHERE project_id=?1 AND depends_on_id=?2",
            params![request.project_id.to_string(), request.issue_id.to_string()],
            |row| row.get(0),
        )?;
        let readiness = if issue.archived_at.is_some() || issue.status != IssueStatus::Open {
            IssueWorkspaceReadinessV1::NotEligible
        } else if open_blocker_count > 0 {
            IssueWorkspaceReadinessV1::Blocked
        } else {
            IssueWorkspaceReadinessV1::Ready
        };
        Ok(Some(IssueWorkspaceRowV1 {
            issue,
            readiness,
            open_blocker_count: u32::try_from(open_blocker_count)
                .map_err(|_| DaemonError::Store("Issue blocker count is out of range".into()))?,
            dependent_count: u32::try_from(dependent_count)
                .map_err(|_| DaemonError::Store("Issue dependent count is out of range".into()))?,
        }))
    }

    pub fn list_issue_workspace_dependencies(
        &self,
        request: &ListIssueDependenciesRequestV1,
    ) -> Result<IssueDependencyPageV1> {
        request.validate().map_err(|_| {
            issue_workspace_error(
                IssueWorkspaceErrorCodeV1::InvalidRequest,
                Some(request.issue_id),
                None,
                None,
            )
        })?;
        let tx = self.conn.unchecked_transaction()?;
        if Self::get_issue_in_project_tx(&tx, request.project_id, request.issue_id)?.is_none() {
            return Err(issue_workspace_error(
                IssueWorkspaceErrorCodeV1::NotFoundInProject,
                Some(request.issue_id),
                None,
                None,
            ));
        }
        if let Some(cursor) = &request.cursor {
            let relation = match request.direction {
                IssueDependencyDirectionV1::BlockedBy => {
                    "d.issue_id=?2 AND d.depends_on_id=?3 AND i.id=d.depends_on_id"
                }
                IssueDependencyDirectionV1::Blocks => {
                    "d.depends_on_id=?2 AND d.issue_id=?3 AND i.id=d.issue_id"
                }
            };
            let stored_display_number = tx
                .query_row(
                    &format!(
                        "SELECT i.display_number FROM issue_deps d \
                         JOIN issues i ON i.project_id=d.project_id \
                         WHERE d.project_id=?1 AND {relation}"
                    ),
                    params![
                        request.project_id.to_string(),
                        request.issue_id.to_string(),
                        cursor.issue_id.to_string()
                    ],
                    |row| row.get::<_, i64>(0),
                )
                .optional()?;
            if stored_display_number != Some(cursor.display_number) {
                return Err(issue_workspace_error(
                    IssueWorkspaceErrorCodeV1::InvalidRequest,
                    Some(request.issue_id),
                    None,
                    None,
                ));
            }
        }
        let mut values = vec![
            request.project_id.to_string().into(),
            request.issue_id.to_string().into(),
        ];
        let relation = match request.direction {
            IssueDependencyDirectionV1::BlockedBy => "d.issue_id=?2 AND i.id=d.depends_on_id",
            IssueDependencyDirectionV1::Blocks => "d.depends_on_id=?2 AND i.id=d.issue_id",
        };
        let mut cursor_clause = String::new();
        if let Some(cursor) = &request.cursor {
            let number = bind_value(&mut values, cursor.display_number);
            let id = bind_value(&mut values, cursor.issue_id.to_string());
            let operator = if request.page_direction == PageDirectionV1::Forward {
                ">"
            } else {
                "<"
            };
            cursor_clause = format!(
                " AND (i.display_number{operator}{number} OR (i.display_number={number} AND i.id{operator}{id}))"
            );
        }
        let forward = request.page_direction == PageDirectionV1::Forward;
        let order = if forward {
            "i.display_number ASC, i.id ASC"
        } else {
            "i.display_number DESC, i.id DESC"
        };
        let limit = bind_value(&mut values, i64::from(request.limit) + 1);
        let sql = format!(
            "SELECT {QUALIFIED_ISSUE_COLUMNS}, d.project_id, d.issue_id, d.depends_on_id, d.created_at
             FROM issue_deps d JOIN issues i ON i.project_id=d.project_id
             WHERE d.project_id=?1 AND {relation}{cursor_clause}
             ORDER BY {order} LIMIT {limit}"
        );
        let rows = tx
            .prepare(&sql)?
            .query_map(rusqlite::params_from_iter(values.iter()), |row| {
                Ok((
                    map_issue_row(row)?,
                    row.get::<_, String>(18)?,
                    row.get::<_, String>(19)?,
                    row.get::<_, String>(20)?,
                    row.get::<_, String>(21)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut items = rows
            .into_iter()
            .map(|(issue, project, dependent, blocker, created)| {
                Ok(IssueDependencyItemV1 {
                    dependency: dep_from_row((project, dependent, blocker, created))?,
                    related_issue: issue.into_issue()?,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let has_more = items.len() > request.limit as usize;
        if has_more {
            items.pop();
        }
        if !forward {
            items.reverse();
        }
        let first = items.first().map(dependency_cursor);
        let last = items.last().map(dependency_cursor);
        let (previous_cursor, next_cursor) = if forward {
            (
                request.cursor.as_ref().and(first),
                has_more.then_some(last).flatten(),
            )
        } else {
            (
                has_more.then_some(first).flatten(),
                request.cursor.as_ref().and(last),
            )
        };
        tx.commit()?;
        Ok(IssueDependencyPageV1 {
            items,
            previous_cursor,
            next_cursor,
        })
    }

    pub fn list_issue_workspace_events(
        &self,
        request: &ListIssueEventsV2RequestV1,
    ) -> Result<IssueEventPageV1> {
        request.validate().map_err(|_| {
            issue_workspace_error(
                IssueWorkspaceErrorCodeV1::InvalidRequest,
                Some(request.issue_id),
                None,
                None,
            )
        })?;
        let tx = self.conn.unchecked_transaction()?;
        if Self::get_issue_in_project_tx(&tx, request.project_id, request.issue_id)?.is_none() {
            return Err(issue_workspace_error(
                IssueWorkspaceErrorCodeV1::NotFoundInProject,
                Some(request.issue_id),
                None,
                None,
            ));
        }
        let after = request.after_sequence.unwrap_or(0);
        let mut events = tx
            .prepare(&format!(
                "SELECT {ISSUE_EVENT_COLUMNS} FROM issue_events
                 WHERE project_id=?1 AND issue_id=?2 AND sequence>?3
                 ORDER BY sequence ASC LIMIT ?4"
            ))?
            .query_map(
                params![
                    request.project_id.to_string(),
                    request.issue_id.to_string(),
                    after,
                    i64::from(request.limit) + 1,
                ],
                issue_event_from_row,
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let next_after_sequence = if events.len() > request.limit as usize {
            events.pop();
            events.last().map(|event| event.sequence)
        } else {
            None
        };
        tx.commit()?;
        Ok(IssueEventPageV1 {
            events,
            next_after_sequence,
        })
    }

    pub fn list_issue_workspace_handoffs(
        &self,
        request: &ListIssueHandoffsRequestV1,
    ) -> Result<ListIssueHandoffsResultV1> {
        let tx = self.conn.unchecked_transaction()?;
        let result = Self::list_issue_workspace_handoffs_on(&tx, request)?;
        tx.commit()?;
        Ok(result)
    }

    pub fn list_issue_workspace_handoffs_on(
        conn: &rusqlite::Connection,
        request: &ListIssueHandoffsRequestV1,
    ) -> Result<ListIssueHandoffsResultV1> {
        request.validate().map_err(|_| {
            issue_workspace_error(
                IssueWorkspaceErrorCodeV1::InvalidRequest,
                Some(request.issue_id),
                None,
                None,
            )
        })?;
        if Self::get_issue_in_project_tx(conn, request.project_id, request.issue_id)?.is_none() {
            return Err(issue_workspace_error(
                IssueWorkspaceErrorCodeV1::NotFoundInProject,
                Some(request.issue_id),
                None,
                None,
            ));
        }
        let total: i64 = conn.query_row(
            "SELECT COUNT(*) FROM issue_handoffs WHERE project_id=?1 AND issue_id=?2",
            params![request.project_id.to_string(), request.issue_id.to_string()],
            |row| row.get(0),
        )?;
        let rows = conn
            .prepare(
                "SELECT sequence, author_session_id, body, created_at FROM issue_handoffs
                 WHERE project_id=?1 AND issue_id=?2 AND sequence>?3
                 ORDER BY sequence ASC LIMIT ?4",
            )?
            .query_map(
                params![
                    request.project_id.to_string(),
                    request.issue_id.to_string(),
                    request.after_sequence.unwrap_or(0),
                    i64::from(request.limit) + 1,
                ],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                    ))
                },
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut handoffs = Vec::with_capacity(rows.len());
        for (sequence, author, body, created_at) in rows {
            handoffs.push(rsi_common::types::IssueHandoffV1 {
                sequence,
                author_session_id: Uuid::parse_str(&author)
                    .map_err(|_| DaemonError::Store("invalid issue handoff author".into()))?,
                body,
                created_at: parse_timestamp(&created_at)
                    .map_err(|_| DaemonError::Store("invalid issue handoff timestamp".into()))?,
            });
        }
        let next_after_sequence = if handoffs.len() > request.limit as usize {
            handoffs.pop();
            handoffs.last().map(|handoff| handoff.sequence)
        } else {
            None
        };
        Ok(ListIssueHandoffsResultV1 {
            handoffs,
            next_after_sequence,
            total,
        })
    }

    pub fn newest_issue_workspace_handoffs_on(
        conn: &rusqlite::Connection,
        project_id: Uuid,
        issue_id: Uuid,
        before: Option<i64>,
        limit: u32,
    ) -> Result<(Vec<rsi_common::types::IssueHandoffV1>, i64, Option<i64>)> {
        if before.is_some_and(|value| value < 1) || !(1..=100).contains(&limit) {
            return Err(issue_workspace_error(
                IssueWorkspaceErrorCodeV1::InvalidRequest,
                Some(issue_id),
                None,
                None,
            ));
        }
        if Self::get_issue_in_project_tx(conn, project_id, issue_id)?.is_none() {
            return Err(issue_workspace_error(
                IssueWorkspaceErrorCodeV1::NotFoundInProject,
                Some(issue_id),
                None,
                None,
            ));
        }
        let (mut handoffs, total) = Self::issue_handoffs_page_filtered_tx(
            conn,
            issue_id,
            i64::from(limit) + 1,
            false,
            before,
        )?;
        let older = if handoffs.len() > limit as usize {
            handoffs.remove(0);
            handoffs.first().map(|handoff| handoff.sequence)
        } else {
            None
        };
        handoffs.reverse();
        Ok((handoffs, total, older))
    }
}

#[cfg(test)]
#[path = "issue_handoff_list_tests.rs"]
mod handoff_list_tests;
#[cfg(test)]
#[path = "issue_workspace_tests.rs"]
mod tests;
