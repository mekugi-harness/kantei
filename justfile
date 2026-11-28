set shell := ["bash", "-euo", "pipefail", "-c"]

check:
    npm run check
    npm test
    cargo clippy --all-targets -- -D warnings
    cargo test

build:
    npm run build
    cargo build --release

install:
    npm run build
    cargo install --path .
