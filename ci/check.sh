#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 mimicverse.ai
# SPDX-License-Identifier: GPL-3.0-only

set -euo pipefail
cd "$(dirname "$0")/.."

python3 -B ci/check_disclosure.py --repo .
manifests=(Cargo.toml runtime/Cargo.toml fixtures/read-only-host/Cargo.toml)
python3 -B ci/prepare.py
if [[ ${1:-} == --fetch ]]; then
    shift
    for manifest in "${manifests[@]}"; do
        cargo fetch --manifest-path "$manifest" --locked
    done
fi
rustfmt --edition 2024 --check fixtures/sdk-consumers/{skill/src/lib.rs,client/src/main.rs,task-api-client/src/main.rs}
for manifest in "${manifests[@]}"; do
    cargo fmt --manifest-path "$manifest" --all --check
    cargo clippy --manifest-path "$manifest" --workspace --all-targets --offline --locked -- -D warnings
    cargo test --manifest-path "$manifest" --workspace --all-targets --offline --locked
done
ci/test_composition.sh "$@"
