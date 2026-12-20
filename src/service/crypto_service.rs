use std::collections::HashMap;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use saorsa_pqc::api::sig::MlDsaVariant;
use saorsa_pqc::ml_dsa_65;
use saorsa_pqc::api::{MlDsaPublicKey, MlDsaSignature};
use crate::config::anttp_config::AntTpConfig;
use crate::error::crypto_error::CryptoError;
pub use crate::service::identity_service::KeyStatus;

#[derive(Debug, Serialize, Deserialize, ToSchema, Clone, Default)]
pub struct Crypto {
    pub signature: Option<String>,
    /// `true` or `false`, or `pending` when the signature and the chain of an identity are valid,
    /// but the status of its key could not be found. Only set in responses
    pub verified: Option<Verified>,
    /// Status of the key of the identity document that was given instead of a public key:
    /// current, superseded, compromised or unresolved
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(read_only)]
    pub key_status: Option<KeyStatus>,
    /// Address of the first document of the identity that was given instead of a public key
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(read_only)]
    pub identity: Option<String>,
    /// Address of the newest document of the identity, as far as it could be followed
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(read_only)]
    pub head: Option<String>,
}

impl Crypto {
    pub fn new(signature: Option<String>) -> Self {
        Crypto { signature, ..Default::default() }
    }
}

/// Whether a signature is verified. It is `true` or `false` in JSON, or `"pending"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verified {
    True,
    False,
    /// The signature and the chain of the identity are valid, but the key status is unresolved
    Pending,
}

impl From<bool> for Verified {
    fn from(verified: bool) -> Self {
        if verified { Verified::True } else { Verified::False }
    }
}

impl std::fmt::Display for Verified {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Verified::True => "true",
            Verified::False => "false",
            Verified::Pending => "pending",
        })
    }
}

impl Serialize for Verified {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Verified::True => serializer.serialize_bool(true),
            Verified::False => serializer.serialize_bool(false),
            Verified::Pending => serializer.serialize_str("pending"),
        }
    }
}

impl<'de> Deserialize<'de> for Verified {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Value { Bool(bool), Text(String) }
        match Value::deserialize(deserializer)? {
            Value::Bool(verified) => Ok(Verified::from(verified)),
            Value::Text(text) => match text.as_str() {
                "true" => Ok(Verified::True),
                "false" => Ok(Verified::False),
                "pending" => Ok(Verified::Pending),
                other => Err(serde::de::Error::custom(format!("verified must be true, false or pending, not [{}]", other))),
            },
        }
    }
}

impl utoipa::PartialSchema for Verified {
    fn schema() -> utoipa::openapi::RefOr<utoipa::openapi::schema::Schema> {
        use utoipa::openapi::schema::{ObjectBuilder, OneOfBuilder, Schema, Type};
        Schema::OneOf(OneOfBuilder::new()
            .item(ObjectBuilder::new().schema_type(Type::Boolean))
            .item(ObjectBuilder::new().schema_type(Type::String).enum_values(Some(["pending"])))
            .description(Some("true or false, or pending when the signature and the chain of an identity are valid, but the status of its key could not be found"))
            .build()).into()
    }
}

impl ToSchema for Verified {}

#[derive(Debug, Serialize, Deserialize, ToSchema, Clone)]
pub struct CryptoContent {
    pub content: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, ToSchema, Clone)]
pub struct PublicKey {
    /// ML-DSA-65 public key as a hex string
    pub public_key: String,
}

#[derive(Debug, Clone)]
pub struct CryptoService {
    ant_tp_config: AntTpConfig,
}

impl CryptoService {
    pub fn new(ant_tp_config: AntTpConfig) -> Self {
        Self { ant_tp_config }
    }

    /// The public key of the app key, for others to verify what `sign` signs.
    pub fn get_public_key(&self) -> Result<PublicKey, CryptoError> {
        match self.ant_tp_config.get_app_public_key() {
            Ok(public_key) => Ok(PublicKey { public_key: hex::encode(public_key.to_bytes()) }),
            Err(_) => Err(CryptoError::PublicKeyNotFound("no app private seed is configured".to_string())),
        }
    }

    pub fn sign_map(&self, mut data_map: HashMap<String, Crypto>) -> HashMap<String, Crypto> {
        for (data_hex, crypto_struct) in data_map.iter_mut() {
            match self.sign(data_hex) {
                Some(signature_hex) => {
                    crypto_struct.signature = Some(signature_hex);
                    crypto_struct.verified = Some(Verified::True);
                }
                None => {
                    crypto_struct.verified = Some(Verified::False);
                }
            }
        }
        data_map
    }

    pub fn sign(&self, data_hex: &str) -> Option<String> {
        match self.ant_tp_config.get_app_private_key() {
            Ok(app_private_key) => {
                let dsa = ml_dsa_65();
                match hex::decode(data_hex) {
                    Ok(data_bytes) => {
                        let signature = dsa.sign(&app_private_key, data_bytes.as_slice()).ok()?;
                        Some(hex::encode(signature.to_bytes()))
                    }
                    Err(_) => None,
                }
            }
            Err(_) => None,
        }
    }

    pub fn verify_map(&self, public_key: String, mut data_map: HashMap<String, Crypto>) -> HashMap<String, Crypto> {
        for (data_hex, crypto_struct) in data_map.iter_mut() {
            let signature = crypto_struct.signature.clone().unwrap_or_default();
            let is_verified = self.verify(&public_key, &signature, data_hex);
            crypto_struct.verified = Some(Verified::from(is_verified));
        }
        data_map
    }

    pub fn verify(&self, public_key_hex: &str, signature_hex: &str, data_hex: &str) -> bool {
        let public_key_bytes = match hex::decode(public_key_hex) {
            Ok(bytes) => bytes,
            Err(_) => return false,
        };
        let signature_bytes = match hex::decode(signature_hex) {
            Ok(bytes) => bytes,
            Err(_) => return false,
        };
        let data_bytes = match hex::decode(data_hex) {
            Ok(bytes) => bytes,
            Err(_) => return false,
        };

        // from_bytes checks the lengths
        let public_key = match MlDsaPublicKey::from_bytes(MlDsaVariant::MlDsa65, public_key_bytes.as_slice()) {
            Ok(pk) => pk,
            Err(_) => return false,
        };
        let signature = match MlDsaSignature::from_bytes(MlDsaVariant::MlDsa65, signature_bytes.as_slice()) {
            Ok(sig) => sig,
            Err(_) => return false,
        };

        let dsa = ml_dsa_65();
        dsa.verify(&public_key, &data_bytes, &signature).unwrap_or(false)
    }

    /*pub fn encrypt_map(&self, public_key: String, mut data_map: HashMap<String, CryptoContent>) -> HashMap<String, CryptoContent> {
        for (data_base64, crypto_content_struct) in data_map.iter_mut() {
            match self.encrypt(&public_key, data_base64) {
                Some(encrypted_bytes) => {
                    crypto_content_struct.content = Some(general_purpose::STANDARD.encode(encrypted_bytes));
                }
                None => {
                    crypto_content_struct.content = None;
                }
            }
        }
        data_map
    }*/

    /*pub fn encrypt(&self, public_key_hex: &str, data_base64: &str) -> Option<Vec<u8>> {
        let public_key_bytes = match hex::decode(public_key_hex) {
            Ok(bytes) => bytes,
            Err(_) => return None,
        };
        let data_bytes = match general_purpose::STANDARD.decode(data_base64) {
            Ok(bytes) => bytes,
            Err(_) => return None,
        };

        if public_key_bytes.len() != 48 {
            return None;
        }
        let public_key = match MlDsaPublicKey::from_bytes(MlDsaVariant::MlDsa65, public_key_bytes.as_slice()) {
            Ok(pk) => pk,
            Err(_) => return None,
        };
        
        Some(public_key.encrypt(&data_bytes).to_bytes())
    }*/

    /*pub fn decrypt_map(&self, mut data_map: HashMap<String, CryptoContent>) -> HashMap<String, CryptoContent> {
        for (data_base64, crypto_content_struct) in data_map.iter_mut() {
            match self.decrypt(data_base64) {
                Some(decrypted_bytes) => {
                    crypto_content_struct.content = Some(general_purpose::STANDARD.encode(decrypted_bytes));
                }
                None => {
                    crypto_content_struct.content = None;
                }
            }
        }
        data_map
    }*/

    /*pub fn decrypt(&self, data_base64: &str) -> Option<Vec<u8>> {
        let app_private_key = match self.ant_tp_config.get_app_private_key() {
            Ok(key) => key,
            Err(_) => return None,
        };
        let data_bytes = match general_purpose::STANDARD.decode(data_base64) {
            Ok(bytes) => bytes,
            Err(_) => return None,
        };

        let ciphertext = match blsttc::Ciphertext::from_bytes(&data_bytes) {
            Ok(ct) => ct,
            Err(_) => return None,
        };

        app_private_key.decrypt(&ciphertext)
    }*/
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    const DATA: &[u8] = b"test data";

    fn create_service() -> CryptoService {
        CryptoService::new(AntTpConfig::parse_from(&["anttp"]))
    }

    fn create_service_with_app_seed() -> CryptoService {
        CryptoService::new(AntTpConfig::parse_from(&["anttp", "--app-private-seed", "my long private app seed"]))
    }

    /// A public key, and its signature of the data, made without the service.
    fn sign_with_new_key(data: &[u8]) -> (String, String) {
        let dsa = ml_dsa_65();
        let (public_key, secret_key) = dsa.generate_keypair().unwrap();
        let signature = dsa.sign(&secret_key, data).unwrap();
        (hex::encode(public_key.to_bytes()), hex::encode(signature.to_bytes()))
    }

    fn data_map(data_hex: &str, signature: Option<String>) -> HashMap<String, Crypto> {
        HashMap::from([(data_hex.to_string(), Crypto::new(signature))])
    }

    #[test]
    fn test_verify_success() {
        let (public_key, signature) = sign_with_new_key(DATA);
        let data_hex = hex::encode(DATA);

        let result = create_service().verify_map(public_key, data_map(&data_hex, Some(signature)));

        assert_eq!(result[&data_hex].verified, Some(Verified::True));
    }

    #[test]
    fn test_verify_failure() {
        let (public_key, signature) = sign_with_new_key(b"other data");
        let data_hex = hex::encode(DATA);

        let result = create_service().verify_map(public_key, data_map(&data_hex, Some(signature)));

        assert_eq!(result[&data_hex].verified, Some(Verified::False));
    }

    #[test]
    fn test_verify_with_different_key() {
        let (_, signature) = sign_with_new_key(DATA);
        let (other_public_key, _) = sign_with_new_key(DATA);

        assert!(!create_service().verify(&other_public_key, &signature, &hex::encode(DATA)));
    }

    #[test]
    fn test_verify_invalid_input() {
        let service = create_service();
        let (public_key, signature) = sign_with_new_key(DATA);
        let data_hex = hex::encode(DATA);
        assert!(service.verify(&public_key, &signature, &data_hex));

        // empty, not hex, one byte short, one byte long, the size of the BLS type, and the right length but not valid
        let invalid = |valid: &str, bls_size: usize| vec![
            "".to_string(), "not hex".to_string(), valid[2..].to_string(), format!("{}00", valid),
            "ab".repeat(bls_size), "ff".repeat(valid.len() / 2),
        ];
        for invalid_public_key in invalid(&public_key, 48) {
            assert!(!service.verify(&invalid_public_key, &signature, &data_hex), "{}", invalid_public_key);
        }
        for invalid_signature in invalid(&signature, 96) {
            assert!(!service.verify(&public_key, &invalid_signature, &data_hex), "{}", invalid_signature);
        }
        assert!(!service.verify(&public_key, &signature, "not hex"));
        // no signature given
        assert_eq!(service.verify_map(public_key, data_map(&data_hex, None))[&data_hex].verified, Some(Verified::False));
    }

    #[test]
    fn test_sign_individual_success() {
        let service = create_service_with_app_seed();
        let data_hex = hex::encode(DATA);

        let signature = service.sign(&data_hex).unwrap();

        assert!(service.verify(&service.get_public_key().unwrap().public_key, &signature, &data_hex));
    }

    #[test]
    fn test_sign_success() {
        let service = create_service_with_app_seed();
        let data_hex = hex::encode(DATA);

        let result = service.sign_map(data_map(&data_hex, None));

        assert_eq!(result[&data_hex].verified, Some(Verified::True));
        let signature = result[&data_hex].signature.as_ref().unwrap();
        assert!(service.verify(&service.get_public_key().unwrap().public_key, signature, &data_hex));
    }

    #[test]
    fn test_sign_without_app_seed() {
        let data_hex = hex::encode(DATA);

        let result = create_service().sign_map(data_map(&data_hex, None));

        assert_eq!(result[&data_hex].verified, Some(Verified::False));
        assert!(result[&data_hex].signature.is_none());
    }

    #[test]
    fn test_get_public_key_without_app_seed() {
        assert!(matches!(create_service().get_public_key(), Err(CryptoError::PublicKeyNotFound(_))));
    }
}

/* Encryption is not supported now, and these tests use the BLS keys it had.

    #[test]
    fn test_encrypt_success() {
        let secret_key = SecretKey::random();
        let public_key_hex = hex::encode(secret_key.public_key().to_bytes());
        let data = b"test data";
        let data_base64 = general_purpose::STANDARD.encode(data);

        let ant_tp_config = AntTpConfig::parse_from(&["anttp"]);
        let service = CryptoService::new(ant_tp_config);
        let encrypted_bytes = service.encrypt(&public_key_hex, &data_base64);

        assert!(encrypted_bytes.is_some());
        let encrypted_bytes = encrypted_bytes.unwrap();
        
        let ciphertext = blsttc::Ciphertext::from_bytes(&encrypted_bytes).unwrap();
        
        let decrypted_data = secret_key.decrypt(&ciphertext).unwrap();
        assert_eq!(decrypted_data, data);
    }

    #[test]
    fn test_encrypt_map_success() {
        let secret_key = SecretKey::random();
        let public_key_hex = hex::encode(secret_key.public_key().to_bytes());
        let data = b"test data";
        let data_base64 = general_purpose::STANDARD.encode(data);

        let mut data_map = HashMap::new();
        data_map.insert(data_base64.clone(), CryptoContent {
            content: None,
        });

        let ant_tp_config = AntTpConfig::parse_from(&["anttp"]);
        let service = CryptoService::new(ant_tp_config);
        let result = service.encrypt_map(public_key_hex, data_map);

        let crypto_content_struct = result.get(&data_base64).unwrap();
        assert!(crypto_content_struct.content.is_some());
        
        let encrypted_base64 = crypto_content_struct.content.as_ref().unwrap();
        let encrypted_bytes = general_purpose::STANDARD.decode(encrypted_base64).unwrap();
        
        let ciphertext = blsttc::Ciphertext::from_bytes(&encrypted_bytes).unwrap();
        
        let decrypted_data = secret_key.decrypt(&ciphertext).unwrap();
        assert_eq!(decrypted_data, data);
    }

    #[test]
    fn test_decrypt_success() {
        let secret_key = SecretKey::random();
        let app_private_key_hex = secret_key.to_hex();
        let data = b"test data";
        let encrypted_data = secret_key.public_key().encrypt(data).to_bytes();
        let encrypted_data_base64 = general_purpose::STANDARD.encode(encrypted_data);

        let ant_tp_config = AntTpConfig::parse_from(&["anttp", "--app-private-seed", &app_private_key_hex]);
        let service = CryptoService::new(ant_tp_config);
        let decrypted_bytes = service.decrypt(&encrypted_data_base64);

        assert!(decrypted_bytes.is_some());
        assert_eq!(decrypted_bytes.unwrap(), data);
    }

    #[test]
    fn test_decrypt_map_success() {
        let secret_key = SecretKey::random();
        let app_private_key_hex = secret_key.to_hex();
        let data = b"test data";
        let encrypted_data = secret_key.public_key().encrypt(data).to_bytes();
        let encrypted_data_base64 = general_purpose::STANDARD.encode(encrypted_data);

        let mut data_map = HashMap::new();
        data_map.insert(encrypted_data_base64.clone(), CryptoContent {
            content: None,
        });

        let ant_tp_config = AntTpConfig::parse_from(&["anttp", "--app-private-seed", &app_private_key_hex]);
        let service = CryptoService::new(ant_tp_config);
        let result = service.decrypt_map(data_map);

        let decrypted_content_base64 = result.get(&encrypted_data_base64).unwrap().content.as_ref().unwrap();
        let decrypted_bytes = general_purpose::STANDARD.decode(decrypted_content_base64).unwrap();
        assert_eq!(decrypted_bytes, data);
    }
*/
