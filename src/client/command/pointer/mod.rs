#![cfg_attr(test, warn(unused_imports, unused_variables, dead_code))]
pub mod create_pointer_command;
pub mod finalize_pointer_command;
pub mod update_pointer_command;
pub mod get_pointer_command;
pub mod paid_pointer_write;

#[cfg(test)]
mod tests {
    use super::create_pointer_command::CreatePointerCommand;
    use super::finalize_pointer_command::FinalizePointerCommand;
    use super::update_pointer_command::UpdatePointerCommand;
    use crate::client::client_harness::ClientHarness;
    use crate::client::command::Command;
    use crate::config::anttp_config::AntTpConfig;
    use actix_web::web::Data;
    use ant_core::data::{ml_dsa_65, pointer_address, PointerTarget, PointerTargetKind, XorName};
    use clap::Parser;
    use evmlib::Network;
    use tokio::sync::Mutex;

    fn harness() -> Data<Mutex<ClientHarness>> {
        let config = AntTpConfig::try_parse_from(&["anttp"]).unwrap();
        Data::new(Mutex::new(ClientHarness::new(Network::ArbitrumOne, config)))
    }

    #[test]
    fn test_pointer_commands_properties_do_not_leak_secret() {
        let (owner, secret_key) = ml_dsa_65().generate_keypair_from_seed(&[1u8; 32]);
        let target = PointerTarget::new(PointerTargetKind::Chunk, XorName::from([2u8; 32]));
        let address_hex = hex::encode(pointer_address(&owner));
        let secret_hex = hex::encode(secret_key.to_bytes());

        let create = CreatePointerCommand::new(harness(), secret_key.clone(), owner.clone(), target);
        let update = UpdatePointerCommand::new(harness(), secret_key.clone(), owner.clone(), target);
        let finalize = FinalizePointerCommand::new(harness(), secret_key, owner, target);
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
    }
}
