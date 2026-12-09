// SPDX-FileCopyrightText: 2026 mimicverse.ai
// SPDX-License-Identifier: GPL-3.0-only

import assert from 'node:assert/strict'
import { spawnSync } from 'node:child_process'
import { createHash } from 'node:crypto'
import { mkdtemp, rm, writeFile } from 'node:fs/promises'
import { createServer } from 'node:http'
import { connect, createServer as createLocalServer } from 'node:net'
import { tmpdir } from 'node:os'
import { isAbsolute, join } from 'node:path'
import { createInterface } from 'node:readline'
import { pathToFileURL } from 'node:url'
import { test } from 'node:test'
import maxFrameBytes from '../src/bridge-max-frame-bytes.json' with { type: 'json' }
import bridgeVersion from '../src/bridge-version.json' with { type: 'json' }

const artifact = process.env.S2_HOST_ARTIFACT
if (!artifact || !isAbsolute(artifact)) throw new Error('S2_HOST_ARTIFACT must identify the built directory')
const { attachS2Service, createS2Host } = await import(pathToFileURL(join(artifact, 'lib', 'host.mjs')))
const releaseDigest = 'a'.repeat(64)
const observation = { id: 'obs', source: 'mock-perception', sampledAtMs: 1000, validUntilMs: 2000 }
const memory = { asset: 'asset', revision: 'revision-3' }
const decision = { kind: 'candidate', candidate: 'left', observations: ['obs'] }
const model = 'fixture-model'

test('the packaged bridge requires a positive frame budget within its contract', async () => {
  const server = createLocalServer()
  const host = { close: async () => {} }
  const ports = { authorize: () => true, recall: () => null }
  for (const frameBytes of [0, maxFrameBytes + 1]) {
    assert.throws(() => attachS2Service(server, host, { ...ports, frameBytes }), /frameBytes/)
  }
  for (const frameBytes of [1, maxFrameBytes]) {
    const detach = attachS2Service(server, host, { ...ports, frameBytes })
    await detach()
  }
  assert.equal(server.listenerCount('connection'), 0)
})

test('the bridge checks TaskExecutor before and after adapter authorization', { timeout: 6000 }, async t => {
  const root = await mkdtemp(join(tmpdir(), 'onboard-s2-authorize-'))
  const socketPath = join(root, 's2.sock')
  const server = createLocalServer()
  let adapterCalls = 0
  const detach = attachS2Service(server, {
    async run(_attempt, signal, providers) {
      if (!await providers.authorize({ stage: 'model-send' }, signal)) throw new Error('Denied')
      throw new Error('Authorization succeeded unexpectedly')
    },
    close: async () => {},
  }, { authorize: () => { adapterCalls += 1; return true }, recall: () => null, frameBytes: 4096 })
  t.after(async () => {
    await detach()
    await new Promise(resolve => server.close(resolve))
    await rm(root, { recursive: true, force: true })
  })
  await new Promise(resolve => server.listen(socketPath, resolve))
  const attempt = {
    id: 'attempt', questionId: 'question', taskId: '1', taskRevision: '1',
    principal: 'observer', releaseDigest, clockEpoch: 'boot',
    object: 'sensor', capability: 'read', deadlineMs: 1000,
    prompt: 'A fixed test question.', candidates: [], memories: [memory],
  }
  for (const current of [false, true]) {
    const socket = connect(socketPath)
    const frames = createInterface({ input: socket })[Symbol.asyncIterator]()
    const receive = async () => JSON.parse((await frames.next()).value)
    try {
      socket.write(`${JSON.stringify({ version: bridgeVersion, attempt, observation: { ...observation, value: 42 } })}\n`)
      assert.deepEqual(await receive(), { type: 'authorize' })
      assert.equal(adapterCalls, 0)
      socket.write(`${JSON.stringify({ allowed: current })}\n`)
      if (current) {
        assert.deepEqual(await receive(), { type: 'authorize' })
        assert.equal(adapterCalls, 1)
        socket.write('{"allowed":false}\n')
      }
      assert.deepEqual(await receive(), { type: 'unavailable' })
    } finally {
      socket.destroy()
    }
  }
})

test('managed cold qualification shares the startup profile rules', async t => {
  const root = await mkdtemp(join(tmpdir(), 'onboard-s2-profile-'))
  t.after(() => rm(root, { recursive: true, force: true }))
  const socket_path = join(root, 's2.sock')
  const frame_bytes = 65536
  const settings = {
    schema_version: 1, socket_path, frame_bytes, release_digest: releaseDigest,
    messages_endpoint: 'https://example.test/v1/messages', model, provider_user_id: 'fixture',
    credential_file: join(root, 'unavailable-credential'),
    max_tokens: 256, context_window: 4096, idle_timeout_ms: 1000,
    max_attempts: 1, max_requests: 3, max_tool_calls: 2,
    authority_module: 'unavailable-authority.mjs', authority_settings: {},
  }
  const path = join(root, 'profile.json')
  const run = action => spawnSync(process.execPath,
    [join(artifact, 'lib', 'host.mjs'), action, '--config', path], {
      cwd: root, encoding: 'utf8',
      env: { ...process.env, RUNTIME_DIRECTORY: root, NOTIFY_SOCKET: join(root, 'notify.sock') },
    })
  const bytes = JSON.stringify(settings)
  await writeFile(path, bytes)
  const checked = run('check-config')
  assert.equal(checked.status, 0, checked.stderr)
  assert.deepEqual(JSON.parse(checked.stdout), {
    config_sha256: createHash('sha256').update(bytes).digest('hex'),
    s2_bridge_offer: { socket_path, frame_bytes, release_digest: releaseDigest },
  })
  for (const [field, value, message] of [
    ['messages_endpoint', 'https://example.test/v1/message', /HTTP\(S\) \/v1\/messages URL/],
    ['authority_module', '../unavailable-authority.mjs', /canonical path/],
    ['idle_timeout_ms', 2 ** 31, /streamIdleTimeoutMs/],
  ]) {
    await writeFile(path, JSON.stringify({ ...settings, [field]: value }))
    for (const action of ['check-config', 'serve']) {
      const rejected = run(action)
      assert.equal(rejected.status, 1, `${action} accepted ${field}: ${rejected.stderr}`)
      assert.match(rejected.stderr, message)
      assert.equal(rejected.stdout, '')
    }
  }
})

function send(response, blocks, stop) {
  const events = [{ type: 'message_start', message: {
    id: 'fixture-message', model, usage: { input_tokens: 16, output_tokens: 0 },
  } }]
  for (const [index, block] of blocks.entries()) {
    events.push({ type: 'content_block_start', index, content_block: block })
    events.push({ type: 'content_block_stop', index })
  }
  events.push({ type: 'message_delta', delta: { stop_reason: stop }, usage: { output_tokens: 9 } })
  events.push({ type: 'message_stop' })
  response.writeHead(200, { 'content-type': 'text/event-stream' })
  response.end(events.map(event => `event: ${event.type}\ndata: ${JSON.stringify(event)}\n\n`).join(''))
}

const tool = (name, input) => ({ type: 'tool_use', id: `call-${name}`, name, input })
const text = suggestion => ({ type: 'text', text: JSON.stringify(suggestion) })

async function setup(t, answer, overrides = {}) {
  const bodies = []
  const checks = []
  const reads = []
  const errors = []
  const server = createServer(async (request, response) => {
    try {
      assert.equal(request.url, '/v1/messages')
      assert.equal(request.headers['x-api-key'], 'fixture-credential')
      let bytes = ''
      for await (const chunk of request) bytes += chunk
      const body = JSON.parse(bytes)
      bodies.push(body)
      await answer(response, bodies.length)
    } catch (error) {
      errors.push(error)
      response.destroy()
    }
  })
  await new Promise(resolve => server.listen(0, '127.0.0.1', resolve))
  const messagesEndpoint = `http://127.0.0.1:${server.address().port}/v1/messages`
  t.after(async () => {
    server.closeAllConnections()
    await new Promise((resolve, reject) => server.close(error => error ? reject(error) : resolve()))
    assert.deepEqual(errors, [])
  })
  const config = {
    messagesEndpoint, releaseDigest, model, providerUserId: 'fixture-user',
    maxTokens: 256, contextWindow: 4096, idleTimeoutMs: 2000, maxAttempts: 1,
    maxRequests: 3, maxToolCalls: 2, now: epoch => {
      assert.equal(epoch, 'fixture-epoch')
      return 1100
    },
    async credential(destination) {
      assert.equal(destination, messagesEndpoint)
      return 'fixture-credential'
    },
    ...Object.fromEntries(Object.entries(overrides).filter(([name]) => !['authorize', 'observe', 'recall'].includes(name))),
  }
  const providers = {
    async authorize(check, signal) {
      assert.equal(check.destination, messagesEndpoint)
      assert.equal(check.purpose, 'skill-decision')
      assert.equal(check.attempt.principal, 'observer')
      signal.throwIfAborted()
      checks.push(check)
      return overrides.authorize ? overrides.authorize(check, signal) : true
    },
    async observe(_attempt, call) {
      reads.push(call)
      return overrides.observe ? overrides.observe(call) : { ...observation, value: 42 }
    },
    async recall(_attempt, call) {
      reads.push(call)
      return overrides.recall ? overrides.recall(call) : { ...memory, value: 'permitted-only' }
    },
  }
  const service = createS2Host(config)
  const host = { run: (attempt, signal) => service.run(attempt, signal, providers), close: service.close }
  t.after(() => host.close())
  const attempt = {
    id: 'attempt-7', questionId: 'question-4', taskId: '149', taskRevision: '3',
    principal: 'observer', releaseDigest, clockEpoch: 'fixture-epoch', deadlineMs: 3100,
    object: 'read-only-object', capability: 'read', effect: 'report',
    prompt: 'Choose from the fixed options.', candidates: [{ id: 'left', value: true }, { id: 'right', value: false }],
    observations: [observation], memories: [memory],
  }
  return { host, attempt, bodies, checks, reads }
}

test('the packaged host dispatches scoped read-only tools and authorizes encoded replay', { timeout: 6000 }, async t => {
  const { host, attempt, bodies, checks, reads } = await setup(t, (response, request) => {
    if (request === 1) {
      send(response, [tool('read_observation', { id: observation.id }), tool('recall_memory', memory)], 'tool_use')
    } else {
      assert.equal(request, 2)
      send(response, [text(decision)], 'end_turn')
    }
  })
  assert.deepEqual(await host.run(attempt, new AbortController().signal), {
    attemptId: attempt.id, questionId: attempt.questionId, taskId: attempt.taskId,
    taskRevision: attempt.taskRevision, releaseDigest, suggestion: decision,
  })
  assert.deepEqual(reads.map(({ reference }) => reference).sort((left, right) =>
    (left.id ?? left.asset).localeCompare(right.id ?? right.asset)), [memory, observation])
  for (const check of checks) assert.deepEqual(check.attempt, attempt)
  assert.deepEqual(checks.filter(check => check.stage === 'model-send').map(check => check.payload.body), bodies)
  assert.equal(checks.filter(check => check.stage === 'tool-dispatch').length, 2)
  assert.equal(checks.filter(check => check.stage === 'tool-return').length, 2)
  assert.equal(checks.at(-1).stage, 'suggestion-return')
  assert.deepEqual(checks.at(-1).recipient, {
    kind: 'task-executor', taskId: attempt.taskId, principal: attempt.principal,
  })
  assert.deepEqual(bodies[0].tools.map(({ name }) => name).sort(), ['read_observation', 'recall_memory'])
  const received = bodies[1].messages.flatMap(message => message.content)
    .filter(block => block.type === 'tool_result')
    .map(block => JSON.parse(block.content[0].text))
    .sort((left, right) => left.callId.localeCompare(right.callId))
  assert.deepEqual(received, [
    { callId: 'call-read_observation', ...observation, value: 42 },
    { callId: 'call-recall_memory', ...memory, value: 'permitted-only' },
  ])
})

test('an unpinned Recall revision fails before the provider is called', { timeout: 6000 }, async t => {
  const { host, attempt, bodies, reads } = await setup(t, response =>
    send(response, [tool('recall_memory', { ...memory, revision: 'arbitrary' })], 'tool_use'))
  await assert.rejects(host.run(attempt, new AbortController().signal), /outside its authorization/)
  assert.equal(bodies.length, 1)
  assert.equal(reads.length, 0)
})

for (const { label, name, args, overrides, error } of [
  { label: 'the provider returning a different Recall revision', name: 'recall_memory', args: memory,
    overrides: { recall: () => ({ ...memory, revision: 'different', value: 'outside-the-grant' }) },
    error: /memory revision no longer matches/ },
  { label: 'the provider returning an invalid Recall record', name: 'recall_memory', args: memory,
    overrides: { recall: () => null }, error: /invalid memory record/ },
  { label: 'the provider returning a different observation', name: 'read_observation', args: { id: observation.id },
    overrides: { observe: () => ({ ...observation, id: 'foreign', value: 17 }) },
    error: /observation no longer matches/ },
  { label: 'an observation expiring during the authorized read', name: 'read_observation',
    args: { id: observation.id }, overrides: (() => {
      let now = 1100
      return {
        now: () => now,
        observe() {
          now = observation.validUntilMs
          return { ...observation, value: 42 }
        },
      }
    })(), error: /observation no longer matches/ },
]) {
  test(`${label} cancels the original attempt`, { timeout: 6000 }, async t => {
    const { host, attempt, bodies, checks, reads } = await setup(t, (response, request) => {
      const blocks = request === 1 ? [tool(name, args)] : [text(decision)]
      send(response, blocks, request === 1 ? 'tool_use' : 'end_turn')
    }, overrides)
    await assert.rejects(host.run(attempt, new AbortController().signal), error)
    assert.equal(bodies.length, 1)
    assert.equal(reads.length, 1)
    assert.deepEqual(checks.map(check => check.stage), ['model-send', 'tool-dispatch'])
  })
}

test('a narrowed grant blocks the second HTTP request with retained tool history', { timeout: 6000 }, async t => {
  let allowReplay = true
  const { host, attempt, bodies, reads } = await setup(t, response =>
    send(response, [tool('recall_memory', memory)], 'tool_use'), {
      authorize(check) {
        if (check.stage === 'tool-return') allowReplay = false
        return check.stage !== 'model-send' || allowReplay
      },
    })
  await assert.rejects(host.run(attempt, new AbortController().signal), /outside its authorization/)
  assert.equal(bodies.length, 1)
  assert.equal(reads.length, 1)
})

test('an expired attempt cannot deliver an otherwise valid model suggestion', { timeout: 6000 }, async t => {
  let now = 1100
  const { host, attempt, checks } = await setup(t, response => {
    now = 3100
    send(response, [text(decision)], 'end_turn')
  }, { now: () => now })
  await assert.rejects(host.run(attempt, new AbortController().signal), /deadline elapsed/)
  assert.equal(checks.some(check => check.stage === 'suggestion-return'), false)
})

test('a suggestion cannot cite an observation absent from the delivered tool history', { timeout: 6000 }, async t => {
  const { host, attempt, reads, checks } = await setup(t, response =>
    send(response, [text(decision)], 'end_turn'))
  await assert.rejects(host.run(attempt, new AbortController().signal), /unavailable evidence/)
  assert.equal(reads.length, 0)
  assert.equal(checks.some(check => check.stage === 'suggestion-return'), false)
})

test('an S2 attempt starts a new provider session and excludes prior tool results', { timeout: 6000 }, async t => {
  const clarification = { kind: 'clarification', text: 'Which result is required?' }
  const { host, attempt, bodies, checks } = await setup(t, (response, request) => {
    if (request === 1) {
      send(response, [tool('recall_memory', memory)], 'tool_use')
    } else {
      send(response, [text(clarification)], 'end_turn')
    }
  })
  await host.run(attempt, new AbortController().signal)
  const next = await host.run({ ...attempt, id: 'attempt-8', memories: [] }, new AbortController().signal)
  assert.deepEqual(next.suggestion, clarification)
  const outgoing = checks.filter(check => check.stage === 'model-send')
  assert.notEqual(outgoing[0].payload.sessionId, outgoing[2].payload.sessionId)
  assert.equal(bodies.length, 3)
  assert.doesNotMatch(JSON.stringify(bodies[2]), /permitted-only|tool_result|recall_memory/)
})

for (const action of ['revoke', 'unload']) {
  test(`${action} aborts the open Messages request and releases the attempt`, { timeout: 6000 }, async t => {
    const sent = Promise.withResolvers()
    const disconnected = Promise.withResolvers()
    const { host, attempt, checks, bodies } = await setup(t, response => {
      response.once('close', disconnected.resolve)
      response.writeHead(200, { 'content-type': 'text/event-stream' })
      response.flushHeaders()
      sent.resolve()
    })
    const grant = new AbortController()
    const outcome = assert.rejects(host.run(attempt, grant.signal), action === 'revoke' ? /grant revoked/ : /unloaded/)
    await sent.promise
    if (action === 'revoke') grant.abort(new Error('grant revoked'))
    else await host.close()
    await outcome
    await disconnected.promise
    assert.equal(bodies.length, 1)
    assert.equal(checks.some(check => check.stage === 'suggestion-return'), false)
  })
}
