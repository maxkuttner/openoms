# Readable repo for outside developers

## Intent
A developer outside the codebase must understand what the OMS does, how the parts fit,
and how to add a connector, without reading LLM-oriented prose. Comments on the main
paths become short and plain (ASD-STE100 style).

## Approaches
- A. Docs layer only. Fast; comments stay dense.
- **B. A (minimal) + rewrite comments on the main paths (chosen by the user: "B but minimal docs with A").**
- C. B + all ~11k comment lines. Huge, hard to review, risk of meaning drift.

## Goals
1. `readme.md` (~60 lines): what it is, one diagram, build/run, where next.
2. `docs/contributing/architecture.md` (~80 lines): main parts and folders.
3. `docs/contributing/adding-a-connector.md` (~120 lines): step by step, Bybit as example.
4. Comments rewritten in ~20 main-path files (gateway interfaces, Bybit connector,
   order flow, market data).

## Comment rules (ASD-STE100 style)
- One idea per sentence, max ~20 words. Active voice. One term per concept.
- Say what and why. Drop history, restated code, long cross-references.
- Keep each comment's intent. Delete only when the code says the same.

## Non-goals / anti-goals
- No code behaviour changes (comments and docs only). No web client, docs site or graft changes.
- Anti-goal: a comment that now says something different from the code.

## Checks
- `cargo build`, `cargo test -p gateway`, `cargo test --bin oms` green.
- A diff filter shows only comment and doc lines changed.
