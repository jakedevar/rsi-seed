//! #922: exercise the production target selector without unrelated unit-test
//! fixtures (the Mac FIFO fixture compile failure is tracked by #943).
use std::path::{Path, PathBuf};

use rsi_common::agent_jobs::{AgentSubmitJobRequestV1, JobParams, ReleaseBuildMember};
use rsid_ops::release_target::{
    refuse_per_member_release, release_target_dir_in, select_job_target,
};
use serde_json::json;

fn build(params: serde_json::Value) -> JobParams {
    serde_json::from_value::<AgentSubmitJobRequestV1>(json!({"kind":"build", "params":params}))
        .unwrap()
        .typed_params()
        .unwrap()
}

#[test]
fn only_the_single_guard_verification_member_keeps_the_source_target() {
    let guard = ReleaseBuildMember {
        package: "rsi-repo-guards".into(),
        bins: vec!["seed-repo-guard".into()],
    };
    let scoped = PathBuf::from("/sandbox/source/target");
    let data = Path::new("/data");
    let params = build(
        json!({"command":"build", "release":true, "sha":"a".repeat(40),
        "release_members":[guard.clone()]}),
    );
    assert!(refuse_per_member_release(&params, true).is_ok());
    for manager in [false, true] {
        assert_eq!(
            select_job_target(&params, manager, scoped.clone(), data),
            scoped
        );
    }
    // A deploy bundle, another package, or extra tool binaries keep the
    // established manager release target. No general target override.
    for members in [
        vec![ReleaseBuildMember {
            package: "other".into(),
            ..guard.clone()
        }],
        vec![ReleaseBuildMember {
            bins: vec!["seed-repo-guard".into(), "rsi-scoped-test".into()],
            ..guard
        }],
    ] {
        let params = build(
            json!({"command":"build", "release":true, "sha":"a".repeat(40),
            "release_members":members}),
        );
        assert_eq!(
            select_job_target(&params, true, scoped.clone(), data),
            release_target_dir_in(data)
        );
        assert_eq!(
            select_job_target(&params, false, scoped.clone(), data),
            scoped
        );
    }
    let dev = build(json!({"command":"build", "workspace":true}));
    assert_eq!(select_job_target(&dev, true, scoped.clone(), data), scoped);
}

#[test]
fn manager_release_validation_still_requires_member_builds() {
    for selection in [json!({"package":"rsid"}), json!({"workspace":true})] {
        let mut request = json!({"command":"build", "release":true});
        request
            .as_object_mut()
            .unwrap()
            .extend(selection.as_object().unwrap().clone());
        let params = build(request);
        let refusal = refuse_per_member_release(&params, true).unwrap_err();
        assert!(refusal.contains("release_members"), "{refusal}");
        assert!(refuse_per_member_release(&params, false).is_ok());
    }
}
