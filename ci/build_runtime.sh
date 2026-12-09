#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 mimicverse.ai
# SPDX-License-Identifier: GPL-3.0-only

set -euo pipefail
export PYTHONDONTWRITEBYTECODE=1
cd "$(dirname "$0")/.."

# shellcheck source=runtime_build_env.sh
source ci/runtime_build_env.sh
python3 -B ci/prepare.py
build_release --manifest-path runtime/Cargo.toml --bin onboard-skill-execution-runtime "$@"
