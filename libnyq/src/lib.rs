//! The C ABI of libnyq; `include/nyq.h` documents it.
//!
//! Engines are numbers, not pointers: a stale or wrong handle is reported,
//! never dereferenced, and closing while another thread is in `nyq_recv` is
//! fine. No panic crosses the boundary.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::ffi::{c_char, c_int, CStr, CString};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use nyq::embed::{code_of, Engine};

static NEXT: AtomicU32 = AtomicU32::new(1);

fn engines() -> std::sync::MutexGuard<'static, HashMap<u32, Arc<Engine>>> {
    static ENGINES: OnceLock<Mutex<HashMap<u32, Arc<Engine>>>> = OnceLock::new();
    ENGINES
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// Engines being closed: a second `nyq_close` waits for the first.
static CLOSING: Mutex<BTreeMap<u32, Arc<Engine>>> = Mutex::new(BTreeMap::new());

fn closing() -> std::sync::MutexGuard<'static, BTreeMap<u32, Arc<Engine>>> {
    CLOSING.lock().unwrap_or_else(|e| e.into_inner())
}

fn engine(handle: u32) -> Option<Arc<Engine>> {
    engines().get(&handle).cloned()
}

thread_local! {
    static LAST_ERROR: RefCell<Option<String>> = const { RefCell::new(None) };
    static LAST_CODE: RefCell<&'static str> = const { RefCell::new("") };
}

fn fail_with(code: &'static str, message: impl std::fmt::Display) {
    LAST_ERROR.with(|e| *e.borrow_mut() = Some(message.to_string()));
    LAST_CODE.with(|c| *c.borrow_mut() = code);
}

fn fail(message: impl std::fmt::Display) {
    fail_with("error", message);
}

/// Run `f`; a panic becomes `fallback` and the thread's last error.
fn guard<T>(fallback: T, f: impl FnOnce() -> T) -> T {
    catch_unwind(AssertUnwindSafe(f)).unwrap_or_else(|_| {
        fail("nyq panicked; this is a bug");
        fallback
    })
}

fn to_c(text: String) -> *mut c_char {
    // JSON escapes NUL; anything else loses it rather than the message.
    CString::new(text.replace('\0', ""))
        .unwrap_or_default()
        .into_raw()
}

/// # Safety
/// `text` is NULL or a NUL-terminated string.
unsafe fn from_c<'a>(text: *const c_char) -> Result<&'a str, &'static str> {
    if text.is_null() {
        return Ok("");
    }
    unsafe { CStr::from_ptr(text) }
        .to_str()
        .map_err(|_| "the string is not UTF-8")
}

/// The library's version; static, do not free.
#[no_mangle]
pub extern "C" fn nyq_version() -> *const c_char {
    concat!(env!("CARGO_PKG_VERSION"), "\0").as_ptr().cast()
}

/// Start an engine. Returns its handle, or 0 (see `nyq_last_error`).
///
/// # Safety
/// `config_json` is NULL or a NUL-terminated string.
#[no_mangle]
pub unsafe extern "C" fn nyq_start(config_json: *const c_char) -> u32 {
    guard(0, || {
        let config = match unsafe { from_c(config_json) } {
            Ok(c) => c,
            Err(e) => {
                fail(e);
                return 0;
            }
        };
        match Engine::start(config) {
            Ok(engine) => {
                let handle = NEXT.fetch_add(1, Ordering::Relaxed);
                engines().insert(handle, Arc::new(engine));
                handle
            }
            Err(e) => {
                fail_with(code_of(&e), format!("{e:#}"));
                0
            }
        }
    })
}

/// Send one JSON-RPC message. 0 on success, -1 on error.
///
/// # Safety
/// `message_json` is NULL or a NUL-terminated string.
#[no_mangle]
pub unsafe extern "C" fn nyq_send(handle: u32, message_json: *const c_char) -> c_int {
    guard(-1, || {
        let Some(engine) = engine(handle) else {
            fail_with("closed", "the nyq engine is closed");
            return -1;
        };
        let message = match unsafe { from_c(message_json) } {
            Ok(m) => m,
            Err(e) => {
                fail(e);
                return -1;
            }
        };
        match engine.send(message) {
            Ok(()) => 0,
            Err(e) => {
                fail_with(code_of(&e), format!("{e:#}"));
                -1
            }
        }
    })
}

/// The next message (free it with `nyq_string_free`), or NULL after
/// `timeout_ms` without one or when the engine stopped (see `nyq_is_open`).
#[no_mangle]
pub extern "C" fn nyq_recv(handle: u32, timeout_ms: u32) -> *mut c_char {
    guard(std::ptr::null_mut(), || {
        let Some(engine) = engine(handle) else {
            return std::ptr::null_mut();
        };
        match engine.recv(Duration::from_millis(timeout_ms.into())) {
            Ok(Some(line)) => to_c(line),
            Ok(None) => std::ptr::null_mut(),
            Err(_) => {
                // Stopped and drained: forget it, so `nyq_is_open` says so.
                // Bound first, so the lock is released before the engine drops.
                let gone = engines().remove(&handle);
                drop(gone);
                std::ptr::null_mut()
            }
        }
    })
}

/// 1 while the engine can still deliver messages, else 0.
#[no_mangle]
pub extern "C" fn nyq_is_open(handle: u32) -> c_int {
    guard(0, || engine(handle).is_some().into())
}

/// Stop the engine: cancels turns and stops its commands. While another
/// thread closes it, wait for that. Unknown handles are ignored.
#[no_mangle]
pub extern "C" fn nyq_close(handle: u32) {
    guard((), || {
        let engine = {
            let mut closing = closing();
            match engines().remove(&handle) {
                Some(engine) => {
                    closing.insert(handle, engine.clone());
                    Some(engine)
                }
                None => closing.get(&handle).cloned(),
            }
        };
        if let Some(engine) = engine {
            // Returns once nothing runs any more, whoever closed it first.
            engine.close();
            closing().remove(&handle);
        }
    })
}

/// Why the last call on this thread failed (free it with
/// `nyq_string_free`), or NULL. Reading clears it.
#[no_mangle]
pub extern "C" fn nyq_last_error() -> *mut c_char {
    LAST_ERROR
        .with(|e| e.borrow_mut().take())
        .map_or(std::ptr::null_mut(), to_c)
}

/// The code of the error `nyq_last_error` returned last on this thread, such
/// as `bad_config`; static, do not free. Empty before the first error.
#[no_mangle]
pub extern "C" fn nyq_last_error_code() -> *const c_char {
    // Every code comes from the program text, so this map stays small.
    static CODES: Mutex<BTreeMap<&'static str, CString>> = Mutex::new(BTreeMap::new());
    let code = LAST_CODE.with(|c| *c.borrow());
    let mut codes = CODES.lock().unwrap_or_else(|e| e.into_inner());
    let known = codes
        .entry(code)
        .or_insert_with(|| CString::new(code).unwrap_or_default());
    // The string is on the heap and never removed.
    known.as_ptr()
}

/// Whether `nyq_start(config_json)` could work, as JSON (free it with
/// `nyq_string_free`). Starts nothing.
///
/// # Safety
/// `config_json` is NULL or a NUL-terminated string.
#[no_mangle]
pub unsafe extern "C" fn nyq_check(config_json: *const c_char) -> *mut c_char {
    guard(std::ptr::null_mut(), || {
        match unsafe { from_c(config_json) } {
            Ok(config) => to_c(Engine::check(config).to_string()),
            Err(e) => {
                fail(e);
                std::ptr::null_mut()
            }
        }
    })
}

/// Free a string returned by this library. NULL is ignored.
///
/// # Safety
/// `text` came from `nyq_recv`, `nyq_check` or `nyq_last_error` and was not
/// freed yet.
#[no_mangle]
pub unsafe extern "C" fn nyq_string_free(text: *mut c_char) {
    if !text.is_null() {
        drop(unsafe { CString::from_raw(text) });
    }
}
