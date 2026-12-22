//! Paired checkpoint publication and persistence. Only the executor advances
//! generations; state-only results cannot acknowledge an executor's intents.

use std::future::Future;
use std::sync::Arc;

use tokio::sync::watch;

#[cfg(any(test, feature = "test-utils"))]
use super::create_intent::CheckpointDurability;
use super::{
    CheckpointAcknowledger, CheckpointGeneration, ExecutionCheckpointSink, ExecutionResult,
};

/// Publishes import or destroy results without advancing executor generations.
/// These snapshots can be persisted, but cannot release a create barrier.
#[derive(Clone)]
pub struct ExecutionResultPublisher<S = crate::resource::ModuleSource> {
    publish: Arc<dyn Fn(Arc<ExecutionResult<S>>) + Send + Sync>,
}

impl<S: Clone> ExecutionResultPublisher<S> {
    pub fn publish(&self, result: &ExecutionResult<S>) {
        let mut snapshot = result.clone();
        snapshot.checkpoint_generation = CheckpointGeneration::default();
        (self.publish)(Arc::new(snapshot));
    }

    #[cfg(any(test, feature = "test-utils"))]
    #[doc(hidden)]
    pub fn new(publish: impl Fn(Arc<ExecutionResult<S>>) + Send + Sync + 'static) -> Self {
        Self {
            publish: Arc::new(publish),
        }
    }

    #[cfg(any(test, feature = "test-utils"))]
    #[doc(hidden)]
    pub fn noop() -> Self
    where
        S: 'static,
    {
        Self::new(drop)
    }
}

/// The persistence half of exactly one checkpoint sink. It exposes neither an
/// acknowledger nor an operation accepting a caller-supplied generation.
pub struct ExecutionCheckpointReceiver<S, W> {
    receiver: watch::Receiver<Option<Arc<ExecutionResult<S>>>>,
    acknowledger: CheckpointAcknowledger,
    generation: Arc<std::sync::atomic::AtomicU64>,
    write: W,
}

impl<S: Clone + Send + Sync + 'static> ExecutionCheckpointSink<S> {
    /// Bind one executor sink to its state builder and durable writer. The
    /// writer must report success only after its state write has succeeded.
    pub fn channel<W, F, E>(write: W) -> (Self, ExecutionCheckpointReceiver<S, W>)
    where
        W: FnMut(Arc<ExecutionResult<S>>) -> F,
        F: Future<Output = Result<(), E>>,
    {
        let (sender, receiver) = watch::channel(None);
        let (acknowledger, durability) = CheckpointAcknowledger::channel();
        let sink = Self::with_durability(
            move |snapshot| {
                sender.send_replace(Some(snapshot));
            },
            durability,
        );
        let receiver = ExecutionCheckpointReceiver {
            receiver,
            acknowledger,
            generation: Arc::clone(&sink.generation),
            write,
        };
        (sink, receiver)
    }
}

impl<S: Clone> ExecutionCheckpointSink<S> {
    pub fn result_publisher(&self) -> ExecutionResultPublisher<S> {
        ExecutionResultPublisher {
            publish: Arc::clone(&self.publish),
        }
    }
}

impl<S, W> ExecutionCheckpointReceiver<S, W> {
    /// Wait for the newest cumulative snapshot. The returned obligation keeps
    /// the snapshot paired with this receiver until its write finishes.
    pub async fn next(&mut self) -> Option<CheckpointToPersist<'_, S, W>> {
        self.receiver.changed().await.ok()?;
        let snapshot = self.receiver.borrow_and_update().clone()?;
        Some(CheckpointToPersist {
            snapshot,
            acknowledger: &self.acknowledger,
            generation: &self.generation,
            queued: &self.receiver,
            write: &mut self.write,
        })
    }

    #[cfg(any(test, feature = "test-utils"))]
    #[doc(hidden)]
    pub fn durability_for_test(&self) -> CheckpointDurability {
        self.acknowledger.durability_for_test()
    }
}

/// One received snapshot's persistence obligation. Success acknowledges only
/// this snapshot; an error fails all generations queued before that error.
/// Construction and acknowledgement are private to the paired channel.
pub struct CheckpointToPersist<'a, S, W> {
    snapshot: Arc<ExecutionResult<S>>,
    acknowledger: &'a CheckpointAcknowledger,
    generation: &'a std::sync::atomic::AtomicU64,
    queued: &'a watch::Receiver<Option<Arc<ExecutionResult<S>>>>,
    write: &'a mut W,
}

impl<S, W> CheckpointToPersist<'_, S, W> {
    /// Run the state builder and writer bound when this channel was created.
    /// Acknowledgement cannot be detached from that writer or its result.
    pub async fn persist<E, F>(self) -> Result<(), E>
    where
        W: FnMut(Arc<ExecutionResult<S>>) -> F,
        F: Future<Output = Result<(), E>>,
    {
        let generation = self.snapshot.checkpoint_generation();
        let outcome = (self.write)(self.snapshot).await;
        match &outcome {
            Ok(()) => self.acknowledger.durable(generation),
            Err(_) => {
                // Synchronize with queued publications before sampling their
                // watermark, including any coalesced by a state-only result.
                let through = {
                    let _queued = self.queued.borrow();
                    CheckpointGeneration::current(self.generation)
                };
                self.acknowledger.failed(through);
            }
        }
        outcome
    }
}
