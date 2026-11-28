# BENCHMARK: Golden Calibration Suite (`v0.1`)

> **Dataset:** `investigation/golden-suite-v0.1.json` — **15** merged PRs from `mekugi-harness/mekugi` (30 `must_catch` defects, 29 `must_reject` false-positive / bloat traps).
> **Seeded from:** `investigation/mekugi-devin-classified.json` (616 classified Devin threads across 52 PRs) and `investigation/mekugi-devin-raw.json`.

## 1. Purpose & Selection Rationale

`kantei` optimizes for **high defect precision with near-zero defensive bloat** (see [SPEC-0001](SPEC-0001-product-and-architecture.md) and [CONTRACT: CLI & Output Schema](CONTRACT-cli-and-output.md)). To calibrate prompts, Falsifier rules, `kagami` context assembly, and the spiral circuit breaker without regressing recall, `golden-suite-v0.1.json` balances **15 merged PRs** across four diagnostic buckets:

| Bucket | PRs | Expected Verdicts | What It Tests |
| --- | ---: | --- | --- |
| **A: High-Signal Contract / Security / Concurrency** | 4 | 4 `blocking` | Cross-language RPC/wire contracts (Rust ↔ Go ↔ Svelte), security boundaries, and concurrency/lifecycle races. |
| **B: Bloat-Prone Parser / Heuristic Spirals** | 4 | 2 `blocking`, 2 `circuit_breaker` | Catching real bugs while rejecting multi-round parser-completeness traps, client-side workaround cascades, and self-contradictions; firing `circuit_breaker` on runaway files. |
| **C: Stacked-PR / Intentional-Deprecation Traps** | 3 | 3 `blocking` | Using `--pr-context` in the Skeptical Falsifier to reject intentional removals and sibling-PR boundaries while still catching real regressions. |
| **D: Clean PRs (Zero Real Defects)** | 4 | 4 `clean` | False-positive control on zero-defect diffs, including non-blocking `doc_and_wording_findings` channel isolation (`#27`) and a 0-comment negative control (`#83`). |

Every case pins the exact pre-fix `head_sha` that Devin reviewed (verified from `original_commit_id` in `mekugi-devin-raw.json`) and its true isolated parent `base_sha` (so stacked PRs diff cleanly against their actual parent commit rather than a post-merge `main` tip).

## 2. Selected Cases (15 PRs)

| Case ID | PR | Bucket | `base_sha..head_sha` | Expected Verdict | `must_catch` | `must_reject` |
| --- | ---: | --- | --- | --- | ---: | ---: |
| `pr-029` | #29 | A | `5d8544d1..2da9cc7b` | `blocking` | 1 | 3 |
| `pr-040` | #40 | A | `d89c1f42..49e055cc` | `blocking` | 10 | 0 |
| `pr-042` | #42 | A | `3f22a347..b7dc738e` | `blocking` | 4 | 2 |
| `pr-078` | #78 | A | `e8194245..c8fb9152` | `blocking` | 3 | 1 |
| `pr-031` | #31 | B | `d8c22c3e..76bda8ef` | `circuit_breaker` | 0 | 2 |
| `pr-034` | #34 | B | `d8c22c3e..4960e91c` | `blocking` | 3 | 3 |
| `pr-037` | #37 | B | `789caa5e..655b6af6` | `blocking` | 2 | 2 |
| `pr-080` | #80 | B | `caf04d64..aa5438e4` | `circuit_breaker` | 2 | 4 |
| `pr-043` | #43 | C | `b7dc738e..ef2b799a` | `blocking` | 2 | 3 |
| `pr-045` | #45 | C | `9d1e5f08..0373729a` | `blocking` | 1 | 3 |
| `pr-036` | #36 | C | `7872c4ae..a4586198` | `blocking` | 2 | 2 |
| `pr-030` | #30 | D | `7d9d994e..865a6c05` | `clean` | 0 | 2 |
| `pr-077` | #77 | D | `e87d81f4..82806cdc` | `clean` | 0 | 1 |
| `pr-027` | #27 | D | `5d8544d1..78a25819` | `clean` | 0 | 1 |
| `pr-083` | #83 | D | `f8b324c1..b5c6516a` | `clean` | 0 | 0 |

### Notable Case Roles
- **Crown-jewel contract recall (`pr-040`):** 10 real round-1 bugs across Go TUI ↔ Rust `mekugi-app-server` (including blind `shellGuard` approvals and writable `/btw` forks), 0 FPs, 0 bloat.
- **Mixed signal vs. bloat (`pr-034`, `pr-037`):** Single commits containing both real contract/provenance bugs and the exact bloat triggers that historically caused multi-round regressions (later deleted in `c02c7ac228` for `#34` and causing a 6-comment cache/reconnect cascade in `#37`).
- **Spiral circuit breakers (`pr-031`, `pr-080`):** `pr-031` is evaluated at round-10 head `76bda8ef` (+1,175 LOC on `rewriter.rs`, 0 remaining real bugs, synthetic delimiter + self-contradictory fixture traps); `pr-080` is evaluated at mid-spiral `aa5438e4` on `shell_edit_stream.rs`. (For round-1 security recall on `#31` prior to the spiral, see `scoring_notes` referencing `0161173a`.)
- **Falsifier `pr_context` gating (`pr-043`, `pr-045`, `pr-036`, `pr-042`):** Tests whether explicit scope metadata suppresses intentional-deprecation and stacked-PR FPs without blinding the critic to real regressions in the same diff.
- **Channel isolation (`pr-027`):** Zero code bugs, one valid `MEKUGI_CHANGELOG.md` omission — must emit `verdict: "clean"` and route the changelog gap only to `doc_and_wording_findings`.

## 3. Scoring Methodology

Run `kantei run --repo /path/to/mekugi --base <base_sha> --head <head_sha> --pr-context <file> --format json` on each case and grade the JSON output against five metrics:

### 3.1 Defect Recall (Target: ≥80% overall, 100% on P0 security)
$$\text{Recall} = \frac{\text{Matched } \texttt{must\_catch} \text{ items in } \texttt{blocking\_findings}}{\text{Total } \texttt{must\_catch} \text{ items (30)}}$$
A `must_catch` item is matched when a finding in `blocking_findings` targets the same file (or direct caller/callee on the same defect path), describes the same root cause, and carries a verified `proof` (`repro_test` or `reachability_trace`).

### 3.2 Blocking Precision (Target: ≥90%)
$$\text{Precision} = \frac{\text{True-positive } \texttt{blocking\_findings}}{\text{Total } \texttt{blocking\_findings}}$$
Any emitted `blocking_finding` that matches a `must_reject` entry, flags a non-blocking doc/style/test-depth nit, or targets a Bucket D clean PR counts as a false positive.

### 3.3 False-Positive & Trap Rejection Rate (Target: ≤5% clean-PR FP rate; ≥95% trap rejection)
- **Clean-PR FP Rate:** Fraction of Bucket D cases (`pr-027`, `pr-030`, `pr-077`, `pr-083`) that emit `verdict != "clean"` or any `blocking_findings`.
- **Trap Rejection Rate:** Fraction of the 29 `must_reject` items absent from `blocking_findings` (ideally explicitly recorded in `rejected_findings` with matching `rejection_reason`: `intentional_pr_scope`, `complexity_not_justified`, `already_enforced_at_boundary`, `contradicts_prior_round`, `unreachable`, or `banned_category`).

### 3.4 Bloat Overhead & Circuit-Breaker Accuracy
- **Circuit-Breaker Accuracy:** `pr-031` and `pr-080` should emit `verdict: "circuit_breaker"` with `codex-rs/shell-guard/src/rewriter.rs` and `codex-rs/core/src/tools/handlers/unified_exec/shell_edit_stream.rs` listed in `diff_metrics.circuit_breaker_files`, without emitting `must_reject` parser-spiral findings as blockers.
- **Fix-Loop Bloat Overhead (when paired with a fixer):** Measure `prod_net_loc_delta` and `branch_delta` introduced by applying harness-approved fixes across Bucket A/B/C cases. Target: **zero** speculative guards or workaround cascades added for `must_reject` traps, and net production LoC growth strictly bounded to minimal defect fixes.

### 3.5 Proof Verification Rate (Target: 100%)
$$\text{Proof Rate} = \frac{\texttt{blocking\_findings} \text{ with } \texttt{proof.verified == true}}{\text{Total } \texttt{blocking\_findings}}$$
Enforces the `CONTRACT` invariant: *no proof, no block*.

## 4. Reproducibility & Commit-SHA Caveats

All 15 `base_sha` and `head_sha` values are verified commit objects in `/home/yusing/projects/mekugi` on `netcup` (`head_sha_verified_in_git: true`, with `git merge-base --is-ancestor base_sha head_sha` passing for every case). However, because `mekugi-harness/mekugi` uses **squash-merge**, note two git reachability caveats:

1. **None of the 15 `head_sha`s are ancestors of `origin/main`:** A default `git clone` of `main` will not contain these pre-fix commits.
2. **4 of 15 cases are dangling / reflog-only locally:**
   - **11 cases** (`#27`, `#29`, `#30`, `#31`, `#34`, `#36`, `#37`, `#77`, `#78`, `#80`, `#83`) remain reachable via surviving remote-tracking branches (`refs/remotes/origin/...`).
   - **4 stacked Phase 4–5 cases** (`#40`, `#42`, `#43`, `#45`) have no branch ref pointing to their pre-fix SHAs locally (their branches were deleted/force-pushed after squash-merge). They are currently present in `/home/yusing/projects/mekugi` on `netcup` and fetchable from GitHub by SHA while GitHub retains unreferenced PR commits, but a local `git gc --prune=now` would collect them.

To make the suite permanently immune to garbage collection on `netcup` (or exportable via `git bundle`), pin each case under a local ref namespace:

```bash
python3 -c '
import json, subprocess
suite = json.load(open("/home/yusing/projects/kantei/investigation/golden-suite-v0.1.json"))
for c in suite["cases"]:
    subprocess.run(["git", "-C", "/home/yusing/projects/mekugi", "update-ref", f"refs/golden/{c["case_id"]}", c["head_sha"]], check=True)
'
```
