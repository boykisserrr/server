#!/usr/bin/env bash
# Build and run RecFlare Rust. Extra arguments are passed to the server binary.
set -euo pipefail
cd "$(dirname "$0")"
if [ ! -f Cargo.toml ]; then
    echo "Cargo.toml not found" >&2
    exit 1
fi
if [ "${1:-}" = "--release" ]; then
    shift
    exec cargo run --release --bin recflare-server -- "$@"
fi
exec cargo run --bin recflare-server -- "$@"
