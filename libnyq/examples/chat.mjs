// A chat in the terminal.
//
//   (cd libnyq/typescript && npm install && npm run build)
//   node libnyq/examples/chat.mjs [FOLDER]
//
// Ctrl+C stops an answer; an empty line leaves.
import { createInterface } from 'node:readline/promises'
import { createAgent } from '../typescript/dist/index.js'

const terminal = createInterface({ input: process.stdin, output: process.stdout })
const lines = terminal[Symbol.asyncIterator]()
const ask = async (question) => {
  process.stdout.write(question)
  return ((await lines.next()).value ?? '').trim()
}

let turn
terminal.on('SIGINT', () => (turn ? turn.cancel() : terminal.close()))

const agent = await createAgent({
  cwd: process.argv[2],
  async onPermission({ tool, detail }) {
    console.log(`\n[${tool}] ${detail}`)
    return (await ask('Allow? [y/N] ')).toLowerCase() === 'y'
  },
})
const session = await agent.session()
for (let text; (text = await ask('> ')); ) {
  turn = session.prompt(text)
  try {
    for await (const event of turn) {
      if (event.type === 'text_delta') process.stdout.write(event.delta)
      if (event.type === 'tool_start') console.log(`\n- ${event.name} ${JSON.stringify(event.input)}`)
      if (event.type === 'notice') console.log(`\n(${event.text})`)
      if (event.type === 'done' && event.usage) {
        console.log(`\n[${event.usage.inputTokens} in, ${event.usage.outputTokens} out]`)
      }
    }
  } catch (error) {
    console.log(`\n${error.message} (${error.code})`)
  }
  turn = undefined
}
terminal.close()
await agent.close()
