// rsi-migration: additive
/// #5435 (#5431 I1): initiatives, the planning layer over Issues. An initiative
/// nests under a same-project parent (depth and cycles are checked by the
/// writer), links Issues through `initiative_issues` (one live initiative per
/// Issue, soft unlinks keep the history) and carries an append-only history of
/// health updates. Rows are never deleted. `creation_fingerprint` is the
/// immutable digest of the normalized create request its idempotency replay
/// compares (#5467). The indexes serve bounded reads (#5466): a page by
/// creation, children and live links in order, the newest update per
/// initiative and the published landings of one Issue. Decisions:
/// `thoughts/shared/plans/2026-10-29-initiatives-i1-data-model.md`.
impl Store {
    fn migrate_v195(&self, version: i32) -> Result<()> {
        if version < 195 {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
            tx.execute_batch(
                "CREATE TABLE initiatives (
                    id TEXT PRIMARY KEY CHECK(length(id)=36 AND id=lower(id)),
                    project_id TEXT NOT NULL CHECK(length(project_id)=36 AND project_id=lower(project_id))
                        REFERENCES projects(id) ON DELETE RESTRICT,
                    parent_id TEXT CHECK(parent_id IS NULL OR (length(parent_id)=36 AND parent_id=lower(parent_id) AND parent_id!=id)),
                    title TEXT NOT NULL CHECK(length(trim(title))>0 AND length(CAST(title AS BLOB))<=512),
                    strategy TEXT NOT NULL CHECK(length(CAST(strategy AS BLOB))<=65536),
                    owner TEXT NOT NULL CHECK(owner IN ('operator','project_manager')),
                    target_date TEXT CHECK(target_date IS NULL OR (length(target_date)=10 AND date(target_date)=target_date)),
                    status TEXT NOT NULL CHECK(status IN ('Planned','Active','Completed','Cancelled')),
                    update_cadence_days INTEGER NOT NULL CHECK(update_cadence_days BETWEEN 1 AND 90),
                    idempotency_key TEXT NOT NULL CHECK(length(idempotency_key) BETWEEN 1 AND 128),
                    creation_fingerprint TEXT NOT NULL
                        CHECK(length(creation_fingerprint)=64 AND creation_fingerprint=lower(creation_fingerprint)),
                    row_version INTEGER NOT NULL CHECK(row_version>=1),
                    created_at TEXT NOT NULL CHECK(length(created_at)=30),
                    updated_at TEXT NOT NULL CHECK(length(updated_at)=30),
                    UNIQUE(id, project_id),
                    UNIQUE(project_id, idempotency_key),
                    FOREIGN KEY(parent_id, project_id) REFERENCES initiatives(id, project_id) ON DELETE RESTRICT
                );
                CREATE INDEX idx_initiatives_project_created ON initiatives(project_id, created_at, id);
                CREATE INDEX idx_initiatives_parent ON initiatives(parent_id, created_at, id) WHERE parent_id IS NOT NULL;
                CREATE TRIGGER initiatives_no_delete BEFORE DELETE ON initiatives
                BEGIN SELECT RAISE(ABORT,'initiatives cannot be deleted'); END;
                CREATE TRIGGER initiatives_identity_immutable BEFORE UPDATE ON initiatives
                WHEN NEW.id!=OLD.id OR NEW.project_id!=OLD.project_id
                  OR NEW.idempotency_key!=OLD.idempotency_key OR NEW.created_at!=OLD.created_at
                  OR NEW.creation_fingerprint!=OLD.creation_fingerprint
                BEGIN SELECT RAISE(ABORT,'initiative identity is immutable'); END;
                CREATE TABLE initiative_issues (
                    id TEXT PRIMARY KEY CHECK(length(id)=36 AND id=lower(id)),
                    project_id TEXT NOT NULL CHECK(length(project_id)=36 AND project_id=lower(project_id)),
                    initiative_id TEXT NOT NULL,
                    issue_id TEXT NOT NULL,
                    linked_by_session_id TEXT CHECK(linked_by_session_id IS NULL OR (length(linked_by_session_id)=36 AND linked_by_session_id=lower(linked_by_session_id))),
                    linked_at TEXT NOT NULL CHECK(length(linked_at)=30),
                    unlinked_by_session_id TEXT CHECK(unlinked_by_session_id IS NULL OR (length(unlinked_by_session_id)=36 AND unlinked_by_session_id=lower(unlinked_by_session_id))),
                    unlinked_at TEXT CHECK(unlinked_at IS NULL OR length(unlinked_at)=30),
                    CHECK(unlinked_at IS NOT NULL OR unlinked_by_session_id IS NULL),
                    FOREIGN KEY(initiative_id, project_id) REFERENCES initiatives(id, project_id) ON DELETE RESTRICT,
                    FOREIGN KEY(issue_id, project_id) REFERENCES issues(id, project_id) ON DELETE RESTRICT
                );
                CREATE UNIQUE INDEX uidx_initiative_issues_live ON initiative_issues(issue_id) WHERE unlinked_at IS NULL;
                CREATE INDEX idx_initiative_issues_initiative ON initiative_issues(initiative_id, linked_at, id) WHERE unlinked_at IS NULL;
                CREATE TRIGGER initiative_issues_no_delete BEFORE DELETE ON initiative_issues
                BEGIN SELECT RAISE(ABORT,'initiative Issue links cannot be deleted'); END;
                CREATE TRIGGER initiative_issues_unlink_only BEFORE UPDATE ON initiative_issues
                WHEN OLD.unlinked_at IS NOT NULL OR NEW.unlinked_at IS NULL
                  OR NEW.id!=OLD.id OR NEW.project_id!=OLD.project_id
                  OR NEW.initiative_id!=OLD.initiative_id OR NEW.issue_id!=OLD.issue_id
                  OR NEW.linked_by_session_id IS NOT OLD.linked_by_session_id OR NEW.linked_at!=OLD.linked_at
                BEGIN SELECT RAISE(ABORT,'an initiative Issue link is only ever unlinked once'); END;
                CREATE TABLE initiative_updates (
                    id TEXT PRIMARY KEY CHECK(length(id)=36 AND id=lower(id)),
                    project_id TEXT NOT NULL CHECK(length(project_id)=36 AND project_id=lower(project_id)),
                    initiative_id TEXT NOT NULL,
                    health TEXT NOT NULL CHECK(health IN ('on_track','at_risk','off_track')),
                    body TEXT NOT NULL CHECK(length(trim(body))>0 AND length(CAST(body AS BLOB))<=16384),
                    author_kind TEXT NOT NULL CHECK(author_kind IN ('operator','session')),
                    author_session_id TEXT CHECK(author_session_id IS NULL OR (length(author_session_id)=36 AND author_session_id=lower(author_session_id))),
                    idempotency_key TEXT NOT NULL CHECK(length(idempotency_key) BETWEEN 1 AND 128),
                    created_at TEXT NOT NULL CHECK(length(created_at)=30),
                    CHECK((author_kind='session') = (author_session_id IS NOT NULL)),
                    UNIQUE(initiative_id, idempotency_key),
                    FOREIGN KEY(initiative_id, project_id) REFERENCES initiatives(id, project_id) ON DELETE RESTRICT
                );
                CREATE INDEX idx_initiative_updates_latest ON initiative_updates(initiative_id, created_at DESC, id DESC);
                CREATE TRIGGER initiative_updates_append_only BEFORE UPDATE ON initiative_updates
                BEGIN SELECT RAISE(ABORT,'initiative updates are append-only'); END;
                CREATE TRIGGER initiative_updates_no_delete BEFORE DELETE ON initiative_updates
                BEGIN SELECT RAISE(ABORT,'initiative updates cannot be deleted'); END;
                CREATE INDEX idx_rolling_queue_published_issue ON rolling_queue_entries(project_id, issue, finished_at)
                WHERE state='published' AND issue IS NOT NULL;",
            )?;
            tx.pragma_update(None, "user_version", 195)?;
            tx.commit()?;
        }
        Ok(())
    }
}
