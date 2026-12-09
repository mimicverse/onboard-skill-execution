// SPDX-FileCopyrightText: 2026 mimicverse.ai
// SPDX-License-Identifier: GPL-3.0-only

import assert from 'node:assert/strict'
import { createHash } from 'node:crypto'
import { readFileSync, writeFileSync } from 'node:fs'
import { publishEndpoint } from './endpoint.mjs'
import { createServer } from 'node:http'
import { join } from 'node:path'

// Both HTTP ends are test-only. The host loads this adapter through its normal provider entry.
export function createAuthority({ endpoint }) {
  async function call(operation, input, signal) {
    const response = await fetch(new URL(operation, endpoint), {
      method: 'POST', body: JSON.stringify(input), signal,
    })
    if (!response.ok) throw new Error('The test authority did not respond successfully')
    return response.json()
  }
  return {
    authorize: (check, signal) => call('authorize', check, signal),
    recall: (attempt, request, signal) => call('recall', { attempt, request }, signal),
  }
}

async function serve(root, mode) {
  const memory = { asset: 'fixture-runbook', revision: '3' }
  const release = createHash('sha256').update(readFileSync(join(root, 'library.pb'))).digest('hex')
  let withdrawn = false
  const server = createServer(async (request, response) => {
    try {
      assert.equal(request.method, 'POST')
      if (request.url === '/withdraw') {
        withdrawn = true
        response.writeHead(204).end()
        return
      }
      let body = ''
      for await (const chunk of request) body += chunk
      const input = JSON.parse(body)
      assert.equal(input.attempt.principal, 'fixture-client')
      assert.equal(input.attempt.releaseDigest, release)
      assert.equal(input.attempt.capability, 'observe-reading-wasm')
      assert.deepEqual(Object.keys(input.attempt).sort(), [
        'capability', 'id', 'memories', 'object', 'observations', 'principal', 'releaseDigest', 'taskId', 'taskRevision',
      ])
      assert.equal(input.attempt.observations.length, 1)
      assert.deepEqual(Object.keys(input.attempt.observations[0]).sort(),
        ['id', 'sampledAtMs', 'source', 'validUntilMs'])
      assert.equal(input.attempt.taskRevision, '1')
      assert.deepEqual(input.attempt.memories, [memory])
      let reply
      if (request.url === '/recall') {
        assert.equal(withdrawn, false)
        assert.deepEqual(input.request, { reference: memory })
        reply = { ...memory, value: 'fixture-recall' }
        console.log(`Recall returned ${memory.asset} revision ${memory.revision}`)
      } else {
        assert.equal(request.url, '/authorize')
        assert.equal(input.destination, readFileSync(join(root, 'model.endpoint'), 'utf8'))
        assert.equal(input.purpose, 'skill-decision')
        assert.equal(Object.hasOwn(input, 'payload'), false)
        if (input.stage === 'suggestion-return') {
          assert.deepEqual(input.deliveredMemories, [memory])
        }
        reply = !withdrawn || !['model-send', 'suggestion-return'].includes(input.stage)
        if (mode === 'deny-replay' && input.stage === 'tool-return' && input.tool.name === 'recall_memory') {
          withdrawn = true
        }
        if (!reply || input.stage === 'suggestion-return') {
          console.log(`Disclosure for ${input.stage}: ${reply ? 'allowed' : 'denied'}`)
        }
        if (!reply && (input.stage === 'model-send' || input.stage === 'suggestion-return')) {
          assert.deepEqual(input.deliveredMemories, [memory])
          writeFileSync(join(root, 'authority.denied'), 'denied\n')
        }
      }
      response.writeHead(200, { 'content-type': 'application/json' }).end(JSON.stringify(reply))
    } catch (error) {
      console.error(error)
      process.exitCode = 1
      response.writeHead(500).end()
    }
  })
  await new Promise(resolve => server.listen(0, '127.0.0.1', resolve))
  publishEndpoint(join(root, 'authority.endpoint'), `http://127.0.0.1:${server.address().port}/`)
  process.on('SIGTERM', () => {
    server.closeAllConnections()
    server.close()
  })
}

if (import.meta.main) await serve(...process.argv.slice(2))
