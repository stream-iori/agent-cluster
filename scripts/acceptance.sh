#!/bin/sh
set -eu
cd "$(dirname "$0")/.."

case "${1:-}" in
  ""|--live) ;;
  *) printf '%s\n' 'Usage: scripts/acceptance.sh [--live]' >&2; exit 2 ;;
esac

cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked --all-targets

if [ "${1:-}" = "--live" ]; then
  build_dir="$PWD/target/acceptance"
  cargo build --locked --target-dir "$build_dir" --bins --examples
  AGENT_CLUSTER_RSI="$build_dir/debug/examples/cli_rsi" \
    cargo test --locked --target-dir "$build_dir" --test acceptance -- --ignored --nocapture
fi
