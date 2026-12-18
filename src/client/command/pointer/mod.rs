#![cfg_attr(test, warn(unused_imports, unused_variables, dead_code))]
pub mod create_pointer_command;
pub mod finalize_pointer_command;
pub mod update_pointer_command;
pub mod get_pointer_command;
pub mod paid_pointer_write;
pub mod resume_pointer_command;

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use super::create_pointer_command::CreatePointerCommand;
    use super::finalize_pointer_command::FinalizePointerCommand;
    use super::update_pointer_command::UpdatePointerCommand;
    use crate::client::client_harness::ClientHarness;
    use crate::client::command::Command;
    use crate::client::write_queue::queue_store::QueueStore;
    use crate::config::anttp_config::AntTpConfig;
    use actix_web::web::Data;
    use ant_core::data::{ml_dsa_65, pointer_address, Pointer, PointerTarget, PointerTargetKind, XorName};
    use clap::Parser;
    use evmlib::Network;
    use tokio::sync::Mutex;

    fn harness(store: &Arc<QueueStore>) -> Data<Mutex<ClientHarness>> {
        let config = AntTpConfig::try_parse_from(&["anttp"]).unwrap();
        Data::new(Mutex::new(ClientHarness::new(Network::ArbitrumOne, config, store.clone())))
    }

    #[test]
    fn test_pointer_commands_payload_does_not_leak_secret() {
        let (owner, secret_key) = ml_dsa_65().generate_keypair_from_seed(&[1u8; 32]);
        let target = PointerTarget::new(PointerTargetKind::Chunk, XorName::from([2u8; 32]));
        let address_hex = hex::encode(pointer_address(&owner));
        let secret_hex = hex::encode(secret_key.to_bytes());

        let pointer = Pointer::create(&secret_key, &owner, target).unwrap();
        let store = Arc::new(QueueStore::closed("unused"));
        let create = CreatePointerCommand::new(harness(&store), secret_key.clone(), &pointer, store.clone());
        let update = UpdatePointerCommand::new(harness(&store), secret_key.clone(), &pointer, store.clone());
        let finalize = FinalizePointerCommand::new(harness(&store), secret_key, &pointer, store.clone());
        for (name, payload) in [(create.name(), create.payload()), (update.name(), update.payload()), (finalize.name(), finalize.payload())] {
            assert_eq!(payload.address.as_ref(), Some(&address_hex), "{}", name);
            assert_eq!(payload.target, Some(hex::encode([2u8; 32])), "{}", name);
            assert!(!serde_json::to_string(&payload).unwrap().contains(&secret_hex), "{}", name);
        }
        assert_eq!(create.name(), "CreatePointerCommand");
        assert_eq!(update.name(), "UpdatePointerCommand");
        assert_eq!(finalize.name(), "FinalizePointerCommand");
        assert_ne!(create.action_hash(), update.action_hash());
        assert_ne!(update.action_hash(), finalize.action_hash());
    }
}
