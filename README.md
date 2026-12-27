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
