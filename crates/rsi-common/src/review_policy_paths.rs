//! The landing review classifier's path table (#2304 slice 3, #4182), shared by
//! the daemon and the static guards (hub #6642 part 2).
//!
//! `rsid-topology`'s `review_policy` re-exports [`ReviewPolicy`], [`Candidate`]
//! and [`classify_paths`]. The table lives here, below both, so the
//! `review-policy-compiled-children` static guard in `rsi-repo-guards` and the
//! `rsid-topology` test of the same name run one implementation of the
//! classifier and of the scan ([`held_compile_scan`]): the guard decides
//! the committed tree without compiling `rsid-topology`, and the test stays in
//! the full QA.
//!
//! The path table is a conservative backstop, not proof that a source has no
//! security implications: a worker's claim that no review is needed is never
//! read.

/// How much review a landing gets. Ordered from least to most strict: a graph
/// that covers a policy also covers every earlier one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ReviewPolicy {
    /// Verification only; no reviewer on the path.
    Ordinary,
    /// A review of what landed follows publication.
    PostLand,
    /// An accepted review of the exact head precedes the enqueue.
    PreMerge,
}

impl ReviewPolicy {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ordinary => "ordinary",
            Self::PostLand => "post_land",
            Self::PreMerge => "pre_merge",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "ordinary" => Some(Self::Ordinary),
            "post_land" => Some(Self::PostLand),
            "pre_merge" => Some(Self::PreMerge),
            _ => None,
        }
    }
}

/// What inspecting a landing candidate found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Candidate {
    /// Provably no classified change.
    Ordinary,
    /// A change that needs `policy`; `why` names the class.
    Requires {
        policy: ReviewPolicy,
        why: &'static str,
    },
    /// Git could not show what the source changes: fail closed.
    Unknown(&'static str),
}

enum Match {
    Prefix(&'static str),
    Exact(&'static str),
    /// A Rust source file whose path contains the fragment.
    RustFileContaining(&'static str),
    /// Any non-prose path (not under `docs/` or `thoughts/`, not Markdown)
    /// containing the fragment. A family name, so it matches the file and
    /// directory forms of a module (`rolling_queue.rs`, `rolling_queue/`) and
    /// any new file, script, crate or client named for the area: a new file in
    /// an authority area is held by default (#4181, #4182).
    Named(&'static str),
    /// A Rust file under the prefix whose name carries a schema version
    /// (`_v` and three digits, as `topology_v129.rs`): the released DDL a
    /// numbered migration calls into (#4187).
    SchemaVersioned(&'static str),
    /// #7800: any path under the prefix except Markdown, whatever its name.
    NonMarkdownUnder(&'static str),
    /// #7800: a data file (`.json`, `.toml`, `.tsv`, `.txt`) under the prefix outside the carve-outs.
    DataUnder {
        prefix: &'static str,
        except: &'static [&'static str],
    },
    // #8657: a rule over what a landing gate run executes or reads, which the shadow lane cannot compare.
    GateRun(&'static Match),
}

struct PathRule {
    policy: ReviewPolicy,
    why: &'static str,
    matcher: Match,
}

/// Documentation and research notes: never a runtime, gate or authority input.
/// A Markdown file the daemon compiles in (role guidance, the worker preamble)
/// is not prose: a `Prefix` or `Exact` rule holds it, since `Named` skips
/// Markdown (#4187).
fn is_prose(path: &str) -> bool {
    path.starts_with("docs/") || path.starts_with("thoughts/") || path.ends_with(".md")
}

/// `_v` followed by three ASCII digits somewhere in `path`.
fn names_a_schema_version(path: &str) -> bool {
    path.as_bytes()
        .windows(5)
        .any(|w| w[0] == b'_' && w[1] == b'v' && w[2..].iter().all(u8::is_ascii_digit))
}

impl PathRule {
    /// Rules are lowercase and match ASCII case-insensitively, so a
    /// `Remote.rs` or `Satellite/` spelling is held like the lowercase one
    /// (#4185).
    fn matches(&self, path: &str) -> bool {
        self.matcher.matches(&path.to_ascii_lowercase())
    }
}

impl Match {
    fn matches(&self, path: &str) -> bool {
        match *self {
            Match::Prefix(prefix) => path.starts_with(prefix),
            Match::Exact(exact) => path == exact,
            Match::RustFileContaining(fragment) => path.ends_with(".rs") && path.contains(fragment),
            Match::Named(fragment) => !is_prose(path) && path.contains(fragment),
            Match::SchemaVersioned(prefix) => {
                path.starts_with(prefix) && path.ends_with(".rs") && names_a_schema_version(path)
            }
            Match::NonMarkdownUnder(prefix) => path.starts_with(prefix) && !path.ends_with(".md"),
            Match::GateRun(inner) => inner.matches(path),
            Match::DataUnder { prefix, except } => {
                path.starts_with(prefix)
                    && !except.iter().any(|carved| path.starts_with(carved))
                    && [".json", ".toml", ".tsv", ".txt"]
                        .iter()
                        .any(|ext| path.ends_with(ext))
            }
        }
    }
}

const fn pre_merge(why: &'static str, matcher: Match) -> PathRule {
    PathRule {
        policy: ReviewPolicy::PreMerge,
        why,
        matcher,
    }
}

const fn gate_run(why: &'static str, matcher: &'static Match) -> PathRule {
    pre_merge(why, Match::GateRun(matcher))
}

const fn post_land(why: &'static str, matcher: Match) -> PathRule {
    PathRule {
        policy: ReviewPolicy::PostLand,
        why,
        matcher,
    }
}

/// Repository paths whose changes need a review beyond verification. Bounded:
/// a new class is a reviewed change to this table and its fixtures. Prefer a
/// family rule (`Named`, or a `Prefix` with no trailing `/`, which matches a
/// module's `.rs` file and its directory) over one exact file, so the area
/// stays held as it grows.
const PATH_RULES: &[PathRule] = &[
    PathRule {
        policy: ReviewPolicy::PostLand,
        why: "changes landed-result auto-close or landing holds",
        matcher: Match::Named("issue_result"),
    },
    // #8826: the closure hold predicate and the topology land's close live in these two families.
    post_land(
        "changes landed-result auto-close or landing holds",
        Match::Named("issue_closure"),
    ),
    post_land(
        "changes landed-result auto-close or landing holds",
        Match::Named("issue_close"),
    ),
    PathRule {
        policy: ReviewPolicy::PostLand,
        why: "changes landing evidence or a landing guard",
        matcher: Match::Named("landing"),
    },
    PathRule {
        policy: ReviewPolicy::PostLand,
        why: "changes gate tooling or a gate baseline",
        matcher: Match::Prefix("tools/"),
    },
    // #7800: the gate itself (AGENTS.md "Landing", #6090) is pre-merge.
    gate_run(
        "changes the landing review classifier or its enforcement",
        &Match::Named("review_policy"),
    ),
    pre_merge(
        "changes the landing review enforcement before enqueue",
        Match::Exact("crates/rsid-topology/src/topology/land.rs"),
    ),
    pre_merge(
        "changes automatic Issue landing authority",
        Match::Named("issue_auto_enqueue"),
    ),
    // #8647: the dispatcher chooses the review route and the reviewers of a run.
    pre_merge(
        "changes which review an auto-dispatched Issue gets",
        Match::Prefix("crates/rsid-topology/src/topology/auto_dispatch"),
    ),
    gate_run(
        "changes the merge queue or queue admission authority",
        &Match::Named("rolling_queue"),
    ),
    gate_run(
        "changes the lander or its landing guard",
        &Match::Named("rolling-land"),
    ),
    gate_run(
        "changes the lander or its landing guard",
        &Match::Prefix("crates/rsi-lander"),
    ),
    gate_run(
        "changes the lander environment or target",
        &Match::Named("lander"),
    ),
    gate_run(
        "changes the scoped verification gate or its receipt",
        &Match::Named("scoped"),
    ),
    gate_run(
        "changes touched-shard test selection",
        &Match::Named("touched-shards"),
    ),
    gate_run(
        "changes touched-shard test selection",
        &Match::Named("touched_shards"),
    ),
    gate_run(
        "changes the repository guards",
        &Match::Prefix("crates/rsi-repo-guards"),
    ),
    gate_run(
        "changes the repository guards",
        &Match::Prefix("scripts/repo-guard"),
    ),
    // #7800: default-deny by reader: every gate data tree, whatever the file.
    gate_run(
        "changes gate tooling, gate data or a gate baseline",
        &Match::NonMarkdownUnder("tools/"),
    ),
    gate_run(
        "changes the test runner or slow-tier configuration",
        &Match::NonMarkdownUnder(".config/"),
    ),
    gate_run(
        "changes the build configuration the gate compiles with",
        &Match::NonMarkdownUnder(".cargo/"),
    ),
    gate_run(
        "changes the job recipes the gate runs",
        &Match::NonMarkdownUnder(crate::identity::PROJECT_CONFIG_DIR_PREFIX),
    ),
    gate_run(
        "changes the toolchain the gate compiles with",
        &Match::Exact("rust-toolchain.toml"),
    ),
    // #7800: scripts/cleanup/ is operational data read only by archive_sessions.sh, not a gate input.
    gate_run(
        "changes data a guard, the selector or the lander reads",
        &Match::DataUnder {
            prefix: "scripts/",
            except: &["scripts/cleanup/"],
        },
    ),
    // #7800: modules compiled into the guards or the lander from other crates.
    gate_run(
        "changes the daemon source inventory and seeder rules the guards read",
        &Match::Prefix("crates/rsi-common/src/daemon_sources"),
    ),
    gate_run(
        "changes the target-reclaim policy its guard reads",
        &Match::Prefix("crates/rsid-core/src/target_reclaim"),
    ),
    gate_run(
        "changes code compiled into the lander or the guards",
        &Match::Prefix("crates/rsi-common/src/agent_jobs"),
    ),
    gate_run(
        "changes code compiled into the lander or the guards",
        &Match::Prefix("crates/rsi-common/src/agent_coordination"),
    ),
    gate_run(
        "changes code compiled into the lander or the guards",
        &Match::Prefix("crates/rsi-common/src/agent_deploy"),
    ),
    gate_run(
        "changes code compiled into the lander or the guards",
        &Match::Prefix("crates/rsi-common/src/agent_landing_candidate"),
    ),
    gate_run(
        "changes code compiled into the lander or the guards",
        &Match::Prefix("crates/rsi-common/src/cargo_build_dir"),
    ),
    gate_run(
        "changes code compiled into the lander or the guards",
        &Match::Prefix("crates/rsi-common/src/failure_signature"),
    ),
    gate_run(
        "changes code compiled into the lander or the guards",
        &Match::Prefix("crates/rsi-common/src/health_budget"),
    ),
    gate_run(
        "changes code compiled into the lander or the guards",
        &Match::Prefix("crates/rsi-common/src/red_scent"),
    ),
    gate_run(
        "changes code compiled into the lander or the guards",
        &Match::Prefix("crates/rsi-common/src/release_inventory"),
    ),
    gate_run(
        "changes code compiled into the lander or the guards",
        &Match::Prefix("crates/rsi-common/src/systemd_run_compat"),
    ),
    gate_run(
        "changes the build budget scope that wraps the merge queue's lander",
        &Match::Prefix("crates/rsid-ops/src/build_budget"),
    ),
    gate_run(
        "changes the Rust syntax inspection used by the repository guards",
        &Match::Prefix("crates/rsi-common/src/rust_syntax"),
    ),
    gate_run(
        "changes how a statement and its check are read by the daemon and the statements guard",
        &Match::Prefix("crates/rsi-common/src/statements"),
    ),
    gate_run(
        "changes the lander's unfiltered test selection",
        &Match::Prefix("crates/rsid-leaf/src/test_impact"),
    ),
    gate_run(
        "changes code compiled into the lander or the guards",
        &Match::Prefix("crates/rsid-leaf/src/checkout_manifest"),
    ),
    gate_run(
        "changes code compiled into the lander or the guards",
        &Match::Prefix("crates/rsid-leaf/src/overlapped_pool"),
    ),
    gate_run(
        "changes code compiled into the lander or the guards",
        &Match::Prefix("crates/rsid-core/src/process_control"),
    ),
    gate_run(
        "changes the lander's test impact selection",
        &Match::Prefix("crates/rsi-codegraph/src/impact"),
    ),
    gate_run(
        "changes the lander's integration and gate run",
        &Match::Prefix("crates/rsid-ops/src/integration"),
    ),
    gate_run(
        "changes how the lander and the jobs run the guards",
        &Match::Prefix("crates/rsid-ops/src/repo_guard_call"),
    ),
    gate_run(
        "changes code compiled into the lander or the guards",
        &Match::Prefix("crates/rsid-ops/src/executed_tests"),
    ),
    gate_run(
        "changes code compiled into the lander or the guards",
        &Match::Prefix("crates/rsid-ops/src/release_target"),
    ),
    gate_run(
        "changes code compiled into the lander or the guards",
        &Match::Prefix("crates/rsid-jobs/src/host_load"),
    ),
    gate_run(
        "changes code compiled into the lander or the guards",
        &Match::Prefix("crates/rsid-jobs/src/agent_scratch_reclaim"),
    ),
    gate_run(
        "changes the gate job kinds and the verified gate tools",
        &Match::Prefix("crates/rsid-jobs/src/agent_jobs/gate_kind"),
    ),
    gate_run(
        "changes the gate job kinds and the verified gate tools",
        &Match::Prefix("crates/rsid-jobs/src/agent_jobs/generic_cargo"),
    ),
    gate_run(
        "changes the gate job kinds and the verified gate tools",
        &Match::Prefix("crates/rsid-jobs/src/agent_jobs/integration_target"),
    ),
    gate_run(
        "changes the gate job kinds and the verified gate tools",
        &Match::Prefix("crates/rsid-jobs/src/agent_jobs/rust_tool"),
    ),
    gate_run(
        "changes code compiled into the lander or the guards",
        &Match::Exact("crates/rsid/src/daemon_info.rs"),
    ),
    gate_run(
        "changes code compiled into the lander or the guards",
        &Match::Exact("crates/rsid/src/jobs_ports.rs"),
    ),
    // Post-land: the agent RPC surface and its admission (#4182).
    PathRule {
        policy: ReviewPolicy::PostLand,
        why: "changes the daemon RPC surface or the agent verb lists",
        matcher: Match::Prefix("crates/rsid/src/rpc"),
    },
    PathRule {
        policy: ReviewPolicy::PostLand,
        why: "changes the agent verb surface",
        matcher: Match::Named("agent_verbs"),
    },
    // #8715: the Agent* verbs a tokened worker peer may call are this catalog's descriptors.
    post_land(
        "changes the agent verb catalog",
        Match::Prefix("crates/rsi-common/src/agent_control_schema"),
    ),
    PathRule {
        policy: ReviewPolicy::PostLand,
        why: "changes the native agent tool surface",
        matcher: Match::Named("tool_registry"),
    },
    PathRule {
        policy: ReviewPolicy::PostLand,
        why: "changes RPC, tree or launch admission",
        matcher: Match::Named("admission"),
    },
    PathRule {
        policy: ReviewPolicy::PostLand,
        why: "changes agent control admission",
        matcher: Match::Prefix("crates/rsid/src/session/agent_"),
    },
    PathRule {
        policy: ReviewPolicy::PostLand,
        why: "changes manager authority or control",
        matcher: Match::Prefix("crates/rsid/src/session/manager_"),
    },
    PathRule {
        policy: ReviewPolicy::PostLand,
        why: "changes durable manager control",
        matcher: Match::Prefix("crates/rsid-store/src/store/manager_"),
    },
    PathRule {
        policy: ReviewPolicy::PostLand,
        why: "changes durable manager control",
        matcher: Match::Prefix("crates/rsid-store-dag/src/manager_"),
    },
    PathRule {
        policy: ReviewPolicy::PostLand,
        why: "changes durable Issue authority or its mounted migration",
        matcher: Match::Prefix("crates/rsid-store-dag/src/issue"),
    },
    PathRule {
        policy: ReviewPolicy::PostLand,
        why: "changes durable Issue authority or its mounted migration",
        matcher: Match::Prefix("crates/rsid-store/src/store/issue"),
    },
    // Pre-merge: schema migrations (numbered and provisional) and their pin.
    PathRule {
        policy: ReviewPolicy::PreMerge,
        why: "changes a schema migration",
        matcher: Match::Prefix("crates/rsid-store/src/store/migrations/"),
    },
    PathRule {
        policy: ReviewPolicy::PreMerge,
        why: "changes a schema migration declaration",
        matcher: Match::Prefix("tools/provisional-migrations/"),
    },
    PathRule {
        policy: ReviewPolicy::PreMerge,
        why: "changes the released-migration pin",
        matcher: Match::Exact("tools/released-migrations.json"),
    },
    // Pre-merge: credentials and cloud identity.
    PathRule {
        policy: ReviewPolicy::PreMerge,
        why: "changes the credential vault",
        matcher: Match::Named("vault"),
    },
    PathRule {
        policy: ReviewPolicy::PreMerge,
        why: "changes provider credential handling",
        matcher: Match::Named("credential"),
    },
    PathRule {
        policy: ReviewPolicy::PreMerge,
        why: "changes Bedrock IAM and credential setup",
        matcher: Match::Prefix("crates/rsid-config/src/bedrock"),
    },
    // Pre-merge: network exposure. `remote` names the RSI Remote family: the
    // tailnet gateway (`crates/rsi-remote`), the Remote read core
    // (`crates/rsid-remote-read`, `remote_read`), the operator Remote controls
    // (`rpc/remote.rs`), remote control and answers, and the `remote/` clients
    // and wire contracts (#4181).
    PathRule {
        policy: ReviewPolicy::PreMerge,
        why: "changes the RSI Remote or remote-control network surface",
        matcher: Match::Named("remote"),
    },
    // The whole satellite family: the hub/satellite link, the deploy and QA
    // links (identity handshake against the operator-paired installation),
    // dispatch, delivery, polling, enqueue intake, the stored identity and
    // registry, and the shared wire types (#4186).
    PathRule {
        policy: ReviewPolicy::PreMerge,
        why: "changes the satellite network link, identity or intake",
        matcher: Match::Named("satellite"),
    },
    PathRule {
        policy: ReviewPolicy::PreMerge,
        why: "changes the satellite network link, identity or intake",
        matcher: Match::Prefix("scripts/satellite/"),
    },
    PathRule {
        policy: ReviewPolicy::PreMerge,
        why: "changes the daemon's socket and service exposure",
        matcher: Match::Prefix("scripts/systemd/"),
    },
    // #4186: the daemon socket. main.rs probes, binds and chmods daemon.sock;
    // instance_guard checks the mode of a socket-activated listener;
    // private_state keeps `~/.rsi-seed` (socket, database, secrets) owner-only;
    // launchd is the macOS service and socket definition. `listener` and
    // `socket` hold any other listener (the bench adapter socket) or socket
    // holder, including a new one.
    pre_merge(
        "binds and sets the mode of the daemon socket",
        Match::Exact("crates/rsid/src/main.rs"),
    ),
    pre_merge(
        "changes the daemon socket inheritance or instance guard",
        Match::Prefix("crates/rsid/src/instance_guard"),
    ),
    // #1021 P1: the module now lives in the rsid-ops crate.
    pre_merge(
        "changes the daemon socket inheritance or instance guard",
        Match::Prefix("crates/rsid-ops/src/instance_guard"),
    ),
    pre_merge(
        "changes the owner-only modes of daemon state and its socket",
        Match::Prefix("crates/rsid-core/src/private_state"),
    ),
    pre_merge(
        "changes a socket listener or its mode",
        Match::Named("listener"),
    ),
    pre_merge(
        "changes a socket, socket holder or socket activation",
        Match::Named("socket"),
    ),
    pre_merge(
        "changes the daemon's socket and service exposure",
        Match::Named("launchd"),
    ),
    // #8715: deciding what a socket peer may call is IAM; `rpc.rs` and the agent verb catalog keep the post-land authority class.
    pre_merge(
        "changes which RPC surface a daemon-socket peer gets",
        Match::Named("peer_scope"),
    ),
    pre_merge(
        "changes which connection may administer satellite grants",
        Match::Named("grant_origin"),
    ),
    pre_merge(
        "changes which RPC methods a session token or worker peer may call",
        Match::Named("rpc_verb_registry"),
    ),
    pre_merge(
        "changes a local network service binding",
        Match::Named("searxng"),
    ),
    pre_merge(
        "changes an inbound messaging bridge to the daemon",
        Match::Prefix("crates/flywheel-"),
    ),
    pre_merge(
        "changes the desktop webview's content policy or capabilities",
        Match::Exact("desktop/src-tauri/tauri.conf.json"),
    ),
    pre_merge(
        "changes the desktop webview's content policy or capabilities",
        Match::Prefix("desktop/src-tauri/capabilities/"),
    ),
    // #4186: network egress. Component-anchored, so `guard_regressions` is not
    // read as egress.
    pre_merge("changes the network egress policy", Match::Named("/egress")),
    pre_merge("changes the network egress policy", Match::Named("_egress")),
    pre_merge("changes the network egress policy", Match::Named("-egress")),
    pre_merge("changes the tailnet exposure", Match::Named("tailscale")),
    pre_merge("changes the tailnet exposure", Match::Named("tailnet")),
    // #4186: credentials and cloud identity. AWS credentials and SigV4
    // signing, the AWS setup action, the cloud infrastructure (IAM policies,
    // security groups, VPN) and the scripts that drive it with AWS
    // credentials, CI workflows holding repository secrets, API-key
    // resolution, the env/secret loader and provider login.
    pre_merge(
        "changes AWS credentials, signing or cloud identity",
        Match::Named("aws"),
    ),
    pre_merge(
        "changes cloud infrastructure, IAM or network exposure",
        Match::Prefix("infra/"),
    ),
    pre_merge(
        "changes cloud host access that uses AWS credentials",
        Match::Prefix("scripts/cloud-"),
    ),
    pre_merge(
        "changes cloud host access that uses AWS credentials",
        Match::Named("cloud-watchdog"),
    ),
    pre_merge(
        "changes CI workflows that hold repository secrets",
        Match::Prefix(".github/"),
    ),
    pre_merge(
        "changes a CI script that reads a repository secret",
        Match::Exact("scripts/audit-agent-dispatch.sh"),
    ),
    pre_merge("changes API key resolution", Match::Named("api_key")),
    pre_merge("changes credential handling", Match::Named("secret")),
    pre_merge(
        "changes the daemon env and secret loader",
        Match::Named("dotenv"),
    ),
    pre_merge("changes provider login", Match::Named("login")),
    pre_merge("changes provider login", Match::Named("oauth")),
    pre_merge("changes credential storage", Match::Named("keychain")),
    pre_merge(
        "changes custom-provider API key storage",
        Match::Named("custom_provider"),
    ),
    pre_merge(
        "imports plaintext API keys into the vault",
        Match::Prefix("crates/rsid/src/operator_config/legacy_import"),
    ),
    pre_merge(
        "imports plaintext API keys into the vault",
        Match::Prefix("crates/rsid-ops/src/operator_config/legacy_import"),
    ),
    pre_merge(
        "changes which environment, secrets included, reaches a session",
        Match::Prefix("crates/rsid/src/shell_env"),
    ),
    pre_merge(
        "changes which environment, secrets included, reaches a session",
        Match::Prefix("crates/rsid-ops/src/shell_env"),
    ),
    // #4187: migration code outside `migrations/`: allocation and backup, the
    // released V125 actor migration that `store/issues.rs` mounts with
    // `#[path]`, and the schema-versioned store modules numbered migrations
    // call into.
    pre_merge(
        "changes migration allocation, backup or guards",
        Match::Named("migration"),
    ),
    pre_merge(
        "changes a released migration mounted outside migrations/",
        Match::Exact("crates/rsid-store/src/store/issue_events_manager_actor.rs"),
    ),
    pre_merge(
        "changes a schema-versioned store module a migration calls",
        Match::SchemaVersioned("crates/rsid-store/src/store/"),
    ),
    // #4187: the gate runners and verification tools the lander, the jobs
    // and scoped-test run.
    // #7800: pre-merge, as the gate.
    gate_run(
        "changes test-shard selection or a shard runner",
        &Match::Named("shard"),
    ),
    gate_run("changes a check gate", &Match::Prefix("scripts/check-")),
    pre_merge("changes a gate", Match::Named("-gate")),
    pre_merge("changes a gate", Match::Named("_gate")),
    pre_merge("changes a gate", Match::Named("/gate")),
    gate_run(
        "changes the candidate receipt",
        &Match::Prefix("scripts/candidate-receipt"),
    ),
    pre_merge(
        "changes the at-commit test job",
        Match::Prefix("scripts/at-commit-test"),
    ),
    gate_run(
        "changes the test isolation used by the gate",
        &Match::Prefix("scripts/pid-isolate"),
    ),
    pre_merge(
        "changes the end-to-end gate runner",
        Match::Prefix("scripts/e2e"),
    ),
    gate_run(
        "changes test selection for source scanners",
        &Match::Exact("scripts/scanned-tokens.json"),
    ),
    pre_merge(
        "changes the shared build target pool",
        Match::Named("target-pool"),
    ),
    pre_merge(
        "changes the shared build target pool",
        Match::Named("target_pool"),
    ),
    pre_merge("changes the build slot budget", Match::Named("cargo-slot")),
    pre_merge("changes the build slot budget", Match::Named("cargo_slot")),
    pre_merge("changes the rolling QA cache", Match::Named("qa-cache")),
    pre_merge("changes the rolling QA cache", Match::Named("qa_cache")),
    pre_merge(
        "changes the full-library QA isolated retry",
        Match::Named("qa_isolated_retry"),
    ),
    // #4187: the agent hard-rule guards (pattern kills, the Python ban,
    // custody) and the hooks and installers that put them in place.
    post_land(
        "changes an agent or repository guard",
        Match::Named("_guard"),
    ),
    post_land(
        "changes an agent or repository guard",
        Match::Named("-guard"),
    ),
    post_land("changes a guard runner", Match::Named("/guard")),
    post_land(
        "changes worker result verification",
        Match::Named("worker_result"),
    ),
    post_land("changes tool permission rules", Match::Named("permission")),
    post_land(
        "changes the agent or git hooks or their installation",
        Match::Named("hook"),
    ),
    post_land(
        "changes the release installer that installs the git hooks",
        Match::Prefix("scripts/install-release"),
    ),
    // #4187: the role guidance and review graphs compiled into the daemon.
    // These are Markdown and JSON, so only `Prefix`/`Exact` rules hold them.
    post_land(
        "changes compiled role guidance",
        Match::Prefix("crates/rsid/src/session/guidance/"),
    ),
    post_land(
        "changes compiled role guidance",
        Match::Prefix("crates/rsid/src/session/preamble"),
    ),
    post_land(
        "changes compiled role guidance",
        Match::Prefix("crates/rsid/src/provider_preamble"),
    ),
    post_land(
        "changes compiled role guidance",
        Match::Prefix("crates/rsid-ops/src/provider_preamble"),
    ),
    post_land(
        "changes the compiled worker preamble",
        Match::Prefix(".claude/commands/_shared/"),
    ),
    post_land(
        "changes the compiled orchestration router",
        Match::Exact(".claude/commands/orchestration_router.md"),
    ),
    // #6965: the project-manager playbook the daemon embeds and serves.
    post_land(
        "changes the compiled manager playbook",
        Match::Prefix(".claude/skills/rsi-project-manager/"),
    ),
    // #6972: the portfolio-manager playbook, embedded and served the same way.
    post_land(
        "changes the compiled portfolio playbook",
        Match::Prefix(".claude/skills/rsi-portfolio-manager/"),
    ),
    post_land(
        "changes compiled Harness instructions",
        Match::Prefix("crates/rsid/assets/harness/"),
    ),
    post_land(
        "changes compiled Harness profile instructions",
        Match::Prefix("crates/rsid-harness/assets/"),
    ),
    post_land(
        "changes the Issue-pipeline review graphs",
        Match::Prefix("crates/rsid-topology/src/topology/starters"),
    ),
    // Post-land: authority, custody and security guards.
    PathRule {
        policy: ReviewPolicy::PostLand,
        why: "changes agent or manager authority",
        matcher: Match::RustFileContaining("authority"),
    },
    PathRule {
        policy: ReviewPolicy::PostLand,
        why: "changes sandbox or session custody",
        matcher: Match::RustFileContaining("custody"),
    },
    PathRule {
        policy: ReviewPolicy::PostLand,
        why: "changes sandbox storage",
        matcher: Match::Prefix("crates/rsid-store/src/sandbox/"),
    },
    PathRule {
        policy: ReviewPolicy::PostLand,
        why: "changes path-safety or process control",
        matcher: Match::Prefix("crates/rsid-core/src/path_safety"),
    },
    PathRule {
        policy: ReviewPolicy::PostLand,
        why: "changes path-safety or process control",
        matcher: Match::Prefix("crates/rsid-core/src/process_control"),
    },
    PathRule {
        policy: ReviewPolicy::PostLand,
        why: "changes the git and agent hooks",
        matcher: Match::Prefix("tools/git-hooks/"),
    },
    PathRule {
        policy: ReviewPolicy::PostLand,
        why: "changes the agent hooks",
        matcher: Match::Prefix(".claude/hooks/"),
    },
];

/// Classify a candidate's changed paths against [`PATH_RULES`]; the strictest
/// matching rule wins.
pub fn classify_paths(paths: &[String]) -> Candidate {
    PATH_RULES
        .iter()
        .filter(|rule| paths.iter().any(|path| rule.matches(path)))
        .max_by_key(|rule| rule.policy)
        .map_or(Candidate::Ordinary, |rule| Candidate::Requires {
            policy: rule.policy,
            why: rule.why,
        })
}

// #8657: the gate's own tooling only; other pre-merge classes run the same gate and stay comparable.
#[must_use]
pub fn changes_gate_run(paths: &[String]) -> bool {
    PATH_RULES
        .iter()
        .filter(|rule| matches!(rule.matcher, Match::GateRun(_)))
        .any(|rule| paths.iter().any(|path| rule.matches(path)))
}

/// The strictest class `path` alone falls in, as [`classify_paths`] would
/// report it for `[path]`, or `None` for an ordinary path.
pub fn classify_path(path: &str) -> Option<(ReviewPolicy, &'static str)> {
    PATH_RULES
        .iter()
        .filter(|rule| rule.matches(path))
        .max_by_key(|rule| rule.policy)
        .map(|rule| (rule.policy, rule.why))
}

// #8647: an Issue carrying one of these lands only after a review of the exact commit.
pub const PRE_LAND_REVIEW_LABELS: [&str; 12] = [
    "review:required",
    "review-required",
    "review:pre-merge",
    "gate-tooling",
    "security",
    "migration",
    "migrations",
    "credential",
    "credentials",
    "provider-credentials",
    "iam",
    "network-exposure",
];

// #8647: labels are matched trimmed and ASCII case-insensitively, as auto-dispatch reads them.
#[must_use]
pub fn declared_review_label(labels: &[String]) -> Option<&'static str> {
    labels.iter().find_map(|label| {
        let label = label.trim().to_ascii_lowercase();
        PRE_LAND_REVIEW_LABELS
            .into_iter()
            .find(|known| *known == label)
    })
}

const CI_ROOTS: [&str; 7] = [
    ".github/",
    ".gitlab/",
    ".circleci/",
    ".buildkite/",
    ".forgejo/",
    ".gitea/",
    ".woodpecker/",
];

const CI_FILES: [&str; 9] = [
    ".gitlab-ci.yml",
    ".travis.yml",
    ".drone.yml",
    ".woodpecker.yml",
    "azure-pipelines.yml",
    "bitbucket-pipelines.yml",
    "cloudbuild.yaml",
    "appveyor.yml",
    "jenkinsfile",
];

const SECRET_FILES: [&str; 6] = [
    ".npmrc",
    ".pypirc",
    ".netrc",
    ".htpasswd",
    "id_rsa",
    "id_ed25519",
];

const SECRET_EXTENSIONS: [&str; 7] = ["pem", "key", "p12", "pfx", "jks", "keystore", "tfvars"];

const MIGRATION_DIRS: [&str; 4] = ["migrations", "migration", "migrate", "alembic"];

const SCHEMA_FILES: [&str; 3] = ["schema.prisma", "schema.rb", "structure.sql"];

const INFRA_DIRS: [&str; 11] = [
    "infra",
    "infrastructure",
    "terraform",
    "k8s",
    "kubernetes",
    "helm",
    "charts",
    "ansible",
    "cloudformation",
    "pulumi",
    "deploy",
];

const INFRA_FILES: [&str; 12] = [
    "compose.yml",
    "compose.yaml",
    "serverless.yml",
    "serverless.yaml",
    "pulumi.yaml",
    "wrangler.toml",
    "fly.toml",
    "vercel.json",
    "netlify.toml",
    "render.yaml",
    "firestore.rules",
    "storage.rules",
];

// #8647: lockfiles are generated from these and are deliberately not listed.
const DEPENDENCY_MANIFESTS: [&str; 17] = [
    "package.json",
    "cargo.toml",
    "go.mod",
    "pyproject.toml",
    "setup.py",
    "setup.cfg",
    "pipfile",
    "gemfile",
    "composer.json",
    "pom.xml",
    "build.gradle",
    "build.gradle.kts",
    "settings.gradle",
    "settings.gradle.kts",
    "package.swift",
    "mix.exs",
    "pubspec.yaml",
];

// #8695: what decides which tests run and pass; a Makefile or justfile is held whole, its test target is not parsed out.
const TEST_GATE_FILES: [&str; 33] = [
    "makefile",
    "gnumakefile",
    "justfile",
    ".justfile",
    "taskfile.yml",
    "taskfile.yaml",
    "rakefile",
    "nextest.toml",
    "pytest.ini",
    ".pytest.ini",
    "tox.ini",
    "conftest.py",
    "noxfile.py",
    ".coveragerc",
    "jasmine.json",
    "phpunit.xml",
    "phpunit.xml.dist",
    ".rspec",
    "spec_helper.rb",
    "rails_helper.rb",
    "test_helper.rb",
    "test.sh",
    "ci.sh",
    "check.sh",
    "run-tests.sh",
    "run_tests.sh",
    "runtests.sh",
    "run-tests.py",
    "run_tests.py",
    "runtests.py",
    "turbo.json",
    "nx.json",
    ".pre-commit-config.yaml",
];

// Format: a stem holds the bare name and every extension of it, as `jest.config` holds `jest.config.ts`.
const TEST_GATE_STEMS: [&str; 15] = [
    "jest.config",
    "jest.setup",
    "jest.preset",
    "vite.config",
    "vitest.config",
    "vitest.setup",
    "vitest.workspace",
    "karma.conf",
    "playwright.config",
    "cypress.config",
    "ava.config",
    "babel.config",
    "setuptests",
    ".mocharc",
    ".nycrc",
];

const TEST_GATE_SCRIPTS: [&str; 4] = ["scripts/test", "scripts/ci", "bin/test", "bin/ci"];

fn is_test_gate(path: &str, file: &str, extension: &str) -> bool {
    TEST_GATE_FILES.contains(&file)
        || matches!(extension, "mk" | "just")
        || TEST_GATE_STEMS.iter().any(|stem| {
            file.strip_prefix(stem)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
        })
        || TEST_GATE_SCRIPTS.contains(&path)
        || path.starts_with("ci/")
}

// #8647: the review classes any repository has, for the trees [`PATH_RULES`] does not describe.
fn baseline_class(path: &str) -> Option<&'static str> {
    let path = path.to_ascii_lowercase();
    let (dirs, file) = path.rsplit_once('/').unwrap_or(("", path.as_str()));
    let extension = file.rsplit_once('.').map_or("", |(_, extension)| extension);
    if extension == "md" {
        return None;
    }
    let under = |names: &[&str]| dirs.split('/').any(|dir| names.contains(&dir));
    if CI_ROOTS.iter().any(|root| path.starts_with(root)) || CI_FILES.contains(&file) {
        Some("changes CI workflow configuration")
    } else if is_test_gate(&path, file, extension) {
        Some("changes the project's test gate")
    } else if file == ".env"
        || file.starts_with(".env.")
        || SECRET_FILES.contains(&file)
        || SECRET_EXTENSIONS.contains(&extension)
        || (!is_prose(&path) && (path.contains("secret") || path.contains("credential")))
    {
        Some("changes a credential or secret file")
    } else if under(&MIGRATION_DIRS)
        || SCHEMA_FILES.contains(&file)
        || extension == "sql"
        || (!is_prose(&path) && file.contains("migration"))
    {
        Some("changes a schema migration or schema file")
    } else if under(&INFRA_DIRS)
        || matches!(extension, "tf" | "hcl" | "dockerfile")
        || file.starts_with("dockerfile")
        || file.starts_with("docker-compose")
        || INFRA_FILES.contains(&file)
    {
        Some("changes infrastructure or deployment configuration")
    } else if DEPENDENCY_MANIFESTS.contains(&file)
        || matches!(extension, "csproj" | "fsproj" | "gemspec")
        || (file.starts_with("requirements") && extension == "txt")
    {
        Some("changes a dependency manifest")
    } else {
        None
    }
}

// Format: a declared entry is a repository-relative file or directory; a directory holds all below it.
fn declared_holds(entry: &str, path: &str) -> bool {
    let entry = entry.trim_end_matches('/').to_ascii_lowercase();
    path.to_ascii_lowercase()
        .strip_prefix(&entry)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

// #8647: a project other than RSI adds the generic baseline and its declared paths to [`classify_paths`].
#[must_use]
pub fn classify_project_paths(paths: &[String], declared: &[String]) -> Candidate {
    let held = paths.iter().find_map(|path| {
        if declared.iter().any(|entry| declared_holds(entry, path)) {
            Some("changes a path the project declares for review")
        } else {
            baseline_class(path)
        }
    });
    match held {
        Some(why) => Candidate::Requires {
            policy: ReviewPolicy::PreMerge,
            why,
        },
        None => classify_paths(paths),
    }
}

// ─── the files a held file compiles in (#4187) ─────────────────────────────

/// The scan needs more sources than this to be a scan of the workspace.
pub const COMPILED_SOURCES_FLOOR: usize = 500;
/// The scan needs more compiled children than this to have found the mounts.
pub const COMPILED_CHILDREN_FLOOR: usize = 20;

/// A repository path relative to the workspace root, with `..` resolved;
/// `None` for a path that leaves the root or is absolute.
#[must_use]
pub fn normalize_repo_path(path: &std::path::Path) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    for component in path.components() {
        match component {
            std::path::Component::Normal(part) => parts.push(part.to_str()?.to_owned()),
            std::path::Component::ParentDir => {
                parts.pop()?;
            }
            std::path::Component::CurDir => {}
            _ => return None,
        }
    }
    Some(parts.join("/"))
}

/// The string literal right after `marker` on `line`, if any.
fn literal_after<'a>(line: &'a str, marker: &str) -> Option<&'a str> {
    let rest = &line[line.find(marker)? + marker.len()..];
    rest.find('"').map(|end| &rest[..end])
}

fn class_of(path: &str) -> ReviewPolicy {
    classify_path(path).map_or(ReviewPolicy::Ordinary, |(policy, _)| policy)
}

/// What [`held_compile_scan`] found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompileScan {
    /// Sources scanned.
    pub sources: usize,
    /// Compiled children found (a mount whose target is a regular file).
    pub children: usize,
    /// A child weaker than its parent, sorted: `parent -> child (needs X)`.
    pub weaker: Vec<String>,
}

impl CompileScan {
    /// Whether the scan read enough to be a scan of the workspace: more than
    /// [`COMPILED_SOURCES_FLOOR`] sources and [`COMPILED_CHILDREN_FLOOR`]
    /// children.
    #[must_use]
    pub fn is_workspace(&self) -> bool {
        self.sources > COMPILED_SOURCES_FLOOR && self.children > COMPILED_CHILDREN_FLOOR
    }

    /// The test's assertions as messages: the floors, then each weaker child.
    /// Empty when the test passes.
    #[must_use]
    pub fn findings(&self) -> Vec<String> {
        let mut findings = Vec::new();
        if self.sources <= COMPILED_SOURCES_FLOOR {
            findings.push(format!(
                "the walk found the workspace sources: {} files, the scan needs more than {COMPILED_SOURCES_FLOOR}",
                self.sources
            ));
        }
        if self.children <= COMPILED_CHILDREN_FLOOR {
            findings.push(format!("only {} compiled children found", self.children));
        }
        findings.extend(self.weaker.iter().cloned());
        findings
    }
}

/// #4187: a file a held file compiles in is held at least as strictly as its
/// parent: a `#[path]` module and an `include!` (a released migration mounted
/// from `store/issues.rs` was ordinary), and every Markdown file the daemon
/// crates `include_str!` (role guidance) is at least post-land, although
/// `Named` rules skip Markdown. Test-only mounts are exempt.
///
/// `sources` is every UTF-8 `.rs` file under each `crates/<name>/src`, as its
/// repository-relative path and text; `is_file` says whether a repository
/// path is a regular file. The `rsid-topology` test and the
/// `review-policy-compiled-children` guard both call this, so they cannot
/// disagree on a tree they read alike.
#[must_use]
pub fn held_compile_scan(
    sources: &[(String, String)],
    is_file: &dyn Fn(&str) -> bool,
) -> CompileScan {
    let mut children = 0usize;
    let mut weaker = Vec::new();
    for (parent, text) in sources {
        let in_daemon = crate::daemon_sources::DAEMON_SOURCE_PACKAGES
            .iter()
            .chain([&"rsi-common"])
            .any(|krate| parent.starts_with(&format!("crates/{krate}/")));
        let dir = std::path::Path::new(parent)
            .parent()
            .unwrap_or_else(|| std::path::Path::new(""));
        let mut previous = "";
        for line in text.lines() {
            let line = line.trim();
            let child = if line.starts_with("#[path") {
                literal_after(line, "\"")
                    .filter(|child| !child.ends_with("tests.rs"))
                    .filter(|_| !previous.contains("cfg(test)"))
                    .map(|child| (child, ReviewPolicy::Ordinary))
            } else if line.contains("include!(\"") {
                literal_after(line, "include!(\"").map(|child| (child, ReviewPolicy::Ordinary))
            } else if in_daemon && line.contains("include_str!(\"") {
                literal_after(line, "include_str!(\"")
                    .filter(|child| child.ends_with(".md"))
                    .map(|child| (child, ReviewPolicy::PostLand))
            } else {
                None
            };
            if !line.is_empty() {
                previous = line;
            }
            let Some((child, floor)) = child else {
                continue;
            };
            let Some(child) = normalize_repo_path(&dir.join(child)) else {
                continue;
            };
            if !is_file(&child) {
                continue;
            }
            children += 1;
            let need = class_of(parent).max(floor);
            if class_of(&child) < need {
                weaker.push(format!("{parent} -> {child} (needs {})", need.as_str()));
            }
        }
    }
    weaker.sort();
    CompileScan {
        sources: sources.len(),
        children,
        weaker,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sources(list: &[(&str, &str)]) -> Vec<(String, String)> {
        list.iter()
            .map(|(path, text)| ((*path).to_owned(), (*text).to_owned()))
            .collect()
    }

    #[test]
    fn classify_path_agrees_with_classify_paths_for_one_path() {
        for path in [
            "crates/rsid/src/session/issue_auto_enqueue.rs",
            "crates/rsid-config/src/vault/secret.rs",
            "crates/rsi/src/view.rs",
            "docs/agents/worker-contract.md",
        ] {
            let one = classify_path(path);
            match classify_paths(&[path.to_owned()]) {
                Candidate::Ordinary => assert_eq!(one, None, "{path}"),
                Candidate::Requires { policy, why } => {
                    assert_eq!(one, Some((policy, why)), "{path}")
                }
                Candidate::Unknown(_) => panic!("{path}"),
            }
        }
        assert_eq!(
            classify_path("crates/rsid/src/session/issue_auto_enqueue.rs").map(|(p, _)| p),
            Some(ReviewPolicy::PreMerge)
        );
    }

    #[test]
    fn gate_readers_are_pre_merge_by_default_and_plain_docs_stay_post_land_7800() {
        for path in [
            "crates/rsi-repo-guards/src/lib.rs",
            "scripts/repo-guard",
            "crates/rsi-lander/src/bin/rsi-rolling-land.rs",
            "crates/rsid-jobs/src/rolling_queue.rs",
            "crates/rsi-repo-guards/src/scoped_runner/admission.rs",
            "crates/rsi-repo-guards/src/touched_shards/mod.rs",
            "scripts/check-touched-shards",
            "tools/test-guards.json",
            "tools/hub-ingest-sites.json",
            "tools/hub-ingest-sites.json.bak",
            "tools/warning-baseline.json",
            "tools/crate-size-baseline.json",
            "tools/portable-shell-baseline.json",
            "tools/export-scan-allow.txt",
            "tools/release-members.tsv",
            "tools/install-hooks.sh",
            "tools/git-hooks/pre-push",
            "tools/new-data.json",
            ".config/nextest.toml",
            ".config/slow-tier.toml",
            ".cargo/config.toml",
            ".rsi/jobs.toml",
            "rust-toolchain.toml",
            "scripts/guard-regressions-intended.json",
            "scripts/target-reclaim-retained.json",
            "scripts/native-binary-tests.txt",
            "scripts/release-members.tsv",
            "scripts/run-rsid-test-shards.sh",
            "crates/rsi-common/src/review_policy_paths.rs",
            "crates/rsi-common/src/daemon_sources.rs",
            "crates/rsid-core/src/target_reclaim.rs",
            "crates/rsi-common/src/cargo_build_dir.rs",
            "crates/rsi-common/src/rust_syntax.rs",
            "crates/rsi-common/src/systemd_run_compat.rs",
            "crates/rsid-ops/src/build_budget.rs",
            "crates/rsid-leaf/src/test_impact.rs",
        ] {
            assert_eq!(
                classify_path(path).map(|(policy, _)| policy),
                Some(ReviewPolicy::PreMerge),
                "{path}"
            );
        }
        for path in ["tools/README.md", "tools/git-hooks/README.md"] {
            assert_eq!(
                classify_path(path).map(|(policy, _)| policy),
                Some(ReviewPolicy::PostLand),
                "{path}"
            );
        }
        for path in [
            "scripts/fmt-changed.sh",
            "docs/agents/landing-and-gates.md",
            "scripts/cleanup/keep_sessions.txt",
        ] {
            assert_eq!(classify_path(path), None, "{path}");
        }
    }

    #[test]
    fn the_auto_dispatch_route_family_is_pre_merge_8647() {
        for path in [
            "crates/rsid-topology/src/topology/auto_dispatch.rs",
            "crates/rsid-topology/src/topology/auto_dispatch_class.rs",
            "crates/rsid-topology/src/topology/auto_dispatch_person.rs",
        ] {
            assert_eq!(
                classify_path(path).map(|(policy, _)| policy),
                Some(ReviewPolicy::PreMerge),
                "{path}"
            );
        }
    }

    fn owned(list: &[&str]) -> Vec<String> {
        list.iter().map(|text| (*text).to_owned()).collect()
    }

    #[test]
    fn the_closure_hold_and_land_close_paths_are_post_land_8826() {
        for path in [
            "crates/rsi-common/src/issue_closure.rs",
            "crates/rsid-topology/src/topology/issue_close.rs",
        ] {
            assert_eq!(
                classify_path(path),
                Some((
                    ReviewPolicy::PostLand,
                    "changes landed-result auto-close or landing holds"
                )),
                "{path}"
            );
        }
    }

    #[test]
    fn manager_store_modules_stay_post_land_in_the_split_crate_8838() {
        for path in [
            "crates/rsid-store-dag/src/manager_tree.rs",
            "crates/rsid-store-dag/src/manager_node_workspace.rs",
            "crates/rsid-store-dag/src/manager_budget.rs",
        ] {
            assert_eq!(
                classify_path(path),
                Some((ReviewPolicy::PostLand, "changes durable manager control")),
                "{path}"
            );
        }
    }

    #[test]
    fn the_issue_board_stays_post_land_in_the_split_crate_8838() {
        assert_eq!(
            classify_path("crates/rsid-store-dag/src/issue_board.rs"),
            Some((
                ReviewPolicy::PostLand,
                "changes durable Issue authority or its mounted migration"
            ))
        );
    }

    #[test]
    fn socket_peer_authorization_is_pre_merge_8715() {
        for path in [
            "crates/rsid-leaf/src/rpc_peer_scope.rs",
            "crates/rsid-leaf/src/rpc_peer_scope/coalition.rs",
            "crates/rsid-leaf/src/rpc_peer_scope/coalition/tests.rs",
            "crates/rsid-leaf/src/rpc_peer_scope/origin.rs",
            "crates/rsid-leaf/src/rpc_peer_scope/new_platform.rs",
            "crates/rsid/src/rpc/job_peer_scope.rs",
            "crates/rsid/src/rpc/grant_origin.rs",
            "crates/rsi-common/src/rpc_verb_registry.rs",
        ] {
            assert!(
                matches!(
                    classify_paths(&owned(&[path])),
                    Candidate::Requires {
                        policy: ReviewPolicy::PreMerge,
                        ..
                    }
                ),
                "{path}"
            );
        }
        assert_eq!(
            classify_path("crates/rsi-common/src/agent_control_schema.rs").map(|(p, _)| p),
            Some(ReviewPolicy::PostLand)
        );
    }

    fn needs_pre_merge(paths: &[&str], declared: &[&str]) -> bool {
        matches!(
            classify_project_paths(&owned(paths), &owned(declared)),
            Candidate::Requires {
                policy: ReviewPolicy::PreMerge,
                ..
            }
        )
    }

    #[test]
    fn another_projects_baseline_holds_each_generic_class_8647() {
        for path in [
            "db/migrate/20260101_add_users.rb",
            "prisma/schema.prisma",
            "server/sql/001.sql",
            "alembic/versions/ab12.py",
            ".gitlab-ci.yml",
            ".circleci/config.yml",
            "Jenkinsfile",
            ".env.production",
            "config/tls.pem",
            "deploy/run.sh",
            "terraform/main.tf",
            "web/Dockerfile",
            "docker-compose.override.yml",
            "package.json",
            "api/requirements-dev.txt",
            "go.mod",
            "App/App.csproj",
        ] {
            assert!(needs_pre_merge(&[path], &[]), "{path}");
        }
        for path in [
            "src/app.ts",
            "package-lock.json",
            "docs/migrations/guide.md",
            "poetry.lock",
        ] {
            assert_eq!(
                classify_project_paths(&owned(&[path]), &[]),
                Candidate::Ordinary,
                "{path}"
            );
        }
    }

    #[test]
    fn another_projects_test_gate_files_are_pre_merge_without_a_declaration_8695() {
        for path in [
            "Makefile",
            "api/GNUmakefile",
            "build/rules.mk",
            "justfile",
            "Taskfile.yml",
            ".config/nextest.toml",
            "pytest.ini",
            "tox.ini",
            "tests/conftest.py",
            "jest.config.ts",
            "web/vitest.config.mts",
            "vite.config.js",
            "playwright.config.ts",
            "src/setupTests.js",
            ".mocharc.yml",
            ".nycrc",
            "phpunit.xml.dist",
            "spec/spec_helper.rb",
            "scripts/test",
            "scripts/ci.sh",
            "ci/run.sh",
            ".github/workflows/test.yml",
            "package.json",
        ] {
            assert!(needs_pre_merge(&[path], &[]), "{path}");
        }
        for path in [
            "docs/makefile.md",
            "src/jest.configuration/view.ts",
            "src/tests.rs",
            "tests/test_billing.py",
            "web/app.test.ts",
        ] {
            assert_eq!(
                classify_project_paths(&owned(&[path]), &[]),
                Candidate::Ordinary,
                "{path}"
            );
        }
    }

    #[test]
    fn declared_paths_hold_the_file_or_the_directory_they_name_8647() {
        let declared = ["src/payments/", "src/Auth.ts"];
        assert!(needs_pre_merge(&["src/payments/charge.ts"], &declared));
        assert!(needs_pre_merge(&["src/auth.ts"], &declared));
        assert!(!needs_pre_merge(&["src/payments-view.ts"], &declared));
        assert!(!needs_pre_merge(&["src/auth.tsx"], &declared));
    }

    #[test]
    fn every_pre_land_label_is_read_trimmed_and_case_insensitively_8647() {
        for label in PRE_LAND_REVIEW_LABELS {
            let spelled = format!(" {} ", label.to_ascii_uppercase());
            assert_eq!(
                declared_review_label(&owned(&["bug", &spelled])),
                Some(label)
            );
        }
        for label in ["review-finding", "review-followup", "review:post-land"] {
            assert_eq!(declared_review_label(&owned(&[label])), None, "{label}");
        }
    }

    #[test]
    fn policy_names_round_trip() {
        for policy in [
            ReviewPolicy::Ordinary,
            ReviewPolicy::PostLand,
            ReviewPolicy::PreMerge,
        ] {
            assert_eq!(ReviewPolicy::parse(policy.as_str()), Some(policy));
        }
        assert_eq!(ReviewPolicy::parse("nope"), None);
        assert!(ReviewPolicy::Ordinary < ReviewPolicy::PostLand);
    }

    #[test]
    fn normalize_resolves_parent_dirs_and_refuses_escapes() {
        let norm = |p: &str| normalize_repo_path(std::path::Path::new(p));
        assert_eq!(
            norm("crates/a/src/../b.rs").as_deref(),
            Some("crates/a/b.rs")
        );
        assert_eq!(norm("a/./b").as_deref(), Some("a/b"));
        assert_eq!(norm("../x"), None);
        assert_eq!(norm("/abs"), None);
    }

    #[test]
    fn the_scan_names_a_weaker_child_and_counts_mounts() {
        let tree = sources(&[
            (
                "crates/rsid/src/session/issue_auto_enqueue.rs",
                "#[path = \"plain.rs\"]\nmod plain;\n",
            ),
            ("crates/rsid/src/session/plain.rs", ""),
        ]);
        let exists = |path: &str| path == "crates/rsid/src/session/plain.rs";
        let scan = held_compile_scan(&tree, &exists);
        assert_eq!(scan.children, 1);
        assert_eq!(
            scan.weaker,
            vec![
                "crates/rsid/src/session/issue_auto_enqueue.rs -> crates/rsid/src/session/plain.rs (needs pre_merge)"
                    .to_owned()
            ]
        );
        assert!(!scan.is_workspace());
        // The floors are findings of their own, before the weaker child.
        let findings = scan.findings();
        assert_eq!(findings.len(), 3, "{findings:?}");
        assert!(findings[0].contains("the walk found the workspace sources"));
        assert_eq!(findings[1], "only 1 compiled children found");
    }

    #[test]
    fn the_scan_skips_test_mounts_tests_files_and_missing_targets() {
        let tree = sources(&[(
            "crates/rsid/src/session/issue_auto_enqueue.rs",
            "#[cfg(test)]\n#[path = \"plain.rs\"]\nmod a;\n#[path = \"x_tests.rs\"]\nmod b;\n#[path = \"gone.rs\"]\nmod c;\n",
        )]);
        let exists = |path: &str| path.ends_with("plain.rs") || path.ends_with("x_tests.rs");
        let scan = held_compile_scan(&tree, &exists);
        assert_eq!((scan.children, scan.weaker.len()), (0, 0));
    }

    #[test]
    fn only_the_gates_own_tooling_is_a_gate_run_change_8657() {
        let gate_run = |path: &str| changes_gate_run(&[path.to_owned()]);
        for path in [
            "crates/rsi-lander/src/bin/rsi-rolling-land.rs",
            "crates/rsid-jobs/src/rolling_queue.rs",
            "crates/rsid-jobs/src/rolling_queue/shadow_lane.rs",
            "crates/rsid-store/src/store/rolling_queue/shadow_lane.rs",
            "crates/rsi-common/src/review_policy_paths.rs",
            "crates/rsi-repo-guards/src/scoped_runner/derivation.rs",
            "crates/rsi-repo-guards/src/touched_shards/derive.rs",
            "crates/rsi-repo-guards/src/lib.rs",
            "scripts/repo-guard",
            "tools/warning-baseline.json",
            ".config/nextest.toml",
            "rust-toolchain.toml",
            "crates/rsid-leaf/src/test_impact.rs",
        ] {
            assert!(gate_run(path), "{path}");
        }
        for path in [
            "crates/rsid-config/src/vault/store.rs",
            "crates/rsid-config/src/bedrock_setup.rs",
            "infra/aws/pool/iam.tf",
            "crates/rsid/src/session/custody.rs",
            "crates/rsid-core/src/private_state.rs",
            "crates/rsid/src/main.rs",
            "crates/rsid/src/session/issue_auto_enqueue.rs",
            "crates/rsid-topology/src/topology/gate.rs",
            ".github/workflows/ci.yml",
        ] {
            assert!(!gate_run(path), "{path}");
        }
    }
}
