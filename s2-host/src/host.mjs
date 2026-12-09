// SPDX-FileCopyrightText: 2026 mimicverse.ai
// SPDX-License-Identifier: GPL-3.0-only

import * as NativeToolExecutor from '@deepseek-ai/dsh-tool-executor-native'
import { Context } from '@deepseek-ai/cordis'
import AgentRegistry from '@deepseek-ai/dsh-agent'
import AgentLoop from '@deepseek-ai/dsh-agent-loop'
import LlmRuntime, { createUserMessage } from '@deepseek-ai/dsh-llm'
import { DeepSeekAdapter, resolveAdapterOptions } from '@deepseek-ai/dsh-llm-deepseek'
import SessionStore from '@deepseek-ai/dsh-session'
import SessionProjections from '@deepseek-ai/dsh-session-projection'
import SystemPrompt from '@deepseek-ai/dsh-system-prompt'
import Tools, { defineTool } from '@deepseek-ai/dsh-tools'
import { z } from 'zod'
import bridgeVersion from './bridge-version.json' with { type: 'json' }
import maxFrameBytes from './bridge-max-frame-bytes.json' with { type: 'json' }

const identity = z.string().min(1)
const timestamp = z.int().nonnegative()
const revision = z.string().regex(/^[1-9][0-9]*$/)
const digest = z.string().regex(/^[0-9a-f]{64}$/)
const observationRef = z.strictObject({
  id: identity, source: identity, sampledAtMs: timestamp, validUntilMs: timestamp,
})
const memoryRef = z.strictObject({ asset: identity, revision: identity })
const candidateRef = z.strictObject({ id: identity, value: z.json() })
const attemptSchema = z.strictObject({
  id: identity, questionId: identity, taskId: revision, taskRevision: revision,
  principal: identity, releaseDigest: digest, clockEpoch: identity,
  object: identity, capability: identity, effect: identity, deadlineMs: timestamp,
  prompt: identity,
  candidates: z.array(candidateRef),
  observations: z.array(observationRef),
  memories: z.array(memoryRef),
})
const bridgeAttemptSchema = attemptSchema.omit({ effect: true, observations: true })
const suggestionSchema = z.discriminatedUnion('kind', [
  z.strictObject({ kind: z.literal('candidate'), candidate: identity, observations: z.array(identity) }),
  z.strictObject({ kind: z.literal('clarification'), text: identity }),
])
const configured = z.strictObject({
  messagesEndpoint: z.url(), model: identity, releaseDigest: digest, providerUserId: identity,
  maxTokens: z.int().positive(), contextWindow: z.int().positive(), idleTimeoutMs: z.int().positive(),
  maxAttempts: z.int().positive(), maxRequests: z.int().positive(), maxToolCalls: z.int().positive(),
  now: z.function(), credential: z.function(),
})
const providersSchema = z.strictObject({ authorize: z.function(), observe: z.function(), recall: z.function() })
const observationRecord = observationRef.extend({ value: z.json() })
const memoryRecord = memoryRef.extend({ value: z.json() })
const provider = 'deepseek-messages'
const purpose = 'skill-decision'
const maxTimerMs = 2 ** 31 - 1

function freeze(value) {
  if (value !== null && typeof value === 'object') {
    for (const child of Object.values(value)) freeze(child)
    Object.freeze(value)
  }
  return value
}

function indexBy(values, key) {
  const index = new Map(values.map(value => [key(value), value]))
  if (index.size !== values.length) throw new Error('The S2 attempt contains duplicate references')
  return index
}

function readClock(now, clockEpoch) {
  return timestamp.parse(now(clockEpoch))
}

export function resolveMessagesOptions(config) {
  const endpoint = new URL(config.messagesEndpoint)
  if (!['https:', 'http:'].includes(endpoint.protocol) || endpoint.username || endpoint.password
      || endpoint.search || endpoint.hash || !endpoint.pathname.endsWith('/v1/messages')) {
    throw new Error('The S2 Messages endpoint must be an HTTP(S) /v1/messages URL')
  }
  const options = resolveAdapterOptions({
    baseURL: new URL('.', endpoint).href.replace(/\/$/, ''), maxTokens: config.maxTokens,
    defaultContextWindow: config.contextWindow, streamIdleTimeoutMs: config.idleTimeoutMs,
    models: [{ id: config.model }], retryPolicy: { mode: 'normal', maxRetries: 0 },
  })
  return { destination: endpoint.href, options }
}

/**
 * A scoped decision provider for the Onboard assembly. The caller owns task
 * state and supplies the original attempt plus its cancellation/revocation
 * signal. Authorization decisions must cover the input and its full payload.
 * Provider callbacks are cancellable and must settle when their signal aborts.
 */
export function createS2Host(input) {
  const config = configured.parse(input)
  const { destination, options } = resolveMessagesOptions(config)
  const unloaded = new AbortController()
  const running = new Map()

  return {
    run(inputAttempt, revoked, providers) {
      unloaded.signal.throwIfAborted()
      if (!(revoked instanceof AbortSignal)) throw new TypeError('An S2 revocation signal is required')
      revoked.throwIfAborted()
      const attempt = freeze(attemptSchema.parse(inputAttempt))
      if (attempt.releaseDigest !== config.releaseDigest) throw new Error('The S2 release does not match the attempt')
      if (running.has(attempt.id) || running.size >= config.maxAttempts) throw new Error('S2 Host is busy')
      const remaining = attempt.deadlineMs - readClock(config.now, attempt.clockEpoch)
      if (remaining <= 0 || remaining > maxTimerMs) throw new Error('The S2 attempt deadline is invalid or elapsed')
      const job = runAttempt(config, options, destination, attempt, providersSchema.parse(providers),
        AbortSignal.any([revoked, unloaded.signal, AbortSignal.timeout(remaining)]))
      running.set(attempt.id, job)
      const release = () => running.delete(attempt.id)
      void job.then(release, release)
      return job
    },
    async close() {
      unloaded.abort(new Error('S2 Host unloaded'))
      await Promise.allSettled(running.values())
    },
  }
}

const SYSTEM_PERSONA_PREFIX =
  'Resolve the question using the provided references. Reply with one JSON object: '
  + '{"kind":"candidate","candidate":"<reference>","observations":["<reference>"]} '
  + 'or {"kind":"clarification","text":"<question>"}.'

function createAttemptScope(config, destination, attempt, providers, lifetime) {
  const candidates = indexBy(attempt.candidates, value => value.id)
  const observations = indexBy(attempt.observations, value => value.id)
  const memories = indexBy(attempt.memories, value => value.asset)
  if (attempt.observations.some(ref => ref.sampledAtMs >= ref.validUntilMs)) {
    throw new Error('The S2 observations have invalid evidence windows')
  }
  const denied = new AbortController()
  const signal = AbortSignal.any([lifetime, denied.signal])
  // The external session handle is unique to this attempt and discloses no task identity.
  const sessionId = crypto.randomUUID()
  const disclosedObservations = new Set()
  const disclosedMemories = new Set()
  const disclosure = { attempt, destination, purpose }
  const state = { requests: 0, toolCalls: 0 }

  const cancel = (reason = 'The S2 operation is outside its authorization') => {
    denied.abort(new Error(reason))
    signal.throwIfAborted()
  }
  const requireLive = live => {
    live.throwIfAborted()
    if (readClock(config.now, attempt.clockEpoch) >= attempt.deadlineMs) {
      throw new Error('The S2 attempt deadline elapsed')
    }
  }
  const authorize = async (stage, recipient, payload, live = signal) => {
    requireLive(live)
    const allowed = await providers.authorize(
      Object.freeze({
        ...disclosure,
        stage,
        recipient: freeze(recipient),
        payload: freeze(payload),
        deliveredMemories: Object.freeze([...disclosedMemories]),
      }),
      live,
    )
    requireLive(live)
    if (allowed !== true) cancel()
  }
  const validObservation = ref => {
    const now = readClock(config.now, attempt.clockEpoch)
    return ref && ref.sampledAtMs <= now && now < ref.validUntilMs
  }
  const requireValidHistory = () => {
    if ([...disclosedObservations].some(id => !validObservation(observations.get(id)))) {
      cancel('An observation in the S2 history expired')
    }
  }

  return {
    config, destination, attempt, providers,
    candidates, observations, memories,
    signal, sessionId, disclosedObservations, disclosedMemories, state,
    cancel, requireLive, authorize, validObservation, requireValidHistory,
  }
}

function registerAttemptAdapter(ctx, options, scope) {
  const { config, destination, signal, sessionId, state, cancel, requireLive, authorize, requireValidHistory } = scope
  ctx.llm.registerAdapter([provider], new DeepSeekAdapter({
    options: () => options,
    resolveAuth: async () => {
      requireLive(signal)
      const credential = await config.credential(destination, signal)
      requireLive(signal)
      return { headers: { 'x-api-key': identity.parse(credential) }, revoked: signal }
    },
    resolveUserId: () => config.providerUserId,
    async prepareExtensions({ body, sessionId: requester, purpose: auxiliary, signal: live }) {
      if (requester !== sessionId || auxiliary !== undefined || state.requests >= config.maxRequests) {
        cancel()
      }
      state.requests += 1
      requireValidHistory()
      // The pinned adapter adds no extension fields and encodes this same object.
      await authorize(
        'model-send',
        { kind: 'model', endpoint: destination, sessionId },
        { body, sessionId, providerUserId: config.providerUserId },
        live,
      )
      requireValidHistory()
      return { fields: {}, accept: async () => {} }
    },
  }))
}

function registerAttemptTools(ctx, scope) {
  const {
    config, attempt, providers, observations, memories,
    signal, sessionId, disclosedObservations, disclosedMemories, state,
    cancel, requireLive, authorize, validObservation,
  } = scope
  const defineReadTool = (name, description, parameters, find, project) => defineTool({
    name,
    description,
    parameters,
    output: { schema: { type: 'string' }, render: (_args, text) => [{ type: 'text', text }] },
    timeoutMs: config.idleTimeoutMs,
    async execute(args, exec) {
      const live = AbortSignal.any([signal, exec.signal])
      requireLive(live)
      const reference = find(args)
      if (exec.agent?.session.id !== sessionId || !reference || state.toolCalls >= config.maxToolCalls) {
        cancel()
      }
      state.toolCalls += 1
      const call = { name, id: exec.callId, reference }
      await authorize('tool-dispatch', { kind: 'read-only-provider', tool: name }, call, live)
      let record
      try {
        record = await project(call, live)
      } catch {
        requireLive(live)
        throw new Error('The authorized source could not supply the fixed record')
      }
      await authorize('tool-return', { kind: 's2-session', sessionId }, { ...call, record }, live)
      if (name === 'read_observation') {
        if (!validObservation(record)) cancel('The observation expired before delivery')
        disclosedObservations.add(record.id)
      } else {
        disclosedMemories.add(call.reference)
      }
      return JSON.stringify({ callId: call.id, ...record })
    },
  })

  if (observations.size > 0) {
    ctx.tools.register(defineReadTool(
      'read_observation',
      'Read a fixed observation by its supplied reference.',
      { id: { type: 'string', required: true } },
      ({ id }) => {
        const ref = observations.get(id)
        return validObservation(ref) ? ref : undefined
      },
      async (call, live) => {
        const parsed = observationRecord.safeParse(await providers.observe(attempt, call, live))
        if (!parsed.success) cancel('The authorized source returned an invalid observation')
        const record = parsed.data
        const ref = call.reference
        if (
          record.id !== ref.id || record.source !== ref.source
          || record.sampledAtMs !== ref.sampledAtMs || record.validUntilMs !== ref.validUntilMs
          || !validObservation(record)
        ) {
          cancel('The observation no longer matches')
        }
        return record
      },
    ))
  }
  if (memories.size > 0) {
    ctx.tools.register(defineReadTool(
      'recall_memory',
      'Read the supplied revision of a permitted memory asset.',
      { asset: { type: 'string', required: true }, revision: { type: 'string', required: true } },
      ({ asset, revision }) => {
        const ref = memories.get(asset)
        return ref?.revision === revision ? ref : undefined
      },
      async (call, live) => {
        const parsed = memoryRecord.safeParse(await providers.recall(attempt, call, live))
        if (!parsed.success) cancel('The authorized source returned an invalid memory record')
        const record = parsed.data
        if (record.asset !== call.reference.asset || record.revision !== call.reference.revision) {
          cancel('The memory revision no longer matches')
        }
        return record
      },
    ))
  }
}

async function executeAgentTurn(ctx, scope) {
  const { config, attempt, observations, signal, sessionId, requireLive } = scope
  requireLive(signal)
  const agent = await ctx.agentLoop.create(sessionId, { provider, model: config.model })
  const idle = Promise.withResolvers()
  const unsubscribe = ctx.on('agent/status', ({ agent: subject, status }) => {
    if (subject === agent && status === 'idle') idle.resolve()
  })
  const stop = () => agent.cancel({ kind: 'user' })
  signal.addEventListener('abort', stop, { once: true })
  try {
    requireLive(signal)
    const question = JSON.stringify({
      question: attempt.prompt,
      candidates: attempt.candidates,
      observations: [...observations.keys()],
      memories: attempt.memories,
    })
    agent.followup(createUserMessage({ content: [{ type: 'text', text: question }], source: { kind: 'user' } }))
    await idle.promise
  } finally {
    signal.removeEventListener('abort', stop)
    unsubscribe()
  }
  return agent
}

function parseValidatedSuggestion(agent, scope) {
  const { candidates, disclosedObservations, signal, requireLive } = scope
  requireLive(signal)
  const last = agent.session.snapshotEvents().at(-1)
  if (last?.type !== 'turn/end' || last.data.reason.kind !== 'completed') {
    throw new Error('The S2 decision turn did not complete')
  }
  const message = agent.session.deriveMessages().at(-1)
  if (message?.role !== 'assistant') throw new Error('The S2 decision reply is absent')
  const text = message.content.filter(block => block.type === 'text').map(block => block.text).join('')
  const suggestion = suggestionSchema.parse(JSON.parse(text))
  if (
    suggestion.kind === 'candidate'
    && (!candidates.has(suggestion.candidate)
      || !suggestion.observations.every(id => disclosedObservations.has(id)))
  ) {
    throw new Error('The S2 suggestion refers to unavailable evidence or candidates')
  }
  return suggestion
}

async function runAttempt(config, options, destination, attempt, providers, lifetime) {
  const scope = createAttemptScope(config, destination, attempt, providers, lifetime)
  const ctx = new Context()
  let reply
  try {
    await ctx.plugin(LlmRuntime)
    await ctx.plugin(SessionStore)
    await ctx.plugin(SessionProjections)
    await ctx.plugin(SystemPrompt, { personaPrefix: SYSTEM_PERSONA_PREFIX })
    await ctx.plugin(Tools)
    await ctx.plugin(NativeToolExecutor)
    await ctx.plugin(AgentRegistry)
    await ctx.plugin(AgentLoop, { agents: [] })
    registerAttemptAdapter(ctx, options, scope)
    registerAttemptTools(ctx, scope)
    const agent = await executeAgentTurn(ctx, scope)
    const suggestion = parseValidatedSuggestion(agent, scope)
    reply = {
      attemptId: attempt.id,
      questionId: attempt.questionId,
      taskId: attempt.taskId,
      taskRevision: attempt.taskRevision,
      releaseDigest: attempt.releaseDigest,
      suggestion,
    }
  } finally {
    await ctx.fiber.dispose()
  }
  scope.requireValidHistory()
  await scope.authorize(
    'suggestion-return',
    { kind: 'task-executor', taskId: attempt.taskId, principal: attempt.principal },
    reply,
  )
  scope.requireValidHistory()
  return reply
}

async function* readFrames(socket, limit) {
  let prefix = Buffer.alloc(0)
  for await (const chunk of socket) {
    let begin = 0
    while (begin < chunk.length) {
      const split = chunk.indexOf(10, begin)
      const end = split < 0 ? chunk.length : split
      const part = chunk.subarray(begin, end)
      if (prefix.length + part.length >= limit) throw new Error('The S2 frame exceeds the configured limit')
      prefix = prefix.length ? Buffer.concat([prefix, part]) : part
      if (split < 0) break
      yield JSON.parse(prefix.toString('utf8'))
      prefix = Buffer.alloc(0)
      begin = end + 1
    }
  }
  if (prefix.length) throw new Error('The S2 frame is incomplete')
}

function writeFrame(socket, message, limit) {
  const frame = Buffer.from(JSON.stringify(message) + '\n')
  if (frame.length > limit) throw new Error('The S2 frame exceeds the configured limit')
  return new Promise((resolve, reject) => socket.write(frame, error => error ? reject(error) : resolve()))
}

export const bridgeFrameBytes = z.int().positive().max(maxFrameBytes)
const bridgeConfig = z.strictObject({ authorize: z.function(), recall: z.function(), frameBytes: bridgeFrameBytes })

/**
 * Connects the S2 host to the assembly-owned local server. Each socket carries
 * one TaskExecutor attempt and its disclosure checks until the original deadline.
 */
export function attachS2Service(server, host, input) {
  const config = bridgeConfig.parse(input)
  const sockets = new Set()
  const handles = new Set()
  async function handle(socket) {
    sockets.add(socket)
    const controller = new AbortController()
    const cancel = () => controller.abort(new Error('TaskExecutor closed the S2 attempt'))
    socket.once('close', cancel)
    const pending = []
    const receive = () => {
      controller.signal.throwIfAborted()
      const next = Promise.withResolvers()
      pending.push(next)
      return next.promise
    }
    const authorizeCurrent = async signal => {
      signal.throwIfAborted()
      const onAbort = () => socket.destroy()
      signal.addEventListener('abort', onAbort, { once: true })
      try {
        const [response] = await Promise.all([
          receive(), writeFrame(socket, { type: 'authorize' }, config.frameBytes),
        ])
        return response?.allowed === true
      } finally {
        signal.removeEventListener('abort', onAbort)
      }
    }
    const requestFrame = receive()
    const read = (async () => {
      try {
        for await (const frame of readFrames(socket, config.frameBytes)) {
          const next = pending.shift()
          if (!next) throw new Error('Unexpected TaskExecutor frame')
          next.resolve(frame)
        }
      } catch {
        socket.destroy()
      } finally {
        cancel()
        for (const next of pending.splice(0)) next.reject(controller.signal.reason)
      }
    })()
    try {
      const request = await requestFrame
      if (request?.version !== bridgeVersion) throw new Error('The S2 decision protocol version does not match')
      const attempt = bridgeAttemptSchema.parse(request.attempt)
      const observation = observationRecord.parse(request.observation)
      const { value: _value, ...reference } = observation
      const answer = await host.run({
        ...attempt, effect: attempt.prompt, observations: [reference],
      }, controller.signal, {
        async authorize(check, signal) {
          if (!await authorizeCurrent(signal)) return false
          signal.throwIfAborted()
          if (await config.authorize(check, signal) !== true) return false
          return authorizeCurrent(signal)
        },
        observe: async () => observation,
        recall: config.recall,
      })
      await writeFrame(socket, { type: 'reply', ...answer }, config.frameBytes)
    } catch {
      if (socket.writable) {
        await writeFrame(socket, { type: 'unavailable' }, config.frameBytes).catch(() => {})
      }
    } finally {
      socket.destroy()
      await read
      sockets.delete(socket)
    }
  }
  const onConnection = socket => {
    const task = handle(socket).finally(() => handles.delete(task))
    handles.add(task)
  }
  server.on('connection', onConnection)
  return async () => {
    server.off('connection', onConnection)
    for (const socket of sockets) socket.destroy()
    await Promise.allSettled([...handles])
    await host.close()
  }
}
