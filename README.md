# kantei

> **Status:** Implemented (Rust core + embedded Bun/QuickJS Code Mode runtime supporting `--backend openai|claude`, report schema `v0.9`).

A standalone, read-only-by-default code review harness for git diffs and pull requests designed to catch real defects **without** inducing defensive code bloat.

## Quick Start

Requires `git`, `bun` (>= 1.2.0), and credentials for either OpenAI (`codex login` or `OPENAI_API_KEY`) or Claude (`claude auth login` or `ANTHROPIC_API_KEY` with the `claude` CLI on `PATH`).

```bash
# Check both backends (passes when at least one is ready)
kantei doctor

# OpenAI backend (default: gpt-6.1-terra, xhigh, fast)
kantei doctor --backend openai
kantei run --format markdown

# Claude Agent SDK backend (opus, high, default)
kantei doctor --backend claude
kantei run --backend claude --format markdown
```

## Why This Exists

Bare adversarial review by prompting creates a one-way additive ratchet: reviewers pay zero cost for added complexity, feel compelled to report *something*, and speculate about unreachable edge cases. Fixing those comments inflates diffs with redundant checks, wrapper helpers, and speculative fallbacks.

`kantei` counters this structurally by gating every blocking finding on concrete proof (an executable reproduction or a verified caller-to-sink reachability trace), running an independent cross-family falsification pass, persisting round-to-round decisions, and applying a subtractive bloat audit backed by `kagami` and deterministic diff metrics.

## Planned Capabilities

- **Isolated diff review:** Runs against `base..head` in fresh read-only contexts, decoupled from the coding agent's conversation history.
- **Cross-language contract context via `kagami`:** Embeds `kagami` (`blast-radius`, `dead`, `similar`) as a Rust library dependency operating in memory on pinned git refs while keeping `kantei` in a separate repo.
- **Proof-gated blocking findings:** Drops speculative findings that lack a differential failing-test reproduction or a `kagami`-corroborated reachability path.
- **Counter-pressure against bloat:** Pairs a scoped critic with a cross-family falsifier, a subtractive auditor, a round-to-round decision log, and a heuristic-spiral circuit breaker.
- **Three integration surfaces:** Local pre-PR check, CI/PR gate, and a structured JSON step callable by any coding agent loop.

## Limits & Side Effects (Planned)

- **Read-only by default:** The default `run` mode does not modify the repository working tree.
- **Optional worktree / container side effects:** When executable proof verification is enabled, the harness creates and cleans up an isolated git worktree under `./.worktrees/` (never tmpfs) or a hardened `--network none` Docker container.
- **Not a style linter or auto-merger:** Formatting, lint rules, and merge decisions stay outside the LLM review stages.

## Documentation Map

- [SPEC-0001: Product & Architecture](docs/SPEC-0001-product-and-architecture.md) — Intent, scope, `kagami` boundary, non-goals, user journeys, pipeline stages, and calibration strategy.
- [SPEC-0002: Approach Challenger Pipeline](docs/SPEC-0002-approach-challenger.md) — Zoom-out, trigger-gated architectural design review pipeline with Steelman Falsifier.
- [SPEC-0003: `kantei doctor` & Browser UI/UX Phase](docs/SPEC-0003-doctor-and-browser-ui.md) — Single-pass host prerequisite diagnostics, `.kantei.toml` `[ui]` config, Stage-0 fail-fast preflight, and Playwright DOM/UX checks.
- [CONTRACT: CLI & Output Schema](docs/CONTRACT-cli-and-output.md) — Planned CLI interface, JSON verdict schema, proof invariants, and exit codes.
- [ADR-0001: Critic/Falsifier Model Routing & Independence](docs/ADR-0001-critic-falsifier-routing.md) — Cross-family routing, context asymmetry, channel proof tax, runaway guards, and decision-log schema.
- [ADR-0002: Repro Sandboxing & Polyglot Test Discovery](docs/ADR-0002-repro-sandboxing-and-execution.md) — Two-tier `./.worktrees` vs. Docker isolation, polyglot targeted test runners, and differential proof verification.
- [ADR-0003: Rust Core + TypeScript Inference Sidecar with Read-Only Code Mode](docs/ADR-0003-runtime-split-and-code-mode.md) — Rust/TS split, read-only Code Mode single-tool interface, and OAuth credential reuse.
- [BENCHMARK: Golden Calibration Suite (v0.1)](docs/BENCHMARK-golden-suite.md) — 15-PR `mekugi` benchmark manifest (`investigation/golden-suite-v0.1.json`) and scoring formulas.
- [INVESTIGATION: Mekugi Devin Findings Audit](docs/INVESTIGATION-mekugi-devin-findings.md) — Empirical classification of 616 Devin PR findings across 52 PRs in `mekugi`.
- [INVESTIGATION: Open Questions](docs/INVESTIGATION-open-questions.md) — Remaining design decisions to settle before v0.1 implementation.
