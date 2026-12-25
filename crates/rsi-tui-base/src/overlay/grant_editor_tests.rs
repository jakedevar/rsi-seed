use super::*;
use crate::overlay::global_manager_command::default_project_policy;
use rsi_common::harness_manager_presets::ManagerPolicyPreset;

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn press(editor: &mut GrantEditor, ch: char) -> GrantKey {
    editor.handle_key(key(KeyCode::Char(ch)))
}

fn global() -> GrantEditor {
    GrantEditor::for_global(default_project_policy(), default_grant_launches())
}

fn manager() -> GrantEditor {
    GrantEditor::for_manager(default_project_policy(), HarnessManagerScopeModeV1::Project)
}

fn select(editor: &mut GrantEditor, row: GrantRow) {
    editor.select_row(row);
    assert_eq!(editor.selected_row(), row);
}

fn capability_index(capability: ManagerCapabilityV2) -> usize {
    CAPABILITIES
        .iter()
        .position(|candidate| *candidate == capability)
        .expect("capability is editable")
}

fn launch(provider: SessionProvider, model: &str, effort: Option<&str>) -> ManagerLaunchChoiceV2 {
    ManagerLaunchChoiceV2 {
        provider,
        model: model.into(),
        effort: effort.map(str::to_string),
    }
}

/// Open the picker from the Add row, show `models` of `provider` in it.
fn open_picker(editor: &mut GrantEditor, provider: SessionProvider, models: &[&str]) {
    select(editor, GrantRow::AddLaunch);
    editor.handle_key(key(KeyCode::Enter));
    let picker = editor
        .launch_picker
        .as_mut()
        .expect("the Add row opens the picker");
    assert!(picker.is_multi(), "the picker is in check-box mode");
    picker.provider = provider;
    picker.custom_provider_index = None;
    picker.models = models
        .iter()
        .map(|model| ((*model).to_string(), (*model).to_string()))
        .collect();
    picker.selected_index = 0;
}

#[test]
fn the_global_grant_starts_from_the_execute_defaults_with_every_default_launch() {
    let editor = global();
    assert_eq!(editor.preset(), ManagerPolicyPreset::Execute);
    assert_eq!(editor.launches(), default_grant_launches().as_slice());
    assert!(
        editor
            .launches()
            .iter()
            .all(|launch| launch.effort.is_none())
    );
    assert_eq!(editor.policy(), &default_project_policy());
    assert!(editor.validate().is_ok());
    assert_eq!(
        editor.rows().len(),
        2 + CAPABILITIES.len() + 4 + 1 + default_grant_launches().len() + 1
    );
    assert!(
        editor.summary().starts_with("Execute · 8 capabilities"),
        "{}",
        editor.summary()
    );
}
#[test]
fn the_preset_row_cycles_observe_execute_full_and_resets_what_they_own() {
    let mut editor = global();
    select(&mut editor, GrantRow::Preset);
    // Execute -> Full project control.
    press(&mut editor, 'l');
    assert_eq!(editor.preset(), ManagerPolicyPreset::FullProjectControl);
    assert_eq!(editor.policy().capabilities.len(), CAPABILITIES.len());
    assert!(editor.policy().allow_create_groups);
    // Full -> Observe (wraps): watches, no capabilities, no creation allowance.
    press(&mut editor, 'l');
    assert_eq!(editor.preset(), ManagerPolicyPreset::Observe);
    assert!(editor.policy().capabilities.is_empty());
    assert_eq!(editor.policy().max_created_sessions, 0);
    assert!(!editor.policy().allow_create_groups);
    // Observe -> Execute with l, and h steps back the other way.
    press(&mut editor, 'l');
    assert_eq!(editor.preset(), ManagerPolicyPreset::Execute);
    press(&mut editor, 'h');
    assert_eq!(editor.preset(), ManagerPolicyPreset::Observe);
}

#[test]
fn toggling_capabilities_edits_the_draft_and_marks_it_custom() {
    let mut editor = global();
    let deploy = capability_index(ManagerCapabilityV2::Deploy);
    select(&mut editor, GrantRow::Capability(deploy));
    assert_eq!(editor.value(GrantRow::Capability(deploy)), "[ ]");
    assert_eq!(press(&mut editor, ' '), GrantKey::Handled);
    assert_eq!(editor.value(GrantRow::Capability(deploy)), "[x]");
    assert!(
        editor
            .policy()
            .capabilities
            .contains(&ManagerCapabilityV2::Deploy)
    );
    assert_eq!(editor.preset(), ManagerPolicyPreset::Custom);
    press(&mut editor, ' ');
    assert_eq!(editor.preset(), ManagerPolicyPreset::Execute);
}

#[test]
fn dropping_topology_also_drops_group_creation_the_daemon_would_refuse() {
    let mut editor = global();
    select(&mut editor, GrantRow::Preset);
    press(&mut editor, 'l'); // Full: allow_create_groups on
    assert!(editor.policy().allow_create_groups);
    let topology = capability_index(ManagerCapabilityV2::Topology);
    select(&mut editor, GrantRow::Capability(topology));
    press(&mut editor, ' ');
    assert!(!editor.policy().allow_create_groups);
    assert!(editor.validate().is_ok());
}

#[test]
fn numbers_type_in_place_and_stay_inside_the_daemon_bounds() {
    let mut editor = global();
    select(&mut editor, GrantRow::Sessions);
    for ch in "24".chars() {
        press(&mut editor, ch);
    }
    assert_eq!(editor.policy().max_created_sessions, 24);
    assert_eq!(editor.typed(), "24");
    // 1025 is past the bound: the keystroke is refused and the value stays.
    select(&mut editor, GrantRow::Sessions);
    for ch in "1025".chars() {
        press(&mut editor, ch);
    }
    assert_eq!(editor.policy().max_created_sessions, 102);
    assert_eq!(
        editor.error.as_deref(),
        Some("Sessions must be 0-1024"),
        "the refusal names the bound"
    );
    // Active concurrency never reaches 0.
    select(&mut editor, GrantRow::Active);
    press(&mut editor, '0');
    assert_eq!(
        editor.policy().max_active_sessions,
        4,
        "0 is below the minimum"
    );
    press(&mut editor, '9');
    assert_eq!(editor.policy().max_active_sessions, 9);
    editor.handle_key(key(KeyCode::Backspace));
    assert_eq!(editor.policy().max_active_sessions, 1);
    // h/l step the value.
    press(&mut editor, 'l');
    assert_eq!(editor.policy().max_active_sessions, 2);
    select(&mut editor, GrantRow::Containers);
    press(&mut editor, '0');
    press(&mut editor, 'h');
    assert_eq!(editor.policy().max_created_containers, 0, "clamped at 0");
}

#[test]
fn the_spend_ceiling_steps_from_uncapped_and_back() {
    let mut editor = global();
    select(&mut editor, GrantRow::Spend);
    assert_eq!(editor.value(GrantRow::Spend), "uncapped");
    press(&mut editor, 'l');
    assert_eq!(editor.value(GrantRow::Spend), "$5");
    press(&mut editor, 'l');
    assert_eq!(editor.value(GrantRow::Spend), "$10");
    press(&mut editor, 'h');
    press(&mut editor, 'h');
    assert_eq!(editor.value(GrantRow::Spend), "uncapped");
    for ch in "12.5".chars() {
        press(&mut editor, ch);
    }
    assert_eq!(editor.policy().max_spend_usd, Some(12.5));
    assert!(editor.validate().is_ok());
}

#[test]
fn a_global_grant_needs_a_launch_and_names_the_row_to_fix() {
    let mut editor = global();
    for _ in 0..default_grant_launches().len() {
        select(&mut editor, GrantRow::Launch(0));
        press(&mut editor, 'x');
    }
    assert!(editor.launches().is_empty());
    let (row, message) = editor.validate().unwrap_err();
    assert_eq!(row, GrantRow::AddLaunch);
    assert!(message.contains("at least one launch"), "{message}");
    open_picker(
        &mut editor,
        SessionProvider::Bedrock,
        &["us.anthropic.claude-opus-5-5"],
    );
    press(&mut editor, ' ');
    editor.handle_key(key(KeyCode::Enter));
    assert!(!editor.picker_open());
    assert_eq!(
        editor.launches(),
        &[launch(
            SessionProvider::Bedrock,
            "us.anthropic.claude-opus-5-5",
            None
        )]
    );
    assert!(editor.validate().is_ok());
}

#[test]
fn a_managers_launches_fold_into_its_policy_but_the_globals_stay_beside_it() {
    let mut manager = manager();
    assert!(
        manager.finish().allowed_launches.is_empty(),
        "a new PM starts with none"
    );
    open_picker(&mut manager, SessionProvider::Codex, &["gpt-6-astra"]);
    press(&mut manager, ' ');
    manager.handle_key(key(KeyCode::Enter));
    assert_eq!(
        manager.finish().allowed_launches,
        vec![launch(SessionProvider::Codex, "gpt-6-astra", None)]
    );
    assert!(manager.validate().is_ok(), "a PM may hold no launches");

    let global = global();
    assert!(global.finish().allowed_launches.is_empty());
    assert_eq!(global.launches().len(), default_grant_launches().len());
}

/// #4353: the picker lists every listed model checked; unchecking removes
/// it, checking another adds it with no pinned effort, a still-checked
/// legacy pinned entry is kept as it is, and Esc closes it unchanged.
#[test]
fn the_check_box_picker_adds_and_removes_models_and_keeps_legacy_entries() {
    let legacy = launch(SessionProvider::Claude, "claude-opus-5-5", Some("xhigh"));
    let sonnet = launch(SessionProvider::Claude, "claude-sonnet-5-5", None);
    let mut editor =
        GrantEditor::for_global(default_project_policy(), vec![legacy.clone(), sonnet]);
    assert_eq!(
        editor.label(GrantRow::Launch(0)),
        "Claude claude-opus-5-5 · pinned xhigh (legacy)"
    );
    open_picker(
        &mut editor,
        SessionProvider::Claude,
        &["claude-opus-5-5", "claude-sonnet-5-5", "claude-haiku-5"],
    );
    let picker = editor.launch_picker.as_ref().unwrap();
    assert!(picker.is_checked("claude-opus-5-5"));
    assert!(picker.is_checked("claude-sonnet-5-5"));
    assert!(!picker.is_checked("claude-haiku-5"));
    // Esc: nothing changes.
    editor.handle_key(key(KeyCode::Esc));
    assert!(!editor.picker_open());
    assert_eq!(editor.launches().len(), 2);
    // Uncheck sonnet, check haiku, apply.
    open_picker(
        &mut editor,
        SessionProvider::Claude,
        &["claude-opus-5-5", "claude-sonnet-5-5", "claude-haiku-5"],
    );
    press(&mut editor, '2');
    press(&mut editor, '3');
    assert_eq!(editor.handle_key(key(KeyCode::Enter)), GrantKey::Handled);
    assert_eq!(
        editor.launches(),
        &[
            legacy,
            launch(SessionProvider::Claude, "claude-haiku-5", None)
        ]
    );
    // The picker asks the host to refresh its provider from discovery.
    assert_eq!(
        editor.take_discovery_request(),
        Some(SessionProvider::Claude)
    );
}

/// #4353: Max effort inherits the live setting (shown beside "inherit") or
/// takes an explicit level, saved with the grant and kept across presets.
#[test]
fn max_effort_inherits_the_setting_or_saves_an_override() {
    let mut editor = global();
    editor.set_inherited_max_effort(Some("high".into()));
    assert_eq!(editor.value(GrantRow::MaxEffort), "inherit (high)");
    select(&mut editor, GrantRow::MaxEffort);
    press(&mut editor, 'h');
    assert_eq!(editor.value(GrantRow::MaxEffort), "ultra");
    assert_eq!(editor.finish().max_effort.as_deref(), Some("ultra"));
    press(&mut editor, 'l');
    assert_eq!(editor.finish().max_effort, None);
    press(&mut editor, 'l');
    press(&mut editor, 'l');
    assert_eq!(editor.finish().max_effort.as_deref(), Some("medium"));
    assert!(
        editor.summary().ends_with("max effort medium"),
        "{}",
        editor.summary()
    );
    assert!(editor.validate().is_ok());
    editor.apply_preset(ManagerPolicyPreset::Observe);
    assert_eq!(editor.finish().max_effort.as_deref(), Some("medium"));
    // A seat running above the ceiling is flagged.
    editor.require_seat_launch(Some(launch(
        SessionProvider::Claude,
        "claude-opus-5-5",
        Some("xhigh"),
    )));
    assert!(
        editor
            .warnings()
            .iter()
            .any(|line| line.contains("above Max effort medium")),
        "{:?}",
        editor.warnings()
    );
}

/// #4362: the seat's own launch cannot leave the grant: x on its row and
/// unchecking it in the picker are refused, and the sent list holds it.
#[test]
fn the_seat_launch_stays_granted() {
    let seat = launch(
        SessionProvider::Bedrock,
        "us.anthropic.claude-opus-5-5",
        Some("high"),
    );
    let mut editor = global();
    editor.require_seat_launch(Some(seat.clone()));
    let index = editor
        .launches()
        .iter()
        .position(|entry| entry.allows(&seat))
        .expect("the seat launch is listed");
    assert!(editor.label(GrantRow::Launch(index)).ends_with("this seat"));
    select(&mut editor, GrantRow::Launch(index));
    press(&mut editor, 'x');
    assert_eq!(editor.error.as_deref(), Some(SEAT_LAUNCH_KEPT));
    assert!(
        editor
            .finish_launches()
            .iter()
            .any(|entry| entry.allows(&seat))
    );
    open_picker(&mut editor, SessionProvider::Bedrock, &[&seat.model]);
    press(&mut editor, ' ');
    editor.handle_key(key(KeyCode::Enter));
    assert_eq!(editor.error.as_deref(), Some(SEAT_LAUNCH_KEPT));
    assert!(
        editor
            .finish_launches()
            .iter()
            .any(|entry| entry.allows(&seat))
    );
}

#[test]
fn warnings_flag_a_grant_that_cannot_work_without_blocking_it() {
    let mut editor = global();
    select(&mut editor, GrantRow::Sessions);
    press(&mut editor, '0');
    let warnings = editor.warnings();
    assert!(
        warnings.iter().any(|line| line.contains("0 allowance")),
        "{warnings:?}"
    );
    assert!(editor.validate().is_ok());
}

#[test]
fn escape_leaves_and_unrelated_keys_are_left_to_the_caller() {
    let mut editor = global();
    assert_eq!(editor.handle_key(key(KeyCode::Esc)), GrantKey::Leave);
    assert_eq!(press(&mut editor, 'z'), GrantKey::Ignored);
    assert_eq!(
        editor.handle_key(KeyEvent::new(KeyCode::Char('l'), KeyModifiers::CONTROL)),
        GrantKey::Ignored
    );
}

#[test]
fn no_key_sequence_builds_a_grant_the_daemon_would_refuse() {
    // A deterministic walk over every editing key (the picker included): the
    // draft is valid by construction after each one, so a submit never meets
    // a daemon refusal.
    let keys = [
        KeyCode::Char('j'),
        KeyCode::Char('k'),
        KeyCode::Char('h'),
        KeyCode::Char('l'),
        KeyCode::Char(' '),
        KeyCode::Char('x'),
        KeyCode::Char('0'),
        KeyCode::Char('1'),
        KeyCode::Char('5'),
        KeyCode::Char('9'),
        KeyCode::Char('.'),
        KeyCode::Char('g'),
        KeyCode::Char('G'),
        KeyCode::Enter,
        KeyCode::Tab,
        KeyCode::Esc,
        KeyCode::Backspace,
    ];
    let mut seed = 0x2237_u64;
    for mut editor in [global(), manager()] {
        for _ in 0..4000 {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            let pick = (seed >> 33) as usize % keys.len();
            editor.handle_key(key(keys[pick]));
            let policy = editor.finish();
            assert_eq!(policy.validate(), Ok(()), "after {pick}: {policy:?}");
        }
    }
}

fn type_spend(text: &str) -> GrantEditor {
    let mut editor = global();
    select(&mut editor, GrantRow::Spend);
    for ch in text.chars() {
        press(&mut editor, ch);
    }
    editor
}

#[test]
fn typing_half_a_dollar_submits_fifty_cents() {
    for text in ["0.50", ".5", "0.5"] {
        let editor = type_spend(text);
        assert_eq!(
            editor.finish().max_spend_usd,
            Some(0.5),
            "{text} is fifty cents"
        );
        assert_eq!(editor.value(GrantRow::Spend), format!("${text}"));
        assert_eq!(editor.error, None, "{text} raises no error");
    }
}

#[test]
fn decimal_prefixes_wait_in_the_edit_buffer_until_a_value_is_complete() {
    let mut editor = type_spend("0");
    assert_eq!(editor.typed(), "0");
    assert_eq!(
        editor.policy().max_spend_usd,
        default_project_policy().max_spend_usd
    );
    press(&mut editor, '.');
    assert_eq!(editor.typed(), "0.");
    assert_eq!(editor.value(GrantRow::Spend), "$0.");
    press(&mut editor, '2');
    press(&mut editor, '5');
    assert_eq!(editor.finish().max_spend_usd, Some(0.25));
    // A third decimal and a second point are refused.
    press(&mut editor, '9');
    press(&mut editor, '.');
    assert_eq!(editor.typed(), "0.25");
    // Moving off the row shows the value with its cents.
    select(&mut editor, GrantRow::Active);
    assert_eq!(editor.value(GrantRow::Spend), "$0.25");
}

#[test]
fn whole_dollar_spend_still_types_and_shows_bare() {
    let editor = type_spend("12");
    assert_eq!(editor.finish().max_spend_usd, Some(12.0));
    let mut editor = editor;
    select(&mut editor, GrantRow::Active);
    assert_eq!(editor.value(GrantRow::Spend), "$12");
}
