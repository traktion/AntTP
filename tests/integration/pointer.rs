use serde_json::json;
use crate::api;
use crate::common::{send, send_json, str_field, unique_name, Api};

async fn create_chunk(api: &Api, content: &[u8]) -> String {
    let created = send_json(api.post("http://v1.rest.api/binary/chunks").body(content.to_vec()), 201).await;
    str_field(&created, "address").to_string()
}

#[tokio::test]
async fn create_pointer_then_update_and_get() {
    let api = api();
    let name = unique_name("pointer");
    let chunk_a = create_chunk(&api, b"pointer target a").await;
    let chunk_b = create_chunk(&api, b"pointer target b").await;

    let created = send_json(api.post("http://v1.rest.api/pointers")
        .json(&json!({ "name": name, "content": chunk_a })), 201).await;
    let address = str_field(&created, "address").to_string();
    assert_eq!(str_field(&created, "content"), chunk_a);
    assert_eq!(str_field(&created, "target_kind"), "chunk");
    assert_eq!(created["counter"], 0);

    let fetched = send_json(api.get(&format!("http://v1.rest.api/pointers/{}", address)), 200).await;
    assert_eq!(str_field(&fetched, "content"), chunk_a);

    let updated = send_json(api.put(&format!("http://v1.rest.api/pointers/{}", address))
        .json(&json!({ "name": name, "content": chunk_b })), 200).await;
    assert_eq!(str_field(&updated, "address"), address);
    assert_eq!(updated["counter"], 1);

    let fetched = send_json(api.get(&format!("http://v1.rest.api/pointers/{}", address)), 200).await;
    assert_eq!(str_field(&fetched, "content"), chunk_b);
    assert_eq!(fetched["counter"], 1);
}

#[tokio::test]
async fn get_and_update_pointer_by_name() {
    let api = api();
    let name = unique_name("named-pointer");
    let chunk_a = create_chunk(&api, b"named pointer target a").await;
    let chunk_b = create_chunk(&api, b"named pointer target b").await;

    let created = send_json(api.post("http://v1.rest.api/pointers")
        .json(&json!({ "name": name, "content": chunk_a })), 201).await;

    let fetched = send_json(api.get(&format!("http://v1.rest.api/pointers/{}", name)), 200).await;
    assert_eq!(fetched["address"], created["address"]);
    assert_eq!(str_field(&fetched, "content"), chunk_a);

    send_json(api.put(&format!("http://v1.rest.api/pointers/{}", name))
        .json(&json!({ "name": name, "content": chunk_b })), 200).await;
    let fetched = send_json(api.get(&format!("http://v1.rest.api/pointers/{}", name)), 200).await;
    assert_eq!(str_field(&fetched, "content"), chunk_b);
}

#[tokio::test]
async fn pointer_can_target_another_pointer() {
    let api = api();
    let chunk = create_chunk(&api, b"pointer chain target").await;
    let inner = send_json(api.post("http://v1.rest.api/pointers")
        .json(&json!({ "name": unique_name("inner"), "content": chunk })), 201).await;
    let inner_address = str_field(&inner, "address");

    let outer = send_json(api.post("http://v1.rest.api/pointers")
        .json(&json!({ "name": unique_name("outer"), "content": inner_address, "target_kind": "pointer" })), 201).await;
    let fetched = send_json(api.get(&format!("http://v1.rest.api/pointers/{}", str_field(&outer, "address"))), 200).await;
    assert_eq!(str_field(&fetched, "content"), inner_address);
    assert_eq!(str_field(&fetched, "target_kind"), "pointer");
}

#[tokio::test]
async fn final_pointer_cannot_be_updated() {
    let api = api();
    let name = unique_name("final-pointer");
    let chunk_a = create_chunk(&api, b"final pointer target a").await;
    let chunk_b = create_chunk(&api, b"final pointer target b").await;

    let created = send_json(api.post("http://v1.rest.api/pointers")
        .json(&json!({ "name": name, "content": chunk_a, "is_final": true })), 201).await;
    assert_eq!(created["is_final"], true);
    let address = str_field(&created, "address");

    let response = api.put(&format!("http://v1.rest.api/pointers/{}", address))
        .json(&json!({ "name": name, "content": chunk_b, "is_final": true })).send().await.unwrap();
    assert!(response.status().is_client_error(), "unexpected status [{}]", response.status());

    let fetched = send_json(api.get(&format!("http://v1.rest.api/pointers/{}", address)), 200).await;
    assert_eq!(str_field(&fetched, "content"), chunk_a);
}

#[tokio::test]
async fn update_pointer_with_another_name_is_rejected() {
    let api = api();
    let chunk = create_chunk(&api, b"pointer owner check").await;
    let created = send_json(api.post("http://v1.rest.api/pointers")
        .json(&json!({ "name": unique_name("owned"), "content": chunk })), 201).await;

    let response = api.put(&format!("http://v1.rest.api/pointers/{}", str_field(&created, "address")))
        .json(&json!({ "name": unique_name("not-owner"), "content": chunk })).send().await.unwrap();
    assert!(response.status().is_client_error(), "unexpected status [{}]", response.status());
}

#[tokio::test]
async fn create_pointer_with_invalid_target_is_rejected() {
    let response = api().post("http://v1.rest.api/pointers")
        .json(&json!({ "name": unique_name("invalid"), "content": "not-an-address" })).send().await.unwrap();
    assert!(response.status().is_client_error(), "unexpected status [{}]", response.status());
}

/// Creates a pointer on a new chunk, with the seed if there is one, and returns its address.
async fn create_with_seed(api: &Api, name: &str, seed: Option<&str>) -> String {
    let chunk = create_chunk(api, name.as_bytes()).await;
    let mut request = api.post("http://v1.rest.api/pointers").json(&json!({ "name": name, "content": chunk }));
    if let Some(seed) = seed {
        request = request.header("x-data-seed", seed.as_bytes());
    }
    str_field(&send_json(request, 201).await, "address").to_string()
}

#[tokio::test]
async fn pointer_with_custom_seed_is_found_and_updated_by_name() {
    let api = api();
    let name = unique_name("seeded");
    let url = format!("http://v1.rest.api/pointers/{}", name);
    let address = create_with_seed(&api, &name, Some("My-Recipes")).await;

    let fetched = send_json(api.get(&url).header("x-data-seed", "My-Recipes"), 200).await;
    assert_eq!(str_field(&fetched, "address"), address);

    let chunk = create_chunk(&api, b"seeded pointer update").await;
    let body = json!({ "name": name, "content": chunk });
    let updated = send_json(api.put(&url).header("x-data-seed", "My-Recipes").json(&body), 200).await;
    assert_eq!(str_field(&updated, "address"), address);
    assert_eq!(str_field(&updated, "content"), chunk);

    // seeds and names are made lowercase, as a browser would
    let fetched = send_json(api.get(&format!("http://v1.rest.api/pointers/{}", name.to_uppercase())).header("x-data-seed", "my-recipes"), 200).await;
    assert_eq!(str_field(&fetched, "address"), address);

    // someone else's key
    let response = api.put(&format!("http://v1.rest.api/pointers/{}", address))
        .header("x-data-seed", "other-recipes").json(&body).send().await.unwrap();
    assert_eq!(response.status(), 400);
}

/// Nothing is stored on the network by these tests, and it may be offline, so a pointer that is
/// missing is either not found (404) or can't be looked up (502).
#[tokio::test]
async fn update_with_a_mistyped_seed_or_name_does_not_create_a_pointer() {
    let api = api();
    let name = unique_name("mistyped");
    let mistyped_name = unique_name("mistyped");
    let address = create_with_seed(&api, &name, Some("My-Recipes")).await;
    let original = send_json(api.get(&format!("http://v1.rest.api/pointers/{}", address)), 200).await;
    let chunk = create_chunk(&api, b"mistyped pointer update").await;

    for (name, seed) in [(&name, "my-recipe"), (&mistyped_name, "my-recipes")] {
        let url = format!("http://v1.rest.api/pointers/{}", name);
        for is_final in [false, true] {
            let response = api.put(&url).header("x-data-seed", seed)
                .json(&json!({ "name": name, "content": chunk, "is_final": is_final })).send().await.unwrap();
            assert!([404, 502].contains(&response.status().as_u16()), "unexpected status [{}]", response.status());
        }
        let response = api.get(&url).header("x-data-seed", seed).send().await.unwrap();
        assert!([404, 502].contains(&response.status().as_u16()), "unexpected status [{}]", response.status());
    }
    let fetched = send_json(api.get(&format!("http://v1.rest.api/pointers/{}", address)), 200).await;
    assert_eq!(fetched, original);
}

#[tokio::test]
async fn pointer_seed_defaults_to_personal() {
    let api = api();
    let name = unique_name("default-seed");
    let address = create_with_seed(&api, &name, None).await;
    for seed in ["personal", ""] {
        let fetched = send_json(api.get(&format!("http://v1.rest.api/pointers/{}", name)).header("x-data-seed", seed), 200).await;
        assert_eq!(str_field(&fetched, "address"), address, "[{}]", seed);
    }
}

#[tokio::test]
async fn custom_seed_matching_the_resolver_seed_gives_the_same_pointer() {
    let api = api();
    let name = unique_name("resolver-seed");
    let address = create_with_seed(&api, &name, Some("resolver")).await;
    // the default of --resolver-seed
    let fetched = send_json(api.get(&format!("http://v1.rest.api/pointers/{}", name)).header("x-data-seed", "anttp-resolver-v1"), 200).await;
    assert_eq!(str_field(&fetched, "address"), address);
}

#[tokio::test]
async fn names_and_seeds_that_are_not_in_the_format_are_refused() {
    let api = api();
    let pointer = |name: &str| api.post("http://v1.rest.api/pointers").json(&json!({ "name": name, "content": "ab".repeat(32) }));
    let address = "cd".repeat(32);
    for (invalid, rule) in [("my.recipes", "only the letters"), ("my recipes", "only the letters"), ("café", "only the letters"),
                            ("123", "a number"), ("com", "reserved"), (address.as_str(), "an address")] {
        let body = send(pointer(invalid), 400).await.text().await.unwrap();
        assert!(body.contains(rule), "[{}] {}", invalid, body);
        let body = send(pointer("any-name").header("x-data-seed", invalid.as_bytes()), 400).await.text().await.unwrap();
        assert!(body.contains(rule), "[{}] {}", invalid, body);
    }
    let response = pointer("any-name").header("x-data-seed", &b"caf\xe9"[..]).send().await.unwrap();
    assert_eq!(response.status(), 400);
}
