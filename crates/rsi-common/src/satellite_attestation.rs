//! Laptop #1051 (hub #7165 follow-up): the satellite daemon's receipt attestation.
//!
//! - **Producer (the satellite daemon, never the agent).** When the manager queues
//!   an `ENQUEUE` report, the satellite daemon reads its own `scoped_test` job rows
//!   and, only when the newest job at the enqueued commit is a green run of the
//!   rolling tool, attaches a [`SatelliteReceiptAttestationV1`] built from that job
//!   row ([`attestation_from_verdict`]). No field comes from the report text.
//! - **Verifier (the hub daemon).** [`verify_attestation`] is pure. The hub runs it
//!   once, when it records the pulled report, against the peer's operator-pinned
//!   installation id and the commit the report names ([`AttestationVerdictV1`]).
//!
//! # Version skew
//!
//! The hub pulls reports and the report types refuse unknown fields, so a
//! satellite that sent the field to an older hub would stall every report of that
//! peer. The satellite therefore advertises `report_attestation` in its identity,
//! the hub sets `accept_attestation` on its fetch only for such a satellite, and
//! the satellite sends the field only when asked. A field that does not parse is
//! read as absent ([`lenient_attestation`]), never as an error.

use crate::agent_jobs::ScopedToolSource;
use crate::agent_landing_candidate::AgentCheckLandingCandidateResultV1;
use crate::types::SessionProvider;
use serde::{Deserialize, Deserializer, Serialize};
use uuid::Uuid;

/// The only attestation wire version this build writes and accepts.
pub const ATTESTATION_VERSION: u16 = 1;
/// The longest tool revision or build id an attestation may carry.
pub const ATTESTATION_TEXT_MAX_BYTES: usize = 64;

/// Reject codes of [`verify_attestation`]: stable snake_case classes recorded on
/// the hub's intake row and logged. None of them changes the entry's own reason
/// code, which stays `satellite_unattested`.
pub const ATTESTATION_VERSION_UNSUPPORTED: &str = "attestation_version_unsupported";
pub const ATTESTATION_INSTALLATION_MISMATCH: &str = "attestation_installation_mismatch";
pub const ATTESTATION_JOB_INVALID: &str = "attestation_job_invalid";
pub const ATTESTATION_HEAD_MISMATCH: &str = "attestation_head_mismatch";
pub const ATTESTATION_NOT_OK: &str = "attestation_not_ok";
pub const ATTESTATION_EXIT_NONZERO: &str = "attestation_exit_nonzero";
pub const ATTESTATION_NEW_FAILURES: &str = "attestation_new_failures";
pub const ATTESTATION_TOOL_UNTRUSTED: &str = "attestation_tool_untrusted";
pub const ATTESTATION_MALFORMED: &str = "attestation_malformed";

/// The kind of job the satellite verified the source with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttestedJobKindV1 {
    ScopedTest,
}

/// The daemon-observed identity of the tool the job ran (never `receipt.tool`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttestedToolV1 {
    pub source: ScopedToolSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rev: Option<String>,
}

// #9268: the session that produced the attested commit, from the satellite's own store (never the job owner, never report text).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttestedAuthorV1 {
    #[serde(default)]
    pub session_id: Uuid,
    pub provider: SessionProvider,
    #[serde(default)]
    pub model: String,
}

impl AttestedAuthorV1 {
    #[must_use]
    pub fn is_well_formed(&self) -> bool {
        !self.session_id.is_nil()
            && !self.model.trim().is_empty()
            && self.model.len() <= ATTESTATION_TEXT_MAX_BYTES
    }
}

// #9268: an author that does not parse (a provider this build does not know) reads as absent, so the attestation around it stands.
fn lenient_author<'de, D>(deserializer: D) -> Result<Option<AttestedAuthorV1>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(value).ok())
}

/// What the satellite daemon says about the source's verification, written from
/// its own job record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SatelliteReceiptAttestationV1 {
    pub version: u16,
    /// The attesting satellite's own installation id. The hub compares it with
    /// the pin the operator recorded for the authenticated link; it never takes
    /// the link's identity from this field.
    pub installation_id: Uuid,
    pub job_id: Uuid,
    pub kind: AttestedJobKindV1,
    /// The commit the job's receipt verified (40 lowercase hex).
    pub receipt_head: String,
    pub ok: bool,
    pub exit_code: Option<i32>,
    /// How many new (non-baseline) failures the receipt names; 0 when none.
    pub new_failures: u32,
    pub tool: AttestedToolV1,
    /// The satellite daemon's build (`SEED_BUILD_SHA`); provenance only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_sha: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "lenient_author"
    )]
    pub author: Option<AttestedAuthorV1>,
}

impl SatelliteReceiptAttestationV1 {
    /// The attestation of a green run of the rolling tool (exit 0, no new
    /// failures) of job `job_id` on the satellite installation `installation_id`,
    /// whose receipt verified `receipt_head`: what [`attestation_from_verdict`]
    /// writes for such a run, for fixtures that need an acceptable one.
    #[must_use]
    pub fn green_rolling(installation_id: Uuid, job_id: Uuid, receipt_head: &str) -> Self {
        Self {
            version: ATTESTATION_VERSION,
            installation_id,
            job_id,
            kind: AttestedJobKindV1::ScopedTest,
            receipt_head: receipt_head.to_owned(),
            ok: true,
            exit_code: Some(0),
            new_failures: 0,
            tool: AttestedToolV1 {
                source: ScopedToolSource::Rolling,
                rev: None,
            },
            build_sha: None,
            author: None,
        }
    }
}

/// Deserialize an attestation field leniently: a value that is not exactly a
/// [`SatelliteReceiptAttestationV1`] (a mangled field, a future version's shape,
/// an unknown tool source) is `None`, so a malformed attestation never fails a
/// report pull or the report it rode on. Use with `#[serde(default,
/// deserialize_with = ...)]`.
///
/// # Errors
/// Only the input's own syntax errors.
pub fn lenient_attestation<'de, D>(
    deserializer: D,
) -> Result<Option<SatelliteReceiptAttestationV1>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(value).ok())
}

/// The attestation a hub accepted, as recorded. `installation_id` is the peer's
/// pin the claim matched.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcceptedAttestationV1 {
    pub installation_id: Uuid,
    pub job_id: Uuid,
    pub receipt_head: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_rev: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_sha: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "lenient_author"
    )]
    pub author: Option<AttestedAuthorV1>,
}

/// The hub's verdict on one report's attestation, stored on the intake row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "verdict", rename_all = "snake_case")]
pub enum AttestationVerdictV1 {
    Accepted(AcceptedAttestationV1),
    Rejected { reason: String },
}

impl AttestationVerdictV1 {
    /// The verdict for a report that carried `attestation`, for the commit the
    /// report named and the peer's recorded pin.
    #[must_use]
    pub fn judge(
        attestation: &SatelliteReceiptAttestationV1,
        peer_pin: Uuid,
        source_commit: &str,
    ) -> Self {
        match verify_attestation(attestation, peer_pin, source_commit) {
            Ok(accepted) => Self::Accepted(accepted),
            Err(reason) => Self::Rejected {
                reason: reason.to_owned(),
            },
        }
    }

    /// The accepted attestation, if this verdict accepted one.
    #[must_use]
    pub fn accepted(&self) -> Option<&AcceptedAttestationV1> {
        match self {
            Self::Accepted(accepted) => Some(accepted),
            Self::Rejected { .. } => None,
        }
    }

    /// The verdict the hub records for a pulled `ENQUEUE` report: `None` when the
    /// report carried no attestation or named no commit (it is not an `ENQUEUE`
    /// claim), else [`Self::judge`] against the peer's pin and the claimed commit.
    #[must_use]
    pub fn for_report(
        attestation: Option<&SatelliteReceiptAttestationV1>,
        peer_pin: Uuid,
        claimed_commit: Option<&str>,
    ) -> Option<Self> {
        Some(Self::judge(attestation?, peer_pin, claimed_commit?))
    }
}

/// The accepted evidence a queue entry is bound to: the hub's peer (the link
/// whose `ENQUEUE` created the entry) and the satellite's job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AttestedReceipt {
    pub peer_id: Uuid,
    pub job_id: Uuid,
}

/// The key of the hub's verdict inside an intake row's outcome JSON.
pub const INTAKE_ATTESTATION_KEY: &str = "attestation";

/// The outcome an intake row is first recorded with (`received`): the expedite
/// option the report asked for and the hub's verdict on its attestation. `None`
/// when there is neither, so a plain report stores no outcome.
#[must_use]
pub fn received_outcome(
    expedite: Option<serde_json::Value>,
    verdict: Option<&AttestationVerdictV1>,
) -> Option<String> {
    received_outcome_with_issue_tag(expedite, verdict, None)
}

/// The key of the Issue numbers the hub dropped from an ENQUEUE report inside an
/// intake row's outcome JSON (#1058; `IssueTagDropsV1`). Like the attestation
/// verdict it outlives every transition, so the reply and the digest notice of
/// a later state still name the drop.
pub const INTAKE_ISSUE_TAG_KEY: &str = "issue_tag";

// #8619: the hub topology land attempt an intake row was fed from; only the hub writes it, and every transition keeps it.
pub const INTAKE_TOPOLOGY_KEY: &str = "topology";

#[must_use]
pub fn intake_topology(outcome: Option<&serde_json::Value>) -> Option<&serde_json::Value> {
    outcome?
        .get(INTAKE_TOPOLOGY_KEY)
        .filter(|value| value.is_object())
}

/// [`received_outcome`] plus the Issue numbers the hub dropped when it took the
/// report in (`issue_tag`: `None` when every claimed number was kept).
#[must_use]
pub fn received_outcome_with_issue_tag(
    expedite: Option<serde_json::Value>,
    verdict: Option<&AttestationVerdictV1>,
    issue_tag: Option<serde_json::Value>,
) -> Option<String> {
    let mut outcome = serde_json::Map::new();
    if let Some(expedite) = expedite {
        outcome.insert("expedite".into(), expedite);
    }
    if let Some(verdict) = verdict.and_then(|verdict| serde_json::to_value(verdict).ok()) {
        outcome.insert(INTAKE_ATTESTATION_KEY.into(), verdict);
    }
    if let Some(issue_tag) = issue_tag {
        outcome.insert(INTAKE_ISSUE_TAG_KEY.into(), issue_tag);
    }
    (!outcome.is_empty()).then(|| serde_json::Value::Object(outcome).to_string())
}

/// The verdict recorded in an intake row's `outcome` (`None` when the report
/// carried no attestation, or the recorded value does not parse: never read as
/// accepted).
#[must_use]
pub fn recorded_verdict(outcome: Option<&serde_json::Value>) -> Option<AttestationVerdictV1> {
    serde_json::from_value(outcome?.get(INTAKE_ATTESTATION_KEY)?.clone()).ok()
}

/// `outcome` (the decision that replaces a row's received-state outcome) with the
/// verdict and the dropped Issue numbers (#1058) `recorded` on the row carried
/// into it, so the evidence outlives the decision. `outcome` itself when the row
/// recorded neither.
#[must_use]
pub fn carry_verdict(
    recorded: Option<&serde_json::Value>,
    outcome: Option<&serde_json::Value>,
) -> Option<serde_json::Value> {
    let kept: Vec<(&str, &serde_json::Value)> = [
        INTAKE_ATTESTATION_KEY,
        INTAKE_ISSUE_TAG_KEY,
        INTAKE_TOPOLOGY_KEY,
    ]
    .into_iter()
    .filter_map(|key| Some((key, recorded?.get(key)?)))
    .collect();
    if kept.is_empty() {
        return outcome.cloned();
    }
    let mut carried = match outcome {
        Some(serde_json::Value::Object(object)) => object.clone(),
        _ => serde_json::Map::new(),
    };
    for (key, value) in kept {
        carried.insert(key.into(), value.clone());
    }
    Some(serde_json::Value::Object(carried))
}

/// The first accepted attestation for `commit` among `rows` (the recorded
/// verdict JSON of each intake, newest first, with the hub's peer id) that is
/// still live: its receipt head is `commit` and `pin_of` says the peer's current
/// pin is the installation that attested (a peer re-paired or removed since the
/// report was recorded reads as unattested).
///
/// # Errors
/// The first error `pin_of` returns.
pub fn first_live_acceptance<E>(
    rows: &[(String, String)],
    commit: &str,
    mut pin_of: impl FnMut(Uuid) -> Result<Option<Uuid>, E>,
) -> Result<Option<AcceptedAttestationV1>, E> {
    for (peer, text) in rows {
        let (Ok(peer_id), Ok(verdict)) = (
            Uuid::parse_str(peer),
            serde_json::from_str::<AttestationVerdictV1>(text),
        ) else {
            continue;
        };
        let Some(accepted) = verdict.accepted() else {
            continue;
        };
        if accepted.receipt_head == commit && pin_of(peer_id)? == Some(accepted.installation_id) {
            return Ok(Some(accepted.clone()));
        }
    }
    Ok(None)
}

// #8712: the key of the hub's verdict on a pulled RESULT report inside that report's notice state.
pub const RESULT_ATTESTATION_KEY: &str = "result_attestation";

// #8712: the hub's verdict on a RESULT report's attestation, kept by (peer, source_commit, job id) on the report's notice row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResultAttestationRecordV1 {
    pub source_commit: String,
    pub job_id: Uuid,
    pub verdict: AttestationVerdictV1,
}

impl ResultAttestationRecordV1 {
    // #8712: None for a report with no attestation or whose text names no RESULT commit; else the verdict against the peer's pin and that commit.
    #[must_use]
    pub fn for_report(
        attestation: Option<&SatelliteReceiptAttestationV1>,
        peer_pin: Uuid,
        text: &str,
    ) -> Option<Self> {
        let attestation = attestation?;
        let source_commit = crate::satellite_intake::result_report_commit(text)?;
        Some(Self {
            source_commit: source_commit.to_owned(),
            job_id: attestation.job_id,
            verdict: AttestationVerdictV1::judge(attestation, peer_pin, source_commit),
        })
    }
}

// #8712: which part of an attestation lookup was missing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttestationMissV1 {
    NoAttestation,
    Rejected(String),
    JobDiffers,
    PinChanged,
}

impl AttestationMissV1 {
    #[must_use]
    pub fn detail(&self) -> String {
        match self {
            Self::NoAttestation => {
                "no attestation recorded for this commit from any peer".to_owned()
            }
            Self::Rejected(reason) => {
                format!("an attestation for this commit was rejected ({reason})")
            }
            Self::JobDiffers => {
                "the attested job for this commit differs from the job_id you named".to_owned()
            }
            Self::PinChanged => {
                "the attestation for this commit no longer matches its peer's pinned installation"
                    .to_owned()
            }
        }
    }
}

// #8712: like `first_live_acceptance` over accepted and rejected verdicts, but when `job_text` (a job id or its 8+ hex prefix) is named only an attestation of that job counts; a miss says which part was missing.
///
/// # Errors
/// The first error `pin_of` returns.
pub fn select_attestation<E>(
    rows: &[(String, String)],
    commit: &str,
    job_text: Option<&str>,
    pin_of: impl FnMut(Uuid) -> Result<Option<Uuid>, E>,
) -> Result<Result<AcceptedAttestationV1, AttestationMissV1>, E> {
    Ok(select_attesting_peer(rows, commit, job_text, pin_of)?.map(|(_, accepted)| accepted))
}

// #8712: as select_attestation, keeping the peer whose link delivered the accepted attestation.
#[allow(clippy::missing_errors_doc)]
pub fn select_attesting_peer<E>(
    rows: &[(String, String)],
    commit: &str,
    job_text: Option<&str>,
    mut pin_of: impl FnMut(Uuid) -> Result<Option<Uuid>, E>,
) -> Result<Result<(Uuid, AcceptedAttestationV1), AttestationMissV1>, E> {
    let wanted =
        job_text.map(|text| crate::agent_landing_candidate::job_id_hex(text).to_ascii_lowercase());
    let mut rejected: Option<String> = None;
    let mut differs = false;
    let mut stale = false;
    for (peer, text) in rows {
        let (Ok(peer_id), Ok(verdict)) = (
            Uuid::parse_str(peer),
            serde_json::from_str::<AttestationVerdictV1>(text),
        ) else {
            continue;
        };
        let accepted = match &verdict {
            AttestationVerdictV1::Rejected { reason } => {
                rejected.get_or_insert_with(|| reason.clone());
                continue;
            }
            AttestationVerdictV1::Accepted(accepted) => accepted,
        };
        if accepted.receipt_head != commit {
            continue;
        }
        if pin_of(peer_id)? != Some(accepted.installation_id) {
            stale = true;
            continue;
        }
        let job_matches = wanted
            .as_deref()
            .is_none_or(|wanted| accepted.job_id.simple().to_string().starts_with(wanted));
        if job_matches {
            return Ok(Ok((peer_id, accepted.clone())));
        }
        differs = true;
    }
    Ok(Err(if differs {
        AttestationMissV1::JobDiffers
    } else if let Some(reason) = rejected {
        AttestationMissV1::Rejected(reason)
    } else if stale {
        AttestationMissV1::PinChanged
    } else {
        AttestationMissV1::NoAttestation
    }))
}

/// Accept `attestation` only when every condition the hub PM set holds:
/// version 1, a scoped_test job, `installation_id` equal to the peer's pin, a
/// real job, `receipt_head == source_commit`, `ok`, exit 0, no new failures and
/// the rolling tool (never a candidate, sandbox, harness or installed copy).
/// The first failed condition names the reject code.
///
/// # Errors
/// The stable `attestation_*` reject code of the first condition that failed.
pub fn verify_attestation(
    attestation: &SatelliteReceiptAttestationV1,
    peer_pin: Uuid,
    source_commit: &str,
) -> Result<AcceptedAttestationV1, &'static str> {
    if attestation.version != ATTESTATION_VERSION {
        return Err(ATTESTATION_VERSION_UNSUPPORTED);
    }
    if peer_pin.is_nil() || attestation.installation_id != peer_pin {
        return Err(ATTESTATION_INSTALLATION_MISMATCH);
    }
    if attestation.job_id.is_nil() {
        return Err(ATTESTATION_JOB_INVALID);
    }
    if !is_commit(source_commit) || attestation.receipt_head != source_commit {
        return Err(ATTESTATION_HEAD_MISMATCH);
    }
    if !attestation.ok {
        return Err(ATTESTATION_NOT_OK);
    }
    if attestation.exit_code != Some(0) {
        return Err(ATTESTATION_EXIT_NONZERO);
    }
    if attestation.new_failures != 0 {
        return Err(ATTESTATION_NEW_FAILURES);
    }
    if attestation.tool.source != ScopedToolSource::Rolling {
        return Err(ATTESTATION_TOOL_UNTRUSTED);
    }
    if !bounded(attestation.tool.rev.as_deref()) || !bounded(attestation.build_sha.as_deref()) {
        return Err(ATTESTATION_MALFORMED);
    }
    Ok(AcceptedAttestationV1 {
        installation_id: peer_pin,
        job_id: attestation.job_id,
        receipt_head: attestation.receipt_head.clone(),
        tool_rev: attestation.tool.rev.clone(),
        build_sha: attestation.build_sha.clone(),
        // #9268: a blank model or nil session is kept so the hub names the missing field; only an oversize model is dropped.
        author: attestation
            .author
            .clone()
            .filter(|author| author.model.len() <= ATTESTATION_TEXT_MAX_BYTES),
    })
}

/// Build the attestation for a source from the daemon's own verdict on its jobs
/// (`assess_session_jobs`): only a green run of the rolling tool whose receipt
/// head is the checked commit is attested. Every field comes from the verdict,
/// which the daemon derived from its job rows; `None` for anything else, so the
/// report goes unattested.
#[must_use]
pub fn attestation_from_verdict(
    verdict: &AgentCheckLandingCandidateResultV1,
    installation_id: Uuid,
    build_sha: Option<&str>,
    author: Option<AttestedAuthorV1>,
) -> Option<SatelliteReceiptAttestationV1> {
    if !verdict.ok
        || !verdict.head_matches
        || verdict.new_failures_total != 0
        || verdict.exit_code != Some(0)
    {
        return None;
    }
    let job_id = verdict.job_id?;
    let receipt_head = verdict.receipt_head.clone()?;
    if receipt_head != verdict.source_commit {
        return None;
    }
    let tool = verdict.scoped_tool.as_ref()?;
    if tool.source != ScopedToolSource::Rolling {
        return None;
    }
    Some(SatelliteReceiptAttestationV1 {
        version: ATTESTATION_VERSION,
        installation_id,
        job_id,
        kind: AttestedJobKindV1::ScopedTest,
        receipt_head,
        ok: true,
        exit_code: verdict.exit_code,
        new_failures: verdict.new_failures_total,
        tool: AttestedToolV1 {
            source: tool.source.clone(),
            rev: tool
                .rev
                .clone()
                .filter(|rev| rev.len() <= ATTESTATION_TEXT_MAX_BYTES),
        },
        build_sha: build_sha
            .filter(|sha| !sha.is_empty() && sha.len() <= ATTESTATION_TEXT_MAX_BYTES)
            .map(str::to_owned),
        author: author.filter(AttestedAuthorV1::is_well_formed),
    })
}

pub(crate) fn is_commit(value: &str) -> bool {
    value.len() == 40
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn bounded(value: Option<&str>) -> bool {
    value.is_none_or(|text| {
        text.len() <= ATTESTATION_TEXT_MAX_BYTES && text.bytes().all(|byte| byte.is_ascii_graphic())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const HEAD: &str = "0123456789abcdef0123456789abcdef01234567";
    const OTHER: &str = "fedcba9876543210fedcba9876543210fedcba98";

    fn pin() -> Uuid {
        Uuid::from_u128(0xaaaa)
    }

    fn good() -> SatelliteReceiptAttestationV1 {
        SatelliteReceiptAttestationV1 {
            version: ATTESTATION_VERSION,
            installation_id: pin(),
            job_id: Uuid::from_u128(0xb0b),
            kind: AttestedJobKindV1::ScopedTest,
            receipt_head: HEAD.into(),
            ok: true,
            exit_code: Some(0),
            new_failures: 0,
            tool: AttestedToolV1 {
                source: ScopedToolSource::Rolling,
                rev: Some(OTHER.into()),
            },
            build_sha: Some(OTHER.into()),
            author: None,
        }
    }

    /// Laptop #1051 (c): one case per acceptance condition; only the exact match
    /// is accepted, and each failure names its own stable code.
    #[test]
    fn only_an_exact_match_of_every_condition_is_accepted_1051() {
        let accepted = verify_attestation(&good(), pin(), HEAD).unwrap();
        assert_eq!(accepted.installation_id, pin());
        assert_eq!(accepted.job_id, Uuid::from_u128(0xb0b));
        assert_eq!(accepted.receipt_head, HEAD);

        type Mutation = fn(&mut SatelliteReceiptAttestationV1);
        let cases: [(&str, Mutation, &str); 12] = [
            (
                "version 2",
                |a| a.version = 2,
                ATTESTATION_VERSION_UNSUPPORTED,
            ),
            (
                "another installation",
                |a| a.installation_id = Uuid::from_u128(0xbbbb),
                ATTESTATION_INSTALLATION_MISMATCH,
            ),
            (
                "nil job",
                |a| a.job_id = Uuid::nil(),
                ATTESTATION_JOB_INVALID,
            ),
            (
                "another head",
                |a| a.receipt_head = OTHER.into(),
                ATTESTATION_HEAD_MISMATCH,
            ),
            ("not ok", |a| a.ok = false, ATTESTATION_NOT_OK),
            (
                "exit 1",
                |a| a.exit_code = Some(1),
                ATTESTATION_EXIT_NONZERO,
            ),
            ("no exit", |a| a.exit_code = None, ATTESTATION_EXIT_NONZERO),
            (
                "new failures",
                |a| a.new_failures = 1,
                ATTESTATION_NEW_FAILURES,
            ),
            (
                "candidate tool",
                |a| a.tool.source = ScopedToolSource::Candidate,
                ATTESTATION_TOOL_UNTRUSTED,
            ),
            (
                "harness tool",
                |a| a.tool.source = ScopedToolSource::Harness,
                ATTESTATION_TOOL_UNTRUSTED,
            ),
            (
                "installed tool",
                |a| a.tool.source = ScopedToolSource::Installed,
                ATTESTATION_TOOL_UNTRUSTED,
            ),
            (
                "oversize build id",
                |a| a.build_sha = Some("x".repeat(ATTESTATION_TEXT_MAX_BYTES + 1)),
                ATTESTATION_MALFORMED,
            ),
        ];
        for (name, mutate, code) in cases {
            let mut attestation = good();
            mutate(&mut attestation);
            assert_eq!(
                verify_attestation(&attestation, pin(), HEAD),
                Err(code),
                "{name}"
            );
        }
        // The enqueued commit, not the attestation, decides the head: an
        // attestation for HEAD never applies to a report naming OTHER.
        assert_eq!(
            verify_attestation(&good(), pin(), OTHER),
            Err(ATTESTATION_HEAD_MISMATCH)
        );
        // A nil pin (no operator pin) accepts nothing.
        assert_eq!(
            verify_attestation(&good(), Uuid::nil(), HEAD),
            Err(ATTESTATION_INSTALLATION_MISMATCH)
        );
    }

    /// Laptop #1051 (d): the field is read leniently. Absent, null and mangled
    /// values are `None` and never fail the report that carried them.
    #[test]
    fn a_missing_or_mangled_attestation_reads_as_absent_1051() {
        #[derive(Deserialize)]
        struct Carrier {
            #[serde(default, deserialize_with = "lenient_attestation")]
            attestation: Option<SatelliteReceiptAttestationV1>,
        }
        let read = |value: serde_json::Value| -> Option<SatelliteReceiptAttestationV1> {
            serde_json::from_value::<Carrier>(value)
                .unwrap()
                .attestation
        };
        let full = serde_json::to_value(good()).unwrap();
        assert_eq!(read(json!({"attestation": full})), Some(good()));
        assert_eq!(read(json!({})), None);
        assert_eq!(read(json!({"attestation": null})), None);
        assert_eq!(read(json!({"attestation": "ok"})), None);
        let mut mangled = full.clone();
        mangled["ok"] = json!("yes");
        assert_eq!(read(json!({"attestation": mangled})), None);
        let mut unknown_tool = full.clone();
        unknown_tool["tool"]["source"] = json!("moon");
        assert_eq!(read(json!({"attestation": unknown_tool})), None);
        let mut future = full;
        future["extra"] = json!(1);
        assert_eq!(
            read(json!({"attestation": future})),
            None,
            "a shape this build does not know is unattested, never an error"
        );
    }

    #[test]
    fn the_verdict_round_trips_and_names_the_reason_1051() {
        let accepted = AttestationVerdictV1::judge(&good(), pin(), HEAD);
        assert!(accepted.accepted().is_some());
        let stored = serde_json::to_value(&accepted).unwrap();
        assert_eq!(stored["verdict"], "accepted");
        assert_eq!(
            serde_json::from_value::<AttestationVerdictV1>(stored).unwrap(),
            accepted
        );
        let rejected = AttestationVerdictV1::judge(&good(), pin(), OTHER);
        assert_eq!(rejected.accepted(), None);
        assert_eq!(
            serde_json::to_value(&rejected).unwrap(),
            json!({"verdict": "rejected", "reason": ATTESTATION_HEAD_MISMATCH})
        );
        // The hub's per-report verdict: none without an attestation or a claimed
        // commit (not an ENQUEUE claim), else the same judgement.
        let for_report = |att: Option<&SatelliteReceiptAttestationV1>, commit: Option<&str>| {
            AttestationVerdictV1::for_report(att, pin(), commit)
        };
        assert_eq!(for_report(None, Some(HEAD)), None);
        assert_eq!(for_report(Some(&good()), None), None);
        assert_eq!(for_report(Some(&good()), Some(HEAD)), Some(accepted));
        assert_eq!(for_report(Some(&good()), Some(OTHER)), Some(rejected));
    }

    fn verdict(
        mutate: impl FnOnce(&mut AgentCheckLandingCandidateResultV1),
    ) -> Option<SatelliteReceiptAttestationV1> {
        let mut result = AgentCheckLandingCandidateResultV1::no_job(HEAD, None);
        result.ok = true;
        result.refusal = None;
        result.head_matches = true;
        result.job_id = Some(Uuid::from_u128(0xb0b));
        result.exit_code = Some(0);
        result.receipt_head = Some(HEAD.into());
        result.scoped_tool = Some(crate::agent_jobs::ScopedToolProvenanceV1 {
            source: ScopedToolSource::Rolling,
            path: "/daemon/tool".into(),
            rev: Some(OTHER.into()),
            files: Vec::new(),
            behind_rolling: None,
        });
        mutate(&mut result);
        attestation_from_verdict(&result, pin(), Some(OTHER), None)
    }

    /// Laptop #1051 (a): the producer builds from the daemon's own verdict and
    /// only for a green rolling-tool run at the exact commit.
    #[test]
    fn the_producer_attests_only_a_green_rolling_tool_run_at_the_commit_1051() {
        let attested = verdict(|_| {}).expect("a green rolling-tool run is attested");
        assert_eq!(attested, good());
        assert_eq!(verdict(|r| r.ok = false), None);
        assert_eq!(verdict(|r| r.head_matches = false), None);
        assert_eq!(verdict(|r| r.new_failures_total = 1), None);
        assert_eq!(verdict(|r| r.exit_code = Some(1)), None);
        assert_eq!(verdict(|r| r.exit_code = None), None);
        assert_eq!(verdict(|r| r.job_id = None), None);
        assert_eq!(verdict(|r| r.receipt_head = Some(OTHER.into())), None);
        assert_eq!(verdict(|r| r.scoped_tool = None), None);
        for source in [
            ScopedToolSource::Candidate,
            ScopedToolSource::Sandbox,
            ScopedToolSource::Harness,
            ScopedToolSource::Installed,
        ] {
            assert_eq!(
                verdict(|r| r.scoped_tool.as_mut().unwrap().source = source),
                None
            );
        }
    }

    /// Laptop #1051: the shared fixture constructor is what the hub accepts.
    #[test]
    fn the_green_rolling_fixture_is_accepted_for_its_head_only_1051() {
        let fixture = SatelliteReceiptAttestationV1::green_rolling(pin(), Uuid::from_u128(1), HEAD);
        assert!(verify_attestation(&fixture, pin(), HEAD).is_ok());
        assert_eq!(
            verify_attestation(&fixture, pin(), OTHER),
            Err(ATTESTATION_HEAD_MISMATCH)
        );
    }

    #[test]
    fn a_well_formed_author_is_accepted_and_a_malformed_one_reads_as_absent_9268() {
        let author = AttestedAuthorV1 {
            session_id: Uuid::from_u128(7),
            provider: SessionProvider::Claude,
            model: "claude-opus-4-8".into(),
        };
        let mut attestation = good();
        attestation.author = Some(author.clone());
        let accepted = verify_attestation(&attestation, pin(), HEAD).unwrap();
        assert_eq!(accepted.author, Some(author.clone()));
        let wire = serde_json::to_value(&attestation).unwrap();
        let back: SatelliteReceiptAttestationV1 = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(back.author, Some(author));
        let mut unknown_provider = wire;
        unknown_provider["author"]["provider"] = json!("NotAProvider");
        let back: SatelliteReceiptAttestationV1 = serde_json::from_value(unknown_provider).unwrap();
        assert_eq!(back.author, None);
        for kept in [
            AttestedAuthorV1 {
                session_id: Uuid::nil(),
                provider: SessionProvider::Codex,
                model: "m".into(),
            },
            AttestedAuthorV1 {
                session_id: Uuid::from_u128(7),
                provider: SessionProvider::Codex,
                model: " ".into(),
            },
        ] {
            assert!(!kept.is_well_formed());
            attestation.author = Some(kept.clone());
            let accepted = verify_attestation(&attestation, pin(), HEAD).unwrap();
            assert_eq!(
                accepted.author,
                Some(kept),
                "the hub names the missing field"
            );
        }
        let mut missing_session = serde_json::to_value(&attestation).unwrap();
        missing_session["author"] = json!({"provider": "Codex", "model": "gpt-6-astra"});
        let back: SatelliteReceiptAttestationV1 = serde_json::from_value(missing_session).unwrap();
        assert_eq!(
            back.author.map(|author| author.session_id),
            Some(Uuid::nil()),
            "an omitted session_id stays a named gap, not a dropped author"
        );
        let mut missing_model = serde_json::to_value(&attestation).unwrap();
        missing_model["author"] = json!({"session_id": Uuid::from_u128(7), "provider": "Codex"});
        let back: SatelliteReceiptAttestationV1 = serde_json::from_value(missing_model).unwrap();
        assert_eq!(back.author.map(|author| author.model), Some(String::new()));
        for broken in [AttestedAuthorV1 {
            session_id: Uuid::from_u128(7),
            provider: SessionProvider::Codex,
            model: "x".repeat(ATTESTATION_TEXT_MAX_BYTES + 1),
        }] {
            attestation.author = Some(broken);
            let accepted = verify_attestation(&attestation, pin(), HEAD).unwrap();
            assert_eq!(accepted.author, None);
        }
    }

    /// Laptop #1051: the intake outcome helpers. A plain report stores no
    /// outcome; the verdict is recorded beside the expedite option, read back
    /// whole, and carried through the decision that replaces the outcome.
    #[test]
    fn the_intake_outcome_records_and_carries_the_verdict_1051() {
        assert_eq!(received_outcome(None, None), None);
        let verdict = AttestationVerdictV1::judge(&good(), pin(), HEAD);
        let stored = received_outcome(Some(json!({"reason": "qa"})), Some(&verdict)).unwrap();
        let recorded: serde_json::Value = serde_json::from_str(&stored).unwrap();
        assert_eq!(recorded["expedite"]["reason"], "qa");
        assert_eq!(recorded_verdict(Some(&recorded)), Some(verdict.clone()));
        assert_eq!(recorded_verdict(None), None);
        assert_eq!(recorded_verdict(Some(&json!({"attestation": "yes"}))), None);

        let decision = json!({"sequence": 3});
        let carried = carry_verdict(Some(&recorded), Some(&decision)).unwrap();
        assert_eq!(carried["sequence"], 3);
        assert_eq!(recorded_verdict(Some(&carried)), Some(verdict));
        // No verdict recorded: the decision is stored as it is.
        assert_eq!(
            carry_verdict(Some(&json!({})), Some(&decision)),
            Some(decision)
        );
        assert_eq!(carry_verdict(None, None), None);
        // A verdict with no decision outcome still survives.
        assert!(carry_verdict(Some(&recorded), None).is_some());
    }

    #[test]
    fn a_topology_binding_survives_every_intake_decision_8619() {
        let binding = json!({"execution_id": "e", "attempt_id": "a"});
        let recorded = json!({ INTAKE_TOPOLOGY_KEY: binding.clone() });
        let carried = carry_verdict(Some(&recorded), Some(&json!({"why": "x"}))).unwrap();
        assert_eq!(carried["why"], "x");
        assert_eq!(intake_topology(Some(&carried)), Some(&binding));
        assert_eq!(intake_topology(Some(&json!({"topology": "forged"}))), None);
        assert_eq!(intake_topology(None), None);
    }

    /// Laptop #1051: an accepted verdict counts only for its commit and only
    /// while the peer's current pin is the installation that attested; a
    /// rejected or unparseable row is skipped for the next one.
    #[test]
    fn an_acceptance_counts_only_while_the_attesting_pin_still_holds_1051() {
        let peer = Uuid::from_u128(0x77);
        let row = |peer: Uuid, verdict: &AttestationVerdictV1| {
            (peer.to_string(), serde_json::to_string(verdict).unwrap())
        };
        let rejected = AttestationVerdictV1::judge(&good(), pin(), OTHER);
        let accepted = AttestationVerdictV1::judge(&good(), pin(), HEAD);
        let rows = vec![
            ("not-a-uuid".to_owned(), "{}".to_owned()),
            (peer.to_string(), "garbage".to_owned()),
            row(peer, &rejected),
            row(peer, &accepted),
        ];
        let live = |_: Uuid| Ok::<_, ()>(Some(pin()));
        let found = first_live_acceptance(&rows, HEAD, live).unwrap().unwrap();
        assert_eq!(found.job_id, Uuid::from_u128(0xb0b));
        // Not for another commit.
        assert_eq!(first_live_acceptance(&rows, OTHER, live), Ok(None));
        // The peer was re-paired (another pin) or removed.
        assert_eq!(
            first_live_acceptance(&rows, HEAD, |_| Ok::<_, ()>(Some(Uuid::from_u128(0xbbbb)))),
            Ok(None)
        );
        assert_eq!(
            first_live_acceptance(&rows, HEAD, |_| Ok::<_, ()>(None)),
            Ok(None)
        );
        // A read error is the caller's, never a silent acceptance.
        assert_eq!(
            first_live_acceptance(&rows, HEAD, |_| Err("read")),
            Err("read")
        );
    }

    // #8712: a RESULT report's verdict is judged against the peer's pin and the RESULT's sha, kept with its job id, and read back by job prefix; a miss names the missing part.
    #[test]
    fn a_result_verdict_is_selected_by_job_prefix_and_a_miss_names_its_part_8712() {
        let text = format!("RESULT {HEAD} issue=#1337 status=green");
        let record = ResultAttestationRecordV1::for_report(Some(&good()), pin(), &text).unwrap();
        assert_eq!(record.source_commit, HEAD);
        assert_eq!(record.job_id, Uuid::from_u128(0xb0b));
        assert!(record.verdict.accepted().is_some());
        assert_eq!(
            ResultAttestationRecordV1::for_report(None, pin(), &text),
            None
        );
        assert_eq!(
            ResultAttestationRecordV1::for_report(Some(&good()), pin(), "ENQUEUE x"),
            None
        );

        let peer = Uuid::from_u128(0xfeed).to_string();
        let verdict =
            |record: &ResultAttestationRecordV1| serde_json::to_string(&record.verdict).unwrap();
        let accepted_rows = vec![(peer.clone(), verdict(&record))];
        let live = |_: Uuid| Ok::<_, ()>(Some(pin()));
        let job = Uuid::from_u128(0xb0b).simple().to_string();
        for named in [None, Some(&job[..8]), Some(job.as_str())] {
            let selected = select_attestation(&accepted_rows, HEAD, named, live).unwrap();
            assert_eq!(
                selected.map(|accepted| accepted.job_id),
                Ok(Uuid::from_u128(0xb0b)),
                "{named:?}"
            );
        }
        let miss = |rows: &[(String, String)], named: Option<&str>, pin_of: Option<Uuid>| {
            select_attestation(rows, HEAD, named, |_| Ok::<_, ()>(pin_of))
                .unwrap()
                .unwrap_err()
        };
        assert_eq!(
            miss(&accepted_rows, Some("deadbeef"), Some(pin())),
            AttestationMissV1::JobDiffers
        );
        assert_eq!(
            miss(&accepted_rows, None, Some(Uuid::from_u128(1))),
            AttestationMissV1::PinChanged
        );
        assert_eq!(
            miss(&[], None, Some(pin())),
            AttestationMissV1::NoAttestation
        );
        let mut red = good();
        red.ok = false;
        let red = ResultAttestationRecordV1::for_report(Some(&red), pin(), &text).unwrap();
        let rejected = miss(&[(peer, verdict(&red))], Some("b0b"), Some(pin()));
        assert_eq!(
            rejected,
            AttestationMissV1::Rejected(ATTESTATION_NOT_OK.to_owned())
        );
        assert!(rejected.detail().contains(ATTESTATION_NOT_OK));
        assert!(
            AttestationMissV1::NoAttestation
                .detail()
                .contains("no attestation")
        );
    }
}
