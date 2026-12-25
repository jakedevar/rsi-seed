//! Mac #1385 (hub #5962): [`resolve_launch`], the one resolution a launch makes. A bench run
//! config names a profile or the launch is refused; a worktree eval profile names one or the
//! session keeps its resolved profile and the launch reports why.

use super::*;

fn facts(model: &str, custom: bool) -> RouteFacts {
    RouteFacts {
        provider: "openai-compatible".into(),
        original_model: model.into(),
        routed_model: model.into(),
        route: "SessionHarnessOpenAiHttp".into(),
        custom_endpoint: custom,
    }
}

fn choice(text: &str) -> BenchProfileChoice {
    let (family, revision) = text.split_once(':').expect("family:revision");
    BenchProfileChoice {
        family: family.into(),
        revision: revision.parse().expect("revision"),
    }
}

fn stored(resolution: &Resolution) -> Recorded {
    let mut sequence = 0;
    let row = selection_row(
        Uuid::nil(),
        &mut sequence,
        &resolution.selection.event_data(),
    );
    Recorded::from_events(&[row])
}

const HARNESS: SessionProvider = SessionProvider::Harness;
const BASE_R2: ProfileId = ProfileId {
    family: ProfileFamily::Base,
    revision: 2,
};

/// Neither a bench choice nor an eval choice: exactly [`resolve`], with nothing to report.
#[test]
fn a_launch_that_names_no_profile_resolves_as_before() {
    for (model, custom) in [
        ("claude-opus-5-5", false),
        ("mercury-2.5", false),
        ("mystery-model-1", false),
        ("claude-opus-5-5", true),
    ] {
        let route = facts(model, custom);
        let launch = resolve_launch(HARNESS, &route, &Recorded::Absent, None, None);
        let plain = resolve(HARNESS, &route, &Recorded::Absent);
        assert_eq!(launch, Ok((plain.clone(), None)), "{model}");
        let again = resolve_launch(HARNESS, &route, &stored(&plain), None, None);
        assert_eq!(
            again,
            Ok((resolve(HARNESS, &route, &stored(&plain)), None)),
            "{model}"
        );
    }
}

/// The eval profile's choice is applied: the session runs under the named id, records
/// `eval_explicit` once, and a second launch in the same worktree records nothing new.
#[test]
fn an_eval_choice_that_applies_is_recorded_once_as_eval_explicit() {
    let route = facts("claude-opus-5-5", false);
    let named = choice("base:2");
    let (first, reported) =
        resolve_launch(HARNESS, &route, &Recorded::Absent, None, Some(&named)).expect("launch");
    assert_eq!(reported, None);
    assert_eq!(first.profile.id, BASE_R2);
    assert_eq!(first.profile.context, ContextPolicy::BoundedReads);
    assert_eq!(first.selection.reason, SelectionReason::EvalExplicit);
    assert_eq!(first.selection.route, route);
    assert!(first.record);
    assert_eq!(
        first.selection.event_data()["reason"],
        serde_json::json!("eval_explicit")
    );
    let mut sequence = 0;
    let row = selection_row(Uuid::nil(), &mut sequence, &first.selection.event_data());
    assert_eq!(row.content, "Harness profile: base r2 (eval_explicit)");
    // The identity is the profile's own, whoever named it.
    let bench = resolve_explicit(BASE_R2, &route, &Recorded::Absent).expect("bench");
    assert_eq!(
        first.selection.effective_digest,
        bench.selection.effective_digest
    );

    let (again, reported) =
        resolve_launch(HARNESS, &route, &stored(&first), None, Some(&named)).expect("again");
    assert_eq!(reported, None);
    assert!(!again.record, "the same selection is not recorded twice");
    assert_eq!(again.profile, first.profile);
    assert_eq!(again.selection.reason, SelectionReason::EvalExplicit);

    // The baseline arm names the base on a model whose family is not the base.
    let base = choice("base:1");
    let (baseline, reported) =
        resolve_launch(HARNESS, &route, &Recorded::Absent, None, Some(&base)).expect("launch");
    assert_eq!(reported, None);
    assert_eq!(baseline.profile, HarnessProfile::base());
    assert_eq!(baseline.selection.reason, SelectionReason::EvalExplicit);
}

/// A session that already recorded the same id for another reason (an unknown model is the
/// base profile) still records the eval selection, so the scorer can tell that the arm's
/// profile was applied and not merely matched.
#[test]
fn an_eval_choice_is_recorded_even_when_the_resolved_id_was_already_the_same() {
    let route = facts("mystery-model-1", false);
    let automatic = resolve(HARNESS, &route, &Recorded::Absent);
    assert_eq!(automatic.profile.id, ProfileId::BASE);
    assert_eq!(automatic.selection.reason, SelectionReason::UnknownModel);
    let named = choice("base:1");
    let (chosen, _) =
        resolve_launch(HARNESS, &route, &stored(&automatic), None, Some(&named)).expect("launch");
    assert!(chosen.record);
    assert_eq!(chosen.selection.reason, SelectionReason::EvalExplicit);
    assert_eq!(
        chosen.selection.effective_digest,
        automatic.selection.effective_digest
    );
    let (again, _) =
        resolve_launch(HARNESS, &route, &stored(&chosen), None, Some(&named)).expect("again");
    assert!(!again.record);
}

/// An eval choice that cannot be applied never fails the launch: the session keeps the
/// profile its model resolves to, and the reason is returned for the launch to report.
#[test]
fn an_eval_choice_that_cannot_apply_falls_back_to_the_family_and_is_reported() {
    for (model, custom, named) in [
        // Revisions this build does not define.
        ("claude-opus-5-5", false, "base:3"),
        ("claude-opus-5-5", false, "anthropic:9"),
        // A spelling the profile families do not have.
        ("claude-opus-5-5", false, "mystery:1"),
        // A family profile at a custom endpoint, whose protocol is unverified.
        ("claude-opus-5-5", true, "anthropic:2"),
    ] {
        let route = facts(model, custom);
        let named = choice(named);
        let plain = resolve(HARNESS, &route, &Recorded::Absent);
        let launch = resolve_launch(HARNESS, &route, &Recorded::Absent, None, Some(&named));
        assert_eq!(
            launch,
            Ok((plain.clone(), Some(EVAL_PROFILE_NOT_SELECTABLE))),
            "{named}"
        );
        assert_eq!(
            EVAL_PROFILE_NOT_SELECTABLE,
            "harness_profile_not_selectable"
        );
        assert_ne!(plain.selection.reason, SelectionReason::EvalExplicit);
        // A later launch reports it again and still records nothing new.
        let (again, reported) =
            resolve_launch(HARNESS, &route, &stored(&plain), None, Some(&named)).expect("again");
        assert_eq!(reported, Some(EVAL_PROFILE_NOT_SELECTABLE), "{named}");
        assert!(!again.record, "{named}");
        assert_eq!(again.profile, plain.profile, "{named}");
    }
    // A base profile is selectable at a custom endpoint, as for a bench run.
    let custom = facts("claude-opus-5-5", true);
    let (chosen, reported) = resolve_launch(
        HARNESS,
        &custom,
        &Recorded::Absent,
        None,
        Some(&choice("base:2")),
    )
    .expect("launch");
    assert_eq!(reported, None);
    assert_eq!(chosen.profile.id, BASE_R2);
}

/// A bench choice is as before: applied as `bench_explicit`, or the launch is refused. It
/// wins over an eval choice, and the eval choice is never consulted, even to report it.
#[test]
fn a_bench_choice_still_refuses_the_launch_and_wins_over_an_eval_choice() {
    let route = facts("claude-opus-5-5", false);
    let eval = choice("base:2");
    for eval in [None, Some(&eval)] {
        let bench = choice("anthropic:2");
        let (chosen, reported) =
            resolve_launch(HARNESS, &route, &Recorded::Absent, Some(&bench), eval).expect("bench");
        assert_eq!(reported, None);
        assert_eq!(
            Some(chosen),
            resolve_explicit(
                ProfileId::latest(ProfileFamily::Anthropic),
                &route,
                &Recorded::Absent
            )
        );
        for undefined in ["anthropic:9", "mystery:1"] {
            assert_eq!(
                resolve_launch(
                    HARNESS,
                    &route,
                    &Recorded::Absent,
                    Some(&choice(undefined)),
                    eval
                ),
                Err(BENCH_PROFILE_NOT_SELECTABLE),
                "{undefined}"
            );
        }
        assert_eq!(
            resolve_launch(
                HARNESS,
                &facts("claude-opus-5-5", true),
                &Recorded::Absent,
                Some(&bench),
                eval
            ),
            Err(BENCH_PROFILE_NOT_SELECTABLE)
        );
    }
    assert_eq!(BENCH_PROFILE_NOT_SELECTABLE, "profile_not_selectable");
}

/// The event a launch reports for an eval choice it did not apply.
#[test]
fn the_unapplied_eval_choice_event_is_a_harness_eval_profile_invalid_system_event() {
    let event = eval_profile_invalid_event(EVAL_PROFILE_NOT_SELECTABLE);
    assert_eq!(event.event_type, "system");
    assert_eq!(
        event.data,
        serde_json::json!({
            "subtype": "harness_eval_profile_invalid",
            "data": {"reason": "harness_profile_not_selectable"},
        })
    );
}
