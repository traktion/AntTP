use tonic::{Request, Response, Status};
use actix_web::web::Data;
use std::collections::HashMap;
use crate::error::crypto_error::CryptoError;
use crate::controller::StoreType;
use crate::service::crypto_service::{CryptoService, Crypto as ServiceCrypto, Verified/*, CryptoContent as ServiceCryptoContent*/};
use crate::service::identity_service::IdentityService;

pub mod crypto_proto {
    tonic::include_proto!("crypto");
}

pub use crypto_proto::crypto_service_server::CryptoServiceServer;
use crypto_proto::crypto_service_server::CryptoService as CryptoServiceTrait;
use crypto_proto::{Crypto, CryptoRequest, CryptoResponse, GetPublicKeyRequest, PublicKeyResponse/*, CryptoContent, CryptoContentRequest, CryptoContentResponse*/};

pub struct CryptoHandler {
    crypto_service: Data<CryptoService>,
    identity_service: Data<IdentityService>,
}

impl CryptoHandler {
    pub fn new(crypto_service: Data<CryptoService>, identity_service: Data<IdentityService>) -> Self {
        Self { crypto_service, identity_service }
    }

    fn build_crypto_data_map(&self, crypto: Vec<Crypto>) -> HashMap<String, ServiceCrypto> {
        let mut data_map = HashMap::new();
        for v in crypto {
            data_map.insert(v.data, ServiceCrypto::new(v.signature));
        }
        data_map
    }

    /*fn build_crypto_content_data_map(&self, crypto_content: Vec<CryptoContent>) -> HashMap<String, ServiceCryptoContent> {
        let mut data_map = HashMap::new();
        for v in crypto_content {
            data_map.insert(v.data, ServiceCryptoContent {
                content: v.content,
            });
        }
        data_map
    }*/
}

impl Crypto {
    fn from_service(data: String, crypto: ServiceCrypto) -> Self {
        Crypto {
            data,
            signature: crypto.signature,
            verified: crypto.verified == Some(Verified::True),
            pending: crypto.verified == Some(Verified::Pending),
            key_status: crypto.key_status.map(|key_status| key_status.to_string()),
            identity: crypto.identity,
            head: crypto.head,
        }
    }
}

impl From<CryptoError> for Status {
    fn from(error: CryptoError) -> Self {
        match error {
            CryptoError::PublicKeyNotFound(_) => Status::not_found(error.to_string()),
        }
    }
}

#[tonic::async_trait]
impl CryptoServiceTrait for CryptoHandler {
    async fn verify(
        &self,
        request: Request<CryptoRequest>,
    ) -> Result<Response<CryptoResponse>, Status> {
        let req = request.into_inner();
        let public_key = req.public_key.clone().unwrap_or_default();
        
        let data_map = self.build_crypto_data_map(req.crypto);

        let store_type = StoreType::from(req.store_type.unwrap_or_default());
        let result_map = self.identity_service.verify_map(public_key, data_map, store_type).await;

        let crypto_results = result_map.into_iter().map(|(data, v)| Crypto::from_service(data, v)).collect();

        Ok(Response::new(CryptoResponse {
            public_key: req.public_key,
            crypto: crypto_results,
        }))
    }

    async fn sign(
        &self,
        request: Request<CryptoRequest>,
    ) -> Result<Response<CryptoResponse>, Status> {
        let req = request.into_inner();
        
        let data_map = self.build_crypto_data_map(req.crypto);

        let result_map = self.crypto_service.sign_map(data_map);

        let crypto_results = result_map.into_iter().map(|(data, v)| Crypto::from_service(data, v)).collect();

        Ok(Response::new(CryptoResponse {
            public_key: None, // public_key not relevant for sign in response usually, or we could return app public key
            crypto: crypto_results,
        }))
    }

    async fn get_public_key(
        &self,
        _request: Request<GetPublicKeyRequest>,
    ) -> Result<Response<PublicKeyResponse>, Status> {
        let public_key = self.crypto_service.get_public_key()?.public_key;
        Ok(Response::new(PublicKeyResponse { public_key }))
    }

    /*async fn encrypt(
        &self,
        request: Request<CryptoContentRequest>,
    ) -> Result<Response<CryptoContentResponse>, Status> {
        let req = request.into_inner();
        let public_key = req.public_key.unwrap_or_default();

        let data_map = self.build_crypto_content_data_map(req.crypto_content);

        let result_map = self.crypto_service.encrypt_map(public_key.clone(), data_map);

        let crypto_results = result_map.into_iter().map(|(data, v)| {
            CryptoContent {
                data,
                content: v.content,
            }
        }).collect();

        Ok(Response::new(CryptoContentResponse {
            public_key: Some(public_key),
            crypto_content: crypto_results,
        }))
    }*/

    /*async fn decrypt(
        &self,
        request: Request<CryptoContentRequest>,
    ) -> Result<Response<CryptoContentResponse>, Status> {
        let req = request.into_inner();

        let data_map = self.build_crypto_content_data_map(req.crypto_content);

        let result_map = self.crypto_service.decrypt_map(data_map);

        let crypto_results = result_map.into_iter().map(|(data, v)| {
            CryptoContent {
                data,
                content: v.content,
            }
        }).collect();

        Ok(Response::new(CryptoContentResponse {
            public_key: None,
            crypto_content: crypto_results,
        }))
    }*/
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use crate::config::anttp_config::AntTpConfig;

    fn create_handler(args: &[&str]) -> CryptoHandler {
        let config = AntTpConfig::parse_from([&["anttp"], args].concat());
        CryptoHandler::new(Data::new(CryptoService::new(config.clone())), Data::new(IdentityService::without_lookups(config)))
    }

    #[tokio::test]
    async fn test_sign_then_verify_grpc() {
        let handler = create_handler(&["--app-private-seed", "my long private app seed"]);
        let data_hex = hex::encode(b"hello world");
        let public_key = handler.get_public_key(Request::new(GetPublicKeyRequest {})).await.unwrap().into_inner().public_key;

        let signed = handler.sign(Request::new(CryptoRequest {
            public_key: None,
            crypto: vec![Crypto { data: data_hex.clone(), ..Default::default() }],
            store_type: None,
        })).await.unwrap().into_inner();
        assert_eq!(signed.crypto.len(), 1);
        assert!(signed.crypto[0].verified);
        assert!(signed.crypto[0].signature.is_some());

        let verified = handler.verify(Request::new(CryptoRequest {
            public_key: Some(public_key.clone()),
            crypto: vec![Crypto { verified: false, ..signed.crypto[0].clone() }],
            store_type: None,
        })).await.unwrap().into_inner();
        assert_eq!(verified.public_key, Some(public_key));
        assert_eq!(verified.crypto.len(), 1);
        assert!(verified.crypto[0].verified);
        assert_eq!(verified.crypto[0].data, data_hex);
    }

    #[tokio::test]
    async fn test_get_public_key_without_app_seed_grpc() {
        let status = create_handler(&[]).get_public_key(Request::new(GetPublicKeyRequest {})).await.unwrap_err();

        assert_eq!(status.code(), tonic::Code::NotFound);
        assert_eq!(status.message(), "public key not found: no app private seed is configured");
    }
}

/* Encryption is not supported now, and these tests use the BLS keys it had.

    #[tokio::test]
    async fn test_encrypt_grpc() {
        let secret_key = SecretKey::random();
        let public_key = hex::encode(secret_key.public_key().to_bytes());
        let data = b"hello world";
        let data_base64 = base64::engine::general_purpose::STANDARD.encode(data);

        let ant_tp_config = crate::config::anttp_config::AntTpConfig::parse_from(&["anttp"]);
        let crypto_service = Data::new(CryptoService::new(ant_tp_config));
        let handler = CryptoHandler::new(crypto_service);

        let request = Request::new(CryptoContentRequest {
            public_key: Some(public_key.clone()),
            crypto_content: vec![CryptoContent {
                data: data_base64.clone(),
                content: None,
            }],
        });

        let response = handler.encrypt(request).await.unwrap();
        let inner = response.into_inner();

        assert_eq!(inner.public_key, Some(public_key));
        assert_eq!(inner.crypto_content.len(), 1);
        assert!(inner.crypto_content[0].content.is_some());
        assert_eq!(inner.crypto_content[0].data, data_base64);
    }

    #[tokio::test]
    async fn test_decrypt_grpc() {
        let secret_key = SecretKey::random();
        let app_private_key_hex = secret_key.to_hex();
        let data = b"hello world";
        let encrypted_data = secret_key.public_key().encrypt(data).to_bytes();
        let encrypted_data_base64 = base64::engine::general_purpose::STANDARD.encode(encrypted_data);

        let ant_tp_config = crate::config::anttp_config::AntTpConfig::parse_from(&["anttp", "--app-private-seed", &app_private_key_hex]);
        let crypto_service = Data::new(CryptoService::new(ant_tp_config));
        let handler = CryptoHandler::new(crypto_service);

        let request = Request::new(CryptoContentRequest {
            public_key: None,
            crypto_content: vec![CryptoContent {
                data: encrypted_data_base64.clone(),
                content: None,
            }],
        });

        let response = handler.decrypt(request).await.unwrap();
        let inner = response.into_inner();

        assert_eq!(inner.crypto_content.len(), 1);
        assert!(inner.crypto_content[0].content.is_some());
        
        let decrypted_base64 = inner.crypto_content[0].content.as_ref().unwrap();
        let decrypted_bytes = base64::engine::general_purpose::STANDARD.decode(decrypted_base64).unwrap();
        assert_eq!(decrypted_bytes, data);
    }
*/
