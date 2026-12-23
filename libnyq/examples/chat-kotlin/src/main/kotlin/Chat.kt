// A chat in the terminal. NYQ_LIBRARY is the path of libnyq_ffi.
//
//   cd libnyq/examples/chat-kotlin && gradle --console=plain -q run --args=FOLDER
//
// An empty line leaves.
import com.zalthar.nyq.Agent
import com.zalthar.nyq.Event
import com.zalthar.nyq.NyqException
import com.zalthar.nyq.Options
import com.zalthar.nyq.PermissionAnswer

fun ask(question: String): String {
    print(question)
    System.out.flush()
    return readlnOrNull()?.trim() ?: ""
}

suspend fun main(args: Array<String>) {
    val options = Options(
        cwd = args.firstOrNull(),
        onPermission = { request ->
            println("\n[${request.tool}] ${request.detail}")
            if (ask("Allow? [y/N] ").lowercase() == "y") PermissionAnswer.Allow else PermissionAnswer.Reject
        },
    )
    Agent.start(options).use { agent ->
        val session = agent.session()
        while (true) {
            val text = ask("> ").ifEmpty { return }
            try {
                session.prompt(text).collect { event ->
                    when (event) {
                        is Event.TextDelta -> { print(event.text); System.out.flush() }
                        is Event.ToolStart -> println("\n- ${event.name} ${event.input}")
                        is Event.Notice -> println("\n(${event.text})")
                        is Event.Done ->
                            println(event.result.usage?.let { "\n[${it.inputTokens} in, ${it.outputTokens} out]" } ?: "")
                        else -> {}
                    }
                }
            } catch (e: NyqException) {
                println("\n${e.message} (${e.code})")
            }
        }
    }
}
