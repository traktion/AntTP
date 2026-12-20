//! Identity documents. The server has one app key, so a rotation is tested with a first document
//! made here, whose next key is the app key of the server. The app key can only link one document,
//! from its final pointer, so only one test rotates to it.
use ant_core::data::{ml_dsa_65, MlDsaSecretKey};
use anttp::model::identity::{parse_public_key, IdentityDocument};
use serde_json::{json, Value};
use crate::{api, server};
use crate::common::{call_tool, mcp_client, send, send_json, str_field, unique_name, Api};
use crate::crypto::{public_key, sign};

const DATA_HEX: &str = "68656c6c6f20776f726c64"; // "hello world"

pub async fn create_identity(api: &Api) -> Value {
    send_json(api.post("http://v1.rest.api/identity").json(&json!({ "next_seed": unique_name("next-seed"), "claims": "nick" })), 201).await
}

async fn resolve(api: &Api, address: &str) -> Value {
    send_json(api.get(&format!("http://v1.rest.api/identity/{}", address)), 200).await
}

async fn verify(api: &Api, signer: &str, signature: &str) -> Value {
    let verified = send_json(api.post(&format!("http://v1.rest.api/crypto/verify/{}", signer))
        .json(&json!({ DATA_HEX: { "signature": signature } })), 200).await;
    verified[DATA_HEX].clone()
}

/// A first document of a key made here, whose next key is the app key of the server.
async fn identity_rotating_to_app_key(api: &Api) -> (String, MlDsaSecretKey) {
    let (public_key, secret_key) = ml_dsa_65().generate_keypair().unwrap();
    let app_public_key = parse_public_key(&crate::crypto::public_key(api).await).unwrap();
    let content = IdentityDocument::content(&public_key, &app_public_key, None, vec![], None);
    let document = IdentityDocument::sign(&secret_key, &content).unwrap();
    let created = send_json(api.post("http://v1.rest.api/binary/chunk").body(document.to_vec()), 201).await;
    (str_field(&created, "address").to_string(), secret_key)
}

fn sign_with(secret_key: &MlDsaSecretKey) -> String {
    hex::encode(ml_dsa_65().sign(secret_key, &hex::decode(DATA_HEX).unwrap()).unwrap().to_bytes())
}

#[tokio::test]
async fn create_identity_then_resolve_and_verify() {
    let api = api();
    let created = create_identity(&api).await;
    let address = str_field(&created, "document");
    assert_eq!(created["identity"], address);
    assert_eq!(created["head"], address);
    assert_eq!(created["public_key"], public_key(&api).await);
    assert_eq!(created["claims"], "nick");
    assert_eq!(created["command_ids"], json!([]));

    let resolved = resolve(&api, address).await;
    assert_eq!((&resolved["key_status"], &resolved["valid"], &resolved["chain"]), (&json!("current"), &json!(true), &json!([address])));

    let verified = verify(&api, address, &sign(&api, DATA_HEX).await).await;
    assert_eq!((&verified["verified"], &verified["key_status"]), (&json!(true), &json!("current")));
    assert_eq!((&verified["identity"], &verified["head"]), (&json!(address), &json!(address)));
    let other_signature = sign(&api, "00").await;
    assert_eq!(verify(&api, address, &other_signature).await["verified"], false);
}

#[tokio::test]
async fn create_identity_needs_a_next_key() {
    let api = api();
    for body in [json!({}), json!({ "next_public_key": "00" }), json!({ "next_public_key": public_key(&api).await })] {
        send(api.post("http://v1.rest.api/identity").json(&body), 400).await;
    }
}

#[tokio::test]
async fn rotate_identity_and_mark_the_old_key_as_compromised() {
    let api = api();
    let (d0, old_key) = identity_rotating_to_app_key(&api).await;
    let old_signature = sign_with(&old_key);
    assert_eq!(resolve(&api, &d0).await["key_status"], "current");
    assert_eq!(verify(&api, &d0, &old_signature).await["verified"], true);

    // only documents of the chain can be marked as compromised
    let other = str_field(&create_identity(&api).await, "document").to_string();
    send(api.put(&format!("http://v1.rest.api/identity/{}", d0)).json(&json!({ "next_seed": unique_name("next-seed"), "compromised": [other] })), 400).await;
    assert_eq!(resolve(&api, &d0).await["key_status"], "current");

    let rotated = send_json(api.put(&format!("http://v1.rest.api/identity/{}", d0))
        .json(&json!({ "next_seed": unique_name("next-seed"), "compromised": [d0] })), 200).await;
    let d1 = str_field(&rotated, "document");
    assert_eq!((&rotated["identity"], &rotated["previous"], &rotated["compromised"]), (&json!(d0), &json!(d0), &json!([d0])));
    assert_eq!(rotated["chain"], json!([d0, d1]));

    let resolved = resolve(&api, &d0).await;
    assert_eq!((&resolved["key_status"], &resolved["head"], &resolved["identity"]), (&json!("compromised"), &json!(d1), &json!(d0)));
    assert_eq!(resolve(&api, d1).await["key_status"], "current");

    let verified = verify(&api, &d0, &old_signature).await;
    assert_eq!((&verified["verified"], &verified["key_status"], &verified["head"]), (&json!(false), &json!("compromised"), &json!(d1)));
    assert_eq!(verify(&api, d1, &sign(&api, DATA_HEX).await).await["verified"], true);

    // the app key is no longer the next key of the head
    for address in [&d0, d1] {
        send(api.put(&format!("http://v1.rest.api/identity/{}", address)).json(&json!({ "next_seed": unique_name("next-seed") })), 409).await;
    }
}

#[tokio::test]
async fn rotate_identity_needs_the_next_key() {
    let api = api();
    let created = create_identity(&api).await;
    let address = str_field(&created, "document");

    send(api.put(&format!("http://v1.rest.api/identity/{}", address)).json(&json!({ "next_seed": unique_name("next-seed") })), 403).await;
    assert_eq!(resolve(&api, address).await["key_status"], "current");
}

#[tokio::test]
async fn resolve_something_that_is_not_an_identity_document() {
    let api = api();
    let created = send_json(api.post("http://v1.rest.api/binary/chunk").body("not a document"), 201).await;
    send(api.get(&format!("http://v1.rest.api/identity/{}", str_field(&created, "address"))), 400).await;
    send(api.get("http://v1.rest.api/identity/not-an-address"), 400).await;
}

#[tokio::test]
async fn no_app_identity_is_configured() {
    send(api().get("http://v1.rest.api/identity"), 404).await;
}

#[tokio::test]
async fn file_signature_is_verified_with_an_identity() {
    let api = api();
    let created = send_json(api.post("http://v1.rest.api/binary/public_data").body("signed by an identity"), 201).await;
    let address = str_field(&created, "address");
    let identity = create_identity(&api).await;
    let identity = str_field(&identity, "document");

    for (signed_address, verified) in [(address, "true"), (&"00".repeat(32), "false")] {
        let signature = sign(&api, signed_address).await;
        let request = api.get(&format!("/{}", address)).header("x-signer-public-key", identity).header("x-data-signature", &signature);
        let response = send(request, 200).await;
        assert_eq!(response.headers()["x-data-signature-verified"], verified);
        assert_eq!(response.headers()["x-signer-identity"], identity);
        assert_eq!(response.headers()["x-signer-key-status"], "current");
    }
}

#[tokio::test]
async fn create_resolve_and_verify_over_mcp() {
    let api = api();
    let mcp = mcp_client(server()).await;
    let created = call_tool(&mcp, "create_identity", json!({ "next_seed": unique_name("next-seed"), "store_type": "memory" })).await.unwrap();
    let address = str_field(&created, "document");

    let resolved = call_tool(&mcp, "resolve_identity", json!({ "address": address, "store_type": "memory" })).await.unwrap();
    assert_eq!((&resolved["identity"], &resolved["key_status"]), (&json!(address), &json!("current")));

    let arguments = json!({ "public_key": address, "crypto_map": { DATA_HEX: sign(&api, DATA_HEX).await }, "store_type": "memory" });
    let verified = call_tool(&mcp, "verify_signatures", arguments).await.unwrap();
    assert_eq!((&verified[DATA_HEX]["verified"], &verified[DATA_HEX]["key_status"]), (&json!(true), &json!("current")));

    // the app key is not the next key of the identity it created
    let arguments = json!({ "address": address, "next_seed": unique_name("next-seed"), "store_type": "memory" });
    assert!(call_tool(&mcp, "rotate_identity", arguments).await.is_err());
    assert!(call_tool(&mcp, "get_app_identity", json!({})).await.is_err());
}
