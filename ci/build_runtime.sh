#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 mimicverse.ai
# SPDX-License-Identifier: GPL-3.0-only

set -euo pipefail
cd "$(dirname "$0")/.."

source ci/runtime_build_env.sh
python3 -B ci/prepare.py
build_release --manifest-path runtime/Cargo.toml --bin onboard-skill-execution-runtime "$@"
