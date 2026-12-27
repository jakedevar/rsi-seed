# Try the seed terminal

From the checkout root, run `scripts/seed/try-it.sh /var/tmp/seed-demo/bin-<commit>`
with the supplied build directory. This uses your normal Claude login. For
an offline rehearsal, put `--stand-in` before the directory. Use the five
plain executables together. The script builds and installs nothing.

Use the `try-it.sh` supplied with this build so it reads the daemon’s key.
If you leave effort blank, the seed now records the model’s default and sends
it to the provider when one is defined. For example, `claude-sonnet-4-6` uses
`high`, while the Haiku example below leaves effort unset. Claude’s routine
`rate_limit_event` no longer adds an “unrecognized stream event” to the transcript.

To check startup without sending a message, add `--preflight` before the
directory. The launcher checks the login, starts the daemon, verifies the
fence, registers or finds the demo project and shuts down. In offline mode
the command is `scripts/seed/try-it.sh --stand-in --preflight /var/tmp/seed-demo/bin-<commit>`.

## Start a session

1. At **Choose how you edit text**, press **s** for Standard. Skip this on later visits.
2. Press **Space**, then **p**. In **Workspaces**, type `demo` and press **Enter**.
   Look for **demo / Sessions**.
3. Type `:model` and press **Enter** to see the model list. Press **Esc**,
   pause, then type `:model claude-haiku-4-5-20251001` and press **Enter**.
   Look for `haiku-4-5-20251001` at the top.
4. Type `:blank Reply with just PONG.` and press **Enter**. Wait for the
   check mark on the session row. The reply appears above the list.
   In offline mode it reads **PONG from the stand-in provider**.

## Set a Harness key

Use the online Linux demo with the five matching programs. Start
`scripts/seed/try-it.sh "$bins"` and choose **s** if prompted. From the
session list press **F8**, select **openrouter** with the arrow keys,
press **Enter**, paste the key into the hidden field and press **Enter**
again. Check the set time. Press **Esc** to close. Repeat to replace it.
To remove it press **Delete** on the route, then **Enter** to confirm.

For a daemon that is already running, `seed key list`, `seed key set
openrouter` and `seed key clear openrouter` need its `SEED_HOME` and socket.
`set` reads one line from standard input and refuses visible terminal input.
From another shell, with the demo running on Linux (bash):

```bash
home=/var/tmp/seed-demo/real/home
read -rsp 'Key: ' key; echo
printf '%s\n' "$key" |
    SEED_HOME=$home SEED_DAEMON_SOCKET_PATH=$home/daemon.sock "$bins/seed" key set openrouter
unset key
```

Keep keys out of shell arguments and history. The key stays set across demo
runs. A host that ages files out of `/var/tmp` may remove it with the rest of
the demo home.

The Harness ignores provider key environment variables. The private file
`daemon.harness-keys` under the Seed home contains plaintext keys (mode
0600). Keep the home outside repositories and backups shared with others.
The upgrade gate copies the database only, never the key file. Each key is bound to the route,
slot and endpoint origin. Set it again after an origin change. Replacing or
clearing takes effect on the next request, including in a running session.
Keep worker isolation enforced while keys are stored.

## Rename, pin and follow up

1. With the finished row selected, press **F2**. In **Rename Session**,
   press **Ctrl+A**, type `First check` and press **Enter**.
   Look for **Title updated** and the new name.
2. Press uppercase **P**. Look for **Session pinned** and a diamond on the
   row. The name and pin survive a restart.
3. Press **Enter** on the row to open its transcript. When you see **EDIT ›**,
   type `Send PONG again.` and press **Enter**. Wait for the second reply
   in the same session. Press **Esc** and pause to return to the list.

## Start another session from the prompt

From the session list press **Ctrl+N**, even if the empty list suggests
`n`. Check the directory beside `cwd:`, type `Popup check` and press
**Ctrl+Enter**. Look for a separate completed row. If your terminal cannot
send **Ctrl+Enter**, use the `:blank` command from the list as above.

To quit, press **Esc**, pause, type `:q` and press **Enter**. Wait for
**Daemon stopped**. Start the same build in the same mode to see your
saved sessions.

Archive, delete and switching a running session's model are still unavailable.
The terminal also hides scheduled jobs, prompt creation, report sync,
project intake, rotation abandonment and the API Providers, Provider Keys,
Claude Hooks, Claude Skills and MCP Servers tabs.

## Your own repository

1. Press **Space**, then **p** to open **Workspaces**. Press **Ctrl+N** for
   **New Project**.
2. Type a name such as `other`, press **Tab**, enter the absolute path of a
   Git working tree with a committed `HEAD`, then press **Enter** to save.
3. Back in **Workspaces**, type the project name and press **Enter** with
   your project highlighted. Check the heading for your project name,
   for example **other / Sessions**.
4. Type `:model claude-haiku-4-5-20251001` and press **Enter**. Look for
   `haiku-4-5-20251001` at the top.
5. Type `:blank Second checkout` and press **Enter**. You can also press
   **Ctrl+N** from the list, check the project path, type `Other popup` and
   press **Ctrl+Enter**. Both launches use the selected repository.

If the terminal can't open the checkout, it shows the project name and path
and keeps your command in the palette. Restore access to that path and press
**Enter** to retry, or press **Esc** to dismiss the palette.

To return to **All projects**, press **Space**, then **p**, then **Enter**
on the first entry, **all projects**. Under **All projects / Sessions**,
`:blank` uses the terminal's starting directory. The launcher starts in
the demo checkout, so the new session belongs to the demo project.

The seed reads your repository without writing to it. The sandbox starts at
committed `HEAD`, excluding local edits. Work stays on its `seed/<session-id>`
branch. Nothing merges back automatically.

To see what a session changed, select its row, type `:diff` and press
**Enter**, or press **Space**, **g**, **d**. **Sandbox Diff** shows the
sandbox's branch, its uncommitted files, the session's commits and the diff.
Scroll with **j** and **k** or **Ctrl+D** and **Ctrl+U**. Press **r** to read
the sandbox again and **Esc** to close. The view only reads: it changes
neither the sandbox nor your checkout.

To bring checked work back, press **Tab** to choose a command under
**Bring back into**, press **y** to copy it, then paste it into a shell:

- **inspect** fetches the session's branch and prints `diff HEAD..<commit>`.
  Your files stay as they are.
- **bring in** fetches it and runs `merge --ff-only <commit>`.
- **cherry-pick** appears when your checkout has moved on since the session
  started, where a fast-forward is refused. It runs `cherry-pick HEAD..<commit>`.

`<commit>` is the full id of the sandbox's `HEAD` when the view read it. The
view names it above the commands. A commit the session makes after that is
fetched but not brought in. Press **r** to read again, then copy the command
again.

Each command names only your checkout, the sandbox directory,
`refs/heads/seed/<session-id>` and that commit id. If the view says the
sandbox is not on that branch, the fetch may not hold the commit. The command
then stops and your checkout stays as it is. With no commit to name, the view
offers no command and says why.

Each fetch carries `--upload-pack='git --no-lazy-fetch upload-pack'`. The
agent writes the sandbox's Git config, and this keeps the fetch from starting
a program that config names. It needs Git 2.45 or newer. An older Git does
not know the option, so the command stops before it changes your checkout.

The daemon waits up to five seconds for the object store. A large import
can continue in the background. If you see `repository_store_preparing`,
no session or sandbox was created. Keep the daemon running and retry the
launch shortly. You only need to register once.

The seed refuses repositories inside the old harness's directories, including
`~/rsi` and `~/.rsi`. Launch also requires a filesystem that reports the
birth time of Git's common directory (usually `.git`).

## What the seed remembers

The seed keeps short notes, each a `fact`, a `decision` or an `obligation`,
for you (`personal`) or for one project. A note an agent wrote is
`unverified` and expires after 14 days. A note you wrote or corrected is
yours and `verified`.

1. From the session list type `:memory` and press **Enter**. Look for the
   **Memory** pop-up. Its first row shows the three filters and its second
   row the count. A new demo has no note yet and says
   `No memory item with scope all, kind all, history off.`
2. Press **s** to step the scope: `all`, `personal`, and `project: demo`
   while you are in the demo workspace. Press **t** to step the kind and
   **h** to add the expired, superseded and deleted notes. Each key reads
   the list again; **r** reads it again as it is.
3. Move with **j** and **k** or the arrows. The selected note is shown whole
   below the list, with who wrote it and where it came from. **Ctrl+D** and
   **Ctrl+U** scroll it.
4. Press **a** to write a new note. Use **Tab** (or **Shift+Tab**) to move
   between **Scope** (`personal` or the terminal's current project),
   **Kind** (`fact`, `decision` or `obligation`) and the text box, and
   **Left**/**Right** to change **Scope** or **Kind**. Type the text and
   press **Ctrl+S** to save and select the new note (look for **Memory
   noted**), or **Esc** to cancel.
5. Press **c** to correct the selected note. Change the text and press
   **Ctrl+S**. Look for **Memory corrected** and the new note selected. The
   old note is kept as `superseded`; press **h** to see it. **Esc** cancels
   the form.
6. Press **d** to delete the selected note. The question starts on **No**.
   Press **y**, or **Tab** and then **Enter**, to delete. The text is erased
   and cannot be brought back; a `deleted` stub stays in the history.
7. Press **Esc** to close the pop-up.

If the daemon does not answer a new note, a correction or a deletion, the
terminal says that it was not confirmed, sends nothing a second time and
reads the list again, so you see what the daemon holds.

The same from a second shell while the daemon runs, with the two variables
the launcher gives the terminal. Set `DEMO` to `/var/tmp/seed-demo/real`, or
`/var/tmp/seed-demo/stand-in` offline (under `/private` on macOS):

```
SEED_HOME="$DEMO/home" SEED_DAEMON_SOCKET_PATH="$DEMO/home/daemon.sock" \
    /var/tmp/seed-demo/bin-<commit>/seed memory list
```

- `seed memory list [--personal | --project <name-or-id>] [--kind fact|decision|obligation] [--all]`
  prints one line a note; `--all` adds the expired, superseded and deleted ones.
- `seed memory show <id>` prints one note whole.
- `seed memory note [--personal | --project <name-or-id>] [--kind fact|decision|obligation] --text <TEXT|->`
  writes a new verified note (default scope `personal`, default kind `fact`);
  `--text -` reads the text from standard input.
- `seed memory correct <id> --text <TEXT|->` replaces a note's text; `--text -`
  reads the text from standard input.
- `seed memory delete <id> [--yes]` shows the note and asks before it erases
  the text; without a terminal it needs `--yes`.

`<id>` is the full id or its first characters when they fit one note only.
The five commands are refused inside an agent session: the memory is yours.

## Grown instructions

Optional local instructions live outside every repository and worker grant
under `$DEMO/home/grown/instructions` (`0700` directories, `0600` regular
files, symlinks refused). Slots are split by scope:

- Personal: `$DEMO/home/grown/instructions/personal/<slot>.md`
- Project: `$DEMO/home/grown/instructions/projects/<project_id>/<slot>.md`

Each scope allows up to four fixed slot files, rendered in canonical order
(`personal`, then `project`) and prepended ahead of any explicit system
prompt: `base_rules.md`, `tool_guidance.md`, `guardrails.md` and
`verifiers.md`. Each scope is capped at `2048` bytes total across its four
files, must be valid UTF-8 with no NUL bytes, and may hold no other files.
Personal slot writes refuse registered project identifiers (names, paths,
basenames, remote identifiers and ticket prefixes). When no grown slots are
present, the system prompt stays byte-for-byte unchanged.

Every audited edit, clear or revert writes an immutable `0600` snapshot under
`$DEMO/home/grown/revisions/<change_id>.json` and appends one JSON line to
`$DEMO/home/grown/ledger.jsonl` (`0600`) with:

- `change_id` (UUID), `timestamp` (RFC 3339 UTC) and `operation` (`edit`,
  `clear` or `revert`)
- `scope` (`{"kind":"personal"}` or `{"kind":"project","project_id":"<uuid>"}`)
  and `slot` (`base_rules`, `tool_guidance`, `guardrails` or `verifiers`)
- `reason` (non-empty) and optional `motivation`
- optional `before_digest` and `after_digest` (`sha256:<64-lower-hex>`) and
  optional `reverted_change_id` (on `revert`)

Before every turn launches, the daemon hashes each slot in `personal` and the
session's `projects/<project_id>` scope and verifies it against the latest
`after_digest` in `ledger.jsonl`. Any unlogged on-disk edit or deletion,
unexpected file, missing or corrupt ledger, symlink, non-regular file, invalid
UTF-8, NUL byte or scope over `2048` bytes fails closed before provider launch
(`instruction_ledger_integrity_mismatch`, `instruction_store_corrupt`,
`instruction_symlink_refused`, `instruction_not_regular_file`,
`instruction_not_utf8`, `instruction_invalid_content`,
`instruction_scope_cap_exceeded`).

Reverts are strictly LIFO per `(scope, slot)` and verify both exact
revision-to-ledger agreement and that the current on-disk slot digest still
matches the target change's `after_digest`. A double-revert or any intervening
change on the same `(scope, slot)` (even one restoring the earlier text) fails
closed with `instruction_revert_conflict`. Each revert appends a new `revert`
entry and snapshot rather than rewriting history.

## Turn policy

An optional local turn-policy hook lives under `$DEMO/home/grown/policy`.
When the directory or `manifest.json` is absent, or `"enabled": false`, the
daemon skips it with zero staging and no subprocess spawn.

All policy paths must be owned by your user and carry no symlinks
(`O_NOFOLLOW`):

- `$DEMO/home` and `$DEMO/home/grown`: not group- or world-writable
- `$DEMO/home/grown/policy` and `$DEMO/home/grown/policy/bin`: exact mode `0700`
- `$DEMO/home/grown/policy/manifest.json`: regular file, exact mode `0600`,
  UTF-8, at most `64 KiB`, strict JSON with no unknown fields
- `$DEMO/home/grown/policy/bin/seed-policy`: regular file (`1` byte to
  `16 MiB`), owner-executable, not group- or world-writable, no SUID/SGID
  bits (use mode `0700`)

`manifest.json` pins the fixed executable `bin/seed-policy` by SHA-256 digest
(unknown fields are refused):

```
{
  "schema_version": 1,
  "enabled": true,
  "executable_sha256": "sha256:<64-lower-hex>",
  "timeout_ms": 2000
}
```

`timeout_ms` is optional; it defaults to `2000` ms and is clamped to
`100..=5000` ms. Compute the hex digest with `sha256sum` on Linux or
`shasum -a 256` on macOS.

Before every turn, `seedd` verifies permissions, copies `bin/seed-policy` into
a private single-link `0500` file inside a `0500` per-run directory under
`$DEMO/home/grown/.policy-runtime/`, and verifies the SHA-256 digest of the
copied bytes against `executable_sha256` before closing write descriptors and
spawning. Any digest mismatch, symlink, loose mode or malformed manifest fails
closed with `policy_integrity_refused` before the provider starts.

The staged executable runs confined in its own process group, with a fresh
`0700` working directory cleaned on exit, all extra file descriptors (`>= 3`)
closed on exec, a stripped environment (`LANG=C.UTF-8` and `TZ=UTC` only),
and a `64 KiB` cap on `stdin`, `stdout` and `stderr`. Network and Unix sockets
are denied: Linux enforces Landlock (read-only system paths, read/execute
staged directory, read/write private working directory) plus a seccomp-BPF
socket filter (or Landlock ABI 9+); macOS enforces Seatbelt with zero socket
or network grants. The process cannot read `seed.db`, `daemon.operator-key`
or `daemon.sock`.

On `stdin`, the subprocess receives one credential-free `SeedPolicySnapshotV1`
JSON line (`schema_version`, `session_id`, `launch_project_id`, `turn_number`,
`is_resume`, `provider`, `requested_model`, `requested_effort`,
`model_pinned_by_operator`, `effort_pinned_by_operator`,
`grown_instructions_digest`, `query_byte_len`, and `query_preview` up to
`4096` UTF-8 bytes). On `stdout`, it emits one `SeedPolicyPlanV1` JSON object
(unknown fields refused):

- required: `schema_version` (`1`)
- optional: `recommended_model` (<= 256 bytes), `recommended_effort`
  (<= 64 bytes), `recall_query` (<= 512 bytes), `recall_limit` (`1..=8`),
  `include_personal_recall` (boolean), `tail_guidance` (<= 2048 bytes; `\n`
  and `\t` allowed, other control characters refused) and `reason`
  (<= 1024 bytes)

Valid unpinned `recommended_model` and `recommended_effort` choices apply to
the turn; attempting to override an operator-pinned model or effort fails
closed with `policy_pinned_override_refused`. When recall is requested,
`seedd` runs bounded read-only memory recall scoped strictly to the session's
immutable launch project provenance, then appends recalled notes and
`tail_guidance` strictly after the user's turn text inside
`[seed-policy-tail]` ... `[/seed-policy-tail]`, leaving the system prompt,
grown instructions prefix and stored user message untouched. Timeout
(`policy_timeout`), stdio over `64 KiB` (`policy_output_too_large`), non-zero
exit or confinement failure (`policy_execution_failed`), or invalid plan JSON
(`policy_plan_invalid`) all fail closed before provider spawn.

## Probation gate

Before switching to a newly built `seedd`, run the currently trusted `seedd`
in `--probation-gate` mode against the candidate binary and your seed home:

```
/var/tmp/seed-demo/bin-<current>/seedd --probation-gate \
    --home "$DEMO/home" \
    --candidate /path/to/candidate/seedd
```

`--probation-gate` requires `--candidate <path>` and cannot be combined with
`--check`. `--home <dir>` binds the source home (else `SEED_HOME`, or the
default seed home; old-harness directories are refused with exit code `78`).
The candidate must be an executable regular file with no symlinks, no
group/world write bits and no SUID/SGID bits; any sibling `seed-turn-shim` or
`seed-agent-mcp` beside it is validated and staged read-only alongside it.

The gate runs entirely inside a private `0700` disk-backed scratch directory
and leaves live `$DEMO/home/seed.db` untouched:

1. **Isolated DB+WAL snapshot**: fingerprints live `seed.db` and `-wal` via a
   lock-preserving forked copy (plus `lstat`-only check of `-shm`) and writes
   an isolated `0600` SQLite copy into scratch (`source_db_mode` is
   `copied_from_home`, or `initialized_clean_baseline` when no `seed.db`
   exists yet).
2. **Boot 1 working turn**: stages immutable `0500` copies of the candidate,
   any sibling helpers and a local stand-in `claude` into a `0500` directory
   and starts the candidate in scratch isolation: on **Linux**,
   `--probation-gate` runs the candidate inside `CandidateLandlockFence`
   (requiring Landlock ABI 1+ for filesystem isolation and denying pathname
   UNIX-socket connect to live `daemon.sock` on Landlock ABI 9+, alongside
   `uid`/`nlink == 1`/`(dev, ino)` socket-alias checks); on **macOS**, run
   `--probation-gate` from an unconfined shell (`!already_confined()`, since
   XNU forbids nested Seatbelt profiles) so the gate launches the candidate
   directly in scratch isolation while candidate `seedd` enforces its own
   inner `daemon_git`, `seed-policy`, and `worker_fs_isolation = enforce`
   Seatbelt boundaries. The gate then checks `GetHealthStatus` and
   `GetDaemonInfo`, runs a canary turn in a scratch Git repo, and verifies the
   session completes with the persisted reply (`startup_ok`,
   `working_turn_ok`).
3. **SIGKILL and Boot 2 recovery**: starts a second held turn, waits until it
   is `Running`, sends `SIGKILL` to the candidate's process group, starts the
   candidate a second time against the same scratch home, verifies the canary
   session reconciles to `Interrupted` with Turn 1 history intact
   (`restart_recovery_ok`), then stops it cleanly with `SIGTERM` and confirms
   the scratch socket is removed (`operator_shutdown_ok`).
4. **Backward compatibility and live-DB check**: checks SQLite integrity and
   foreign keys, verifies `PRAGMA user_version`,
   `seed_schema_baseline_version`, baseline tables, columns, triggers and
   pre-existing core rows (`projects`, `sessions`, `conversation_events`,
   `seed_memory_items`, `issues`, `operator_todos`) remain intact, reopens the
   post-canary copy with the known-good `seedd` store and runs a rolled-back
   write probe (`backward_compatibility_ok`), and re-verifies the pinned-fd
   (`O_DIRECTORY | O_NOFOLLOW`) live home directory and
   `seed.db`/`-wal`/`-shm` fingerprint (`source_db_untouched`).

The command prints a `seed.probation_receipt/v1` JSON receipt on `stdout`
(diagnostic failures go to `stderr`) and exits `0` only when `passed` is
`true`, or non-zero otherwise (`1` on gate failure, `2` on invalid arguments,
`78` on refused home). Check `passed`, `failure_code`, `failure_detail`,
`candidate_sha256`, `source_db_mode`, `source_db_untouched`, the five `*_ok`
stage booleans and `compatibility_report` in the receipt.

## Seed agent control plane

When `seedd` launches a provider turn, it registers the sibling
`seed-agent-mcp` binary as MCP server `seed-agent` with `--seed` (exposing
strictly the MCP tools in `SEED_VERBS`, with no token accepted in tool
input). From a shell inside a session or for offline schema inspection,
`seed-rpc --seed` speaks the same closed surface against `--socket`,
`SEED_DAEMON_SOCKET_PATH`, or `SEED_SOCKET`:

```
seed-rpc --seed agent
seed-rpc --seed <Verb> --schema
seed-rpc --seed <Verb> --params '<JSON>' --validate
seed-rpc --seed <Verb> [--params '<JSON>']
```

For each turn, `seedd` mints a fresh 256-bit hex bearer token, retains only
its SHA-256 verifier in memory (cleared on daemon restart), injects it into
the provider subprocess as `SEED_SESSION_TOKEN` alongside `SEED_SESSION_ID`
and `SEED_MODEL_INVOCATION_ID`, and revokes it immediately on turn end,
interrupt, halt, or daemon shutdown. `seed-agent-mcp` and `seed-rpc` read
`SEED_SESSION_TOKEN` from the environment and attach it only to the
transport-only `session_token` RPC field (never `--params`); `seedd`
exhaustively redacts live bearers from persisted events and agent payloads.
Admission checks that the peer is a confined worker (`PeerScope::Worker`: on
Linux a scope under `seed-workers.slice` matching the exact minted
`seed-worker-<invocation_id>-<nonce>.scope` unit; on macOS launchd coalition
classification), that the verifier is live, and that the session is
`Starting` or `Running` on that `invocation_id` (refusing unrestricted peers
with `tokened_unrestricted_refused`, job scopes with
`session_token_from_job_scope`, unit mismatches with
`session_token_scope_mismatch`, unknown or revoked bearers with
`agent_verb_unknown_session_token`, and settled turns with
`agent_session_not_live`).

`LaunchSession` accepts an optional `issue` field (a canonical non-nil Issue
UUID string or a positive `display_number`). It requires a resolved
`project_id` (`launch_issue_requires_project`) and an unarchived Issue in
that project (`issue_not_found`), records `seed_issue_binding:<session_id>`
in `daemon_settings`, and removes that binding if the fresh launch fails
before starting.

Every RPC request is admitted under `Access::Operator`, `Access::Agent`, or
`Access::Public` (two authenticated authority relations plus unauthenticated
public reads):

- **Operator** (`Access::Operator`): connects from an unrestricted peer
  (`PeerScope::Unrestricted`) presenting `daemon.operator-key` and **no**
  `SEED_SESSION_TOKEN` (`credential_conflict` if both are sent;
  `tokened_unrestricted_refused` if an unrestricted peer sends a session
  token). Operators have the full daemon RPC surface (`LaunchSession`,
  `ContinueSession`, `InterruptSession`, memory, issues, config,
  subscriptions).
- **Confined worker** (`Access::Agent`): connects from `PeerScope::Worker`
  with its live peer-bound `SEED_SESSION_TOKEN` and is routed exclusively
  through the closed `SEED_VERBS` catalog (other `Agent*` methods fail with
  `agent_verb_not_in_seed`; operator methods fail with
  `worker_scope_operator_rpc_denied`). `SEED_VERBS` spans four agent verb
  families (exposed via both `seed-agent-mcp --seed` `rsi_control_*` MCP
  tools and `seed-rpc --seed`) plus the two RPC-only reads:
  - **Authority catalog**: `AgentGetAuthorityCatalog`
    (`rsi_control_authority_catalog`) for inspecting available Seed verbs and
    schemas.
  - **Issue verbs**: read, list, create, update, status transition,
    dependency management, event history, archive and restore on scoped
    project Issues.
  - **Session status and event reads**: `AgentGetStatus`
    (`rsi_control_get_status`) and `AgentReadSessionEvents`
    (`rsi_control_read_session_events`).
  - **Child lifecycle**: `AgentSpawnChild` (`rsi_control_spawn_child`),
    `AgentContinueChild` (`rsi_control_continue_child`) and `AgentHalt`
    (`rsi_control_halt`).
  - **RPC-only reads** (no MCP tool): `GetHealthStatus` (worker-safe view
    omitting `startup_recovery_preserved_sessions`) and
    `GetDaemonCapabilities`.
- **Public reads** (`Access::Public`): tokenless requests without
  `daemon.operator-key` receive only `GetHealthStatus` and
  `GetDaemonCapabilities` (`TOKENLESS_WORKER_READS`).

Worker calls are further bounded by lineage and Issue ownership:

- **`parent_id` child lineage (`seed_controls`)**: a session controls itself
  and its descendants along `sessions.parent_id` up to `8` hops
  (`MAX_CONTROL_DEPTH`), failing closed on missing rows, cycles, or deeper
  chains. `AgentGetStatus`, `AgentReadSessionEvents`, `AgentContinueChild`
  (controlled child only, never self), and `AgentHalt` (controlled child, or
  explicit `self_halt: true`) are restricted to this controlled cohort.
  `AgentSpawnChild` is root-only (`agent_spawn_not_root`), spawns leaf kinds
  up to `8` active direct children (`agent_spawn_child_limit_exceeded`),
  inherits the caller's project and workspace provenance, and may bind an
  Issue already in the caller's `Reach`.
- **`Reach`**: an unarchived Issue in the caller's current `project_id` that
  is bound to (via `LaunchSession.issue` or `AgentSpawnChild.issue`) or
  created by the caller or a controlled descendant in that project. Issue
  reads, lists, updates, event reads and dependency changes require `Reach`
  (unreached, archived, or foreign Issues fail uniformly with
  `issue_not_found`).
- **`CreatorReach`**: requires both `Reach` and that `created_by_session_id`
  belongs to the caller or a controlled descendant in that project. Status
  transitions (`AgentUpdateIssueStatus`) and creator-gated Issue lifecycle
  mutations (archive and restore) require `CreatorReach`; bound-only Issues
  created outside the controlled lineage fail with
  `issue_status_requires_creator`.

## Standalone export rehearsal

To rehearse a clean standalone source export from tracked `HEAD` using only
Bash and POSIX tools (Linux or macOS), run from the checkout root:

```
scripts/seed/rehearse-export.sh --check-only
```

To materialize the verified tree as a fresh single-commit orphan Git
repository on branch `main` (zero parents, zero remotes, zero hooks and no
attribution footers), pass a new or empty target directory:

```
scripts/seed/rehearse-export.sh --out /var/tmp/seed-export
```

`rehearse-export.sh` reads `scripts/seed/export-allowlist.txt` (override with
`--allowlist <file>` or `--repo <dir>`), strips excluded workspace members
from the staged `Cargo.toml` and `Cargo.lock`, refuses symlinks, unlisted or
forbidden paths, private keys, secret tokens, hardcoded personal home paths
and local harness state references, and checks offline `cargo metadata` for
all five Seed binaries (`seed`, `seedd`, `seed-agent-mcp`, `seed-rpc`,
`seed-turn-shim`) before touching `--out`. Add `--verify-cargo-check` to run
offline locked `cargo check --workspace --all-targets --offline --locked`,
and `--verify-cargo-test` to run offline locked
`cargo test --workspace --lib --offline --locked`. Both run inside an owned
disposable staged copy with a private `CARGO_TARGET_DIR`, leaving `--out`
free of `target/`, `Cargo.lock` edits and temporary markers. Combine
`--check-only --out <dir>` to re-validate an exported directory in place. On
success it prints `rehearse-export: clean (<N> files, tree <sha>)`; on
failure it exits non-zero without creating `--out` or leaving `.git` history.

To rehearse the two standalone split repositories (`protocol` for
`crates/rsi-common` and `crates/rsi-scoped-receipt` via
`scripts/seed/export-allowlist-protocol.txt`; `terminal` for `crates/rsi`
and `crates/rsi-tui-base` via `scripts/seed/export-allowlist-terminal.txt`),
use `scripts/seed/rehearse-export-split.sh` (use `/private/var/tmp/...` on
macOS and `/var/tmp/...` on Linux, because `rehearse-export-split.sh` refuses
symlinked `--protocol-dir` ancestors and `/var` is a symlink on macOS):

```
scripts/seed/rehearse-export-split.sh --target protocol --check-only
scripts/seed/rehearse-export-split.sh --target terminal --check-only
scripts/seed/rehearse-export-split.sh --target protocol --out /var/tmp/protocol-rsi-seed \
    --verify-cargo-check --verify-cargo-test
scripts/seed/rehearse-export-split.sh --target terminal --out /var/tmp/terminal-rsi-seed \
    --protocol-dir /var/tmp/protocol-rsi-seed --verify-cargo-check --verify-cargo-test
```

`rehearse-export-split.sh` accepts `--target protocol|terminal`, `--out <dir>`,
`--protocol-dir <dir>`, `--check-only`, `--verify-cargo-check` (offline
`cargo check --workspace --all-targets --offline`), `--verify-cargo-test`
(offline `cargo test --workspace --lib --offline`) and `--repo <dir>`.
Without `--protocol-dir`, `--target terminal` rewrites its `rsi-common` and
`rsi-scoped-receipt` path dependencies and cross-repo `#[path]` references to
the default sibling layout (`../protocol-rsi-seed` beside the exported
terminal checkout). With `--protocol-dir <dir>` (valid only for
`--target terminal`, and required when combining `--target terminal` with
`--verify-cargo-check` or `--verify-cargo-test`), it rewrites them to that
exported protocol checkout path and validates its referenced files. On
success it prints `rehearse-export-split: clean (<target>, <N> files, tree <sha>)`.

## What runs

Use Linux with Bash 5.1+, Git, jq, util-linux, procps and disk-backed `/var/tmp`,
or macOS with stock `/bin/bash`, Git, jq, `lockf`, `dscl`, `uuidgen`, `sysctl`,
`lsof` and disk-backed `/private/var/tmp`. Each mode reuses its own directory
under `/var/tmp/seed-demo/` on Linux or `/private/var/tmp/seed-demo/` on macOS.
Set `SEED_DEMO_ROOT` to an absolute physical directory to override the root
(for example `SEED_DEMO_ROOT=/private/var/tmp/seed-mac-standin-$$` on macOS).
It contains `repo/` with one initial commit, `home/` with sessions and their
sandboxes, `home/tui.log` and daemon logs in `logs/`.

Each time the daemon starts, it creates a fresh private key in
`home/daemon.operator-key` (mode 0600), including on your first start with
an older demo home. The launcher and terminal read it automatically. If the
terminal says **Cannot authenticate with daemon.operator-key. Retrying…**,
check that it uses the same home as the daemon. Keep the key private.

- **Default** uses `real/`, your normal Claude login and network. On Linux it
  uses systemd user scopes with resource limits, enters a user scope
  automatically if needed, and requires a working user manager. On macOS it
  runs directly outside any Seatbelt profile so `seedd` can confine its own
  children with Seatbelt. `claude auth status` runs without inherited API keys
  or agent variables.
- **Offline** adds `--stand-in` before the directory. On Linux, run inside a
  user scope; Bubblewrap masks the operator home, old checkout, Cargo, build
  volume and user bus, and isolates networking and PIDs. On macOS, `seedd`
  applies Seatbelt to its own children and macOS forbids nested Seatbelt
  profiles, so the launcher does not wrap `seedd` in `sandbox-exec`; instead it
  isolates with `env -i`, `HOME` under `stand-in/user`, `SEED_HOME`,
  `SEED_DAEMON_SOCKET_PATH` and `SEED_SANDBOX_BASE` under the demo root,
  off-limits path guards (including `/private/var` and `/private/tmp`
  canonicalisation), stand-in `claude`, `systemctl` and `systemd-run` tools
  with no real provider CLIs on `PATH`, and an `lsof` check on `seedd`. A local
  Claude substitute replies **PONG from the stand-in provider**. If your built
  binaries live inside `~/.rsi` (such as an old-harness sandbox), copy the five
  executables outside `~/.rsi` (for example under `$SEED_DEMO_ROOT/bins`) before
  running `try-it.sh`, since the off-limits path guard refuses paths under
  `~/.rsi`.

On Linux both modes use `flock` on the mode directory and track the daemon
session with `setsid` and `pgrep -s`; on macOS they use `lockf` on the mode
directory, check all `07777` mode bits via `stat -f %Op`, compare lowercased
off-limits paths on case-insensitive APFS (and guard `/var/tmp/seed-demo` and
`/private/var/tmp/seed-demo` when `SEED_DEMO_ROOT` is overridden), and track
the daemon and any reparented workers with `set -m`, `pgrep -g`, `pgrep -P`,
`pgrep -f` and `lsof +D`. When `SHA256SUMS` is present in the binaries
directory, both Linux (`sha256sum -c --strict`) and macOS (`shasum -a 256 -c
--strict`) verify all five executables fail-closed. Both restore the tty with
`stty`.
`seed-rpc` checks the explicit socket path. The launcher verifies ownership,
mode 0600 and the daemon PID in `GetHealthStatus`. It does not inspect kernel
peer credentials. On exit it waits for its children and checks the socket and
daemon process session or group. Real runs on Linux also compare systemd units
and leave existing shared slices alone. Offline descendants on Linux die with
the PID namespace.

Leave **Worker filesystem isolation** on **enforce**. A saved weaker setting
stops startup. On macOS, running `try-it.sh` inside an already Seatbelt-confined
process also stops startup fail-closed because macOS forbids nested Seatbelt
profiles. The launch can still fail the fence canary or login expiry check.
The launcher prints preserved sessions on startup and exit. In `GetHealthStatus`
look under `result.startup_recovery_preserved_sessions` for `login_cleanup_pending`.
The sandbox login copy could not be removed. An interrupt of that session or
the next daemon start retries removal.
