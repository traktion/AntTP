use serde_json::json;
use crate::api;
use crate::common::send_json;

const DATA_HEX: &str = "68656c6c6f20776f726c64"; // "hello world"

#[tokio::test]
async fn sign_data_returns_signature() {
    let signed = send_json(api().post("http://v1.rest.api/crypto/sign").json(&json!({ DATA_HEX: {} })), 200).await;
    let signature = signed[DATA_HEX]["signature"].as_str().expect("missing signature");
    assert!(!signature.is_empty());
    assert!(hex::decode(signature).is_ok(), "signature is not hex");
}

#[tokio::test]
async fn verify_with_invalid_signature_is_not_verified() {
    let public_key = "a074c538743f9a71092525790a6e4d940608035105a51351235123512351235123512351235123512351235123512351";
    let verified = send_json(api().post(&format!("http://v1.rest.api/crypto/verify/{}", public_key))
        .json(&json!({ DATA_HEX: { "signature": "00".repeat(64) } })), 200).await;
    assert_eq!(verified[DATA_HEX]["verified"], false);
}
