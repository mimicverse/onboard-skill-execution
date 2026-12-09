// SPDX-FileCopyrightText: 2026 mimicverse.ai
// SPDX-License-Identifier: GPL-3.0-only

import { execFile } from 'node:child_process'
import { createHash } from 'node:crypto'
import { once } from 'node:events'
import { readFile, realpath } from 'node:fs/promises'
import { createServer } from 'node:net'
import { uptime } from 'node:os'
import { dirname, isAbsolute, relative, resolve } from 'node:path'
import { pathToFileURL } from 'node:url'
import { promisify } from 'node:util'
import { z } from 'zod'
import { attachS2Service, bridgeFrameBytes, createS2Host, resolveMessagesOptions } from './host.mjs'

export { attachS2Service, createS2Host }

const text = z.string().min(1)
const pathText = text.refine(path => !path.includes('\0'))
const absolutePath = pathText.refine(isAbsolute)
const positive = z.int().positive()
const profile = z.strictObject({
  schema_version: z.literal(1),
  socket_path: absolutePath.refine(path => path !== '/' && resolve(path) === path),
  release_digest: z.string().regex(/^[0-9a-f]{64}$/),
  messages_endpoint: z.url(),
  model: text,
  provider_user_id: text,
  credential_file: absolutePath,
  max_tokens: positive,
  context_window: positive,
  idle_timeout_ms: positive,
  max_attempts: positive,
  max_requests: positive,
  max_tool_calls: positive,
  frame_bytes: bridgeFrameBytes,
  authority_module: pathText,
  authority_settings: z.json(),
})
const authoritySchema = z.strictObject({
  authorize: z.function(),
  recall: z.function(),
  close: z.function().optional(),
})
const notify = promisify(execFile)

async function managed(args) {
  const [action, option, path] = args
  if (args.length !== 3 || !['serve', 'check-config'].includes(action) || option !== '--config') {
    throw new Error('Usage: onboard-s2-host {serve|check-config} --config PATH')
  }
  const bytes = await readFile(path)
  const config = profile.parse(JSON.parse(bytes))
  const authorityPath = resolve(config.authority_module)
  const expected = isAbsolute(config.authority_module)
    ? authorityPath : relative(process.cwd(), authorityPath)
  if (expected !== config.authority_module || expected === '..' || expected.startsWith('../')) {
    throw new Error('The S2 authority module must use its canonical path')
  }
  const hostSettings = {
    releaseDigest: config.release_digest,
    messagesEndpoint: config.messages_endpoint,
    model: config.model,
    providerUserId: config.provider_user_id,
    maxTokens: config.max_tokens,
    contextWindow: config.context_window,
    idleTimeoutMs: config.idle_timeout_ms,
    maxAttempts: config.max_attempts,
    maxRequests: config.max_requests,
    maxToolCalls: config.max_tool_calls,
  }
  if (action === 'check-config') {
    resolveMessagesOptions(hostSettings)
    const { socket_path, frame_bytes, release_digest } = config
    console.log(JSON.stringify({
      config_sha256: createHash('sha256').update(bytes).digest('hex'),
      s2_bridge_offer: { socket_path, frame_bytes, release_digest },
    }))
    return
  }
  await serveManaged(config, authorityPath, hostSettings)
}

function authoritySubject(attempt) {
  const { id, taskId, taskRevision, principal, releaseDigest, object, capability, observations, memories } = attempt
  return { id, taskId, taskRevision, principal, releaseDigest, object, capability, observations, memories }
}

function disclosureScope({ attempt, stage, destination, purpose, recipient, deliveredMemories, payload }) {
  const scope = { attempt: authoritySubject(attempt), stage, destination, purpose, recipient, deliveredMemories }
  if (stage === 'tool-dispatch' || stage === 'tool-return') {
    scope.tool = { name: payload.name, reference: payload.reference }
  }
  return scope
}

async function serveManaged(config, authorityPath, hostSettings) {
  const directory = process.env.RUNTIME_DIRECTORY
  if (!directory || !process.env.NOTIFY_SOCKET || directory !== await realpath(directory)
      || dirname(config.socket_path) !== directory) {
    throw new Error('The S2 socket must be directly inside its systemd RuntimeDirectory')
  }
  const epoch = (await readFile('/proc/sys/kernel/random/boot_id', 'utf8')).trim()
  if (!epoch) throw new Error('The Linux boot clock identity is unavailable')
  async function credential(_endpoint, signal) {
    return text.parse((await readFile(config.credential_file, { encoding: 'utf8', signal })).trim())
  }
  const host = createS2Host({
    ...hostSettings,
    now(clockEpoch) {
      if (clockEpoch !== epoch) throw new Error('The attempt belongs to a different Linux boot')
      // Round up the centisecond Linux uptime reading to close the deadline conservatively.
      return Math.round(uptime() * 100) * 10 + 10
    },
    credential,
  })
  await credential()
  if (authorityPath !== await realpath(authorityPath)) {
    throw new Error('The S2 authority module must use its canonical path')
  }
  const adapter = await import(pathToFileURL(authorityPath))
  if (typeof adapter.createAuthority !== 'function') {
    throw new Error('The S2 authority module must export createAuthority')
  }
  const authority = authoritySchema.parse(await adapter.createAuthority(config.authority_settings))
  const server = createServer()
  const detach = attachS2Service(server, host, {
    authorize: (check, signal) => authority.authorize(disclosureScope(check), signal),
    recall: (attempt, call, signal) => authority.recall(authoritySubject(attempt), { reference: call.reference }, signal),
    frameBytes: config.frame_bytes,
  })
  const stopped = Promise.withResolvers()
  const stop = () => stopped.resolve()
  const failed = error => stopped.resolve(error)
  process.once('SIGTERM', stop)
  server.on('error', failed)
  try {
    const listening = once(server, 'listening')
    server.listen(config.socket_path)
    await listening
    await notify('systemd-notify', ['--ready', '--status=S2 Host is ready'])
    const error = await stopped.promise
    if (error) throw error
  } finally {
    process.off('SIGTERM', stop)
    const closed = server.listening && new Promise(resolve => server.close(resolve))
    await detach()
    await closed
    await authority.close?.()
  }
}

if (import.meta.main) {
  try {
    await managed(process.argv.slice(2))
  } catch (error) {
    console.error(`S2 Host failed: ${error.message}`)
    process.exitCode = 1
  }
}
