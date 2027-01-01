//! Identity documents. A key has one document, at the final pointer of its own address, so each
//! test that creates an identity, or rotates one, starts a server of its own, with an app key of
//! its own. Documents only needed to be read or verified are made here, with keys of their own.
//! Data is only in each server's cache, so a chain is not shared between servers here: the network
//! tests rotate one through several servers.
use ant_core::data::{ml_dsa_65, DataChunk, MlDsaPublicKey, MlDsaSecretKey};
use anttp::model::identity::{parse_public_key, Claims, IdentityDocument};
use serde_json::{json, Value};
use crate::api;
use crate::common::{call_tool, mcp_client, send, send_json, start_server, str_field, unique_name, Api, ServerOptions, TestServer};
use crate::archive::{create_archive, files_form};
use crate::crypto::{public_key, sign};
use crate::file::tar_with_index;

const DATA_HEX: &str = "68656c6c6f20776f726c64"; // "hello world"

pub async fn create_identity(api: &Api) -> Value {
    let claims = json!({ "nickname": "nick", "website": "anttp://nick", "website2": "anttp://nick-2" });
    send_json(api.post("http://v1.rest.api/identities").json(&json!({ "next_seed": unique_name("next-seed"), "claims": claims })), 201).await
}

async fn resolve(api: &Api, address: &str) -> Value {
    send_json(api.get(&format!("http://v1.rest.api/identities/{}", address)), 200).await
}

async fn verify(api: &Api, signer: &str, signature: &str) -> Value {
    let verified = send_json(api.post(&format!("http://v1.rest.api/crypto/verify/{}", signer))
        .json(&json!({ DATA_HEX: { "signature": signature } })), 200).await;
    verified[DATA_HEX].clone()
}

/// A server of its own, with an app key from `seed`, and any other arguments.
pub fn server_with_seed(name: &'static str, seed: &str, mut extra_args: Vec<String>) -> TestServer {
    extra_args.extend(["--app-private-seed".to_string(), seed.to_string()]);
    start_server(ServerOptions { name, extra_args })
}

/// A server of its own, with a random app key, for a test to rotate an identity to.
pub fn server_with_own_key(name: &'static str) -> TestServer {
    server_with_seed(name, &unique_name("identity-app-seed"), vec![])
}

/// A first document, signed here, of `secret_key`, whose next key is `next_public_key`, as its
/// address and chunk.
fn first_document(public_key: &MlDsaPublicKey, secret_key: &MlDsaSecretKey, next_public_key: &MlDsaPublicKey) -> (String, Vec<u8>) {
    let content = IdentityDocument::content(public_key, next_public_key, None, vec![], Claims::from([("nickname".to_string(), "made here".to_string())]));
    let document = IdentityDocument::sign(secret_key, &content).unwrap();
    (hex::encode(DataChunk::from_content(document.clone()).address), document.to_vec())
}

/// Stores a first document, of a key made here, whose next key is `next_public_key`, returning its
/// address and secret key.
async fn store_first_document(api: &Api, next_public_key: &MlDsaPublicKey) -> (String, MlDsaSecretKey) {
    let (public_key, secret_key) = ml_dsa_65().generate_keypair().unwrap();
    let (address, document) = first_document(&public_key, &secret_key, next_public_key);
    let created = send_json(api.post("http://v1.rest.api/binary/chunks").body(document), 201).await;
    assert_eq!(str_field(&created, "address"), address);
    (address, secret_key)
}

/// A first document of a key made here, whose next key is the app key of the server.
pub async fn identity_rotating_to_app_key(api: &Api) -> (String, MlDsaSecretKey) {
    let app_public_key = parse_public_key(&crate::crypto::public_key(api).await).unwrap();
    store_first_document(api, &app_public_key).await
}

/// A first document of a key made here, whose next key is made here too.
pub async fn identity_of_its_own(api: &Api) -> (String, MlDsaSecretKey) {
    store_first_document(api, &ml_dsa_65().generate_keypair().unwrap().0).await
}

pub fn sign_with(secret_key: &MlDsaSecretKey, data_hex: &str) -> String {
    hex::encode(ml_dsa_65().sign(secret_key, &hex::decode(data_hex).unwrap()).unwrap().to_bytes())
}

#[tokio::test]
async fn create_identity_then_resolve_and_verify() {
    let server = server_with_own_key("identity-create");
    let api = Api::new(&server, "disk");
    // the app key has no document yet
    assert_eq!(send_json(api.get("http://v1.rest.api/identities"), 200).await, json!({ "items": [] }));
    let created = create_identity(&api).await;
    let address = str_field(&created, "document");
    assert_eq!(created["identity"], address);
    assert_eq!(created["head"], address);
    assert_eq!(created["public_key"], public_key(&api).await);
    assert_eq!(created["claims"], json!({ "nickname": "nick", "website": "anttp://nick", "website2": "anttp://nick-2" }));
    assert_eq!(created["claims"]["website2"], "anttp://nick-2");
    assert_eq!(created["command_ids"], json!([]));

    let resolved = resolve(&api, address).await;
    assert_eq!((&resolved["key_status"], &resolved["valid"], &resolved["chain"]), (&json!("current"), &json!(true), &json!([address])));
    assert_eq!(resolved["claims"], created["claims"]);

    let verified = verify(&api, address, &sign(&api, DATA_HEX).await).await;
    assert_eq!((&verified["verified"], &verified["key_status"]), (&json!(true), &json!("current")));
    assert_eq!((&verified["identity"], &verified["head"]), (&json!(address), &json!(address)));
    let other_signature = sign(&api, "00").await;
    assert_eq!(verify(&api, address, &other_signature).await["verified"], false);

    // found from the pointer at the app key's address
    let identities = send_json(api.get("http://v1.rest.api/identities"), 200).await;
    let items = identities["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!((&items[0]["document"], &items[0]["key_status"]), (&json!(address), &json!("current")));
    // and a key has only one
    send(api.post("http://v1.rest.api/identities").json(&json!({ "next_seed": unique_name("next-seed") })), 409).await;
}

#[tokio::test]
async fn create_identity_needs_a_next_key() {
    let api = api();
    let next_seed = unique_name("next-seed");
    for body in [
        json!({}),
        json!({ "next_public_key": "00" }),
        json!({ "next_public_key": public_key(&api).await }),
        // a claim needs a key, and a text value
        json!({ "next_seed": next_seed, "claims": { "": "alice" } }),
        json!({ "next_seed": next_seed, "claims": { "nickname": 1 } }),
        json!({ "next_seed": next_seed, "claims": [{ "key": "nickname", "value": "alice" }] }),
    ] {
        send(api.post("http://v1.rest.api/identities").json(&body), 400).await;
    }
    // keys are unique. Written by hand, as serde_json objects can't repeat a key
    let repeated = format!(r#"{{"next_seed":"{}","claims":{{"email":"a@example.com","email":"b@example.com"}}}}"#, next_seed);
    let response = send(api.post("http://v1.rest.api/identities").header("content-type", "application/json").body(repeated), 400).await;
    assert!(response.text().await.unwrap().contains("the claim [email] is repeated"));
}

#[tokio::test]
async fn rotate_identity_and_mark_the_old_key_as_compromised() {
    let server = server_with_own_key("identity-rotate");
    let api = Api::new(&server, "disk");
    let (d0, old_key) = identity_rotating_to_app_key(&api).await;
    let old_signature = sign_with(&old_key, DATA_HEX);
    assert_eq!(resolve(&api, &d0).await["key_status"], "current");
    assert_eq!(verify(&api, &d0, &old_signature).await["verified"], true);

    // only documents of the chain can be marked as compromised
    let (other, _) = identity_of_its_own(&api).await;
    send(api.put(&format!("http://v1.rest.api/identities/{}", d0)).json(&json!({ "next_seed": unique_name("next-seed"), "compromised": [other] })), 400).await;
    assert_eq!(resolve(&api, &d0).await["key_status"], "current");

    let rotated = send_json(api.put(&format!("http://v1.rest.api/identities/{}", d0))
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
    let identities = send_json(api.get("http://v1.rest.api/identities"), 200).await;
    let items = identities["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!((&items[0]["document"], &items[0]["identity"]), (&json!(d1), &json!(d0)));

    // the app key is no longer the next key of the head
    for address in [&d0, d1] {
        send(api.put(&format!("http://v1.rest.api/identities/{}", address)).json(&json!({ "next_seed": unique_name("next-seed") })), 409).await;
    }
}

#[tokio::test]
async fn rotate_identity_needs_the_next_key() {
    let api = api();
    let (address, _) = identity_of_its_own(&api).await;

    send(api.put(&format!("http://v1.rest.api/identities/{}", address)).json(&json!({ "next_seed": unique_name("next-seed") })), 403).await;
    assert_eq!(resolve(&api, &address).await["key_status"], "current");
}

#[tokio::test]
async fn resolve_something_that_is_not_an_identity_document() {
    let api = api();
    let created = send_json(api.post("http://v1.rest.api/binary/chunks").body("not a document"), 201).await;
    send(api.get(&format!("http://v1.rest.api/identities/{}", str_field(&created, "address"))), 400).await;
    send(api.get("http://v1.rest.api/identities/not-an-address"), 400).await;
}

#[tokio::test]
async fn file_signature_is_verified_with_an_identity() {
    let api = api();
    let created = send_json(api.post("http://v1.rest.api/binary/public_data").body("signed by an identity"), 201).await;
    let address = str_field(&created, "address");
    let (identity, secret_key) = identity_of_its_own(&api).await;

    for (signed_address, verified) in [(address, "true"), (&"00".repeat(32), "false")] {
        let signature = sign_with(&secret_key, signed_address);
        let request = api.get(&format!("/{}", address)).header("x-signer-public-key", &identity).header("x-data-signature", &signature);
        let response = send(request, 200).await;
        assert_eq!(response.headers()["x-data-signature-verified"], verified);
        assert_eq!(response.headers()["x-signer-identity"], identity);
        assert_eq!(response.headers()["x-signer-key-status"], "current");
    }
}

/// Requests a file, with `signer` as `x-signer-public-key`, returning whether it is verified, and
/// the identity and key status of its signer.
async fn file_signer(api: &Api, url: &str, signer: Option<&str>) -> (Option<String>, Option<String>, Option<String>) {
    let mut results = vec![];
    for request in [api.get(url), api.head(url)] {
        let request = match signer {
            Some(signer) => request.header("x-signer-public-key", signer),
            None => request,
        };
        let response = send(request, 200).await;
        let header = |name: &str| response.headers().get(name).map(|value| value.to_str().unwrap().to_string());
        results.push((header("x-data-signature-verified"), header("x-signer-identity"), header("x-signer-key-status")));
    }
    assert_eq!(results[0], results[1], "GET and HEAD of {}", url);
    results.remove(0)
}

fn signer(verified: &str, identity: &str, key_status: &str) -> (Option<String>, Option<String>, Option<String>) {
    (Some(verified.to_string()), Some(identity.to_string()), Some(key_status.to_string()))
}

#[tokio::test]
async fn archive_files_declare_their_signer() {
    let server = server_with_own_key("archive-signer");
    let api = Api::new(&server, "disk");
    // without an identity, files are signed without a document
    let before = create_archive(&api, &[("old.txt", "before the identity")]).await;
    let old_url = format!("/{}/old.txt", before);
    let app_public_key = public_key(&api).await;
    assert_eq!(file_signer(&api, &old_url, Some("declared")).await, (None, None, None));
    assert_eq!(file_signer(&api, &old_url, Some(&app_public_key)).await, (Some("true".to_string()), None, None));

    let identity = str_field(&create_identity(&api).await, "document").to_string();
    let updated = send_json(api.put(&format!("http://v1.rest.api/multipart/archives/{}", before)).multipart(files_form(&[("new.txt", "with an identity")])), 200).await;
    let archive = str_field(&updated, "address");
    let url = format!("/{}/new.txt", archive);
    assert_eq!(file_signer(&api, &url, None).await, (None, None, None));
    assert_eq!(file_signer(&api, &url, Some("declared")).await, signer("true", &identity, "current"));
    assert_eq!(file_signer(&api, &url, Some(&identity)).await, signer("true", &identity, "current"));
    assert_eq!(file_signer(&api, &url, Some(&app_public_key)).await, (Some("true".to_string()), None, None));
    // someone else is expected
    let (other, _) = identity_of_its_own(&api).await;
    assert_eq!(file_signer(&api, &url, Some(&other)).await, signer("false", &identity, "current"));
    // the file from before is not signed again
    assert_eq!(file_signer(&api, &format!("/{}/old.txt", archive), Some("declared")).await, (None, None, None));

    // the signature is the same as for the content on its own
    let xorname = hex::encode(xor_name::XorName::from_content(b"with an identity").0);
    let signature = send(api.head(&url), 200).await.headers()["x-data-signature"].to_str().unwrap().to_string();
    let verified = send_json(api.post(&format!("http://v1.rest.api/crypto/verify/{}", identity)).json(&json!({ &xorname: { "signature": signature } })), 200).await;
    assert_eq!(verified[&xorname]["verified"], true);

    // a range is only verified once the file was hashed
    let range = api.get(&url).header("x-signer-public-key", "declared").header("range", "bytes=0-3");
    assert_eq!(send(range, 206).await.headers()["x-data-signature-verified"], "true");
}

#[tokio::test]
async fn archive_files_keep_their_signer_after_a_rotation() {
    const CONTENT: &str = "signed before the rotation";
    for (name, is_compromised) in [("archive-signer-rotated", false), ("archive-signer-compromised", true)] {
        let server = server_with_own_key(name);
        let api = Api::new(&server, "disk");
        let (d0, old_key) = identity_rotating_to_app_key(&api).await;
        let xorname = hex::encode(xor_name::XorName::from_content(CONTENT.as_bytes()).0);
        let signature = sign_with(&old_key, &xorname);
        let tar = tar_with_index(CONTENT, |offset, size| format!("data.txt {} {} {} {} {}\n", offset, size, xorname, signature, d0));
        let created = send_json(api.post("http://v1.rest.api/binary/public_data").body(tar), 201).await;
        let compromised = if is_compromised { vec![d0.clone()] } else { vec![] };
        let rotated = send_json(api.put(&format!("http://v1.rest.api/identities/{}", d0))
            .json(&json!({ "next_seed": unique_name("next-seed"), "compromised": compromised })), 200).await;
        let d1 = str_field(&rotated, "document");

        let updated = send_json(api.put(&format!("http://v1.rest.api/multipart/archives/{}", str_field(&created, "address")))
            .multipart(files_form(&[("new.txt", "signed after the rotation"), ("extra.txt", "removed")])), 200).await;
        let truncated = send_json(api.delete(&format!("http://v1.rest.api/archives/{}/extra.txt", str_field(&updated, "address"))), 200).await;
        let archive = str_field(&truncated, "address");
        let (old_file, new_file) = (format!("/{}/data.txt", archive), format!("/{}/new.txt", archive));
        // any document of the identity can be expected for both
        for expected in ["declared", &d0, d1] {
            let old = if is_compromised { signer("false", &d0, "compromised") } else { signer("true", &d0, "superseded") };
            assert_eq!(file_signer(&api, &old_file, Some(expected)).await, old, "{}", expected);
            assert_eq!(file_signer(&api, &new_file, Some(expected)).await, signer("true", &d0, "current"), "{}", expected);
        }
    }
}

#[tokio::test]
async fn create_resolve_and_verify_over_mcp() {
    let server = server_with_own_key("identity-create-mcp");
    let api = Api::new(&server, "disk");
    let mcp = mcp_client(&server).await;
    let created = call_tool(&mcp, "create_identity", json!({ "next_seed": unique_name("next-seed"), "store_type": "disk" })).await.unwrap();
    let address = str_field(&created, "document");

    let resolved = call_tool(&mcp, "resolve_identity", json!({ "address": address, "store_type": "disk" })).await.unwrap();
    assert_eq!((&resolved["identity"], &resolved["key_status"]), (&json!(address), &json!("current")));

    let arguments = json!({ "public_key": address, "crypto_map": { DATA_HEX: sign(&api, DATA_HEX).await }, "store_type": "disk" });
    let verified = call_tool(&mcp, "verify_signatures", arguments).await.unwrap();
    assert_eq!((&verified[DATA_HEX]["verified"], &verified[DATA_HEX]["key_status"]), (&json!(true), &json!("current")));

    // the app key is not the next key of the identity it created
    let arguments = json!({ "address": address, "next_seed": unique_name("next-seed"), "store_type": "disk" });
    assert!(call_tool(&mcp, "rotate_identity", arguments).await.is_err());
    let app_identity = call_tool(&mcp, "get_app_identity", json!({ "store_type": "disk" })).await.unwrap();
    assert_eq!(app_identity["document"], json!(address));
}

#[tokio::test]
async fn rotate_over_mcp() {
    let server = server_with_own_key("identity-rotate-mcp");
    let api = Api::new(&server, "disk");
    let (d0, _) = identity_rotating_to_app_key(&api).await;
    let mcp = mcp_client(&server).await;

    let arguments = json!({ "address": d0, "next_seed": unique_name("next-seed"), "compromised": [d0],
        "claims": { "nickname": "rotated" }, "store_type": "disk" });
    let rotated = call_tool(&mcp, "rotate_identity", arguments).await.unwrap();
    assert_eq!((&rotated["previous"], &rotated["key_status"]), (&json!(d0), &json!("current")));
    assert_eq!(rotated["claims"], json!({ "nickname": "rotated" }));

    let resolved = call_tool(&mcp, "resolve_identity", json!({ "address": d0, "store_type": "disk" })).await.unwrap();
    assert_eq!((&resolved["key_status"], &resolved["head"]), (&json!("compromised"), &rotated["document"]));
}
