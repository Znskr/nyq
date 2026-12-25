// The C ABI (include/nyq.h) through koffi.
import { existsSync } from 'node:fs'
import { fileURLToPath } from 'node:url'
import koffi from 'koffi'

function libraryPath(): string {
  if (process.env.NYQ_LIBRARY) return process.env.NYQ_LIBRARY
  const name =
    process.platform === 'darwin' ? 'libnyq_ffi.dylib' : process.platform === 'win32' ? 'nyq_ffi.dll' : 'libnyq_ffi.so'
  const bundled = fileURLToPath(new URL(`../native/${process.platform}-${process.arch}/${name}`, import.meta.url))
  return existsSync(bundled) ? bundled : name
}

function load() {
  const lib = koffi.load(libraryPath())
  const free = lib.func('void nyq_string_free(void *text)')
  // Copied into a JS string, then freed.
  const owned = koffi.disposable('nyq_owned_string', 'str', free)
  return {
    version: lib.func('nyq_version', 'str', []) as () => string,
    start: lib.func('nyq_start', 'uint32_t', ['str']) as (config: string) => number,
    send: lib.func('nyq_send', 'int', ['uint32_t', 'str']) as (engine: number, message: string) => number,
    recv: lib.func('nyq_recv', owned, ['uint32_t', 'uint32_t']) as unknown as {
      async(engine: number, timeoutMs: number, done: (error: Error | null, message: string | null) => void): void
    },
    isOpen: lib.func('nyq_is_open', 'int', ['uint32_t']) as (engine: number) => number,
    close: lib.func('nyq_close', 'void', ['uint32_t']) as unknown as {
      async(engine: number, done: (error: Error | null) => void): void
    },
    lastError: lib.func('nyq_last_error', owned, []) as () => string | null,
    lastErrorCode: lib.func('nyq_last_error_code', 'str', []) as () => string,
    check: lib.func('nyq_check', owned, ['str']) as (config: string) => string | null,
  }
}

let loaded: ReturnType<typeof load> | undefined
export const native = () => (loaded ??= load())
