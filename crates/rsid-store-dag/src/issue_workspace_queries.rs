pub(super) const UPDATED_FORWARD: &str = r#"SELECT * FROM (SELECT * FROM (SELECT i.id, i.project_id, i.display_number, i.title, i.body, i.status, i.priority, i.labels, i.created_by_session_id, i.assignee, i.idea_id, i.source_event_id, i.source_finding_ref, i.created_at, i.updated_at, i.closed_at, i.row_version, i.archived_at, (SELECT COUNT(*) FROM issue_deps d CROSS JOIN issues b WHERE d.project_id=i.project_id AND d.issue_id=i.id AND b.id=d.depends_on_id AND b.project_id=d.project_id AND b.archived_at IS NULL AND b.status IN ('Open','InProgress')) AS open_blocker_count, (SELECT COUNT(*) FROM issue_deps d WHERE d.project_id=i.project_id AND d.depends_on_id=i.id) AS dependent_count FROM issues i INDEXED BY issues_remote_updated_seek WHERE i.project_id=?1
AND (?2=2 OR (?2=0 AND i.archived_at IS NULL) OR (?2=1 AND i.archived_at IS NOT NULL))
AND (json_array_length(?3)=0 OR i.status IN (SELECT value FROM json_each(?3)))
AND (json_array_length(?4)=0 OR i.priority IN (SELECT value FROM json_each(?4)))
AND (?5 IS NULL OR i.assignee=?5) AND (?6=0 OR i.assignee IS NULL)
AND NOT EXISTS (SELECT 1 FROM json_each(?7) wanted WHERE NOT EXISTS (SELECT 1 FROM json_each(i.labels) label WHERE label.value=wanted.value))
AND (json_array_length(?8)=0 OR EXISTS (SELECT 1 FROM json_each(i.labels) label WHERE label.value IN (SELECT value FROM json_each(?8))))
AND (?9=0 OR ((?9 & 1)<>0 AND i.created_by_session_id IS NULL) OR ((?9 & 2)<>0 AND i.created_by_session_id IS NOT NULL) OR ((?9 & 4)<>0 AND i.idea_id IS NOT NULL) OR ((?9 & 8)<>0 AND i.source_finding_ref IS NOT NULL))
AND (?10 IS NULL OR (?12=1 AND i.display_number=?11) OR (?12=0 AND (i.title LIKE ?10 OR i.body LIKE ?10 OR EXISTS (SELECT 1 FROM json_each(i.labels) label WHERE label.value LIKE ?10) OR (?11 IS NOT NULL AND i.display_number=?11))))
AND (?13=0 OR (i.archived_at IS NULL AND i.status='Open' AND ((?13=1 AND (SELECT COUNT(*) FROM issue_deps d CROSS JOIN issues b WHERE d.project_id=i.project_id AND d.issue_id=i.id AND b.id=d.depends_on_id AND b.project_id=d.project_id AND b.archived_at IS NULL AND b.status IN ('Open','InProgress'))=0) OR (?13=2 AND (SELECT COUNT(*) FROM issue_deps d CROSS JOIN issues b WHERE d.project_id=i.project_id AND d.issue_id=i.id AND b.id=d.depends_on_id AND b.project_id=d.project_id AND b.archived_at IS NULL AND b.status IN ('Open','InProgress'))>0))))
AND (?14 IS NULL OR EXISTS (SELECT 1 FROM initiative_issues l WHERE l.issue_id=i.id AND l.unlinked_at IS NULL AND l.initiative_id IN (WITH RECURSIVE subtree(id,n) AS (SELECT ?14,1 UNION ALL SELECT c.id,subtree.n+1 FROM subtree JOIN initiatives c ON c.parent_id=subtree.id WHERE subtree.n<64) SELECT id FROM subtree))) AND (i.updated_at=?15 AND (i.display_number,i.id)>(?17,?18)) ORDER BY display_number ASC, id ASC LIMIT ?19)
UNION ALL
SELECT * FROM (SELECT i.id, i.project_id, i.display_number, i.title, i.body, i.status, i.priority, i.labels, i.created_by_session_id, i.assignee, i.idea_id, i.source_event_id, i.source_finding_ref, i.created_at, i.updated_at, i.closed_at, i.row_version, i.archived_at, (SELECT COUNT(*) FROM issue_deps d CROSS JOIN issues b WHERE d.project_id=i.project_id AND d.issue_id=i.id AND b.id=d.depends_on_id AND b.project_id=d.project_id AND b.archived_at IS NULL AND b.status IN ('Open','InProgress')) AS open_blocker_count, (SELECT COUNT(*) FROM issue_deps d WHERE d.project_id=i.project_id AND d.depends_on_id=i.id) AS dependent_count FROM issues i INDEXED BY issues_remote_updated_seek WHERE i.project_id=?1
AND (?2=2 OR (?2=0 AND i.archived_at IS NULL) OR (?2=1 AND i.archived_at IS NOT NULL))
AND (json_array_length(?3)=0 OR i.status IN (SELECT value FROM json_each(?3)))
AND (json_array_length(?4)=0 OR i.priority IN (SELECT value FROM json_each(?4)))
AND (?5 IS NULL OR i.assignee=?5) AND (?6=0 OR i.assignee IS NULL)
AND NOT EXISTS (SELECT 1 FROM json_each(?7) wanted WHERE NOT EXISTS (SELECT 1 FROM json_each(i.labels) label WHERE label.value=wanted.value))
AND (json_array_length(?8)=0 OR EXISTS (SELECT 1 FROM json_each(i.labels) label WHERE label.value IN (SELECT value FROM json_each(?8))))
AND (?9=0 OR ((?9 & 1)<>0 AND i.created_by_session_id IS NULL) OR ((?9 & 2)<>0 AND i.created_by_session_id IS NOT NULL) OR ((?9 & 4)<>0 AND i.idea_id IS NOT NULL) OR ((?9 & 8)<>0 AND i.source_finding_ref IS NOT NULL))
AND (?10 IS NULL OR (?12=1 AND i.display_number=?11) OR (?12=0 AND (i.title LIKE ?10 OR i.body LIKE ?10 OR EXISTS (SELECT 1 FROM json_each(i.labels) label WHERE label.value LIKE ?10) OR (?11 IS NOT NULL AND i.display_number=?11))))
AND (?13=0 OR (i.archived_at IS NULL AND i.status='Open' AND ((?13=1 AND (SELECT COUNT(*) FROM issue_deps d CROSS JOIN issues b WHERE d.project_id=i.project_id AND d.issue_id=i.id AND b.id=d.depends_on_id AND b.project_id=d.project_id AND b.archived_at IS NULL AND b.status IN ('Open','InProgress'))=0) OR (?13=2 AND (SELECT COUNT(*) FROM issue_deps d CROSS JOIN issues b WHERE d.project_id=i.project_id AND d.issue_id=i.id AND b.id=d.depends_on_id AND b.project_id=d.project_id AND b.archived_at IS NULL AND b.status IN ('Open','InProgress'))>0))))
AND (?14 IS NULL OR EXISTS (SELECT 1 FROM initiative_issues l WHERE l.issue_id=i.id AND l.unlinked_at IS NULL AND l.initiative_id IN (WITH RECURSIVE subtree(id,n) AS (SELECT ?14,1 UNION ALL SELECT c.id,subtree.n+1 FROM subtree JOIN initiatives c ON c.parent_id=subtree.id WHERE subtree.n<64) SELECT id FROM subtree))) AND (i.updated_at<?15) ORDER BY updated_at DESC, display_number ASC, id ASC LIMIT ?19)) ORDER BY updated_at DESC, display_number ASC, id ASC LIMIT ?19"#;

pub(super) const UPDATED_BACKWARD: &str = r#"SELECT * FROM (SELECT * FROM (SELECT i.id, i.project_id, i.display_number, i.title, i.body, i.status, i.priority, i.labels, i.created_by_session_id, i.assignee, i.idea_id, i.source_event_id, i.source_finding_ref, i.created_at, i.updated_at, i.closed_at, i.row_version, i.archived_at, (SELECT COUNT(*) FROM issue_deps d CROSS JOIN issues b WHERE d.project_id=i.project_id AND d.issue_id=i.id AND b.id=d.depends_on_id AND b.project_id=d.project_id AND b.archived_at IS NULL AND b.status IN ('Open','InProgress')) AS open_blocker_count, (SELECT COUNT(*) FROM issue_deps d WHERE d.project_id=i.project_id AND d.depends_on_id=i.id) AS dependent_count FROM issues i INDEXED BY issues_remote_updated_seek WHERE i.project_id=?1
AND (?2=2 OR (?2=0 AND i.archived_at IS NULL) OR (?2=1 AND i.archived_at IS NOT NULL))
AND (json_array_length(?3)=0 OR i.status IN (SELECT value FROM json_each(?3)))
AND (json_array_length(?4)=0 OR i.priority IN (SELECT value FROM json_each(?4)))
AND (?5 IS NULL OR i.assignee=?5) AND (?6=0 OR i.assignee IS NULL)
AND NOT EXISTS (SELECT 1 FROM json_each(?7) wanted WHERE NOT EXISTS (SELECT 1 FROM json_each(i.labels) label WHERE label.value=wanted.value))
AND (json_array_length(?8)=0 OR EXISTS (SELECT 1 FROM json_each(i.labels) label WHERE label.value IN (SELECT value FROM json_each(?8))))
AND (?9=0 OR ((?9 & 1)<>0 AND i.created_by_session_id IS NULL) OR ((?9 & 2)<>0 AND i.created_by_session_id IS NOT NULL) OR ((?9 & 4)<>0 AND i.idea_id IS NOT NULL) OR ((?9 & 8)<>0 AND i.source_finding_ref IS NOT NULL))
AND (?10 IS NULL OR (?12=1 AND i.display_number=?11) OR (?12=0 AND (i.title LIKE ?10 OR i.body LIKE ?10 OR EXISTS (SELECT 1 FROM json_each(i.labels) label WHERE label.value LIKE ?10) OR (?11 IS NOT NULL AND i.display_number=?11))))
AND (?13=0 OR (i.archived_at IS NULL AND i.status='Open' AND ((?13=1 AND (SELECT COUNT(*) FROM issue_deps d CROSS JOIN issues b WHERE d.project_id=i.project_id AND d.issue_id=i.id AND b.id=d.depends_on_id AND b.project_id=d.project_id AND b.archived_at IS NULL AND b.status IN ('Open','InProgress'))=0) OR (?13=2 AND (SELECT COUNT(*) FROM issue_deps d CROSS JOIN issues b WHERE d.project_id=i.project_id AND d.issue_id=i.id AND b.id=d.depends_on_id AND b.project_id=d.project_id AND b.archived_at IS NULL AND b.status IN ('Open','InProgress'))>0))))
AND (?14 IS NULL OR EXISTS (SELECT 1 FROM initiative_issues l WHERE l.issue_id=i.id AND l.unlinked_at IS NULL AND l.initiative_id IN (WITH RECURSIVE subtree(id,n) AS (SELECT ?14,1 UNION ALL SELECT c.id,subtree.n+1 FROM subtree JOIN initiatives c ON c.parent_id=subtree.id WHERE subtree.n<64) SELECT id FROM subtree))) AND (i.updated_at=?15 AND (i.display_number,i.id)<(?17,?18)) ORDER BY display_number DESC, id DESC LIMIT ?19)
UNION ALL
SELECT * FROM (SELECT i.id, i.project_id, i.display_number, i.title, i.body, i.status, i.priority, i.labels, i.created_by_session_id, i.assignee, i.idea_id, i.source_event_id, i.source_finding_ref, i.created_at, i.updated_at, i.closed_at, i.row_version, i.archived_at, (SELECT COUNT(*) FROM issue_deps d CROSS JOIN issues b WHERE d.project_id=i.project_id AND d.issue_id=i.id AND b.id=d.depends_on_id AND b.project_id=d.project_id AND b.archived_at IS NULL AND b.status IN ('Open','InProgress')) AS open_blocker_count, (SELECT COUNT(*) FROM issue_deps d WHERE d.project_id=i.project_id AND d.depends_on_id=i.id) AS dependent_count FROM issues i INDEXED BY issues_remote_updated_seek WHERE i.project_id=?1
AND (?2=2 OR (?2=0 AND i.archived_at IS NULL) OR (?2=1 AND i.archived_at IS NOT NULL))
AND (json_array_length(?3)=0 OR i.status IN (SELECT value FROM json_each(?3)))
AND (json_array_length(?4)=0 OR i.priority IN (SELECT value FROM json_each(?4)))
AND (?5 IS NULL OR i.assignee=?5) AND (?6=0 OR i.assignee IS NULL)
AND NOT EXISTS (SELECT 1 FROM json_each(?7) wanted WHERE NOT EXISTS (SELECT 1 FROM json_each(i.labels) label WHERE label.value=wanted.value))
AND (json_array_length(?8)=0 OR EXISTS (SELECT 1 FROM json_each(i.labels) label WHERE label.value IN (SELECT value FROM json_each(?8))))
AND (?9=0 OR ((?9 & 1)<>0 AND i.created_by_session_id IS NULL) OR ((?9 & 2)<>0 AND i.created_by_session_id IS NOT NULL) OR ((?9 & 4)<>0 AND i.idea_id IS NOT NULL) OR ((?9 & 8)<>0 AND i.source_finding_ref IS NOT NULL))
AND (?10 IS NULL OR (?12=1 AND i.display_number=?11) OR (?12=0 AND (i.title LIKE ?10 OR i.body LIKE ?10 OR EXISTS (SELECT 1 FROM json_each(i.labels) label WHERE label.value LIKE ?10) OR (?11 IS NOT NULL AND i.display_number=?11))))
AND (?13=0 OR (i.archived_at IS NULL AND i.status='Open' AND ((?13=1 AND (SELECT COUNT(*) FROM issue_deps d CROSS JOIN issues b WHERE d.project_id=i.project_id AND d.issue_id=i.id AND b.id=d.depends_on_id AND b.project_id=d.project_id AND b.archived_at IS NULL AND b.status IN ('Open','InProgress'))=0) OR (?13=2 AND (SELECT COUNT(*) FROM issue_deps d CROSS JOIN issues b WHERE d.project_id=i.project_id AND d.issue_id=i.id AND b.id=d.depends_on_id AND b.project_id=d.project_id AND b.archived_at IS NULL AND b.status IN ('Open','InProgress'))>0))))
AND (?14 IS NULL OR EXISTS (SELECT 1 FROM initiative_issues l WHERE l.issue_id=i.id AND l.unlinked_at IS NULL AND l.initiative_id IN (WITH RECURSIVE subtree(id,n) AS (SELECT ?14,1 UNION ALL SELECT c.id,subtree.n+1 FROM subtree JOIN initiatives c ON c.parent_id=subtree.id WHERE subtree.n<64) SELECT id FROM subtree))) AND (i.updated_at>?15) ORDER BY updated_at ASC, display_number DESC, id DESC LIMIT ?19)) ORDER BY updated_at ASC, display_number DESC, id DESC LIMIT ?19"#;

pub(super) const NUMBER_FORWARD: &str = r#"SELECT * FROM (SELECT * FROM (SELECT i.id, i.project_id, i.display_number, i.title, i.body, i.status, i.priority, i.labels, i.created_by_session_id, i.assignee, i.idea_id, i.source_event_id, i.source_finding_ref, i.created_at, i.updated_at, i.closed_at, i.row_version, i.archived_at, (SELECT COUNT(*) FROM issue_deps d CROSS JOIN issues b WHERE d.project_id=i.project_id AND d.issue_id=i.id AND b.id=d.depends_on_id AND b.project_id=d.project_id AND b.archived_at IS NULL AND b.status IN ('Open','InProgress')) AS open_blocker_count, (SELECT COUNT(*) FROM issue_deps d WHERE d.project_id=i.project_id AND d.depends_on_id=i.id) AS dependent_count FROM issues i INDEXED BY idx_issues_project_display WHERE i.project_id=?1
AND (?2=2 OR (?2=0 AND i.archived_at IS NULL) OR (?2=1 AND i.archived_at IS NOT NULL))
AND (json_array_length(?3)=0 OR i.status IN (SELECT value FROM json_each(?3)))
AND (json_array_length(?4)=0 OR i.priority IN (SELECT value FROM json_each(?4)))
AND (?5 IS NULL OR i.assignee=?5) AND (?6=0 OR i.assignee IS NULL)
AND NOT EXISTS (SELECT 1 FROM json_each(?7) wanted WHERE NOT EXISTS (SELECT 1 FROM json_each(i.labels) label WHERE label.value=wanted.value))
AND (json_array_length(?8)=0 OR EXISTS (SELECT 1 FROM json_each(i.labels) label WHERE label.value IN (SELECT value FROM json_each(?8))))
AND (?9=0 OR ((?9 & 1)<>0 AND i.created_by_session_id IS NULL) OR ((?9 & 2)<>0 AND i.created_by_session_id IS NOT NULL) OR ((?9 & 4)<>0 AND i.idea_id IS NOT NULL) OR ((?9 & 8)<>0 AND i.source_finding_ref IS NOT NULL))
AND (?10 IS NULL OR (?12=1 AND i.display_number=?11) OR (?12=0 AND (i.title LIKE ?10 OR i.body LIKE ?10 OR EXISTS (SELECT 1 FROM json_each(i.labels) label WHERE label.value LIKE ?10) OR (?11 IS NOT NULL AND i.display_number=?11))))
AND (?13=0 OR (i.archived_at IS NULL AND i.status='Open' AND ((?13=1 AND (SELECT COUNT(*) FROM issue_deps d CROSS JOIN issues b WHERE d.project_id=i.project_id AND d.issue_id=i.id AND b.id=d.depends_on_id AND b.project_id=d.project_id AND b.archived_at IS NULL AND b.status IN ('Open','InProgress'))=0) OR (?13=2 AND (SELECT COUNT(*) FROM issue_deps d CROSS JOIN issues b WHERE d.project_id=i.project_id AND d.issue_id=i.id AND b.id=d.depends_on_id AND b.project_id=d.project_id AND b.archived_at IS NULL AND b.status IN ('Open','InProgress'))>0))))
AND (?14 IS NULL OR EXISTS (SELECT 1 FROM initiative_issues l WHERE l.issue_id=i.id AND l.unlinked_at IS NULL AND l.initiative_id IN (WITH RECURSIVE subtree(id,n) AS (SELECT ?14,1 UNION ALL SELECT c.id,subtree.n+1 FROM subtree JOIN initiatives c ON c.parent_id=subtree.id WHERE subtree.n<64) SELECT id FROM subtree))) AND ((i.display_number,i.id)>(?17,?18)) ORDER BY display_number ASC, id ASC LIMIT ?19)) ORDER BY display_number ASC, id ASC LIMIT ?19"#;

pub(super) const NUMBER_BACKWARD: &str = r#"SELECT * FROM (SELECT * FROM (SELECT i.id, i.project_id, i.display_number, i.title, i.body, i.status, i.priority, i.labels, i.created_by_session_id, i.assignee, i.idea_id, i.source_event_id, i.source_finding_ref, i.created_at, i.updated_at, i.closed_at, i.row_version, i.archived_at, (SELECT COUNT(*) FROM issue_deps d CROSS JOIN issues b WHERE d.project_id=i.project_id AND d.issue_id=i.id AND b.id=d.depends_on_id AND b.project_id=d.project_id AND b.archived_at IS NULL AND b.status IN ('Open','InProgress')) AS open_blocker_count, (SELECT COUNT(*) FROM issue_deps d WHERE d.project_id=i.project_id AND d.depends_on_id=i.id) AS dependent_count FROM issues i INDEXED BY idx_issues_project_display WHERE i.project_id=?1
AND (?2=2 OR (?2=0 AND i.archived_at IS NULL) OR (?2=1 AND i.archived_at IS NOT NULL))
AND (json_array_length(?3)=0 OR i.status IN (SELECT value FROM json_each(?3)))
AND (json_array_length(?4)=0 OR i.priority IN (SELECT value FROM json_each(?4)))
AND (?5 IS NULL OR i.assignee=?5) AND (?6=0 OR i.assignee IS NULL)
AND NOT EXISTS (SELECT 1 FROM json_each(?7) wanted WHERE NOT EXISTS (SELECT 1 FROM json_each(i.labels) label WHERE label.value=wanted.value))
AND (json_array_length(?8)=0 OR EXISTS (SELECT 1 FROM json_each(i.labels) label WHERE label.value IN (SELECT value FROM json_each(?8))))
AND (?9=0 OR ((?9 & 1)<>0 AND i.created_by_session_id IS NULL) OR ((?9 & 2)<>0 AND i.created_by_session_id IS NOT NULL) OR ((?9 & 4)<>0 AND i.idea_id IS NOT NULL) OR ((?9 & 8)<>0 AND i.source_finding_ref IS NOT NULL))
AND (?10 IS NULL OR (?12=1 AND i.display_number=?11) OR (?12=0 AND (i.title LIKE ?10 OR i.body LIKE ?10 OR EXISTS (SELECT 1 FROM json_each(i.labels) label WHERE label.value LIKE ?10) OR (?11 IS NOT NULL AND i.display_number=?11))))
AND (?13=0 OR (i.archived_at IS NULL AND i.status='Open' AND ((?13=1 AND (SELECT COUNT(*) FROM issue_deps d CROSS JOIN issues b WHERE d.project_id=i.project_id AND d.issue_id=i.id AND b.id=d.depends_on_id AND b.project_id=d.project_id AND b.archived_at IS NULL AND b.status IN ('Open','InProgress'))=0) OR (?13=2 AND (SELECT COUNT(*) FROM issue_deps d CROSS JOIN issues b WHERE d.project_id=i.project_id AND d.issue_id=i.id AND b.id=d.depends_on_id AND b.project_id=d.project_id AND b.archived_at IS NULL AND b.status IN ('Open','InProgress'))>0))))
AND (?14 IS NULL OR EXISTS (SELECT 1 FROM initiative_issues l WHERE l.issue_id=i.id AND l.unlinked_at IS NULL AND l.initiative_id IN (WITH RECURSIVE subtree(id,n) AS (SELECT ?14,1 UNION ALL SELECT c.id,subtree.n+1 FROM subtree JOIN initiatives c ON c.parent_id=subtree.id WHERE subtree.n<64) SELECT id FROM subtree))) AND ((i.display_number,i.id)<(?17,?18)) ORDER BY display_number DESC, id DESC LIMIT ?19)) ORDER BY display_number DESC, id DESC LIMIT ?19"#;

pub(super) const PRIORITY_FORWARD: &str = r#"SELECT * FROM (SELECT * FROM (SELECT i.id, i.project_id, i.display_number, i.title, i.body, i.status, i.priority, i.labels, i.created_by_session_id, i.assignee, i.idea_id, i.source_event_id, i.source_finding_ref, i.created_at, i.updated_at, i.closed_at, i.row_version, i.archived_at, (SELECT COUNT(*) FROM issue_deps d CROSS JOIN issues b WHERE d.project_id=i.project_id AND d.issue_id=i.id AND b.id=d.depends_on_id AND b.project_id=d.project_id AND b.archived_at IS NULL AND b.status IN ('Open','InProgress')) AS open_blocker_count, (SELECT COUNT(*) FROM issue_deps d WHERE d.project_id=i.project_id AND d.depends_on_id=i.id) AS dependent_count FROM issues i INDEXED BY issues_remote_priority_seek WHERE i.project_id=?1
AND (?2=2 OR (?2=0 AND i.archived_at IS NULL) OR (?2=1 AND i.archived_at IS NOT NULL))
AND (json_array_length(?3)=0 OR i.status IN (SELECT value FROM json_each(?3)))
AND (json_array_length(?4)=0 OR i.priority IN (SELECT value FROM json_each(?4)))
AND (?5 IS NULL OR i.assignee=?5) AND (?6=0 OR i.assignee IS NULL)
AND NOT EXISTS (SELECT 1 FROM json_each(?7) wanted WHERE NOT EXISTS (SELECT 1 FROM json_each(i.labels) label WHERE label.value=wanted.value))
AND (json_array_length(?8)=0 OR EXISTS (SELECT 1 FROM json_each(i.labels) label WHERE label.value IN (SELECT value FROM json_each(?8))))
AND (?9=0 OR ((?9 & 1)<>0 AND i.created_by_session_id IS NULL) OR ((?9 & 2)<>0 AND i.created_by_session_id IS NOT NULL) OR ((?9 & 4)<>0 AND i.idea_id IS NOT NULL) OR ((?9 & 8)<>0 AND i.source_finding_ref IS NOT NULL))
AND (?10 IS NULL OR (?12=1 AND i.display_number=?11) OR (?12=0 AND (i.title LIKE ?10 OR i.body LIKE ?10 OR EXISTS (SELECT 1 FROM json_each(i.labels) label WHERE label.value LIKE ?10) OR (?11 IS NOT NULL AND i.display_number=?11))))
AND (?13=0 OR (i.archived_at IS NULL AND i.status='Open' AND ((?13=1 AND (SELECT COUNT(*) FROM issue_deps d CROSS JOIN issues b WHERE d.project_id=i.project_id AND d.issue_id=i.id AND b.id=d.depends_on_id AND b.project_id=d.project_id AND b.archived_at IS NULL AND b.status IN ('Open','InProgress'))=0) OR (?13=2 AND (SELECT COUNT(*) FROM issue_deps d CROSS JOIN issues b WHERE d.project_id=i.project_id AND d.issue_id=i.id AND b.id=d.depends_on_id AND b.project_id=d.project_id AND b.archived_at IS NULL AND b.status IN ('Open','InProgress'))>0))))
AND (?14 IS NULL OR EXISTS (SELECT 1 FROM initiative_issues l WHERE l.issue_id=i.id AND l.unlinked_at IS NULL AND l.initiative_id IN (WITH RECURSIVE subtree(id,n) AS (SELECT ?14,1 UNION ALL SELECT c.id,subtree.n+1 FROM subtree JOIN initiatives c ON c.parent_id=subtree.id WHERE subtree.n<64) SELECT id FROM subtree))) AND ((i.priority IS NULL)=?16 AND COALESCE(i.priority,0)=?15 AND (i.display_number,i.id)>(?17,?18)) ORDER BY display_number ASC, id ASC LIMIT ?19)
UNION ALL
SELECT * FROM (SELECT i.id, i.project_id, i.display_number, i.title, i.body, i.status, i.priority, i.labels, i.created_by_session_id, i.assignee, i.idea_id, i.source_event_id, i.source_finding_ref, i.created_at, i.updated_at, i.closed_at, i.row_version, i.archived_at, (SELECT COUNT(*) FROM issue_deps d CROSS JOIN issues b WHERE d.project_id=i.project_id AND d.issue_id=i.id AND b.id=d.depends_on_id AND b.project_id=d.project_id AND b.archived_at IS NULL AND b.status IN ('Open','InProgress')) AS open_blocker_count, (SELECT COUNT(*) FROM issue_deps d WHERE d.project_id=i.project_id AND d.depends_on_id=i.id) AS dependent_count FROM issues i INDEXED BY issues_remote_priority_seek WHERE i.project_id=?1
AND (?2=2 OR (?2=0 AND i.archived_at IS NULL) OR (?2=1 AND i.archived_at IS NOT NULL))
AND (json_array_length(?3)=0 OR i.status IN (SELECT value FROM json_each(?3)))
AND (json_array_length(?4)=0 OR i.priority IN (SELECT value FROM json_each(?4)))
AND (?5 IS NULL OR i.assignee=?5) AND (?6=0 OR i.assignee IS NULL)
AND NOT EXISTS (SELECT 1 FROM json_each(?7) wanted WHERE NOT EXISTS (SELECT 1 FROM json_each(i.labels) label WHERE label.value=wanted.value))
AND (json_array_length(?8)=0 OR EXISTS (SELECT 1 FROM json_each(i.labels) label WHERE label.value IN (SELECT value FROM json_each(?8))))
AND (?9=0 OR ((?9 & 1)<>0 AND i.created_by_session_id IS NULL) OR ((?9 & 2)<>0 AND i.created_by_session_id IS NOT NULL) OR ((?9 & 4)<>0 AND i.idea_id IS NOT NULL) OR ((?9 & 8)<>0 AND i.source_finding_ref IS NOT NULL))
AND (?10 IS NULL OR (?12=1 AND i.display_number=?11) OR (?12=0 AND (i.title LIKE ?10 OR i.body LIKE ?10 OR EXISTS (SELECT 1 FROM json_each(i.labels) label WHERE label.value LIKE ?10) OR (?11 IS NOT NULL AND i.display_number=?11))))
AND (?13=0 OR (i.archived_at IS NULL AND i.status='Open' AND ((?13=1 AND (SELECT COUNT(*) FROM issue_deps d CROSS JOIN issues b WHERE d.project_id=i.project_id AND d.issue_id=i.id AND b.id=d.depends_on_id AND b.project_id=d.project_id AND b.archived_at IS NULL AND b.status IN ('Open','InProgress'))=0) OR (?13=2 AND (SELECT COUNT(*) FROM issue_deps d CROSS JOIN issues b WHERE d.project_id=i.project_id AND d.issue_id=i.id AND b.id=d.depends_on_id AND b.project_id=d.project_id AND b.archived_at IS NULL AND b.status IN ('Open','InProgress'))>0))))
AND (?14 IS NULL OR EXISTS (SELECT 1 FROM initiative_issues l WHERE l.issue_id=i.id AND l.unlinked_at IS NULL AND l.initiative_id IN (WITH RECURSIVE subtree(id,n) AS (SELECT ?14,1 UNION ALL SELECT c.id,subtree.n+1 FROM subtree JOIN initiatives c ON c.parent_id=subtree.id WHERE subtree.n<64) SELECT id FROM subtree))) AND (?16=0 AND (i.priority IS NULL)=0 AND COALESCE(i.priority,0)>?15) ORDER BY COALESCE(priority,0) ASC, display_number ASC, id ASC LIMIT ?19)
UNION ALL
SELECT * FROM (SELECT i.id, i.project_id, i.display_number, i.title, i.body, i.status, i.priority, i.labels, i.created_by_session_id, i.assignee, i.idea_id, i.source_event_id, i.source_finding_ref, i.created_at, i.updated_at, i.closed_at, i.row_version, i.archived_at, (SELECT COUNT(*) FROM issue_deps d CROSS JOIN issues b WHERE d.project_id=i.project_id AND d.issue_id=i.id AND b.id=d.depends_on_id AND b.project_id=d.project_id AND b.archived_at IS NULL AND b.status IN ('Open','InProgress')) AS open_blocker_count, (SELECT COUNT(*) FROM issue_deps d WHERE d.project_id=i.project_id AND d.depends_on_id=i.id) AS dependent_count FROM issues i INDEXED BY issues_remote_priority_seek WHERE i.project_id=?1
AND (?2=2 OR (?2=0 AND i.archived_at IS NULL) OR (?2=1 AND i.archived_at IS NOT NULL))
AND (json_array_length(?3)=0 OR i.status IN (SELECT value FROM json_each(?3)))
AND (json_array_length(?4)=0 OR i.priority IN (SELECT value FROM json_each(?4)))
AND (?5 IS NULL OR i.assignee=?5) AND (?6=0 OR i.assignee IS NULL)
AND NOT EXISTS (SELECT 1 FROM json_each(?7) wanted WHERE NOT EXISTS (SELECT 1 FROM json_each(i.labels) label WHERE label.value=wanted.value))
AND (json_array_length(?8)=0 OR EXISTS (SELECT 1 FROM json_each(i.labels) label WHERE label.value IN (SELECT value FROM json_each(?8))))
AND (?9=0 OR ((?9 & 1)<>0 AND i.created_by_session_id IS NULL) OR ((?9 & 2)<>0 AND i.created_by_session_id IS NOT NULL) OR ((?9 & 4)<>0 AND i.idea_id IS NOT NULL) OR ((?9 & 8)<>0 AND i.source_finding_ref IS NOT NULL))
AND (?10 IS NULL OR (?12=1 AND i.display_number=?11) OR (?12=0 AND (i.title LIKE ?10 OR i.body LIKE ?10 OR EXISTS (SELECT 1 FROM json_each(i.labels) label WHERE label.value LIKE ?10) OR (?11 IS NOT NULL AND i.display_number=?11))))
AND (?13=0 OR (i.archived_at IS NULL AND i.status='Open' AND ((?13=1 AND (SELECT COUNT(*) FROM issue_deps d CROSS JOIN issues b WHERE d.project_id=i.project_id AND d.issue_id=i.id AND b.id=d.depends_on_id AND b.project_id=d.project_id AND b.archived_at IS NULL AND b.status IN ('Open','InProgress'))=0) OR (?13=2 AND (SELECT COUNT(*) FROM issue_deps d CROSS JOIN issues b WHERE d.project_id=i.project_id AND d.issue_id=i.id AND b.id=d.depends_on_id AND b.project_id=d.project_id AND b.archived_at IS NULL AND b.status IN ('Open','InProgress'))>0))))
AND (?14 IS NULL OR EXISTS (SELECT 1 FROM initiative_issues l WHERE l.issue_id=i.id AND l.unlinked_at IS NULL AND l.initiative_id IN (WITH RECURSIVE subtree(id,n) AS (SELECT ?14,1 UNION ALL SELECT c.id,subtree.n+1 FROM subtree JOIN initiatives c ON c.parent_id=subtree.id WHERE subtree.n<64) SELECT id FROM subtree))) AND (?16=0 AND (i.priority IS NULL)=1) ORDER BY display_number ASC, id ASC LIMIT ?19)) ORDER BY (priority IS NULL) ASC, COALESCE(priority,0) ASC, display_number ASC, id ASC LIMIT ?19"#;

pub(super) const PRIORITY_BACKWARD: &str = r#"SELECT * FROM (SELECT * FROM (SELECT i.id, i.project_id, i.display_number, i.title, i.body, i.status, i.priority, i.labels, i.created_by_session_id, i.assignee, i.idea_id, i.source_event_id, i.source_finding_ref, i.created_at, i.updated_at, i.closed_at, i.row_version, i.archived_at, (SELECT COUNT(*) FROM issue_deps d CROSS JOIN issues b WHERE d.project_id=i.project_id AND d.issue_id=i.id AND b.id=d.depends_on_id AND b.project_id=d.project_id AND b.archived_at IS NULL AND b.status IN ('Open','InProgress')) AS open_blocker_count, (SELECT COUNT(*) FROM issue_deps d WHERE d.project_id=i.project_id AND d.depends_on_id=i.id) AS dependent_count FROM issues i INDEXED BY issues_remote_priority_seek WHERE i.project_id=?1
AND (?2=2 OR (?2=0 AND i.archived_at IS NULL) OR (?2=1 AND i.archived_at IS NOT NULL))
AND (json_array_length(?3)=0 OR i.status IN (SELECT value FROM json_each(?3)))
AND (json_array_length(?4)=0 OR i.priority IN (SELECT value FROM json_each(?4)))
AND (?5 IS NULL OR i.assignee=?5) AND (?6=0 OR i.assignee IS NULL)
AND NOT EXISTS (SELECT 1 FROM json_each(?7) wanted WHERE NOT EXISTS (SELECT 1 FROM json_each(i.labels) label WHERE label.value=wanted.value))
AND (json_array_length(?8)=0 OR EXISTS (SELECT 1 FROM json_each(i.labels) label WHERE label.value IN (SELECT value FROM json_each(?8))))
AND (?9=0 OR ((?9 & 1)<>0 AND i.created_by_session_id IS NULL) OR ((?9 & 2)<>0 AND i.created_by_session_id IS NOT NULL) OR ((?9 & 4)<>0 AND i.idea_id IS NOT NULL) OR ((?9 & 8)<>0 AND i.source_finding_ref IS NOT NULL))
AND (?10 IS NULL OR (?12=1 AND i.display_number=?11) OR (?12=0 AND (i.title LIKE ?10 OR i.body LIKE ?10 OR EXISTS (SELECT 1 FROM json_each(i.labels) label WHERE label.value LIKE ?10) OR (?11 IS NOT NULL AND i.display_number=?11))))
AND (?13=0 OR (i.archived_at IS NULL AND i.status='Open' AND ((?13=1 AND (SELECT COUNT(*) FROM issue_deps d CROSS JOIN issues b WHERE d.project_id=i.project_id AND d.issue_id=i.id AND b.id=d.depends_on_id AND b.project_id=d.project_id AND b.archived_at IS NULL AND b.status IN ('Open','InProgress'))=0) OR (?13=2 AND (SELECT COUNT(*) FROM issue_deps d CROSS JOIN issues b WHERE d.project_id=i.project_id AND d.issue_id=i.id AND b.id=d.depends_on_id AND b.project_id=d.project_id AND b.archived_at IS NULL AND b.status IN ('Open','InProgress'))>0))))
AND (?14 IS NULL OR EXISTS (SELECT 1 FROM initiative_issues l WHERE l.issue_id=i.id AND l.unlinked_at IS NULL AND l.initiative_id IN (WITH RECURSIVE subtree(id,n) AS (SELECT ?14,1 UNION ALL SELECT c.id,subtree.n+1 FROM subtree JOIN initiatives c ON c.parent_id=subtree.id WHERE subtree.n<64) SELECT id FROM subtree))) AND ((i.priority IS NULL)=?16 AND COALESCE(i.priority,0)=?15 AND (i.display_number,i.id)<(?17,?18)) ORDER BY display_number DESC, id DESC LIMIT ?19)
UNION ALL
SELECT * FROM (SELECT i.id, i.project_id, i.display_number, i.title, i.body, i.status, i.priority, i.labels, i.created_by_session_id, i.assignee, i.idea_id, i.source_event_id, i.source_finding_ref, i.created_at, i.updated_at, i.closed_at, i.row_version, i.archived_at, (SELECT COUNT(*) FROM issue_deps d CROSS JOIN issues b WHERE d.project_id=i.project_id AND d.issue_id=i.id AND b.id=d.depends_on_id AND b.project_id=d.project_id AND b.archived_at IS NULL AND b.status IN ('Open','InProgress')) AS open_blocker_count, (SELECT COUNT(*) FROM issue_deps d WHERE d.project_id=i.project_id AND d.depends_on_id=i.id) AS dependent_count FROM issues i INDEXED BY issues_remote_priority_seek WHERE i.project_id=?1
AND (?2=2 OR (?2=0 AND i.archived_at IS NULL) OR (?2=1 AND i.archived_at IS NOT NULL))
AND (json_array_length(?3)=0 OR i.status IN (SELECT value FROM json_each(?3)))
AND (json_array_length(?4)=0 OR i.priority IN (SELECT value FROM json_each(?4)))
AND (?5 IS NULL OR i.assignee=?5) AND (?6=0 OR i.assignee IS NULL)
AND NOT EXISTS (SELECT 1 FROM json_each(?7) wanted WHERE NOT EXISTS (SELECT 1 FROM json_each(i.labels) label WHERE label.value=wanted.value))
AND (json_array_length(?8)=0 OR EXISTS (SELECT 1 FROM json_each(i.labels) label WHERE label.value IN (SELECT value FROM json_each(?8))))
AND (?9=0 OR ((?9 & 1)<>0 AND i.created_by_session_id IS NULL) OR ((?9 & 2)<>0 AND i.created_by_session_id IS NOT NULL) OR ((?9 & 4)<>0 AND i.idea_id IS NOT NULL) OR ((?9 & 8)<>0 AND i.source_finding_ref IS NOT NULL))
AND (?10 IS NULL OR (?12=1 AND i.display_number=?11) OR (?12=0 AND (i.title LIKE ?10 OR i.body LIKE ?10 OR EXISTS (SELECT 1 FROM json_each(i.labels) label WHERE label.value LIKE ?10) OR (?11 IS NOT NULL AND i.display_number=?11))))
AND (?13=0 OR (i.archived_at IS NULL AND i.status='Open' AND ((?13=1 AND (SELECT COUNT(*) FROM issue_deps d CROSS JOIN issues b WHERE d.project_id=i.project_id AND d.issue_id=i.id AND b.id=d.depends_on_id AND b.project_id=d.project_id AND b.archived_at IS NULL AND b.status IN ('Open','InProgress'))=0) OR (?13=2 AND (SELECT COUNT(*) FROM issue_deps d CROSS JOIN issues b WHERE d.project_id=i.project_id AND d.issue_id=i.id AND b.id=d.depends_on_id AND b.project_id=d.project_id AND b.archived_at IS NULL AND b.status IN ('Open','InProgress'))>0))))
AND (?14 IS NULL OR EXISTS (SELECT 1 FROM initiative_issues l WHERE l.issue_id=i.id AND l.unlinked_at IS NULL AND l.initiative_id IN (WITH RECURSIVE subtree(id,n) AS (SELECT ?14,1 UNION ALL SELECT c.id,subtree.n+1 FROM subtree JOIN initiatives c ON c.parent_id=subtree.id WHERE subtree.n<64) SELECT id FROM subtree))) AND (?16=0 AND (i.priority IS NULL)=0 AND COALESCE(i.priority,0)<?15) ORDER BY COALESCE(priority,0) DESC, display_number DESC, id DESC LIMIT ?19)
UNION ALL
SELECT * FROM (SELECT i.id, i.project_id, i.display_number, i.title, i.body, i.status, i.priority, i.labels, i.created_by_session_id, i.assignee, i.idea_id, i.source_event_id, i.source_finding_ref, i.created_at, i.updated_at, i.closed_at, i.row_version, i.archived_at, (SELECT COUNT(*) FROM issue_deps d CROSS JOIN issues b WHERE d.project_id=i.project_id AND d.issue_id=i.id AND b.id=d.depends_on_id AND b.project_id=d.project_id AND b.archived_at IS NULL AND b.status IN ('Open','InProgress')) AS open_blocker_count, (SELECT COUNT(*) FROM issue_deps d WHERE d.project_id=i.project_id AND d.depends_on_id=i.id) AS dependent_count FROM issues i INDEXED BY issues_remote_priority_seek WHERE i.project_id=?1
AND (?2=2 OR (?2=0 AND i.archived_at IS NULL) OR (?2=1 AND i.archived_at IS NOT NULL))
AND (json_array_length(?3)=0 OR i.status IN (SELECT value FROM json_each(?3)))
AND (json_array_length(?4)=0 OR i.priority IN (SELECT value FROM json_each(?4)))
AND (?5 IS NULL OR i.assignee=?5) AND (?6=0 OR i.assignee IS NULL)
AND NOT EXISTS (SELECT 1 FROM json_each(?7) wanted WHERE NOT EXISTS (SELECT 1 FROM json_each(i.labels) label WHERE label.value=wanted.value))
AND (json_array_length(?8)=0 OR EXISTS (SELECT 1 FROM json_each(i.labels) label WHERE label.value IN (SELECT value FROM json_each(?8))))
AND (?9=0 OR ((?9 & 1)<>0 AND i.created_by_session_id IS NULL) OR ((?9 & 2)<>0 AND i.created_by_session_id IS NOT NULL) OR ((?9 & 4)<>0 AND i.idea_id IS NOT NULL) OR ((?9 & 8)<>0 AND i.source_finding_ref IS NOT NULL))
AND (?10 IS NULL OR (?12=1 AND i.display_number=?11) OR (?12=0 AND (i.title LIKE ?10 OR i.body LIKE ?10 OR EXISTS (SELECT 1 FROM json_each(i.labels) label WHERE label.value LIKE ?10) OR (?11 IS NOT NULL AND i.display_number=?11))))
AND (?13=0 OR (i.archived_at IS NULL AND i.status='Open' AND ((?13=1 AND (SELECT COUNT(*) FROM issue_deps d CROSS JOIN issues b WHERE d.project_id=i.project_id AND d.issue_id=i.id AND b.id=d.depends_on_id AND b.project_id=d.project_id AND b.archived_at IS NULL AND b.status IN ('Open','InProgress'))=0) OR (?13=2 AND (SELECT COUNT(*) FROM issue_deps d CROSS JOIN issues b WHERE d.project_id=i.project_id AND d.issue_id=i.id AND b.id=d.depends_on_id AND b.project_id=d.project_id AND b.archived_at IS NULL AND b.status IN ('Open','InProgress'))>0))))
AND (?14 IS NULL OR EXISTS (SELECT 1 FROM initiative_issues l WHERE l.issue_id=i.id AND l.unlinked_at IS NULL AND l.initiative_id IN (WITH RECURSIVE subtree(id,n) AS (SELECT ?14,1 UNION ALL SELECT c.id,subtree.n+1 FROM subtree JOIN initiatives c ON c.parent_id=subtree.id WHERE subtree.n<64) SELECT id FROM subtree))) AND (?16=1 AND (i.priority IS NULL)=0) ORDER BY COALESCE(priority,0) DESC, display_number DESC, id DESC LIMIT ?19)) ORDER BY (priority IS NULL) DESC, COALESCE(priority,0) DESC, display_number DESC, id DESC LIMIT ?19"#;

pub(super) const EXACT_UPDATED_FORWARD: &str = r#"SELECT * FROM (SELECT * FROM (SELECT i.id, i.project_id, i.display_number, i.title, i.body, i.status, i.priority, i.labels, i.created_by_session_id, i.assignee, i.idea_id, i.source_event_id, i.source_finding_ref, i.created_at, i.updated_at, i.closed_at, i.row_version, i.archived_at, (SELECT COUNT(*) FROM issue_deps d CROSS JOIN issues b WHERE d.project_id=i.project_id AND d.issue_id=i.id AND b.id=d.depends_on_id AND b.project_id=d.project_id AND b.archived_at IS NULL AND b.status IN ('Open','InProgress')) AS open_blocker_count, (SELECT COUNT(*) FROM issue_deps d WHERE d.project_id=i.project_id AND d.depends_on_id=i.id) AS dependent_count FROM issues i INDEXED BY idx_issues_project_display WHERE i.project_id=?1 AND i.display_number=?11
AND (?2=2 OR (?2=0 AND i.archived_at IS NULL) OR (?2=1 AND i.archived_at IS NOT NULL))
AND (json_array_length(?3)=0 OR i.status IN (SELECT value FROM json_each(?3)))
AND (json_array_length(?4)=0 OR i.priority IN (SELECT value FROM json_each(?4)))
AND (?5 IS NULL OR i.assignee=?5) AND (?6=0 OR i.assignee IS NULL)
AND NOT EXISTS (SELECT 1 FROM json_each(?7) wanted WHERE NOT EXISTS (SELECT 1 FROM json_each(i.labels) label WHERE label.value=wanted.value))
AND (json_array_length(?8)=0 OR EXISTS (SELECT 1 FROM json_each(i.labels) label WHERE label.value IN (SELECT value FROM json_each(?8))))
AND (?9=0 OR ((?9 & 1)<>0 AND i.created_by_session_id IS NULL) OR ((?9 & 2)<>0 AND i.created_by_session_id IS NOT NULL) OR ((?9 & 4)<>0 AND i.idea_id IS NOT NULL) OR ((?9 & 8)<>0 AND i.source_finding_ref IS NOT NULL))
AND (?10 IS NULL OR (?12=1 AND i.display_number=?11) OR (?12=0 AND (i.title LIKE ?10 OR i.body LIKE ?10 OR EXISTS (SELECT 1 FROM json_each(i.labels) label WHERE label.value LIKE ?10) OR (?11 IS NOT NULL AND i.display_number=?11))))
AND (?13=0 OR (i.archived_at IS NULL AND i.status='Open' AND ((?13=1 AND (SELECT COUNT(*) FROM issue_deps d CROSS JOIN issues b WHERE d.project_id=i.project_id AND d.issue_id=i.id AND b.id=d.depends_on_id AND b.project_id=d.project_id AND b.archived_at IS NULL AND b.status IN ('Open','InProgress'))=0) OR (?13=2 AND (SELECT COUNT(*) FROM issue_deps d CROSS JOIN issues b WHERE d.project_id=i.project_id AND d.issue_id=i.id AND b.id=d.depends_on_id AND b.project_id=d.project_id AND b.archived_at IS NULL AND b.status IN ('Open','InProgress'))>0))))
AND (?14 IS NULL OR EXISTS (SELECT 1 FROM initiative_issues l WHERE l.issue_id=i.id AND l.unlinked_at IS NULL AND l.initiative_id IN (WITH RECURSIVE subtree(id,n) AS (SELECT ?14,1 UNION ALL SELECT c.id,subtree.n+1 FROM subtree JOIN initiatives c ON c.parent_id=subtree.id WHERE subtree.n<64) SELECT id FROM subtree))) AND (i.updated_at=?15 AND (i.display_number,i.id)>(?17,?18)) ORDER BY display_number ASC, id ASC LIMIT ?19)
UNION ALL
SELECT * FROM (SELECT i.id, i.project_id, i.display_number, i.title, i.body, i.status, i.priority, i.labels, i.created_by_session_id, i.assignee, i.idea_id, i.source_event_id, i.source_finding_ref, i.created_at, i.updated_at, i.closed_at, i.row_version, i.archived_at, (SELECT COUNT(*) FROM issue_deps d CROSS JOIN issues b WHERE d.project_id=i.project_id AND d.issue_id=i.id AND b.id=d.depends_on_id AND b.project_id=d.project_id AND b.archived_at IS NULL AND b.status IN ('Open','InProgress')) AS open_blocker_count, (SELECT COUNT(*) FROM issue_deps d WHERE d.project_id=i.project_id AND d.depends_on_id=i.id) AS dependent_count FROM issues i INDEXED BY idx_issues_project_display WHERE i.project_id=?1 AND i.display_number=?11
AND (?2=2 OR (?2=0 AND i.archived_at IS NULL) OR (?2=1 AND i.archived_at IS NOT NULL))
AND (json_array_length(?3)=0 OR i.status IN (SELECT value FROM json_each(?3)))
AND (json_array_length(?4)=0 OR i.priority IN (SELECT value FROM json_each(?4)))
AND (?5 IS NULL OR i.assignee=?5) AND (?6=0 OR i.assignee IS NULL)
AND NOT EXISTS (SELECT 1 FROM json_each(?7) wanted WHERE NOT EXISTS (SELECT 1 FROM json_each(i.labels) label WHERE label.value=wanted.value))
AND (json_array_length(?8)=0 OR EXISTS (SELECT 1 FROM json_each(i.labels) label WHERE label.value IN (SELECT value FROM json_each(?8))))
AND (?9=0 OR ((?9 & 1)<>0 AND i.created_by_session_id IS NULL) OR ((?9 & 2)<>0 AND i.created_by_session_id IS NOT NULL) OR ((?9 & 4)<>0 AND i.idea_id IS NOT NULL) OR ((?9 & 8)<>0 AND i.source_finding_ref IS NOT NULL))
AND (?10 IS NULL OR (?12=1 AND i.display_number=?11) OR (?12=0 AND (i.title LIKE ?10 OR i.body LIKE ?10 OR EXISTS (SELECT 1 FROM json_each(i.labels) label WHERE label.value LIKE ?10) OR (?11 IS NOT NULL AND i.display_number=?11))))
AND (?13=0 OR (i.archived_at IS NULL AND i.status='Open' AND ((?13=1 AND (SELECT COUNT(*) FROM issue_deps d CROSS JOIN issues b WHERE d.project_id=i.project_id AND d.issue_id=i.id AND b.id=d.depends_on_id AND b.project_id=d.project_id AND b.archived_at IS NULL AND b.status IN ('Open','InProgress'))=0) OR (?13=2 AND (SELECT COUNT(*) FROM issue_deps d CROSS JOIN issues b WHERE d.project_id=i.project_id AND d.issue_id=i.id AND b.id=d.depends_on_id AND b.project_id=d.project_id AND b.archived_at IS NULL AND b.status IN ('Open','InProgress'))>0))))
AND (?14 IS NULL OR EXISTS (SELECT 1 FROM initiative_issues l WHERE l.issue_id=i.id AND l.unlinked_at IS NULL AND l.initiative_id IN (WITH RECURSIVE subtree(id,n) AS (SELECT ?14,1 UNION ALL SELECT c.id,subtree.n+1 FROM subtree JOIN initiatives c ON c.parent_id=subtree.id WHERE subtree.n<64) SELECT id FROM subtree))) AND (i.updated_at<?15) ORDER BY updated_at DESC, display_number ASC, id ASC LIMIT ?19)) ORDER BY updated_at DESC, display_number ASC, id ASC LIMIT ?19"#;

pub(super) const EXACT_UPDATED_BACKWARD: &str = r#"SELECT * FROM (SELECT * FROM (SELECT i.id, i.project_id, i.display_number, i.title, i.body, i.status, i.priority, i.labels, i.created_by_session_id, i.assignee, i.idea_id, i.source_event_id, i.source_finding_ref, i.created_at, i.updated_at, i.closed_at, i.row_version, i.archived_at, (SELECT COUNT(*) FROM issue_deps d CROSS JOIN issues b WHERE d.project_id=i.project_id AND d.issue_id=i.id AND b.id=d.depends_on_id AND b.project_id=d.project_id AND b.archived_at IS NULL AND b.status IN ('Open','InProgress')) AS open_blocker_count, (SELECT COUNT(*) FROM issue_deps d WHERE d.project_id=i.project_id AND d.depends_on_id=i.id) AS dependent_count FROM issues i INDEXED BY idx_issues_project_display WHERE i.project_id=?1 AND i.display_number=?11
AND (?2=2 OR (?2=0 AND i.archived_at IS NULL) OR (?2=1 AND i.archived_at IS NOT NULL))
AND (json_array_length(?3)=0 OR i.status IN (SELECT value FROM json_each(?3)))
AND (json_array_length(?4)=0 OR i.priority IN (SELECT value FROM json_each(?4)))
AND (?5 IS NULL OR i.assignee=?5) AND (?6=0 OR i.assignee IS NULL)
AND NOT EXISTS (SELECT 1 FROM json_each(?7) wanted WHERE NOT EXISTS (SELECT 1 FROM json_each(i.labels) label WHERE label.value=wanted.value))
AND (json_array_length(?8)=0 OR EXISTS (SELECT 1 FROM json_each(i.labels) label WHERE label.value IN (SELECT value FROM json_each(?8))))
AND (?9=0 OR ((?9 & 1)<>0 AND i.created_by_session_id IS NULL) OR ((?9 & 2)<>0 AND i.created_by_session_id IS NOT NULL) OR ((?9 & 4)<>0 AND i.idea_id IS NOT NULL) OR ((?9 & 8)<>0 AND i.source_finding_ref IS NOT NULL))
AND (?10 IS NULL OR (?12=1 AND i.display_number=?11) OR (?12=0 AND (i.title LIKE ?10 OR i.body LIKE ?10 OR EXISTS (SELECT 1 FROM json_each(i.labels) label WHERE label.value LIKE ?10) OR (?11 IS NOT NULL AND i.display_number=?11))))
AND (?13=0 OR (i.archived_at IS NULL AND i.status='Open' AND ((?13=1 AND (SELECT COUNT(*) FROM issue_deps d CROSS JOIN issues b WHERE d.project_id=i.project_id AND d.issue_id=i.id AND b.id=d.depends_on_id AND b.project_id=d.project_id AND b.archived_at IS NULL AND b.status IN ('Open','InProgress'))=0) OR (?13=2 AND (SELECT COUNT(*) FROM issue_deps d CROSS JOIN issues b WHERE d.project_id=i.project_id AND d.issue_id=i.id AND b.id=d.depends_on_id AND b.project_id=d.project_id AND b.archived_at IS NULL AND b.status IN ('Open','InProgress'))>0))))
AND (?14 IS NULL OR EXISTS (SELECT 1 FROM initiative_issues l WHERE l.issue_id=i.id AND l.unlinked_at IS NULL AND l.initiative_id IN (WITH RECURSIVE subtree(id,n) AS (SELECT ?14,1 UNION ALL SELECT c.id,subtree.n+1 FROM subtree JOIN initiatives c ON c.parent_id=subtree.id WHERE subtree.n<64) SELECT id FROM subtree))) AND (i.updated_at=?15 AND (i.display_number,i.id)<(?17,?18)) ORDER BY display_number DESC, id DESC LIMIT ?19)
UNION ALL
SELECT * FROM (SELECT i.id, i.project_id, i.display_number, i.title, i.body, i.status, i.priority, i.labels, i.created_by_session_id, i.assignee, i.idea_id, i.source_event_id, i.source_finding_ref, i.created_at, i.updated_at, i.closed_at, i.row_version, i.archived_at, (SELECT COUNT(*) FROM issue_deps d CROSS JOIN issues b WHERE d.project_id=i.project_id AND d.issue_id=i.id AND b.id=d.depends_on_id AND b.project_id=d.project_id AND b.archived_at IS NULL AND b.status IN ('Open','InProgress')) AS open_blocker_count, (SELECT COUNT(*) FROM issue_deps d WHERE d.project_id=i.project_id AND d.depends_on_id=i.id) AS dependent_count FROM issues i INDEXED BY idx_issues_project_display WHERE i.project_id=?1 AND i.display_number=?11
AND (?2=2 OR (?2=0 AND i.archived_at IS NULL) OR (?2=1 AND i.archived_at IS NOT NULL))
AND (json_array_length(?3)=0 OR i.status IN (SELECT value FROM json_each(?3)))
AND (json_array_length(?4)=0 OR i.priority IN (SELECT value FROM json_each(?4)))
AND (?5 IS NULL OR i.assignee=?5) AND (?6=0 OR i.assignee IS NULL)
AND NOT EXISTS (SELECT 1 FROM json_each(?7) wanted WHERE NOT EXISTS (SELECT 1 FROM json_each(i.labels) label WHERE label.value=wanted.value))
AND (json_array_length(?8)=0 OR EXISTS (SELECT 1 FROM json_each(i.labels) label WHERE label.value IN (SELECT value FROM json_each(?8))))
AND (?9=0 OR ((?9 & 1)<>0 AND i.created_by_session_id IS NULL) OR ((?9 & 2)<>0 AND i.created_by_session_id IS NOT NULL) OR ((?9 & 4)<>0 AND i.idea_id IS NOT NULL) OR ((?9 & 8)<>0 AND i.source_finding_ref IS NOT NULL))
AND (?10 IS NULL OR (?12=1 AND i.display_number=?11) OR (?12=0 AND (i.title LIKE ?10 OR i.body LIKE ?10 OR EXISTS (SELECT 1 FROM json_each(i.labels) label WHERE label.value LIKE ?10) OR (?11 IS NOT NULL AND i.display_number=?11))))
AND (?13=0 OR (i.archived_at IS NULL AND i.status='Open' AND ((?13=1 AND (SELECT COUNT(*) FROM issue_deps d CROSS JOIN issues b WHERE d.project_id=i.project_id AND d.issue_id=i.id AND b.id=d.depends_on_id AND b.project_id=d.project_id AND b.archived_at IS NULL AND b.status IN ('Open','InProgress'))=0) OR (?13=2 AND (SELECT COUNT(*) FROM issue_deps d CROSS JOIN issues b WHERE d.project_id=i.project_id AND d.issue_id=i.id AND b.id=d.depends_on_id AND b.project_id=d.project_id AND b.archived_at IS NULL AND b.status IN ('Open','InProgress'))>0))))
AND (?14 IS NULL OR EXISTS (SELECT 1 FROM initiative_issues l WHERE l.issue_id=i.id AND l.unlinked_at IS NULL AND l.initiative_id IN (WITH RECURSIVE subtree(id,n) AS (SELECT ?14,1 UNION ALL SELECT c.id,subtree.n+1 FROM subtree JOIN initiatives c ON c.parent_id=subtree.id WHERE subtree.n<64) SELECT id FROM subtree))) AND (i.updated_at>?15) ORDER BY updated_at ASC, display_number DESC, id DESC LIMIT ?19)) ORDER BY updated_at ASC, display_number DESC, id DESC LIMIT ?19"#;

pub(super) const EXACT_NUMBER_FORWARD: &str = r#"SELECT * FROM (SELECT * FROM (SELECT i.id, i.project_id, i.display_number, i.title, i.body, i.status, i.priority, i.labels, i.created_by_session_id, i.assignee, i.idea_id, i.source_event_id, i.source_finding_ref, i.created_at, i.updated_at, i.closed_at, i.row_version, i.archived_at, (SELECT COUNT(*) FROM issue_deps d CROSS JOIN issues b WHERE d.project_id=i.project_id AND d.issue_id=i.id AND b.id=d.depends_on_id AND b.project_id=d.project_id AND b.archived_at IS NULL AND b.status IN ('Open','InProgress')) AS open_blocker_count, (SELECT COUNT(*) FROM issue_deps d WHERE d.project_id=i.project_id AND d.depends_on_id=i.id) AS dependent_count FROM issues i INDEXED BY idx_issues_project_display WHERE i.project_id=?1 AND i.display_number=?11
AND (?2=2 OR (?2=0 AND i.archived_at IS NULL) OR (?2=1 AND i.archived_at IS NOT NULL))
AND (json_array_length(?3)=0 OR i.status IN (SELECT value FROM json_each(?3)))
AND (json_array_length(?4)=0 OR i.priority IN (SELECT value FROM json_each(?4)))
AND (?5 IS NULL OR i.assignee=?5) AND (?6=0 OR i.assignee IS NULL)
AND NOT EXISTS (SELECT 1 FROM json_each(?7) wanted WHERE NOT EXISTS (SELECT 1 FROM json_each(i.labels) label WHERE label.value=wanted.value))
AND (json_array_length(?8)=0 OR EXISTS (SELECT 1 FROM json_each(i.labels) label WHERE label.value IN (SELECT value FROM json_each(?8))))
AND (?9=0 OR ((?9 & 1)<>0 AND i.created_by_session_id IS NULL) OR ((?9 & 2)<>0 AND i.created_by_session_id IS NOT NULL) OR ((?9 & 4)<>0 AND i.idea_id IS NOT NULL) OR ((?9 & 8)<>0 AND i.source_finding_ref IS NOT NULL))
AND (?10 IS NULL OR (?12=1 AND i.display_number=?11) OR (?12=0 AND (i.title LIKE ?10 OR i.body LIKE ?10 OR EXISTS (SELECT 1 FROM json_each(i.labels) label WHERE label.value LIKE ?10) OR (?11 IS NOT NULL AND i.display_number=?11))))
AND (?13=0 OR (i.archived_at IS NULL AND i.status='Open' AND ((?13=1 AND (SELECT COUNT(*) FROM issue_deps d CROSS JOIN issues b WHERE d.project_id=i.project_id AND d.issue_id=i.id AND b.id=d.depends_on_id AND b.project_id=d.project_id AND b.archived_at IS NULL AND b.status IN ('Open','InProgress'))=0) OR (?13=2 AND (SELECT COUNT(*) FROM issue_deps d CROSS JOIN issues b WHERE d.project_id=i.project_id AND d.issue_id=i.id AND b.id=d.depends_on_id AND b.project_id=d.project_id AND b.archived_at IS NULL AND b.status IN ('Open','InProgress'))>0))))
AND (?14 IS NULL OR EXISTS (SELECT 1 FROM initiative_issues l WHERE l.issue_id=i.id AND l.unlinked_at IS NULL AND l.initiative_id IN (WITH RECURSIVE subtree(id,n) AS (SELECT ?14,1 UNION ALL SELECT c.id,subtree.n+1 FROM subtree JOIN initiatives c ON c.parent_id=subtree.id WHERE subtree.n<64) SELECT id FROM subtree))) AND ((i.display_number,i.id)>(?17,?18)) ORDER BY display_number ASC, id ASC LIMIT ?19)) ORDER BY display_number ASC, id ASC LIMIT ?19"#;

pub(super) const EXACT_NUMBER_BACKWARD: &str = r#"SELECT * FROM (SELECT * FROM (SELECT i.id, i.project_id, i.display_number, i.title, i.body, i.status, i.priority, i.labels, i.created_by_session_id, i.assignee, i.idea_id, i.source_event_id, i.source_finding_ref, i.created_at, i.updated_at, i.closed_at, i.row_version, i.archived_at, (SELECT COUNT(*) FROM issue_deps d CROSS JOIN issues b WHERE d.project_id=i.project_id AND d.issue_id=i.id AND b.id=d.depends_on_id AND b.project_id=d.project_id AND b.archived_at IS NULL AND b.status IN ('Open','InProgress')) AS open_blocker_count, (SELECT COUNT(*) FROM issue_deps d WHERE d.project_id=i.project_id AND d.depends_on_id=i.id) AS dependent_count FROM issues i INDEXED BY idx_issues_project_display WHERE i.project_id=?1 AND i.display_number=?11
AND (?2=2 OR (?2=0 AND i.archived_at IS NULL) OR (?2=1 AND i.archived_at IS NOT NULL))
AND (json_array_length(?3)=0 OR i.status IN (SELECT value FROM json_each(?3)))
AND (json_array_length(?4)=0 OR i.priority IN (SELECT value FROM json_each(?4)))
AND (?5 IS NULL OR i.assignee=?5) AND (?6=0 OR i.assignee IS NULL)
AND NOT EXISTS (SELECT 1 FROM json_each(?7) wanted WHERE NOT EXISTS (SELECT 1 FROM json_each(i.labels) label WHERE label.value=wanted.value))
AND (json_array_length(?8)=0 OR EXISTS (SELECT 1 FROM json_each(i.labels) label WHERE label.value IN (SELECT value FROM json_each(?8))))
AND (?9=0 OR ((?9 & 1)<>0 AND i.created_by_session_id IS NULL) OR ((?9 & 2)<>0 AND i.created_by_session_id IS NOT NULL) OR ((?9 & 4)<>0 AND i.idea_id IS NOT NULL) OR ((?9 & 8)<>0 AND i.source_finding_ref IS NOT NULL))
AND (?10 IS NULL OR (?12=1 AND i.display_number=?11) OR (?12=0 AND (i.title LIKE ?10 OR i.body LIKE ?10 OR EXISTS (SELECT 1 FROM json_each(i.labels) label WHERE label.value LIKE ?10) OR (?11 IS NOT NULL AND i.display_number=?11))))
AND (?13=0 OR (i.archived_at IS NULL AND i.status='Open' AND ((?13=1 AND (SELECT COUNT(*) FROM issue_deps d CROSS JOIN issues b WHERE d.project_id=i.project_id AND d.issue_id=i.id AND b.id=d.depends_on_id AND b.project_id=d.project_id AND b.archived_at IS NULL AND b.status IN ('Open','InProgress'))=0) OR (?13=2 AND (SELECT COUNT(*) FROM issue_deps d CROSS JOIN issues b WHERE d.project_id=i.project_id AND d.issue_id=i.id AND b.id=d.depends_on_id AND b.project_id=d.project_id AND b.archived_at IS NULL AND b.status IN ('Open','InProgress'))>0))))
AND (?14 IS NULL OR EXISTS (SELECT 1 FROM initiative_issues l WHERE l.issue_id=i.id AND l.unlinked_at IS NULL AND l.initiative_id IN (WITH RECURSIVE subtree(id,n) AS (SELECT ?14,1 UNION ALL SELECT c.id,subtree.n+1 FROM subtree JOIN initiatives c ON c.parent_id=subtree.id WHERE subtree.n<64) SELECT id FROM subtree))) AND ((i.display_number,i.id)<(?17,?18)) ORDER BY display_number DESC, id DESC LIMIT ?19)) ORDER BY display_number DESC, id DESC LIMIT ?19"#;

pub(super) const EXACT_PRIORITY_FORWARD: &str = r#"SELECT * FROM (SELECT * FROM (SELECT i.id, i.project_id, i.display_number, i.title, i.body, i.status, i.priority, i.labels, i.created_by_session_id, i.assignee, i.idea_id, i.source_event_id, i.source_finding_ref, i.created_at, i.updated_at, i.closed_at, i.row_version, i.archived_at, (SELECT COUNT(*) FROM issue_deps d CROSS JOIN issues b WHERE d.project_id=i.project_id AND d.issue_id=i.id AND b.id=d.depends_on_id AND b.project_id=d.project_id AND b.archived_at IS NULL AND b.status IN ('Open','InProgress')) AS open_blocker_count, (SELECT COUNT(*) FROM issue_deps d WHERE d.project_id=i.project_id AND d.depends_on_id=i.id) AS dependent_count FROM issues i INDEXED BY idx_issues_project_display WHERE i.project_id=?1 AND i.display_number=?11
AND (?2=2 OR (?2=0 AND i.archived_at IS NULL) OR (?2=1 AND i.archived_at IS NOT NULL))
AND (json_array_length(?3)=0 OR i.status IN (SELECT value FROM json_each(?3)))
AND (json_array_length(?4)=0 OR i.priority IN (SELECT value FROM json_each(?4)))
AND (?5 IS NULL OR i.assignee=?5) AND (?6=0 OR i.assignee IS NULL)
AND NOT EXISTS (SELECT 1 FROM json_each(?7) wanted WHERE NOT EXISTS (SELECT 1 FROM json_each(i.labels) label WHERE label.value=wanted.value))
AND (json_array_length(?8)=0 OR EXISTS (SELECT 1 FROM json_each(i.labels) label WHERE label.value IN (SELECT value FROM json_each(?8))))
AND (?9=0 OR ((?9 & 1)<>0 AND i.created_by_session_id IS NULL) OR ((?9 & 2)<>0 AND i.created_by_session_id IS NOT NULL) OR ((?9 & 4)<>0 AND i.idea_id IS NOT NULL) OR ((?9 & 8)<>0 AND i.source_finding_ref IS NOT NULL))
AND (?10 IS NULL OR (?12=1 AND i.display_number=?11) OR (?12=0 AND (i.title LIKE ?10 OR i.body LIKE ?10 OR EXISTS (SELECT 1 FROM json_each(i.labels) label WHERE label.value LIKE ?10) OR (?11 IS NOT NULL AND i.display_number=?11))))
AND (?13=0 OR (i.archived_at IS NULL AND i.status='Open' AND ((?13=1 AND (SELECT COUNT(*) FROM issue_deps d CROSS JOIN issues b WHERE d.project_id=i.project_id AND d.issue_id=i.id AND b.id=d.depends_on_id AND b.project_id=d.project_id AND b.archived_at IS NULL AND b.status IN ('Open','InProgress'))=0) OR (?13=2 AND (SELECT COUNT(*) FROM issue_deps d CROSS JOIN issues b WHERE d.project_id=i.project_id AND d.issue_id=i.id AND b.id=d.depends_on_id AND b.project_id=d.project_id AND b.archived_at IS NULL AND b.status IN ('Open','InProgress'))>0))))
AND (?14 IS NULL OR EXISTS (SELECT 1 FROM initiative_issues l WHERE l.issue_id=i.id AND l.unlinked_at IS NULL AND l.initiative_id IN (WITH RECURSIVE subtree(id,n) AS (SELECT ?14,1 UNION ALL SELECT c.id,subtree.n+1 FROM subtree JOIN initiatives c ON c.parent_id=subtree.id WHERE subtree.n<64) SELECT id FROM subtree))) AND ((i.priority IS NULL)=?16 AND COALESCE(i.priority,0)=?15 AND (i.display_number,i.id)>(?17,?18)) ORDER BY display_number ASC, id ASC LIMIT ?19)
UNION ALL
SELECT * FROM (SELECT i.id, i.project_id, i.display_number, i.title, i.body, i.status, i.priority, i.labels, i.created_by_session_id, i.assignee, i.idea_id, i.source_event_id, i.source_finding_ref, i.created_at, i.updated_at, i.closed_at, i.row_version, i.archived_at, (SELECT COUNT(*) FROM issue_deps d CROSS JOIN issues b WHERE d.project_id=i.project_id AND d.issue_id=i.id AND b.id=d.depends_on_id AND b.project_id=d.project_id AND b.archived_at IS NULL AND b.status IN ('Open','InProgress')) AS open_blocker_count, (SELECT COUNT(*) FROM issue_deps d WHERE d.project_id=i.project_id AND d.depends_on_id=i.id) AS dependent_count FROM issues i INDEXED BY idx_issues_project_display WHERE i.project_id=?1 AND i.display_number=?11
AND (?2=2 OR (?2=0 AND i.archived_at IS NULL) OR (?2=1 AND i.archived_at IS NOT NULL))
AND (json_array_length(?3)=0 OR i.status IN (SELECT value FROM json_each(?3)))
AND (json_array_length(?4)=0 OR i.priority IN (SELECT value FROM json_each(?4)))
AND (?5 IS NULL OR i.assignee=?5) AND (?6=0 OR i.assignee IS NULL)
AND NOT EXISTS (SELECT 1 FROM json_each(?7) wanted WHERE NOT EXISTS (SELECT 1 FROM json_each(i.labels) label WHERE label.value=wanted.value))
AND (json_array_length(?8)=0 OR EXISTS (SELECT 1 FROM json_each(i.labels) label WHERE label.value IN (SELECT value FROM json_each(?8))))
AND (?9=0 OR ((?9 & 1)<>0 AND i.created_by_session_id IS NULL) OR ((?9 & 2)<>0 AND i.created_by_session_id IS NOT NULL) OR ((?9 & 4)<>0 AND i.idea_id IS NOT NULL) OR ((?9 & 8)<>0 AND i.source_finding_ref IS NOT NULL))
AND (?10 IS NULL OR (?12=1 AND i.display_number=?11) OR (?12=0 AND (i.title LIKE ?10 OR i.body LIKE ?10 OR EXISTS (SELECT 1 FROM json_each(i.labels) label WHERE label.value LIKE ?10) OR (?11 IS NOT NULL AND i.display_number=?11))))
AND (?13=0 OR (i.archived_at IS NULL AND i.status='Open' AND ((?13=1 AND (SELECT COUNT(*) FROM issue_deps d CROSS JOIN issues b WHERE d.project_id=i.project_id AND d.issue_id=i.id AND b.id=d.depends_on_id AND b.project_id=d.project_id AND b.archived_at IS NULL AND b.status IN ('Open','InProgress'))=0) OR (?13=2 AND (SELECT COUNT(*) FROM issue_deps d CROSS JOIN issues b WHERE d.project_id=i.project_id AND d.issue_id=i.id AND b.id=d.depends_on_id AND b.project_id=d.project_id AND b.archived_at IS NULL AND b.status IN ('Open','InProgress'))>0))))
AND (?14 IS NULL OR EXISTS (SELECT 1 FROM initiative_issues l WHERE l.issue_id=i.id AND l.unlinked_at IS NULL AND l.initiative_id IN (WITH RECURSIVE subtree(id,n) AS (SELECT ?14,1 UNION ALL SELECT c.id,subtree.n+1 FROM subtree JOIN initiatives c ON c.parent_id=subtree.id WHERE subtree.n<64) SELECT id FROM subtree))) AND (?16=0 AND (i.priority IS NULL)=0 AND COALESCE(i.priority,0)>?15) ORDER BY COALESCE(priority,0) ASC, display_number ASC, id ASC LIMIT ?19)
UNION ALL
SELECT * FROM (SELECT i.id, i.project_id, i.display_number, i.title, i.body, i.status, i.priority, i.labels, i.created_by_session_id, i.assignee, i.idea_id, i.source_event_id, i.source_finding_ref, i.created_at, i.updated_at, i.closed_at, i.row_version, i.archived_at, (SELECT COUNT(*) FROM issue_deps d CROSS JOIN issues b WHERE d.project_id=i.project_id AND d.issue_id=i.id AND b.id=d.depends_on_id AND b.project_id=d.project_id AND b.archived_at IS NULL AND b.status IN ('Open','InProgress')) AS open_blocker_count, (SELECT COUNT(*) FROM issue_deps d WHERE d.project_id=i.project_id AND d.depends_on_id=i.id) AS dependent_count FROM issues i INDEXED BY idx_issues_project_display WHERE i.project_id=?1 AND i.display_number=?11
AND (?2=2 OR (?2=0 AND i.archived_at IS NULL) OR (?2=1 AND i.archived_at IS NOT NULL))
AND (json_array_length(?3)=0 OR i.status IN (SELECT value FROM json_each(?3)))
AND (json_array_length(?4)=0 OR i.priority IN (SELECT value FROM json_each(?4)))
AND (?5 IS NULL OR i.assignee=?5) AND (?6=0 OR i.assignee IS NULL)
AND NOT EXISTS (SELECT 1 FROM json_each(?7) wanted WHERE NOT EXISTS (SELECT 1 FROM json_each(i.labels) label WHERE label.value=wanted.value))
AND (json_array_length(?8)=0 OR EXISTS (SELECT 1 FROM json_each(i.labels) label WHERE label.value IN (SELECT value FROM json_each(?8))))
AND (?9=0 OR ((?9 & 1)<>0 AND i.created_by_session_id IS NULL) OR ((?9 & 2)<>0 AND i.created_by_session_id IS NOT NULL) OR ((?9 & 4)<>0 AND i.idea_id IS NOT NULL) OR ((?9 & 8)<>0 AND i.source_finding_ref IS NOT NULL))
AND (?10 IS NULL OR (?12=1 AND i.display_number=?11) OR (?12=0 AND (i.title LIKE ?10 OR i.body LIKE ?10 OR EXISTS (SELECT 1 FROM json_each(i.labels) label WHERE label.value LIKE ?10) OR (?11 IS NOT NULL AND i.display_number=?11))))
AND (?13=0 OR (i.archived_at IS NULL AND i.status='Open' AND ((?13=1 AND (SELECT COUNT(*) FROM issue_deps d CROSS JOIN issues b WHERE d.project_id=i.project_id AND d.issue_id=i.id AND b.id=d.depends_on_id AND b.project_id=d.project_id AND b.archived_at IS NULL AND b.status IN ('Open','InProgress'))=0) OR (?13=2 AND (SELECT COUNT(*) FROM issue_deps d CROSS JOIN issues b WHERE d.project_id=i.project_id AND d.issue_id=i.id AND b.id=d.depends_on_id AND b.project_id=d.project_id AND b.archived_at IS NULL AND b.status IN ('Open','InProgress'))>0))))
AND (?14 IS NULL OR EXISTS (SELECT 1 FROM initiative_issues l WHERE l.issue_id=i.id AND l.unlinked_at IS NULL AND l.initiative_id IN (WITH RECURSIVE subtree(id,n) AS (SELECT ?14,1 UNION ALL SELECT c.id,subtree.n+1 FROM subtree JOIN initiatives c ON c.parent_id=subtree.id WHERE subtree.n<64) SELECT id FROM subtree))) AND (?16=0 AND (i.priority IS NULL)=1) ORDER BY display_number ASC, id ASC LIMIT ?19)) ORDER BY (priority IS NULL) ASC, COALESCE(priority,0) ASC, display_number ASC, id ASC LIMIT ?19"#;

pub(super) const EXACT_PRIORITY_BACKWARD: &str = r#"SELECT * FROM (SELECT * FROM (SELECT i.id, i.project_id, i.display_number, i.title, i.body, i.status, i.priority, i.labels, i.created_by_session_id, i.assignee, i.idea_id, i.source_event_id, i.source_finding_ref, i.created_at, i.updated_at, i.closed_at, i.row_version, i.archived_at, (SELECT COUNT(*) FROM issue_deps d CROSS JOIN issues b WHERE d.project_id=i.project_id AND d.issue_id=i.id AND b.id=d.depends_on_id AND b.project_id=d.project_id AND b.archived_at IS NULL AND b.status IN ('Open','InProgress')) AS open_blocker_count, (SELECT COUNT(*) FROM issue_deps d WHERE d.project_id=i.project_id AND d.depends_on_id=i.id) AS dependent_count FROM issues i INDEXED BY idx_issues_project_display WHERE i.project_id=?1 AND i.display_number=?11
AND (?2=2 OR (?2=0 AND i.archived_at IS NULL) OR (?2=1 AND i.archived_at IS NOT NULL))
AND (json_array_length(?3)=0 OR i.status IN (SELECT value FROM json_each(?3)))
AND (json_array_length(?4)=0 OR i.priority IN (SELECT value FROM json_each(?4)))
AND (?5 IS NULL OR i.assignee=?5) AND (?6=0 OR i.assignee IS NULL)
AND NOT EXISTS (SELECT 1 FROM json_each(?7) wanted WHERE NOT EXISTS (SELECT 1 FROM json_each(i.labels) label WHERE label.value=wanted.value))
AND (json_array_length(?8)=0 OR EXISTS (SELECT 1 FROM json_each(i.labels) label WHERE label.value IN (SELECT value FROM json_each(?8))))
AND (?9=0 OR ((?9 & 1)<>0 AND i.created_by_session_id IS NULL) OR ((?9 & 2)<>0 AND i.created_by_session_id IS NOT NULL) OR ((?9 & 4)<>0 AND i.idea_id IS NOT NULL) OR ((?9 & 8)<>0 AND i.source_finding_ref IS NOT NULL))
AND (?10 IS NULL OR (?12=1 AND i.display_number=?11) OR (?12=0 AND (i.title LIKE ?10 OR i.body LIKE ?10 OR EXISTS (SELECT 1 FROM json_each(i.labels) label WHERE label.value LIKE ?10) OR (?11 IS NOT NULL AND i.display_number=?11))))
AND (?13=0 OR (i.archived_at IS NULL AND i.status='Open' AND ((?13=1 AND (SELECT COUNT(*) FROM issue_deps d CROSS JOIN issues b WHERE d.project_id=i.project_id AND d.issue_id=i.id AND b.id=d.depends_on_id AND b.project_id=d.project_id AND b.archived_at IS NULL AND b.status IN ('Open','InProgress'))=0) OR (?13=2 AND (SELECT COUNT(*) FROM issue_deps d CROSS JOIN issues b WHERE d.project_id=i.project_id AND d.issue_id=i.id AND b.id=d.depends_on_id AND b.project_id=d.project_id AND b.archived_at IS NULL AND b.status IN ('Open','InProgress'))>0))))
AND (?14 IS NULL OR EXISTS (SELECT 1 FROM initiative_issues l WHERE l.issue_id=i.id AND l.unlinked_at IS NULL AND l.initiative_id IN (WITH RECURSIVE subtree(id,n) AS (SELECT ?14,1 UNION ALL SELECT c.id,subtree.n+1 FROM subtree JOIN initiatives c ON c.parent_id=subtree.id WHERE subtree.n<64) SELECT id FROM subtree))) AND ((i.priority IS NULL)=?16 AND COALESCE(i.priority,0)=?15 AND (i.display_number,i.id)<(?17,?18)) ORDER BY display_number DESC, id DESC LIMIT ?19)
UNION ALL
SELECT * FROM (SELECT i.id, i.project_id, i.display_number, i.title, i.body, i.status, i.priority, i.labels, i.created_by_session_id, i.assignee, i.idea_id, i.source_event_id, i.source_finding_ref, i.created_at, i.updated_at, i.closed_at, i.row_version, i.archived_at, (SELECT COUNT(*) FROM issue_deps d CROSS JOIN issues b WHERE d.project_id=i.project_id AND d.issue_id=i.id AND b.id=d.depends_on_id AND b.project_id=d.project_id AND b.archived_at IS NULL AND b.status IN ('Open','InProgress')) AS open_blocker_count, (SELECT COUNT(*) FROM issue_deps d WHERE d.project_id=i.project_id AND d.depends_on_id=i.id) AS dependent_count FROM issues i INDEXED BY idx_issues_project_display WHERE i.project_id=?1 AND i.display_number=?11
AND (?2=2 OR (?2=0 AND i.archived_at IS NULL) OR (?2=1 AND i.archived_at IS NOT NULL))
AND (json_array_length(?3)=0 OR i.status IN (SELECT value FROM json_each(?3)))
AND (json_array_length(?4)=0 OR i.priority IN (SELECT value FROM json_each(?4)))
AND (?5 IS NULL OR i.assignee=?5) AND (?6=0 OR i.assignee IS NULL)
AND NOT EXISTS (SELECT 1 FROM json_each(?7) wanted WHERE NOT EXISTS (SELECT 1 FROM json_each(i.labels) label WHERE label.value=wanted.value))
AND (json_array_length(?8)=0 OR EXISTS (SELECT 1 FROM json_each(i.labels) label WHERE label.value IN (SELECT value FROM json_each(?8))))
AND (?9=0 OR ((?9 & 1)<>0 AND i.created_by_session_id IS NULL) OR ((?9 & 2)<>0 AND i.created_by_session_id IS NOT NULL) OR ((?9 & 4)<>0 AND i.idea_id IS NOT NULL) OR ((?9 & 8)<>0 AND i.source_finding_ref IS NOT NULL))
AND (?10 IS NULL OR (?12=1 AND i.display_number=?11) OR (?12=0 AND (i.title LIKE ?10 OR i.body LIKE ?10 OR EXISTS (SELECT 1 FROM json_each(i.labels) label WHERE label.value LIKE ?10) OR (?11 IS NOT NULL AND i.display_number=?11))))
AND (?13=0 OR (i.archived_at IS NULL AND i.status='Open' AND ((?13=1 AND (SELECT COUNT(*) FROM issue_deps d CROSS JOIN issues b WHERE d.project_id=i.project_id AND d.issue_id=i.id AND b.id=d.depends_on_id AND b.project_id=d.project_id AND b.archived_at IS NULL AND b.status IN ('Open','InProgress'))=0) OR (?13=2 AND (SELECT COUNT(*) FROM issue_deps d CROSS JOIN issues b WHERE d.project_id=i.project_id AND d.issue_id=i.id AND b.id=d.depends_on_id AND b.project_id=d.project_id AND b.archived_at IS NULL AND b.status IN ('Open','InProgress'))>0))))
AND (?14 IS NULL OR EXISTS (SELECT 1 FROM initiative_issues l WHERE l.issue_id=i.id AND l.unlinked_at IS NULL AND l.initiative_id IN (WITH RECURSIVE subtree(id,n) AS (SELECT ?14,1 UNION ALL SELECT c.id,subtree.n+1 FROM subtree JOIN initiatives c ON c.parent_id=subtree.id WHERE subtree.n<64) SELECT id FROM subtree))) AND (?16=0 AND (i.priority IS NULL)=0 AND COALESCE(i.priority,0)<?15) ORDER BY COALESCE(priority,0) DESC, display_number DESC, id DESC LIMIT ?19)
UNION ALL
SELECT * FROM (SELECT i.id, i.project_id, i.display_number, i.title, i.body, i.status, i.priority, i.labels, i.created_by_session_id, i.assignee, i.idea_id, i.source_event_id, i.source_finding_ref, i.created_at, i.updated_at, i.closed_at, i.row_version, i.archived_at, (SELECT COUNT(*) FROM issue_deps d CROSS JOIN issues b WHERE d.project_id=i.project_id AND d.issue_id=i.id AND b.id=d.depends_on_id AND b.project_id=d.project_id AND b.archived_at IS NULL AND b.status IN ('Open','InProgress')) AS open_blocker_count, (SELECT COUNT(*) FROM issue_deps d WHERE d.project_id=i.project_id AND d.depends_on_id=i.id) AS dependent_count FROM issues i INDEXED BY idx_issues_project_display WHERE i.project_id=?1 AND i.display_number=?11
AND (?2=2 OR (?2=0 AND i.archived_at IS NULL) OR (?2=1 AND i.archived_at IS NOT NULL))
AND (json_array_length(?3)=0 OR i.status IN (SELECT value FROM json_each(?3)))
AND (json_array_length(?4)=0 OR i.priority IN (SELECT value FROM json_each(?4)))
AND (?5 IS NULL OR i.assignee=?5) AND (?6=0 OR i.assignee IS NULL)
AND NOT EXISTS (SELECT 1 FROM json_each(?7) wanted WHERE NOT EXISTS (SELECT 1 FROM json_each(i.labels) label WHERE label.value=wanted.value))
AND (json_array_length(?8)=0 OR EXISTS (SELECT 1 FROM json_each(i.labels) label WHERE label.value IN (SELECT value FROM json_each(?8))))
AND (?9=0 OR ((?9 & 1)<>0 AND i.created_by_session_id IS NULL) OR ((?9 & 2)<>0 AND i.created_by_session_id IS NOT NULL) OR ((?9 & 4)<>0 AND i.idea_id IS NOT NULL) OR ((?9 & 8)<>0 AND i.source_finding_ref IS NOT NULL))
AND (?10 IS NULL OR (?12=1 AND i.display_number=?11) OR (?12=0 AND (i.title LIKE ?10 OR i.body LIKE ?10 OR EXISTS (SELECT 1 FROM json_each(i.labels) label WHERE label.value LIKE ?10) OR (?11 IS NOT NULL AND i.display_number=?11))))
AND (?13=0 OR (i.archived_at IS NULL AND i.status='Open' AND ((?13=1 AND (SELECT COUNT(*) FROM issue_deps d CROSS JOIN issues b WHERE d.project_id=i.project_id AND d.issue_id=i.id AND b.id=d.depends_on_id AND b.project_id=d.project_id AND b.archived_at IS NULL AND b.status IN ('Open','InProgress'))=0) OR (?13=2 AND (SELECT COUNT(*) FROM issue_deps d CROSS JOIN issues b WHERE d.project_id=i.project_id AND d.issue_id=i.id AND b.id=d.depends_on_id AND b.project_id=d.project_id AND b.archived_at IS NULL AND b.status IN ('Open','InProgress'))>0))))
AND (?14 IS NULL OR EXISTS (SELECT 1 FROM initiative_issues l WHERE l.issue_id=i.id AND l.unlinked_at IS NULL AND l.initiative_id IN (WITH RECURSIVE subtree(id,n) AS (SELECT ?14,1 UNION ALL SELECT c.id,subtree.n+1 FROM subtree JOIN initiatives c ON c.parent_id=subtree.id WHERE subtree.n<64) SELECT id FROM subtree))) AND (?16=1 AND (i.priority IS NULL)=0) ORDER BY COALESCE(priority,0) DESC, display_number DESC, id DESC LIMIT ?19)) ORDER BY (priority IS NULL) DESC, COALESCE(priority,0) DESC, display_number DESC, id DESC LIMIT ?19"#;

#[cfg(test)]
mod tests {
    use super::*;
    use rsid_store::store::Store;

    #[test]
    fn all_issue_page_queries_prepare_against_current_schema() {
        let store = Store::open_in_memory().unwrap();
        for sql in [
            UPDATED_FORWARD,
            UPDATED_BACKWARD,
            NUMBER_FORWARD,
            NUMBER_BACKWARD,
            PRIORITY_FORWARD,
            PRIORITY_BACKWARD,
        ] {
            let statement = store.conn.prepare(sql).unwrap();
            assert_eq!(statement.parameter_count(), 19);
            assert!(statement.readonly());
        }
    }

    #[test]
    fn exact_queries_keep_all_filters_and_cursor_conditions() {
        for (ordinary, exact, index) in [
            (
                UPDATED_FORWARD,
                EXACT_UPDATED_FORWARD,
                "issues_remote_updated_seek",
            ),
            (
                UPDATED_BACKWARD,
                EXACT_UPDATED_BACKWARD,
                "issues_remote_updated_seek",
            ),
            (
                NUMBER_FORWARD,
                EXACT_NUMBER_FORWARD,
                "idx_issues_project_display",
            ),
            (
                NUMBER_BACKWARD,
                EXACT_NUMBER_BACKWARD,
                "idx_issues_project_display",
            ),
            (
                PRIORITY_FORWARD,
                EXACT_PRIORITY_FORWARD,
                "issues_remote_priority_seek",
            ),
            (
                PRIORITY_BACKWARD,
                EXACT_PRIORITY_BACKWARD,
                "issues_remote_priority_seek",
            ),
        ] {
            let expected = ordinary.replace(&format!("INDEXED BY {index} WHERE i.project_id=?1"), "INDEXED BY idx_issues_project_display WHERE i.project_id=?1 AND i.display_number=?11");
            assert_eq!(exact, expected);
        }
    }
}
