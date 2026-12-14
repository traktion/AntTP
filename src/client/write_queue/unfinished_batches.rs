use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use ant_core::data::XorName;
use crate::client::command::error::CommandError;
use crate::client::write_queue::queue_store::SavedBatch;

/// A chunk batch that paid for chunks, or may have, before it stopped or gave up.
pub struct UnfinishedBatch {
    pub id: String,
    /// Locked while the batch is being finished.
    pub progress: tokio::sync::Mutex<BatchProgress>,
}

pub struct BatchProgress {
    pub saved: SavedBatch,
    /// The chunks that are still to be stored.
    pub unresolved: HashSet<XorName>,
    /// Outcomes of the last attempt that have not been collected yet. One attempt covers the whole
    /// batch, so the first chunk to ask makes it and the others find their outcome here.
    pub outcomes: HashMap<XorName, Result<(), CommandError>>,
    /// When the last attempt ended. Its outcomes are only for chunks that were waiting by then: one
    /// sent later is tried again.
    pub tried_at: Instant,
}

/// Finds the batch that a chunk must be finished in, so that it is not paid for again in another.
#[derive(Default)]
pub struct UnfinishedBatches {
    by_chunk: Mutex<HashMap<XorName, Arc<UnfinishedBatch>>>,
}

impl UnfinishedBatches {
    /// Adds a batch that has yet to store the chunks in `unresolved`.
    pub fn add(&self, id: String, saved: SavedBatch, unresolved: HashSet<XorName>) {
        let progress = BatchProgress { saved, unresolved: unresolved.clone(), outcomes: HashMap::new(), tried_at: Instant::now() };
        let batch = Arc::new(UnfinishedBatch { id, progress: tokio::sync::Mutex::new(progress) });
        self.by_chunk.lock().unwrap().extend(unresolved.into_iter().map(|address| (address, batch.clone())));
    }

    pub fn get(&self, address: &XorName) -> Option<Arc<UnfinishedBatch>> {
        self.by_chunk.lock().unwrap().get(address).cloned()
    }

    /// Forgets chunks of `batch` that are stored, or were not paid for after all.
    pub fn remove<'a>(&self, batch: &Arc<UnfinishedBatch>, addresses: impl IntoIterator<Item = &'a XorName>) {
        let mut by_chunk = self.by_chunk.lock().unwrap();
        for address in addresses {
            if by_chunk.get(address).is_some_and(|current| Arc::ptr_eq(current, batch)) {
                by_chunk.remove(address);
            }
        }
    }
}
