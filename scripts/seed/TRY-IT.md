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
`unverified` and expires after 14 days. A note you corrected is yours and
`verified`.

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
4. Press **c** to correct the selected note. Change the text and press
   **Ctrl+S**. Look for **Memory corrected** and the new note selected. The
   old note is kept as `superseded`; press **h** to see it. **Esc** cancels
   the form.
5. Press **d** to delete the selected note. The question starts on **No**.
   Press **y**, or **Tab** and then **Enter**, to delete. The text is erased
   and cannot be brought back; a `deleted` stub stays in the history.
6. Press **Esc** to close the pop-up.

If the daemon does not answer a correction or a deletion, the terminal says
that it was not confirmed, sends nothing a second time and reads the list
again, so you see what the daemon holds.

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
- `seed memory correct <id> --text TEXT` replaces a note's text; `--text -`
  reads the text from standard input.
- `seed memory delete <id> [--yes]` shows the note and asks before it erases
  the text; without a terminal it needs `--yes`.

`<id>` is the full id or its first characters when they fit one note only.
The four commands are refused inside an agent session: the memory is yours.
The terminal cannot write a new note yet.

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
