# Readable Repo Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: superpowers:subagent-driven-development. Steps use `- [ ]`.

**Goal:** Minimal developer docs plus plain, short comments on the main code paths.

**Architecture:** Docs in `readme.md` and `docs/contributing/`; comment-only edits in ~20 files.

**Tech Stack:** Markdown, Rust doc comments.

**Spec:** `docs/superpowers/specs/2026-12-03-readable-repo-design.md`

## Global Constraints

- Comments and docs only. No code token may change. Verify for .rs files:
  `git diff -U0 BASE -- '*.rs' | grep '^[+-]' | grep -v '^+++\|^---' | grep -vE '^[+-]\s*(//|$)'` prints nothing
  (a trailing `// comment` after code on the same line counts as a code-line change; avoid editing those unless only the comment part changes, and say so).
- ASD-STE100 style: one idea per sentence, at most ~20 words, active voice, one term per concept, what + why only.
- Keep every comment's meaning. Delete a comment only when the code already says it.
- Public repo: no references to the user's servers.
- Tests: `cargo test -p gateway`, `cargo test --bin oms` (no ignored DB tests needed).

## Review Focus

1. A rewritten comment that changes meaning (e.g. drops a safety condition or invariant) — reviewer compares old/new per hunk.
2. A non-comment line changed by accident — the diff filter above.

### Task 1: Gateway interfaces and Bybit comments

**Files:** `crates/gateway/src/{adapter,contract,routing}.rs`, `crates/gateway/src/md/{mod,products,contracts,bars}.rs`, `crates/gateway/src/connectors/mod.rs`, `crates/gateway/src/connectors/bybit/*.rs`.

- [ ] Rewrite comments per the rules.
- [ ] `cargo test -p gateway` passes.
- [ ] Diff filter prints nothing.
- [ ] Commit `docs(gateway): plain comments on connector interfaces`.

### Task 2: Order flow and market data comments

**Files:** `src/{order_entry,order_engine,execution,positions,market_data,mark_router,marks,venue_sources,app_state}.rs`.

- [ ] Rewrite comments per the rules.
- [ ] `cargo test --bin oms` passes.
- [ ] Diff filter prints nothing.
- [ ] Commit `docs: plain comments on order flow and market data`.

### Task 3: Developer docs

**Files:** `readme.md` (rewrite, ~60 lines, one diagram), create `docs/contributing/architecture.md` (~80 lines), rewrite `docs/contributing/adding-a-connector.md` (~120 lines; Bybit as the example: manifest, adapter, quote feed, optional bars/closes, `ContractSource`/`ContractRouting`, registration in `connectors::all()`, migration, tests, docs-site page).

- [ ] Write the docs in ASD-STE100 style.
- [ ] Every path and symbol named exists (check with graft or grep).
- [ ] Commit `docs: developer overview and connector guide`.
