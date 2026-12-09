# SPDX-FileCopyrightText: 2026 mimicverse.ai
# SPDX-License-Identifier: GPL-3.0-only
# shellcheck shell=bash

build_release() {
    local cache
    cache=$(realpath "${CARGO_HOME:-$HOME/.cargo}")
    CARGO_ENCODED_RUSTFLAGS=$(printf '%s\x1f%s' \
        "--remap-path-prefix=$(pwd -P)=/skill-execution" "--remap-path-prefix=$cache=/cargo") \
        cargo build --offline --locked --release "$@"
}
