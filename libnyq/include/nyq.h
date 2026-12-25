/* libnyq: the nyq coding agent as a library.
 *
 * An engine speaks the Agent Client Protocol (https://agentclientprotocol.com):
 * send it JSON-RPC messages with nyq_send, read its messages with nyq_recv.
 * libnyq/README.md lists the config keys and the "_nyq/" extensions.
 *
 * Strings are NUL-terminated UTF-8. Every function may be called from any
 * thread. One engine runs per process at a time; it holds many sessions.
 */
#ifndef NYQ_H
#define NYQ_H

#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* An engine handle; 0 is never valid. */
typedef uint32_t nyq_engine;

/* The library's version. Static: do not free. */
const char *nyq_version(void);

/* Start an engine from a JSON config (NULL or "" for defaults).
 * Returns 0 on failure; nyq_last_error says why. */
nyq_engine nyq_start(const char *config_json);

/* Send one JSON-RPC message. Returns 0, or -1 on failure. */
int nyq_send(nyq_engine engine, const char *message_json);

/* Wait up to timeout_ms for the next message. Free it with nyq_string_free.
 * NULL means none came in time, or the engine stopped: check nyq_is_open. */
char *nyq_recv(nyq_engine engine, uint32_t timeout_ms);

/* 1 while the engine can still deliver messages, else 0. */
int nyq_is_open(nyq_engine engine);

/* Cancel running turns, stop the engine's commands and free it. A nyq_recv
 * waiting on another thread returns NULL. Closing twice is harmless:
 * every call returns once the engine has stopped. */
void nyq_close(nyq_engine engine);

/* Why the last call on this thread failed, or NULL. Reading clears it.
 * Free it with nyq_string_free. */
char *nyq_last_error(void);

/* A stable code for that error, such as "bad_config" or "already_running"
 * (libnyq/README.md lists them); it stays after nyq_last_error cleared the
 * text. Static: do not free. */
const char *nyq_last_error_code(void);

/* Check this library and a config without starting an engine. JSON:
 * {"ok", "version", "apiRevision", "platform", "running", "error"?}.
 * Free it with nyq_string_free. */
char *nyq_check(const char *config_json);

/* Free a string from nyq_recv, nyq_check or nyq_last_error. NULL is ignored. */
void nyq_string_free(char *text);

#ifdef __cplusplus
}
#endif

#endif /* NYQ_H */
