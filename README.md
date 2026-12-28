# Seed

Seed runs coding agents from a terminal. Its local daemon starts each session
in a sandbox at a committed Git revision. Inspect the diff in the terminal
and choose which changes to bring back to your checkout.

When Seed creates a sandbox, it copies `user.name`, `user.email` and
`user.useConfigOnly` from the checkout's local Git configuration. It leaves
unset keys to the worker's usual Git settings. Hooks set with `core.hooksPath`
in the checkout do not run in a sandbox.

## Build and stage the five programs

Use Bash from the repository root with Git, a C toolchain and rustup.
The first build downloads dependencies and the nightly in `rust-toolchain.toml`.
Use disk-backed, executable `/var/tmp` for staging. The Linux offline demo
hides your home directory and `/tmp`.

```bash
cargo build --locked --workspace --target-dir target --bin seed --bin seedd \
  --bin seed-agent-mcp --bin seed-rpc --bin seed-turn-shim
bins=$(mktemp -d /var/tmp/seed-bin.XXXXXXXX)
bins=$(cd "$bins" && pwd -P)
programs=(seed seedd seed-agent-mcp seed-rpc seed-turn-shim)
for name in "${programs[@]}"; do cp "target/debug/$name" "$bins/"; done
```

## Choose a build disk

In Settings under Agent Builds, set **Build-volume directory** (`build_volume_dir`)
to the absolute path of an existing disk directory you own. Use a real directory
without symlinks or group or other write access. Keep it separate from the Seed
home, `~/.config`, `$XDG_CONFIG_HOME` and `~/.local`. It must be outside Git
repositories and system trees such as `/usr` and `/opt`, and must not contain
a registered project.
An ordinary directory such as `~/.cache/seed-builds` works. Leave worker isolation on
`enforce` and restart the daemon. Set the path to empty and restart to restore
the default sandbox locations. Changing the setting leaves existing output in place.

If either stored build setting fails its startup check, you can still open Settings. Seed
refuses new sessions, continued turns and jobs without falling back to the
sandbox disk. Fix or clear the directory, or replace an invalid free-space
floor with a whole number of GiB, then restart `seedd`.

The session shell and its jobs share `<build_volume_dir>/<session UUID>` as
their Cargo target. Once the session and its jobs finish, you can remove that
directory. The checkout and its edits stay in the sandbox.

**Minimum free build space (GiB)** (`build_min_free_gib`) applies immediately
on the selected disk, or the sandbox disk by default. Below that floor Seed
refuses new launches, continuations and jobs. Running work continues. The
default of zero disables this check. The sandbox allocation limit still applies.

## Verify the line

Run full verification outside a fenced session. Checks that need a
pseudo-terminal or a nested sandbox cannot run reliably inside one.
The fence denies writes to `/var/tmp`. On Linux, when the namespace probe
succeeds and the mount would hide no required path, the session shares
`<sandbox>/.rsi-tmp/tmp` at `/tmp`. Otherwise `/tmp` stays denied and
the session record explains why. Use `$TMPDIR` for portable scratch space.

From the root, run `scripts/seed/verify.sh` with jq and the build tools
above. It runs [the verification list](scripts/seed/verify.json), including
the export rehearsal against committed HEAD. It reports all failed steps
at the end and exits nonzero even for known failures. Use `--list` to print
the steps as JSON lines without running them.

## Try it offline

Keep the same shell. Use an interactive terminal with jq. On Linux you need
Bash 5.1+, util-linux, procps, Bubblewrap and a working systemd user manager.

```bash
systemd-run --user --scope --collect -- "$PWD/scripts/seed/try-it.sh" --stand-in "$bins"
```

On macOS, run outside Seatbelt with stock Bash, lockf, dscl, uuidgen,
sysctl and lsof. Run `scripts/seed/try-it.sh --stand-in "$bins"` directly.

Follow [the walkthrough](scripts/seed/TRY-IT.md) to open the demo project
and get a PONG. Add `--preflight` before the directory for startup checks
only. Omit `--stand-in` to use your logged-in Claude CLI and the network.

## Prove an upgrade and rollback (Linux only)

Use two distinct, trusted bundles. In a separate checkout, stage the older
revision first and run `OLD_BINS=$bins`. In the same shell, return to the new
checkout and repeat the build and staging steps to set `bins` to the new
directory. Each bundle needs only the five executables and `SHA256SUMS`.
Generate checksums for these local builds and run the proof from the new root.

```bash
for dir in "${OLD_BINS:?stage the old build first}" "${bins:?stage the new build}"; do
  (cd "$dir" && sha256sum "${programs[@]}" > SHA256SUMS)
done
scripts/seed/prove-upgrade.sh "$OLD_BINS" "$bins"
```

The offline proof needs Bubblewrap with nested namespaces, systemd tools,
GNU coreutils, Git, jq, socat and sqlite3. A default rustup or system Rust
toolchain enables the real Cargo checks. `U3b SKIP` leaves those unproven.

## Run one session or smoke-check a bundle

Run one headless session against a staged bundle and read its JSON result
(stand-in offline, or omit `--stand-in` for your logged-in provider; add
`--attach --socket PATH` with the operator key on stdin to use a running daemon):

```bash
scripts/seed/smoke-session.sh "$bins"
scripts/seed/smoke-session.sh --real --provider Claude --model claude-haiku-4-5-20251001 "$bins"
scripts/seed/try-it.sh --preflight "$bins"
```

Run both the `--real` smoke check and the bundle's own `try-it.sh --preflight`
before pointing a launcher at a new bundle.

Jobs and session shells use the channel a checkout's `rust-toolchain.toml` or
`rust-toolchain` names only if it is already installed under `toolchain_root`
(default: your rustup toolchains directory): rustup's channel resolution, linked
toolchains, aliases and a configurable resolver are not supported.

Own-daemon mode uses a throwaway home by default and removes it on exit, which
takes the session's sandbox and file edits with it. To keep a session's file
edits, either pass `--home DIR`, pass `--keep-root`, or use `--attach` against
a daemon that is already running.

If an own-daemon script is killed, its daemon interrupts the session and exits
by itself; the throwaway root then stays, with the home and `logs/seedd.log`.
The daemon also ends a run that is still going `owner_stop_secs` after its
`--timeout`. That key of the `--config` file (30 by default, 5 to 300) also
bounds how long the daemon may take to exit.

The run's client (`seed-rpc run-session`) gives up once nothing listens on the
daemon's socket, and exits 1 with reason `daemon_gone`. It waits 2 s when the
run started its own daemon. With `--attach`, a daemon may be restarting, so it
waits for `reconnect_secs` from the `--config` file (60 by default, 1 to 3600).

## Check a project's goals

In a registered Git project, commit `.seed/goal-tree.json` and the executable
files it names. This example expects an executable `checks/welcome` that
exits zero when the welcome line is present.

```json
{
  "version": 1,
  "project": "Welcome note",
  "goal": {
    "id": "G1",
    "intent": "Welcome a reader",
    "holds": "The greeting is present and friendly.",
    "children": [
      {
        "id": "L1",
        "intent": "Include the greeting",
        "holds": "The welcome line is present.",
        "checks": [{
          "kind": "machine",
          "name": "welcome",
          "asserts": "The welcome line is present.",
          "run": {"kind": "command", "program": "checks/welcome"}
        }]
      },
      {
        "id": "L2",
        "intent": "Check the tone",
        "holds": "The operator approves the greeting.",
        "checks": [{"kind": "human", "question": "Does this sound friendly?"}]
      }
    ]
  }
}
```

With the daemon running, use these operator commands from the project.

```bash
seed goal status
seed goal run
seed goal show --out goals.html
```

Open the file locally and select a node to inspect its checks. Copy the full
commit ID from the page or status output. To approve, run
`seed goal answer L2 --commit <full-id> --text "Your response"`. Add `--reject`
to reject. If HEAD has moved, review the new commit before answering.
Use `--question` with the exact wording if a leaf asks several questions.
All checks, including approvals, apply to the current commit. Commit a
repair, run the checks again and regenerate the page to see the new results.
To link leaf `L1` to Issue 42, put `"issue": 42` on the leaf and add the label
`goal-leaf:L1` to the Issue.

Machine checks run project code. Review the commit before running it.
Seed requires enforcing worker isolation and runs each executable with
literal `args` in a read-only copy of the committed files. Each job has a
private writable temporary directory and a clean environment. Only regular
files with UTF-8 paths are supported. The [goal policy](crates/rsi-common/data/goal_tree.json)
sets the system directories, timeouts and size limits.
