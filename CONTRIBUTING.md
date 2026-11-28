# Contributing to kantei

## Development Checks

Run before opening a pull request:

```bash
just check
```

## Pull Request Hygiene

- Keep changes scoped to the PR's stated intent.
- Prefer direct merge commits (not squash) per repository workflow.
- Ensure all Rust (`cargo clippy --all-targets -- -D warnings`, `cargo test`) and runtime (`npm test`, `npm run check`) checks pass.
