# ADR-0001: Critic, Falsifier, and Subtractive Auditor Model Routing & Independence

> **Status:** Proposed
> **Date:** 2026-11-27
> **Context:** [SPEC-0001](SPEC-0001-product-and-architecture.md), [CONTRACT: CLI & Output Schema](CONTRACT-cli-and-output.md), [INVESTIGATION: Mekugi Devin Findings](INVESTIGATION-mekugi-devin-findings.md), and blind-judge / runaway-guard invariants from `codex-setup-ab`.

## 1. Context & Problem

Empirical auditing of 616 Devin inline review threads across 52 `mekugi` PRs showed that single-stage adversarial review suffers from three structural failure modes:

1. **Correlated blind spots and rubber-stamping:** When the same model and session both proposes a defect and evaluates whether it is worth blocking on, it rationalizes speculative edge cases rather than disproving them (e.g., `local_control_flow` produced 33.3% noise/bloat and `speculative_assumption` produced 100% noise).
2. **Multi-push self-contradiction:** Stateless reviewers with zero memory of prior rounds repeatedly flagged the side effects of their own previous-round fixes (observed in `mekugi` PRs `#31`, `#37`, `#54`, `#58`, and `#82`).
3. **Host runtime asymmetry on `netcup`:** Local inspection of `netcup-dev` shows `kagami` and `claude` are available on host `PATH`, whereas `codex` and `gemini` are not installed globally on the host (`codex` runs containerized in `codex-setup-ab`). `kantei` therefore cannot couple its routing architecture to a single local agent binary; stages must route through provider-agnostic model adapters (direct provider APIs or configured CLI wrappers).

This ADR defines how the **Scoped Critic**, **Skeptical Falsifier**, and **Subtractive Auditor** are routed, isolated, budgeted, and calibrated so that precision stays high while defensive bloat stays near zero.

## 2. Decision: Cross-Model Routing & Fresh-Context Independence

### 2.1 Heterogeneous Model Family Separation (Default)

- **Critic and Falsifier MUST use different model families by default** whenever credentials for at least two providers are configured (for example, an OpenAI reasoning model as Critic and an Anthropic Claude model as Falsifier, or the inverse).
- **Rationale:** Cross-family routing breaks correlated hallucination modes (e.g., identical misreadings of Rust borrow/lifetime boundaries or shell-quoting edge cases) and prevents stylistic self-agreement during falsification.

### 2.2 Same-Family Degraded Mode (Explicit Fallback)

- When only one provider is configured, `kantei` MAY run Critic and Falsifier on the same model family **only if**:
  1. Every stage executes in a **fresh, zero-history context** (no shared thread, system prompt, or scratchpad).
  2. The Falsifier receives an inverted adversarial framing (*"assume the candidate finding is a false positive and attempt to disprove it"*).
  3. Output metadata records `routing.independence = "same_family_degraded"` so offline calibration never pools degraded runs with cross-family runs.

### 2.3 Subtractive Auditor Independence

- The **Subtractive Auditor** runs in its own fresh, read-only context after static analysis (`kagami dead --format json` and `kagami similar --format json`).
- It MAY share the Falsifier's model family (or a cheaper fast-tier model) because its output is strictly non-blocking (`bloat_candidates`) and cannot promote or suppress `blocking_findings`.

### 2.4 Read-Only Capability Boundary

Borrowing directly from `codex-setup-ab/judge-boundary.ts`:

- **Critic and Subtractive Auditor** run with **zero shell, write, web-search, or delegation tools**. They receive only bounded read-only file access (rejecting symlinks, special files, and out-of-root paths) plus precomputed `kagami` JSON payloads.
- **Falsifier** also has **zero shell execution tools**. It reads source files and emits either a structured rejection or a structured proof proposal (`repro_test` source + target runner hint, or `reachability_trace`). Actual execution of `repro_test` is performed out-of-band by the deterministic harness runner (see `ADR-0002`).

## 3. Context Partitioning & Information Asymmetry

Scoped Critics inspect the `base..head` diff, bounded source reads and
`kagami` evidence (callers, callees and cross-language bridges). Only
the blocking critics also get a bounded excerpt of `--pr-context`.
It tells them what a new feature should accomplish, not whether it works.
The Falsifier checks each candidate against the full scope and prior
decisions.

| Stage | Inputs Visible | Explicitly Blinded To | Mandate |
| --- | --- | --- | --- |
| **Scoped Critic** | Diff, graph, task | Decisions, peer drafts | Candidates |
| **Skeptical Falsifier** | `base..head` diff, `kagami blast-radius --format json`, `--pr-context` (intent, non-goals, intentional deprecations, stacked-PR boundaries), `--decision-log`, **one candidate finding at a time** | Critic chain-of-thought, Critic model identity, other candidate findings in the same round | Disprove the candidate first; only if falsification fails, produce a concrete `repro_test` or `reachability_trace`. |
| **Subtractive Auditor** | `base..head` diff, `kagami dead --format json`, `kagami similar --format json`, `diff_metrics` | Critic candidate findings, Falsifier verdicts | Identify deletable/simplifiable code (`bloat_candidates`) with `estimated_loc_saved`. |

### Key Asymmetry Rules

1. **Per-finding Falsifier isolation:** The Falsifier evaluates **one candidate finding per fresh invocation** (parallelizable up to a concurrency cap). Batching all findings into one prompt causes cross-finding anchoring and rubber-stamping.
2. **Channel-ordered Critic execution:** The Critic executes high-ROI passes first (`cross_file_contract`, `security`, `concurrency_lifecycle`), followed by strictly proof-taxed `local_control_flow` and `ci_build_or_config`. `doc_and_wording` runs in a separate non-blocking channel so wording nits never share a prompt budget or severity scale with blocking bugs.

## 4. Stage-Specific Proof Tax, Budgets & Runaway Guards

### 4.1 Proof Tax by Channel

These channel rules apply to `--verify-repro auto`. The default
review requires a source trace instead of executing tests.
The table reflects the 616-thread `mekugi` signal-to-noise audit:

| Channel | Empirical Signal (`mekugi`) | Required Proof to Enter `blocking_findings` | Per-File Candidate Cap (per Round) |
| --- | --- | --- | --- |
| `cross_file_contract` | 69.8% bug / 6.4% noise | `repro_test` preferred; `reachability_trace` allowed for cross-runtime wire/RPC boundaries | Uncapped (bounded by stage budget) |
| `security` | 69.2% bug / 0.0% FP | `repro_test` required for parser/guard/path bugs; `reachability_trace` allowed for TOCTOU/CI/supply-chain | Uncapped |
| `concurrency_lifecycle` | 58.6% bug / 19.0% noise | `repro_test` (e.g., `go test -race`, barrier test) preferred; `reachability_trace` allowed for non-deterministic OS/PTY/signal races | 5 |
| `ci_build_or_config` | 37.8% bug / 13.5% noise | Deterministic config/schema failure or concrete workflow `reachability_trace` | 5 |
| `local_control_flow` | 31.9% bug / 33.3% noise | **`repro_test` mandatory** (no trace fallback except explicitly justified OS/hardware-only paths) | **3** (prevents PR `#31`/`#80` whack-a-mole spirals) |
| `doc_and_wording` | 4.4% bug / 34.1% noise | Non-blocking channel only; never promoted to `blocking_findings` | 10 |

### 4.2 Token, Turn, and Runaway Budgets

Borrowing the runaway-guard pattern from `codex-setup-ab/runaway-guard.ts` (`max_turns`, `max_total_tokens`, `repeated_error_limit` via normalized error signatures):

| Stage | `max_turns` | `max_total_tokens` (default) | `repeated_error_limit` | Wall-Clock Cap |
| --- | ---: | ---: | ---: | ---: |
| Scoped Critic (all blocking channels combined) | 12 | 120,000 | 3 | 120 s |
| Scoped Critic (`doc_and_wording` channel) | 4 | 30,000 | 2 | 45 s |
| Skeptical Falsifier (per candidate finding) | 8 | 50,000 | 3 | 60 s |
| Subtractive Auditor | 6 | 60,000 | 2 | 60 s |
| **Hard Run-Level Cap** | — | **400,000** | — | **300 s** |

- **Fail-closed on budget exhaustion:** If a blocking stage hits its token, turn, stuck-loop, or wall-clock cap before completing, the run MUST emit `verdict: "incomplete"` (exit code `3`) with partial evidence preserved. Unverified candidates are **never** promoted to `blocking_findings` on timeout or budget exhaustion.
- **Bounded capacity retries:** Mirroring `codex-setup-ab`, transient provider capacity/5xx errors retry up to 3 attempts with backoff (`5s`, `15s`) in a fresh invocation without silently substituting models.

## 5. Round-to-Round Decision-Log Schema (`--decision-log`)

To eliminate multi-push self-contradiction and feed the spiral circuit breaker, `--decision-log <path>` persists a deterministic JSON file (`kantei.decision-log.v1`):

```json
{
  "schema_version": "1.0",
  "repo": "/path/to/repo",
  "target_ref": "pr/80",
  "rounds": [
    {
      "round": 1,
      "timestamp": "2026-11-27T07:00:00Z",
      "base_sha": "abc1234",
      "head_sha": "def5678",
      "verdict": "blocking",
      "prod_net_loc_delta": 142,
      "files_with_edge_case_findings": ["codex-rs/shell-guard/src/rewriter.rs"]
    }
  ],
  "decisions": [
    {
      "decision_id": "D-001",
      "round": 1,
      "head_sha": "def5678",
      "file": "codex-rs/shell-guard/src/rewriter.rs",
      "symbol": "rewrite_heredoc",
      "channel": "local_control_flow",
      "summary": "Reject synthetic multi-line escaped heredoc delimiter edge case",
      "outcome": "accepted_tradeoff",
      "rationale": "Out of scope for shell-guard fast-path; falls back to full confirmation prompt.",
      "fingerprint": "sha256:..."
    }
  ]
}
```

### Decision-Log Invariants

1. **Correctness outcomes:** `reported` (written by Kantei), `fixed`,
   `accepted_tradeoff`, `intentional_scope`, `dismissed_fp`, `superseded`.
2. **Anti-ping-pong enforcement:** If a Round $N+1$ candidate finding targets the same `file` + `symbol` (or behavioral invariant) and reverses a prior `fixed`, `accepted_tradeoff`, or `intentional_scope` entry, the Falsifier MUST reject it with `rejection_reason: "contradicts_prior_round"` unless `--pr-context` explicitly cites a requirement change superseding `decision_id`.
3. **Circuit-breaker accounting:** Count distinct rounds per file without
   an executable repro. Three rounds marked `fixed` anywhere in the log
   or a `reported` entry in each of the last three rounds stops the next
   review before inference. A gap resets the report streak. The growth
   guard also stops review when added production lines grow by more
   than 15% from a baseline of at least 20 and the previous round
   had a blocker but no executable repro.

## 6. Recommended v0.1 Default Routing Profile & Offline Calibration Plan

### 6.1 v0.1 Default Profile

- **Scoped Critic:** High-precision reasoning model (default: OpenAI `gpt-5.4` / reasoning tier, medium-high effort) — strong on cross-file contract analysis and subtle state/concurrency defects.
- **Skeptical Falsifier:** Distinct model family (default: Anthropic `claude-sonnet-4-6`, upgradeable to `claude-opus-4-6` for P0 security/concurrency escalations) — strong adversarial code reading and concise repro authoring.
- **Subtractive Auditor:** Fast, low-cost tier (default: Anthropic `claude-sonnet-4-6` or OpenAI `gpt-5.4-mini`), anchored on deterministic `kagami dead` / `kagami similar` JSON.
- **Explicit configuration:** All three roles are configurable via CLI flags / config file (`--critic-model`, `--falsifier-model`, `--auditor-model`) and recorded verbatim in run metadata for reproducibility.

### 6.2 Offline A/B Calibration Plan (Golden Suite)

Before locking v0.1 defaults or shipping prompt changes, run an offline calibration sweep modeled on `codex-setup-ab`'s statistical discipline (pinned SHAs, repeated trials, unbiased `pass@k`/`pass^k` stability, and strict provenance):

- **Golden suite slices (from `mekugi` history):**
  1. *High-signal contract/security/concurrency PRs:* `#40`, `#42`, `#53`, `#78`.
  2. *Bloat-prone parser/heuristic spiral PRs (multi-round replays):* `#31`, `#34`, `#37`, `#54`, `#80`.
  3. *Stacked-PR & intentional-deprecation PRs:* `#43`, `#45`.
  4. *Clean merged PRs:* zero known defects (false-positive control).
- **Routing arms compared:**
  - **Arm A (Baseline):** Same-family Critic + Falsifier (fresh context).
  - **Arm B (Default candidate):** OpenAI Critic + Claude Falsifier.
  - **Arm C (Swapped cross-family):** Claude Critic + OpenAI Falsifier.
- **Promotion thresholds:**
  - $\ge 85\%$ recall on known P0/P1 `cross_file_contract`, `security`, and `concurrency_lifecycle` bugs.
  - $\le 2\%$ blocking false-positive rate across clean + stacked-PR slices.
  - $\ge 90\%$ proof verification rate among promoted `blocking_findings`.
  - **0** self-contradictions across multi-round replays when `--decision-log` is populated.
  - Net production LoC overhead from harness-approved fixes strictly below single-model baseline on spiral PRs.

## 7. Rejected Alternatives

1. **Single-prompt Critic + Self-Check:** Rejected because a single context cannot reliably falsify its own framing; it collapses into polite restatement of the original finding.
2. **3+ Model Debate / Majority-Vote Panel:** Rejected due to 3x–5x token cost, high latency, and well-documented sycophantic convergence toward *"add a defensive check just in case."*
3. **Withholding all intent from the Critic:** A new feature can return
   a plausible but incomplete result without breaking existing callers.
   The Critic needs the intended task to spot that omission. It must
   still check for regressions outside the author's description. Prior
   decisions stay out of the Critic to avoid biasing that search.
4. **Coupling routing to a single local CLI (`claude` or `codex`):** Rejected because `codex` is not installed on the `netcup` host `PATH` and cross-family routing requires clean, auditable per-stage provider adapters.

## 8. Concrete Invariants

1. **Fresh-context isolation:** No stage ever shares conversation history with another stage or with the coding agent that authored the diff.
2. **Per-finding falsification:** Every candidate blocking finding is falsified in its own isolated call, never in a shared batch.
3. **No shell in LLM stages:** Critic, Falsifier, and Subtractive Auditor have zero shell execution tools; repros execute strictly out-of-band via `ADR-0002`.
4. **Explicit degradation accounting:** Same-family fallback is always labeled `same_family_degraded` and never silently merged with cross-family metrics.
5. **Fail-closed budgets:** Token, turn, stuck-loop, or timeout exhaustion yields `verdict: "incomplete"` (exit code `3`), never unverified blocking findings.
6. **Zero ping-pong:** Any candidate contradicting `--decision-log` without a superseding `--pr-context` requirement change is deterministically rejected as `contradicts_prior_round`.

