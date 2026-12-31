use std::sync::{Arc, Mutex, PoisonError};

use crate::resource::ResourceId;
use crate::state_document::StateWritten;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MutationOperation {
    Create,
    Update,
    Delete,
}

#[derive(Clone, Debug)]
pub struct MutationEntry {
    pub operation: MutationOperation,
    pub id: ResourceId,
    pub answered: bool,
}

#[derive(Default)]
struct Entries {
    entries: Vec<MutationEntry>,
    saved: usize,
}

/// Tracks provider mutation attempts not covered by a confirmed state snapshot.
/// Updates and deletes count from dispatch, even without an answer; creates
/// count only after an answer because their create record is durable before
/// dispatch and already covers an unanswered create.
/// Use one log per command, passed explicitly to every provider boundary and router.
#[derive(Clone, Default)]
pub struct MutationLog {
    entries: Arc<Mutex<Entries>>,
}

/// A log prefix whose provider calls the caller has settled into a state snapshot.
/// Confirming that snapshot's successful write proves the prefix is saved;
/// later calls and mutations in other logs remain unsaved.
#[derive(Clone)]
pub struct MutationMark {
    log: MutationLog,
    length: usize,
}

pub(super) struct MutationCall {
    log: MutationLog,
    index: usize,
}

impl MutationLog {
    pub(crate) fn mark(&self) -> MutationMark {
        let length = self
            .entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entries
            .len();
        MutationMark {
            log: self.clone(),
            length,
        }
    }

    pub fn unsaved(&self) -> Vec<MutationEntry> {
        let entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        entries
            .entries
            .iter()
            .skip(entries.saved)
            .filter(|entry| entry.operation != MutationOperation::Create || entry.answered)
            .cloned()
            .collect()
    }

    pub(super) fn append(&self, operation: MutationOperation, id: ResourceId) -> MutationCall {
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let index = entries.entries.len();
        entries.entries.push(MutationEntry {
            operation,
            id,
            answered: false,
        });
        MutationCall {
            log: self.clone(),
            index,
        }
    }
}

impl MutationCall {
    pub(super) fn answered(self) {
        let mut entries = self
            .log
            .entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(entry) = entries.entries.get_mut(self.index) {
            entry.answered = true;
        }
    }
}

impl MutationMark {
    pub fn confirm(&self, _written: &StateWritten) {
        let mut entries = self
            .log
            .entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        entries.saved = entries.saved.max(self.length);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id() -> ResourceId {
        ResourceId::with_provider_identity("mock", "test.resource", "a", None)
    }

    #[test]
    fn unanswered_create_is_already_durable() {
        let log = MutationLog::default();
        drop(log.append(MutationOperation::Create, id()));
        assert!(log.unsaved().is_empty());
    }

    #[test]
    fn answered_create_needs_a_write() {
        let log = MutationLog::default();
        log.append(MutationOperation::Create, id()).answered();
        assert_eq!(log.unsaved().len(), 1);
        assert!(log.unsaved()[0].answered);
        log.mark().confirm(&StateWritten);
        assert!(log.unsaved().is_empty());
    }

    #[test]
    fn updates_and_deletes_need_a_write_even_without_an_answer() {
        let log = MutationLog::default();
        for operation in [MutationOperation::Update, MutationOperation::Delete] {
            drop(log.append(operation, id()));
            log.append(operation, id()).answered();
        }
        assert_eq!(log.unsaved().len(), 4);
        let older = log.mark();
        drop(log.append(MutationOperation::Update, id()));
        log.mark().confirm(&StateWritten);
        older.confirm(&StateWritten);
        assert!(log.unsaved().is_empty());
    }

    #[test]
    fn a_mark_confirms_only_its_own_log_and_prefix() {
        let first = MutationLog::default();
        let second = MutationLog::default();
        drop(first.append(MutationOperation::Update, id()));
        drop(second.append(MutationOperation::Delete, id()));
        let mark = first.mark();
        drop(first.append(MutationOperation::Update, id()));
        mark.confirm(&StateWritten);
        assert_eq!(first.unsaved().len(), 1);
        assert_eq!(second.unsaved().len(), 1);
    }

    #[test]
    fn poisoned_log_remains_usable() {
        let log = MutationLog::default();
        let _ = std::panic::catch_unwind(|| {
            let _guard = log.entries.lock().unwrap();
            panic!("poison log");
        });
        assert!(log.entries.is_poisoned());
        log.append(MutationOperation::Update, id()).answered();
        assert_eq!(log.unsaved().len(), 1);
        log.mark().confirm(&StateWritten);
        assert!(log.unsaved().is_empty());
    }
}
