# Working on Seed

Read [README.md](README.md) for the build and demo. Start with the smallest
working version of a feature. When adapting older code, keep only what the
current use case needs. Remove obsolete paths and their dependencies.

## Design

- Keep the core in Rust. Do not add Python to the core.
- Put replaceable parts behind typed interfaces. For example, a provider
  adapter should translate a typed request into its own wire format.
- Keep policy values, defaults and limits in data or configuration. Validate
  them at the boundary and use the typed values throughout.
- Use existing project conventions and handle errors where the caller can
  act on them. Comment only when a constraint or decision needs explaining.

## Build and test

Use the pinned toolchain from the repository root. For a bug fix, add a
focused regression check first. Run it and confirm it fails for the expected
reason. Make the smallest fix, rerun the check, then test affected callers.

The full workspace library suite requires desktop and installer fixtures
that Seed omits. Check the workspace and run a focused test like this one.

```bash
cargo check --locked --workspace --all-targets
cargo test --locked -p rsi-common --test export_rehearsal \
  fresh_export_commits_regular_root_onboarding_files -- --exact
```

For changes to the export, run both integration targets. The rehearsal
reads committed HEAD, so commit the files you intend to export first.

```bash
cargo test --locked -p rsi-common --test export_rehearsal
cargo test --locked -p rsi-common --test split_export_rehearsal
scripts/seed/rehearse-export.sh --check-only
```

Review the diff and run `git diff --cached --check` before committing.
Stage only related files. Keep personal paths, secrets, local state and
build output out of commits. Report what you tested and any remaining gaps.
