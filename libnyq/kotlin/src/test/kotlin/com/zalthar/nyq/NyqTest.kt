package com.zalthar.nyq

import java.io.File
import java.nio.file.Files
import kotlin.test.AfterTest
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFailsWith
import kotlin.test.assertFalse
import kotlin.test.assertTrue
import kotlinx.coroutines.flow.toList
import kotlinx.coroutines.runBlocking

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
            provider = "openai", model = "stub", sandbox = "off",
            cwd = dir.path, home = File(dir, "home").path,
        ),
    ).also { agent = it }

    @Test
    fun streamsAnAnswer() = runBlocking {
        val session = start().session()
        val events = session.prompt("hi").toList()
        val text = events.filterIsInstance<Event.TextDelta>().joinToString("") { it.text }
        assertEquals("Hello from the stub.", text)
        assertEquals(Event.Done(TurnResult(text, "end_turn")), events.last())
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
    fun cancelsATurn() = runBlocking {
        val session = start().session()
        var last: Event? = null
        session.prompt("slow").collect {
            if (it is Event.TextDelta) session.cancel()
            last = it
        }
        assertEquals("cancelled", (last as Event.Done).result.stopReason)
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
