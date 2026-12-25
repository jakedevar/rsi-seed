use crate::error::Result;
use crate::store::Store;
use chrono::{DateTime, Utc};
use rsi_common::decision::{DUPLICATE_ISSUE_KIND as KIND, DuplicatePolicy as Policy};
use rsi_common::decision_report::{
    DecisionQuery, DecisionRecord, DecisionReportRequestV1, DecisionReportResultV1,
    DecisionReportV1, DecisionRow, REPORT_MAX_ROWS, act_gate,
};
use rsid_store_dag::prelude::DecisionLogStore;

/// # Errors
/// The decision log cannot be read.
pub fn logged(
    store: &Store,
    since: Option<DateTime<Utc>>,
    until: Option<DateTime<Utc>>,
    limit: u32,
    with_state: bool,
) -> Result<Vec<DecisionRow>> {
    store.refresh_decision_outcomes(KIND)?;
    store.decision_rows(&DecisionQuery {
        kind: KIND,
        since,
        until,
        limit,
        answered_only: false,
        with_state,
    })
}

/// # Errors
/// The decision log cannot be read.
pub fn gate(store: &Store, policy: &Policy) -> Result<std::result::Result<(), &'static str>> {
    store.refresh_decision_outcomes(KIND)?;
    let records: Vec<DecisionRecord> = store
        .decision_rows(&DecisionQuery {
            kind: KIND,
            since: None,
            until: None,
            limit: REPORT_MAX_ROWS,
            answered_only: true,
            with_state: false,
        })?
        .into_iter()
        .map(|row| row.record)
        .collect();
    Ok(act_gate(&records, policy))
}

/// # Errors
/// The decision log cannot be read.
pub fn report(
    store: &Store,
    policy: &Policy,
    request: &DecisionReportRequestV1,
) -> Result<DecisionReportResultV1> {
    let records: Vec<DecisionRecord> =
        logged(store, request.since, request.until, REPORT_MAX_ROWS, false)?
            .into_iter()
            .map(|row| row.record)
            .collect();
    Ok(DecisionReportResultV1::new(
        DecisionReportV1::build("logged", &records, request.split_at),
        None,
        gate(store, policy)?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_log_reports_no_decisions_and_no_act_threshold() {
        let store = Store::open_in_memory().unwrap();
        let request = DecisionReportRequestV1::default();
        let result = report(&store, &Policy::default(), &request).unwrap();
        assert_eq!(result.report.decisions, 0);
        assert_eq!(result.act_gate, "no_act_threshold");
        assert!(logged(&store, None, None, 10, true).unwrap().is_empty());
    }
}
