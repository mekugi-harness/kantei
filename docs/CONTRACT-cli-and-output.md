# CONTRACT: CLI & Output Schema

> **Status:** Planned (draft contract; subject to change before v0.1 implementation).

## 1. Planned CLI Surface

```text
kantei run [options]
kantei plan [options]
kantei evidence [options]
```

### Offline review plan

Use `kantei plan` to inspect blocking review coverage before starting
checks or inference. It needs local Git data and skips backend setup,
UI audits, static gates, indexing, and review stages.

- `--repo`, `--base`, and `--head` select the same range as `run`.
- Use `--staged` or `--working-tree` to replace the head with a snapshot.
  These modes are mutually exclusive. Both default the base to `HEAD`.
  The working tree includes untracked files unless Git ignores them.
- Both commands use Git rename detection with its 50% similarity threshold
  and a limit of 1,000 for the exhaustive search. A move counts once under
  its destination. A copy counts as an addition, even when local Git
  settings enable copy detection or disable rename detection.
- Both commands use the reviewed snapshot's `[diff]` config. Only a
  checked-out `HEAD` without a committed config can use the file on disk.
  Config files must use UTF-8.
- Git input resolution uses local objects and disables Git transport.
  In a partial clone, download any missing objects before planning or
  reviewing. An unavailable committed config or a missing blob needed
  for the diff stops planning with exit code `3`. Invalid refs and
  malformed config use exit code `2`.
- `--max-truncated-files N` overrides `[diff].max_truncated_prod_files`.
  `--allow-oversized-diff` previews how bypassing the guard affects
  coverage. Neither option changes shard assignments.

Markdown is the default. With `--format json`, stdout contains a plan
with the following fields and no patch text or review verdict.

- `target` identifies the repository and resolved refs and commits.
  `files_changed` counts all changed files, including `deleted_files`.
- `shards` lists each shard's zero-based `id`, subsystem `label`,
  assigned `files`, and patch `bytes`. Markdown numbers shards from one.
  `prod_files_included` counts assigned production files.
- `test_files` can receive advisory review. `excluded_generated_files`
  combines generated files, artifacts, and `[diff].exclude_globs` matches.
- `truncated_prod_files` includes `overflow_prod_files`. Overflow means
  some production files have no shard. In that case `coverage_incomplete`
  is true, even with `allow_oversized_diff` enabled.
- `max_shards`, `max_shard_bytes` (minimum 1024), and
  `max_truncated_prod_files` (null means unlimited) are effective limits.
- `guard.status` is `pass`, `warning`, or `blocked`. Warnings and blocks
  include a `guard.message`. Overflow or exceeding the truncation limit
  blocks review unless bypassed. Otherwise, three or more truncated
  files trigger a warning.

A blocked plan still prints in full and exits with code `2`. A passing
plan or a warning exits with code `0`. Invalid input and runtime failures
produce an error on stderr without a plan.

### Offline evidence

`kantei evidence` prints the embedded Kagami results for a Git diff.
It accepts the same Git targets and snapshots as
[the review plan](#offline-review-plan), with the same local object,
rename and config rules. It skips authentication, checks and inference.
It uses the full diff before review sharding. The shard guard and its
CLI options apply only to `plan` and `run`.

The reviewed `[diff].exclude_globs`, test paths and generated files
limit which production changes can trigger a code result. Other files
can still supply graph context. The reviewed `[kagami]` settings
control indexing, confidence and similarity. Repeat `--scip PATH` to
supply local indexes alongside `[kagami].scip_files`. Config paths
must be inside the repository. Overlays come from disk and apply only
to the head graph.

Markdown is the default. With `--format json`, stdout contains
`target` and `files_changed` as in the plan, a Kagami `diagnostic`
and five advisory sections. There is no review verdict or patch.
Source spans and boundary line ranges are one-based and inclusive.

- `dead` lists newly dead symbols in changed production files.
  Subtraction accounts for recognized renames and line shifts.
  A declaration can lose its last caller outside the edited lines.
- `unchanged_dead` looks for helpers orphaned by production deletions
  in scope. Excluded changes cannot supply former callers or suppress
  results from eligible files.
  Status `ok` includes symbols with up to five `former_callers_in_diff`
  each, traced up to six hops. Their `base_line` identifies the former
  caller declaration. An optional `via` gives intermediate symbols.
  Status `empty` means the pass found no attributed rows, `skipped`
  gives a reason such as insufficient time or changed ignore rules,
  `suppressed` gives the `raw_count` when it exceeds 25, and `error`
  means the pass failed.
- `similar` lists head pairs where a function span overlaps an added
  line or an interior deletion anchor. A comment inside an existing
  duplicate can qualify. The other function may be unchanged. Kagami
  samples large groups and does not compare pairs against the base.
- `doc_diagnostics` lists new document issues, including broken links
  and anchors in unchanged files that reference a changed target.
- `boundaries` shows callers, callees and language bridges for changed
  symbols. Analysis considers up to 200 symbols and reports up to 30.
  Each symbol lists up to eight files per direction and eight bridges.
  When the analysis limit applies, connected symbols take priority
  and files take turns. A review can also show critics short excerpts
  from production callers at the pinned head. The offline report
  contains only the boundary data, not the source excerpts.

`dead` and `doc_diagnostics` each show up to 25 `symbols` with a
`total_dead` count. `unchanged_dead` shows up to 10 `symbols` with
`total_unchanged_dead`. `similar` shows up to 15 `pairs` with
`total_pairs`. Counts precede row limits. A section's `truncated` flag
marks a row limit or an early stop during boundary analysis. The nested
lists of callers, files and bridges have independent limits without
flags. A null section means no report was produced. Unsupported
languages and source blobs over 4 MiB can be skipped.

Check `diagnostic.status` and the process exit code together.

- `ok` and `skipped` exit with `0`, including when results are
  limited. An empty diff skips indexing and reports `skipped`.
- `error` exits with `3`. The report includes the reason and any
  usable rows. This covers invalid pinned `.kagami.toml`, missing
  SCIP files and index failures. Timings in `diagnostic.message`
  vary between runs.
- Invalid arguments, refs or `.kantei.toml` exit with `2`. Git
  failures before analysis exit with `3`. Both cases emit an error
  on stderr without a report.

### Core Options (Planned)
- `--repo <path>`: Path to the target git repository (default: current working directory).
- `--base <ref>`: Base git ref for comparison (default: repository default branch, or `HEAD` for `--staged`, `--working-tree`, and `--patch`).
- `--head <ref>`: Head git ref for comparison (default: `HEAD`).
- `--patch <path|->`: Apply a unified diff/patch file (or `-` to read from stdin, e.g. `mchanges amber1..amber3 | kantei run --patch -`) into an unreferenced ephemeral git commit without modifying the index or working tree. Conflicts with `--staged` and `--working-tree`. When `--base` is omitted and forward application onto `HEAD` fails on a dirty working tree, Kantei reverse-applies the patch onto an ephemeral working-tree snapshot to preserve the exact diff range and surrounding context.
- `--pr-context <path>`: Optional JSON or Markdown file. Lead with the
  user or agent task and its expected result. Name non-goals, intentional
  removals and what belongs to a different PR in the stack. Blocking
  critics see the first 4 KiB after trimming whitespace. The Falsifier
  sees the full file. The Approach Challenger can shorten or omit the
  text to fit its budget.
- `--decision-log <path>`: Reuse one log per change across rounds.
  If each of the last three rounds reported the same file without an
  executable repro, the next review stops before inference. On
  `circuit_breaker`, stop automatic edits and reassess the evidence.
- `--evidence <path>`: Import [external regression evidence](#external-regression-evidence)
  for the last round. Requires `--decision-log`. This is separate from
  the offline `kantei evidence` command.
  Keep both files outside the repository. If a supplied path appears
  in either reviewed tree, even unchanged, preflight rejects it. This
  includes snapshots such as `--working-tree`. Kantei cannot identify
  private copies you do not specify.
- `--format <json|markdown>`: Output format (default: `json`).
- `--max-critic-steps`, `--max-xbound-steps`, `--max-falsifier-steps`:
  Limit evidence turns per reviewer. Each falsifier gets 14 by default.
  The CLI treats zero as one turn. `.kantei.toml` rejects zero.
  One turn can batch multiple lookups. The reviewer can answer after
  the last lookup. If a falsifier requests another lookup instead,
  Kantei denies it and reports `incomplete` even if a final extraction
  recovers JSON. All turns share the review deadline.
- `--repro-timeout <seconds>`: Budget per differential attempt, shared
  by checkout, head and base (default 90, minimum 10). For cold builds,
  increase this and the overall `--timeout-secs` budget. Process shutdown
  and cleanup can extend elapsed time beyond these budgets.
- `--verify-repro <auto|always|never>`: Defaults to `never`. Reviewers
  must trace failures through the source. Unexecuted test patches cannot
  block. Use `auto` for differential tests with eligible trace fallbacks
  or `always` to require executable proof.
- `--no-cache`: Bypass local stage checkpoints for this run. Otherwise,
  Kantei can reuse completed blocking, advisory and audit results for
  the same revisions, prompt and inference settings. It still checks
  candidates against the diff and runs the applicable proof steps.
  A graph error or an external SCIP index disables reviewer checkpoints.
  Provider prompt caching is separate.
- `--static-gates`: Run matching repository checks and `[togi]` builds.
  Conflicts with `--no-static-gates`, the default.
- `--browser`: Run configured Playwright checks on production UI changes.
  Conflicts with `--skip-browser`, the default. Neither option enables
  reproduction tests.
- `--backend <openai|claude>`: Inference backend SDK to run all stages on (default: `openai`).
- `-p, --profile <name>`: Harness profile name. Loads `${CODEX_HOME:-~/.codex}/<name>.config.toml` on `openai` (model, reasoning effort, service tier, and `[model_providers.<provider>]` endpoint/credentials) or `${CLAUDE_CONFIG_DIR:-~/.claude}/<name>.settings.json` on `claude` (model, effort, `ANTHROPIC_BASE_URL`, credentials, and allowlisted provider env). Also supported on `kantei doctor` and via `.kantei.toml` `[inference].profile`.
- `--model <model>`: Reviewer model for Critic and default for other stages (defaults to `${CODEX_HOME:-~/.codex}/config.toml` `.model` or `gpt-6.3-astra` on `openai`; `${CLAUDE_CONFIG_DIR:-~/.claude}/settings.json` `.model` or `opus` on `claude`).
- `--falsifier-model <model>`: Optional override model for the Falsifier stage (defaults to the primary model).
- `--auditor-model <model>`: Optional override model for the Subtractive Auditor stage (defaults to the primary model).
- `--thinking-effort <effort>`: Reasoning effort level, validated per backend.
  - On `openai`: defaults to `medium`; allowed: `none`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max`.
  - On `claude`: defaults to `high`; allowed: `low`, `medium`, `high`, `xhigh`, `max`.
- `--service-tier <fast|default|flex>`: Provider service tier.
  - On `openai`: defaults to `fast` (mapped to OpenAI `priority`), supports `fast`, `default`, and `flex`.
  - On `claude`: defaults to `default`; explicit `fast` enables SDK `fastMode`; `flex` fails fast with exit code `2`.
- `--base-url <url>`: Override the LLM API base URL (OpenAI/Codex base URL on `openai`, or `ANTHROPIC_BASE_URL` on `claude`).
- `--claude-bin <path>`: Explicit path to the `claude` CLI executable when using the Claude backend (overrides `CLAUDE_CODE_EXECUTABLE` and `PATH`).
- `--scip <path>`: Repeatable path to a SCIP index file (`.scip` or `.scip.json`) overlaid onto the shared in-memory `kagami` `CodeGraph` (also configurable via `.kantei.toml` `[kagami].scip_files`, alongside `min_confidence`, `cross_lang_similar`, and `min_similarity`).

### External regression evidence

Use a trusted CI producer to pair each reported finding with one
regression case. The producer is responsible for the truth of the
results and the mapping from test case and file to defect. A passing
suite, a proposed test or a claim that the fix works is not enough.
Kantei checks consistency and Git history, not the authenticity of a
JSON file.

Example `verification.json` for the first round. Replace the illustrative
commit IDs and run IDs with the actual ones:

```json
{
  "schema_version": "kantei.verification.v1",
  "round": 1,
  "pairs": [
    {
      "finding_id": "F-001",
      "test_path": "tests/items.rs",
      "before": {
        "test_id": "preserves_empty_items",
        "command": "cargo test --test items -- --exact preserves_empty_items",
        "run_id": "ci-21",
        "head_sha": "1111111111111111111111111111111111111111",
        "clean_revision": true,
        "tests_run": 1,
        "exit_code": 101,
        "outcome": "failed"
      },
      "after": {
        "test_id": "preserves_empty_items",
        "command": "cargo test --test items -- --exact preserves_empty_items",
        "run_id": "ci-22",
        "head_sha": "2222222222222222222222222222222222222222",
        "clean_revision": true,
        "tests_run": 1,
        "exit_code": 0,
        "outcome": "passed"
      }
    }
  ]
}
```

- Use the same base and the previous round's unverified `F-...` IDs.
  Include at least one pair. Do not reuse cases, finding IDs or run IDs.
  A static gate's finding ID also works if an individual case from the
  gate reproduces the failure.
- Run the same command and named test on two clean revisions. The case
  itself must fail (positive exit) and then pass (zero). A setup failure
  or skipped test is not a failing case.
- Set `test_path` to the repository-relative path of the regression
  test, using forward slashes. It must name the same regular file with
  identical content and mode in both revisions. A test embedded in an
  implementation file edited by the fix does not qualify.
- Use full commit IDs available locally. The failing revision must be
  the prior head or its direct, single-parent child changing only test
  paths (for example, under `test/` or `tests/`). The passing revision
  must be the new review head. Between those runs, change implementation
  files but no test paths. Kantei checks common test layouts in addition
  to `test_path`. Include the same new tests on both revisions, even if
  using a separate branch.
- Kantei never executes these commands. Invalid evidence exits 2 before
  inference and does not update the log. The log keeps the matched
  test and run IDs and revisions locally, not the commands or output.
  These identifiers are not added to inference prompts.
- Older decision logs still work, but without saved revision and
  finding IDs they cannot accept evidence. Run a review to record them.
  Upgrade all writers before sharing logs. Writers older than 0.13.0
  drop the new fields, including imported proof details, on save.
  Back up the log before downgrading.

### Repository Inference Defaults

`kantei run` reads the optional `[inference]` section in `.kantei.toml` from
the reviewed head, staged index, or working-tree snapshot. If the reviewed
commit is the checked-out `HEAD` and has no config file, Kantei can use an
uncommitted `.kantei.toml` from the repository root.

| Key | CLI override |
| --- | --- |
| `backend` | `--backend` |
| `fallback_backend` | `--fallback-backend` |
| `profile` | `-p` / `--profile` |
| `model` | `--model` |
| `falsifier_model` | `--falsifier-model` |
| `auditor_model` | `--auditor-model` |
| `thinking_effort` | `--thinking-effort` |
| `service_tier` | `--service-tier` |

CLI overrides take precedence over the corresponding config keys. Omitted
settings use the built-in defaults for the effective backend and models.
Config values apply to the configured backend (OpenAI if omitted). If
`--backend` switches providers, Kantei ignores the repository's model,
effort, and tier settings. Invalid effective settings fail before inference.
Repository config cannot set the API base URL or the Claude executable.
`kantei doctor` remains a host check and checks both backends by default.

### Side-Effect Guarantees

- `plan`, `evidence` and `run` use a temporary index for snapshots.
  The resulting Git objects are unreferenced. Branches and the user's
  index stay in place. Git applies local clean filters when taking a
  working-tree snapshot.
- `evidence` builds its graphs in memory. It writes no Kagami index
  or review checkpoint.
- `kantei run` is **read-only** with respect to the user's working tree and git index (including embedded `kagami` indexing, which reads pinned git objects in memory and never creates `.kagami/` files in the target repository).
- When `--verify-repro` executes tests, it must operate inside an isolated temporary worktree and remove it on exit.
- A completed review updates the specified decision log, including
  a complete rollback with an empty diff. An incomplete review or a
  pre-inference hard stop leaves the prior round intact.

## 2. Exit Codes (Planned)

| Code | Meaning |
| --- | --- |
| `0` | Clean review, passing plan with or without warnings, or evidence. |
| `1` | `blocking`, `redesign_required` or `circuit_breaker`. |
| `2` | Blocked plan, usage error, configuration error, or invalid Git ref. |
| `3` | Infrastructure, static gate, provider or evidence analysis failure. |

## 3. JSON Output Schema (`v1.0`)

This schema and its verdict rules apply to `kantei run`.

```json
{
  "schema_version": "1.0",
  "target": {
    "repo": "/path/to/repo",
    "base_ref": "main",
    "head_ref": "HEAD",
    "base_sha": "...",
    "head_sha": "..."
  },
  "routing": {
    "backend": "openai",
    "critic_model": "gpt-6.3-astra",
    "critic_effort": "medium",
    "falsifier_model": "gpt-6.3-astra",
    "falsifier_effort": "medium",
    "auditor_model": "gpt-6.3-astra",
    "auditor_effort": "medium",
    "service_tier": "fast"
  },
  "verdict": "clean|blocking|redesign_required|circuit_breaker|incomplete",
  "static_gates": {
    "status": "passed | failed | skipped | not_configured",
    "checks": []
  },
  "diff_metrics": {
    "files_changed": 0,
    "prod_lines_added": 0,
    "prod_lines_deleted": 0,
    "prod_net_loc_delta": 0,
    "test_lines_added": 0,
    "test_lines_deleted": 0,
    "branch_delta": 0,
    "circuit_breaker_triggered": false,
    "circuit_breaker_files": [],
    "verified_finding_ids": ["F-001"],
    "round_change": {
      "prior_prod_lines_added": 100,
      "prod_net_loc_delta": 20,
      "replacement_lines": 15,
      "rewritten_files": ["src/items.rs"],
      "repeated_rewrites": [],
      "unverified_blockers": 0,
      "redesign_required": false
    }
  },
  "blocking_findings": [
    {
      "id": "F-001",
      "channel": "cross_file_contract | concurrency_lifecycle | security | local_control_flow | ci_build_or_config",
      "category": "correctness | concurrency | data_loss | security | contract_regression | performance_cliff",
      "severity": "P0 | P1",
      "file": "path/to/file",
      "lines": [10, 24],
      "summary": "Concrete defect description",
      "proof": {
        "type": "repro_test | reachability_trace | static_gate",
        "verified": true,
        "evidence": "Failing test command + output OR entry_point -> call_path -> failing_state"
      },
      "falsifier_notes": "Why the finding survived falsification"
    }
  ],
  "doc_and_wording_findings": [],
  "perf_findings": [
    {
      "id": "P-001",
      "file": "path/to/file",
      "lines": [42, 55],
      "kind": "redundant_allocation | full_pass_rescan | repeated_work_in_loop | unnecessary_clone | blocking_on_hot_path",
      "hot_path": "per-delta stream callback",
      "summary": "Concrete hot-path inefficiency description",
      "suggested_fix": "Simple, idiomatic fix without unsafe or complex caching"
    }
  ],
  "test_quality_findings": [
    {
      "id": "T-001",
      "file": "path/to/file_test.rs",
      "lines": [12, 28],
      "kind": "tautological_test | change_detector_test | redundant_test_case | slow_or_sleep_test",
      "test_name": "test_mock_returns_token",
      "summary": "Concrete explanation of why the test is tautological, brittle, redundant, or unnecessarily slow",
      "suggested_fix": "Delete the test or rewrite to assert observable behavior"
    }
  ],
  "bloat_candidates": [
    {
      "id": "B-001",
      "source": "kagami_dead | kagami_similar | subtractive_auditor",
      "file": "path/to/file",
      "lines": [40, 62],
      "kind": "redundant_validation | dead_branch | speculative_abstraction | defensive_wrapper | duplicate_helper",
      "rationale": "Why this code is unnecessary given existing invariants",
      "estimated_loc_saved": 18
    }
  ],
  "rejected_findings": [
    {
      "id": "R-001",
      "summary": "Dropped candidate finding",
      "rejection_reason": "unreachable | already_enforced_at_boundary | intentional_pr_scope | contradicts_prior_round | unverified_repro | banned_category | complexity_not_justified"
    }
  ],
  "ui_findings": [
    {
      "id": "UI-001",
      "kind": "horizontal_overflow | clipped_control | low_contrast | ... | a togi rule",
      "severity": "medium",
      "route": "route, or story id from togi",
      "viewport": "390px",
      "summary": "Concrete defect description",
      "selector": "div.row",
      "details": "seen 2x",
      "source": "web/src/list.tsx:12"
    }
  ],
  "ui_meta": {
    "status": "ran | skipped_no_ui_changes | skipped_not_configured | skipped_by_flag",
    "routes_checked": 0,
    "viewports_checked": 0,
    "togi": {
      "status": "ran | skipped_no_ui_changes | skipped_by_flag",
      "states_rendered": 120,
      "states_partial": 0,
      "states_blank": 0,
      "states_failed": 0,
      "existing_findings": 3
    }
  },
  "usage": {
    "input_tokens": 12000,
    "cached_input_tokens": 9600,
    "cache_unreported_input_tokens": 0,
    "interrupted_calls": 0,
    "output_tokens": 450,
    "total_tokens": 12450,
    "stage_calls": 1,
    "code_mode_calls": 2
  },
  "coverage": {
    "shards_total": 1,
    "shards_completed": 1,
    "prod_files_included": 0,
    "truncated_prod_files": [],
    "excluded_generated_files": [],
    "stage_diagnostics": [
      {
        "stage": "static_gates | kagami | shard_critic_0 | xbound_critic | advisory_critic | subtractive_auditor | falsifier_0 | approach",
        "status": "ok | error | skipped",
        "message": "",
        "input_tokens": 12000,
        "cached_input_tokens": 9600,
        "output_tokens": 450,
        "cache_hit_pct": 80.0
      }
    ]
  }
}
```

`ui_meta.togi` is present when `[togi]` is configured. Its optional
`base_error` says why the base could not be checked. `ui_findings` then
lists all of the head's togi findings, not only the new ones.

The `usage` totals include reported turns from interrupted calls.
`interrupted_calls` counts sidecars that started but returned no result.
`cached_input_tokens` counts known hits only. If the provider omits
cache counters, `cache_unreported_input_tokens` records the corresponding
input volume and the overall hit rate is unknown. Such stage rows omit
both cache fields. An explicit zero is a measured miss. Checkpoint reuse
is a separate diagnostic and does not consume model tokens.

For a nonempty diff with no production shards, the advisory critic
must complete or the verdict is `incomplete` (exit 3). Only that critic
reviews test hunks. A complete cached review counts. Advisory findings
remain non-blocking.

## 4. Finding & Proof Invariants

- **No proof, no block:** Any finding lacking a verified `repro_test`, a verified `static_gate` failure (deterministic executable check in an isolated `head_sha` worktree/container, which also satisfies `--verify-repro always`), or a concrete `reachability_trace` is forbidden from appearing in `blocking_findings`.
- **Non-blocking channel isolation:** `doc_and_wording_findings`, `perf_findings`, `test_quality_findings`, and `bloat_candidates` are non-blocking channels and must not flip `verdict` to `blocking`. Severe algorithmic/OOM/blocking cliffs remain in `blocking_findings` (`category: "performance_cliff"`); moderate hot-path inefficiencies go to `perf_findings` (entries whose `file` does not exist at `head_sha` or `base_sha` or whose `hot_path` is empty are dropped); tautological, change-detector, redundant, or unnecessarily slow tests go to `test_quality_findings` (entries whose `file` does not exist at `head_sha` or `base_sha`, whose `test_name` or `summary` is empty, or whose `kind` is unrecognized are dropped). Cold-path micro-optimizations and bloat-inducing hacks are prohibited.
- **Anti-ping-pong invariant:** Any candidate finding that contradicts an entry in `--decision-log` must be rejected with `contradicts_prior_round` unless the underlying requirement explicitly changed.
- **Repeated fixes:** Three rounds marked `fixed` without repros on a
  file, or unverified reports for that file in all three latest rounds,
  stop review before inference. Only this hard stop sets
  `circuit_breaker_triggered` and lists `circuit_breaker_files`.
- **Growth:** `round_change` compares the latest two rounds, not the
  first and last. For a fixed base, subtract the prior production net
  from the new net. For each production file changed between heads,
  count the smaller of added and deleted lines as replacements. Report
  rewrites in consecutive fix rounds separately. Unavailable replacement
  counts are null. Without comparable prior metrics, the net is null
  and the guard conservatively compares gross additions instead.
- **Evidence:** `verified_finding_ids` lists imported IDs, not findings
  from the current review. Both it and `round_change` are omitted when
  not applicable. Each unverified blocker counts independently.
- **Pause:** When the preceding round added at least 20 production lines,
  growth above 15% of those additions with any unverified blocker
  triggers a growth assessment. The auditor and, unless disabled,
  Approach Challenger assess simpler alternatives. A completed review
  returns `redesign_required` even if new blockers also exist. Preserve
  those findings and halt automatic fixes. Missing required coverage
  or no completed growth assessment returns `incomplete` instead.
- **Banned categories:** Style nits, formatting, speculative future-proofing, and defensive checks on trusted internal paths are rejected by schema/policy and recorded only under `rejected_findings` if emitted by the critic.

## 5. Versioning & Compatibility

- `schema_version` follows `major.minor`. Additive fields increment `minor`; breaking renames or semantic changes increment `major`.
- Consumers should ignore unknown fields and branch strictly on `verdict` and `blocking_findings`.
