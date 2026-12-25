---
date: 2026-09-22T13:07:46-07:00
researcher: Codex
git_commit: 0be6bf37e29c5caca8c425bcc84867a3bc0764ce
branch: rsi/b0645707-a335-42db-bdb6-98217fcce529
repository: rsi
topic: "Prioritize newest Codex GPT-6 models"
tags: [implementation, codex, model-catalog]
status: paused
last_updated: 2026-09-22
last_updated_by: Codex
type: implementation_strategy
---

# Prioritize GPT-6 Codex models

## Immediate Next Action

Merge `0be6bf37` into rolling and validate live picker ordering after rebuilding rsid.

## Original Request

GPT-6 Soul and GPT-6 Luna were released today. I don't want 5.6 filtered. I don't want any models filtered. I just want most recent ones at top.

## Task(s)

- [done] Preserve every visible Codex CLI catalog entry.
- [done] Add GPT-6 Sol, Luna, Astra priority records.
- [done] Add focused catalog, effort, capability, and TUI fallback tests.
- [planned] Merge source commit into rolling and rebuild daemon/TUI.
- [planned] Confirm latest CLI catalog labels and effort ladders when locally available.

## Critical References

- crates/rsid/src/codex.rs:150
- crates/rsid/src/codex.rs:1810
- crates/rsi-common/src/model_utils.rs:123

## Recent Changes

- crates/rsid/src/codex.rs:150 — Merge preferred GPT-6 entries ahead of discovery without filtering.
- crates/rsi/src/app/mod.rs:125 — Static fallback begins Sol, Luna, Astra.
- crates/rsi-common/src/model_utils.rs:123 — Add GPT-6 Sol/Luna effort handling.
- crates/rsi-common/src/types.rs:875 — Classify Sol and Luna capability tiers.
- crates/rsi/src/overlay/tests.rs:253 — Assert fallback priority and provider-cycle default.
- 0be6bf37 — Current committed source change; not yet merged to rolling.

## Learnings

- [observed] `codex-cli 0.155.1` still lists Astra plus GPT-5.6 Sol/Terra/Luna; dynamic discovery previously replaced static fallback.
- [observed] Earlier repair commit `b5c1916f` filtered GPT-5.6; `0be6bf37` removes that filter.
- [source] Operator requires no filtering; preserve all discovered entries and only reorder newest GPT-6 entries.
- [inferred] Installed CLI catalog will eventually report GPT-6 Sol/Luna directly; priority merge keeps them selectable until then.

## Artifacts

- docs/provider-capabilities.md
- thoughts/shared/verification/2026-09-03-codex-context-capability-acceptance.md

## Action Items & Next Steps

1. Verify merge target clean, integrate `0be6bf37`, then fast-forward rolling.
2. Rebuild/restart release daemon and TUI; dynamic catalog cache needs refresh.
3. Run `codex debug models --bundled` and update fixtures/contracts if GPT-6 Sol/Luna appear.
4. Recheck supported reasoning efforts before widening release-specific capability assumptions.

## Stage contract

### Inputs

`crates/rsid/src/codex.rs`, `crates/rsi/src/app/mod.rs`, current `codex debug models --bundled` output.

### Process

Preserve catalog tuples; prepend current GPT-6 models; deduplicate by slug.

### Outputs

Committed source `0be6bf37e29c5caca8c425bcc84867a3bc0764ce` with focused tests.

### Verify

[observed] `cargo test -p rsi-common model_utils --lib`, focused rsid priority test, and `cargo test -p rsi codex --lib` pass.
