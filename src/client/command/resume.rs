use std::sync::Arc;
use std::time::Duration;
use actix_web::web::Data;
use log::{error, info, warn};
use tokio::sync::Mutex;
use tokio::time::sleep;
use crate::client::client_harness::ClientHarness;
use crate::client::command::chunk::create_chunk_command::CreateChunkCommand;
use crate::client::command::pointer::resume_pointer_command::ResumePointerCommand;
use crate::client::command::public_data::create_public_data_command::CreatePublicDataCommand;
use crate::client::command::Command;
use crate::client::write_queue::queue_store::{QueueStore, SavedCommand, SavedWrite};

/// How long to wait for a new connection to find peers, then between attempts to connect.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const RECONNECT_INTERVAL: Duration = Duration::from_secs(60);

/// The writes an earlier run saved but did not finish, oldest first, ready to be queued again. A
/// write that cannot be read stays on disk.
pub fn saved_commands(client_harness: &Data<Mutex<ClientHarness>>, queue_store: &Arc<QueueStore>) -> Vec<Box<dyn Command>> {
    queue_store.resumable().into_iter()
        .filter_map(|saved| {
            let id = saved.id.clone();
            resume(saved, client_harness.clone(), queue_store.clone())
                .inspect_err(|e| error!("cannot resume queued write [{}]: {}", id, e)).ok()
        })
        .collect()
}

fn resume(saved: SavedCommand, client_harness: Data<Mutex<ClientHarness>>, queue_store: Arc<QueueStore>) -> Result<Box<dyn Command>, String> {
    let id = u128::from_str_radix(&saved.id, 16).map_err(|e| e.to_string())?;
    Ok(match saved.write.clone() {
        SavedWrite::Chunk { address } =>
            Box::new(CreateChunkCommand::resume(id, client_harness, address, saved, queue_store)),
        SavedWrite::PublicData { address, chunks } =>
            Box::new(CreatePublicDataCommand::resume(id, client_harness, address, chunks, saved, queue_store)),
        SavedWrite::Pointer(pointer) =>
            Box::new(ResumePointerCommand::new(id, client_harness, saved, pointer, queue_store)?),
    })
}

/// Waits until saved writes can run. Commands give up after about a minute of failures, so resuming
/// them while AntTP is offline (e.g. as the computer starts) or the disk is full would lose them.
pub async fn wait_until_ready(client_harness: Data<Mutex<ClientHarness>>, queue_store: Arc<QueueStore>) {
    while let Err(e) = queue_store.run(|store| store.check_writable()).await {
        warn!("cannot save payments, so queued writes are not resumed: trying again in {:?}: {}", RECONNECT_INTERVAL, e);
        sleep(RECONNECT_INTERVAL).await;
    }
    wait_until_online(client_harness).await;
}

async fn wait_until_online(client_harness: Data<Mutex<ClientHarness>>) {
    loop {
        // not in the match, which would hold the lock while waiting
        let client = client_harness.get_ref().lock().await.get_client().await;
        match client {
            Ok(client) => {
                for _ in 0..CONNECT_TIMEOUT.as_secs() {
                    if client.network().health().await.write_ready {
                        info!("connected: resuming queued writes");
                        return;
                    }
                    sleep(Duration::from_secs(1)).await;
                }
                warn!("too few peers to resume queued writes: trying again in {:?}", RECONNECT_INTERVAL);
            }
            Err(e) => warn!("cannot connect to resume queued writes: trying again in {:?}: {}", RECONNECT_INTERVAL, e),
        }
        // the idle disconnect drops a client that found no peers meanwhile, so the next one is new
        sleep(RECONNECT_INTERVAL).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ant_core::data::{ml_dsa_65, DataChunk, Pointer, PointerTarget, PointerTargetKind};
    use bytes::Bytes;
    use clap::Parser;
    use evmlib::Network;
    use crate::client::command::pointer::create_pointer_command::CreatePointerCommand;
    use crate::config::anttp_config::AntTpConfig;

    fn open(directory: &tempfile::TempDir) -> (Arc<QueueStore>, Data<Mutex<ClientHarness>>) {
        let store = Arc::new(QueueStore::open(directory.path(), 1024));
        let config = AntTpConfig::try_parse_from(&["anttp"]).unwrap();
        let harness = Data::new(Mutex::new(ClientHarness::new(Network::ArbitrumOne, config, store.clone())));
        (store, harness)
    }

    #[test]
    fn test_saved_writes_are_resumed_in_order_as_they_were() {
        let directory = tempfile::tempdir().unwrap();
        let chunk = |byte| DataChunk::from_content(Bytes::from(vec![byte; 8]));
        let (owner, secret_key) = ml_dsa_65().generate_keypair_from_seed(&[1; 32]);
        let pointer = Pointer::create(&secret_key, &owner, PointerTarget::new(PointerTargetKind::Chunk, chunk(1).address)).unwrap();
        let describe = |command: &Box<dyn Command>| (command.id(), command.name(), command.properties(), command.key(), command.order(),
            command.stores(), command.needs(), command.chunk_count());

        let saved: Vec<_> = {
            let (store, harness) = open(&directory);
            let commands: Vec<Box<dyn Command>> = vec![
                Box::new(CreatePublicDataCommand::new(harness.clone(), chunk(1).address, vec![chunk(1), chunk(2)], store.clone())),
                Box::new(CreatePointerCommand::new(harness.clone(), secret_key, &pointer, store.clone())),
                Box::new(CreateChunkCommand::new(harness, chunk(3), store.clone())),
            ];
            commands.iter().for_each(|command| command.save().unwrap());
            commands.iter().map(describe).collect()
        };

        let (store, harness) = open(&directory);
        let resumed = saved_commands(&harness, &store);
        assert_eq!(resumed.iter().map(describe).collect::<Vec<_>>(), saved);
        assert_eq!(saved[0].7, 2, "both chunks count towards a full batch");
        // the pointer waits for the data it points to
        assert!(saved[0].5.is_some() && saved[0].5 == saved[1].6);

        // and are deleted once they finish
        resumed.iter().for_each(|command| command.finished(None));
        assert!(store.commands().is_empty() && store.chunk(&chunk(1).address).unwrap().is_none());
    }
}
