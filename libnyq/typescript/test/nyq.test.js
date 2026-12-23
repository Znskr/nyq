// Run with NYQ_LIBRARY=path/to/libnyq_ffi.so npm test
import assert from 'node:assert/strict'
import { spawn } from 'node:child_process'
import { randomUUID } from 'node:crypto'
import { existsSync, mkdtempSync, readFileSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { after, afterEach, before, beforeEach, test } from 'node:test'
import { check, createAgent, NyqError, ToolResult, version } from '../dist/index.js'

let server, dir, agent

before(async () => {
  server = spawn('python3', [new URL('../../python/tests/stub.py', import.meta.url).pathname], {
    stdio: ['pipe', 'pipe', 'inherit'],
  })
  const port = await new Promise((resolve) => server.stdout.once('data', (d) => resolve(String(d).trim())))
  process.env.NYQ_BASE_URL = `http://127.0.0.1:${port}/v1`
})
after(() => server.stdin.end())
beforeEach(() => (dir = mkdtempSync(join(tmpdir(), 'nyq-'))))
afterEach(async () => {
  await agent?.close()
  agent = undefined
  rmSync(dir, { recursive: true, force: true })
})

async function start(options = {}) {
  agent = await createAgent({
    provider: 'openai', model: 'stub', sandbox: 'off', cwd: dir, home: join(dir, 'home'), ...options,
  })
  return agent
}

test('streams an answer and keeps the conversation', async () => {
  const session = await (await start()).session()
  let text = ''
  let last
  for await (const event of session.prompt('hi')) {
    if (event.type === 'text_delta') text += event.delta
    last = event
  }
  assert.equal(text, 'Hello from the stub.')
  assert.equal(last.type, 'done')
  assert.equal(last.stopReason, 'end_turn')
  assert.equal((await session.prompt('again').result()).text, text)
})

test('calls a JavaScript tool', async () => {
  const tools = [{ name: 'add', description: 'Add two numbers', run: async ({ a, b }) => a + b }]
  const session = await (await start({ tools })).session()
  assert.match((await session.prompt('use the tool').result()).text, /The tool said: 5/)
})

test('asks for permission', async () => {
  let asked = 0
  let answer = false
  const session = await (await start({ onPermission: () => (asked++, answer) })).session()
  await session.prompt('write').result()
  assert.equal(existsSync(join(dir, 'made.txt')), false)
  answer = true
  await session.prompt('write').result()
  assert.equal(readFileSync(join(dir, 'made.txt'), 'utf8'), 'made\n')
  assert.equal(asked, 2)
})

test('an unfinished answer says so', async () => {
  const session = await (await start()).session()
  const notices = []
  const turn = session.prompt('cut')
  for await (const event of turn) if (event.type === 'notice') notices.push(event.text)
  assert.match(notices[0], /output limit/)
  assert.equal((await turn.result()).stopReason, 'max_tokens')
  assert.equal((await session.prompt('filtered').result()).stopReason, 'refusal')
})

test('cancels a turn', async () => {
  const session = await (await start()).session()
  const turn = session.prompt('slow')
  const dropped = session.prompt('slow')
  const stop = new AbortController()
  const aborted = session.prompt('slow', { signal: stop.signal })
  const last = session.prompt('hi')
  dropped.cancel()
  stop.abort()
  assert.equal((await dropped.result()).stopReason, 'cancelled')
  assert.equal((await aborted.result()).stopReason, 'cancelled')
  for await (const event of turn) {
    if (event.type === 'text_delta') {
      session.cancel()
      break
    }
  }
  assert.equal((await turn.result()).stopReason, 'cancelled')
  assert.equal((await last.result()).text, 'Hello from the stub.')
})

test('a result has usage and every reader gets all events', async () => {
  const turn = (await (await start()).session()).prompt('hi')
  assert.equal(await turn.accepted, true)
  const { usage } = await turn.result()
  assert.deepEqual([usage.inputTokens, usage.outputTokens], [12, 3])
  const read = async () => {
    const types = []
    for await (const event of turn) types.push(event.type)
    return types
  }
  const [one, two] = await Promise.all([read(), read()])
  assert.deepEqual(one, two)
  const lines = (await new Response(turn.readable()).text()).trim().split('\n').map((l) => JSON.parse(l))
  assert.deepEqual(lines.map((e) => e.type), one)
  assert.equal(lines.at(-1).text, 'Hello from the stub.')
})

test('steers a turn', async () => {
  const session = await (await start()).session()
  const turn = session.prompt('slow')
  let steer
  const placed = []
  for await (const event of turn) {
    if (event.type === 'text_delta') steer ??= await session.steer('system has nyq')
    if (event.type === 'user_message') placed.push([event.id, event.text])
  }
  assert.match((await turn.result()).text, /yes$/)
  assert.deepEqual(placed, [[steer.id, 'system has nyq']])
  assert.equal(await session.withdraw(steer.id), 'already_placed')
  assert.equal((await (await session.steer('hi')).turn.result()).text, 'Hello from the stub.')
})

test('a message id runs once', async () => {
  const session = await (await start()).session()
  assert.equal((await session.prompt('hi', { messageId: 'm1' }).result()).repeated, false)
  const again = await session.prompt('hi', { messageId: 'm1' }).result()
  assert.deepEqual([again.repeated, again.text], [true, 'Hello from the stub.'])
})

const PNG = Buffer.from(
  'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==',
  'base64',
)

test('tools get a context, return images and hear of a cancel', async () => {
  let entered
  const running = new Promise((resolve) => (entered = resolve))
  const seen = []
  const run = async (args, { context, signal, sessionId }) => {
    seen.push([args, context, sessionId])
    if (context === 'wait') {
      entered()
      await new Promise((stop) => signal.addEventListener('abort', stop))
      seen.push('stopped')
    }
    return new ToolResult('5', { images: [{ mimeType: 'image/png', data: PNG }] })
  }
  const session = await (await start({ tools: [{ name: 'add', description: 'Add', readOnly: true, run }] })).session()
  const turn = session.prompt('use the tool', { context: 'mine' })
  const events = []
  for await (const event of turn) events.push(event)
  assert.equal(events.at(-1).text, 'I see 1 image(s).')
  const begin = events.find((e) => e.type === 'tool_start')
  const end = events.find((e) => e.type === 'tool_end')
  assert.deepEqual([begin.name, begin.input, begin.id], ['add', { a: 2, b: 3 }, end.id])
  assert.deepEqual([end.text, end.isError], ['5', false])
  const waiting = session.prompt('use the tool', { context: 'wait' })
  await running
  waiting.cancel()
  assert.equal((await waiting.result()).stopReason, 'cancelled')
  while (seen.length < 3) await new Promise((r) => setTimeout(r, 10))
  assert.deepEqual(seen, [[{ a: 2, b: 3 }, 'mine', session.id], [{ a: 2, b: 3 }, 'wait', session.id], 'stopped'])
})

test('prompts carry images and resources', async () => {
  const session = await (await start()).session()
  const image = { type: 'image', mimeType: 'image/png', data: PNG, source: 'app://1' }
  const notes = { type: 'resource', uri: 'app://notes', text: 'some notes' }
  assert.equal((await session.prompt(['look', image, notes]).result()).text, 'I see 1 image(s).')
  const wrong = session.prompt({ ...image, mimeType: 'image/gif' })
  await assert.rejects(wrong.result(), { code: 'invalid_image' })
})

test('keys and endpoints in code', async () => {
  const baseUrl = process.env.NYQ_BASE_URL
  const key = async (options) => {
    const session = await (await start(options)).session()
    const { text } = await session.prompt('what key').result()
    return [text, session.id]
  }
  const own = { id: 'mine', baseUrl, apiKey: 'k-own', models: { stub: { contextWindow: 50000 } } }
  assert.equal((await key({ provider: 'mine', providers: [own] }))[0], 'Key: k-own')
  const listed = (await agent.models()).find((m) => m.provider === 'mine')
  assert.deepEqual([listed.id, listed.contextWindow], ['stub', 50000])
  await agent.close()
  assert.equal((await key({ baseUrl, apiKey: 'k-one' }))[0], 'Key: k-one')
  await agent.close()
  const asked = []
  const [text, id] = await key({ baseUrl, credentials: (r) => (asked.push(r), `k-${r.sessionId}`) })
  assert.equal(text, `Key: k-${id}`)
  assert.deepEqual([asked[0].provider, asked[0].model], ['openai', 'stub'])
  await agent.close()
  const refuse = () => { throw new Error('no key today') }
  await assert.rejects(key({ baseUrl, credentials: refuse }), { code: 'auth', message: /no key today/ })
})

test('only what the program gives', async () => {
  const skills = [{ name: 'tone', description: 'How we write', instructions: 'Be kind.' }]
  const tools = [{ name: 'add', description: 'Add', run: () => '5' }]
  await start({ tools, skills, builtinTools: ['grep'], instructions: 'WORD-ONE', effort: 'high' })
  const session = await agent.session({ instructions: ['WORD-TWO'] })
  const ask = async (text) => (await session.prompt(text).result()).text
  assert.deepEqual((await ask('what tools')).split(' ').slice(1).sort(), ['add', 'grep', 'skill'])
  assert.equal(await ask('what effort'), 'Effort: high')
  assert.equal((await session.setModel({ effort: 'low' })).effort, 'low')
  assert.equal(await ask('what effort'), 'Effort: low')
  for (const word of ['WORD-ONE', 'WORD-TWO', 'tone']) assert.equal(await ask(`system has ${word} ?`), 'yes', word)
})

test('hands a turn off and goes on with it', async () => {
  let entered, leave
  const running = new Promise((resolve) => (entered = resolve))
  const held = new Promise((resolve) => (leave = resolve))
  const tools = [{ name: 'add', description: 'Add', run: () => (entered(), held) }]
  await start({ tools })
  const session = await agent.session({ id: randomUUID() })
  const turn = session.prompt('use the tool')
  await running
  const off = agent.handOff()
  setTimeout(leave, 50, '5')
  await off
  assert.equal((await turn.result()).yielded, true)
  assert.throws(() => session.prompt('hi'), { code: 'closed' })
  const resumed = await (await start({ tools })).session({ resume: session.id })
  assert.equal((await resumed.resume().result()).text, 'The tool said: 5')
  assert.equal((await resumed.resume().result()).idle, true)
})

test('close can wait for turns', async () => {
  const run = () => new Promise((done) => setTimeout(done, 50, '5'))
  await start({ tools: [{ name: 'add', description: 'Add', run }] })
  const turn = (await agent.session()).prompt('use the tool')
  await agent.close({ drain: 30_000 })
  assert.equal((await turn.result()).text, 'The tool said: 5')
})

test('forks a conversation', async () => {
  const session = await (await start()).session()
  await session.prompt('hi').result()
  const fork = await session.fork()
  assert.notEqual(fork.id, session.id)
  assert.deepEqual(fork.checkpointMismatch, [])
  assert.equal((await fork.prompt('hi').result()).stopReason, 'end_turn')
  await assert.rejects(agent.session({ checkpoint: '{}' }), { code: 'invalid_checkpoint' })
})

test('stored events and diagnostics', async () => {
  const records = []
  const updates = []
  await start({ streamLog: true, onEvent: (e) => records.push(e), onUpdate: (id) => updates.push(id) })
  const session = await agent.session()
  await session.prompt('hi', { messageId: 'm1' }).result()
  const events = []
  for await (const event of session.stream({ follow: false })) events.push(event)
  assert.deepEqual([events[0].type, events.at(-1).type], ['turn_started', 'done'])
  assert.equal(events[0].data.messageId, 'm1')
  const text = events.filter((e) => e.type === 'text_delta').map((e) => e.delta).join('')
  assert.equal(text, 'Hello from the stub.')
  const live = session.stream({ after: events.at(-1).seq })
  const turn = session.prompt('again')
  assert.equal((await live.next()).value.type, 'turn_started')
  await turn.result()
  const kinds = records.filter((r) => r.sessionId === session.id).map((r) => r.kind)
  for (const kind of ['turn_start', 'model_request', 'model_response', 'turn_end']) assert.ok(kinds.includes(kind), kind)
  assert.ok(updates.includes(session.id))
  assert.ok((await agent.sessions()).some((s) => s.sessionId === session.id))
})

test('MCP servers and their questions', async () => {
  const script = new URL('../../python/tests/mcp_server.py', import.meta.url).pathname
  const demo = { command: 'python3', args: [script], trusted: true }
  const asked = []
  const onQuestion = (q) => (asked.push(q), { name: 'Ada' })
  const session = await (await start({ mcpServers: { demo }, onQuestion, onPermission: () => true })).session()
  assert.match((await session.prompt('call mcp__demo__greet').result()).text, /Hello Ada/)
  assert.ok(asked[0].schema.properties.name)
})

test('checks a config', () => {
  assert.deepEqual([check({ sandbox: 'off' }).ok, check({ sandbox: 'off' }).version], [true, version()])
  assert.equal(check({ sandbox: 'off', providers: [{ id: 'x' }] }).error.code, 'bad_config')
})

test('reports errors, and closing twice is fine', async () => {
  await assert.rejects(start({ permissionMode: 'never' }), NyqError)
  const a = await start()
  await assert.rejects(createAgent({ sandbox: 'off' }), { code: 'already_running' })
  await a.close()
  await a.close()
  await assert.rejects(a.session(), NyqError)
})
