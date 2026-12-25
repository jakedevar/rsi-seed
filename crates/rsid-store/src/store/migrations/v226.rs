impl Store {
    fn migrate_v226(&self, version: i32) -> Result<()> {
        if version < 226 {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS satellite_receiver_inbox (
                    hub_installation_id TEXT NOT NULL CHECK(rsi_uuid_is_canonical(hub_installation_id)),
                    attempt_id TEXT NOT NULL CHECK(rsi_uuid_is_canonical(attempt_id)),
                    request_fingerprint TEXT NOT NULL
                        CHECK(length(request_fingerprint)=64 AND request_fingerprint NOT GLOB '*[^0-9a-f]*'),
                    local_project_id TEXT NOT NULL
                        CHECK(rsi_uuid_is_canonical(local_project_id)),
                    local_session_id TEXT
                        CHECK(local_session_id IS NULL OR rsi_uuid_is_canonical(local_session_id)),
                    state TEXT NOT NULL CHECK(state IN ('offered','bound','outcome_recorded','acknowledged')),
                    receipt_sequence INTEGER NOT NULL CHECK(receipt_sequence >= 1),
                    outcome TEXT CHECK(outcome IS NULL OR outcome IN ('succeeded','failed','cancelled')),
                    outcome_detail TEXT
                        CHECK(outcome_detail IS NULL OR length(outcome_detail) BETWEEN 1 AND 4096),
                    offered_at TEXT NOT NULL CHECK(rsi_rfc3339_nanos_is_canonical(offered_at)),
                    bound_at TEXT CHECK(bound_at IS NULL OR rsi_rfc3339_nanos_is_canonical(bound_at)),
                    outcome_at TEXT CHECK(outcome_at IS NULL OR rsi_rfc3339_nanos_is_canonical(outcome_at)),
                    acknowledged_at TEXT
                        CHECK(acknowledged_at IS NULL OR rsi_rfc3339_nanos_is_canonical(acknowledged_at)),
                    PRIMARY KEY(hub_installation_id, attempt_id),
                    UNIQUE(hub_installation_id, receipt_sequence),
                    CHECK((local_session_id IS NULL) = (bound_at IS NULL)),
                    CHECK((outcome IS NULL) = (outcome_at IS NULL)),
                    CHECK(outcome_detail IS NULL OR outcome IS NOT NULL),
                    CHECK(outcome IS NOT 'succeeded' OR local_session_id IS NOT NULL),
                    CHECK(
                        (state='offered' AND local_session_id IS NULL AND outcome IS NULL
                            AND acknowledged_at IS NULL)
                        OR (state='bound' AND local_session_id IS NOT NULL AND outcome IS NULL
                            AND acknowledged_at IS NULL)
                        OR (state='outcome_recorded' AND outcome IS NOT NULL AND acknowledged_at IS NULL)
                        OR (state='acknowledged' AND outcome IS NOT NULL AND acknowledged_at IS NOT NULL)
                    )
                ) WITHOUT ROWID;
                CREATE UNIQUE INDEX IF NOT EXISTS satellite_receiver_inbox_session
                    ON satellite_receiver_inbox(local_session_id) WHERE local_session_id IS NOT NULL;
                CREATE TRIGGER IF NOT EXISTS satellite_receiver_inbox_no_delete BEFORE DELETE ON satellite_receiver_inbox
                BEGIN SELECT RAISE(ABORT,'satellite receiver inbox rows are append only'); END;
                CREATE TRIGGER IF NOT EXISTS satellite_receiver_inbox_no_replace BEFORE INSERT ON satellite_receiver_inbox
                WHEN EXISTS(SELECT 1 FROM satellite_receiver_inbox
                    WHERE (hub_installation_id=NEW.hub_installation_id AND attempt_id=NEW.attempt_id)
                       OR (hub_installation_id=NEW.hub_installation_id
                           AND receipt_sequence=NEW.receipt_sequence)
                       OR (NEW.local_session_id IS NOT NULL AND local_session_id=NEW.local_session_id))
                BEGIN SELECT RAISE(ABORT,'satellite receiver inbox rows cannot be replaced'); END;
                CREATE TRIGGER IF NOT EXISTS satellite_receiver_inbox_session_exclusive BEFORE UPDATE ON satellite_receiver_inbox
                WHEN NEW.local_session_id IS NOT NULL
                 AND EXISTS(SELECT 1 FROM satellite_receiver_inbox
                    WHERE local_session_id=NEW.local_session_id
                      AND NOT (hub_installation_id=OLD.hub_installation_id
                               AND attempt_id=OLD.attempt_id))
                BEGIN SELECT RAISE(ABORT,'satellite receiver inbox session already serves another attempt'); END;
                CREATE TRIGGER IF NOT EXISTS satellite_receiver_inbox_identity_immutable BEFORE UPDATE ON satellite_receiver_inbox
                WHEN NEW.hub_installation_id IS NOT OLD.hub_installation_id
                  OR NEW.attempt_id IS NOT OLD.attempt_id
                  OR NEW.request_fingerprint IS NOT OLD.request_fingerprint
                  OR NEW.local_project_id IS NOT OLD.local_project_id
                  OR NEW.receipt_sequence IS NOT OLD.receipt_sequence
                  OR NEW.offered_at IS NOT OLD.offered_at
                BEGIN SELECT RAISE(ABORT,'satellite receiver inbox identity is immutable'); END;
                CREATE TRIGGER IF NOT EXISTS satellite_receiver_inbox_forward_only BEFORE UPDATE ON satellite_receiver_inbox
                WHEN (CASE NEW.state WHEN 'offered' THEN 0 WHEN 'bound' THEN 1
                                     WHEN 'outcome_recorded' THEN 2 ELSE 3 END)
                   < (CASE OLD.state WHEN 'offered' THEN 0 WHEN 'bound' THEN 1
                                     WHEN 'outcome_recorded' THEN 2 ELSE 3 END)
                BEGIN SELECT RAISE(ABORT,'satellite receiver inbox state only moves forward'); END;
                CREATE TRIGGER IF NOT EXISTS satellite_receiver_inbox_settled_immutable BEFORE UPDATE ON satellite_receiver_inbox
                WHEN OLD.state='acknowledged'
                  OR (OLD.state <> 'offered'
                      AND (NEW.local_session_id IS NOT OLD.local_session_id
                           OR NEW.bound_at IS NOT OLD.bound_at))
                  OR (OLD.outcome IS NOT NULL
                      AND (NEW.outcome IS NOT OLD.outcome
                           OR NEW.outcome_detail IS NOT OLD.outcome_detail
                           OR NEW.outcome_at IS NOT OLD.outcome_at))
                BEGIN SELECT RAISE(ABORT,'settled satellite receiver inbox fields are immutable'); END;",
            )?;
            tx.pragma_update(None, "user_version", 226)?;
            tx.commit()?;
        }
        Ok(())
    }
}
