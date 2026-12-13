use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use tokio::{sync::watch, time::Instant};

/// Tracks downloader execution state that must survive framework error erasure.
///
/// A clone is carried by the post-`Meta` stream forwarder, which runs in a
/// separate Tokio task from the worker operation.
#[derive(Clone)]
pub struct ExecutionOutcome {
    state: Arc<AtomicBool>,
    progress: watch::Sender<Instant>,
}

impl Default for ExecutionOutcome {
    fn default() -> Self {
        Self {
            state: Arc::new(AtomicBool::new(false)),
            progress: watch::channel(Instant::now()).0,
        }
    }
}

impl ExecutionOutcome {
    pub fn record_progress(&self) {
        self.progress.send_replace(Instant::now());
    }

    #[must_use]
    pub fn subscribe_progress(&self) -> watch::Receiver<Instant> {
        self.progress.subscribe()
    }

    pub fn mark_uncertain(&self) {
        self.state.store(true, Ordering::Relaxed);
    }

    #[must_use]
    pub fn is_uncertain(&self) -> bool {
        self.state.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn spawned_stream_notifies_only_its_own_worker() {
        let first = ExecutionOutcome::default();
        let other = ExecutionOutcome::default();
        let progress = first.subscribe_progress();
        let unrelated = other.subscribe_progress();
        let stream = first.clone();
        tokio::spawn(async move {
            stream.record_progress();
            stream.mark_uncertain();
        })
        .await
        .unwrap();
        assert!(progress.has_changed().unwrap());
        assert!(first.is_uncertain());
        assert!(!unrelated.has_changed().unwrap());
        assert!(!other.is_uncertain());
    }
}
