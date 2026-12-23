// Run with NYQ_LIBRARY=path/to/libnyq_ffi.so npm test
import assert from 'node:assert/strict'
import { spawn } from 'node:child_process'
import { existsSync, mkdtempSync, readFileSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { after, afterEach, before, beforeEach, test } from 'node:test'
import { createAgent, NyqError } from '../dist/index.js'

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
  assert.throws(() => session.prompt('hi'), /already answering/)
  for await (const event of turn) if (event.type === 'text_delta') session.cancel()
  assert.equal((await turn.result()).stopReason, 'cancelled')
})

test('reports errors, and closing twice is fine', async () => {
  await assert.rejects(start({ permissionMode: 'never' }), NyqError)
  const a = await start()
  await assert.rejects(createAgent({ sandbox: 'off' }), /already running/)
  await a.close()
  await a.close()
  await assert.rejects(a.session(), NyqError)
})
