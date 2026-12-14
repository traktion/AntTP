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
    fn test_pointer_commands_properties_do_not_leak_secret() {
        let (owner, secret_key) = ml_dsa_65().generate_keypair_from_seed(&[1u8; 32]);
        let target = PointerTarget::new(PointerTargetKind::Chunk, XorName::from([2u8; 32]));
        let address_hex = hex::encode(pointer_address(&owner));
        let secret_hex = hex::encode(secret_key.to_bytes());

        let pointer = Pointer::create(&secret_key, &owner, target).unwrap();
        let store = Arc::new(QueueStore::closed("unused"));
        let create = CreatePointerCommand::new(harness(&store), secret_key.clone(), &pointer, store.clone());
        let update = UpdatePointerCommand::new(harness(&store), secret_key.clone(), &pointer, store.clone());
        let finalize = FinalizePointerCommand::new(harness(&store), secret_key, &pointer, store.clone());
        for (name, props) in [(create.name(), create.properties()), (update.name(), update.properties()), (finalize.name(), finalize.properties())] {
            assert_eq!(props.get("address").unwrap(), &address_hex, "{}", name);
            assert_eq!(props.get("target").unwrap(), &hex::encode([2u8; 32]), "{}", name);
            assert!(props.values().all(|v| v != &secret_hex), "{}", name);
        }
        assert_eq!(create.name(), "CreatePointerCommand");
        assert_eq!(update.name(), "UpdatePointerCommand");
        assert_eq!(finalize.name(), "FinalizePointerCommand");
        assert_ne!(create.action_hash(), update.action_hash());
        assert_ne!(update.action_hash(), finalize.action_hash());

        for needs in [create.needs(), update.needs(), finalize.needs()] {
            assert_eq!(needs, Some(vec![2u8; 32]));
        }
    }

    #[test]
    fn test_what_pointers_wait_for() {
        let (owner, secret_key) = ml_dsa_65().generate_keypair_from_seed(&[1u8; 32]);
        let store = Arc::new(QueueStore::closed("unused"));
        let pointer_to = |address| Pointer::create(&secret_key, &owner, PointerTarget::new(PointerTargetKind::Pointer, address)).unwrap();

        // only the handover checks that the recipient is there, so it need not have succeeded
        let transfer = FinalizePointerCommand::new(harness(&store), secret_key.clone(), &pointer_to([3u8; 32]), store.clone());
        assert_eq!((transfer.depends_on(), transfer.needs()), (Some(vec![3u8; 32]), None));

        // an earlier write to the pointer itself is followed by key
        let to_itself = pointer_to(pointer_address(&owner));
        assert_eq!(UpdatePointerCommand::new(harness(&store), secret_key.clone(), &to_itself, store.clone()).needs(), None);
    }
}
