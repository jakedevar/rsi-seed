use super::*;

fn redactions() -> Redactions {
    Redactions {
        literals: vec!["operatorname".into()],
        identifiers: vec!["Acme".into()],
    }
}

fn state(candidates: usize) -> DuplicateState {
    let candidates: Vec<(i64, String, String)> = (1..=candidates as i64)
        .map(|n| (n, format!("candidate {n}"), format!("body {n}")))
        .collect();
    DuplicateState::build("new report", "body", &[], &candidates, &redactions())
}

#[test]
fn an_empty_setting_is_off_and_a_parsed_policy_round_trips() {
    let off = DuplicatePolicy::parse("  ").unwrap();
    assert_eq!(off, DuplicatePolicy::default());
    assert_eq!(off.mode, DecisionMode::Off);
    assert_eq!(off.render(), "");
    let policy = DuplicatePolicy::parse(
        "act, model=typesafe/jev-1.14 act=0.95 related=0.6 \
         endpoint=http://127.0.0.1:8080/api/alpha/decisions",
    )
    .unwrap();
    assert_eq!(policy.mode, DecisionMode::Act);
    assert_eq!(
        policy.endpoint.url(),
        "http://127.0.0.1:8080/api/alpha/decisions"
    );
    assert_eq!(DuplicatePolicy::parse(&policy.render()).unwrap(), policy);
    let unset = DuplicatePolicy::parse("shadow model=typesafe/jev-1.14").unwrap();
    assert_eq!(unset.endpoint, DecisionEndpoint::Unset);
    assert_eq!(unset.render(), "shadow model=typesafe/jev-1.14");
    let chosen = format!("shadow model=typesafe/jev-1.14 endpoint={OPENROUTER_DECISIONS_URL}");
    let hosted = DuplicatePolicy::parse(&chosen).unwrap();
    assert_eq!(hosted.endpoint, DecisionEndpoint::OpenRouter);
    assert_eq!(hosted.render(), chosen);
    assert!(!hosted.topology);
    let steps = DuplicatePolicy::parse("off model=typesafe/jev-1.14 topology=on").unwrap();
    assert!(steps.topology);
    assert_eq!(steps.render(), "off model=typesafe/jev-1.14 topology=on");
}

#[test]
fn a_policy_refuses_what_would_send_issue_text_somewhere_unexpected() {
    for bad in [
        "shadow",
        "act act=0.9",
        "maybe model=a",
        "shadow model=a model=b",
        "shadow model=a act=0",
        "shadow model=a act=1.5",
        "shadow model=a act=0.5 related=0.6",
        "shadow model=a endpoint=https://example.com/decisions",
        "shadow model=a endpoint=http://user:pw@127.0.0.1/decisions",
        "shadow model=a endpoint=http://127.0.0.1/decisions?key=1",
        "shadow model=a endpoint=file:///tmp/decisions",
        "shadow model=a colour=red",
        "topology=on",
        "off model=a topology=maybe",
    ] {
        assert!(DuplicatePolicy::parse(bad).is_err(), "{bad}");
    }
}

#[test]
fn the_state_is_redacted_and_bounded_before_it_is_logged_or_sent() {
    let secret = "sk-or-v1-0123456789abcdef0123456789abcdef";
    let long = "x ".repeat(5_000);
    let state = DuplicateState::build(
        "Acme daemon fails for operatorname",
        &format!("mail someone@example.org with api_key={secret}\n{long}"),
        &["kaizen".to_string()],
        &[(7, "older".into(), format!("token {secret} {long}"))],
        &redactions(),
    );
    assert_eq!(
        state.new_report.title,
        "[REDACTED-PROJECT] daemon fails for [REDACTED]"
    );
    let json = state.to_json();
    for private in ["someone@example.org", secret] {
        assert_eq!(json.matches(private).count(), 0, "{private}");
    }
    assert!(state.new_report.body.chars().count() <= BODY_CHARS);
    assert!(state.candidates[0].excerpt.chars().count() <= EXCERPT_CHARS);
    assert!(json.len() < 16_384, "{}", json.len());
    assert!(state.digest().starts_with("sha256:"));
    assert_eq!(state.digest(), state.clone().digest());
    let unredacted = DuplicateState::build(
        "Acme stalls",
        "body",
        &[],
        &[(7, "Acme older".into(), "body".into())],
        &Redactions::default(),
    );
    let again = unredacted.redacted_again(&redactions());
    assert_eq!(again.new_report.title, "[REDACTED-PROJECT] stalls");
    assert_eq!(again.candidates[0].title, "[REDACTED-PROJECT] older");
}

#[test]
fn retrieval_offers_the_ten_closest_titles_and_nothing_unrelated() {
    let mut issues: Vec<(i64, i64, String)> = (11..=24)
        .map(|n| (n, n, format!("queue gate fails on step {n}")))
        .collect();
    issues.push((99, 99, "Queue gate fails on rolling advance".into()));
    issues.push((100, 100, "unrelated keyboard shortcut".into()));
    let ranked = rank_candidates("queue gate fails on rolling advance", issues);
    assert_eq!(ranked.len(), MAX_CANDIDATES);
    assert_eq!(ranked[0], 99);
    assert_eq!(ranked[1], 24, "newest first on a tie");
    assert!(rank_candidates("nothing alike", [(1, 1, "zzz".to_string())]).is_empty());
}

#[test]
fn the_request_has_the_decisions_shape_with_neutral_keys() {
    let question = state(2).question("typesafe/jev-1.14", false);
    let body = serde_json::to_value(&question.request).unwrap();
    assert_eq!(body["model"], "typesafe/jev-1.14");
    assert_eq!(body["state"]["new_report"]["title"], "new report");
    let duplicate = &body["questions"]["duplicate"];
    assert_eq!(duplicate["type"], "choice");
    let criteria = duplicate["criteria"].as_object().unwrap();
    assert_eq!(
        criteria.keys().collect::<Vec<_>>(),
        ["k01", "k02", "k03"],
        "keys name no Issue and no answer"
    );
    assert_eq!(criteria["k01"], "candidate 1\nbody 1");
    assert_eq!(criteria["k03"], NONE_CRITERION);
}

#[test]
fn a_remapped_key_means_what_its_criterion_says() {
    let state = state(2);
    let original = state.question("m", false);
    let remapped = state.question("m", true);
    let criteria = &remapped.request.questions["duplicate"].criteria;
    assert_eq!(criteria["k01"], NONE_CRITERION);
    assert_eq!(criteria["k03"], "candidate 1\nbody 1");
    let respond = |key: &str| -> DecisionsResponse {
        serde_json::from_value(serde_json::json!({
            "answers": {"duplicate": {"type": "choice", "choice": key, "confidence": 0.9}}
        }))
        .unwrap()
    };
    assert_eq!(original.answer(&respond("k01")).unwrap().choice, Some(1));
    assert_eq!(remapped.answer(&respond("k03")).unwrap().choice, Some(1));
    assert_eq!(remapped.answer(&respond("k01")).unwrap().choice, None);
}

#[test]
fn the_documented_response_parses_and_every_unusable_answer_is_a_failure() {
    let question = state(2).question("m", false);
    let parse = |answer: serde_json::Value| {
        let response: DecisionsResponse = serde_json::from_value(serde_json::json!({
            "answers": {"duplicate": answer},
            "id": "gen-dec-1",
            "model": "typesafe/jev-1.13-20260917",
            "usage": {"cost": 0.000019992, "input_tokens": 476, "output_tokens": 70}
        }))
        .unwrap();
        assert_eq!(response.usage.input_tokens, Some(476));
        question.answer(&response)
    };
    assert_eq!(
        parse(serde_json::json!({
            "type": "choice", "choice": "k02", "confidence": 0.75,
            "probabilities": {"k01": 0.1, "k02": 0.84, "k03": 0.06}
        })),
        Ok(DuplicateAnswer {
            choice: Some(2),
            confidence: 0.75
        })
    );
    assert_eq!(
        parse(serde_json::json!({
            "type": "choice", "choice": "k02", "probabilities": {"k02": 0.84}
        }))
        .map(|answer| answer.confidence),
        Ok(0.84)
    );
    for (answer, failure) in [
        (serde_json::json!({"type": "refusal"}), "refused"),
        (
            serde_json::json!({"type": "noul", "noul": 0.9}),
            "not_a_choice",
        ),
        (serde_json::json!({"type": "choice"}), "no_answer"),
        (
            serde_json::json!({"type": "choice", "choice": "k09", "confidence": 1.0}),
            "unknown_option",
        ),
        (
            serde_json::json!({"type": "choice", "choice": "k01"}),
            "no_confidence",
        ),
        (
            serde_json::json!({"type": "choice", "choice": "k01", "confidence": 7.0}),
            "invalid_confidence",
        ),
    ] {
        assert_eq!(parse(answer), Err(failure));
    }
}

#[test]
fn only_a_confident_choice_of_an_issue_leaves_the_file_band() {
    let policy = DuplicatePolicy::parse("act model=m act=0.9 related=0.6").unwrap();
    let band = |choice, confidence| policy.band(&DuplicateAnswer { choice, confidence });
    assert_eq!(band(Some(1), 0.9), DecisionBand::Attach);
    assert_eq!(band(Some(1), 0.89), DecisionBand::Related);
    assert_eq!(band(Some(1), 0.59), DecisionBand::File);
    assert_eq!(band(None, 1.0), DecisionBand::File);
    let unfitted = DuplicatePolicy::parse("act model=m").unwrap();
    assert_eq!(
        unfitted.band(&DuplicateAnswer {
            choice: Some(1),
            confidence: 1.0
        }),
        DecisionBand::File,
        "no threshold, no delegation"
    );
}

#[test]
fn about_one_filing_in_twenty_is_held_out() {
    let held = (0..4_000)
        .filter(|n| in_holdout(&format!("filing-{n}")))
        .count();
    assert!((140..=260).contains(&held), "{held}");
    assert_eq!(in_holdout("filing-1"), in_holdout("filing-1"));
}

#[test]
fn a_listed_contact_number_is_redacted_in_every_spelling() {
    let redactions = Redactions {
        literals: vec!["+1 555 010 4477".into(), "Avery Quill".into()],
        identifiers: vec!["Avery Quill".into()],
    };
    for spelling in [
        "(555) 010-4477",
        "555-010-4477",
        "555.010.4477",
        "5550104477",
        "1 555 010 4477",
        "010-4477",
    ] {
        let text = redact(
            &format!("call Avery Quill on {spelling} today"),
            &redactions,
        );
        assert_eq!(text.matches("4477").count(), 0, "{spelling}: {text}");
        assert!(text.contains(REDACTED_PHONE), "{spelling}: {text}");
        assert!(!text.contains("Avery Quill"), "{text}");
    }
    let unlisted = redact("ring (212) 555-0199 later", &Redactions::default());
    assert!(
        unlisted.contains(REDACTED_PHONE) && !unlisted.contains("0199"),
        "{unlisted}"
    );
    let kept = redact("issue #8016 failed 3 of 12 runs on 2026-11-30", &redactions);
    assert!(
        kept.contains("#8016") && kept.contains("2026-11-30"),
        "{kept}"
    );
    assert!(!kept.contains(REDACTED_PHONE), "{kept}");
}

#[test]
fn a_hosted_destination_needs_the_operator_list_and_a_loopback_one_does_not() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("absent.txt");
    let hosted = DecisionEndpoint::OpenRouter;
    let local = DecisionEndpoint::parse("http://127.0.0.1:8080/decisions").unwrap();
    assert!(decision_redactions(&hosted, &missing).1.is_none());
    assert!(decision_redactions(&local, &missing).1.is_some());
    let listed = dir.path().join("list.txt");
    std::fs::write(&listed, "# synthetic\nAvery Quill\n+1 555 010 4477\n").unwrap();
    let (redactions, seal) = decision_redactions(&hosted, &listed);
    assert!(seal.is_some());
    assert!(redactions.literals.contains(&"+1 555 010 4477".to_string()));
    let unreadable = dir.path().to_path_buf();
    assert!(decision_redactions(&local, &unreadable).1.is_none());
}

#[test]
fn an_unset_endpoint_is_never_sealed_for_sending_and_is_still_redacted_8835() {
    let dir = tempfile::tempdir().unwrap();
    let listed = dir.path().join("list.txt");
    std::fs::write(&listed, "Avery Quill\n").unwrap();
    let unset = DecisionEndpoint::default();
    assert_eq!(unset, DecisionEndpoint::Unset);
    for list in [listed.clone(), dir.path().join("absent.txt")] {
        assert!(decision_redactions(&unset, &list).1.is_none());
    }
    let (redactions, _) = decision_redactions(&unset, &listed);
    assert!(redactions.literals.contains(&"Avery Quill".to_string()));
}

#[test]
fn a_sealed_list_holds_only_while_the_same_read_would_be_made_again() {
    let dir = tempfile::tempdir().unwrap();
    let list = dir.path().join("list.txt");
    let hosted = DecisionEndpoint::OpenRouter;
    let local = DecisionEndpoint::parse("http://127.0.0.1:8080/decisions").unwrap();
    std::fs::write(&list, "Avery Quill\n").unwrap();
    let seal = decision_redactions(&hosted, &list).1.unwrap();
    assert!(seal_holds(&seal, &hosted, &list));
    std::fs::write(&list, "Avery Quill\nBirch Lane\n").unwrap();
    assert!(!seal_holds(&seal, &hosted, &list));
    std::fs::write(&list, "Avery Quill\n").unwrap();
    assert!(seal_holds(&seal, &hosted, &list));
    std::fs::remove_file(&list).unwrap();
    assert!(!seal_holds(&seal, &hosted, &list));
    assert!(!seal_holds(&seal, &local, &list));
    std::fs::create_dir(&list).unwrap();
    assert!(!seal_holds(&seal, &hosted, &list));
    let unlisted = dir.path().join("never.txt");
    let open = decision_redactions(&local, &unlisted).1.unwrap();
    assert!(seal_holds(&open, &local, &unlisted));
    std::fs::write(&unlisted, "Avery Quill\n").unwrap();
    assert!(!seal_holds(&open, &local, &unlisted));
}

#[test]
fn a_contact_number_written_with_unicode_digits_or_separators_is_redacted() {
    let redactions = Redactions {
        literals: vec!["+1 555 010 4477".into()],
        identifiers: Vec::new(),
    };
    for spelling in [
        "555\u{2011}010\u{2011}4477",
        "555\u{2013}010\u{2013}4477",
        "555\u{00A0}010\u{00A0}4477",
        "555\u{202F}010\u{2009}4477",
        "\u{FF08}555\u{FF09}\u{3000}010\u{FF0D}4477",
        "\u{FF15}\u{FF15}\u{FF15}\u{FF10}\u{FF11}\u{FF10}\u{FF14}\u{FF14}\u{FF17}\u{FF17}",
        "\u{0665}\u{0665}\u{0665}-\u{0660}\u{0661}\u{0660}-\u{0664}\u{0664}\u{0667}\u{0667}",
        "\u{1D7DD}\u{1D7DD}\u{1D7DD}.\u{1D7D8}\u{1D7D9}\u{1D7D8}.\u{1D7DC}\u{1D7DC}\u{1D7DF}\u{1D7DF}",
        "010\u{2012}4477",
        "555\u{200B}010\u{200B}4477",
    ] {
        let text = redact(&format!("call on {spelling} today"), &redactions);
        assert!(text.contains(REDACTED_PHONE), "{spelling:?}: {text}");
        assert_eq!(digits_of(&text), "", "{spelling:?}: {text}");
    }
    let unlisted = redact(
        "ring \u{FF08}212\u{FF09} 555\u{2013}0199 later",
        &Redactions::default(),
    );
    assert!(unlisted.contains(REDACTED_PHONE), "{unlisted}");
    let listed_unicode = Redactions {
        literals: vec!["\u{FF0B}1\u{3000}555\u{3000}010\u{3000}4477".into()],
        identifiers: Vec::new(),
    };
    assert!(redact("dial 010-4477", &listed_unicode).contains(REDACTED_PHONE));
    let prose = "the queue \u{2014} merge 3\u{2013}5 times \u{00B7} ok";
    assert_eq!(redact(prose, &redactions), prose);
    assert_eq!(digits_of("\u{0663}\u{FF19}\u{1D7E0}"), "398");
}

#[test]
fn a_route_holds_across_threshold_changes_and_not_across_a_model_or_mode_change() {
    let planned = DuplicatePolicy::parse("act model=m act=0.9 related=0.5").unwrap();
    let held =
        |live: &str, acting| planned.route_holds(&DuplicatePolicy::parse(live).unwrap(), acting);
    assert!(held("act model=m", true));
    assert!(held("shadow model=m act=0.9", false));
    for live in ["act model=n act=0.9", "shadow model=m act=0.9", ""] {
        assert!(!held(live, true), "{live}");
    }
    assert!(!held("", false));
}
