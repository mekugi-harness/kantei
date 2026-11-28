# Investigation: Open Design Questions

> **Purpose:** Track which design questions have been resolved during investigation and which remain open before writing v0.1 implementation code.

## Resolved Questions

- **Separate repo vs. inside `kagami`:** Resolved — keep `kantei` separate and consume `kagami --format json` as a deterministic static-analysis backend ([SPEC-0001](SPEC-0001-product-and-architecture.md)).
- **Boundary & caller context retrieval:** Resolved — use `kagami blast-radius --format json` for callers/callees and cross-language `WireContract`/`ExecTarget`/`EnvKey` bridges, plus `kagami dead` and `kagami similar` for the Subtractive Auditor ([SPEC-0001](SPEC-0001-product-and-architecture.md)).
- **Critic vs. Falsifier independence & decision memory:** Resolved — cross-family routing, read-only boundary, per-finding fresh Falsifier invocations, and `kantei.decision-log.v1` ([ADR-0001](ADR-0001-critic-falsifier-routing.md)).
- **Executable proof sandboxing & polyglot discovery:** Resolved — two-tier `./.worktrees` vs. hardened `docker --network none` sandbox with differential `base`/`head` proof verification ([ADR-0002](ADR-0002-repro-sandboxing-and-execution.md)).
- **Golden calibration dataset:** Resolved — curated 15-PR `mekugi` suite (`investigation/golden-suite-v0.1.json`, [BENCHMARK-golden-suite.md](BENCHMARK-golden-suite.md)).

- **Implementation language & execution model:** Resolved — Rust core + thin TypeScript/Bun inference sidecar (OpenAI Agents SDK + Claude Agent SDK) reusing local OAuth credentials and exposing a single read-only Code Mode tool ([ADR-0003](ADR-0003-runtime-split-and-code-mode.md)).

## Remaining Open Questions Before Implementation

### 1. Implementation Language & Runtime
- **Options:**
  - **TypeScript / Bun:** Fastest iteration for LLM provider adapters, JSON schema validation, and subprocess orchestration (matches `codex-setup-ab`); shells out to `kagami` and `git`.
  - **Rust:** Single static binary matching `kagami` and `mekugi-app-server`, stronger type safety, but slower iteration on provider adapters and prompt/calibration plumbing.
  - **Go:** Fast single binary and clean subprocess/context cancellation, middle ground on iteration speed.
- **Decision needed:** Pick the v0.1 implementation language.

### 2. Optional `kagami` Static Diff-Context Command
- **Question:** For v0.1, should `kantei` shell out to existing `kagami blast-radius`, `kagami dead`, and `kagami similar` commands per changed symbol, or first add a single deterministic `kagami diff-context --base <ref> --head <ref> --format json` command in `kagami`?

### 3. Diff-Budget & Circuit-Breaker Threshold Calibration
- **Question:** Validate the initial `>= 3` edge-case rounds / `> 15%` production LoC inflation thresholds empirically against the 15-PR golden suite (especially Bucket B PRs `#31`, `#34`, `#37`, `#80`) once a minimal runner prototype exists.

### 4. Primary v0.1 Integration Surface
- **Question:** Which consumer drives v0.1 ergonomics first?
  1. Local CLI invoked before opening/updating a PR.
  2. Coding-agent post-implementation hook (JSON-first).
  3. GitHub PR review / CI check.
