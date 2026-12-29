# SPEC-0001: Product & Architecture

> **Status:** Planned (draft specification; updated with empirical findings from [INVESTIGATION: Mekugi Devin Findings Audit](INVESTIGATION-mekugi-devin-findings.md)).

## 1. Intent & Problem Statement

Adversarial LLM code review frequently degrades codebases over 1–3 rounds by introducing defensive bloat:

1. **Asymmetric incentives:** A prompted reviewer is rewarded for producing findings and pays no penalty for increased complexity or maintenance burden.
2. **Unverified hypotheticals:** Without caller context or execution checks, reviewers flag failure modes that are impossible under existing module invariants.
3. **One-way additive ratchet:** Fix passes add guards, abstractions, and fallback paths, while no stage is incentivized to simplify or delete redundant code.
4. **Multi-round spirals & self-contradiction:** Empirical audit of 616 Devin findings on `mekugi` showed that over 75% of bloat-risk findings clustered in multi-round parser/heuristic whack-a-mole PRs, compounded by zero memory of prior-round trade-offs and blindness to stacked-PR boundaries.

`kantei` is a standalone diff/worktree review runner whose goal is high defect precision with near-zero defensive bloat.

## 2. Scope, Non-Goals & Boundary with `kagami`

### In Scope (Planned)
- Reviewing git diff ranges (`base..head`) and pull requests with fresh, isolated per-stage contexts.
- Prioritizing high-ROI defect classes: cross-file/cross-language contracts, security boundaries, and concurrency/lifecycle races.
- Gating blocking findings on reproducible tests or verified reachability traces.
- Persisting round-to-round review decisions to prevent multi-push self-contradiction.
- Detecting and surfacing newly introduced defensive bloat, dead code, duplicate helpers, and unnecessary abstractions.
- Producing machine-readable JSON reports and human-readable summaries.
- Offline calibration against a golden dataset containing both buggy commits and clean merged PRs.

### Non-Goals
- **Replacing deterministic tooling:** Style, formatting, type errors, and standard lint rules belong in static gates run before LLM stages.
- **Living inside `kagami`:** `kagami` is a pure, offline, deterministic Rust static analyzer (polyglot blast radius, dead code, canonical-IR similarity). `kantei` stays a **separate repository** that embeds `kagami` as a Rust library dependency (`default-features = false`), indexing pinned git refs (`head_sha`/`base_sha`) in memory while keeping LLM orchestration, prompts, provider keys, review-round state, and worktree repro execution completely out of `kagami`.
- **Tight coupling to a single agent loop:** The harness runs standalone via CLI so it stays free of coder session bias and can be evaluated independently.
- **Unbounded autonomous fix loops:** Multi-round self-fixing spirals cause oscillation and bloat; fix loops are capped and opt-in.
- **Auto-merging PRs:** The harness emits verdicts and evidence; merge authority remains external.

## 3. Primary User Journeys

1. **Local pre-PR check:** A developer runs the harness against `main..HEAD` in a local repo before opening or updating a PR, receiving only verified blocking findings and concrete simplification targets.
2. **Coding-agent post-implementation hook:** A coding agent finishes a patch, invokes the harness CLI, consumes the JSON output, fixes only proof-backed blocking findings, and optionally trims flagged bloat.
3. **CI / PR review gate:** CI runs the harness on a PR diff to post high-signal review findings and fail checks only on verified blocking defects.
4. **Offline harness calibration:** The harness author runs the pipeline against a frozen benchmark of clean and buggy diffs to measure false-positive rate, reproduction rate, and net LoC bloat before shipping prompt or stage changes.

## 4. Pipeline Architecture & Rationale

Each stage runs in a fresh context with a narrow, counter-balanced mandate:

1. **Deterministic Static Gates**
   - With `--static-gates`, run configured linters, type checkers,
     tests and race detectors first.
   - *Rationale:* Prevents LLM reviewers from wasting budget or inventing workarounds for deterministically catchable issues.

2. **Boundary-Aware Context Assembly (via embedded `kagami`)**
   - Indexes pinned Git refs (`head_sha`, then `base_sha` as needed)
     in memory. It identifies callers, callees, cross-language bridges
     (`WireContract`, `ExecTarget`, `EnvKey`), newly unreachable code
     and new document issues. Similarity compares head functions touched
     by the diff with other head functions. Pairs can predate the change.
   - [Offline evidence](CONTRACT-cli-and-output.md#offline-evidence)
     exposes these signals before any model evaluates them.
   - Attaches explicit PR scope metadata (PR intent, non-goals, intentional deprecations, stacked-PR boundaries) and any persisted prior-round decision log.
   - *Rationale:* In the 616-thread `mekugi` audit, `cross_file_contract` achieved a 69.8% valid-bug rate (6.4% noise), while missing stacked-PR context drove a large share of false positives.

3. **Scoped Critic (Read-Only, Split Channels)**
   - For a new feature, checks whether a user or agent can find it,
     complete the intended task, tell what happened and recover from an
     ordinary failure. Without explicit intent, relies on the interface,
     documentation and real callers. Lost work and forced repetition
     can be defects; interaction preferences are not.
   - Runs prioritized passes for **cross-file contracts**, **security boundaries**, and **concurrency/lifecycle** before a strictly proof-taxed local control-flow pass.
   - `0 findings` is the explicit default outcome.
   - Routes **doc/changelog/wording** checks and **simplification** ideas into separate non-blocking channels so they never dilute blocking defect verdicts.
   - Speculative future-proofing, style preferences, and internal defensive checks are out of schema.

4. **Skeptical Falsifier & Proof Gate**
   - A separate, fresh-context stage attempts to **disprove** each candidate blocking finding against:
     - Caller invariants and boundary validation (from `kagami` blast radius).
     - Explicit PR scope / intentional deprecation / stacked-PR boundaries.
     - Persisted prior-round decisions (rejecting findings that contradict an accepted trade-off or a previous round's fix).
   - Surviving blocking findings must pass a proof gate:
     - **Default:** Trace the entry point, call path and failing state
       with source citations checked against the reviewed revision.
     - **Executable proof:** With `--verify-repro auto` or `always`,
       verify targeted failing tests in isolation.
   - Rejected candidates are recorded under `rejected_findings` for calibration and never sent to a fixer.

5. **Subtractive Auditor (Bloat & Simplification Pass)**
   - Combines deterministic `kagami dead` / `kagami similar` signals with an LLM deletion audit whose sole mandate is to identify code that can be deleted or simplified without breaking invariants (redundant checks, dead branches, speculative wrappers, duplicated helpers).

6. **Diff-Budget & "Stop Patching" Circuit Breaker**
   - Tracks production net LoC delta (separately from test LoC) and branch/complexity delta across rounds.
   - External fixers set their own round limits. Kantei reviews one
     range per invocation and does not run a fix loop.
   - **Spiral protection:** Repeated unverified rounds on one file
     halt review. Unverified expansion instead triggers a root-cause
     assessment and pauses automatic edits. See the
     [verdict rules](CONTRACT-cli-and-output.md#4-finding--proof-invariants).

## 5. Calibration & Evaluation Strategy

To ensure changes to the harness reduce bloat rather than merely shifting it:
- Maintain a golden evaluation suite seeded from real `mekugi` PRs containing:
  - High-signal contract/security/concurrency PRs (e.g., `#40`, `#42`, `#53`, `#78`).
  - Bloat-prone parser/heuristic spiral PRs (e.g., `#31`, `#34`, `#37`, `#54`, `#80`).
  - Stacked-PR / intentional-deprecation PRs (e.g., `#43`, `#45`).
  - Clean merged PRs with zero real defects.
- Track four primary metrics:
  - **Defect recall** on known-buggy diffs.
  - **False-positive rate** on clean and stacked/deprecation PRs (target: near zero blocking findings).
  - **Proof verification rate** (share of blocking findings backed by a valid repro or verified trace).
  - **Production LoC / complexity overhead** introduced when applying harness-approved fixes.
