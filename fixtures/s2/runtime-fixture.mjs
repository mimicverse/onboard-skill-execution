// SPDX-FileCopyrightText: 2026 mimicverse.ai
// SPDX-License-Identifier: GPL-3.0-only

import assert from 'node:assert/strict'
import { createHash } from 'node:crypto'
import { readFileSync, writeFileSync } from 'node:fs'
import { publishEndpoint } from './endpoint.mjs'
import { createServer as createHttpServer } from 'node:http'
import { createServer as createLocalServer } from 'node:net'
import { join } from 'node:path'
import { pathToFileURL } from 'node:url'

const [artifact, root, mode, authorityEndpoint] = process.argv.slice(2)
const managed = artifact === '--model'
const model = 'fixture-model'
const memory = { asset: 'fixture-runbook', revision: '3' }
let unload

function reply(response, blocks, stop) {
  const events = [{ type: 'message_start', message: {
    id: 'fixture-message', model, usage: { input_tokens: 32, output_tokens: 0 },
  } }]
  for (const [index, block] of blocks.entries()) {
    events.push({ type: 'content_block_start', index, content_block: block })
    events.push({ type: 'content_block_stop', index })
  }
  events.push({ type: 'message_delta', delta: { stop_reason: stop }, usage: { output_tokens: 12 } })
  events.push({ type: 'message_stop' })
  response.writeHead(200, { 'content-type': 'text/event-stream' })
  response.end(events.map(event => `event: ${event.type}\ndata: ${JSON.stringify(event)}\n\n`).join(''))
}

const http = createHttpServer(async (request, response) => {
  try {
    assert.equal(request.url, '/v1/messages')
    assert.equal(request.headers['x-api-key'], 'fixture-credential')
    let raw = ''
    for await (const chunk of request) raw += chunk
    const body = JSON.parse(raw)
    if (mode === 'clarify') {
      reply(response, [{ type: 'text', text: JSON.stringify({
        kind: 'clarification', text: 'Which verified reading should the task use?',
      }) }], 'end_turn')
      return
    }
    if (mode === 'withdraw' || mode === 'unload' || mode === 'mixed') {
      response.once('close', () => writeFileSync(join(root, 'model.closed'), 'closed\n'))
      response.writeHead(200, { 'content-type': 'text/event-stream' })
      response.flushHeaders()
      writeFileSync(join(root, 'model.entered'), 'entered\n')
      if (mode === 'unload' && !managed) void unload()
      return
    }
    const blocks = body.messages.flatMap(message => message.content)
    const results = blocks.filter(block => block.type === 'tool_result')
    if (results.length === 0) {
      const question = JSON.parse(body.messages.find(message => message.role === 'user').content[0].text)
      assert.deepEqual(question.candidates[0].value, { encoding: 'boolean', value: true })
      assert.deepEqual(question.memories, [memory])
      const [id] = question.observations
      reply(response, [
        { type: 'tool_use', id: 'observe', name: 'read_observation', input: { id } },
        { type: 'tool_use', id: 'recall', name: 'recall_memory', input: memory },
      ], 'tool_use')
      return
    }
    assert.equal(results.length, 2)
    const [observed, recalled] = ['observe', 'recall'].map(id => {
      const result = results.find(block => block.tool_use_id === id)
      assert.equal(result.is_error, false)
      return JSON.parse(result.content[0].text)
    })
    assert.deepEqual(observed.value, managed
      ? { encoding: 'boolean', value: false }
      : { encoding: 'signed_integer', value: '42' })
    assert.equal(observed.source, 'fixture-source')
    assert.deepEqual(recalled, { ...memory, callId: 'recall', value: 'fixture-recall' })
    if (mode === 'deny') {
      const revoked = await fetch(new URL('withdraw', authorityEndpoint), { method: 'POST' })
      assert.equal(revoked.status, 204)
    }
    reply(response, [{ type: 'text', text: JSON.stringify({
      kind: 'candidate', candidate: '0', observations: [observed.id],
    }) }], 'end_turn')
    console.log(`model returned evidence ${observed.id} and Memory revision ${recalled.revision}`)
  } catch (error) {
    console.error(error)
    response.destroy()
    process.exitCode = 1
  }
})
await new Promise(resolve => http.listen(0, '127.0.0.1', resolve))
const messagesEndpoint = `http://127.0.0.1:${http.address().port}/v1/messages`
if (managed) {
  publishEndpoint(join(root, 'model.endpoint'), messagesEndpoint)
  process.once('SIGTERM', () => {
    http.closeAllConnections()
    http.close()
  })
} else {
  await referenceHost()
}

async function referenceHost() {
  const { createS2Host, attachS2Service } = await import(pathToFileURL(join(artifact, 'lib', 'host.mjs')))
  const releaseDigest = createHash('sha256').update(readFileSync(join(root, 'library.pb'))).digest('hex')
  const clockEpoch = readFileSync('/proc/sys/kernel/random/boot_id', 'utf8').trim()
  const host = createS2Host({
    messagesEndpoint, model, releaseDigest, providerUserId: 'fixture-user',
    maxTokens: 256, contextWindow: 4096, idleTimeoutMs: 2000,
    maxAttempts: 1, maxRequests: 3, maxToolCalls: 2,
    now(epoch) {
      assert.equal(epoch, clockEpoch)
      return Math.round(Number(readFileSync('/proc/uptime', 'utf8').split(' ')[0]) * 1000)
    },
    async credential() { return 'fixture-credential' },
  })
  const server = createLocalServer()
  const close = attachS2Service(server, host, {
    frameBytes: 64 * 1024,
    async authorize(check, signal) {
      signal.throwIfAborted()
      assert.equal(check.attempt.principal, 'fixture-client')
      assert.equal(check.attempt.releaseDigest, releaseDigest)
      assert.equal(check.attempt.capability, 'observe-reading-wasm')
      assert.equal(check.attempt.effect, check.attempt.prompt)
      assert.equal(check.attempt.observations.length, 1)
      assert.deepEqual(Object.keys(check.attempt.observations[0]).sort(),
        ['id', 'sampledAtMs', 'source', 'validUntilMs'])
      assert.equal(check.destination, messagesEndpoint)
      if (check.stage === 'suggestion-return') {
        assert.deepEqual(check.recipient, {
          kind: 'task-executor', taskId: check.attempt.taskId, principal: check.attempt.principal,
        })
      }
      return true
    },
    async recall(_attempt, call) {
      assert.deepEqual(call.reference, memory)
      return { ...memory, value: 'fixture-recall' }
    },
  })
  let closing
  unload = () => {
    closing ??= (async () => {
      await close()
      await new Promise(resolve => server.close(resolve))
      http.closeAllConnections()
      await new Promise(resolve => http.close(resolve))
      writeFileSync(join(root, 's2.unloaded'), 'unloaded\n')
    })()
    return closing
  }
  process.on('SIGTERM', () => void unload())
  await new Promise(resolve => server.listen(join(root, 's2.sock'), resolve))
}
