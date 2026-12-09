#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 mimicverse.ai
# SPDX-License-Identifier: GPL-3.0-only

set -euo pipefail
cd "$(dirname "$0")/.."

if [[ $# != 0 && ( $# != 1 || $1 != --allow-dirty ) ]]; then
    echo "Usage: ci/package_sdks.sh [--allow-dirty]" >&2
    exit 2
fi
if [[ $# == 0 && -n $(git status --porcelain) ]]; then
    echo "Package the public SDKs from a clean checkout" >&2
    exit 1
fi

exec cargo package --offline --locked -p onboard-task-api -p onboard-skill-execution-sdk "$@"
