#!/usr/bin/env bash
# Compiles and runs the plain `.roc` ABI roundtrip test suite against a pinned released compiler.
set -euo pipefail

root=$(cd "$(dirname "$0")/../.." && pwd)
manifest="$root/roc/tests/abi-roundtrip/Cargo.toml"

PUNK_VERSION="v0.1.8"
case "$(uname -s):$(uname -m)" in
    Linux:x86_64)
        target_triple="linux-x86_64"
        expected_sha256="147453d7b2e33217df1161733f0a82afb43ce72b181ee0f74c038c262bf60028"
        ;;
    Linux:aarch64 | Linux:arm64)
        target_triple="linux-aarch64"
        expected_sha256="2bf1e80c7ba8211dcfa7cacdfd3e1d9c645997aa3a5ac35a28c5cd7e710bd567"
        ;;
    Darwin:arm64 | Darwin:aarch64)
        target_triple="macos-aarch64"
        expected_sha256="711177e4cd961cf9639e14e904ad5628c32edc625409f795abb68a3b714d0608"
        ;;
    *)
        echo "roc/scripts/abi-test.sh: unsupported platform $(uname -s)/$(uname -m)" >&2
        exit 1
        ;;
esac

if [ -z "${ROC_COMPILER:-}" ]; then
    cache_dir="${AMBIT_ROC_CACHE_DIR:-${RUNNER_TEMP:-$root/roc/target/compiler}}"
    pkg_name="punk-$PUNK_VERSION-$target_triple"
    compiler="$cache_dir/$pkg_name/bin/punk"
    if [ ! -x "$compiler" ]; then
        mkdir -p "$cache_dir"
        archive="$cache_dir/$pkg_name.tar.gz"
        url="https://github.com/eelcoh/punk/releases/download/$PUNK_VERSION/$pkg_name.tar.gz"
        echo "Downloading pinned compiler $pkg_name..."
        curl -fsSL -o "$archive" "$url"
        if command -v sha256sum >/dev/null 2>&1; then
            actual_sha256=$(sha256sum "$archive" | awk '{print $1}')
        else
            actual_sha256=$(shasum -a 256 "$archive" | awk '{print $1}')
        fi
        if [ "$actual_sha256" != "$expected_sha256" ]; then
            rm -f "$archive"
            echo "roc/scripts/abi-test.sh: SHA-256 mismatch for $pkg_name.tar.gz" >&2
            echo "  expected: $expected_sha256" >&2
            echo "  actual:   $actual_sha256" >&2
            exit 1
        fi
        tar -C "$cache_dir" -xzf "$archive"
        rm -f "$archive"
    fi
    ROC_COMPILER="$compiler"
fi

export ROC_COMPILER

cargo fmt --manifest-path "$manifest" --check
cargo clippy --manifest-path "$manifest" --all-targets --locked -- -D warnings
cargo test --manifest-path "$manifest" --locked
