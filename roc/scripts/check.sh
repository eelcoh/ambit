#!/usr/bin/env bash
# Runs `cargo ambit check` on the `roc/` workspace (fmt, clippy, unit tests, cackle, attack-surface).
set -euo pipefail

root=$(cd "$(dirname "$0")/../.." && pwd)
cargo_ambit=$(
    cd "$root"
    cargo build --locked -p cargo-ambit --message-format=json | python3 -c '
import json, sys
for line in sys.stdin:
    try:
        msg = json.loads(line)
    except json.JSONDecodeError:
        continue
    if msg.get("reason") == "compiler-artifact" and msg.get("target", {}).get("name") == "cargo-ambit":
        exe = msg.get("executable")
        if exe:
            print(exe)
'
)
if [ -z "$cargo_ambit" ] || [ ! -x "$cargo_ambit" ]; then
    echo "roc/scripts/check.sh: could not locate built cargo-ambit binary" >&2
    exit 1
fi

cd "$root/roc"
"$cargo_ambit" check
