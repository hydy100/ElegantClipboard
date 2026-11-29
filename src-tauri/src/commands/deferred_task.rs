use parking_lot::Mutex;
use std::{
    future::Future,
    sync::atomic::{AtomicU64, Ordering},
};
use tauri::async_runtime::JoinHandle;

/// One live async task per owner, with a generation check for already-started blocking work.
#[derive(Default)]
pub(super) struct DeferredTask {
    generation: AtomicU64,
    pending: Mutex<Option<JoinHandle<()>>>,
}

impl DeferredTask {
    pub(super) fn cancel(&self) {
        let mut pending = self.pending.lock();
        self.generation.fetch_add(1, Ordering::AcqRel);
        if let Some(task) = pending.take() {
            task.abort();
        }
    }

    pub(super) fn is_current(&self, generation: u64) -> bool {
        self.generation.load(Ordering::Acquire) == generation
    }

    pub(super) fn replace<F, Fut>(&self, make: F)
    where
        F: FnOnce(u64) -> Fut,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let mut pending = self.pending.lock();
        if let Some(task) = pending.take() {
            task.abort();
        }
        let generation = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
        *pending = Some(tauri::async_runtime::spawn(make(generation)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, atomic::AtomicUsize};
    #[test]
    fn replacement_and_cancel_drop_stale_timers_and_revoke_generations() {
        tauri::async_runtime::block_on(async {
            let task = DeferredTask::default();
            let calls = Arc::new(AtomicUsize::new(0));
            for _ in 0..1000 {
                let calls = calls.clone();
                task.replace(move |_| async move {
                    tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
                    calls.fetch_add(1, Ordering::Relaxed);
                });
            }
            let last = calls.clone();
            task.replace(move |_| async move {
                last.fetch_add(1, Ordering::Relaxed);
            });
            tokio::time::sleep(std::time::Duration::from_millis(80)).await;
            assert_eq!(calls.load(Ordering::Relaxed), 1);
            let previous = task.generation.load(Ordering::Acquire);
            task.replace(|_| async {
                tokio::time::sleep(std::time::Duration::from_secs(15)).await;
                panic!("cancelled task ran");
            });
            task.cancel();
            assert!(!task.is_current(previous));
        });
    }
}
