default:
    @just --list

build:
    cargo build --locked --bins --examples

check:
    cargo check --locked --all-targets

fmt:
    cargo fmt --all

lint:
    cargo clippy --locked --all-targets -- -D warnings

test:
    cargo test --locked --all-targets

verify:
    scripts/acceptance.sh

verify-live:
    scripts/acceptance.sh --live
