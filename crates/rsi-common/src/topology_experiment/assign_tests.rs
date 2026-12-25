use super::*;

fn issue(n: u128) -> Uuid {
    Uuid::from_u128(0x0000_0000_0000_4000_8000_0000_0000_0000 | n)
}

fn reading(arm: &str, role: ArmRoleV1, weight_bp: u32) -> ArmReadingV1 {
    ArmReadingV1 {
        arm: arm.into(),
        role,
        digest: format!("sha256:{arm}"),
        weight_bp,
        status: ArmStatusV1::Live,
        hold: None,
        assigned: 0,
    }
}

fn inputs(issue_id: Uuid, arms: Vec<ArmReadingV1>) -> AssignInputsV1 {
    AssignInputsV1 {
        v: ASSIGNMENT_RECORD_VERSION,
        experiment_id: Uuid::from_u128(7217),
        config_digest: "sha256:config".into(),
        experiment_state: ExperimentStateV1::Running,
        experiment_class: IssueClassV1::Ordinary,
        seed: "golden-seed-7217".into(),
        policy: ExperimentPolicyV1::Fixed,
        max_share_bp: 3000,
        max_per_arm: 200,
        arms,
        issue_id,
        issue_number: 1,
        issue_class: Some(IssueClassV1::Ordinary),
        excluded: None,
        window: ShareWindowV1 {
            since: "2026-11-11T00:00:00Z".into(),
            // A realistic week; an empty window enrols nobody (the cap is conservative).
            dispatched: 100,
            experimental: 0,
        },
        guards: GuardReadingsV1::new(0, 0),
    }
}

fn three_arms() -> Vec<ArmReadingV1> {
    vec![
        reading("control", ArmRoleV1::Control, 7000),
        reading("a", ArmRoleV1::Variant, 1500),
        reading("b", ArmRoleV1::Variant, 1500),
    ]
}

fn fifty_fifty() -> Vec<ArmReadingV1> {
    vec![
        reading("control", ArmRoleV1::Control, 5000),
        reading("twin", ArmRoleV1::Variant, 5000),
    ]
}

/// splitmix64: a fixed, platform-exact stream for the synthetic records.
struct Stream(u64);

impl Stream {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, bound: u64) -> u64 {
        self.next() % bound
    }
}

/// Fixed seed, Issue ids and counts give fixed arms; the hash prefixes were
/// computed outside the crate (`sha256sum`), so any drift fails here (I5).
#[test]
fn assign_golden_vectors() {
    let expected = [
        (1, 0xfe80_c05e_26e0_3377_u64, "b"),
        (2, 0xb514_78cb_8651_0c85, "a"),
        (3, 0xaf82_3c31_14df_af09, "control"),
        (4, 0x56d2_4390_0b0f_c057, "control"),
        (5, 0x26b2_d20a_cb29_e16f, "control"),
        (6, 0x23b5_7123_33ce_f268, "control"),
    ];
    for (n, prefix, arm) in expected {
        assert_eq!(
            hash_prefix("golden-seed-7217", issue(n)),
            prefix,
            "issue {n}"
        );
        let decision = assign(&inputs(issue(n), three_arms()));
        assert_eq!(decision.arm.as_deref(), Some(arm), "issue {n}");
        assert!(decision.enrolled && decision.reason.is_none());
    }
    // An exhausted arm leaves the draw: W = 8500, pick = 8450 falls in a [7000, 8500).
    let mut arms = three_arms();
    arms[2].assigned = 200;
    assert_eq!(assign(&inputs(issue(1), arms)).arm.as_deref(), Some("a"));
}

/// Every record recomputes to its stored decision, through a JSON round trip
/// of the record as the daemon stores it (I5).
#[test]
fn assign_is_reproducible_from_its_record() {
    let mut stream = Stream(7217);
    let statuses = [ArmStatusV1::Live, ArmStatusV1::Paused, ArmStatusV1::Stopped];
    let holds = [
        None,
        None,
        None,
        Some(ArmHoldV1::ArmRevoked),
        Some(ArmHoldV1::ParentDrift),
        Some(ArmHoldV1::LaunchNotGranted),
    ];
    for index in 0..10_000u32 {
        let mut arms = three_arms();
        for arm in &mut arms {
            arm.status = statuses[usize::try_from(stream.below(4)).unwrap().min(2)];
            arm.hold = holds[usize::try_from(stream.below(6)).unwrap()];
            arm.assigned = u32::try_from(stream.below(25)).unwrap();
        }
        let mut record_inputs = inputs(Uuid::from_u128(u128::from(stream.next())), arms);
        record_inputs.seed = format!("seed-{}", stream.below(1000));
        record_inputs.max_per_arm = 20;
        record_inputs.window.dispatched = u32::try_from(stream.below(100)).unwrap();
        record_inputs.window.experimental =
            u32::try_from(stream.below(u64::from(record_inputs.window.dispatched) + 1)).unwrap();
        record_inputs.guards = GuardReadingsV1::new(
            i64::try_from(stream.below(30_000)).unwrap(),
            i64::try_from(stream.below(14_000)).unwrap(),
        );
        if stream.below(10) == 0 {
            record_inputs.issue_class = Some(IssueClassV1::Interface);
        }
        let record = ExperimentAssignmentV1 {
            decision: assign(&record_inputs),
            inputs: record_inputs,
            assigned_at: format!("2026-11-18T00:00:{:02}.000000000Z", index % 60),
            control_review_policy: Some("ordinary".into()),
        };
        let stored: ExperimentAssignmentV1 =
            serde_json::from_str(&serde_json::to_string(&record).unwrap()).unwrap();
        assert_eq!(stored, record);
        assert!(stored.replays(), "record {index}");
    }
    // A tampered decision does not replay.
    let mut record = ExperimentAssignmentV1 {
        decision: assign(&inputs(issue(3), three_arms())),
        inputs: inputs(issue(3), three_arms()),
        assigned_at: "2026-11-18T00:00:00.000000000Z".into(),
        control_review_policy: None,
    };
    record.decision.arm = Some("a".into());
    assert!(!record.replays());
}

#[test]
fn fixed_50_50_split_within_two_points_over_10000_issue_ids() {
    let mut stream = Stream(50);
    let twin = (0..10_000)
        .filter(|_| {
            let decision = assign(&inputs(
                Uuid::from_u128(u128::from(stream.next()) << 64 | u128::from(stream.next())),
                fifty_fifty(),
            ));
            decision.arm.as_deref() == Some("twin")
        })
        .count();
    assert!((4800..=5200).contains(&twin), "twin got {twin} of 10000");
}

/// Feeding each decision back into the window, the experimental share never
/// passes the cap on any prefix of the stream (I3).
#[test]
fn share_cap_never_exceeded_on_any_prefix_of_a_simulated_stream() {
    for cap in [0, 1000, 3000, 5000] {
        let mut stream = Stream(u64::from(cap));
        let (mut dispatched, mut experimental) = (0u32, 0u32);
        for _ in 0..5_000 {
            let mut record = inputs(Uuid::from_u128(u128::from(stream.next())), fifty_fifty());
            // 5000 is refused at create; the function still caps it at 3000.
            record.max_share_bp = cap;
            record.window.dispatched = dispatched;
            record.window.experimental = experimental;
            if assign(&record).experimental() {
                experimental += 1;
            }
            dispatched += 1;
            assert!(
                u64::from(experimental) * 10_000
                    <= u64::from(cap.min(MAX_EXPERIMENT_SHARE_BP)) * u64::from(dispatched),
                "cap {cap}: {experimental} of {dispatched}"
            );
        }
        if cap > 0 {
            assert!(experimental > 0, "cap {cap} never enrolled");
        }
    }
}

/// Whether an Issue is enrolled is decided before the draw: changing only
/// weights and arm order never changes it (I3).
#[test]
fn enrolment_does_not_depend_on_the_arm_drawn() {
    let mut stream = Stream(3);
    for _ in 0..2_000 {
        let mut record = inputs(Uuid::from_u128(u128::from(stream.next())), three_arms());
        record.window.dispatched = u32::try_from(stream.below(50)).unwrap();
        record.window.experimental = u32::try_from(stream.below(20)).unwrap();
        let mut reweighted = record.clone();
        reweighted.arms = vec![
            reading("b", ArmRoleV1::Variant, 4500),
            reading("a", ArmRoleV1::Variant, 500),
            reading("control", ArmRoleV1::Control, 5000),
        ];
        let first = assign(&record);
        let second = assign(&reweighted);
        assert_eq!(first.enrolled, second.enrolled);
        assert_eq!(first.reason, second.reason);
    }
}

#[test]
fn qa_red_older_than_6h_pauses_enrolment() {
    let mut record = inputs(issue(1), fifty_fifty());
    record.guards = GuardReadingsV1::new(QA_RED_PAUSE_SECS - 1, 0);
    assert!(assign(&record).enrolled);
    record.guards = GuardReadingsV1::new(QA_RED_PAUSE_SECS, 0);
    assert_eq!(assign(&record).reason, Some(NotEnrolledV1::QaRedOver6h));
}

#[test]
fn queue_wait_180m_enrols_181m_pauses() {
    let mut record = inputs(issue(1), fifty_fifty());
    record.guards = GuardReadingsV1::new(0, 180 * 60);
    assert!(assign(&record).enrolled);
    record.guards = GuardReadingsV1::new(0, 181 * 60);
    assert_eq!(
        assign(&record).reason,
        Some(NotEnrolledV1::QueueWaitOver180m)
    );
}

#[test]
fn held_or_exhausted_variant_arms_name_their_reason_and_never_draw() {
    let reason = |hold: Option<ArmHoldV1>, assigned: u32| {
        let mut arms = fifty_fifty();
        arms[1].hold = hold;
        arms[1].assigned = assigned;
        assign(&inputs(issue(2), arms))
    };
    assert_eq!(
        reason(Some(ArmHoldV1::ArmRevoked), 0).reason,
        Some(NotEnrolledV1::ArmRevoked)
    );
    assert_eq!(
        reason(Some(ArmHoldV1::ParentDrift), 0).reason,
        Some(NotEnrolledV1::ParentDrift)
    );
    assert_eq!(
        reason(Some(ArmHoldV1::LaunchNotGranted), 0).reason,
        Some(NotEnrolledV1::LaunchNotGranted)
    );
    assert_eq!(reason(None, 200).reason, Some(NotEnrolledV1::ArmsExhausted));
    let mut paused = fifty_fifty();
    paused[1].status = ArmStatusV1::Paused;
    assert_eq!(
        assign(&inputs(issue(2), paused)).reason,
        Some(NotEnrolledV1::ArmsExhausted)
    );
}

#[test]
fn class_exclusion_state_and_share_refusals_come_first() {
    let mut record = inputs(issue(1), fifty_fifty());
    record.issue_class = None;
    assert_eq!(assign(&record).reason, Some(NotEnrolledV1::ClassMismatch));
    record.issue_class = Some(IssueClassV1::Interface);
    assert_eq!(assign(&record).reason, Some(NotEnrolledV1::ClassMismatch));
    record.excluded = Some("p1".into());
    assert_eq!(assign(&record).reason, Some(NotEnrolledV1::Excluded));
    record.experiment_state = ExperimentStateV1::Paused;
    assert_eq!(
        assign(&record).reason,
        Some(NotEnrolledV1::NoRunningExperiment)
    );
    let mut full = inputs(issue(1), fifty_fifty());
    full.window.dispatched = 9;
    full.window.experimental = 3;
    assert_eq!(assign(&full).reason, Some(NotEnrolledV1::ShareCap));
    full.window.experimental = 2;
    assert!(assign(&full).enrolled);
}

/// An agent request can never carry the daemon's assignment record; it is
/// refused like the on-call key (blinding and I5).
#[test]
fn agent_inputs_with_reserved_experiment_key_are_refused() {
    let request =
        |inputs: serde_json::Value| crate::topology_agent::AgentTopologyExecuteRequestV1 {
            topology_id: Uuid::from_u128(1),
            expected_digest: format!("sha256:{}", "a".repeat(64)),
            epic_id: Uuid::from_u128(2),
            inputs,
            base_commit: None,
            idempotency_key: "k-7217".into(),
            project_id: None,
            on_call: None,
            supersedes_execution: None,
            wake: None,
            launch: None,
        };
    assert_eq!(request(serde_json::json!({"issue": 1})).validate(), Ok(()));
    assert_eq!(
        request(serde_json::json!({"issue": 1, EXPERIMENT_INPUT_KEY: {"enrolled": true}}))
            .validate(),
        Err("topology_invalid_inputs")
    );
}

/// The stored record is one flat object: the store's execution-experiment
/// index reads `$._rsi_experiment.experiment_id`, the counts read `enrolled`,
/// `arm` and `role` at the same level.
#[test]
fn record_is_flat_where_the_index_and_counts_read_it() {
    let record_inputs = inputs(issue(2), three_arms());
    let record = ExperimentAssignmentV1 {
        decision: assign(&record_inputs),
        inputs: record_inputs,
        assigned_at: "2026-11-18T00:00:00.000000000Z".into(),
        control_review_policy: Some("ordinary".into()),
    };
    let value = serde_json::to_value(&record).unwrap();
    assert_eq!(value["experiment_id"], Uuid::from_u128(7217).to_string());
    assert_eq!(value["enrolled"], true);
    assert_eq!(value["arm"], "a");
    assert_eq!(value["role"], "variant");
    assert_eq!(value["issue_number"], 1);
    assert_eq!(value["v"], ASSIGNMENT_RECORD_VERSION);
}
