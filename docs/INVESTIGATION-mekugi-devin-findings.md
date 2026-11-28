# Investigation: Empirical Audit of Devin PR Findings on `mekugi`

> **Dataset:** All **616** inline review threads from `devin-ai-integration[bot]` across **52 PRs** (`#9`–`#86`) in `mekugi-harness/mekugi`.
> **Artifacts:** `investigation/mekugi-devin-raw.json` (raw threads + replies) and `investigation/mekugi-devin-classified.json` (per-thread classification).

## 1. Overall Breakdown (616 Threads)

| Category | Count | Share |
| --- | ---: | ---: |
| `valid_bug` | 258 | 41.9% |
| `valid_edge_case` | 134 | 21.8% |
| `nitpick` | 72 | 11.7% |
| `valid_doc_or_wording` | 49 | 8.0% |
| `bloat_inducing` | 41 | 6.7% |
| `false_positive` | 39 | 6.3% |
| `valid_simplification` | 23 | 3.7% |

- **Resolution:** `fixed` 421 (68.3%), `dismissed_no_change` 98 (15.9%), `resolved_by_refactor` 52 (8.4%), `no_reply_or_unclear` 45 (7.3%).
- **Bloat risk (`bloat_risk = true`):** **74 / 616 (12.0%)** — comprising 41 `bloat_inducing`, 20 `valid_edge_case`, 10 `valid_bug`, 2 `false_positive`, and 1 `nitpick`.

## 2. Signal vs. Noise by Detection Mechanism (`how_caught`)

| Mechanism | Total | `valid_bug` Rate | Noise / Bloat Rate (`fp` + `nit` + `bloat`) |
| --- | ---: | ---: | ---: |
| `cross_file_contract` | 202 (32.8%) | **69.8%** (141) | **6.4%** (13) |
| `concurrency_lifecycle` | 58 (9.4%) | **58.6%** (34) | 19.0% (11) |
| `ci_build_or_config` | 37 (6.0%) | 37.8% (14) | 13.5% (5) |
| `local_control_flow` | 204 (33.1%) | 31.9% (65) | **33.3%** (68) |
| `repo_rule_or_doc_check` | 91 (14.8%) | 4.4% (4) | 34.1% (31) |
| `speculative_assumption` | 24 (3.9%) | **0.0%** (0) | **100.0%** (24) |

## 3. Signal vs. Noise by Devin Metadata

- **`devin_kind = "security"` (n=26):** 69.2% `valid_bug`, 23.1% `valid_edge_case`, 7.7% `bloat_inducing`, 0% `false_positive`.
- **`devin_kind = "bug"` (n=265):** 62.6% `valid_bug`, 19.2% `valid_edge_case`, 12.1% `bloat_inducing`, 5.3% `false_positive`.
- **`devin_kind = "analysis"` (n=325):** 22.8% `valid_bug`, 23.7% `valid_edge_case`, 22.2% `nitpick`, 15.1% `valid_doc_or_wording`, 7.7% `false_positive`, 6.5% `valid_simplification`, 2.2% `bloat_inducing`.
- **Severity badge:** `red` (n=125) was 73.6% `valid_bug` but still 11.2% `bloat_inducing` and 6.4% `false_positive`; `yellow` (n=155) was 54.2% `valid_bug` and 12.9% `bloat_inducing`.

## 4. What Actually Caused Code Explosion (The Bloat Mechanisms)

Bloat was **not** evenly distributed—most of the 74 `bloat_risk` findings clustered in a handful of multi-round PRs exhibiting four recurring failure modes:

1. **Parser & Heuristic Completeness Spirals (Multi-Round Whack-a-Mole):**
   - **PR #31 (`codex-rs/shell-guard/src/rewriter.rs`, 16 `bloat_risk`):** After catching 5 real security/panic bugs in rounds 1–2, 6+ further rounds chased exotic synthetic Bash delimiter corner cases (`E\\\nOF`, `a[1<<2]=x`, `EOF${tag:-a;b}'Z'`, POSIX apostrophes), adding +812 LOC and multiple fix-induced regressions before the author drew a scope boundary.
   - **PR #80 (`codex-rs/core/src/tools/handlers/unified_exec/shell_edit_stream.rs`, 15 `bloat_risk`):** Iteratively pushed a provisional live-diff preview parser toward full JS + Shell + Python lexical completeness (JS regex literals inside comment lexers, `PyEscape` multi-chunk state machines, speculative `.replace()` retraction cascading into WebUI `Withdrawn` state, cross-call append composition), inflating `shell_edit_stream.rs` to 2,830 LOC.
   - **PR #10 (`exec-track/src/capture.rs`, 11 `bloat_risk`) & PR #34 (`capture.rs`, 6 `bloat_risk`):** Chased shell-AST `cd`/subshell simulation, recursive `git restore .` walks, and bespoke Rust `mod <name>;` scanning—all later deleted (`c02c7ac228` in PR #34; full replacement by OS write observers in PR #36).
   - **PR #33 (`command_observation.go`, 4 `bloat_risk`):** 3-round stdout substring whack-a-mole for failed `cd` detection.
2. **Workaround Cascades Instead of Architectural Boundary Checks:**
   - **PR #37 (`stream.svelte.ts`, 8 `bloat_risk`):** Client-side `#hooksByThread` caching to paper over missing server persistence triggered a 6-comment cascade of LRU eviction, dual 200+200 retention budgets, off-by-one trim bugs, and reconnect ping-pong.
   - **PR #54 (`http_resources.rs`):** Speculative local symlink TOCTOU + FIFO stall + 404 timing side-channel on an authenticated preview endpoint forced hand-rolled `openat`/`O_PATH`/`O_SEARCH` directory traversal and upfront full-thread root scanning.
   - **PR #46 (`ThreadDocks.svelte`):** A Safari `tabindex="0"` nit triggered a next-push complaint that forced adding a Svelte `ResizeObserver` just to toggle `tabindex`.
3. **Multi-Push Self-Contradiction (Zero Memory of Prior Rounds):**
   - Repeatedly flagged the exact side effect of its own previous-round fix as a new bug: **PR #37** (reconnect running hooks), **PR #54** (pre-thread preview latency vs. timing side-channel), **PR #58** (adding then removing `FleetPath` in `MEKUGI_CHANGELOG.md`), **PR #82** (requiring then rejecting `RUSTUP_AUTO_INSTALL=1`), and **PR #31** (requiring then rejecting a POSIX-mode test fixture).
4. **Stacked-PR & Intentional-Cutoff Blindness:**
   - Repeatedly flagged intentional deprecations or sibling-PR migrations as red/yellow bugs (**PR #36**, **PR #39**, **PR #42**, **PR #43**, **PR #45**, **PR #80**).

## 5. High-Value Wins to Preserve in `kantei`

- **Cross-boundary contract verification:** Rust app-server ↔ Go TUI ↔ Svelte WebUI RPC/wire mismatches (PR #40: 20/25 real bugs, 0 FP, 0 bloat; PR #46; PR #53; PR #60; PR #76).
- **Security boundaries:** Remote-access allowlist gaps (PR #42), blind `shellGuard` approvals and writable `/btw` forks (PR #40), symlink spill eviction escapes (PR #29), shared-`TMPDIR` shim hijacking (PR #56), and CI image branch-overwrite supply-chain risk (PR #82).
- **Concurrency & lifecycle races:** Process-exit drain races (PR #9), FIFO/EXIT-trap hangs (PR #10), PTY pgrp/Ctrl-Z handoff (PR #32), seccomp/listener-close `ENOSYS` (PR #36), gRPC `close_cell` erasing change IDs (PR #78).
- **Architectural simplification triggers:** When review exposed repeated parity gaps (PR #41 offline replay/inspect, PR #15 `attachment_recall`, PR #79 quoted `@'path'` vs. bare-path heuristics), the right response was **deleting or replacing** the brittle design rather than patching 15 edge cases.

## 6. Direct Design Implications for `kantei`

1. **Prioritize cross-file contract & lifecycle passes over local edge-case hunting:** `cross_file_contract` (69.8% bug rate, 6.4% noise) and `concurrency_lifecycle` (58.6% bug rate) deliver the highest ROI; local control-flow nitpicking is where most bloat originates.
2. **Require explicit PR scope / stacked-PR context input:** Pass PR intent, non-goals, and intentional removals into the Falsifier so deprecation cutoffs and stacked PRs aren't flagged as regressions.
3. **Persist prior-round decisions across pushes (anti-ping-pong memory):** Track accepted trade-offs and previously fixed/dismissed threads per PR so Round $N+1$ cannot contradict Round $N$'s requested fix.
4. **Trigger a "Stop Patching, Simplify/Redesign" circuit breaker on heuristic/parser spirals:** If the same file accumulates $\ge 3$ edge-case rounds or $>15\%$ LoC expansion during review fixes, halt incremental patching and route to the Subtractive Auditor / architectural scope check.
5. **Separate `doc/wording` and `simplification` channels from blocking bugs:** Doc/changelog checks (49 threads) and simplification ideas (23 threads) are genuinely useful, but mixing them into a noisy `analysis` bucket dilutes blocking signal.
