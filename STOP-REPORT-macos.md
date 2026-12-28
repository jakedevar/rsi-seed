# macOS seat: report at the stop (12-28 05:31Z)

Nothing below is landed unless it says so. All branches are published.

## Items

| Item | Branch, last commit | What works |
|---|---|---|
| #9731, #9736, #9720, #9737 | on rolling | Landed. |
| #9750 with #9781, small version | `rsi/85ff4b7a-1ad4-43e1-a7ae-58ad21b0ee0b`, `e3c8360` (an empty "Unfinished" marker on `55604f2`) | At `fab1053`, real Claude runs of 5m46s and 13m07s passed while the login file was stale. At `55604f2` (R1-R4, not reviewed): rsid-providers 997/0; first half of seedd only no-reply timeouts under load that passed on rerun. Second half, bundle and long run not done. |
| #9750, first large version | `rsi/f9ac948b-fec5-4ba6-963b-15ac04f78264`, `9e7170a` | Refused by review. Do not use. |
| #9761, cut as ruled | `rsi/acd90b34-a22f-4be1-948f-7b2674102932`, `4ab3f67` | rsid-providers 1029, run_session_cli 14/14. No full suites, export scan, real run or review. |
| #9789 | same branch: `403f4d9`, `c89a247`, `4b2fced` | A real gpt-6.3-astra session answered in Seed. Not reviewed. `403f4d9` must never be used without `4b2fced`. |
| #9791 | `rsi/6e68e908-7884-494d-b0d0-6a6ae23ed94a`, `354bca0` | Goal tests 21/21, fence 95/95 on macOS. Not reviewed; Linux not run. |
| #9757 | `rsi/7ac8a173-dc2f-4e90-8d44-4c740bc1fcee`, `0bd6f22` | 9/9 with stand-ins. Never landed anything. |

## For a later system: Codex "Failed to synchronize managed preferences" (-32600)

- Cause: Codex reads macOS preferences through cfprefsd's POSIX shared memory.
  A Seatbelt profile with `(deny ipc-posix-shm*)` refused
  `ipc-posix-shm-read-data` on `apple.cfprefs.<uid>v1` and
  `apple.cfprefs.daemonv1`. Both are needed.
- Trap: allowing that read also let the confined process read AND write every
  preference domain of the user through cfprefsd (a scratch write persisted).
  Also deny `user-preference-read` and `user-preference-write`, and allow the
  read of `com.openai.codex` only (a managed Codex configuration lives there).
- Proof needs no login: a profile whose only denial is POSIX shm gives the same
  error. Denials show in the kernel log (`log stream`, sender `Sandbox`).
- Unproven: a machine with managed Codex preferences; a real Claude session
  under the changed profile. Codex logs other denials that did not stop it.

## For a later system: the Claude login in the macOS Keychain

- On this Mac (Claude CLI 2.1.357) the CLI renews into the Keychain only. The
  file `~/.claude/.credentials.json` went stale and expired while the item was
  fresh; the CLI's `/cost` refresh command did not update the file. Take the
  later `claudeAiOauth.expiresAt` of the two.
- Item: generic password, service `Claude Code-credentials`, account = the OS
  user. An item under another account name can exist: always pass the account.
- Read: `/usr/bin/security find-generic-password -s "Claude Code-credentials"
  -a <user> -w`, stdin closed, a short time limit (it may want to prompt). Exit
  44 is "no item". Without `-w` or `-g` it gives attributes and dates only.
- A real session started and answered with the file stale. That the daemon used
  the item is inferred; the read itself was not observed.
- A fenced session could not find the item; with the fence off the same query
  could.
- Tests cannot reach the real item if it is read only when the config directory
  is `.claude` under the home from the password database, not `$HOME`.
- Not checked: the item's name when `CLAUDE_CONFIG_DIR` is set.
- A session can always read its own login copy. What the daemon must not do is
  write or chmod through an existing name (a planted hard link): new file,
  O_EXCL, 0600, through the directory's descriptor, then rename.
- Antigravity's login was in the Keychain only, so Seed refused its launch.

## Other macOS traps

- Unix socket paths are short (about 104 bytes); a long TMPDIR breaks daemons.
- `/tmp` and `/var` link into `/private`; compare canonical paths.
- A cleared environment without `USER` makes `claude` report no login.
- `(deny process-fork)` means no child processes at all. With fork allowed,
  children can leave the process group or session and outlive the run; there is
  no Linux-like `setsid` deny. #9791 sweeps them with `sandbox_check`, which
  does nothing if the daemon itself dies.
- `/bin/ps` is not permitted inside the running system's daemon jobs, so 11
  run-session and smoke tests fail there, at the base commits too.
- Two `client::reconnect_tests` (`fire_and_forget_reopens_a_closed_connection`,
  `todo_close_reopens_a_connection_the_daemon_closed`) time out on macOS,
  outside any sandbox too. Cause unknown.
- The operator check can fail closed (`operator_key_from_agent_scope`) when a
  process of the same coalition is just exiting.

## Lessons from the reviews

- Mask secrets by one general rule; a list of known shapes kept leaking.
- Only a failure that ends the turn may give the provider's reason; a failed
  tool's text must never pose as it.

## State left behind

No Seed, provider or test process is left. Build targets and program bundles
are removed; repositories, branches and Seed homes are kept. Login copies found
by name were deleted unread. Scheduled wakes and open work orders are cancelled.
