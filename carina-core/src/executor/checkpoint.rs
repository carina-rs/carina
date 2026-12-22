//! Paired checkpoint publication, writer-side intent inclusion and persistence.

use std::future::Future;
use std::sync::Arc;

use tokio::sync::watch;

use super::{CheckpointAcknowledger, CreateIntents, ExecutionCheckpointSink, ExecutionResult};

#[derive(Clone)]
pub(super) enum CheckpointSnapshot<S> {
    Executor(Arc<ExecutionResult<S>>),
    Result(Arc<ExecutionResult<S>>),
}

/// Publishes import or destroy results. The writer includes pending intents
/// regardless of which publisher supplied its selected snapshot.
#[derive(Clone)]
pub struct ExecutionResultPublisher<S = crate::resource::ModuleSource> {
    publish: Arc<dyn Fn(CheckpointSnapshot<S>) + Send + Sync>,
}

impl<S: Clone> ExecutionResultPublisher<S> {
    pub fn publish(&self, result: &ExecutionResult<S>) {
        (self.publish)(CheckpointSnapshot::Result(Arc::new(result.clone())));
    }

    #[cfg(any(test, feature = "test-utils"))]
    #[doc(hidden)]
    pub fn new(publish: impl Fn(Arc<ExecutionResult<S>>) + Send + Sync + 'static) -> Self {
        Self {
            publish: Arc::new(move |snapshot| {
                let (CheckpointSnapshot::Executor(snapshot) | CheckpointSnapshot::Result(snapshot)) =
                    snapshot;
                publish(snapshot);
            }),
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
/// acknowledger nor an operation accepting caller-supplied intent identities.
pub struct ExecutionCheckpointReceiver<S, W> {
    receiver: watch::Receiver<Option<CheckpointSnapshot<S>>>,
    acknowledger: CheckpointAcknowledger<S>,
    intents: CreateIntents<S>,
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
        let (acknowledger, intents) = CheckpointAcknowledger::channel();
        let sink = Self::with_intents(
            move |snapshot| {
                sender.send_replace(Some(snapshot));
            },
            intents.clone(),
        );
        let receiver = ExecutionCheckpointReceiver {
            receiver,
            acknowledger,
            intents,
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

impl<S: Clone, W> ExecutionCheckpointReceiver<S, W> {
    /// Wait for the newest cumulative snapshot. The returned obligation keeps
    /// the snapshot paired with this receiver until its write finishes.
    pub async fn next(&mut self) -> Option<CheckpointToPersist<'_, S, W>> {
        self.receiver.changed().await.ok()?;
        let snapshot = self.receiver.borrow_and_update().clone()?;
        Some(CheckpointToPersist {
            snapshot,
            acknowledger: &self.acknowledger,
            intents: &self.intents,
            write: &mut self.write,
        })
    }
}

/// One received snapshot's persistence obligation. Success acknowledges only
/// the intents in the written snapshot; failure ends every unsent intent waiting at the failure.
/// Construction and acknowledgement are private to the paired channel.
pub struct CheckpointToPersist<'a, S, W> {
    snapshot: CheckpointSnapshot<S>,
    acknowledger: &'a CheckpointAcknowledger<S>,
    intents: &'a CreateIntents<S>,
    write: &'a mut W,
}

impl<S: Clone, W> CheckpointToPersist<'_, S, W> {
    /// Run the state builder and writer bound when this channel was created.
    /// The written identity set is captured with the writer's snapshot, never
    /// reconstructed from a later publication or registration.
    pub async fn persist<E, F>(self) -> Result<(), Arc<E>>
    where
        W: FnMut(Arc<ExecutionResult<S>>) -> F,
        F: Future<Output = Result<(), E>>,
        E: std::error::Error + Send + Sync + 'static,
    {
        let (snapshot, written) = self.intents.prepare(&self.snapshot);
        let outcome = (self.write)(snapshot).await.map_err(Arc::new);
        match &outcome {
            Ok(()) => self.acknowledger.written(&written),
            Err(source) => self.acknowledger.failed(source.clone()),
        }
        outcome
    }
}
