#![cfg_attr(test, warn(unused_imports, unused_variables, dead_code))]
pub mod archive_service;
pub mod file_service;
pub mod pointer_service;
pub mod resolver_service;
pub mod archive_helper;
pub mod html_directory_renderer;
pub mod chunk_service;
pub mod public_data_service;
pub mod command_service;
pub mod header_builder;
//pub mod access_checker;
//pub mod bookmark_resolver;
pub mod pointer_name_resolver;
pub mod pnr_service;
//pub mod key_value_service;
pub mod crypto_service;

use crate::config::anttp_config::AntTpConfig;
use crate::controller::DataKey;
use crate::error::CreateError;
use ant_core::data::XorName;
use hex::FromHex;
use crate::error::chunk_error::ChunkError;
use crate::error::pointer_error::PointerError;
use crate::model::pnr::PnrRecord;
use std::collections::HashMap;
use saorsa_pqc::api::sig::{ml_dsa_65, MlDsaPublicKey, MlDsaSecretKey, MlDsaVariant};

/// IDs of queued commands, as returned to clients. They are strings, as a `u128` does not fit in a
/// JavaScript number.
pub fn command_ids(ids: &[u128]) -> Vec<String> {
    ids.iter().map(u128::to_string).collect()
}

pub fn get_secret_key(ant_tp_config: &AntTpConfig, data_key: DataKey) -> Result<MlDsaSecretKey, CreateError> {
    match data_key {
        DataKey::Resolver => ant_tp_config.get_resolver_private_key(),
        DataKey::Personal => ant_tp_config.get_app_private_key(),
        DataKey::Custom(key) => match MlDsaSecretKey::from_bytes(
            MlDsaVariant::MlDsa65,
            hex::decode(key).unwrap_or(vec![]).as_slice())
        {
            Ok(secret_key) => Ok(secret_key),
            Err(e) => Err(CreateError::DataKeyMissing(e.to_string()))
        }
    }
}

/// BLAKE3 derive-key context for named pointer seeds. Changing this orphans every named pointer.
const POINTER_SEED_CONTEXT: &'static str = "anttp.pointer.seed.v1";

/// Deterministically derive the ML-DSA-65 key pair (as required by pointers) for a named
/// pointer owned by `secret_key`. The 32-byte seed is BLAKE3 derive-key over the owner key bytes
/// followed by the name; the owner key length is fixed per variant, so the input is unambiguous.
pub fn pointer_key_from_name(secret_key: &MlDsaSecretKey, name: &str) -> (MlDsaPublicKey, MlDsaSecretKey) {
    let mut hasher = blake3::Hasher::new_derive_key(POINTER_SEED_CONTEXT);
    hasher.update(&secret_key.to_bytes());
    hasher.update(name.as_bytes());
    ml_dsa_65().generate_keypair_from_seed(hasher.finalize().as_bytes())
}

pub fn validate_immutable_address(address: &str) -> Result<(), ChunkError> {
    if address.len() != 64 || XorName::from_hex(address).is_err() {
        return Err(ChunkError::CreateError(CreateError::InvalidData(format!(
            "Invalid immutable address: address must be a 64-character hex string, got '{}'",
            address
        ))));
    }
    Ok(())
}

pub fn validate_immutable_addresses(records: &HashMap<String, PnrRecord>) -> Result<(), PointerError> {
    for (key, record) in records {
        if let Err(e) = validate_immutable_address(&record.address) {
            return Err(PointerError::CreateError(CreateError::InvalidData(format!(
                "Invalid immutable address for record '{}': {}",
                key, e
            ))));
        }
    }
    Ok(())
}