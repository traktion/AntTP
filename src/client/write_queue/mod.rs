//! Keeps queued network writes, and what was paid for them, safe until they are stored.
//!
//! - [`queue_store`] saves writes and their payments to disk, so they survive a restart.
//! - [`payment_journal`] makes a payment at most once, by saving it before it is sent and following
//!   it up afterwards. Both chunk batches and pointer writes pay through it.
//! - [`waiting_writes`] holds writes back until there are enough chunks to fill a batch, the batch
//!   window ends or the queue is flushed, and drops them if it is cleared.
//! - [`chunk_batcher`] gathers chunks into batches, so that each batch is paid for in one transaction.
//! - [`chunk_upload`] pays for and stores one batch, saving each step.
//! - [`unfinished_batches`] finds the batch that a chunk may already be paid for in, so that it is
//!   finished there rather than paid for again.
//!
//! The commands that use these are in [`crate::client::command`].

pub mod chunk_batcher;
pub mod chunk_upload;
pub mod payment_journal;
pub mod queue_store;
pub mod unfinished_batches;
pub mod waiting_writes;
