// SPDX-FileCopyrightText: 2026 mimicverse.ai
// SPDX-License-Identifier: GPL-3.0-only

import { renameSync, writeFileSync } from 'node:fs'

export function publishEndpoint(path, endpoint) {
  const pending = `${path}.pending`
  writeFileSync(pending, endpoint)
  renameSync(pending, path)
}
