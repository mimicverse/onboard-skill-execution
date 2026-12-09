#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 mimicverse.ai
# SPDX-License-Identifier: GPL-3.0-only

set -euo pipefail
export PYTHONDONTWRITEBYTECODE=1
cd "$(dirname "$0")/.."

if [[ $# -ne 2 ]]; then
    echo "Usage: ci/s2_host.sh <harness-checkout> <artifact-directory>" >&2
    exit 2
fi
umask 022
source_checkout=$1
artifact_directory=$2
npm ci --prefix s2-host --ignore-scripts --no-audit --no-fund
npm run build --prefix s2-host -- "$source_checkout" "$artifact_directory"
S2_HOST_ARTIFACT="$artifact_directory" npm test --prefix s2-host

archive="${artifact_directory%/}.tar.gz"
temporary=$(mktemp "$archive.XXXXXX")
trap 'rm -f -- "$temporary"' EXIT
version=$(node -p 'require("./s2-host/package.json").version')
tar --sort=name --mtime=@0 --owner=0 --group=0 --numeric-owner --mode=go-w \
    --transform="s|^\\./\\(.\\)|onboard-s2-host-$version/\\1|" \
    -C "$artifact_directory" -cf - . | gzip -n > "$temporary"
chmod 0644 "$temporary"
mv -f -- "$temporary" "$archive"
