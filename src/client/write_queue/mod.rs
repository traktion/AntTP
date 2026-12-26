//! Keeps queued network writes, and what was paid for them, safe until they are stored.
//!
//! - [`queue_store`] saves writes and their payments to disk, so they survive a restart.
//! - [`payment_journal`] makes a payment at most once, by saving it before it is sent and following
//!   it up afterwards.
//! - [`payment_batcher`] pays for everything that is ready at about the same time in one transaction.
//!   Both chunk batches and pointer writes pay through it.
//! - [`chunk_batcher`] gathers chunks into batches, which are quoted, paid for and stored together.
//! - [`chunk_upload`] pays for and stores one batch, saving each step.
//! - [`unfinished_batches`] finds the batch that a chunk may already be paid for in, so that it is
//!   finished there rather than paid for again.
//! - [`batch_stages`] shows the commands whose chunks are in a batch what stage it is at.
//!
//! The commands that use these are in [`crate::client::command`].

pub mod batch_stages;
pub mod chunk_batcher;
pub mod chunk_upload;
pub mod payment_batcher;
pub mod payment_journal;
pub mod queue_store;
pub mod unfinished_batches;
