// rsi-migration: additive
// #7217 (harness optimization 4/8): the experiment substrate for live topology
// variants. Two new tables and one index; no existing row or object changes.
//
// * `topology_variants`: the operator-approved registry. A variant is the
//   current shipped parent starter plus a typed patch, built by the daemon
//   (`definition_json` is the result, `definition_digest` its canonical
//   digest). Only an operator decision moves a row `proposed -> approved|
//   rejected` and `approved -> revoked`; the definition, digest, parent and
//   patch never change and no row is deleted.
// * `topology_experiments`: created now so the assignment slice needs no second
//   migration. The experiment's seed, arms, weights, caps, class and parent are
//   frozen once it leaves `draft`; the only mutable config is `arm_state_json`.
//   The schema caps the experimental share at 30% and excludes the sensitive
//   Issue class.
// * An expression index so the per-arm assignment counts never scan every
//   execution.
//
// Replay-safe over a rewound user_version (hub #6124): IF NOT EXISTS.
impl Store {
    fn migrate_v209(&self, version: i32) -> Result<()> {
        if version < 209 {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS topology_variants (
                     id TEXT PRIMARY KEY NOT NULL
                       CHECK(length(id) = 36 AND id = lower(id)),
                     project_id TEXT NOT NULL
                       CHECK(length(project_id) = 36 AND project_id = lower(project_id)),
                     name TEXT NOT NULL
                       CHECK(name GLOB 'xp-*' AND length(CAST(name AS BLOB)) <= 64),
                     definition_digest TEXT NOT NULL CHECK(definition_digest GLOB 'sha256:*'),
                     definition_json TEXT NOT NULL CHECK(json_valid(definition_json)),
                     parent_starter TEXT NOT NULL CHECK(length(parent_starter) > 0),
                     parent_digest TEXT NOT NULL CHECK(parent_digest GLOB 'sha256:*'),
                     patch_json TEXT NOT NULL CHECK(json_valid(patch_json)),
                     state TEXT NOT NULL
                       CHECK(state IN ('proposed','approved','rejected','revoked')),
                     proposed_by_session_id TEXT,
                     proposed_at TEXT NOT NULL,
                     decided_at TEXT,
                     decision_note TEXT
                       CHECK(decision_note IS NULL
                             OR length(CAST(decision_note AS BLOB)) <= 2000),
                     topology_id TEXT,
                     row_version INTEGER NOT NULL DEFAULT 1 CHECK(row_version >= 1),
                     UNIQUE(project_id, definition_digest),
                     UNIQUE(project_id, name),
                     CHECK(state = 'proposed' OR decided_at IS NOT NULL),
                     CHECK(state IN ('approved','revoked') OR topology_id IS NULL),
                     CHECK(state NOT IN ('approved','revoked') OR topology_id IS NOT NULL)
                 );
                 CREATE INDEX IF NOT EXISTS topology_variants_by_topology
                     ON topology_variants(topology_id) WHERE topology_id IS NOT NULL;
                 CREATE TRIGGER IF NOT EXISTS topology_variants_no_delete
                 BEFORE DELETE ON topology_variants
                 BEGIN
                     SELECT RAISE(ABORT, 'topology_variants rows are never deleted');
                 END;
                 CREATE TRIGGER IF NOT EXISTS topology_variants_immutable
                 BEFORE UPDATE OF id, project_id, name, definition_digest, definition_json,
                     parent_starter, parent_digest, patch_json, proposed_by_session_id,
                     proposed_at ON topology_variants
                 BEGIN
                     SELECT RAISE(ABORT, 'a topology variant definition is immutable');
                 END;
                 CREATE TRIGGER IF NOT EXISTS topology_variants_transition
                 BEFORE UPDATE OF state ON topology_variants
                 WHEN NOT (OLD.state = NEW.state
                           OR (OLD.state = 'proposed' AND NEW.state IN ('approved','rejected'))
                           OR (OLD.state = 'approved' AND NEW.state = 'revoked'))
                 BEGIN
                     SELECT RAISE(ABORT, 'illegal topology variant state transition');
                 END;
                 CREATE TRIGGER IF NOT EXISTS topology_variants_terminal
                 BEFORE UPDATE ON topology_variants
                 WHEN OLD.state IN ('rejected','revoked')
                 BEGIN
                     SELECT RAISE(ABORT, 'a rejected or revoked topology variant is terminal');
                 END;

                 CREATE TABLE IF NOT EXISTS topology_experiments (
                     id TEXT PRIMARY KEY NOT NULL
                       CHECK(length(id) = 36 AND id = lower(id)),
                     project_id TEXT NOT NULL
                       CHECK(length(project_id) = 36 AND project_id = lower(project_id)),
                     name TEXT NOT NULL CHECK(length(CAST(name AS BLOB)) BETWEEN 1 AND 80),
                     kind TEXT NOT NULL CHECK(kind IN ('aa','ab','holdout')),
                     parent_starter TEXT NOT NULL CHECK(length(parent_starter) > 0),
                     issue_class TEXT NOT NULL CHECK(issue_class IN ('interface','ordinary')),
                     seed TEXT NOT NULL CHECK(length(CAST(seed AS BLOB)) BETWEEN 8 AND 128),
                     policy TEXT NOT NULL CHECK(policy IN ('fixed')),
                     arms_json TEXT NOT NULL
                       CHECK(json_valid(arms_json) AND json_type(arms_json) = 'array'),
                     max_share_bp INTEGER NOT NULL CHECK(max_share_bp BETWEEN 0 AND 3000),
                     min_per_arm INTEGER NOT NULL CHECK(min_per_arm BETWEEN 1 AND 200),
                     max_per_arm INTEGER NOT NULL CHECK(max_per_arm BETWEEN 1 AND 200),
                     arm_state_json TEXT NOT NULL
                       CHECK(json_valid(arm_state_json) AND json_type(arm_state_json) = 'object'),
                     state TEXT NOT NULL
                       CHECK(state IN ('draft','running','paused','stopped','concluded')),
                     config_digest TEXT NOT NULL CHECK(config_digest GLOB 'sha256:*'),
                     created_by_kind TEXT NOT NULL
                       CHECK(created_by_kind IN ('operator','manager')),
                     created_by_session_id TEXT,
                     created_at TEXT NOT NULL,
                     started_at TEXT,
                     ended_at TEXT,
                     decision_json TEXT
                       CHECK(decision_json IS NULL OR json_valid(decision_json)),
                     row_version INTEGER NOT NULL DEFAULT 1 CHECK(row_version >= 1),
                     CHECK(min_per_arm <= max_per_arm)
                 );
                 CREATE UNIQUE INDEX IF NOT EXISTS topology_experiments_one_live
                     ON topology_experiments(project_id, parent_starter, issue_class)
                     WHERE state IN ('running','paused');
                 CREATE TRIGGER IF NOT EXISTS topology_experiments_no_delete
                 BEFORE DELETE ON topology_experiments
                 BEGIN
                     SELECT RAISE(ABORT, 'topology_experiments rows are never deleted');
                 END;
                 CREATE TRIGGER IF NOT EXISTS topology_experiments_frozen
                 BEFORE UPDATE OF id, project_id, name, kind, parent_starter, issue_class, seed,
                     policy, arms_json, max_share_bp, min_per_arm, max_per_arm, config_digest,
                     created_by_kind, created_by_session_id, created_at ON topology_experiments
                 WHEN OLD.state <> 'draft'
                 BEGIN
                     SELECT RAISE(ABORT, 'an experiment configuration is frozen once it starts');
                 END;

                 CREATE INDEX IF NOT EXISTS topology_executions_experiment
                     ON topology_executions(
                         json_extract(input_json, '$._rsi_experiment.experiment_id'))
                     WHERE json_extract(input_json, '$._rsi_experiment.experiment_id')
                           IS NOT NULL;",
            )?;
            tx.pragma_update(None, "user_version", 209)?;
            tx.commit()?;
        }
        Ok(())
    }
}
