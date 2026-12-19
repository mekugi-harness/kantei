# CONTRACT: CLI & Output Schema

> **Status:** Planned (draft contract; subject to change before v0.1 implementation).

## 1. Planned CLI Surface

```text
kantei run [options]
kantei plan [options]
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

### Core Options (Planned)
- `--repo <path>`: Path to the target git repository (default: current working directory).
- `--base <ref>`: Base git ref for comparison (default: repository default branch).
- `--head <ref>`: Head git ref for comparison (default: `HEAD`).
- `--pr-context <path>`: Optional JSON/Markdown file describing PR intent, intentional removals, and stacked-PR boundaries for the Falsifier.
- `--decision-log <path>`: Optional path to persist and read prior-round accepted trade-offs and resolved/dismissed findings (prevents multi-push self-contradiction).
- `--format <json|markdown>`: Output format (default: `json`).
- `--verify-repro <auto|always|never>`: Controls isolated worktree execution of reproduction tests (default: `auto`).
- `--no-static-gates`: Skip repository static checks (useful when CI already ran them).
- `--backend <openai|claude>`: Inference backend SDK to run all stages on (default: `openai`).
- `--model <model>`: Reviewer model for Critic and default for other stages (default: `gpt-6.1-terra` on `openai`, `opus` on `claude`).
- `--falsifier-model <model>`: Optional override model for the Falsifier stage (defaults to the primary model).
- `--auditor-model <model>`: Optional override model for the Subtractive Auditor stage (defaults to the primary model).
- `--thinking-effort <effort>`: Reasoning effort level, validated per backend.
  - On `openai`: defaults to `xhigh` on Terra / `gpt-5.2+` / `gpt-6*` (`medium` otherwise); allowed: `none`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max`.
  - On `claude`: defaults to `high`; allowed: `low`, `medium`, `high`, `xhigh`, `max`.
- `--service-tier <fast|default|flex>`: Provider service tier.
  - On `openai`: defaults to `fast` (mapped to OpenAI `priority`), supports `fast`, `default`, and `flex`.
  - On `claude`: defaults to `default`; explicit `fast` enables SDK `fastMode`; `flex` fails fast with exit code `2`.
- `--base-url <url>`: Override the LLM API base URL (OpenAI/Codex base URL on `openai`, or `ANTHROPIC_BASE_URL` on `claude`).
- `--claude-bin <path>`: Explicit path to the `claude` CLI executable when using the Claude backend (overrides `CLAUDE_CODE_EXECUTABLE` and `PATH`).
- `--scip <path>`: Repeatable path to a SCIP index file (`.scip` or `.scip.json`) overlaid onto the shared in-memory `kagami` `CodeGraph` (also configurable via `.kantei.toml` `[kagami].scip_files`, alongside `min_confidence`, `cross_lang_similar`, and `min_similarity`).
- `--max-rounds <1|2>`: Maximum review/fix iterations when paired with an external fixer (default: `1`).

### Repository Inference Defaults

`kantei run` reads the optional `[inference]` section in `.kantei.toml` from
the reviewed head, staged index, or working-tree snapshot. If the reviewed
commit is the checked-out `HEAD` and has no config file, Kantei can use an
uncommitted `.kantei.toml` from the repository root.

| Key | CLI override |
| --- | --- |
| `backend` | `--backend` |
| `fallback_backend` | `--fallback-backend` |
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

- `plan` and `run` use a temporary index for snapshots. The resulting
  Git objects are unreferenced. Neither command moves branches or stages
  files in the user's index.
- `kantei run` is **read-only** with respect to the user's working tree and git index (including embedded `kagami` indexing, which reads pinned git objects in memory and never creates `.kagami/` files in the target repository).
- When `--verify-repro` executes tests, it must operate inside an isolated temporary worktree and remove it on exit.
- When `--decision-log` is provided, only that explicit state file is updated.

## 2. Exit Codes (Planned)

| Code | Meaning |
| --- | --- |
| `0` | Clean review, passing plan, or plan with a warning. |
| `1` | Blocking verdict: one or more proof-backed blocking findings detected. |
| `2` | Blocked plan, usage error, configuration error, or invalid Git ref. |
| `3` | Infrastructure, static gate, or provider execution failure (verdict incomplete). |

## 3. JSON Output Schema (`v0.9`)

```json
{
  "schema_version": "0.9",
  "target": {
    "repo": "/path/to/repo",
    "base_ref": "main",
    "head_ref": "HEAD",
    "base_sha": "...",
    "head_sha": "..."
  },
  "routing": {
    "backend": "openai",
    "critic_model": "gpt-6.1-terra",
    "critic_effort": "xhigh",
    "falsifier_model": "gpt-6.1-terra",
    "falsifier_effort": "xhigh",
    "auditor_model": "gpt-6.1-terra",
    "auditor_effort": "xhigh",
    "service_tier": "fast"
  },
  "verdict": "clean | blocking | circuit_breaker | incomplete",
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
    "circuit_breaker_files": []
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

## 4. Finding & Proof Invariants

- **No proof, no block:** Any finding lacking a verified `repro_test`, a verified `static_gate` failure (deterministic executable check in an isolated `head_sha` worktree/container, which also satisfies `--verify-repro always`), or a concrete `reachability_trace` is forbidden from appearing in `blocking_findings`.
- **Non-blocking channel isolation:** `doc_and_wording_findings`, `perf_findings`, `test_quality_findings`, and `bloat_candidates` are non-blocking channels and must not flip `verdict` to `blocking`. Severe algorithmic/OOM/blocking cliffs remain in `blocking_findings` (`category: "performance_cliff"`); moderate hot-path inefficiencies go to `perf_findings` (entries whose `file` does not exist at `head_sha` or `base_sha` or whose `hot_path` is empty are dropped); tautological, change-detector, redundant, or unnecessarily slow tests go to `test_quality_findings` (entries whose `file` does not exist at `head_sha` or `base_sha`, whose `test_name` or `summary` is empty, or whose `kind` is unrecognized are dropped). Cold-path micro-optimizations and bloat-inducing hacks are prohibited.
- **Anti-ping-pong invariant:** Any candidate finding that contradicts an entry in `--decision-log` must be rejected with `contradicts_prior_round` unless the underlying requirement explicitly changed.
- **Circuit-breaker invariant:** When a file triggers the spiral guardrail (e.g., $\ge 3$ edge-case fix rounds or $>15\%$ production LoC inflation during review fixes without repro tests), `verdict` reports `circuit_breaker` and lists affected files in `diff_metrics.circuit_breaker_files`.
- **Banned categories:** Style nits, formatting, speculative future-proofing, and defensive checks on trusted internal paths are rejected by schema/policy and recorded only under `rejected_findings` if emitted by the critic.

## 5. Versioning & Compatibility

- `schema_version` follows `major.minor`. Additive fields increment `minor`; breaking renames or semantic changes increment `major`.
- Consumers should ignore unknown fields and branch strictly on `verdict` and `blocking_findings`.
