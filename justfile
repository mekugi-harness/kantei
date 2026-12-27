set shell := ["bash", "-euo", "pipefail", "-c"]

check:
    bun run check
    bun test
    cargo fmt --all --check
    cargo clippy --all-targets -- -D warnings
    cargo test

build:
    bun run build
    cargo build --release

install:
    bun run build
    cargo install --path .
