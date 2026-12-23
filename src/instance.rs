//! Which conversation the running code belongs to, for the few things kept
//! per process (background commands, approval queues, live output).
//!
//! One nyq can hold several conversations (`--instances`, `/launch`). The
//! first runs on the main runtime; every other one has a thread and a tokio
//! runtime of its own, and all threads of that runtime carry its [`Id`]. So
//! whatever a conversation spawns still belongs to it, with nothing to pass
//! along. Threads outside any conversation count as the first one's: print
//! mode, `nyq acp` and libnyq behave as a process with one conversation.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::sync::Mutex;

/// A conversation of this process. Never reused, so state left behind by a
/// closed one is never picked up by a new one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Id(pub u32);

pub const FIRST: Id = Id(1);

impl std::fmt::Display for Id {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "nyq {}", self.0)
    }
}

std::thread_local! {
    static CURRENT: Cell<Id> = const { Cell::new(FIRST) };
}

/// The conversation this thread works for.
pub fn current() -> Id {
    CURRENT.with(Cell::get)
}

/// Make this thread work for `id` from now on.
pub fn enter(id: Id) {
    CURRENT.with(|c| c.set(id));
}

/// Run `f` as `id`.
pub fn scope<T>(id: Id, f: impl FnOnce() -> T) -> T {
    let before = CURRENT.with(|c| c.replace(id));
    let out = f();
    enter(before);
    out
}

/// A tokio runtime whose threads, blocking ones included, all belong to `id`.
pub fn runtime(id: Id) -> std::io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name(id.to_string().replace(' ', "-"))
        .on_thread_start(move || enter(id))
        .enable_all()
        .build()
}

/// A static with a separate value for each conversation. Values are small,
/// few, and live as long as the process.
pub struct PerInstance<T: 'static> {
    values: Mutex<BTreeMap<Id, &'static T>>,
    new: fn() -> T,
}

impl<T> PerInstance<T> {
    pub const fn new(new: fn() -> T) -> Self {
        Self {
            values: Mutex::new(BTreeMap::new()),
            new,
        }
    }

    /// The current conversation's value.
    pub fn get(&self) -> &'static T {
        self.values
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(current())
            .or_insert_with(|| Box::leak(Box::new((self.new)())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn everything_a_runtime_runs_belongs_to_its_conversation() {
        let id = Id(41);
        let rt = runtime(id).unwrap();
        let (task, blocking, nested) = rt.block_on(async {
            (
                tokio::spawn(async { current() }).await.unwrap(),
                tokio::task::spawn_blocking(current).await.unwrap(),
                tokio::spawn(async { tokio::spawn(async { current() }).await.unwrap() })
                    .await
                    .unwrap(),
            )
        });
        assert_eq!((task, blocking, nested), (id, id, id));
        assert_eq!(current(), FIRST, "other threads are the first one's");
    }

    #[test]
    fn values_are_separate_per_conversation() {
        static N: PerInstance<Mutex<u32>> = PerInstance::new(|| Mutex::new(0));
        scope(Id(42), || *N.get().lock().unwrap() = 7);
        assert_eq!(*N.get().lock().unwrap(), 0);
        assert_eq!(scope(Id(42), || *N.get().lock().unwrap()), 7);
        assert_eq!(current(), FIRST);
    }
}
