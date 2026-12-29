use actix_web::{web, HttpRequest, HttpResponse};
use actix_web::web::Data;
use std::collections::HashMap;
use crate::error::crypto_error::CryptoError;
use crate::controller::get_store_type;
use crate::service::crypto_service::{CryptoService, Crypto, PublicKey};
use crate::service::identity_service::IdentityService;
#[cfg(test)]
use crate::service::crypto_service::Verified;

#[utoipa::path(
    get,
    path = "/crypto/public_key",
    responses(
        (status = OK, description = "Public key of the app key, to verify what it signs", body = PublicKey),
        (status = NOT_FOUND, description = "No app private seed is configured"),
    )
)]
pub async fn get_public_key(crypto_service: Data<CryptoService>) -> Result<HttpResponse, CryptoError> {
    Ok(HttpResponse::Ok().json(crypto_service.get_public_key()?))
}

#[utoipa::path(
    post,
    path = "/crypto/verify/{public_key}",
    params(
        ("public_key" = String, Path, description = "ML-DSA-65 public key as hex string (3,904 characters), or the address of an identity document (64 characters), whose key and chain are checked as well"),
        ("x-store-type", Header, description = "disk only looks up the pointers of an identity in the local cache (default: network). memory is deprecated, and is the same as disk",
        example = "network"),
    ),
    request_body(
        content = HashMap<String, Crypto>,
        description = "Map of data hex to Crypto struct",
        example = json!({
            "68656c6c6f20776f726c64": {
                "signature": "ML-DSA-65 signature as hex string (6,618 characters)"
            }
        })
    ),
    responses(
        (status = OK, description = "Verification results. With an identity, verified is true only if the signature and the chain are valid and the key is current or superseded, \
            and pending if its key status is unresolved. key_status, identity and head are set too", body = HashMap<String, Crypto>),
    )
)]
pub async fn post_verify(
    path: web::Path<String>,
    identity_service: Data<IdentityService>,
    data_map: web::Json<HashMap<String, Crypto>>,
    request: HttpRequest,
) -> HttpResponse {
    let public_key = path.into_inner();
    let result = identity_service.verify_map(public_key, data_map.into_inner(), get_store_type(&request)).await;
    HttpResponse::Ok().json(result)
}

#[utoipa::path(
    post,
    path = "/crypto/sign",
    request_body(
        content = HashMap<String, Crypto>,
        description = "Map of data hex to Crypto struct",
        example = json!({
            "68656c6c6f20776f726c64": {
            }
        })
    ),
    responses(
        (status = OK, description = "Signing results", body = HashMap<String, Crypto>),
    )
)]
pub async fn post_sign(
    crypto_service: Data<CryptoService>,
    data_map: web::Json<HashMap<String, Crypto>>,
) -> HttpResponse {
    let result = crypto_service.sign_map(data_map.into_inner());
    HttpResponse::Ok().json(result)
}

/*#[utoipa::path(
    post,
    path = "/crypto/encrypt/{public_key}",
    params(
        ("public_key" = String, Path, description = "Public key as hex string"),
    ),
    request_body(
        content = HashMap<String, CryptoContent>,
        description = "Map of base64 data to CryptoContent struct",
        example = json!({
            "aGVsbG8gd29ybGQ=": {
            }
        })
    ),
    responses(
        (status = OK, description = "Encryption results", body = HashMap<String, CryptoContent>),
    )
)]
pub async fn post_encrypt(
    path: web::Path<String>,
    crypto_service: Data<CryptoService>,
    data_map: web::Json<HashMap<String, CryptoContent>>,
) -> HttpResponse {
    let public_key = path.into_inner();
    let result = crypto_service.encrypt_map(public_key, data_map.into_inner());
    HttpResponse::Ok().json(result)
}*/

/*#[utoipa::path(
    post,
    path = "/crypto/decrypt",
    request_body(
        content = HashMap<String, CryptoContent>,
        description = "Map of base64 encrypted data to CryptoContent struct",
        example = json!({
            "aGVsbG8gd29ybGQ=": {
            }
        })
    ),
    responses(
        (status = OK, description = "Decryption results", body = HashMap<String, CryptoContent>),
    )
)]
pub async fn post_decrypt(
    crypto_service: Data<CryptoService>,
    data_map: web::Json<HashMap<String, CryptoContent>>,
) -> HttpResponse {
    let result = crypto_service.decrypt_map(data_map.into_inner());
    HttpResponse::Ok().json(result)
}*/

#[cfg(test)]
mod tests {
    use super::*;
    use actix_web::{test, App};
    use actix_web::http::StatusCode;
    use crate::config::anttp_config::AntTpConfig;
    use clap::Parser;

    fn create_crypto_service(args: &[&str]) -> Data<CryptoService> {
        Data::new(CryptoService::new(AntTpConfig::parse_from([&["anttp"], args].concat())))
    }

    #[actix_web::test]
    async fn test_post_sign_then_post_verify_success() {
        let data_hex = hex::encode(b"hello world");
        let identity_service = Data::new(IdentityService::without_lookups(AntTpConfig::parse_from(["anttp"])));
        let app = test::init_service(
            App::new()
                .app_data(create_crypto_service(&["--app-private-seed", "my long private app seed"]))
                .app_data(identity_service)
                .route("/crypto/public_key", web::get().to(get_public_key))
                .route("/crypto/sign", web::post().to(post_sign))
                .route("/crypto/verify/{public_key}", web::post().to(post_verify))
        ).await;

        let req = test::TestRequest::get().uri("/crypto/public_key").to_request();
        let public_key: PublicKey = test::call_and_read_body_json(&app, req).await;

        let data_map = HashMap::from([(data_hex.clone(), Crypto::new(None))]);
        let req = test::TestRequest::post().uri("/crypto/sign").set_json(&data_map).to_request();
        let mut signed: HashMap<String, Crypto> = test::call_and_read_body_json(&app, req).await;
        assert_eq!(signed[&data_hex].verified, Some(Verified::True));
        assert!(signed[&data_hex].signature.is_some());

        signed.get_mut(&data_hex).unwrap().verified = None;
        let req = test::TestRequest::post()
            .uri(&format!("/crypto/verify/{}", public_key.public_key))
            .set_json(&signed)
            .to_request();
        let verified: HashMap<String, Crypto> = test::call_and_read_body_json(&app, req).await;
        assert_eq!(verified[&data_hex].verified, Some(Verified::True));
    }

    #[actix_web::test]
    async fn test_get_public_key_without_app_seed() {
        let app = test::init_service(
            App::new()
                .app_data(create_crypto_service(&[]))
                .route("/crypto/public_key", web::get().to(get_public_key))
        ).await;

        let resp = test::call_service(&app, test::TestRequest::get().uri("/crypto/public_key").to_request()).await;

        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        let body: serde_json::Value = test::read_body_json(resp).await;
        assert_eq!(body["PublicKeyNotFound"], "no app private seed is configured");
    }
}

/* Encryption is not supported now, and these tests use the BLS keys it had.

    #[actix_web::test]
    async fn test_post_encrypt_success() {
        let secret_key = SecretKey::random();
        let public_key_hex = hex::encode(secret_key.public_key().to_bytes());
        let data = b"hello world";
        let data_base64 = general_purpose::STANDARD.encode(data);

        let ant_tp_config = AntTpConfig::parse_from(&["anttp"]);
        let crypto_service = Data::new(CryptoService::new(ant_tp_config));

        let app = test::init_service(
            App::new()
                .app_data(crypto_service.clone())
                .route("/crypto/encrypt/{public_key}", web::post().to(post_encrypt))
        ).await;

        let mut data_map = HashMap::new();
        data_map.insert(data_base64.clone(), CryptoContent {
            content: None,
        });

        let req = test::TestRequest::post()
            .uri(&format!("/crypto/encrypt/{}", public_key_hex))
            .set_json(&data_map)
            .to_request();

        let resp: HashMap<String, CryptoContent> = test::call_and_read_body_json(&app, req).await;

        assert!(resp.contains_key(&data_base64));
        let crypto_content_struct = resp.get(&data_base64).unwrap();
        assert!(crypto_content_struct.content.is_some());
        
        let encrypted_base64 = crypto_content_struct.content.as_ref().unwrap();
        let encrypted_bytes = general_purpose::STANDARD.decode(encrypted_base64).unwrap();
        
        let ciphertext = blsttc::Ciphertext::from_bytes(&encrypted_bytes).unwrap();
        
        let decrypted_data = secret_key.decrypt(&ciphertext).unwrap();
        assert_eq!(decrypted_data, data);
    }

    #[actix_web::test]
    async fn test_post_decrypt_success() {
        let secret_key = SecretKey::random();
        let app_private_key_hex = secret_key.to_hex();
        let data = b"hello world";
        let encrypted_data = secret_key.public_key().encrypt(data).to_bytes();
        let encrypted_data_base64 = general_purpose::STANDARD.encode(encrypted_data);

        let ant_tp_config = AntTpConfig::parse_from(&["anttp", "--app-private-seed", &app_private_key_hex]);
        let crypto_service = Data::new(CryptoService::new(ant_tp_config));

        let app = test::init_service(
            App::new()
                .app_data(crypto_service.clone())
                .route("/crypto/decrypt", web::post().to(post_decrypt))
        ).await;

        let mut data_map = HashMap::new();
        data_map.insert(encrypted_data_base64.clone(), CryptoContent {
            content: None,
        });

        let req = test::TestRequest::post()
            .uri("/crypto/decrypt")
            .set_json(&data_map)
            .to_request();

        let resp: HashMap<String, CryptoContent> = test::call_and_read_body_json(&app, req).await;

        assert!(resp.contains_key(&encrypted_data_base64));
        let crypto_content_struct = resp.get(&encrypted_data_base64).unwrap();
        assert!(crypto_content_struct.content.is_some());
        
        let decrypted_base64 = crypto_content_struct.content.as_ref().unwrap();
        let decrypted_bytes = general_purpose::STANDARD.decode(decrypted_base64).unwrap();
        
        assert_eq!(decrypted_bytes, data);
    }
*/
