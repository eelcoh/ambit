#!/usr/bin/env bash
# Public guest shutdown regression, including real serial stdin and QEMU exit status.
set -euo pipefail
cd "$(dirname "$0")/../.."
root=$PWD
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$root/roc/target}"
case "$CARGO_TARGET_DIR" in /*) ;; *) CARGO_TARGET_DIR="$root/$CARGO_TARGET_DIR" ;; esac
manifest=roc/tests/microvm-shutdown/Cargo.toml
case "${1:-native}" in
    native)
        cargo fmt --manifest-path "$manifest" --check
        cargo clippy --locked --manifest-path "$manifest" --all-targets -- -D warnings
        cargo build --locked --manifest-path "$manifest"
        python3 roc/scripts/microvm-shutdown.py "$CARGO_TARGET_DIR/debug/punk-runtime-microvm-shutdown-fixture"
        ;;
    hermit)
        cargo build --locked --release --target x86_64-unknown-hermit --manifest-path "$manifest"
        loader=${HERMIT_LOADER:-$CARGO_TARGET_DIR/hermit-loader-x86_64-v0.5.6}
        if [ ! -f "$loader" ]; then
            mkdir -p "$(dirname "$loader")"
            curl -sSfL -o "$loader" https://github.com/hermit-os/loader/releases/download/v0.5.6/hermit-loader-x86_64
        fi
        python3 roc/scripts/microvm-shutdown.py \
            "$CARGO_TARGET_DIR/x86_64-unknown-hermit/release/punk-runtime-microvm-shutdown-fixture" --loader "$loader"
        ;;
    *) echo "usage: $0 [native|hermit]" >&2; exit 2 ;;
esac
