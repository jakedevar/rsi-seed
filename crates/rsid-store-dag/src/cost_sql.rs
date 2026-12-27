//! The ids-CTE cost-increment SQL the moved `bench` and `global_dashboard` modules embed (#7358).
//!
//! This is a deliberate copy of `rsid_store::cost_increment_for_ids_sql!`, not a re-export:
//! the protected-DML audit (`exactly_one_production_writer_of_gate_closing_and_effect_permits`)
//! scans one crate's sources at a time and resolves a macro only at a definition inside that
//! crate, so a cross-crate macro path is opaque dynamic SQL at an execution sink. A local
//! definition keeps both statements statically provable; `copy_matches_rsid_store` fails when
//! the two texts drift.

macro_rules! cost_increment_for_ids_sql {
    () => {
        "SELECT m.id AS invocation_id, m.session_id AS session_id,
        m.admission_status AS admission_status,
        CASE WHEN m.estimated_cost_usd IS NULL THEN NULL
             WHEN l.prev_cost IS NULL OR m.estimated_cost_usd < l.prev_cost THEN m.estimated_cost_usd
             ELSE m.estimated_cost_usd - l.prev_cost END AS cost_increment_usd, m.provider AS provider, m.model AS model
     FROM model_invocations m
     LEFT JOIN (
        SELECT id, LAG(estimated_cost_usd) OVER (
                   PARTITION BY session_id ORDER BY created_at, id) AS prev_cost
        FROM model_invocations
        WHERE admission_status = 'admitted' AND session_id IN (SELECT id FROM ids)
          AND estimated_cost_usd IS NOT NULL
          AND +purpose IN ('session.launch.fresh', 'session.continue.resume', 'session.rotate.child')
          AND lower(provider) IS NOT 'harness'
          AND (lower(provider) IS NOT 'claude' OR created_at < '2026-11-06T19:20')
     ) l ON l.id = m.id
     WHERE m.session_id IN (SELECT id FROM ids)"
    };
}
pub(crate) use cost_increment_for_ids_sql;

#[cfg(test)]
mod tests {
    #[test]
    fn copy_matches_rsid_store() {
        assert_eq!(
            super::cost_increment_for_ids_sql!(),
            rsid_store::cost_increment_for_ids_sql!()
        );
    }
}
