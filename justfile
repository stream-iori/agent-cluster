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

test-unit:
    cargo test --locked --bin agent-cluster --examples -- --skip integration_tests::

test-integration:
    cargo test --locked --bin agent-cluster integration_tests::
    cargo test --locked --test cli

test-e2e:
    scripts/acceptance.sh --e2e

verify:
    scripts/acceptance.sh

verify-live:
    scripts/acceptance.sh --live
