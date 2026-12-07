#!/bin/sh
set -eu
cd "$(dirname "$0")/.."

case "${1:-}" in
  ""|--live|--e2e) ;;
  *) printf '%s\n' 'Usage: scripts/acceptance.sh [--live|--e2e]' >&2; exit 2 ;;
esac

if [ "${1:-}" != "--e2e" ]; then
  cargo fmt --all -- --check
  cargo clippy --locked --all-targets -- -D warnings
  cargo test --locked --all-targets
fi

if [ "${1:-}" = "--live" ] || [ "${1:-}" = "--e2e" ]; then
  cargo build --locked --bins --examples
  cargo test --locked --test acceptance -- --ignored --nocapture
fi
