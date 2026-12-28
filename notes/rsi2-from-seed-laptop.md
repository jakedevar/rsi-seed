# What RSI 2 should not have to find out again (rsi-seed laptop, 12-28)

rsi-seed stopped on the operator's order (12-28 05:31Z). This is the laptop's closing record.
Host: Linux 7.3.10, Landlock ABI 11, git 2.56.1, codex-cli 0.180.0.
**Measured** = seen on this host. **Read** = read in code, not run. **Inferred** = neither.

## 1. Private /tmp (hub #9766): not working

- Branch `rsi/027dd0b0-8f01-4296-83d1-c436719a5c42`, tip `4eca4606afa4`: unfinished, never compiled as a whole.
  Last checked point `f4f16fe58791`: compiles, no tests run on that merge.
- **Measured** at `ec5b3cea` outside any fence: the private `/tmp` is never mounted ("Invalid argument").
  Cause (standalone script): a directory descriptor opened before `unshare(CLONE_NEWNS)` cannot be the
  source of a bind mount. Opened after it, it binds.
- Fix `9e10739a` (reopen after unshare with `openat2` RESOLVE_NO_SYMLINKS, compare device and inode with the
  pinned descriptor, bind the new one): **never run outside a fence**.
- Never shown: that the mount grants no new right (unmount, cover); that shell and jobs share it.
- **Measured** with plain `unshare` (own uid mapped only): root-owned files show as the overflow user, and
  `ssh` exits 255 "Bad owner or permissions on /etc/ssh/ssh_config.d/...". `ssh -F none` works.
  **Inferred:** the same under unprivileged bubblewrap (not tried). So git over ssh breaks in any fence that
  is a user namespace, unless that is handled first.
- Design that still looks right: bind the session's own directory on `/tmp` (not tmpfs: shell and jobs are
  separate processes and must see the same files); mount before Landlock restrict; the bound directory needs
  its own rule; if anything the session needs lives under `/tmp`, skip and say why; leave `/var/tmp` denied.
  macOS has no mount namespaces: declare the limit. Some hosts refuse unprivileged user namespaces: probe.
- Traps: a test that skips when the code under test fails hid the total failure (decide the skip with an
  independent probe). **Read:** once a session's tmp identity is recorded, a missing `.rsi-tmp/tmp` refuses
  every later turn, and `git clean -xfd` deletes it; file tools inside the daemon do not see the mount.

## 2. Codex helper agents: switching off and counting

Codex starts helpers of its own. In one run a helper used 1.31M input tokens that Seed never recorded; in
another the reply called its helper a review by "a second model family" though it was the writer's family.

**Switching off.** Best candidate: `-c agents.enabled=false`.
- **Measured** offline (`codex debug prompt-input -c 'model="gpt-6.3-astra"'`, no network, empty `CODEX_HOME`):
  default prompt 54,853 bytes naming `spawn_agent` 8 times; with `agents.enabled=false` 43,837 bytes, 0 times.
  Only tried with that model.
- `-c features.multi_agent_v2.enabled=false`, `--disable multi_agent` and `--disable multi_agent_v2` changed
  nothing. The model catalog itself picks the version (`codex debug models --bundled`): v2 for the gpt-6.x
  models and gpt-5.6-sol/terra, v1 for gpt-5.6-luna, none for gpt-5.5. `multi_agent_v2` lists as off here,
  yet our run used v2.
- **Not proven:** that the tool is gone from the request and a real session cannot start a helper. Cheap proof:
  point Codex at a local fake model endpoint and read the `tools` array, or one real run told to use a helper.
  Put that check in RSI 2's tests: the switch can change with a Codex version.

**Counting** (**measured** from two runs' files):
- Every helper writes its own `rollout-*.jsonl` under `$CODEX_HOME/sessions/YYYY/MM/DD/`.
- `session_meta.source` is `{"subagent":{"thread_spawn":{parent_thread_id, depth, agent_path, ...}}}`,
  `thread_source` is `subagent`, `session_id` is the root thread's id. The model is in `turn_context`.
- Tokens: the last `token_count` event's `info.total_token_usage`. A file's total covers only its own calls
  (the sum of `last_token_usage` equals it, parent and helper), so a session is the **sum over files**.
- The parent file shows `spawn_agent` / `followup_task` calls; Seed's tool events showed only `shell`.
  A second Codex home directory can show the same files again: count each file name once.

Claude: Seed passes the delegation tools in `--disallowedTools` (**read**, not tested here).

## 3. Other lessons

Logins and the official programs
- A copied Claude login dies when another Claude process renews the original (`provider_auth_invalid` or
  "OAuth token revoked" mid-run). Do not copy it; let the program own its login.
- Seed left a copy of the Codex login in the session's scratch after the run ended. Delete it at session end.
- Codex: the daemon must know the `codex_token_count` event, or live usage is lost on interrupt (fixed,
  `b85d6ce19f`). Seed records no cost for Codex.

Ending a run (bubblewrap)
- `--die-with-parent` kills the sandbox before the daemon can record "Interrupted"; without it a SIGKILLed
  daemon leaves sandbox and provider alive. The hub's repair `61910e1dad`: the launcher ends the sandbox by
  the pid and pid namespace bwrap reports (hub's test; not re-run here).
- **Read:** a real provider in a daemon-made systemd scope outlives a killed daemon. Give each run one cgroup
  that the launcher owns and ends; never kill by process name; report clean only when it is empty.
- **Measured** at this stop: `systemctl --user stop` of two run services also ended their provider scopes.

Fence and checks
- A fenced agent cannot start namespaces, mounts, bwrap or the daemon, and cannot use `/var/tmp`. Every
  "failing check first" on fence or daemon code rested on an outside runner. Give agents a way to ask for it.
- Do not trust a session's own report of tests or reviews: read the records.
- A fenced bash whose stdin is a socket and whose `SHLVL` is below 2 reads `~/.bashrc` and prints
  "Permission denied". Set `SHLVL=2` (`79bd5f5499`).
- Host-dependent test: a wait loop scanning `/proc` failed with ~557 processes and passed in a private pid
  namespace.

Git
- Never read git's files by hand; ask git (`git config --file F --no-includes --null --list`,
  `rev-parse --resolve-git-dir`).
- `objects/info/alternates`: git unquotes a quoted line and keeps a trailing space. `count-objects -v` C-quotes
  unusual paths and silently omits a missing target. Under bubblewrap, not mounting the outside store is the
  real barrier.
- A session sandbox does not inherit the repository's local identity, so it commits with the login's global
  email. Set the identity in every sandbox (public repository).

Operating
- Commit and publish after each step: unattended runs die (login, restart, a stop like this one).
- A session's build output is 12-16 GB, check trees more. Give it its own directory, a free-space floor, and
  delete it at the end.
- On the hardest task (`#9751`), `gpt-6.1-terra` gave up twice; `gpt-6.3-astra` finished it over several runs.

## 4. Per item (hub number: branch `rsi/<id>`, last commit, what works)

"rolling" = already on rolling `ab61ea6841`. "candidate" = only on the hub candidate (`bf04d553`), not landed.

| item | branch id | last commit | state |
|---|---|---|---|
| 9722 first try | dee85e15 | 727f86a1b7 | refused in review; superseded by the rework |
| 9735 /srv mask | 42b58ce6 | 7a69b71221 | rolling; stand-in works without /srv/rsi-build |
| 9749 git identity | 3d8168a6 | 9012f01616 | rolling |
| 9749 rework | 15eef7ed | d7fd290e93 | rolling; sandbox gets the repo's name and email only |
| 9751 build directory | 27369fa1 | c790c2d90b | rolling; per-session build dir, fence grant, space floor |
| 9744 Codex tokens | 1ab645c8 | 63674ca70d | rolling (b85d6ce19f); tokens survive interrupt |
| 9743 orphaned run | 4a4ac895 | ec33bf30bb | candidate; kill of the script ends the run; hub added 61910e1d |
| 9722 rework | e9bac092 | 1c0cea8750 (take f954a7bc97) | candidate; jobs use the pinned toolchain; tip is a carrier, do not merge it |
| 9723 F2 shell error | 6a1cdb96 | 79bd5f5499 | candidate; no profile error in a fenced shell |
| 9777 config check | a1c8b82d | a5b5e33bd5 | candidate; config read by git; alternates gap remains |
| 9723 F1 | e08a9edf | fcfebebc8e | dropped: two rsi-common tests fail |
| 9766 private /tmp | 027dd0b0 | 4eca4606af | **does not work** (section 1) |
| 9786 alternates | 95f56622 | ac06c7bb89 | tests only, never run; no fix. Do not land |
| 9790, 9793 | - | - | not started |

9786, open question: whether a borrow gets through was not tested. **Read:** the git read domain cannot open an
outside store, so a checkout that needs borrowed objects should fail late. Also **read:** a Seed sandbox's own
alternates point outside it, so "every alternate stays inside" would refuse Seed's sandboxes.
