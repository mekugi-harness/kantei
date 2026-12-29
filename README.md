# kantei

A standalone, read-only-by-default adversarial code review harness for git diffs and pull requests, built to catch real defects **without** inducing defensive code bloat.

## Why This Exists

Bare adversarial review by prompting creates a one-way additive ratchet: reviewers pay zero cost for added complexity, feel compelled to report *something*, and speculate about unreachable edge cases. Fixing those comments inflates diffs with redundant checks, wrapper helpers, and speculative fallbacks.

`kantei` counters this structurally:

- **Isolated diff review:** Runs against `base..head` in fresh read-only QuickJS Code Mode contexts, decoupled from the coding agent's conversation history.
- **Cross-language contract context via `kagami`:** Embeds [`kagami`](https://github.com/mekugi-harness/kagami) (`blast-radius`, `dead`, `similar`) in memory on pinned git refs, with optional compiler-exact SCIP overlays (`--scip`).
- **Proof-gated blocking findings:** Drops speculative findings that lack a differential failing-test reproduction or a `kagami`-corroborated reachability trace.
- **Counter-pressure against bloat:** Pairs a Scoped Critic with parallel Falsifiers, an out-of-band differential Repro Gate, a Subtractive Auditor, an optional trigger-gated Approach Challenger, a round-to-round decision log, and a heuristic-spiral circuit breaker.
- **Optional UI checks:** On UI changes, `--browser` runs the configured
  Playwright audit. With `[togi]`, `--static-gates` also builds both
  revisions and reports new layout defects using [Togi](https://github.com/mekugi-harness/togi).

## Installation

### Via Cargo (from Git)

```bash
cargo install --git https://github.com/mekugi-harness/kantei
```

### From a Local Checkout

Requires Rust (stable, edition 2024) and `bun` (>= 1.2.0):

```bash
just install        # runs `bun run build && cargo install --path .`
```

### Prebuilt Binaries

Download release tarballs and SHA256 checksums for
`x86_64-unknown-linux-gnu` and `aarch64-unknown-linux-gnu` from
[GitHub Releases](https://github.com/mekugi-harness/kantei/releases).

## Quickstart

Preview the review scope with just Kantei and Git. The plan shows which
production files fit in each shard, which patches would be truncated,
and which files fall outside blocking review. It runs offline without
credentials, project checks, or browser startup.

```bash
kantei plan --base main --head HEAD
kantei plan --staged
kantei plan --working-tree --format json
mchanges amber1..amber3 | kantei plan --patch -
```

`--staged`, `--working-tree`, and `--patch <path|->` compare against
`HEAD` by default. Only `--working-tree` includes untracked,
non-ignored files. When `--base` is omitted and a patch cannot apply
directly onto `HEAD` (for example, a mid-session `mchanges` range on top
of earlier uncommitted edits), Kantei reverse-applies the patch onto an
ephemeral working-tree snapshot to recover its exact base. To review
the same changes, pass the same target options to `kantei run`.

Use `kantei evidence` to find newly unused code, see which callers a
change affects, and spot broken documentation links before review.
It runs the embedded Kagami analysis offline with just Kantei and Git.

```bash
kantei evidence --staged
kantei evidence --base main --head HEAD --format json
```

The Markdown report includes source locations and former callers of
orphaned helpers. Similar functions appear when an edit touches a
matching pair, even if both functions already existed. Check the
[evidence limits](docs/CONTRACT-cli-and-output.md#offline-evidence)
before interpreting an empty list.

A full review also requires Bun 1.2.0 or later and credentials for OpenAI
(`codex login` or `OPENAI_API_KEY`) or Claude (`claude auth login` or
`ANTHROPIC_API_KEY` with the `claude` CLI on `PATH`).

```bash
# Check host prerequisites and backend readiness (passes when at least one backend is ready)
kantei doctor

# Run against the default base..HEAD range with the configured backend
kantei run --format markdown

# Target an explicit range or overlay SCIP indices
kantei run --base origin/main --head HEAD --format json
kantei run --scip index.scip --format markdown
```

By default, Kantei checks source citations instead of running tests.
A repository's `.kantei.toml` alone does not start builds or previews.
To reproduce the previous behavior, combine these independent options:

- `--verify-repro auto` lets Kantei run targeted reproduction tests.
- `--static-gates` runs configured checks and applicable Togi builds.
- `--browser` starts the configured preview and Playwright on UI changes.

To review a new feature in the latest commit, put its intended outcome
at the start of a file such as `handoff.md`. For example, “The next shift
needs all unfinished tickets.” Kantei can then check whether the new
export drops active tickets even if no existing behavior changed:

```bash
kantei run --base HEAD^ --head HEAD --pr-context handoff.md --format markdown
```

### Follow-up reviews

Reuse one decision log per change, keeping the base fixed. Store the log
and [single-test CI results](docs/CONTRACT-cli-and-output.md#external-regression-evidence)
outside the repository so they cannot enter a working-tree review.
Kantei checks that the named test failed before the fix and passed
afterward on the expected revisions, without changing the test file.
It never executes the commands in the results or assumes a fix is correct.

```bash
# First review
state=$(mktemp -d)
base=$(git rev-parse origin/main)
kantei run --base "$base" --decision-log "$state/decisions.json"

# After the fix, save the paired CI results in $state/verification.json
kantei run --base "$base" --decision-log "$state/decisions.json" \
  --evidence "$state/verification.json" --verify-repro never
```

If a fix expands production code by more than 15% of the previous
round's additions (at least 20 lines) without a repro for each blocker,
Kantei still reviews it. On `redesign_required`, read the findings and
stop automatic fixes. Reassess the root cause and simpler alternatives.
Repeated reports on the same file without repros for three consecutive
rounds still stop the next review before inference (`circuit_breaker`).

### Exit Codes

| Code | Meaning |
| --- | --- |
| `0` | Clean review, successful plan or evidence, or passing host checks |
| `1` | `blocking`, `redesign_required`, `circuit_breaker` or failed doctor |
| `2` | Configuration or preflight error |
| `3` | `incomplete` verdict or runtime/infra error (fail-closed) |

`kantei plan` prints the [coverage plan](docs/CONTRACT-cli-and-output.md#offline-review-plan)
even when the diff is too large for review and the command exits with
code `2`. A warning alone leaves the exit code at `0`.

Evidence is advisory. Candidates still return `0`. If analysis fails,
the command prints the reason and any usable evidence, then exits with
code `3`. In JSON, check `diagnostic.status` before using the results.

For a diff that exceeds shard capacity, preflight reports the deleted and
non-deleted file counts for the full range. Review smaller ranges using
`--base <ref> --head <ref>`, or scope shard coverage with narrow
`[diff].exclude_globs` in the reviewed head's `.kantei.toml`.
Deleted production files still count toward shard capacity.
`--allow-oversized-diff` bypasses the guard, but overflow leaves review
coverage incomplete.

## Configuration (`.kantei.toml`)

Place an optional `.kantei.toml` at the repository root to set inference
defaults, tune diff sharding, or configure static gates, `kagami`, and UI checks.

For example, add this section to use Claude for plain `kantei run` commands:

```toml
[inference]
backend = "claude"
fallback_backend = "openai"
model = "opus"
thinking_effort = "high"
service_tier = "default"
```

All fields are optional. Without an override, the Falsifier and Auditor use
the primary model. Set `falsifier_model` or `auditor_model` to change them.
Set `fallback_backend` (or `--fallback-backend`) to automatically retry on an
alternate provider with its default model/effort/tier if the primary backend
returns a `429` rate/usage-limit error before any shard completes.
CLI flags override config values. If `--backend` switches providers, Kantei
uses the new backend's defaults for any model settings not passed on the CLI.
Without a configured backend, Kantei defaults to OpenAI. Pass `-p <name>` / `--profile <name>` (or set `[inference].profile`) to
select a harness profile: `${CODEX_HOME:-~/.codex}/<name>.config.toml` on
OpenAI (including custom `[model_providers.<provider>]` `base_url`,
`experimental_bearer_token`, `auth` command, `env_key`, `model`, and
`model_reasoning_effort`) or `${CLAUDE_CONFIG_DIR:-~/.claude}/<name>.settings.json`
on Claude (`env` credentials, `ANTHROPIC_BASE_URL`, `ANTHROPIC_MODEL`,
`model`, and `effortLevel`). When no profile or model is set by CLI or
`.kantei.toml`, Kantei reads `.model` from
`${CODEX_HOME:-~/.codex}/config.toml` (OpenAI) or
`${CLAUDE_CONFIG_DIR:-~/.claude}/settings.json` (Claude), falling back to
`gpt-6.3-astra` (`medium` effort) on OpenAI or `opus` (`high` effort) on Claude.

See the [CLI contract](docs/CONTRACT-cli-and-output.md#repository-inference-defaults)
for config lookup rules. Other optional sections include the following.

```toml
[diff]
exclude_globs = ["**/generated/**"]
max_shard_bytes = 65536
max_truncated_prod_files = 4

[kagami]
scip_files = ["index.scip"]
min_confidence = "resolved"
cross_lang_similar = false
min_similarity = 0.85

[budgets]
max_critic_steps = 24
max_xbound_steps = 36
timeout_secs = 420
static_gates_timeout_secs = 300 # defaults to min(300, timeout_secs), or --timeout-secs when explicitly passed

[[static_gates.checks]]
name = "unit-tests"
command = "cargo test"
paths = ["src/**"]
timeout_secs = 120
blocking = true

[ui]
command = "bun run dev"
ready_url = "http://127.0.0.1:5173"
ready_timeout_secs = 30
routes = ["/"]

[togi] # needs togi on PATH
dir = "web" # defaults to the repository root
command = "bun install --frozen-lockfile && bunx storybook build -o storybook-static"
build = "storybook-static"
source = "src"
```

## Limits & Side Effects

- **Git snapshots leave the checkout and index unchanged.** With
  `--staged` or `--working-tree`, `plan`, `evidence`, and `run` create
  unreferenced Git objects using a temporary index. Git applies its
  usual clean filters when staging working files.
- **Isolated repro, UI & static-gate execution:** Local runs use locked
  worktree paths under `./.worktrees/` when gitignored, otherwise under
  `$XDG_CACHE_HOME/kantei/worktrees/`. Kantei removes each checkout and
  its Git registration before unlocking the path. External caches and
  symlink targets survive; files inside the checkout do not.
  Local Rust repros use a Cargo target directory per locked slot in
  `$XDG_CACHE_HOME/kantei/repro-targets/` (default `~/.cache/kantei/`
  plus `repro-targets/`). Head and base never share a slot. Remove these
  build artifacts when no reviews are running to reclaim disk space.
  In CI (`--sandbox auto` with `CI=true/1`, or `--sandbox container`),
  repro verification and static gates run in ephemeral `--network none`
  Docker containers. UI audits and `[togi]` builds always run on the host. Passing static
  gates are cached per `head_sha` and `PATH` for 30 minutes unless you use
  `--no-cache`. The `--timeout-secs` review budget starts after Stage 0,
  sharding and Kagami analysis. Preflight adds to total elapsed time.
  Blocking critics get the first available inference slots. Falsifiers
  and repro attempts share the remaining review time.
- **Not a style linter or auto-merger:** Formatting, lint rules, and merge decisions stay outside the LLM review stages.

## Development Workflow

Use stable Rust (edition 2024) and the Bun version in
[`.bun-version`](.bun-version). CI compares the embedded bundles byte for
byte, and Bun upgrades can change the output. After editing the runtime or
updating the pin, run `bun run build` and commit any changes in `src/dist/`.

With [`just`](https://github.com/casey/just) installed, run the checks locally.

```bash
bun install --frozen-lockfile
just check          # bun run check, bun test, cargo clippy -D warnings, cargo test
just build          # bundle embedded runtime and build release binary
just install        # build and install kantei via cargo
```

See [CONTRIBUTING.md](CONTRIBUTING.md) for contribution guidelines.

## Documentation

- [SPEC-0001: Product & Architecture](docs/SPEC-0001-product-and-architecture.md) — Intent, scope, `kagami` boundary, non-goals, pipeline stages, and calibration strategy.
- [SPEC-0002: Approach Challenger Pipeline](docs/SPEC-0002-approach-challenger.md) — Trigger-gated architectural design review stage with Steelman Falsifier.
- [SPEC-0003: `kantei doctor` & Browser UI/UX Phase](docs/SPEC-0003-doctor-and-browser-ui.md) — Host prerequisite diagnostics, `.kantei.toml` `[ui]` config, Stage-0 preflight, and Playwright DOM/UX checks.
- [CONTRACT: CLI & Output Schema](docs/CONTRACT-cli-and-output.md) — CLI surface, JSON verdict schema, proof invariants, and exit codes.
- [ADR-0001: Critic/Falsifier Model Routing & Independence](docs/ADR-0001-critic-falsifier-routing.md) — Cross-family routing, context asymmetry, channel proof tax, runaway guards, and decision-log schema.
- [ADR-0002: Repro Sandboxing & Polyglot Test Discovery](docs/ADR-0002-repro-sandboxing-and-execution.md) — Two-tier `./.worktrees` vs. Docker isolation, polyglot targeted test runners, and differential proof verification.
- [ADR-0003: Rust Core + TypeScript Inference Sidecar with Read-Only Code Mode](docs/ADR-0003-runtime-split-and-code-mode.md) — Rust/TS split, read-only Code Mode single-tool interface, and OAuth credential reuse.
- [BENCHMARK: Golden Calibration Suite (v0.1)](docs/BENCHMARK-golden-suite.md) — 15-PR `mekugi` benchmark manifest (`investigation/golden-suite-v0.1.json`) and scoring formulas.
- [INVESTIGATION: Mekugi Devin Findings Audit](docs/INVESTIGATION-mekugi-devin-findings.md) — Empirical classification of 616 Devin PR findings across 52 PRs in `mekugi`.
- [INVESTIGATION: Open Questions](docs/INVESTIGATION-open-questions.md) — Historical design questions tracked ahead of initial implementation.

## License

Licensed under the [MIT License](LICENSE).
