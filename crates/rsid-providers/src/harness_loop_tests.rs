use super::*;

const APPROVED_MODELS: [&str; 6] = [
    "z-ai/glm-5.3-flash",
    "z-ai/glm-5.3-flashx",
    "deepseek/deepseek-v4.1-flash",
    "qwen/qwen3.8-flash",
    "qwen/qwen3-coder-next",
    "minimax/minimax-m3",
];

fn route_refusal(
    model: Option<&str>,
    route: impl Fn(&str) -> OpenRouterRoute,
    price: impl Fn(&str) -> Option<ModelPrice>,
    keyed: bool,
) -> Option<RouteRefusal> {
    catalog::shipped()
        .select(model, |p| {
            price(&p.model).map(|v| (v, PriceBasis::Documented))
        })
        .and_then(|s| {
            s.route
                .preflight(&s.profile.model, route(&s.profile.model), keyed)
        })
        .err()
}

fn price(input: f64, output: f64) -> Option<ModelPrice> {
    rsid_store::model_control::price_for_model(APPROVED_MODELS[0]).map(|known| ModelPrice {
        input_per_mtok: input,
        output_per_mtok: output,
        ..known
    })
}

#[test]
fn only_an_approved_inexpensive_id_on_the_operators_route_launches_9667() {
    let cheap = |_: &str| price(0.1, 0.4);
    let code = |model: Option<&str>| {
        route_refusal(model, |_| OpenRouterRoute::Harness, cheap, true).map(|refused| refused.code)
    };
    for blank in [None, Some(""), Some("  ")] {
        assert_eq!(code(blank), Some("harness_model_required"));
    }
    for official in [
        "claude-opus-5-5",
        "gpt-6-sol",
        "anthropic/claude-sonnet-5",
        "openai/gpt-6-sol",
        "openrouter/anthropic/claude-sonnet-5",
    ] {
        assert_eq!(
            code(Some(official)),
            Some("harness_model_not_approved"),
            "{official}"
        );
    }
    // #9667: a known low price approves nothing: the last id has a shipped price.
    for unlisted in [
        "mystery-model",
        "vendor/model",
        "openrouter/z-ai/glm-5.3-flash",
        " z-ai/glm-5.3-flash",
        "deepseek/deepseek-v4.1-flash-1017",
    ] {
        assert_eq!(
            code(Some(unlisted)),
            Some("harness_model_not_approved"),
            "{unlisted}"
        );
    }
    let with = |id, route, price: Option<ModelPrice>, keyed| {
        route_refusal(Some(id), |_| route, |_| price, keyed).map(|refused| refused.code)
    };
    for id in APPROVED_MODELS {
        let shipped = rsid_store::model_control::call_bound_price(id);
        assert_eq!(
            with(id, OpenRouterRoute::Harness, shipped, true),
            None,
            "{id}"
        );
        assert_eq!(
            with(id, OpenRouterRoute::Harness, shipped, false),
            Some("harness_credential_missing")
        );
        assert_eq!(
            with(id, OpenRouterRoute::CodexCli, shipped, true),
            Some("harness_route_disabled")
        );
        let unknown = route_refusal(Some(id), |_| OpenRouterRoute::Harness, |_| None, true)
            .expect("unknown price refused");
        assert_eq!(unknown.code, "harness_price_unknown");
        assert_eq!(
            unknown.detail,
            format!("`{id}` has no known price, so its spend cannot be bounded")
        );
        for dear in [price(0.51, 0.4), price(0.1, 1.51)] {
            let high = route_refusal(Some(id), |_| OpenRouterRoute::Harness, |_| dear, true)
                .expect("high price refused");
            assert_eq!(high.code, "harness_price_too_high");
            assert_eq!(
                high.detail,
                format!("`{id}` now costs more than an approved Harness model may")
            );
        }
    }
}

#[test]
fn the_host_must_enforce_a_fence_it_can_build_9667() {
    let code = |mode, abi| fence_refusal(mode, abi).map(|refused| refused.code);
    for mode in [WorkerFsIsolationMode::Off, WorkerFsIsolationMode::Probe] {
        assert_eq!(code(mode, Some(9)), Some("harness_fence_required"));
    }
    for abi in [None, Some(3), Some(8)] {
        assert_eq!(
            code(WorkerFsIsolationMode::Enforce, abi),
            Some("harness_fence_unsupported")
        );
    }
    assert_eq!(
        code(WorkerFsIsolationMode::Enforce, Some(9)).is_none(),
        cfg!(target_os = "linux")
    );
}

#[test]
fn an_option_no_later_turn_could_keep_is_refused_9667() {
    let detail = |prompt, window| undurable_option(prompt, window).map(|refused| refused.detail);
    assert_eq!(detail(None, None), None);
    assert_eq!(detail(Some(" \n"), None), None);
    assert!(detail(Some("be terse"), None).is_some_and(|text| text.contains("`system_prompt`")));
    assert!(
        detail(None, Some(64_000)).is_some_and(|text| text.contains("`configured_context_window`"))
    );
}

#[test]
fn a_test_build_reaches_only_a_loopback_server_9667() {
    assert!(endpoint::loopback("http://127.0.0.1:4010/api/v1").is_some());
    for refused in [
        "https://openrouter.example.invalid/api/v1",
        "http://10.0.0.8/api/v1",
        "http://localhost:4010/v1",
        "http://127.0.0.1.example.invalid/v1",
        "https://127.0.0.1:4010/v1",
        "",
    ] {
        assert_eq!(endpoint::loopback(refused), None, "{refused}");
    }
}

#[cfg(target_os = "linux")]
struct Unprobed;

#[cfg(target_os = "linux")]
#[async_trait]
impl crate::vault::check::CredentialProbe for Unprobed {
    async fn probe(
        &self,
        _slot: crate::vault::Slot,
        _secret: &crate::vault::secret::SecretString,
    ) -> crate::vault::check::ProbeOutcome {
        crate::vault::check::ProbeOutcome::Unsupported
    }
}

#[cfg(target_os = "linux")]
thread_local! {
    static KEY_READS: std::cell::RefCell<Option<Vec<String>>> =
        const { std::cell::RefCell::new(None) };
}

// #9667: while this thread records, every variable a vault asks for holds a decoy; otherwise it is the real one.
#[cfg(target_os = "linux")]
fn recording_vault() -> crate::vault::VaultHandle {
    let env = |name: &str| {
        KEY_READS
            .with_borrow_mut(|reads| {
                reads.as_mut().map(|reads| {
                    reads.push(name.to_owned());
                    "decoy-key-9667".to_owned()
                })
            })
            .or_else(|| rsi_common::identity::env_var(name).ok())
    };
    crate::vault::VaultHandleBuilder::new(Arc::default())
        .env(env)
        .probe(Arc::new(Unprobed))
        .open()
        .expect("a file-less vault")
}

// #9671: pin each shipped profile's limits to what ed6c114ba58b68d4cc40a49dfb4494aa67db7e02 gave each model:
// #9671: context_tokens from provider_capabilities::resolve_fresh_context_budget (REPOSITORY_MODEL_FALLBACKS rows "glm" 128_000, "deepseek-v4.1" 1_000_000, "qwen3-coder-next" 262_144, "minimax" 100_000; qwen3.8-flash via DEFAULT_CONTEXT_WINDOW_TOKENS 128_000);
// #9671: compact_tokens from OPENROUTER_CONTEXT_BUDGET_TOKENS_DEFAULT (128_000); iterations from HARNESS_MAX_ITERATIONS_PER_TURN_DEFAULT (150);
// #9671: output_tokens from DEFAULT_CALL_MAX_OUTPUT_TOKENS (8_192); recovery_output_tokens from FINAL_ANSWER_RETRY_MAX_TOKENS (32_768);
// #9671: tool_output_bytes from MAX_TOOL_OUTPUT_BYTES (65_536); prices from rsid-config model_control::cost::PRICES.
#[test]
fn shipped_profile_limits_match_baseline_ed6c114ba5_9671() {
    let catalog = catalog::shipped();
    assert_eq!(catalog.menu().len(), APPROVED_MODELS.len());
    let expected_context = [
        ("z-ai/glm-5.3-flash", 128_000_u64),
        ("z-ai/glm-5.3-flashx", 128_000_u64),
        ("deepseek/deepseek-v4.1-flash", 1_000_000_u64),
        ("qwen/qwen3.8-flash", 128_000_u64),
        ("qwen/qwen3-coder-next", 262_144_u64),
        ("minimax/minimax-m3", 100_000_u64),
    ];
    for (model, context_tokens) in expected_context {
        let selected = catalog
            .select(Some(model), Profile::price)
            .unwrap_or_else(|e| panic!("{model}: {e}"));
        let p = selected.profile;
        assert_eq!(p.context_tokens, context_tokens, "{model}");
        assert_eq!(
            p.context_tokens,
            crate::provider_capabilities::resolve_fresh_context_budget(
                SessionProvider::Harness,
                model,
                None,
            )
            .active_tokens,
            "{model}"
        );
        assert_eq!(
            p.compact_tokens,
            crate::config::OPENROUTER_CONTEXT_BUDGET_TOKENS_DEFAULT,
            "{model}"
        );
        assert_eq!(
            p.iterations,
            crate::config::HARNESS_MAX_ITERATIONS_PER_TURN_DEFAULT,
            "{model}"
        );
        assert_eq!(p.output_tokens, 8_192, "{model}");
        assert_eq!(
            u64::from(p.recovery_output_tokens),
            rsid_harness::agent_loop::max_call_output_tokens(None, None),
            "{model}"
        );
        assert_eq!(p.recovery_output_tokens, 32_768, "{model}");
        assert_eq!(p.tool_output_bytes, 64 * 1024, "{model}");
        assert_eq!(
            Some(selected.price.0),
            rsid_store::model_control::price_for_model(model),
            "{model}"
        );
    }
}

#[cfg(target_os = "linux")]
mod fenced {
    use super::*;
    use crate::worker_isolation::{ScopedChildren, host_tool_fence_with};
    use rsi_common::harness_tool_policy::HarnessToolPolicy;
    use rsi_common::worker_fs_isolation::HostAnchors;
    use rsid_leaf::worker_fs_isolation::{host::SandboxFsFacts, landlock};
    use std::path::PathBuf;

    // #9667: opens the path it is given with no check of its own, so only the fence can refuse it.
    struct Unchecked;

    #[async_trait]
    impl HarnessTool for Unchecked {
        fn name(&self) -> &str {
            "unchecked_read"
        }
        fn description(&self) -> &str {
            "read any path"
        }
        fn parameters_json(&self) -> &str {
            r#"{"type":"object","required":["path"],"properties":{"path":{"type":"string"}}}"#
        }
        async fn execute(&self, args: serde_json::Value, _working_dir: &Path) -> ToolResult {
            match std::fs::read_to_string(args["path"].as_str().unwrap_or_default()) {
                Ok(output) => ToolResult {
                    success: true,
                    output,
                    error_msg: None,
                },
                Err(error) => refused_result(format!("{:?}", error.kind())),
            }
        }
    }

    fn shipped_profile() -> &'static Profile {
        static SHIPPED: std::sync::LazyLock<catalog::Catalog> =
            std::sync::LazyLock::new(catalog::shipped);
        SHIPPED
            .select(Some(APPROVED_MODELS[0]), Profile::price)
            .unwrap()
            .profile
    }

    fn tools(home: &Path, sandbox: &Path, policy: HarnessToolPolicy) -> FencedTools {
        let anchors = HostAnchors {
            home: home.to_path_buf(),
            data_dir: home.join(".rsi-seed"),
            sandbox_base: home.join(".rsi-seed/sandboxes"),
            xdg_runtime_dir: None,
            build_volume: None,
            target_pool_root: None,
            claude_config_dir: None,
            codex_home: None,
            daemon_state_dir: None,
        };
        let facts = SandboxFsFacts {
            working_dir: sandbox.to_path_buf(),
            ..SandboxFsFacts::default()
        };
        let fence = host_tool_fence_with(
            InProcessRoute::Harness,
            None,
            &anchors,
            &facts,
            &[],
            ScopedChildren::PreExec,
        )
        .expect("fence");
        let mut tools = file_tools(shipped_profile());
        tools.push(Arc::new(Unchecked));
        FencedTools {
            output_bytes: shipped_profile().tool_output_bytes,
            tools,
            fence,
            policy: ToolPolicyRuntime::new(policy),
            session_id: None,
            bearer: None,
            in_flight: Arc::new(()),
        }
    }

    fn fixture() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let dir = tempfile::Builder::new()
            .prefix("harness-loop-9667")
            .tempdir_in("/tmp")
            .expect("scratch");
        let home = std::fs::canonicalize(dir.path())
            .expect("root")
            .join("home");
        let sandbox = home.join(".rsi-seed/sandboxes/worker");
        std::fs::create_dir_all(&sandbox).expect("sandbox");
        std::fs::write(home.join("outside.txt"), "outside\n").expect("outside");
        std::fs::write(sandbox.join("inside.txt"), "inside\n").expect("inside");
        (dir, home, sandbox)
    }

    async fn call(
        tools: &FencedTools,
        sandbox: &Path,
        name: &str,
        args: serde_json::Value,
    ) -> ToolResult {
        let (events, _rx) = mpsc::channel(8);
        tools
            .execute(name, args, sandbox, &CancellationToken::new(), events)
            .await
    }

    #[tokio::test]
    async fn every_registered_tool_runs_on_the_fenced_thread_9667() {
        if landlock::kernel_abi().unwrap_or(0) < 3 {
            return;
        }
        let (_dir, home, sandbox) = fixture();
        let tools = tools(&home, &sandbox, HarnessToolPolicy::default());
        let read = |path: PathBuf| serde_json::json!({ "path": path });
        let inside = call(
            &tools,
            &sandbox,
            "unchecked_read",
            read(sandbox.join("inside.txt")),
        )
        .await;
        assert_eq!(
            (inside.success, inside.output.as_str()),
            (true, "inside\n"),
            "{inside:?}"
        );
        let outside = call(
            &tools,
            &sandbox,
            "unchecked_read",
            read(home.join("outside.txt")),
        )
        .await;
        assert_eq!(outside.error_msg.as_deref(), Some("PermissionDenied"));
        assert_eq!(Arc::strong_count(&tools.in_flight), 1);
    }

    #[tokio::test]
    async fn only_file_tools_exist_and_the_operator_policy_narrows_them_9667() {
        if landlock::kernel_abi().unwrap_or(0) < 3 {
            return;
        }
        let (_dir, home, sandbox) = fixture();
        let names: Vec<_> = file_tools(shipped_profile())
            .iter()
            .map(|t| t.name().to_owned())
            .collect();
        assert_eq!(
            names,
            [
                "read_file",
                "write_file",
                "file_edit",
                "apply_patch",
                "list_files",
                "grep",
                "glob"
            ]
        );
        let policy = HarnessToolPolicy {
            denied_tools: vec!["write_file".into()],
            ..HarnessToolPolicy::default()
        };
        let tools = tools(&home, &sandbox, policy);
        assert!(!tools.specs().iter().any(|spec| spec.name == "write_file"));
        let denied = call(
            &tools,
            &sandbox,
            "write_file",
            serde_json::json!({ "path": "made.txt", "content": "x" }),
        )
        .await;
        assert!(!denied.success && !sandbox.join("made.txt").exists());
        for absent in ["shell", "exec_command", "web_fetch", "rsi_control_spawn"] {
            let refused = call(&tools, &sandbox, absent, serde_json::json!({})).await;
            assert!(
                refused
                    .error_msg
                    .as_deref()
                    .is_some_and(|text| text.starts_with("Unknown tool: ")),
                "{absent}: {refused:?}"
            );
        }
        assert!(tools.admit_hosted_call("web_search").is_err());
    }

    // #9667: stands in for write_file, with blocking I/O that outlasts the caller.
    struct SlowWrite;

    #[async_trait]
    impl HarnessTool for SlowWrite {
        fn name(&self) -> &str {
            "write_file"
        }
        fn description(&self) -> &str {
            "write slowly"
        }
        fn parameters_json(&self) -> &str {
            r#"{"type":"object"}"#
        }
        async fn execute(&self, _args: serde_json::Value, working_dir: &Path) -> ToolResult {
            let dir = working_dir.to_path_buf();
            for part in ["started", "finished"] {
                let path = dir.join(part);
                let wrote = tokio::task::spawn_blocking(move || {
                    if part == "finished" {
                        std::thread::sleep(std::time::Duration::from_millis(400));
                    }
                    std::fs::write(path, part)
                })
                .await;
                if !matches!(wrote, Ok(Ok(()))) {
                    return refused_result(format!("{wrote:?}"));
                }
            }
            ToolResult {
                success: true,
                output: "done".into(),
                error_msg: None,
            }
        }
    }

    fn finished(process: &HarnessProcess) -> bool {
        process.is_finished()
    }

    async fn until(what: &str, mut probe: impl FnMut() -> bool) {
        for _ in 0..1_000 {
            if probe() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        panic!("timed out waiting for {what}");
    }

    #[tokio::test]
    async fn a_turn_owns_a_started_write_until_its_io_ends_9667() {
        if landlock::kernel_abi().unwrap_or(0) < 3 {
            return;
        }
        for cancelled in [true, false] {
            let (_dir, home, sandbox) = fixture();
            let mut tools = tools(&home, &sandbox, HarnessToolPolicy::default());
            tools.tools = vec![Arc::new(SlowWrite)];
            let in_flight = Arc::clone(&tools.in_flight);
            let cancel = CancellationToken::new();
            let (task_cancel, dir) = (cancel.clone(), sandbox.clone());
            let task_handle = tokio::spawn(async move {
                let (events, _rx) = mpsc::channel(8);
                let _ = tools
                    .execute(
                        "write_file",
                        serde_json::json!({}),
                        &dir,
                        &task_cancel,
                        events,
                    )
                    .await;
            });
            let mut process = HarnessProcess {
                task_handle,
                cancel,
                launch_invocation_id: Uuid::nil(),
                in_flight,
            };
            let (started, done) = (sandbox.join("started"), sandbox.join("finished"));
            until("the write to start", || started.exists()).await;
            if cancelled {
                process.interrupt().expect("interrupt");
            } else {
                process.kill().await.expect("kill");
                until("the task to end", || process.task_handle.is_finished()).await;
            }
            assert!(!finished(&process), "the write still runs");
            until("the turn to let go", || finished(&process)).await;
            assert_eq!(
                std::fs::read_to_string(&done).expect("the whole write"),
                "finished",
                "settled before its write ended (cancelled={cancelled})"
            );
        }
    }

    #[tokio::test]
    async fn a_cancelled_turn_starts_no_write_9667() {
        if landlock::kernel_abi().unwrap_or(0) < 3 {
            return;
        }
        let (_dir, home, sandbox) = fixture();
        let tools = tools(&home, &sandbox, HarnessToolPolicy::default());
        let (events, _rx) = mpsc::channel(8);
        let cancel = CancellationToken::new();
        cancel.cancel();
        let result = tools
            .execute(
                "write_file",
                serde_json::json!({ "path": "late.txt", "content": "x" }),
                &sandbox,
                &cancel,
                events,
            )
            .await;
        assert!(!result.success && !sandbox.join("late.txt").exists());
    }

    async fn permit() -> AdmissionPermit {
        let store = Arc::new(rsid_core::store_lock::Mutex::new(
            rsid_store::store::Store::open_in_memory().expect("store"),
        ));
        let facts = crate::launch_admission::LaunchAdmissionFacts {
            session_id: Uuid::new_v4(),
            provider: SessionProvider::Harness,
            resolved_project_id: None,
            trigger: "test",
            parent_invocation_id: None,
            retry_of_invocation_id: None,
        };
        let mut config = LaunchConfig::for_query("hello");
        config.model = Some(APPROVED_MODELS[0].into());
        let request = crate::launch_admission::launch_admission_request(&config, &facts);
        let bus = Arc::new(crate::bus::EventBus::new(16));
        match rsid_store::model_control::admit_launch_invocation_with_facts(
            &store, request, &bus, None, None,
        )
        .await
        .expect("admission")
        {
            rsid_store::model_control::AdmissionDecision::Admitted(permit) => permit,
            other => panic!("no permit: {other:?}"),
        }
    }

    // #9667: an approved id can name a vendor with a key slot of its own; a test build reads neither that key nor OpenRouter's.
    #[tokio::test]
    async fn preparing_a_turn_resolves_no_credential_in_a_test_build_9667() {
        if landlock::kernel_abi().unwrap_or(0) < MIN_LANDLOCK_ABI {
            return;
        }
        assert!(crate::vault::install_global(recording_vault()).is_ok());
        let home = tempfile::tempdir().unwrap();
        // #9680: the store is read only through a private home.
        std::fs::set_permissions(
            home.path(),
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        )
        .unwrap();
        keys::initialize(home.path(), home.path(), true).unwrap();
        // #9667: an execution scratch is refused on a memory filesystem, which /tmp can be.
        let sandbox = tempfile::tempdir_in("/var/tmp").expect("sandbox");
        let runtime = RuntimeConfig::from_config(&crate::config::Config::from_env());
        let scratch =
            rsid_store::sandbox::execution_scratch::SandboxExecutionScratch::prepare_for_test(
                sandbox.path(),
            )
            .expect("scratch");
        let permit = permit().await;
        let mut resolved = Vec::new();
        for model in APPROVED_MODELS {
            let mut config = LaunchConfig::for_query("hello");
            config.model = Some(model.into());
            config.working_dir = Some(sandbox.path().to_path_buf());
            config.execution_scratch = Some(scratch.clone());
            KEY_READS.set(Some(Vec::new()));
            let prepared =
                temp_env::with_var(endpoint::URL_ENV, Some("http://127.0.0.1:9/api/v1"), || {
                    HarnessTurn::prepare(&runtime, &config, permit.clone(), None).map(drop)
                });
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
            let reads = KEY_READS.take().expect("recorded");
            resolved.extend(reads.into_iter().map(|name| (model, name)));
            // #9667: no key is set and no vendor environment variable can supply one.
            {
                let error = prepared.expect_err("no stored key");
                let error = error.to_string();
                assert!(
                    error.contains("harness_credential_missing"),
                    "{model}: {error}"
                );
            }
        }
        assert!(resolved.is_empty(), "{resolved:?}");
    }
}

#[test]
fn invocation_usage_keeps_missing_counts_unknown_and_reported_zero() {
    let price = (price(1.0, 2.0).unwrap(), PriceBasis::Documented);
    let mut usage = TokenUsage::default();
    let missing = call_usage(&usage, price);
    assert_eq!((missing.input_tokens, missing.output_tokens), (None, None));
    usage.reported.prompt = true;
    usage.reported.output = true;
    let zero = call_usage(&usage, price);
    assert_eq!((zero.input_tokens, zero.output_tokens), (Some(0), Some(0)));
}
