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
pub mod crypto_service;
pub mod identity_service;
pub mod identity_filter_service;
pub mod content_hash_service;

use crate::config::anttp_config::AntTpConfig;
use crate::controller::DataSeed;
use crate::error::CreateError;
use ant_core::data::XorName;
use hex::FromHex;
use crate::error::chunk_error::ChunkError;
use crate::error::pointer_error::PointerError;
use crate::model::pnr::{PnrRecord, PnrRecordContent};
use std::collections::HashMap;
use saorsa_pqc::api::sig::{ml_dsa_65, MlDsaPublicKey, MlDsaSecretKey};

/// IDs of queued commands, as returned to clients. They are strings, as a `u128` does not fit in a
/// JavaScript number.
pub fn command_ids(ids: &[u128]) -> Vec<String> {
    ids.iter().map(u128::to_string).collect()
}

pub fn get_secret_key(ant_tp_config: &AntTpConfig, data_seed: DataSeed) -> Result<MlDsaSecretKey, CreateError> {
    match data_seed {
        DataSeed::Resolver => ant_tp_config.get_resolver_private_key(),
        DataSeed::Personal => ant_tp_config.get_app_private_key(),
        DataSeed::Custom(seed) => Ok(AntTpConfig::get_private_key_from_seed(&seed)),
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

/// An `A` record of an immutable zone needs an immutable address. A `TXT` record has no address.
pub fn validate_immutable_record(record: &PnrRecord) -> Result<(), CreateError> {
    match record.content() {
        Ok(PnrRecordContent::Address(address) | PnrRecordContent::Identity(address)) => validate_immutable_address(address).map_err(|e| CreateError::InvalidData(e.to_string())),
        Ok(PnrRecordContent::Text(_)) => Ok(()),
        Err(e) => Err(CreateError::InvalidData(e.to_string())),
    }
}

pub fn validate_immutable_records(records: &HashMap<String, PnrRecord>) -> Result<(), PointerError> {
    for (key, record) in records {
        if let Err(e) = validate_immutable_record(record) {
            return Err(PointerError::CreateError(CreateError::InvalidData(format!(
                "Invalid record '{}' for an immutable zone: {}",
                key, e
            ))));
        }
    }
    Ok(())
}