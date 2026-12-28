# Seed

Seed runs coding agents from a terminal. Its local daemon starts each session
in a sandbox at a committed Git revision. Inspect the diff in the terminal
and choose which changes to bring back to your checkout.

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

## Verify the line

From the root, run `scripts/seed/verify.sh` with jq and the build tools
above. It runs [the verification list](scripts/seed/verify.json), including
the export rehearsal against committed HEAD. It reports all failed steps
at the end and exits nonzero even for known failures. Use `--list` to print
the steps as JSON lines without running them, and `--tier short` for the
few checks that every change of code needs.

## Land a change

From a checkout of `rolling`, with jq and the build tools:

```bash
scripts/seed/land.sh --check-only COMMIT...   # everything but the push
scripts/seed/land.sh COMMIT...
```

In a clone of its own it merges each commit onto the fetched `rolling` and
runs the short tier, the tests of each package the change touches and of the
packages declared to depend on it. It then pushes a fast-forward and runs
the whole list, which takes over an hour. A change of documentation alone
runs only the checks that read it. The `land` section of
[the list](scripts/seed/verify.json) holds the branch, the time limits, the
dependents and the security-sensitive paths.

A failing test is run again, alone, at the head and at `rolling`. It holds
the landing unless `known` names it with an Issue number, both on `rolling`
and in the change. A command that hangs always holds, because whatever came
after it never ran. Results are kept in `~/.seed-land`: run the same command
again to skip what was green at the same commit, or to finish a full list
that was interrupted.

Progress goes to stderr and one JSON object to stdout. The exit status is 0
when landed or checked, 1 when nothing landed (`status` says why), 2 on an
error, and 3 when it landed but the full list is red. `full.reverts` then
names the commit at fault and the command that reverts it.

### Record a review

A change to a security-sensitive path needs an accepted review by another
model family. Whoever runs the review writes
`~/.seed-reviews/<commit>.json`:

```json
{"commit": "<40 hex>", "verdict": "accepted",
 "author_family": "anthropic", "reviewer_family": "openai"}
```

The families are those of `land.review.families`; the author may also be
`human`. Name the commit you pass to `land.sh`. If the merge combines its sensitive
files with other changes, `review.not_as_reviewed` lists them and the record
must name the merged `head` instead. A fenced session cannot write to that
directory. A session that runs unfenced can write whatever its operator can.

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

Own-daemon mode uses a throwaway home by default and removes it on exit, which
takes the session's sandbox and file edits with it. To keep a session's file
edits, either pass `--home DIR`, pass `--keep-root`, or use `--attach` against
a daemon that is already running.
