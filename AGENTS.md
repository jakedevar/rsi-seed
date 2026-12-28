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

Plain `cargo test` is the quick tier and skips the store's library suite.
While you work, run the tests of the packages you changed and of their
direct callers. Do not run the full list inside a session: it takes over an hour.
Name what you did not run in your report.

Whoever lands the change uses `scripts/seed/land.sh` (see the README). It
runs the checks the change calls for and, after the push,
`scripts/seed/verify.sh`'s whole list. A change that touches
`crates/rsid-store`, which includes the migrations, lands only after all
sixteen store steps of the verification list (`rsid-store-lib-1` to
`rsid-store-lib-16`) ran green at the exact commit that lands; so should a
change to a crate that rsid-store depends on. `land.sh` selects them from
`land.dependents` in the list.

The export rehearsal reads committed HEAD, so commit intended export
files first. For bounded jobs,
use `scripts/seed/verify.sh --list`. Read one JSON step per line and run
its `argv` from the workspace root after its `requires` steps complete.
Keep [the list](scripts/seed/verify.json) current when adding suites.
Record exclusions with a reason and Issue number. Report known failures too.

Review the diff and run `git diff --cached --check` before committing.
Stage only related files. Keep personal paths, secrets, local state and
build output out of commits. Report what you tested and any remaining gaps.
