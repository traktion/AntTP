use serde_json::json;
use crate::{api, server};
use crate::common::{call_tool, mcp_client, send_json, str_field, Api};

const DATA_HEX: &str = "68656c6c6f20776f726c64"; // "hello world"

/// The public key of the app key, as returned by the REST API.
pub async fn public_key(api: &Api) -> String {
    let response = send_json(api.get("http://v1.rest.api/crypto/public_key"), 200).await;
    str_field(&response, "public_key").to_string()
}

/// Signs the data with the app key.
pub async fn sign(api: &Api, data_hex: &str) -> String {
    let signed = send_json(api.post("http://v1.rest.api/crypto/sign").json(&json!({ data_hex: {} })), 200).await;
    str_field(&signed[data_hex], "signature").to_string()
}

#[tokio::test]
async fn sign_then_verify() {
    let api = api();
    let public_key = public_key(&api).await;
    let signature = sign(&api, DATA_HEX).await;
    assert_eq!((public_key.len(), signature.len()), (3904, 6618));

    let other_data_hex = "00";
    let body = json!({ DATA_HEX: { "signature": signature }, other_data_hex: { "signature": signature } });
    let verified = send_json(api.post(&format!("http://v1.rest.api/crypto/verify/{}", public_key)).json(&body), 200).await;
    assert_eq!(verified[DATA_HEX]["verified"], true);
    assert_eq!(verified[other_data_hex]["verified"], false);
}

#[tokio::test]
async fn sign_then_verify_over_mcp() {
    let mcp = mcp_client(server()).await;
    let response = call_tool(&mcp, "get_public_key", json!({})).await.unwrap();
    let public_key = str_field(&response, "public_key");
    assert_eq!(public_key, self::public_key(&api()).await);

    let signed = call_tool(&mcp, "create_signatures", json!({ "data": [DATA_HEX] })).await.unwrap();
    let signature = str_field(&signed[DATA_HEX], "signature");
    let arguments = json!({ "public_key": public_key, "crypto_map": { DATA_HEX: signature } });
    let verified = call_tool(&mcp, "verify_signatures", arguments).await.unwrap();
    assert_eq!(verified[DATA_HEX]["verified"], true);
}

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
