package com.zalthar.nyq

import java.io.File
import java.nio.file.Files
import kotlin.test.AfterTest
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFailsWith
import kotlin.test.assertFalse
import kotlin.test.assertTrue
import kotlin.time.Duration.Companion.seconds
import java.util.Base64
import java.util.UUID
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.awaitCancellation
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.flow.toList
import kotlinx.coroutines.runBlocking
import org.json.JSONObject

private const val HELLO = "Hello from the stub."
private val PNG = Base64.getDecoder().decode(
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==",
)

/** Needs the stub server (../python/tests/stub.py) at NYQ_BASE_URL. */
class NyqTest {
    private val dir: File = Files.createTempDirectory("nyq").toFile()
    private var agent: Agent? = null

    @AfterTest
    fun close() {
        agent?.close()
        dir.deleteRecursively()
    }

    private suspend fun start(options: Options = Options()): Agent = Agent.start(
        options.copy(
            model = "stub", sandbox = "off",
            cwd = dir.path, home = File(dir, "home").path, provider = options.provider ?: "openai",
        ),
    ).also { agent = it }

    @Test
    fun streamsAnAnswer() = runBlocking {
        val session = start().session()
        val events = session.prompt("hi").toList()
        val text = events.filterIsInstance<Event.TextDelta>().joinToString("") { it.text }
        assertEquals("Hello from the stub.", text)
        assertEquals(Event.Done(TurnResult(text, "end_turn", Usage(12, 3))), events.last())
        assertEquals(text, session.ask("again").text)
    }

    @Test
    fun callsAKotlinTool() = runBlocking {
        val add = Tool("add", "Add two numbers") { (it.getInt("a") + it.getInt("b")).toString() }
        val result = start(Options(tools = listOf(add))).session().ask("use the tool")
        assertTrue("The tool said: 5" in result.text, result.text)
    }

    @Test
    fun asksForPermission() = runBlocking {
        var answer: PermissionAnswer = PermissionAnswer.Reject
        val session = start(Options(onPermission = { answer })).session()
        session.ask("write")
        assertFalse(File(dir, "made.txt").exists())
        answer = PermissionAnswer.Allow
        session.ask("write")
        assertEquals("made\n", File(dir, "made.txt").readText())
    }

    @Test
    fun promptsQueueAndAreCancelledAlone() = runBlocking {
        val session = start().session()
        val turn = session.prompt("slow")
        val dropped = session.prompt("slow")
        val last = session.prompt("hi")
        dropped.cancel()
        assertEquals("cancelled", dropped.result().stopReason)
        turn.first { it is Event.TextDelta }
        session.cancel()
        assertEquals("cancelled", turn.result().stopReason)
        assertEquals(HELLO, last.result().text)
    }

    @Test
    fun everyCollectorGetsAllEvents() = runBlocking {
        val turn = start().session().prompt("hi")
        assertTrue(turn.accepted())
        turn.result()
        val events = turn.toList()
        assertEquals(events, turn.toList())
        assertEquals(HELLO, events.filterIsInstance<Event.TextDelta>().joinToString("") { it.text })
    }

    @Test
    fun steersATurn() = runBlocking {
        val session = start().session()
        val turn = session.prompt("slow")
        turn.first { it is Event.TextDelta }
        val steer = session.steer("system has nyq")
        assertEquals(null, steer.turn)
        assertTrue(turn.result().text.endsWith("yes"), turn.result().text)
        val placed = turn.toList().filterIsInstance<Event.UserMessage>()
        assertEquals(listOf(Event.UserMessage(steer.id, "system has nyq")), placed)
        assertEquals("already_placed", session.withdraw(steer.id))
        assertEquals(HELLO, session.steer("hi").turn!!.result().text)
    }

    @Test
    fun aMessageIdRunsOnce() = runBlocking {
        val session = start().session()
        assertFalse(session.prompt("hi", messageId = "m1").result().repeated)
        val again = session.prompt("hi", messageId = "m1").result()
        assertEquals(true to HELLO, again.repeated to again.text)
    }

    @Test
    fun toolsGetAContextReturnImagesAndHearOfACancel() = runBlocking {
        val entered = CompletableDeferred<Unit>()
        val stopped = CompletableDeferred<Unit>()
        val add = Tool("add", "Add", readOnly = true) {
            if (context == "wait") {
                entered.complete(Unit)
                try { awaitCancellation() } finally { stopped.complete(Unit) }
            }
            ToolResult("5", listOf(Image(PNG)))
        }
        val session = start(Options(tools = listOf(add))).session()
        val turn = session.prompt("use the tool", context = "mine")
        assertEquals("I see 1 image(s).", turn.result().text)
        val events = turn.toList()
        val begin = events.filterIsInstance<Event.ToolStart>().single()
        val end = events.filterIsInstance<Event.ToolEnd>().single()
        assertEquals(Triple("add", 2, end.id), Triple(begin.name, (begin.input as JSONObject).getInt("a"), begin.id))
        assertEquals("5" to false, end.text to end.isError)
        val waiting = session.prompt("use the tool", context = "wait")
        entered.await()
        waiting.cancel()
        assertEquals("cancelled", waiting.result().stopReason)
        stopped.await()
    }

    @Test
    fun promptsCarryImagesAndResources() {
        runBlocking {
            val session = start().session()
            val image = Image(PNG, source = "app://1")
            val turn = session.prompt(Part.Text("look"), image, Part.Resource("app://notes", "some notes"))
            assertEquals("I see 1 image(s).", turn.result().text)
            val wrong = session.prompt(Image(PNG, "image/gif"))
            assertEquals("invalid_image", assertFailsWith<NyqException> { wrong.result() }.code)
        }
    }

    @Test
    fun keysAndEndpointsInCode() {
        runBlocking {
            val url = System.getenv("NYQ_BASE_URL")
            val own = JSONObject().put("id", "mine").put("baseUrl", url).put("apiKey", "k-own")
                .put("models", JSONObject().put("stub", JSONObject().put("contextWindow", 50000)))
            var a = start(Options(provider = "mine", providers = listOf(own)))
            assertEquals("Key: k-own", a.session().ask("what key").text)
            assertEquals(50000, a.models().single { it.provider == "mine" && it.id == "stub" }.contextWindow)
            a.close()
            a = start(Options(baseUrl = url, apiKey = "k-one"))
            assertEquals("Key: k-one", a.session().ask("what key").text)
            a.close()
            val asked = mutableListOf<CredentialRequest>()
            a = start(Options(baseUrl = url, credentials = { asked += it; "k-${it.sessionId}" }))
            val session = a.session()
            assertEquals("Key: k-${session.id}", session.ask("what key").text)
            assertEquals(CredentialRequest("openai", "stub", session.id), asked[0])
            a.close()
            a = start(Options(baseUrl = url, credentials = { error("no key today") }))
            val failure = assertFailsWith<NyqException> { a.session().ask("hi") }
            assertEquals("auth", failure.code)
            assertTrue("no key today" in failure.message!!, failure.message)
        }
    }

    @Test
    fun onlyWhatTheProgramGives() = runBlocking {
        val options = Options(
            tools = listOf(Tool("add", "Add") { 5 }), builtinTools = listOf("grep"), effort = "high",
            skills = listOf(Skill("tone", "How we write", "Be kind.")), instructions = "WORD-ONE",
        )
        val session = start(options).session(instructions = "WORD-TWO")
        val tools = session.ask("what tools").text.split(" ").drop(1).toSet()
        assertEquals(setOf("add", "grep", "skill"), tools)
        assertEquals("Effort: high", session.ask("what effort").text)
        assertEquals("low", session.setModel(effort = "low").effort)
        assertEquals("Effort: low", session.ask("what effort").text)
        for (word in listOf("WORD-ONE", "WORD-TWO", "tone")) assertEquals("yes", session.ask("system has $word ?").text)
    }

    @Test
    fun handsATurnOffAndGoesOnWithIt() {
        runBlocking {
            val entered = CompletableDeferred<Unit>()
            val leave = CompletableDeferred<Unit>()
            val options = Options(tools = listOf(Tool("add", "Add") { entered.complete(Unit); leave.await(); "5" }))
            val a = start(options)
            val session = a.session(id = UUID.randomUUID().toString())
            val turn = session.prompt("use the tool")
            entered.await()
            assertTrue(session.yieldTurn())
            leave.complete(Unit)
            a.handOff()
            assertTrue(turn.result().yielded)
            assertEquals("closed", assertFailsWith<NyqException> { session.prompt("hi") }.code)
            val resumed = start(options).session(resume = session.id)
            assertEquals("The tool said: 5", resumed.resume().result().text)
            assertTrue(resumed.resume().result().idle)
        }
    }

    @Test
    fun closeCanWaitForTurns() = runBlocking {
        val a = start(Options(tools = listOf(Tool("add", "Add") { delay(50); "5" })))
        val turn = a.session().prompt("use the tool")
        a.close(drain = 30.seconds)
        assertEquals("The tool said: 5", turn.result().text)
    }

    @Test
    fun forksAConversation() {
        runBlocking {
            val session = start().session()
            session.ask("hi")
            val fork = session.fork()
            assertTrue(fork.id != session.id)
            assertEquals(emptyList(), fork.checkpointMismatch)
            assertEquals(HELLO, fork.ask("hi").text)
            val wrong = assertFailsWith<NyqException> { session.agent.session(checkpoint = "{}") }
            assertEquals("invalid_checkpoint", wrong.code)
        }
    }

    @Test
    fun storesEventsAndReportsDiagnostics() = runBlocking {
        val kinds = java.util.concurrent.CopyOnWriteArrayList<String>()
        val updates = java.util.concurrent.CopyOnWriteArrayList<String>()
        val a = start(
            Options(streamLog = true, onEvent = { kinds += it.getString("kind") }, onUpdate = { id, _ -> updates += id }),
        )
        val session = a.session()
        session.prompt("hi", messageId = "m1").result()
        val stored = session.stream(follow = false).toList()
        assertEquals("m1", (stored.first().event as Event.TurnStarted).data.getString("messageId"))
        assertTrue(stored.last().event is Event.TurnEnded)
        val text = stored.map { it.event }.filterIsInstance<Event.TextDelta>().joinToString("") { it.text }
        assertEquals(HELLO, text)
        val turn = session.prompt("again")
        assertTrue(session.stream(stored.last().seq).first().event is Event.TurnStarted)
        turn.result()
        assertTrue(kinds.containsAll(listOf("turn_start", "model_request", "model_response", "turn_end")), "$kinds")
        assertTrue(session.id in updates)
        assertTrue(a.sessions().any { it.sessionId == session.id })
    }

    @Test
    fun mcpServersAndTheirQuestions() = runBlocking {
        val script = File("../python/tests/mcp_server.py").canonicalPath
        val asked = mutableListOf<Question>()
        val options = Options(
            mcpServers = mapOf("demo" to McpServer("python3", listOf(script), trusted = true)),
            onQuestion = { asked += it; JSONObject().put("name", "Ada") },
            onPermission = { PermissionAnswer.Allow },
        )
        val result = start(options).session().ask("call mcp__demo__greet")
        assertTrue("Hello Ada" in result.text, result.text)
        assertTrue(asked.single().schema!!.getJSONObject("properties").has("name"))
    }

    @Test
    fun checksAConfig() {
        val good = nyqCheck(Options(sandbox = "off"))
        assertEquals(true to nyqVersion(), good.ok to good.version)
        val bad = nyqCheck(Options(sandbox = "off", providers = listOf(JSONObject().put("id", "x"))))
        assertEquals("bad_config", bad.error?.code)
        assertFalse("secret" in Options(apiKey = "secret").toString())
    }

    @Test
    fun reportsErrors() {
        runBlocking {
            assertFailsWith<NyqException> { start(Options(permissionMode = "never")) }
            val a = start()
            a.close()
            a.close()
            assertFailsWith<NyqException> { a.session() }
        }
    }
}
