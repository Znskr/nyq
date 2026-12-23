// The nyq terminal in a web page.
//
//   cd libnyq/examples/terminal && npm install && node server.mjs [FOLDER]
//
// On Linux npm compiles node-pty, which needs Python, make and a C++ compiler.
//
// WARNING: whoever opens the page can do what you can do in a terminal. nyq runs
// commands, and `!command` in it runs without asking. This server listens on
// 127.0.0.1 and wants the secret address it prints. For more than yourself, put
// a real login and TLS in front, and give each person a container or virtual
// machine of their own with nothing in it that they may not have.
import { randomBytes, timingSafeEqual } from 'node:crypto'
import { readFileSync } from 'node:fs'
import { createServer } from 'node:http'
import { createRequire } from 'node:module'
import { resolve } from 'node:path'
import pty from 'node-pty'
import { WebSocketServer } from 'ws'

const folder = resolve(process.argv[2] ?? '.')
const program = process.env.NYQ ?? 'nyq'
const token = randomBytes(24).toString('base64url')
const sessions = new Set()

const find = createRequire(import.meta.url).resolve
const file = (path, type) => ({ type, data: readFileSync(path) })
const files = {
  '/': file(new URL('index.html', import.meta.url), 'text/html; charset=utf-8'),
  '/xterm.js': file(find('@xterm/xterm'), 'text/javascript'),
  '/fit.js': file(find('@xterm/addon-fit'), 'text/javascript'),
  '/xterm.css': file(find('@xterm/xterm/css/xterm.css'), 'text/css'),
}

const server = createServer((request, response) => {
  const found = files[new URL(request.url, 'http://localhost').pathname]
  if (!found) return response.writeHead(404).end()
  response.writeHead(200, { 'Content-Type': found.type, 'Referrer-Policy': 'no-referrer' }).end(found.data)
})

/** The page sends the token of its address, and must be the page we served. */
function allowed(request) {
  const { host, origin } = request.headers
  if (host !== address() || origin !== `http://${host}`) return false
  const given = Buffer.from(new URL(request.url, 'http://localhost').searchParams.get('token') ?? '')
  return given.length === token.length && timingSafeEqual(given, Buffer.from(token))
}

const sockets = new WebSocketServer({ noServer: true, maxPayload: 1024 * 1024 })
server.on('upgrade', (request, socket, head) => {
  if (!allowed(request)) return socket.end('HTTP/1.1 403 Forbidden\r\n\r\n')
  sockets.handleUpgrade(request, socket, head, open)
})

const size = (value, most) => Math.min(Math.max(Math.trunc(value) || 1, 1), most)

function open(socket) {
  const terminal = pty.spawn(program, [], { name: 'xterm-256color', cols: 80, rows: 24, cwd: folder })
  sessions.add(terminal)
  terminal.onData((data) => {
    socket.send(data)
    // A page that reads slower than nyq writes holds it back.
    if (socket.bufferedAmount > 4 * 1024 * 1024) {
      terminal.pause()
      const wait = setInterval(() => {
        if (socket.bufferedAmount > 1024 * 1024 && socket.readyState === socket.OPEN) return
        clearInterval(wait)
        terminal.resume()
      }, 50)
    }
  })
  terminal.onExit(() => {
    sessions.delete(terminal)
    socket.close()
  })
  socket.on('message', (text) => {
    try {
      const { input, cols, rows } = JSON.parse(text)
      if (typeof input === 'string') terminal.write(input)
      else terminal.resize(size(cols, 1000), size(rows, 1000))
    } catch {
      socket.close()
    }
  })
  // The conversation is saved: `nyq -c` goes on with it.
  socket.on('close', () => sessions.has(terminal) && terminal.kill())
}

const address = () => `127.0.0.1:${server.address().port}`
server.listen(Number(process.env.PORT ?? 8081), '127.0.0.1', () => {
  // After the #, the token does not reach logs or other sites.
  console.log(`nyq in ${folder}\nhttp://${address()}/#${token}`)
})
process.once('exit', () => sessions.forEach((terminal) => terminal.kill()))
for (const signal of ['SIGINT', 'SIGTERM']) process.once(signal, () => process.exit())
