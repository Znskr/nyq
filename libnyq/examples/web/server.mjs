// A chat in a web page, with the agent and its key on the server.
//
//   (cd libnyq/typescript && npm install && npm run build)
//   node libnyq/examples/web/server.mjs        # http://127.0.0.1:8080
//
// The agent has only the tool below: no shell and no files. Each browser gets
// its own conversation, known by a cookie. That is not a login: before you let
// others reach this, add one, and a limit on what each person may spend.
import { randomUUID } from 'node:crypto'
import { mkdirSync, readFileSync } from 'node:fs'
import { createServer } from 'node:http'
import { homedir } from 'node:os'
import { join } from 'node:path'
import { createAgent } from '../../typescript/dist/index.js'

const page = readFileSync(new URL('index.html', import.meta.url))
const home = process.env.NYQ_HOME ?? join(homedir(), '.nyq-web-example')
const work = join(home, 'empty')
mkdirSync(work, { recursive: true })

const agent = await createAgent({
  home,
  cwd: work,
  provider: process.env.NYQ_PROVIDER,
  model: process.env.NYQ_MODEL,
  sandbox: 'off', // Nothing here runs commands.
  builtinTools: false,
  streamLog: true,
  instructions: 'You answer visitors of a web page. Keep answers short.',
  tools: [{ name: 'clock', description: 'The time now, in UTC', readOnly: true, run: () => new Date().toISOString() }],
})

/** The conversation of each cookie. Keep this in a database to survive a restart. */
const sessions = new Map()

function visitor(request, response) {
  let id = /(?:^|; )visitor=([\w-]+)/.exec(request.headers.cookie ?? '')?.[1]
  if (!id || !sessions.has(id)) {
    id = randomUUID()
    sessions.set(id, agent.session())
    response.setHeader('Set-Cookie', `visitor=${id}; HttpOnly; SameSite=Strict; Path=/`)
  }
  return sessions.get(id)
}

async function body(request) {
  let text = ''
  for await (const chunk of request.setEncoding('utf8')) {
    text += chunk
    if (text.length > 100_000) throw new Error('too large')
  }
  return JSON.parse(text)
}

/** What the page needs of an event, and nothing about the server. */
function shown({ seq, type, delta, text, name, isError, data }) {
  if (type === 'turn_started') return { seq, type, text: data.text }
  if (type === 'done') return { seq, type, reason: data.reason }
  if (type === 'text_delta') return { seq, type, delta }
  if (type === 'tool_start') return { seq, type, name }
  if (type === 'tool_end') return { seq, type, name, isError }
  if (type === 'user_message') return { seq, type, text }
}

/** Everything after the cursor, then new events until the page goes away. */
async function events(session, after, response) {
  const gone = new AbortController()
  response.on('close', () => gone.abort())
  response.writeHead(200, { 'Content-Type': 'application/x-ndjson', 'Cache-Control': 'no-store' })
  response.flushHeaders()
  for await (const event of session.stream({ after, signal: gone.signal })) {
    const line = shown(event)
    if (line) response.write(JSON.stringify(line) + '\n')
  }
  response.end()
}

const server = createServer(async (request, response) => {
  const url = new URL(request.url, 'http://localhost')
  const route = `${request.method} ${url.pathname}`
  try {
    if (route === 'GET /') {
      await visitor(request, response)
      response.setHeader('Content-Security-Policy', "default-src 'self' 'unsafe-inline'")
      response.setHeader('Content-Type', 'text/html; charset=utf-8')
      return response.end(page)
    }
    if (route === 'GET /events') {
      const session = await visitor(request, response)
      return await events(session, Number(url.searchParams.get('after')) || 0, response)
    }
    if (route === 'POST /prompt') {
      const session = await visitor(request, response)
      const { text, messageId } = await body(request)
      if (typeof text !== 'string' || typeof messageId !== 'string') throw new Error('bad request')
      // Sent twice, a message still runs once. During an answer it steers.
      const { turn } = await session.steer(text, { messageId })
      if (turn && !(await turn.accepted)) await turn.result()
      return response.writeHead(204).end()
    }
    if (route === 'POST /stop') {
      ;(await visitor(request, response)).cancel()
      return response.writeHead(204).end()
    }
    response.writeHead(404).end()
  } catch (error) {
    console.error(error)
    if (!response.headersSent) response.writeHead(400)
    response.end()
  }
})
server.listen(Number(process.env.PORT ?? 8080), '127.0.0.1', () => {
  console.log(`http://127.0.0.1:${server.address().port}`)
})

// Stop at a safe point; the conversations stay in `home`.
process.once('SIGTERM', async () => {
  await agent.handOff({ within: 5000 })
  process.exit()
})
