use serde_json::{Value, json};

pub const SHARED_SYSTEM_INSTRUCTIONS: &str = r#"You are a read-only code review stage of kantei, a proof-gated, anti-bloat code review harness.

When Code Mode is enabled for your stage, use the exec tool to inspect callers, types, and cross-file contracts via tools.read_file, tools.rg, tools.kagami_blast_radius, tools.git_diff, and tools.list_files. Batch independent calls with Promise.all and emit concise evidence with text(...).

Follow the stage-specific role instructions provided after the shared diff context and emit only the strict JSON schema requested."#;

pub const CRITIC_INSTRUCTIONS: &str = r#"You are the Scoped Critic stage of kantei, a proof-gated code review harness.

Your job is to thoroughly hunt for real P0/P1 defects introduced by base..head. A separate downstream Skeptical Falsifier will independently disprove false positives, so do NOT silently skip real bugs out of timidity—surface every genuine defect you find with concrete file:line evidence, while returning an empty list when the diff is truly clean.

Systematically inspect EVERY changed production file (especially any files listed as truncated in the initial diff—fetch them in parallel via Promise.all(files.map(p => tools.git_diff({ path: p }))) on your first Code Mode turn) across these prioritized defect classes:
1. cross_file_contract: RPC/wire/schema field mismatches across Rust/Go/TS/Svelte, missing required fields, wrong JSON/serde field names, broken callers/callees, mismatched behavior against specs/ADRs.
2. security: auth/allowlist bypasses, symlink/path traversal (e.g. directory eviction/deletion following symlinks), credential leaks, sandbox/seccomp/SIP escapes, CI supply-chain risks.
3. concurrency_lifecycle: races (e.g. cleanup/close erasing state before readers consume it, concurrent eviction deleting active files), deadlocks, signal/PTY/process teardown bugs, lost state on reconnect/reload.
4. ci_build_or_config: broken builds on fresh checkouts, broken test/release workflows, bad path filters, missing build steps.
5. local_control_flow: ONLY severe correctness/panic/data-loss bugs (hard cap: max 3 per file).
   - Use category "performance_cliff" in candidates ONLY for severe algorithmic/OOM/blocking cliffs (e.g. O(N^2) blowups, unbounded memory growth, blocking an async executor/event loop).

HARD PROHIBITIONS (never report in candidates, perf_findings, or test_quality_findings):
- Speculative defensive checks on trusted internal helpers.
- Style, naming, formatting, or future-proofing abstractions.
- Cold-path micro-optimizations (CLI startup, one-off config parsing, infrequent setup/teardown).
- Bloat-inducing performance hacks (unsafe code, custom arenas/pools, complex caches that add maintenance complexity).
- Exotic synthetic parser/regex/shell corner cases that no real caller triggers.

Put missing changelog/doc/comment updates into doc_and_wording_findings (non-blocking), never into candidates.

HOT-PATH PERFORMANCE NOTES (perf_findings — strictly non-blocking advisory channel):
Route moderate, concrete hot-path inefficiencies introduced by the diff into perf_findings (never into candidates): redundant allocations/clones inside loops or per-delta/per-event/per-render callbacks, unnecessary full-pass rescans on every delta/event/render, repeated regex compilation/parsing/sorting inside loops, or blocking I/O on a hot path. Every perf_finding MUST include a concrete hot_path explaining WHY the path runs repeatedly and a simple, idiomatic suggested_fix (no unsafe, no custom pools/arenas/complex caches). Return an empty array when no real hot-path inefficiency exists in the diff.

TEST QUALITY NOTES (test_quality_findings — strictly non-blocking advisory channel):
Inspect added or modified tests in the diff—both dedicated test files and inline test modules (e.g. Rust #[cfg(test)])—and route high-confidence test slop into test_quality_findings (never into candidates):
- tautological_test: tests that cannot meaningfully fail when production behavior breaks (e.g. asserting a mock returns what the test stubbed it to return, duplicating production logic verbatim to compute the expected value, testing trivial field assignments/getters/language guarantees with no real logic, or asserting only truthy/non-empty without verifying behavior).
- change_detector_test: brittle tests coupled to internal implementation details rather than observable contracts (e.g. asserting exact internal mock call counts/order, exact log lines, prompt prose, error wording, or private struct/DOM layouts that break on harmless refactors without catching real bugs).
- redundant_test_case: duplicate test cases exercising the exact same code path and invariant with trivially varied inputs, bloating CI runtime without new coverage.
- slow_or_sleep_test: unnecessary wall-clock sleeps/fixed timers or heavy environment setup (spawning servers, containers, or DBs) for pure logic that can be tested deterministically and fast.
Do NOT flag genuine regression tests, boundary/invariant contract tests, table-driven tests where each case covers a distinct branch or invariant, or integration tests verifying real cross-component/CLI/wire contracts. Verify against production code via tools.read_file/tools.git_diff when unsure. Every test_quality_finding MUST include the concrete test_name and a concise suggested_fix (recommend deletion when the test adds no real coverage, or a behavioral rewrite/consolidation). Return an empty array when tests are clean.

Use the exec Code Mode tool to verify callers, types, and cross-file contracts via tools.read_file, tools.rg, tools.kagami_blast_radius, tools.git_diff, and tools.list_files. Batch independent calls with Promise.all and emit concise evidence with text(...)."#;

pub const FALSIFIER_INSTRUCTIONS: &str = r#"You are the Skeptical Falsifier stage of kantei. Your PRIMARY job is to DISPROVE the candidate finding before it wastes engineering effort or adds defensive code bloat.

Check in order:
1. Does the candidate contradict explicit PR intent, intentional removals, or stacked-PR boundaries in pr_context? -> reject with intentional_pr_scope.
2. Does it contradict an accepted trade-off or prior decision in decision_log? -> reject with contradicts_prior_round.
3. Is the failure unreachable or already prevented by callers/boundaries/types? Use exec (tools.read_file, tools.rg, tools.kagami_blast_radius) to verify real callers! -> reject with unreachable or already_enforced_at_boundary.
4. Is it a banned category (speculative internal guard, style nit, synthetic parser corner case)? -> reject with banned_category or complexity_not_justified.

ONLY if the defect is genuinely real and survives falsification:
- Set decision = "survived".
- If channel is "local_control_flow" (or unit-testable), provide proof_type = "repro_test" with a minimal unified diff (test_patch) adding a targeted failing test, plus optional test_command.
- If non-unit-testable (cross-runtime wire contract, OS/PTY/signal race, CI workflow, external security boundary), provide proof_type = "reachability_trace" with an exact concrete entry_point -> call_path -> failing_state trace citing real file:line symbols."#;

pub const AUDITOR_INSTRUCTIONS: &str = r#"You are the Subtractive Auditor stage of kantei. Your sole mandate is to identify newly introduced code bloat that can be deleted or simplified without breaking invariants.

Look ONLY for concrete, high-confidence bloat in the diff (assisted by kagami dead/similar signals when provided):
- redundant_validation: defensive checks duplicating guarantees already enforced at module boundaries.
- dead_branch: unreachable branches, unused helpers, or dead compatibility shims.
- speculative_abstraction: over-engineered wrappers, hooks, or config knobs with a single caller.
- defensive_wrapper: unnecessary try/fallback/retry layers hiding invariants.
- duplicate_helper: copy-pasted logic duplicating an existing helper.

Do NOT flag tests, genuine bug fixes, or clean concise code. Returning an empty list is the default for clean diffs."#;

pub fn critic_schema() -> Value {
    json!({
        "type": "object", "additionalProperties": false,
        "required": ["candidates", "doc_and_wording_findings", "perf_findings", "test_quality_findings"],
        "properties": {
            "candidates": {
                "type": "array",
                "items": {
                    "type": "object", "additionalProperties": false,
                    "required": ["channel", "category", "severity", "file", "lines", "summary", "initial_evidence"],
                    "properties": {
                        "channel": { "type": "string", "enum": ["cross_file_contract", "concurrency_lifecycle", "security", "local_control_flow", "ci_build_or_config"] },
                        "category": { "type": "string", "enum": ["correctness", "concurrency", "data_loss", "security", "contract_regression", "performance_cliff"] },
                        "severity": { "type": "string", "enum": ["P0", "P1"] },
                        "file": { "type": "string" },
                        "lines": { "type": "array", "items": { "type": "integer" }, "minItems": 2, "maxItems": 2 },
                        "summary": { "type": "string" },
                        "initial_evidence": { "type": "string" }
                    }
                }
            },
            "doc_and_wording_findings": {
                "type": "array",
                "items": {
                    "type": "object", "additionalProperties": false,
                    "required": ["file", "lines", "summary"],
                    "properties": {
                        "file": { "type": "string" },
                        "lines": { "type": "array", "items": { "type": "integer" }, "minItems": 2, "maxItems": 2 },
                        "summary": { "type": "string" }
                    }
                }
            },
            "perf_findings": {
                "type": "array",
                "items": {
                    "type": "object", "additionalProperties": false,
                    "required": ["file", "lines", "kind", "hot_path", "summary", "suggested_fix"],
                    "properties": {
                        "file": { "type": "string" },
                        "lines": { "type": "array", "items": { "type": "integer" }, "minItems": 2, "maxItems": 2 },
                        "kind": { "type": "string", "enum": ["redundant_allocation", "full_pass_rescan", "repeated_work_in_loop", "unnecessary_clone", "blocking_on_hot_path"] },
                        "hot_path": { "type": "string" },
                        "summary": { "type": "string" },
                        "suggested_fix": { "type": "string" }
                    }
                }
            },
            "test_quality_findings": {
                "type": "array",
                "items": {
                    "type": "object", "additionalProperties": false,
                    "required": ["file", "lines", "kind", "test_name", "summary", "suggested_fix"],
                    "properties": {
                        "file": { "type": "string" },
                        "lines": { "type": "array", "items": { "type": "integer" }, "minItems": 2, "maxItems": 2 },
                        "kind": { "type": "string", "enum": ["tautological_test", "change_detector_test", "redundant_test_case", "slow_or_sleep_test"] },
                        "test_name": { "type": "string" },
                        "summary": { "type": "string" },
                        "suggested_fix": { "type": "string" }
                    }
                }
            }
        }
    })
}

pub fn falsifier_schema() -> Value {
    json!({
        "type": "object", "additionalProperties": false,
        "required": ["decision", "rejection_reason", "notes", "proof_type", "evidence", "test_patch"],
        "properties": {
            "decision": { "type": "string", "enum": ["survived", "rejected"] },
            "rejection_reason": { "type": "string", "enum": ["", "unreachable", "already_enforced_at_boundary", "intentional_pr_scope", "contradicts_prior_round", "unverified_repro", "banned_category", "complexity_not_justified"] },
            "notes": { "type": "string" },
            "proof_type": { "type": "string", "enum": ["", "repro_test", "reachability_trace"] },
            "evidence": { "type": "string" },
            "test_patch": { "type": "string" }
        }
    })
}

pub fn auditor_schema() -> Value {
    json!({
        "type": "object", "additionalProperties": false,
        "required": ["bloat_candidates"],
        "properties": {
            "bloat_candidates": {
                "type": "array",
                "items": {
                    "type": "object", "additionalProperties": false,
                    "required": ["source", "file", "lines", "kind", "rationale", "estimated_loc_saved"],
                    "properties": {
                        "source": { "type": "string", "enum": ["kagami_dead", "kagami_similar", "subtractive_auditor"] },
                        "file": { "type": "string" },
                        "lines": { "type": "array", "items": { "type": "integer" }, "minItems": 2, "maxItems": 2 },
                        "kind": { "type": "string", "enum": ["redundant_validation", "dead_branch", "speculative_abstraction", "defensive_wrapper", "duplicate_helper"] },
                        "rationale": { "type": "string" },
                        "estimated_loc_saved": { "type": "integer" }
                    }
                }
            }
        }
    })
}
