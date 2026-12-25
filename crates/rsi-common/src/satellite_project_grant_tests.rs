use super::*;
use crate::satellite_dispatch::SatelliteInboundPolicyV1;

fn id() -> SatelliteUuidV1 {
    SatelliteUuidV1(Uuid::new_v4())
}

fn bounded_grant(
    name: &str,
    hub: SatelliteUuidV1,
    project: SatelliteUuidV1,
) -> SatelliteProjectGrantV1 {
    SatelliteProjectGrantV1 {
        name: name.into(),
        hub_installation_id: hub,
        hub_project_id: project,
        local_project_id: id(),
        enabled: true,
        revision: 0,
        launch_tuples: vec![SatelliteLaunchTupleV1 {
            provider: SessionProvider::Claude,
            model: "claude-opus-5-5".into(),
            effort: Some("high".into()),
        }],
        starters: vec![SatelliteGrantStarterV1::IssuePipeline],
        max_concurrent_sessions: 1,
        budget_cents: 500,
        expires_at: None,
    }
}

#[test]
fn old_inbound_policy_payload_round_trips_to_default_off() {
    let hub = Uuid::new_v4();
    let root = Uuid::new_v4();
    let old = format!(
        r#"{{"allowed_hub_installations":["{hub}"],"scope_roots":["{root}"],"scope_projects":[]}}"#
    );
    let policy: SatelliteInboundPolicyV1 = serde_json::from_str(&old).unwrap();
    assert_eq!(policy.project_grants, None);
    assert_eq!(serde_json::to_string(&policy).unwrap(), old);
    assert_eq!(
        evaluate_project_grant(
            &policy.allowed_hub_installations,
            policy.project_grants.as_deref().unwrap_or_default(),
            hub,
            Uuid::new_v4(),
            Utc::now(),
        ),
        Err(SatelliteProjectLaunchRefusalV1::NotGranted)
    );
    let old_grant = format!(
        r#"{{"name":"a","hub_installation_id":"{hub}","hub_project_id":"{root}","local_project_id":"{root}"}}"#
    );
    let grant: SatelliteProjectGrantV1 = serde_json::from_str(&old_grant).unwrap();
    assert_eq!(
        (
            grant.enabled,
            grant.max_concurrent_sessions,
            grant.budget_cents
        ),
        (false, 0, 0)
    );
}

#[test]
fn grant_text_parses_formats_and_reads_back_exactly() {
    let hub = Uuid::new_v4();
    let project = Uuid::new_v4();
    let local = Uuid::new_v4();
    let text = format!(
        "laptop-rsi hub={hub} project={project} local={local} enabled=true max=2 budget_cents=750 \
         launch=Claude:high:claude-opus-5-5 launch=Codex::gpt-5.5 starter=issue_pipeline \
         starter=issue_implement_review_land expires=2027-01-01T00:00:00Z rev=3; \
         other hub={hub} project={local} local={project}"
    );
    let grants = parse_project_grants_text(&text).unwrap();
    assert_eq!(grants.len(), 2);
    let first = &grants[0];
    assert_eq!(first.name, "laptop-rsi");
    assert_eq!(first.key(), (hub, project));
    assert_eq!(first.local_project_id.0, local);
    assert!(first.enabled);
    assert_eq!(first.max_concurrent_sessions, 2);
    assert_eq!(first.budget_cents, 750);
    assert_eq!(first.revision, 3);
    assert_eq!(
        first.launch_tuples,
        vec![
            SatelliteLaunchTupleV1 {
                provider: SessionProvider::Claude,
                model: "claude-opus-5-5".into(),
                effort: Some("high".into()),
            },
            SatelliteLaunchTupleV1 {
                provider: SessionProvider::Codex,
                model: "gpt-5.5".into(),
                effort: None,
            },
        ]
    );
    assert_eq!(
        first.starters,
        vec![
            SatelliteGrantStarterV1::IssuePipeline,
            SatelliteGrantStarterV1::IssueImplementReviewLand
        ]
    );
    assert_eq!(
        first.expires_at,
        Some("2027-01-01T00:00:00Z".parse::<DateTime<Utc>>().unwrap())
    );
    assert!(!grants[1].enabled);
    let formatted = format_project_grants_text(&grants);
    assert_eq!(parse_project_grants_text(&formatted).unwrap(), grants);
    assert_eq!(
        format_project_grants_text(&parse_project_grants_text(&formatted).unwrap()),
        formatted
    );
    assert_eq!(
        parse_project_grants_text("bad hub=nope project=x local=y").unwrap_err(),
        "grant `bad`: invalid hub `nope`"
    );
}

#[test]
fn evaluation_admits_only_the_exact_mapping_of_an_allowed_hub() {
    let hub = id();
    let project = id();
    let grants = vec![bounded_grant("rsi", hub, project)];
    let allowed = vec![hub];
    let now = Utc::now();
    assert_eq!(
        evaluate_project_grant(&allowed, &grants, hub.0, project.0, now),
        Ok(&grants[0])
    );
    assert_eq!(
        evaluate_project_grant(&allowed, &grants, Uuid::new_v4(), project.0, now),
        Err(SatelliteProjectLaunchRefusalV1::NotGranted)
    );
    assert_eq!(
        evaluate_project_grant(&allowed, &grants, hub.0, Uuid::new_v4(), now),
        Err(SatelliteProjectLaunchRefusalV1::NotGranted)
    );
    assert_eq!(
        evaluate_project_grant(&[], &grants, hub.0, project.0, now),
        Err(SatelliteProjectLaunchRefusalV1::HubNotAllowed)
    );
    let mut expired = grants.clone();
    expired[0].expires_at = Some(now);
    assert_eq!(
        evaluate_project_grant(&allowed, &expired, hub.0, project.0, now),
        Err(SatelliteProjectLaunchRefusalV1::Expired)
    );
    let mut no_budget = grants.clone();
    no_budget[0].budget_cents = 0;
    assert_eq!(
        evaluate_project_grant(&allowed, &no_budget, hub.0, project.0, now),
        Err(SatelliteProjectLaunchRefusalV1::GrantEmpty)
    );
    let mut off = grants;
    off[0].enabled = false;
    assert_eq!(
        evaluate_project_grant(&allowed, &off, hub.0, project.0, now),
        Err(SatelliteProjectLaunchRefusalV1::Disabled)
    );
}

#[test]
fn grant_bounds_refuse_out_of_range_lists_and_values() {
    let hub = id();
    let valid = vec![bounded_grant("rsi", hub, id())];
    assert_eq!(validate_project_grants(&valid), Ok(()));
    let refuse = |change: &dyn Fn(&mut Vec<SatelliteProjectGrantV1>)| {
        let mut grants = valid.clone();
        change(&mut grants);
        validate_project_grants(&grants)
    };
    let invalid = Err(SATELLITE_PROJECT_GRANT_INVALID);
    assert_eq!(refuse(&|g| g[0].max_concurrent_sessions = 5), invalid);
    assert_eq!(refuse(&|g| g[0].budget_cents = 10_001), invalid);
    assert_eq!(refuse(&|g| g[0].name = "has space".into()), invalid);
    assert_eq!(refuse(&|g| g[0].name = String::new()), invalid);
    assert_eq!(
        refuse(&|g| g[0].local_project_id = SatelliteUuidV1(Uuid::nil())),
        invalid
    );
    assert_eq!(
        refuse(&|g| g[0].launch_tuples = vec![g[0].launch_tuples[0].clone(); 5]),
        invalid
    );
    assert_eq!(
        refuse(&|g| g[0].starters = vec![SatelliteGrantStarterV1::IssuePipeline; 2]),
        invalid
    );
    assert_eq!(
        refuse(&|g| g[0].launch_tuples[0].model = "a b".into()),
        invalid
    );
    assert_eq!(
        refuse(&|g| {
            let mut twin = g[0].clone();
            twin.name = "twin".into();
            twin.local_project_id = id();
            g.push(twin);
        }),
        invalid
    );
    assert_eq!(
        refuse(&|g| {
            let mut twin = g[0].clone();
            twin.name = "twin".into();
            twin.hub_project_id = id();
            g.push(twin);
        }),
        invalid
    );
    assert_eq!(
        refuse(&|g| {
            for n in 0..SATELLITE_PROJECT_GRANTS_MAX {
                g.push(bounded_grant(&format!("g{n}"), hub, id()));
            }
        }),
        invalid
    );
}
