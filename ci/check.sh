#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 mimicverse.ai
# SPDX-License-Identifier: GPL-3.0-only

set -euo pipefail
export PYTHONDONTWRITEBYTECODE=1
cd "$(dirname "$0")/.."

python3 -B ci/check_disclosure.py --repo .
for script in ci/*.sh; do
    bash -n "$script"
done
if command -v shellcheck >/dev/null 2>&1; then
    shellcheck -x -P SCRIPTDIR ci/*.sh
elif [[ ${CI:-} == true ]]; then
    echo "shellcheck is required in CI" >&2
    exit 1
fi
python3 -B -c '
import ast, pathlib
for path in sorted(pathlib.Path("ci").glob("*.py")):
    ast.parse(path.read_text(encoding="utf-8"), filename=str(path))
'
while IFS= read -r script; do
    node --check "$script"
done < <(find s2-host fixtures/s2 -name '*.mjs' -not -path '*/node_modules/*' | sort)
manifests=(Cargo.toml runtime/Cargo.toml fixtures/read-only-host/Cargo.toml)
python3 -B ci/prepare.py
if [[ ${1:-} == --fetch ]]; then
    shift
    for manifest in "${manifests[@]}"; do
        cargo fetch --manifest-path "$manifest" --locked
    done
fi
rustfmt --edition 2024 --check fixtures/sdk-consumers/{skill/src/lib.rs,client/src/*.rs,task-api-client/src/main.rs}
for manifest in "${manifests[@]}"; do
    cargo fmt --manifest-path "$manifest" --all --check
    cargo clippy --manifest-path "$manifest" --workspace --all-targets --offline --locked -- -D warnings
    cargo test --manifest-path "$manifest" --workspace --all-targets --offline --locked
done
ci/test_composition.sh "$@"
