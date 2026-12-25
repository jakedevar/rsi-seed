use super::*;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

fn held_session() -> (tempfile::TempDir, Store, Uuid) {
    let scratch = crate::test_support::disk_backed_tempdir("bounded-snapshot");
    let store = Store::open_test_fixture(&scratch.path().join("fixture.db")).unwrap();
    let mut session = rsid_store::test_support::test_session(Uuid::new_v4(), scratch.path().into());
    session.status = rsi_common::types::SessionStatus::Running;
    store.insert_session(&session).unwrap();
    (scratch, store, session.id)
}

fn audit(owner: Uuid, version: i64, padding: usize) -> String {
    serde_json::json!({"version":version,"settlement":"operator_attested_absence",
        "actor":"offline_operator","attestation_scope":receipt::SCOPE,"sessions":[owner],
        "legacy_settlement":{"version":1,"session_id":owner,"state_digest":"stale"},
        "padding":"x".repeat(padding)})
    .to_string()
}

fn put_audit(store: &Store, value: &str) {
    let key = format!("recovery_absence_attestation:{}", Uuid::new_v4());
    store.set_daemon_setting(&key, value).unwrap();
}

fn state_digest(store: &Store, session: Uuid, boot: Uuid) -> String {
    snapshot_selected_at_boot(store, vec![], Some(session), boot)
        .unwrap()
        .state_digest
}

#[test]
fn snapshot_does_not_visit_stale_large_audits() {
    let (_scratch, mut store, session) = held_session();
    let boot = Uuid::new_v4();
    let measure = |store: &mut Store| {
        let instructions = Arc::new(AtomicU64::new(0));
        let counter = instructions.clone();
        store
            .conn
            .progress_handler(
                1,
                Some(move || {
                    counter.fetch_add(1, Ordering::Relaxed);
                    false
                }),
            )
            .unwrap();
        let digest = state_digest(store, session, boot);
        store
            .conn
            .progress_handler(1, None::<fn() -> bool>)
            .unwrap();
        (digest, instructions.load(Ordering::Relaxed))
    };
    let before = measure(&mut store);
    for _ in 0..512 {
        put_audit(&store, &audit(Uuid::new_v4(), 4, 64 * 1024));
    }
    let after = measure(&mut store);
    assert_eq!(after.0, before.0);
    eprintln!(
        "snapshot instructions: before={}, after={}",
        before.1, after.1
    );
    assert!(
        after.1 <= before.1 + 100,
        "SQLite work: before={}, after={}",
        before.1,
        after.1
    );
}

/// The session seek must keep the frozen evidence: every valid audit naming
/// the session is hashed whatever its version or shape, malformed and
/// unmatched ones never are, and the digest equals a full history scan's.
#[test]
fn snapshot_hashes_every_matching_audit_exactly_as_a_full_scan() {
    let (_scratch, store, session) = held_session();
    let boot = Uuid::new_v4();
    let base = state_digest(&store, session, boot);
    put_audit(&store, &audit(Uuid::new_v4(), 4, 0));
    put_audit(&store, "{broken");
    let truncated = audit(session, 4, 0);
    put_audit(&store, &truncated[..truncated.len() - 1]);
    assert_eq!(state_digest(&store, session, boot), base);
    put_audit(&store, &audit(session, 2, 0));
    let with_non_v4 = state_digest(&store, session, boot);
    assert_ne!(with_non_v4, base);
    let mut foreign_shape: Value = serde_json::from_str(&audit(session, 4, 0)).unwrap();
    foreign_shape["actor"] = "untrusted".into();
    foreign_shape["sessions"] = serde_json::json!([session, Uuid::new_v4()]);
    put_audit(&store, &foreign_shape.to_string());
    let with_foreign_shape = state_digest(&store, session, boot);
    assert_ne!(with_foreign_shape, with_non_v4);
    put_audit(&store, &audit(session, 4, 0));
    let seeked = state_digest(&store, session, boot);
    assert_ne!(seeked, with_foreign_shape);
    store
        .conn
        .execute_batch("DROP INDEX IF EXISTS recovery_attestation_session_evidence;")
        .unwrap();
    assert_eq!(state_digest(&store, session, boot), seeked);
}
