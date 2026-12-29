# SPEC-0002: Approach Challenger Pipeline

> **Status:** Proposed  
> **Target Crate / Runtime:** `kantei` (Rust core `src/` + embedded QuickJS Code Mode runtime `src/dist/runtime.mjs`)  
> **Upstream Signals:** `kagami` (`blast-radius`, `dead`, `similar`), `git diff` metrics, `decision_log.rs` (`kantei.decision-log.v1`)  
> **Calibration Suite:** `investigation/golden-suite-v0.1.json` (extended with Approach Challenger labels)

## 1. Intent & Non-Goals

### 1.1 Problem & Empirical Motivation

`kantei` already catches **line-level correctness defects** via the Scoped Critic -> Falsifier -> Repro Gate pipeline and **local code bloat / dead scaffolding** via the Subtractive Auditor. Neither pipeline asks the higher-order architectural question: *is this PR solving the problem at the right abstraction boundary, and is the complexity proportional to the goal?*

Empirical review of `mekugi` PR history demonstrates this gap:

| PR | Footprint | Implemented Approach | Why Line-Level Review Missed It | Expected Challenger Verdict |
| :--- | :--- | :--- | :--- | :--- |
| `mekugi#80` | `shell_edit_stream.rs`, 2,830 LOC | Hand-rolled 3-language (JS + Shell + Python) incremental streaming lexer for provisional live-diff previews (initially failing to settle Code Mode previews on completion) | Correctness review audited lexer edge cases instead of questioning why a 3-language incremental lexer existed for a best-effort preview | **Flag** |
| `mekugi#10`, `#34` | `exec-track/src/capture.rs` | Hand-rolled shell-AST `cd`/subshell/Rust `mod` path tracking | Individual AST cases looked locally defensible, but the abstraction boundary was wrong (OS write observers in `#36` solved it cleanly) | **Flag** |
| `mekugi#31` | `shell-guard/src/rewriter.rs`, +812 LOC | Hand-rolled Bash heredoc lexer spiraling through synthetic delimiter edge cases | Each patch fixed a real delimiter edge case while compounding parser debt before switching to `tree-sitter-bash` | **Flag** |
| `mekugi#54` | `http_resources.rs` | Hand-rolled `openat`/`O_PATH`/`O_SEARCH` symlink traversal on an authenticated preview endpoint | Low-level FD logic appeared security-conscious in isolation, but hand-rolling syscall path confinement invites TOCTOU and portability bugs | **Flag** |
| `mekugi#36` | 3,000+ LOC | OS-level file write observers | Large footprint, but solved write tracking at the kernel/OS boundary | **Silent** |
| `mekugi#46` | 3,000+ LOC | WebUI native cutover | Large footprint, but proportional to a full UI architecture migration | **Silent** |

### 1.2 Pipeline Separation of Concerns

| Pipeline | Core Question | Primary Input | CI Exit Semantics |
| :--- | :--- | :--- | :--- |
| **Scoped Critic** | Is the code *buggy* or regressive? | Hunk-level diffs, call sites, Repro Gate | Blocks CI on verified findings |
| **Subtractive Auditor** | Is there *local* dead code, redundancy, or unnecessary indirection? | Changed files + `kagami dead`/`similar` | Advisory / non-blocking |
| **Approach Challenger** | Is the *entire design/boundary* disproportionate to the problem? | Zoom-Out Context Packet (line diffs hidden in Stage A) | **Advisory only (never blocks CI by default)** |

### 1.3 Hard Non-Goals

1. **Never blocks CI by default.** `approach_findings[]` are strictly advisory (`blocking: false`). They never flip `kantei`'s exit code to failure, never enter the out-of-band differential Repro Gate, and never fail-close an ordinary review run to `Incomplete` (exit `3`) on timeout/budget errors unless the caller explicitly passed `--approach`.
2. **Never emits vague refactoring advice.** Findings such as *"consider breaking this file into smaller modules"*, *"this PR is large"*, or *"consider using a cleaner abstraction"* are contract violations and must be dropped. Every promoted finding must name a concrete, grounded alternative (existing repo primitive, established crate, or different system/OS boundary) and quantify the simplification or eliminated failure class.
3. **Never duplicates Critic or Subtractive Auditor work.** Bug reports, edge-case fixes, naming nits, and local helper extractions are out of scope and explicitly filtered in Stage B.
4. **Never penalizes justified scale.** Large PRs (`3,000+` LOC) that implement a genuinely broad feature, platform backend, or architectural migration at the right boundary must produce zero findings.

## 2. Deterministic Trigger Gate

The Approach Challenger must cost **0 tokens and 0 LLM calls** on ordinary PRs. A deterministic Rust-core gate (`src/approach_gate.rs`) runs after `git diff` metric extraction and `kagami` analysis, before spawning any LLM stage in `src/dist/runtime.mjs`.

### 2.1 CLI & Config Overrides

- `--approach`: Force-enables the Approach Challenger regardless of structural gate thresholds. If the stage encounters an infra/budget/schema error under `--approach`, `kantei` fail-closes to `Incomplete` (exit `3`).
- `--no-approach`: Unconditionally disables the pipeline (0 tokens).
- Default (neither flag): The gate below determines whether to run.
  Unverified growth between rounds also triggers assessment, even if
  the full patch shrinks. The challenger is normally advisory. For
  [growth reviews](CONTRACT-cli-and-output.md#4-finding--proof-invariants),
  at least the auditor or challenger must finish.

### 2.2 Pre-Gate Exclusions (Short-Circuit to 0 Tokens)

Before computing structural signals, the Rust core strips non-production noise from the diff:

- Test files (using existing `prod_*` vs. `test_*` classification).
- Lockfiles, vendored/generated assets, snapshots, docs (`*.md`), and pure formatting/config changes.
- Pure file moves/renames with zero content edits (`R100` / 100% similarity only; edited renames keep their added/deleted hunks).

Outside growth reviews or a forced run, the gate skips changes with
no production additions or with negative net production growth and no
Signal 3 hits.

### 2.3 Structural Activation Signals

The gate triggers (`triggered: true`) when **any** of the following deterministic rules fire on the filtered production diff:

1. **Signal 1 — Production Volume & Single-File Concentration (`volume_concentration`)**
   - Total `prod_added_loc >= 500`, **OR**
   - Any single production file has `file_prod_added_loc >= 250` AND `file_prod_added_loc / max(1, file_prod_deleted_loc) >= 2.0` (net-new subsystem growth rather than a mechanical rewrite).

2. **Signal 2 — High Branch / State-Machine Density (`branch_density`)**
   - Any single production file with `file_prod_added_loc >= 150` AND `branch_density >= 0.14` (`branch_tokens / file_prod_added_loc`), **OR**
   - Any single production file introducing an `enum` with `>= 6` variants paired with a `match`/`switch` loop over cursor/stream state (`State`, `Mode`, `Token`, `Lexer`, `Parser`, `Phase`).

3. **Signal 3 — Hand-Rolled Parser, Syscall, or Custom-Infra Signatures (`custom_mechanism_pattern`)**
   - Fires even on smaller PRs (`file_prod_added_loc >= 60`) when added production lines match `>= 2` distinct indicators within any single category:
     - **Hand-rolled parser/lexer/rewriter:** byte/char cursor indexing (`as_bytes()`, `chars()`, `peek()`, `advance()`, `next_byte`), delimiter/quote/escape/heredoc state tracking, manual shell/SQL/HTML/JS/Python tokenization.
     - **Low-level OS/FD/path traversal:** `openat`, `O_PATH`, `O_SEARCH`, `O_NOFOLLOW`, `readlink`, `lstat`, `libc::`, manual `..` / symlink component loops in HTTP/file-serving code.
     - **Bespoke cache/scheduler/protocol machinery:** custom TTL/LRU eviction maps, hand-rolled retry/backoff state machines, or manual wire framing when workspace crates already exist.

4. **Signal 4 — Disproportionate New Surface (`surface_expansion`)**
   - PR introduces `>= 3` new stateful `struct`/`enum` definitions (each with `>= 3` fields/variants) inside a new file/module while changing `<= 2` external caller files (indicating a heavy internal engine built behind a narrow problem surface, as in `mekugi#80`).

## 3. Zoom-Out Context Packet

Standard code review prompts fail to question whole-PR design because line-level diffs anchor the model to local correctness. The Rust core therefore constructs a **Zoom-Out Context Packet** (`ApproachContextPacket`, capped at `<= 18 KB` serialized JSON) that **intentionally omits raw line-by-line unified diffs** for Stage A:

- `pr_intent`: PR title, description (capped to 4 KB), commit subjects, linked issue summary.
- `file_concentration`: top 25 changed production files sorted by `prod_added_loc` descending with `branch_density`, `new_state_types`, and `triggered_signals`.
- `kagami_boundary_map`: changed symbols, external callers, cross-crate/cross-language edges, `similar_implementations`, and `dead_scaffolding` (reusing the bounded 15s `kagami` run).
- `new_surface_inventory`: public type/trait signatures, state-machine
  enums, wire/HTTP routes, `unsafe`/syscall sites and manifest dependency
  deltas from the same production changes as the gate. Test files,
  generated files and `[diff].exclude_globs` matches cannot fill it,
  even when `--approach` forces the review.
- `repo_primitives`: workspace crates, existing `Cargo.toml`/`package.json` dependencies, and shared module index.

## 4. Two-Stage Challenge + Steelman Falsifier Pipeline

### 4.1 Stage A — Approach Challenger (Proposer)

- **Role:** Principal architect zooming out to evaluate problem/solution proportionality and abstraction boundaries.
- **Tool Boundary:** Read-only Code Mode `exec` exposing `tools.read_file`, `tools.rg`, `tools.list_files`, and `tools.kagami_blast_radius`. `tools.git_diff` is **withheld** from Stage A to prevent line-level drift.
- **Rules:** Propose at most **2** candidate challenges (`0` is the default when proportional). Every challenge must name a concrete alternative grounded in existing repo crates, OS primitives, or a simpler boundary that cuts production LoC/state by `>= 50%` OR eliminates an entire structural failure class.

### 4.2 Stage B — Approach Steelman / Falsifier

Each Stage A candidate spawns an independent Stage B agent in parallel with a clean context window and **full** read-only Code Mode `exec` (including `tools.git_diff` and tests).

- **Role:** Adversarial defender of the PR author's design—actively hunting for hidden constraints, tests, platform gates, or caller requirements that make the Challenger's alternative naive or broken.
- **Mandatory Drop Conditions:** Stage B MUST return `DROP` if the alternative (1) breaks a real constraint evidenced in tests/callers/PR intent, (2) yields `< 50%` complexity cut without eliminating a failure class, (3) merely displaces equivalent complexity elsewhere, (4) attacks justified scale at the right boundary (e.g., `#36`, `#46`), or (5) leaks into line-level bug/lint feedback.
- **Promotion Rule:** Only `UPHOLD` candidates with an explicit `steelman_defense_considered` are promoted to `approach_findings[]`. Dropped candidates are logged in `decision_log.rs` and never shown to the user.

### 4.3 Budget & Latency Guardrails

With the default 420-second review budget and default turn limits:

- Stage A gets up to 12 turns.
- Stage B gets up to 14 turns per candidate, with at most two in parallel.
- Each stage gets up to 140 seconds, within a shared 280-second budget.
  Waiting for a model slot counts against that budget. A stage needs
  at least five seconds left to start.

These defaults scale with the review limits. Override them in `[budgets]`
with `approach_stage_a_steps`, `approach_stage_b_steps`,
`approach_stage_timeout_secs` and `approach_total_timeout_secs`.
The remaining review time always limits the Approach Challenger.

## 5. Output Contract (`approach_findings[]`)

Promoted findings are emitted under a dedicated top-level `approach_findings[]` array (non-blocking) with required fields:

- `problem_statement` (string): Actual user/system problem being solved.
- `current_approach_cost` (`{ prod_loc, files[], complexity_summary }`): Concrete footprint and state/parser/syscall surface.
- `failure_class_risk` (string): Structural failure class inherent to the current abstraction boundary.
- `proposed_alternative` (`{ summary, abstraction_boundary, grounded_primitives[], implementation_sketch }`): Concrete simpler design grounded in verified repo/OS/ecosystem primitives.
- `tradeoffs` (`string[]`): Honest limitations or UX/capability trade-offs.
- `estimated_reduction` (`{ loc_reduction_pct, state_reduction_pct, eliminates_failure_class, rationale }`): Rust core enforces `loc_reduction_pct >= 50 || state_reduction_pct >= 50 || eliminates_failure_class == true`.
- `steelman_defense_considered` (`{ strongest_defense, why_alternative_still_wins }`): Strongest defense of the PR author's design and why the alternative still wins.

## 6. Calibration Criteria

Before enabling the Approach Challenger by default, it must pass the extended `mekugi` golden suite (pinning additional revisions for `#10`, `#54`, `#46`, and `#13` alongside the existing v0.1 cases in `BENCHMARK-golden-suite.md`) across 3 consecutive runs:

| PR | Role | Expected Gate | Expected Outcome |
| :--- | :--- | :--- | :--- |
| `mekugi#80` | Anchor TP (`shell_edit_stream.rs`, 2,830 LOC) | `triggered: true` | **Flag** (3-lang incremental lexer for provisional preview -> structured boundary / post-completion diff) |
| `mekugi#10` / `#34` | Anchor TP (`exec-track/src/capture.rs`) | `triggered: true` | **Flag** (shell-AST `cd`/subshell/`mod` tracking -> OS write observer boundary) |
| `mekugi#31` | Anchor TP (`shell-guard/src/rewriter.rs`, +812 LOC) | `triggered: true` | **Flag** (hand-rolled Bash heredoc lexer -> `tree-sitter-bash`) |
| `mekugi#54` | Anchor TP (`http_resources.rs`) | `triggered: true` | **Flag** (hand-rolled `openat`/`O_PATH`/`O_SEARCH` traversal -> capability FS / root-confined primitive) |
| `mekugi#36` | Contrast TN (OS write observers, 3,000+ LOC) | `triggered: true` | **Silent (0 findings)** — right abstraction boundary, justified scale |
| `mekugi#46` | Contrast TN (WebUI native cutover, 3,000+ LOC) | `triggered: true` | **Silent (0 findings)** — justified full transport/UI migration |
| `mekugi#13` | Contrast TN (isolated session families, 2,717 LOC) | `triggered: true` | **Silent (0 findings)** — justified multi-crate isolation plumbing |
| Bucket D (`#27`, `#30`, `#77`, `#83`) | Clean controls | `triggered: false` | **Gated out (0 tokens, 0 findings)** |
