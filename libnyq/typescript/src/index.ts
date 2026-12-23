import { resolve } from 'node:path'
import { native } from './native.js'

export type Json = null | boolean | number | string | Json[] | { [key: string]: Json }
export type JsonObject = Record<string, any>

export class NyqError extends Error {
  override name = 'NyqError'
}

/** A function of yours the model can call. */
export interface Tool {
  name: string
  description: string
  /** JSON Schema object for the arguments. */
  inputSchema?: JsonObject
  /** Ask for permission before each call. */
  needsApproval?: boolean
  run(args: any): unknown | Promise<unknown>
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

export interface AgentOptions {
  provider?: string
  model?: string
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
  systemPrompt?: string
  tools?: Tool[]
  /** Answer true, false or an option's id. Without it every request is refused. */
  onPermission?(request: PermissionRequest): boolean | string | Promise<boolean | string>
}

export type AgentEvent =
  | { type: 'text_delta'; delta: string; data: JsonObject }
  | { type: 'thinking_delta'; delta: string; data: JsonObject }
  /** A status message from nyq, not from the model. */
  | { type: 'notice'; text: string; data: JsonObject }
  | { type: 'tool_call'; data: JsonObject }
  | { type: 'tool_update'; data: JsonObject }
  | { type: 'done'; text: string; stopReason: string; data: JsonObject }
  /** Any other ACP session update; `data.sessionUpdate` names it. */
  | { type: 'update'; data: JsonObject }

export interface TurnResult {
  text: string
  /**
   * `end_turn`, `cancelled`, `max_tokens` (the reply kept reaching the output
   * limit), `max_turn_requests` (a step, time or cost limit) or `refusal`.
   */
  stopReason: string
}

interface Pending {
  resolve(result: JsonObject): void
  reject(error: Error): void
}

export function version(): string {
  return native().version()
}

/** Start the agent. One runs per process at a time; open sessions on it. */
export async function createAgent(options: AgentOptions = {}): Promise<Agent> {
  const agent = new Agent(options)
  try {
    await agent.request('initialize', { protocolVersion: 1, clientCapabilities: {} })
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
  #turns = new Map<string, Turn>()
  #tools: Map<string, Tool>
  #onPermission: AgentOptions['onPermission']

  /** @internal Use createAgent. */
  constructor(options: AgentOptions) {
    const { tools = [], onPermission, cwd, ...rest } = options
    this.cwd = resolve(cwd ?? '.')
    this.#tools = new Map(tools.map((t) => [t.name, t]))
    this.#onPermission = onPermission
    const config = {
      ...rest,
      cwd: this.cwd,
      tools: tools.map(({ run: _, ...spec }) => spec),
    }
    this.#engine = native().start(JSON.stringify(config))
    if (!this.#engine) throw new NyqError(native().lastError() ?? 'nyq did not start')
    this.#read()
  }

  /** Start a conversation, or resume a saved one by id. */
  async session(options: { cwd?: string; resume?: string } = {}): Promise<Session> {
    const params = { cwd: options.cwd ? resolve(options.cwd) : this.cwd, mcpServers: [] }
    if (options.resume) {
      await this.request('session/resume', { ...params, sessionId: options.resume })
      return new Session(this, options.resume)
    }
    return new Session(this, (await this.request('session/new', params)).sessionId)
  }

  /** Cancel running turns and stop the engine. The process stays alive until then. */
  close(): Promise<void> {
    return new Promise((done, fail) => native().close.async(this.#engine, (e) => (e ? fail(e) : done())))
  }

  [Symbol.asyncDispose](): Promise<void> {
    return this.close()
  }

  /** @internal Send a raw ACP request. */
  request(method: string, params: JsonObject): Promise<JsonObject> {
    return new Promise((resolve, reject) => {
      const id = ++this.#nextId
      this.#pending.set(id, { resolve, reject })
      try {
        this.send({ id, method, params })
      } catch (error) {
        this.#pending.delete(id)
        reject(error)
      }
    })
  }

  /** @internal */
  send(message: JsonObject): void {
    if (native().send(this.#engine, JSON.stringify({ jsonrpc: '2.0', ...message })) !== 0) {
      throw new NyqError(native().lastError() ?? 'nyq is closed')
    }
  }

  /** @internal */
  startTurn(id: string, turn: Turn): void {
    if (this.#turns.has(id)) throw new NyqError('this session is already answering a prompt')
    this.#turns.set(id, turn)
  }

  /** @internal */
  endTurn(id: string): void {
    this.#turns.delete(id)
  }

  #read(): void {
    native().recv.async(this.#engine, 1000, (error, text) => {
      if (text) this.#dispatch(JSON.parse(text))
      if (text || (!error && native().isOpen(this.#engine))) return this.#read()
      const closed = error ?? new NyqError('nyq is closed')
      for (const p of this.#pending.values()) p.reject(closed)
      this.#pending.clear()
    })
  }

  #dispatch(message: JsonObject): void {
    if (message.method === undefined) {
      const pending = this.#pending.get(message.id)
      this.#pending.delete(message.id)
      if (message.error) {
        const { message: text, data } = message.error
        pending?.reject(new NyqError(data ? `${text}: ${typeof data === 'string' ? data : JSON.stringify(data)}` : text))
      } else {
        pending?.resolve(message.result ?? {})
      }
    } else if (message.id !== undefined) {
      void this.#answer(message)
    } else if (message.method === 'session/update') {
      this.#turns.get(message.params.sessionId)?.push(message.params.update)
    }
  }

  async #answer({ id, method, params }: JsonObject): Promise<void> {
    let reply: JsonObject
    if (method === 'session/request_permission') reply = { result: { outcome: await this.#decide(params) } }
    else if (method === '_nyq/tool_call') reply = { result: await this.#callTool(params) }
    else reply = { error: { code: -32601, message: `unsupported method ${method}` } }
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
        (await this.#onPermission?.({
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

  async #callTool({ name, arguments: args }: JsonObject): Promise<JsonObject> {
    const tool = this.#tools.get(name)
    if (!tool) return { content: `unknown tool ${name}`, isError: true }
    try {
      const value = await tool.run(args ?? {})
      return { content: typeof value === 'string' ? value : (JSON.stringify(value) ?? ''), isError: false }
    } catch (error) {
      return { content: String(error), isError: true }
    }
  }
}

/** A conversation. nyq saves it; `agent.session({ resume: id })` reopens it. */
export class Session {
  constructor(
    readonly agent: Agent,
    readonly id: string,
  ) {}

  /** Send a message. Iterate the turn for events, or await `result()`. */
  prompt(text: string): Turn {
    return new Turn(this, text)
  }

  /** Interrupt the running turn; it ends with stop reason `cancelled`. */
  cancel(): void {
    this.agent.send({ method: 'session/cancel', params: { sessionId: this.id } })
  }
}

export class Turn implements AsyncIterable<AgentEvent> {
  #events: AgentEvent[] = []
  #wake: (() => void) | undefined
  #text = ''
  #ended = false
  #answer: Promise<TurnResult>

  /** @internal */
  constructor(session: Session, text: string) {
    const { agent, id } = session
    agent.startTurn(id, this)
    this.#answer = agent
      .request('session/prompt', { sessionId: id, prompt: [{ type: 'text', text }] })
      .then((data) => {
        const result = { text: this.#text, stopReason: data.stopReason as string }
        this.#emit({ type: 'done', ...result, data })
        return result
      })
      .finally(() => {
        agent.endTurn(id)
        this.#ended = true
        this.#wake?.()
      })
    // Reported by the iterator or result(), whichever is used.
    this.#answer.catch(() => {})
  }

  /** @internal */
  push(data: JsonObject): void {
    const delta: string = data.content?.text ?? ''
    switch (data.sessionUpdate) {
      case 'agent_message_chunk':
        this.#text += delta
        return this.#emit({ type: 'text_delta', delta, data })
      case 'agent_thought_chunk':
        if (data._meta?.nyq?.notice) return this.#emit({ type: 'notice', text: delta, data })
        return this.#emit({ type: 'thinking_delta', delta, data })
      case 'tool_call':
        return this.#emit({ type: 'tool_call', data })
      case 'tool_call_update':
        return this.#emit({ type: 'tool_update', data })
      default:
        return this.#emit({ type: 'update', data })
    }
  }

  #emit(event: AgentEvent): void {
    this.#events.push(event)
    this.#wake?.()
  }

  async *[Symbol.asyncIterator](): AsyncIterator<AgentEvent> {
    for (;;) {
      const event = this.#events.shift()
      if (event) yield event
      else if (this.#ended) break
      else await new Promise<void>((wake) => (this.#wake = wake))
    }
    await this.#answer // Throws when the turn failed.
  }

  /** The whole answer, once the turn is over. */
  result(): Promise<TurnResult> {
    return this.#answer
  }
}
