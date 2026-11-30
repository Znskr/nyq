//! Debug/test-only fault injection. Every hook is compiled out of release
//! builds (`debug_assertions` is false there); production behavior has no
//! environment-controlled fault path.
#![allow(dead_code)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard};

static LOCK: Mutex<()> = Mutex::new(());
static SESSION_APPEND: AtomicUsize = AtomicUsize::new(0);
static JOURNAL_DISK_FULL: AtomicUsize = AtomicUsize::new(0);
static LEDGER_DISK_FULL: AtomicUsize = AtomicUsize::new(0);
static SESSION_TARGET: Mutex<Option<String>> = Mutex::new(None);
static JOURNAL_TARGET: Mutex<Option<String>> = Mutex::new(None);
static LEDGER_TARGET: Mutex<Option<String>> = Mutex::new(None);

/// Serialize tests that arm process-global fault counters.
pub fn lock() -> MutexGuard<'static, ()> {
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

fn arm(counter: &AtomicUsize, target: &Mutex<Option<String>>, key: String, n: usize) {
    *target.lock().unwrap() = Some(key);
    counter.store(n, Ordering::SeqCst);
}

fn take(counter: &AtomicUsize) -> bool {
    loop {
        let left = counter.load(Ordering::SeqCst);
        if left == 0 {
            return false;
        }
        if counter
            .compare_exchange(left, left - 1, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            return true;
        }
    }
}

fn targeted(target: &Mutex<Option<String>>, key: &str) -> bool {
    target
        .lock()
        .unwrap()
        .as_deref()
        .is_some_and(|want| key.contains(want))
}

pub fn arm_session_append_for(key: &str, n: usize) {
    arm(&SESSION_APPEND, &SESSION_TARGET, key.into(), n);
}
pub fn arm_journal_disk_full_for(key: &str, n: usize) {
    arm(&JOURNAL_DISK_FULL, &JOURNAL_TARGET, key.into(), n);
}
pub fn arm_ledger_disk_full_for(key: &str, n: usize) {
    arm(&LEDGER_DISK_FULL, &LEDGER_TARGET, key.into(), n);
}
pub fn session_append(key: &str) -> bool {
    targeted(&SESSION_TARGET, key) && take(&SESSION_APPEND)
}
pub fn journal_disk_full(key: &str) -> bool {
    targeted(&JOURNAL_TARGET, key) && take(&JOURNAL_DISK_FULL)
}
pub fn ledger_disk_full(key: &str) -> bool {
    targeted(&LEDGER_TARGET, key) && take(&LEDGER_DISK_FULL)
}
pub fn clear() {
    SESSION_APPEND.store(0, Ordering::SeqCst);
    JOURNAL_DISK_FULL.store(0, Ordering::SeqCst);
    LEDGER_DISK_FULL.store(0, Ordering::SeqCst);
    *SESSION_TARGET.lock().unwrap() = None;
    *JOURNAL_TARGET.lock().unwrap() = None;
    *LEDGER_TARGET.lock().unwrap() = None;
}
