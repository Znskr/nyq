import { randomUUID } from 'node:crypto'
import { resolve } from 'node:path'
import { native } from './native.js'

export type Json = null | boolean | number | string | Json[] | { [key: string]: Json }
export type JsonObject = Record<string, any>

/** `code` is stable, such as `auth`, `rate_limited` or `closed`; `data` has
 * details, if there are any. */
export class NyqError extends Error {
  override name = 'NyqError'
  constructor(
    message: string,
    readonly code: string = 'error',
    readonly data?: unknown,
  ) {
    super(message)
  }
}

/** A PNG, JPEG, GIF or WebP image: its bytes, or base64 text. `source` names
 * the original for the model, such as a URL in your app. */
export interface Image {
  type: 'image'
  mimeType: string
  data: Uint8Array | string
  source?: string
}
/** Text to attach to a prompt, with a URI that names it. */
export interface Resource {
  type: 'resource'
  uri: string
  text: string
}
export type Part = string | { type: 'text'; text: string } | Image | Resource
/** What a prompt can be. */
export type Input = Part | Part[]

/** About one call of a tool. `signal` aborts when nobody waits for the result
 * any more; `context` is what `prompt` was given. */
export interface ToolContext {
  sessionId: string
  callId: string
  context: unknown
  signal: AbortSignal
}

/** A tool result with images (at most 8), or an error for the model. */
export class ToolResult {
  constructor(
    readonly text: string,
    readonly options: { images?: Omit<Image, 'type'>[]; isError?: boolean } = {},
  ) {}
}

/** A function of yours the model can call. */
export interface Tool {
  name: string
  description: string
  /** JSON Schema object for the arguments. */
  inputSchema?: JsonObject
  /** Ask for permission before each call. */
  needsApproval?: boolean
  /** Calls change nothing, so several may run at the same time. */
  readOnly?: boolean
  /** Returns text, anything JSON.stringify takes, or a ToolResult. */
  run(args: any, context: ToolContext): unknown | Promise<unknown>
}

export interface PermissionOption {
  optionId: string
  name: string
  kind: 'allow_once' | 'allow_always' | 'reject_once' | 'reject_always'
}

/** Decide on `tool` and `detail`, which is the whole action: for `bash`, the
 * exact command. `title` is shortened, for showing only. */
export interface PermissionRequest {
  sessionId: string
  title: string
  tool: string
  detail: string
  toolCall: JsonObject
  options: PermissionOption[]
}

/** nyq needs the key for a request to `provider`. `sessionId` is null for work
 * outside a turn, such as listing models. */
export interface CredentialRequest {
  provider: string
  model: string
  sessionId: string | null
}

/** An MCP server asks the user: for a form (`schema`), or to open `url`. */
export interface Question {
  sessionId?: string
  message: string
  schema?: JsonObject
  url?: string
}

/** A program (`command`) or a URL. Starting one is a permission request with
 * tool `mcp`, unless you set `trusted`. */
export interface McpServer {
  command?: string
  args?: string[]
  env?: Record<string, string>
  type?: 'http' | 'sse'
  url?: string
  headers?: Record<string, string>
  trusted?: boolean
}

/** An endpoint, as in providers.json. */
export interface Provider {
  id: string
  baseUrl: string
  protocol?: 'openai' | 'openai-responses' | 'anthropic'
  apiKey?: string
  /** Default: the first of `models`, when they are a list, or the only one. */
  model?: string
  headers?: Record<string, string>
  models?: string[] | Record<string, ModelOptions>
  modelDefaults?: ModelOptions
  titleModel?: string
  visionModel?: string
  reviewerModel?: string
  [key: string]: unknown
}

export interface ModelOptions {
  contextWindow?: number
  maxOutputTokens?: number
  outputLimitField?: 'max_tokens' | 'max_completion_tokens'
  supportsToolUse?: boolean
  supportsVision?: boolean
  /** Effort levels in order, each with the request fields that choose it. */
  reasoningEfforts?: Record<string, JsonObject>
  /** Fields added to every request. */
  request?: JsonObject
}

/** Its text, or the `path` of a skill folder. */
export type Skill =
  | { name: string; description: string; instructions: string; resources?: Record<string, string> }
  | { path: string }

export interface ModelChoice {
  provider?: string
  model?: string
  /** Reasoning effort; an error if the model lacks it. */
  effort?: string
  fast?: boolean
}

export interface AgentOptions extends ModelChoice {
  /** The key for `provider`. Default: from the environment or nyq's files. */
  apiKey?: string
  /** The endpoint of the `openai` provider. */
  baseUrl?: string
  /** Asked for the key of each request, so users can have their own. */
  credentials?(request: CredentialRequest): string | null | undefined | Promise<string | null | undefined>
  /** Endpoints in code. The first is used unless `provider` names another. */
  providers?: Provider[]
  /** Working directory of new sessions. Default: the process's. */
  cwd?: string
  /** nyq's home directory. Default: NYQ_HOME, else ~/.nyq. */
  home?: string
  /** Default: ask. */
  permissionMode?: 'ask' | 'auto' | 'full-access'
  sandbox?: 'workspace-write' | 'read-only' | 'off'
  allowNetwork?: boolean
  /** The nyq executable that confines commands on Linux. Default: nyq on PATH. */
  helperPath?: string
  addDirs?: string[]
  profile?: string
  settings?: JsonObject
  /** Replaces nyq's own base prompt. */
  systemPrompt?: string
  /** Added to the system prompt (64 KiB). */
  instructions?: string | string[]
  tools?: Tool[]
  /** False, or the built-in tools to keep. Then only what you pass is there: no
   * other skills, MCP servers or extensions. */
  builtinTools?: boolean | string[]
  skills?: Skill[]
  mcpServers?: Record<string, McpServer>
  /** Keep each session's events for `stream()`. */
  streamLog?: boolean
  /** Answer true, false or an option's id. Without it every request is refused. */
  onPermission?(request: PermissionRequest): boolean | string | Promise<boolean | string>
  /** Answer with the form's values (`{}` for a URL), or null to decline. */
  onQuestion?(question: Question): JsonObject | null | Promise<JsonObject | null>
  /** Diagnostic events: turns, model requests, retries, tool calls, warnings. */
  onEvent?(event: JsonObject): void
  /** Every raw session update, in and outside of turns. */
  onUpdate?(sessionId: string, update: JsonObject): void
}

export interface SessionOptions extends ModelChoice {
  cwd?: string
  /** The id of a saved session to go on with. */
  resume?: string
  /** The id of the new session: a lowercase UUID. */
  id?: string
  /** Start with the conversation of `session.checkpoint()`. */
  checkpoint?: string
  /** Added to the agent's. */
  instructions?: string | string[]
  /** Added to the agent's. */
  mcpServers?: Record<string, McpServer>
}

export type AgentEvent =
  | { type: 'text_delta'; delta: string; data: JsonObject }
  | { type: 'thinking_delta'; delta: string; data: JsonObject }
  /** A status message from nyq, not from the model. */
  | { type: 'notice'; text: string; data: JsonObject }
  | { type: 'tool_start'; id: string; name: string; input: any; data: JsonObject }
  | { type: 'tool_end'; id: string; name: string; text: string; isError: boolean; data: JsonObject }
  /** What to show of a call: title, kind, content. */
  | { type: 'tool_call'; data: JsonObject }
  | { type: 'tool_update'; data: JsonObject }
  /** The model now has this steering message. */
  | { type: 'user_message'; id: string; text: string; data: JsonObject }
  | ({ type: 'done'; data: JsonObject } & TurnResult)
  /** Any other ACP session update; `data.sessionUpdate` names it. */
  | { type: 'update'; data: JsonObject }

/** An event read back with `stream()`. `seq` is the cursor to go on from.
 * The `data` of `turn_started` has the `messageId` and the prompt's `text`, and
 * that of `done` the `reason` it ended. */
export type StreamEvent = { seq: number } & (
  | Exclude<AgentEvent, { type: 'done' }>
  | { type: 'turn_started'; data: JsonObject }
  | { type: 'done'; data: JsonObject }
)

/** Tokens of one turn. Cached and reasoning tokens are part of the input and
 * output counts. */
export interface Usage {
  inputTokens: number
  outputTokens: number
  cacheReadTokens: number
  cacheWriteTokens: number
  reasoningTokens: number
}

export interface TurnResult {
  text: string
  /**
   * `end_turn`, `cancelled`, `max_tokens` (the reply kept reaching the output
   * limit), `max_turn_requests` (`limit` says which) or `refusal`.
   */
  stopReason: string
  /** Missing when the provider reports none. */
  usage?: Usage
  limit?: string
  /** The `messageId` was known, so nothing ran again. */
  repeated: boolean
  /** The turn stopped to go on later, with `session.resume()`. */
  yielded: boolean
  /** There was nothing to resume. */
  idle: boolean
  /** Steering messages the turn never took. */
  unused: string[]
}

export interface Model {
  provider: string
  id: string
  contextWindow?: number
  efforts: string[]
  fast: boolean
  price?: string
}

export interface PromptOptions {
  /** One sent before does not run again: the turn has the first answer. */
  messageId?: string
  /** Given to your tools. */
  context?: unknown
  /** Cancels this turn alone, running or waiting. */
  signal?: AbortSignal
}

/** A steering message. `turn` is there when no turn was running, so the
 * message became the next prompt. */
export interface Steer {
  id: string
  turn?: Turn
}

export interface CheckResult {
  ok: boolean
  version: string
  apiRevision: number
  platform: string
  running: boolean
  error?: { code: string; message: string }
}

interface Pending {
  resolve(result: JsonObject): void
  reject(error: Error): void
}

export function version(): string {
  return native().version()
}

/** Whether `createAgent(options)` could work here, without starting anything. */
export function check(options: AgentOptions = {}): CheckResult {
  return JSON.parse(native().check(JSON.stringify(engineConfig(options))) ?? '{}')
}

const lastError = (fallback: string) => {
  const message = native().lastError() ?? fallback
  return new NyqError(message, native().lastErrorCode() || 'error')
}

function engineConfig(options: AgentOptions): JsonObject {
  const { tools = [], cwd, credentials, onEvent, onPermission, onQuestion, onUpdate, mcpServers, ...rest } = options
  return {
    ...rest,
    cwd: resolve(cwd ?? '.'),
    credentials: credentials !== undefined,
    events: onEvent !== undefined,
    listModels: false,
    tools: tools.map(({ run: _, ...spec }) => spec),
  }
}

const base64 = (data: Uint8Array | string) => (typeof data === 'string' ? data : Buffer.from(data).toString('base64'))

function blocks(input: Input): JsonObject[] {
  return (Array.isArray(input) ? input : [input]).map((part) => {
    if (typeof part === 'string') return { type: 'text', text: part }
    if (part.type === 'image')
      return { type: 'image', mimeType: part.mimeType, data: base64(part.data), uri: part.source }
    if (part.type === 'resource') return { type: 'resource', resource: { uri: part.uri, text: part.text } }
    return part
  })
}

function mcp(servers: Record<string, McpServer>): JsonObject[] {
  const pairs = (values: Record<string, string> = {}) => Object.entries(values).map(([name, value]) => ({ name, value }))
  return Object.entries(servers).map(([name, s]) =>
    s.url === undefined
      ? { name, command: s.command, args: s.args ?? [], env: pairs(s.env) }
      : { type: s.type ?? 'http', name, url: s.url, headers: pairs(s.headers) },
  )
}

/** The events of one `session/update`. */
function eventsOf(data: JsonObject): Exclude<AgentEvent, { type: 'done' }>[] {
  const text: string = data.content?.text ?? ''
  const nyq = data._meta?.nyq ?? {}
  switch (data.sessionUpdate) {
    case 'agent_message_chunk':
      return [{ type: 'text_delta', delta: text, data }]
    case 'agent_thought_chunk':
      return [nyq.notice ? { type: 'notice', text, data } : { type: 'thinking_delta', delta: text, data }]
    case 'user_message_chunk':
      return [nyq.steer ? { type: 'user_message', id: nyq.messageId, text, data } : { type: 'update', data }]
    case 'tool_call':
    case 'tool_call_update': {
      const type = data.sessionUpdate === 'tool_call' ? 'tool_call' : 'tool_update'
      if (nyq.tool === undefined) return [{ type, data }]
      const call = { id: nyq.callId ?? data.toolCallId, name: nyq.tool, data }
      return nyq.output === undefined
        ? [{ type, data }, { type: 'tool_start', input: data.rawInput, ...call }]
        : [{ type, data }, { type: 'tool_end', text: nyq.output, isError: nyq.isError ?? false, ...call }]
    }
    default:
      return [{ type: 'update', data }]
  }
}

/** Start the agent. One runs per process at a time; open sessions on it. */
export async function createAgent(options: AgentOptions = {}): Promise<Agent> {
  const agent = new Agent(options)
  try {
    const clientCapabilities = options.onQuestion ? { elicitation: { form: {}, url: {} } } : {}
    await agent.request('initialize', { protocolVersion: 1, clientCapabilities })
  } catch (error) {
    await agent.close()
    throw error
  }
  return agent
}

export class Agent {
  readonly cwd: string
  #engine: number
  #nextId = 0
  #pending = new Map<number, Pending>()
  /** Turns not over yet, in the order they were sent, which is how they run. */
  #turns = new Map<string, Turn[]>()
  #calls = new Map<unknown, AbortController>()
  #tools: Map<string, Tool>
  #options: AgentOptions
  #draining = false

  /** @internal Use createAgent. */
  constructor(options: AgentOptions) {
    const config = engineConfig(options)
    this.cwd = config.cwd
    this.#options = options
    this.#tools = new Map(options.tools?.map((t) => [t.name, t]))
    this.#engine = native().start(JSON.stringify(config))
    if (!this.#engine) throw lastError('nyq did not start')
    this.#read()
  }

  /** Start a conversation, or `resume` a saved one by id. */
  async session(options: SessionOptions = {}): Promise<Session> {
    if (this.#draining) throw new NyqError('the agent is closing', 'closed')
    const { cwd, resume, id, mcpServers, ...rest } = options
    const servers = { ...this.#options.mcpServers, ...mcpServers }
    const trustedServers = Object.keys(servers).filter((name) => servers[name]!.trusted)
    const nyq = { ...rest, sessionId: id, trustedServers }
    const where = cwd ? resolve(cwd) : this.cwd
    const params = { cwd: where, mcpServers: mcp(servers), _meta: { nyq } }
    const answer = resume
      ? await this.request('session/resume', { ...params, sessionId: resume })
      : await this.request('session/new', params)
    return new Session(this, resume ?? answer.sessionId, where, answer._meta?.nyq?.checkpointMismatch ?? [])
  }

  /** The saved sessions. */
  async sessions(): Promise<{ sessionId: string; cwd: string; title?: string; updatedAt?: string }[]> {
    return (await this.request('session/list', {})).sessions
  }

  /** The models of every provider with credentials. Asks each of them. */
  async models(): Promise<Model[]> {
    const { models } = await this.request('_nyq/models', {})
    return models.map(({ model, contextWindow, price, ...m }: JsonObject) => ({
      ...m,
      id: model,
      contextWindow: contextWindow ?? undefined,
      price: price ?? undefined,
    }))
  }

  /** The stored events of a session (`streamLog: true`), from any process that
   * has the same home, after the cursor `after`. With `follow` (the default),
   * waits for new ones until the agent closes. */
  async *stream(
    sessionId: string,
    options: { after?: number; follow?: boolean; signal?: AbortSignal } = {},
  ): AsyncGenerator<StreamEvent> {
    const { follow = true, signal } = options
    let after = options.after ?? 0
    while (!signal?.aborted) {
      const waitMs = follow ? 10_000 : 0
      const page = await this.request('_nyq/stream', { sessionId, after, waitMs })
      for (const { seq, update, turn } of page.events) {
        after = seq
        if (update) for (const event of eventsOf(update)) yield { seq, ...event }
        else if (turn) yield { seq, type: turn.state === 'ended' ? 'done' : 'turn_started', data: turn }
        if (signal?.aborted) return
      }
      if (!follow && !page.more) return
    }
  }

  /** Stop the engine, cancelling running turns. With `drain`, take no new
   * prompts and first wait up to that many milliseconds for the turns to end.
   * The process stays alive until then. */
  async close(options: { drain?: number } = {}): Promise<void> {
    if (options.drain !== undefined) {
      this.#draining = true
      const turns = [...this.#turns.values()].flat().map((t) => t.result().catch(() => {}))
      let timer: NodeJS.Timeout | undefined
      const late = new Promise((done) => (timer = setTimeout(done, options.drain)))
      await Promise.race([Promise.all(turns), late])
      clearTimeout(timer)
    }
    this.#draining = true
    return new Promise((done, fail) => native().close.async(this.#engine, (e) => (e ? fail(e) : done())))
  }

  /** Stop each running turn at the next safe point, then close. Another process
   * goes on with `session({ resume: id })` and `resume()`; the model does not
   * notice. A turn that has not stopped after `within` ms is cancelled. */
  async handOff(options: { within?: number } = {}): Promise<void> {
    this.#draining = true
    await Promise.all([...this.#turns.keys()].map((sessionId) => this.request('_nyq/yield', { sessionId })))
    await this.close({ drain: options.within ?? 10_000 })
  }

  [Symbol.asyncDispose](): Promise<void> {
    return this.close()
  }

  /** Send any request of the protocol and wait for its result. */
  request(method: string, params: JsonObject): Promise<JsonObject> {
    return this.begin(method, params).answer
  }

  /** @internal */
  begin(method: string, params: JsonObject, turn?: Turn): { id: number; answer: Promise<JsonObject> } {
    const id = ++this.#nextId
    const answer = new Promise<JsonObject>((resolve, reject) => this.#pending.set(id, { resolve, reject }))
    if (turn) {
      const session = params.sessionId
      if (this.#draining) {
        this.#pending.delete(id)
        throw new NyqError('the agent is closing', 'closed')
      }
      this.#turns.set(session, [...(this.#turns.get(session) ?? []), turn])
      const over = () => {
        const left = this.#turns.get(session)?.filter((t) => t !== turn) ?? []
        if (left.length) this.#turns.set(session, left)
        else this.#turns.delete(session)
      }
      // At once when the answer comes: the next update is the next turn's.
      const { resolve, reject } = this.#pending.get(id)!
      this.#pending.set(id, {
        resolve: (r) => (over(), resolve(r)),
        reject: (e) => (over(), reject(e)),
      })
    }
    try {
      this.send({ id, method, params })
    } catch (error) {
      this.#pending.get(id)!.reject(error as Error)
      this.#pending.delete(id)
    }
    return { id, answer }
  }

  /** @internal */
  send(message: JsonObject): void {
    if (native().send(this.#engine, JSON.stringify({ jsonrpc: '2.0', ...message })) !== 0) {
      throw lastError('nyq is closed')
    }
  }

  #read(): void {
    native().recv.async(this.#engine, 1000, (error, text) => {
      if (text) {
        try {
          this.#dispatch(JSON.parse(text))
        } catch (e) {
          // A callback of the program: go on reading.
          console.error('nyq: a callback failed:', e)
        }
      }
      if (text || (!error && native().isOpen(this.#engine))) return this.#read()
      const closed = error ?? new NyqError('nyq is closed', 'closed')
      for (const p of this.#pending.values()) p.reject(closed)
      this.#pending.clear()
      for (const call of this.#calls.values()) call.abort()
    })
  }

  #dispatch(message: JsonObject): void {
    const { id, method, params } = message
    if (method === undefined) {
      const pending = this.#pending.get(id)
      this.#pending.delete(id)
      if (message.error) {
        const { message: text, data } = message.error
        const detail = typeof data === 'string' ? `: ${data}` : ''
        pending?.reject(new NyqError(text + detail, data?.code, data))
      } else {
        pending?.resolve(message.result ?? {})
      }
    } else if (id !== undefined) {
      void this.#answer(message)
    } else if (method === 'session/update') {
      this.#turns.get(params.sessionId)?.[0]?.push(params.update)
      this.#options.onUpdate?.(params.sessionId, params.update)
    } else if (method === '_nyq/turn') {
      if (params.state !== 'accepted') return
      this.#turns.get(params.sessionId)?.find((t) => t.id === params.turnId)?.accept()
    } else if (method === '$/cancel_request') {
      this.#calls.get(params.requestId)?.abort()
    } else if (method === '_nyq/event') {
      this.#options.onEvent?.(params)
    }
  }

  async #answer({ id, method, params }: JsonObject): Promise<void> {
    const call = new AbortController()
    this.#calls.set(id, call)
    const { credentials, onQuestion } = this.#options
    let reply: JsonObject
    if (method === 'session/request_permission') reply = { result: { outcome: await this.#decide(params) } }
    else if (method === '_nyq/tool_call') reply = { result: await this.#callTool(params, call.signal) }
    else if (method === '_nyq/credentials' && credentials) {
      try {
        reply = { result: { apiKey: (await credentials(params as CredentialRequest)) ?? null } }
      } catch (error) {
        reply = { error: { code: -32603, message: String(error) } }
      }
    } else if (method === 'elicitation/create' && onQuestion) {
      const { sessionId, message, requestedSchema: schema, url } = params
      const content = await Promise.resolve()
        .then(() => onQuestion({ sessionId, message, schema, url }))
        .catch((error) => (console.error('nyq: onQuestion failed:', error), null))
      reply = { result: content ? { action: 'accept', content } : { action: 'decline' } }
    } else reply = { error: { code: -32601, message: `unsupported method ${method}` } }
    this.#calls.delete(id)
    try {
      this.send({ id, ...reply })
    } catch {
      // Closed while the callback ran: nobody is waiting.
    }
  }

  async #decide(params: JsonObject): Promise<JsonObject> {
    const options: PermissionOption[] = params.options ?? []
    let answer: boolean | string = false
    try {
      answer =
        (await this.#options.onPermission?.({
          sessionId: params.sessionId,
          title: params.toolCall?.title ?? '',
          tool: params.toolCall?.rawInput?.tool ?? '',
          detail: params.toolCall?.rawInput?.detail ?? '',
          toolCall: params.toolCall,
          options,
        })) ?? false
    } catch (error) {
      // A broken callback must not approve anything.
      console.error('nyq: onPermission failed:', error)
    }
    if (typeof answer === 'boolean') {
      const kind = answer ? 'allow_once' : 'reject_once'
      answer = options.find((o) => o.kind === kind)?.optionId ?? ''
    }
    return answer ? { outcome: 'selected', optionId: answer } : { outcome: 'cancelled' }
  }

  async #callTool({ name, arguments: args, sessionId, callId }: JsonObject, signal: AbortSignal): Promise<JsonObject> {
    const tool = this.#tools.get(name)
    if (!tool) return { content: `unknown tool ${name}`, isError: true }
    try {
      const context = this.#turns.get(sessionId)?.[0]?.context
      const value = await tool.run(args ?? {}, { sessionId, callId, context, signal })
      if (value instanceof ToolResult) {
        const { images = [], isError = false } = value.options
        const sent = images.map(({ mimeType, data }) => ({ mimeType, data: base64(data) }))
        return { content: value.text, isError, images: sent }
      }
      return { content: typeof value === 'string' ? value : (JSON.stringify(value) ?? ''), isError: false }
    } catch (error) {
      return { content: String(error), isError: true }
    }
  }
}

/** A conversation. nyq saves it; `agent.session({ resume: id })` reopens it. */
export class Session {
  /** @internal */
  constructor(
    readonly agent: Agent,
    readonly id: string,
    readonly cwd: string = agent.cwd,
    /** What differs from when the checkpoint was made: `model`, `tools`. */
    readonly checkpointMismatch: string[] = [],
  ) {}

  /** Send a message: text, an image, a resource, or a list of them. Iterate the
   * turn for events, or await `result()`. During another turn it waits. */
  prompt(input: Input, options: PromptOptions = {}): Turn {
    return new Turn(this, 'session/prompt', { prompt: blocks(input) }, options)
  }

  /** Put a message into the running turn. It cuts streamed text short and waits
   * for a running tool. Without a turn it is the next prompt. */
  async steer(input: Input, options: { messageId?: string } = {}): Promise<Steer> {
    const id = options.messageId ?? randomUUID()
    const { steered } = await this.#request('_nyq/steer', { messageId: id, prompt: blocks(input) })
    return steered ? { id } : { id, turn: this.prompt(input, options) }
  }

  /** Take a steering message back. `already_placed`: the model has it. */
  async withdraw(messageId: string): Promise<'withdrawn' | 'already_placed' | 'unknown'> {
    return (await this.#request('_nyq/withdraw', { messageId })).result
  }

  /** Interrupt the running turn; it ends with stop reason `cancelled`. Prompts
   * that wait stay; `turn.cancel()` cancels one of them. */
  cancel(): void {
    this.agent.send({ method: 'session/cancel', params: { sessionId: this.id } })
  }

  /** Go on with the turn an ended process or `yieldTurn` left open. The result
   * is `idle` when there is none. Error code `crash_loop`: three attempts in a
   * row ended with their process. */
  resume(options: Omit<PromptOptions, 'messageId'> = {}): Turn {
    return new Turn(this, '_nyq/resume', {}, options)
  }

  /** Stop the running turn at its next safe point, to `resume` it later. False
   * when no turn runs. */
  async yieldTurn(): Promise<boolean> {
    return (await this.#request('_nyq/yield', {})).running
  }

  /** Change the model, effort or fast mode from the next turn on. Returns all
   * of them as they are now. */
  async setModel(choice: ModelChoice): Promise<{ provider: string; model: string; effort?: string; fast: boolean }> {
    const { provider, model, effort, fast } = choice
    const now = await this.#request('_nyq/session', { provider, model, effort, fast })
    return { provider: now.provider, model: now.model, effort: now.effort ?? undefined, fast: now.fast }
  }

  /** The conversation as text to keep anywhere (up to 4 MiB) and give to
   * `agent.session({ checkpoint })`. Waits for a running turn. */
  async checkpoint(): Promise<string> {
    return (await this.#request('_nyq/checkpoint', {})).checkpoint
  }

  /** A new session that starts with this conversation. */
  async fork(options: SessionOptions = {}): Promise<Session> {
    return this.agent.session({ cwd: this.cwd, checkpoint: await this.checkpoint(), ...options })
  }

  /** See `agent.stream`. */
  stream(options: { after?: number; follow?: boolean; signal?: AbortSignal } = {}): AsyncGenerator<StreamEvent> {
    return this.agent.stream(this.id, options)
  }

  /** Cancel its turns and free it. The saved conversation stays. */
  async close(): Promise<void> {
    await this.#request('session/close', {})
  }

  #request(method: string, params: JsonObject): Promise<JsonObject> {
    return this.agent.request(method, { sessionId: this.id, ...params })
  }
}

/** An answer in progress. Every reader gets all events from the start. */
export class Turn implements AsyncIterable<AgentEvent> {
  /** @internal */
  readonly id = randomUUID()
  /** @internal */
  readonly context: unknown
  /** True once the prompt is saved, before the model answers; false when the
   * turn ended without that. */
  readonly accepted: Promise<boolean>
  #accept!: (saved: boolean) => void
  #events: AgentEvent[] = []
  #waiting: (() => void)[] = []
  #text = ''
  #ended = false
  #answer: Promise<TurnResult>
  #cancel: () => void

  /** @internal */
  constructor(session: Session, method: string, params: JsonObject, options: PromptOptions) {
    const { agent } = session
    const { messageId, signal, context } = options
    this.context = context
    this.accepted = new Promise((done) => (this.#accept = done))
    const names =
      method === 'session/prompt' ? { _meta: { nyq: { messageId, turnId: this.id } } } : { turnId: this.id }
    const { id, answer } = agent.begin(method, { sessionId: session.id, ...params, ...names }, this)
    this.#cancel = () => agent.send({ method: '$/cancel_request', params: { requestId: id } })
    const abort = () => {
      try {
        this.cancel()
      } catch {
        // Already closed.
      }
    }
    if (signal?.aborted) abort()
    else signal?.addEventListener('abort', abort, { once: true })
    this.#answer = answer
      .then((data) => {
        const { usage, limit, repeated = false, yielded = false, idle = false, unused = [], text } = data._meta?.nyq ?? {}
        const result = { text: this.#text || (text ?? ''), stopReason: data.stopReason as string }
        const full: TurnResult = { ...result, usage, limit, repeated, yielded, idle, unused }
        this.#emit([{ type: 'done', ...full, data }])
        return full
      })
      .finally(() => {
        signal?.removeEventListener('abort', abort)
        this.#ended = true
        this.#accept(false)
        this.#emit([])
      })
    // Reported by the iterator or result(), whichever is used.
    this.#answer.catch(() => {})
  }

  /** Cancel this turn alone, running or waiting. */
  cancel(): void {
    this.#cancel()
  }

  /** @internal */
  accept(): void {
    this.#accept(true)
  }

  /** @internal */
  push(data: JsonObject): void {
    const events = eventsOf(data)
    for (const e of events) if (e.type === 'text_delta') this.#text += e.delta
    this.#emit(events)
  }

  #emit(events: AgentEvent[]): void {
    this.#events.push(...events)
    for (const wake of this.#waiting.splice(0)) wake()
  }

  async *[Symbol.asyncIterator](): AsyncIterator<AgentEvent> {
    for (let at = 0; ; ) {
      if (at < this.#events.length) yield this.#events[at++]!
      else if (this.#ended) break
      else await new Promise<void>((wake) => this.#waiting.push(wake))
    }
    await this.#answer // Throws when the turn failed.
  }

  /** The events as lines of JSON, to return from a web route:
   * `new Response(turn.readable())`. A turn that fails ends with an event of
   * type `error`. A reader that leaves does not cancel the turn. */
  readable(): ReadableStream<Uint8Array> {
    const events = this[Symbol.asyncIterator]()
    const line = (value: unknown) => new TextEncoder().encode(JSON.stringify(value) + '\n')
    return new ReadableStream({
      async pull(controller) {
        try {
          const { value, done } = await events.next()
          if (done) return controller.close()
          // The raw message may hold more than a browser should see.
          const { data: _, ...event } = value
          controller.enqueue(line(event))
        } catch (error) {
          const code = error instanceof NyqError ? error.code : 'error'
          controller.enqueue(line({ type: 'error', code, message: 'The turn failed.' }))
          controller.close()
        }
      },
    })
  }

  /** The whole answer, once the turn is over. */
  result(): Promise<TurnResult> {
    return this.#answer
  }
}
