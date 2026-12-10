#![cfg_attr(test, warn(unused_imports, unused_variables, dead_code))]
use ant_core::data::Client;
use async_trait::async_trait;
use indexmap::IndexMap;
use tokio::sync::MutexGuard;
use crate::client::command::error::CommandError;

/// Where the executor runs a command.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum CommandLane {
    /// Commands with the same key run one at a time, in the order they were sent.
    Keyed(Vec<u8>),
    /// Long-running commands (e.g. whole uploads), kept apart so they do not hold up others.
    Bulk,
}

#[async_trait]
pub trait Command: Send {
    async fn execute(&self) -> Result<(), CommandError>;

    fn action_hash(&self) -> Vec<u8>;

    fn id(&self) -> u128;

    fn name(&self) -> String {
        "Command".to_string()
    }

    fn properties(&self) -> IndexMap<String, String> {
        IndexMap::new()
    }

    /// The lane this command runs on. Commands that must keep their order (e.g. writes to
    /// the same pointer) must share a key; by default, only identical actions do.
    fn lane(&self) -> CommandLane {
        CommandLane::Keyed(self.action_hash())
    }

    /// Keys of other lanes this command depends on: it waits until every command sent
    /// before it with one of these keys has finished.
    fn depends_on(&self) -> Vec<Vec<u8>> {
        vec![]
    }
}

/// Holds the wallet lock for a paid write, so paid writes from different lanes never pay
/// at once. ant-core's single-item payment path (`pay_for_storage`) does not take the
/// wallet lock itself, so concurrent payments would read the same nonce and one would fail.
/// The lock is the wallet's own, so this also waits for payments made by `data_upload`.
pub async fn lock_wallet(client: &Client) -> Option<MutexGuard<'_, ()>> {
    match client.wallet() {
        Some(wallet) => Some(wallet.lock().await),
        None => None,
    }
}

pub mod pointer;
pub mod executor;
pub mod chunk;
pub mod public_data;
pub mod error;
pub mod command_details;
//pub mod access_checker;
//pub mod bookmark_resolver;
