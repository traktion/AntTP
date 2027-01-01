use serde_json::{json, Value};
use crate::api;
use crate::common::{send, send_json, str_field, unique_name, Api};

pub async fn create_chunk(api: &Api, content: &str) -> String {
    let created = send_json(api.post("http://v1.rest.api/binary/chunks").body(content.to_string()), 201).await;
    str_field(&created, "address").to_string()
}

pub fn record(address: &str) -> Value {
    json!({ "address": address, "record_type": "A", "ttl": 60 })
}

/// The record in a response for one record, without the version and signature of its zone.
pub fn record_of(mut fetched: Value) -> Value {
    for field in ["is_signed", "version", "signature"] {
        fetched.as_object_mut().unwrap().remove(field);
    }
    fetched
}

fn record_address<'a>(zone: &'a Value, key: &str) -> &'a str {
    zone["records"][key]["address"].as_str().unwrap_or_else(|| panic!("missing record [{}] in {}", key, zone))
}

#[tokio::test]
async fn create_mutable_pnr_then_update_append_and_get() {
    let api = api();
    let name = unique_name("pnr");
    let (home, www, blog, docs) = (
        create_chunk(&api, "pnr home").await, create_chunk(&api, "pnr www").await,
        create_chunk(&api, "pnr blog").await, create_chunk(&api, "pnr docs").await);

    let created = send_json(api.post("http://v1.rest.api/pnr/mutable")
        .json(&json!({ "name": name, "records": { "": record(&home) } })), 201).await;
    assert_eq!(str_field(&created, "name"), name);
    let resolver_address = str_field(&created, "resolver_address").to_string();
    let personal_address = str_field(&created, "personal_address").to_string();

    let fetched = send_json(api.get(&format!("http://v1.rest.api/pnr/{}", name)), 200).await;
    assert_eq!(str_field(&fetched, "resolver_address"), resolver_address);
    assert_eq!(str_field(&fetched, "personal_address"), personal_address);
    assert_eq!(record_address(&fetched, ""), home);

    // replace all records
    send_json(api.put(&format!("http://v1.rest.api/pnr/{}", name))
        .json(&json!({ "name": name, "records": { "www": record(&www) } })), 200).await;
    let fetched = send_json(api.get(&format!("http://v1.rest.api/pnr/{}", name)), 200).await;
    assert_eq!(fetched["records"].as_object().unwrap().len(), 1);
    assert_eq!(record_address(&fetched, "www"), www);

    // append records
    send_json(api.patch(&format!("http://v1.rest.api/pnr/{}", name))
        .json(&json!({ "name": name, "records": { "blog": record(&blog) } })), 200).await;
    // add or replace a single record
    send_json(api.put(&format!("http://v1.rest.api/pnr/{}/docs", name)).json(&record(&docs)), 200).await;

    let fetched = send_json(api.get(&format!("http://v1.rest.api/pnr/{}", name)), 200).await;
    assert_eq!(fetched["records"].as_object().unwrap().len(), 3);
    assert_eq!(record_address(&fetched, "www"), www);
    assert_eq!(record_address(&fetched, "blog"), blog);
    assert_eq!(record_address(&fetched, "docs"), docs);
    assert_eq!(str_field(&fetched, "resolver_address"), resolver_address);
}

#[tokio::test]
async fn create_immutable_pnr_then_get() {
    let api = api();
    let name = unique_name("ipnr");
    let home = create_chunk(&api, "immutable pnr home").await;

    let created = send_json(api.post("http://v1.rest.api/pnr/immutable")
        .json(&json!({ "name": name, "records": { "": record(&home) } })), 201).await;
    assert!(created["personal_address"].is_null());

    let fetched = send_json(api.get(&format!("http://v1.rest.api/pnr/{}", name)), 200).await;
    assert_eq!(fetched["resolver_address"], created["resolver_address"]);
    assert!(fetched["personal_address"].is_null());
    assert_eq!(record_address(&fetched, ""), home);
}

#[tokio::test]
async fn immutable_pnr_cannot_be_updated() {
    let api = api();
    let name = unique_name("ipnr-fixed");
    let home = create_chunk(&api, "immutable pnr fixed").await;
    send_json(api.post("http://v1.rest.api/pnr/immutable")
        .json(&json!({ "name": name, "records": { "": record(&home) } })), 201).await;

    let response = api.put(&format!("http://v1.rest.api/pnr/{}", name))
        .json(&json!({ "name": name, "records": {} })).send().await.unwrap();
    assert!(response.status().is_client_error(), "unexpected status [{}]", response.status());
}

#[tokio::test]
async fn immutable_pnr_with_invalid_address_is_rejected() {
    let response = api().post("http://v1.rest.api/pnr/immutable")
        .json(&json!({ "name": unique_name("ipnr-invalid"), "records": { "": record("0x123") } })).send().await.unwrap();
    assert!(response.status().is_client_error(), "unexpected status [{}]", response.status());
}

#[tokio::test]
async fn pnr_name_can_only_be_registered_once() {
    let api = api();
    let name = unique_name("pnr-taken");
    send_json(api.post("http://v1.rest.api/pnr/mutable").json(&json!({ "name": name, "records": {} })), 201).await;

    let response = api.post("http://v1.rest.api/pnr/mutable")
        .json(&json!({ "name": name, "records": {} })).send().await.unwrap();
    assert!(response.status().is_client_error(), "unexpected status [{}]", response.status());
    let response = api.post("http://v1.rest.api/pnr/immutable")
        .json(&json!({ "name": name, "records": {} })).send().await.unwrap();
    assert!(response.status().is_client_error(), "unexpected status [{}]", response.status());
}

#[tokio::test]
async fn invalid_pnr_name_is_rejected() {
    let response = api().post("http://v1.rest.api/pnr/mutable")
        .json(&json!({ "name": "-invalid name-", "records": {} })).send().await.unwrap();
    assert!(response.status().is_client_error(), "unexpected status [{}]", response.status());
}

#[tokio::test]
async fn only_zones_that_are_not_reserved_can_be_registered() {
    let api = api();
    let taken = unique_name("pnr-zone");
    for kind in ["mutable", "immutable"] {
        for name in [format!("squatter.{}", taken), "api".to_string(), "foo.anttp".to_string(), "com".to_string(), "example.com".to_string(), "uk".to_string(), format!("{}.", taken)] {
            send(api.post(&format!("http://v1.rest.api/pnr/{}", kind)).json(&json!({ "name": name, "records": {} })), 400).await;
        }
    }
}

#[tokio::test]
async fn names_beneath_a_zone_are_its_records() {
    let api = api();
    let name = unique_name("PNR-Case");
    let zone = name.to_lowercase();
    let url = |name: &str| format!("http://v1.rest.api/pnr/{}", name);
    let text = |text: &str| json!({ "text": text, "record_type": "TXT", "ttl": 60 });
    let created = send_json(api.post("http://v1.rest.api/pnr/mutable")
        .json(&json!({ "name": name, "records": { "Blog": text("blog"), "uk": text("uk") } })), 201).await;
    assert_eq!(str_field(&created, "name"), zone);

    // the API and a host agree
    let read = send_json(api.get(&url(&format!("blog.{}", zone))), 200).await;
    assert_eq!((str_field(&read, "name"), &read["records"]), (zone.as_str(), &json!({ "blog": text("blog") })));
    assert_eq!(send(api.get(&format!("http://blog.{}/", name)), 200).await.text().await.unwrap(), "blog");
    assert_eq!(send(api.get(&format!("http://uk.{}/", zone)), 200).await.text().await.unwrap(), "uk");
    send(api.get(&url(&format!("missing.{}", zone))), 404).await;

    // one record is updated, but the zone can't be replaced through one
    send_json(api.put(&format!("{}/OLD", url(&format!("blog.{}", name)))).json(&text("old")), 200).await;
    assert_eq!(send(api.get(&format!("http://old.blog.{}/", zone)), 200).await.text().await.unwrap(), "old");
    let body = json!({ "name": zone, "records": { "": text("gone") } });
    send(api.put(&url(&format!("blog.{}", zone))).json(&body), 400).await;
    send(api.patch(&url(&format!("blog.{}", zone))).json(&body), 400).await;

    // the name in the URL is used, not the one in the body
    let updated = send_json(api.put(&url(&zone)).json(&json!({ "name": "someone-else", "records": { "": text("home") } })), 200).await;
    assert_eq!(str_field(&updated, "name"), zone);
    assert_eq!(send(api.get(&format!("http://{}/", zone)), 200).await.text().await.unwrap(), "home");
}

/// Namespaces of PNR names, which are chosen with `x-data-seed`.
mod data_seed {
    use super::*;
    use anttp::config::anttp_config::DEFAULT_RESOLVER_SEED;
    use reqwest::RequestBuilder;

    fn with_seed(request: RequestBuilder, seed: &str) -> RequestBuilder {
        request.header("x-data-seed", seed)
    }

    fn create(api: &Api, kind: &str, name: &str, address: &str) -> RequestBuilder {
        api.post(&format!("http://v1.rest.api/pnr/{}", kind)).json(&json!({ "name": name, "records": { "": record(address) } }))
    }

    fn zone_url(name: &str) -> String {
        format!("http://v1.rest.api/pnr/{}", name)
    }

    /// The zone is found, replaced, appended to, and its records are updated, in the same namespace.
    async fn update_and_get(api: &Api, name: &str, seed: &str, address: &str) -> Value {
        send_json(with_seed(api.put(&zone_url(name)), seed).json(&json!({ "name": name, "records": { "a": record(address) } })), 200).await;
        send_json(with_seed(api.patch(&zone_url(name)), seed).json(&json!({ "name": name, "records": { "b": record(address) } })), 200).await;
        send_json(with_seed(api.put(&format!("{}/c", zone_url(name))), seed).json(&record(address)), 200).await;
        let fetched = send_json(with_seed(api.get(&zone_url(name)), seed), 200).await;
        assert_eq!(fetched["records"].as_object().unwrap().len(), 3, "{}", fetched);
        fetched
    }

    #[tokio::test]
    async fn resolver_is_the_default() {
        let api = api();
        let name = unique_name("pnr-default");
        let home = create_chunk(&api, "pnr default").await;
        let created = send_json(create(&api, "mutable", &name, &home), 201).await;
        for seed in ["resolver", "", DEFAULT_RESOLVER_SEED] {
            let fetched = send_json(with_seed(api.get(&zone_url(&name)), seed), 200).await;
            assert_eq!(fetched["resolver_address"], created["resolver_address"], "seed [{}]", seed);
        }
    }

    #[tokio::test]
    async fn mutable_zone_in_a_custom_namespace() {
        let api = api();
        let name = unique_name("pnr-custom");
        let home = create_chunk(&api, "pnr custom").await;
        let created = send_json(with_seed(create(&api, "mutable", &name, &home), "my-recipes"), 201).await;
        assert_ne!(created["resolver_address"], created["personal_address"]);

        let fetched = update_and_get(&api, &name, "my-recipes", &home).await;
        assert_eq!(fetched["resolver_address"], created["resolver_address"]);

        // taken, for mutable and immutable zones
        for kind in ["mutable", "immutable"] {
            send_json_error(with_seed(create(&api, kind, &name, &home), "my-recipes"), "already registered").await;
        }
    }

    #[tokio::test]
    async fn mutable_personal_zone_has_one_pointer() {
        let api = api();
        let name = unique_name("pnr-personal");
        let home = create_chunk(&api, "pnr personal").await;
        let created = send_json(with_seed(create(&api, "mutable", &name, &home), "personal"), 201).await;
        let address = str_field(&created, "personal_address");
        assert_eq!(str_field(&created, "resolver_address"), address);

        let fetched = update_and_get(&api, &name, "personal", &home).await;
        assert_eq!(str_field(&fetched, "personal_address"), address);

        // it is the ordinary personal pointer with that name
        let pointer = send_json(api.get(&format!("http://v1.rest.api/pointers/{}", name)), 200).await;
        assert_eq!(str_field(&pointer, "address"), address);
        assert_eq!(pointer["is_final"], false);

        send_json_error(with_seed(create(&api, "mutable", &name, &home), "personal"), "already registered").await;
    }

    #[tokio::test]
    async fn immutable_personal_zone_cannot_be_updated() {
        let api = api();
        let name = unique_name("ipnr-personal");
        let home = create_chunk(&api, "immutable pnr personal").await;
        let created = send_json(with_seed(create(&api, "immutable", &name, &home), "personal"), 201).await;
        assert!(created["personal_address"].is_null());

        let fetched = send_json(with_seed(api.get(&zone_url(&name)), "personal"), 200).await;
        assert!(fetched["personal_address"].is_null());
        assert_eq!(record_address(&fetched, ""), home);

        let update = with_seed(api.put(&zone_url(&name)), "personal").json(&json!({ "name": name, "records": {} }));
        send_json_error(update, "immutable").await;
    }

    #[tokio::test]
    async fn mutable_name_is_used_in_one_namespace_only() {
        let api = api();
        let home = create_chunk(&api, "pnr one namespace").await;
        let other = create_chunk(&api, "pnr other namespace").await;
        for (first, second) in [("personal", "resolver"), ("resolver", "my-recipes"), ("my-recipes", "personal")] {
            let name = unique_name("pnr-clash");
            send_json(with_seed(create(&api, "mutable", &name, &home), first), 201).await;
            send_json_error(with_seed(create(&api, "mutable", &name, &other), second), "already").await;
            let fetched = send_json(with_seed(api.get(&zone_url(&name)), first), 200).await;
            assert_eq!(record_address(&fetched, ""), home, "[{}] then [{}]", first, second);
        }
    }

    #[tokio::test]
    async fn name_of_a_personal_pointer_is_refused() {
        let api = api();
        let name = unique_name("pnr-pointer");
        let home = create_chunk(&api, "pnr pointer").await;
        send_json(api.post("http://v1.rest.api/pointers").json(&json!({ "name": name, "content": home })), 201).await;

        send_json_error(create(&api, "mutable", &name, &home), "personal pointer").await;
        for kind in ["mutable", "immutable"] {
            send_json_error(with_seed(create(&api, kind, &name, &home), "personal"), "already registered").await;
        }
        let pointer = send_json(api.get(&format!("http://v1.rest.api/pointers/{}", name)), 200).await;
        assert_eq!(str_field(&pointer, "content"), home);
        assert_eq!(pointer["counter"], 0);

        // an immutable public name doesn't use the personal pointer
        send_json(create(&api, "immutable", &name, &home), 201).await;
    }

    #[tokio::test]
    async fn pointer_that_does_not_lead_to_a_zone_is_not_updated() {
        let api = api();
        let name = unique_name("pnr-not-a-zone");
        let file = create_chunk(&api, "not a zone").await;
        send_json(api.post("http://v1.rest.api/pointers").json(&json!({ "name": name, "content": file })), 201).await;

        let update = with_seed(api.put(&zone_url(&name)), "personal").json(&json!({ "name": name, "records": {} }));
        send_json_error(update, "does not lead to a PNR zone").await;
        let pointer = send_json(api.get(&format!("http://v1.rest.api/pointers/{}", name)), 200).await;
        assert_eq!(str_field(&pointer, "content"), file);
    }

    #[tokio::test]
    async fn name_is_claimed_once_by_requests_at_the_same_time() {
        let api = api();
        let home = create_chunk(&api, "pnr at once").await;
        for _ in 0..5 {
            let name = unique_name("pnr-at-once");
            let claim = |seed: &'static str| with_seed(create(&api, "mutable", &name, &home), seed).send();
            let (a, b, c) = tokio::join!(claim("personal"), claim("resolver"), claim("my-recipes"));
            let mut statuses = [a, b, c].map(|response| response.unwrap().status().as_u16());
            statuses.sort();
            assert_eq!(statuses, [201, 400, 400]);
        }
    }

    #[tokio::test]
    async fn personal_zone_can_be_made_public_on_purpose() {
        let api = api();
        let name = unique_name("pnr-publish");
        let (first, second) = (create_chunk(&api, "pnr publish first").await, create_chunk(&api, "pnr publish second").await);
        let created = send_json(with_seed(create(&api, "mutable", &name, &first), "personal"), 201).await;

        let publish = json!({ "name": name, "content": created["personal_address"], "target_kind": "pointer", "is_final": true });
        send_json(with_seed(api.post("http://v1.rest.api/pointers"), "resolver").json(&publish), 201).await;
        let resolved = send_json(api.get(&format!("http://v1.rest.api/resolve/{}", name)), 200).await;
        assert_eq!(str_field(&resolved, "content"), first);

        // updated in either namespace
        for (seed, address) in [("personal", &second), ("resolver", &first)] {
            send_json(with_seed(api.patch(&zone_url(&name)), seed).json(&json!({ "name": name, "records": { "": record(address) } })), 200).await;
            let resolved = send_json(api.get(&format!("http://v1.rest.api/resolve/{}", name)), 200).await;
            assert_eq!(str_field(&resolved, "content"), address);
        }
    }

    #[tokio::test]
    async fn hosts_use_the_namespace_of_the_resolver_seed() {
        let api = api();
        let home = create_chunk(&api, "pnr host").await;
        let name = unique_name("pnr-host");
        send_json(with_seed(create(&api, "mutable", &name, &home), DEFAULT_RESOLVER_SEED), 201).await;
        let body = send(api.get(&format!("http://{}/", name)), 200).await.text().await.unwrap();
        assert_eq!(body, "pnr host");

        for seed in ["personal", "my-recipes"] {
            let name = unique_name("pnr-no-host");
            send_json(with_seed(create(&api, "mutable", &name, &home), seed), 201).await;
            // the header of the API is not used for hosts
            let response = with_seed(api.get(&format!("http://{}/", name)), seed).send().await.unwrap();
            assert!(!response.status().is_success(), "seed [{}]", seed);
        }
    }

    #[tokio::test]
    async fn zone_of_someone_else_cannot_be_updated() {
        let api = api();
        let name = unique_name("pnr-owned");
        let home = create_chunk(&api, "pnr owned").await;
        // a public pointer to a pointer that isn't made with this app seed, as another instance makes
        let pointer = |seed: &str, body: Value| with_seed(api.post("http://v1.rest.api/pointers"), seed).json(&body);
        // an unsigned zone chunk, as AntTP writes it
        let content = json!({ "type": "anttp.pnr.zone.v1", "name": name, "resolver_address": "0".repeat(64), "signer": null, "records": { "": record(&home) } });
        let zone = create_chunk(&api, &json!({ "content": content.to_string(), "signature": null }).to_string()).await;
        let owned = send_json(pointer("someone-else", json!({ "name": name, "content": zone })), 201).await;
        send_json(pointer("my-recipes", json!({ "name": name, "content": owned["address"], "target_kind": "pointer", "is_final": true })), 201).await;

        let update = json!({ "name": name, "records": {} });
        send_json_error(with_seed(api.put(&zone_url(&name)), "my-recipes").json(&update), "someone else").await;
        send_json_error(with_seed(api.patch(&zone_url(&name)), "my-recipes").json(&update), "someone else").await;
        send_json_error(with_seed(api.put(&format!("{}/a", zone_url(&name))), "my-recipes").json(&record(&home)), "someone else").await;
        send_json_error(with_seed(create(&api, "mutable", &name, &home), "my-recipes"), "already registered").await;

        let fetched = send_json(with_seed(api.get(&zone_url(&name)), "my-recipes"), 200).await;
        assert_eq!(record_address(&fetched, ""), home);
    }

    #[tokio::test]
    async fn names_seeds_and_records_that_are_not_in_the_format_are_refused() {
        let api = api();
        let home = "ab".repeat(32);
        for (invalid, rule) in [("my_site", "only the letters"), ("my site", "only the letters"), ("xn--caf-dma", "3rd and 4th"),
                                ("123", "a number"), ("com", "reserved"), ("local", "reserved"), ("onion", "reserved"), ("resolver", "reserved"), (home.as_str(), "an address")] {
            send_json_error(create(&api, "mutable", invalid, &home), rule).await;
            send_json_error(create(&api, "immutable", invalid, &home), rule).await;
            // `resolver` is the seed of the public namespace
            if invalid != "resolver" {
                send_json_error(with_seed(create(&api, "mutable", "any-name", &home), invalid), rule).await;
            }
        }

        let name = unique_name("pnr-labels");
        let zone = |key: &str| json!({ "name": name, "records": { key: record(&home) } });
        send_json_error(api.post("http://v1.rest.api/pnr/mutable").json(&zone("_dmarc")), "only the letters").await;
        send_json(api.post("http://v1.rest.api/pnr/mutable").json(&zone("2026")), 201).await;
        send_json(api.put(&format!("{}/uk", zone_url(&name))).json(&record(&home)), 200).await;
        for key in ["2026", "uk"] {
            let resolved = send_json(api.get(&format!("http://v1.rest.api/resolve/{}.{}", key, name)), 200).await;
            assert_eq!(str_field(&resolved, "content"), home);
        }
    }

    #[tokio::test]
    async fn seed_that_is_not_utf8_is_refused() {
        let api = api();
        let request = api.get(&zone_url("any")).header("x-data-seed", reqwest::header::HeaderValue::from_bytes(b"caf\xe9").unwrap());
        send_json_error(request, "UTF-8").await;
    }

    async fn send_json_error(request: RequestBuilder, message: &str) {
        let body = send(request, 400).await.text().await.unwrap();
        assert!(body.contains(message), "expected [{}] in: {}", message, body);
    }
}

mod text_records {
    use futures_util::future::join_all;
    use super::*;

    fn text_record(text: &str) -> Value {
        json!({ "text": text, "record_type": "TXT", "ttl": 60 })
    }

    fn zone_url(name: &str) -> String {
        format!("http://v1.rest.api/pnr/{}", name)
    }

    async fn create(api: &Api, kind: &str, name: &str, records: Value) -> Value {
        send_json(api.post(&format!("http://v1.rest.api/pnr/{}", kind)).json(&json!({ "name": name, "records": records })), 201).await
    }

    #[tokio::test]
    async fn text_is_returned_as_it_was_stored() {
        let api = api();
        let home = create_chunk(&api, "text home").await;
        for kind in ["mutable", "immutable"] {
            let name = unique_name("pnr-text");
            let records = json!({ "": record(&home), "note": text_record("a \"quoted\"\n\\ caf\u{e9} \u{1f408}"), "empty": text_record("") });
            let created = create(&api, kind, &name, records.clone()).await;
            assert_eq!(created["records"], records);
            assert_eq!(send_json(api.get(&zone_url(&name)), 200).await["records"], records);

            for key in ["note", "empty"] {
                let fetched = send_json(api.get(&format!("{}/{}", zone_url(&name), key)), 200).await;
                assert_eq!(fetched["is_signed"], false);
                assert_eq!(record_of(fetched), records[key]);
            }
            send(api.get(&format!("{}/missing", zone_url(&name))), 404).await;
        }
        // a name is looked up on the network: not found if it answers, or 502 if it can't be
        // reached (e.g. in CI), as an unreachable network doesn't show there is no zone
        let status = api.get(&format!("{}/note", zone_url(&unique_name("pnr-no-zone")))).send().await.unwrap().status().as_u16();
        assert!(status == 404 || status == 502, "expected 404 or 502, got {}", status);
    }

    #[tokio::test]
    async fn invalid_records_are_refused() {
        let api = api();
        let address = create_chunk(&api, "text invalid").await;
        let name = unique_name("pnr-text-invalid");
        let records = json!({ "note": text_record("kept") });
        create(&api, "mutable", &name, records.clone()).await;

        for invalid in [
            json!({ "record_type": "TXT", "ttl": 60 }),
            json!({ "record_type": "TXT", "ttl": 60, "text": null }),
            json!({ "record_type": "TXT", "ttl": 60, "address": address }),
            json!({ "record_type": "TXT", "ttl": 60, "address": address, "text": "hi" }),
            json!({ "record_type": "A", "ttl": 60 }),
            json!({ "record_type": "A", "ttl": 60, "address": "" }),
            json!({ "record_type": "A", "ttl": 60, "text": "hi" }),
            json!({ "record_type": "A", "ttl": 60, "address": address, "text": "hi" }),
            json!({ "record_type": "X", "ttl": 60, "address": address }),
            json!({ "ttl": 60, "address": address }),
        ] {
            let zone = |name: &str| json!({ "name": name, "records": { "bad": invalid } });
            for kind in ["mutable", "immutable"] {
                send(api.post(&format!("http://v1.rest.api/pnr/{}", kind)).json(&zone(&unique_name("pnr-text-refused"))), 400).await;
            }
            send(api.put(&zone_url(&name)).json(&zone(&name)), 400).await;
            send(api.patch(&zone_url(&name)).json(&zone(&name)), 400).await;
            send(api.put(&format!("{}/bad", zone_url(&name))).json(&invalid), 400).await;
        }
        assert_eq!(send_json(api.get(&zone_url(&name)), 200).await["records"], records);
    }

    #[tokio::test]
    async fn zone_is_limited_to_a_chunk() {
        const MIB: usize = 1024 * 1024;
        let api = api();
        let name = unique_name("pnr-text-large");
        // over the 2 MiB that JSON requests are limited to by default
        create(&api, "mutable", &name, json!({ "large": text_record(&"a".repeat(3 * MIB)) })).await;

        // too large with the record that is there already, and too large once escaped
        send(api.put(&format!("{}/more", zone_url(&name))).json(&text_record(&"b".repeat(MIB))), 413).await;
        send(api.put(&zone_url(&name)).json(&json!({ "name": name, "records": { "lines": text_record(&"\n".repeat(2 * MIB)) } })), 413).await;
        send(api.post("http://v1.rest.api/pnr/mutable")
            .json(&json!({ "name": unique_name("pnr-text-larger"), "records": { "": text_record(&"c".repeat(4 * MIB)) } })), 413).await;

        let zone = send_json(api.get(&zone_url(&name)), 200).await;
        assert_eq!(zone["records"].as_object().unwrap().len(), 1);
        assert_eq!(zone["records"]["large"]["text"].as_str().unwrap().len(), 3 * MIB);
    }

    #[tokio::test]
    async fn updates_at_the_same_time_are_all_kept() {
        let api = api();
        let name = unique_name("pnr-text-race");
        create(&api, "mutable", &name, json!({})).await;
        join_all((0..20).map(|i| {
            let (key, record) = (format!("r{}", i), text_record(&i.to_string()));
            let request = if i % 2 == 0 {
                api.put(&format!("{}/{}", zone_url(&name), key)).json(&record)
            } else {
                api.patch(&zone_url(&name)).json(&json!({ "name": name, "records": { key: record } }))
            };
            send(request, 200)
        })).await;
        let zone = send_json(api.get(&zone_url(&name)), 200).await;
        for i in 0..20 {
            assert_eq!(zone["records"][format!("r{}", i)]["text"], i.to_string(), "{}", zone);
        }
    }

    #[tokio::test]
    async fn hosts_serve_the_text() {
        let api = api();
        for kind in ["mutable", "immutable"] {
            let name = unique_name("pnr-text-host");
            let html = "<script>alert('caf\u{e9}')</script>";
            create(&api, kind, &name, json!({ "": text_record(html), "note": text_record("a note"), "empty": text_record("") })).await;

            for (url, text) in [
                (format!("http://{}/", name), html), (format!("http://note.{}/", name), "a note"),
                (format!("http://empty.{}/", name), ""), (format!("/{}", name), html),
            ] {
                let response = send(api.get(&url), 200).await;
                let headers = response.headers().clone();
                assert_eq!(headers["content-type"], "text/plain; charset=utf-8");
                assert_eq!(headers["x-content-type-options"], "nosniff");
                assert_eq!(headers["cache-control"], "max-age=60, public");
                assert_eq!(response.text().await.unwrap(), text, "{}", url);

                let head = send(api.head(&url), 200).await;
                assert_eq!(head.headers()["content-type"], headers["content-type"]);
                assert_eq!(head.headers()["etag"], headers["etag"]);
                assert_eq!(head.text().await.unwrap(), "");
                send(api.get(&url).header("if-none-match", &headers["etag"]), 304).await;
            }

            send(api.get(&format!("http://{}/some/path", name)), 404).await;
            // a text has no address
            send(api.get(&format!("http://v1.rest.api/resolve/{}", name)), 404).await;
            send(api.get(&format!("http://v1.rest.api/resolve/note.{}", name)), 404).await;
        }
    }

    #[tokio::test]
    async fn host_follows_a_change_of_type() {
        let api = api();
        let name = unique_name("pnr-text-change");
        // the same content, so only its type differs
        let address = create_chunk(&api, "same content").await;
        create(&api, "mutable", &name, json!({ "www": record(&address) })).await;
        let url = format!("http://www.{}/", name);
        let chunk_etag = send(api.get(&url), 200).await.headers()["etag"].clone();

        send_json(api.put(&format!("{}/www", zone_url(&name))).json(&text_record("same content")), 200).await;
        let response = send(api.get(&url).header("if-none-match", chunk_etag), 200).await;
        assert_eq!(response.headers()["content-type"], "text/plain; charset=utf-8");
        assert_eq!(response.text().await.unwrap(), "same content");
    }
}

mod id_records {
    use super::*;
    use crate::common::Api;
    use reqwest::RequestBuilder;
    use crate::identity::{identity_of_its_own, identity_rotating_to_app_key, server_with_own_key};

    fn id_record(address: &str) -> Value {
        json!({ "address": address, "record_type": "ID", "ttl": 60 })
    }

    fn create(api: &Api, kind: &str, name: &str, records: Value) -> RequestBuilder {
        api.post(&format!("http://v1.rest.api/pnr/{}", kind)).json(&json!({ "name": name, "records": records }))
    }

    async fn send_json_error(request: RequestBuilder, message: &str) {
        let body = send(request, 400).await.text().await.unwrap();
        assert!(body.contains(message), "expected [{}] in: {}", message, body);
    }

    async fn get_record(api: &Api, name: &str, record: &str) -> Value {
        send_json(api.get(&format!("http://v1.rest.api/pnr/{}/{}", name, record)), 200).await
    }

    /// The content of the head served at the host, with its headers checked.
    async fn served_head(api: &Api, name: &str, d0: &str, head: &str) -> Value {
        let url = format!("http://{}/", name);
        let response = send(api.get(&url), 200).await;
        let headers = response.headers().clone();
        assert_eq!(headers["content-type"], "application/json");
        assert_eq!(headers["x-content-type-options"], "nosniff");
        assert_eq!((&headers["x-identity"], &headers["x-identity-head"], &headers["x-identity-key-status"]), (&d0.parse().unwrap(), &head.parse().unwrap(), &"current".parse().unwrap()));
        // not cached as immutable, nor for longer than a current key is (10 x --cached-mutable-ttl)
        assert_eq!(headers["cache-control"], "max-age=50, public");
        assert_eq!(headers["etag"], format!("\"{}\"", head));
        // exactly as it is stored
        let body = response.bytes().await.unwrap();
        let stored = send(api.get(&format!("http://v1.rest.api/binary/chunks/{}", head)), 200).await.bytes().await.unwrap();
        assert_eq!(body, stored);

        let not_modified = send(api.get(&url).header("if-none-match", &headers["etag"]), 304).await;
        assert_eq!(not_modified.headers()["x-identity-head"], headers["x-identity-head"]);
        // the signed content is kept as the text that was signed
        let document: Value = serde_json::from_slice(&body).unwrap();
        assert!(document["signature"].is_string());
        serde_json::from_str(document["content"].as_str().unwrap()).unwrap()
    }

    #[tokio::test]
    async fn name_leads_to_the_latest_key_of_an_identity() {
        let server = server_with_own_key("pnr-id-rotate");
        let api = Api::new(&server, "disk");
        let (d0, _) = identity_rotating_to_app_key(&api).await;
        let name = unique_name("pnr-id");
        let site = create_chunk(&api, "the site of an identity").await;
        let created = send_json(create(&api, "immutable", &name, json!({ "": id_record(&d0), "id": id_record(&d0), "www": record(&site) })), 201).await;
        assert_eq!(created["records"][""], id_record(&d0));

        // the zone has the record as it is stored
        let zone = send_json(api.get(&format!("http://v1.rest.api/pnr/{}", name)), 200).await;
        assert_eq!(zone["records"][""], id_record(&d0));
        // the REST API can't get the record of the bare name, so another record leads to it too
        let fetched = get_record(&api, &name, "id").await;
        assert_eq!((&fetched["address"], &fetched["record_type"]), (&json!(d0), &json!("ID")));
        let identity = &fetched["identity"];
        assert_eq!((&identity["identity"], &identity["document"], &identity["head"], &identity["key_status"]), (&json!(d0), &json!(d0), &json!(d0), &json!("current")));
        assert_eq!(identity["claims"]["nickname"], "made here");

        let served = served_head(&api, &name, &d0, &d0).await;
        assert_eq!(served["claims"]["nickname"], "made here");
        // a name can have a site as well
        assert_eq!(send(api.get(&format!("http://www.{}/", name)), 200).await.text().await.unwrap(), "the site of an identity");
        send(api.get(&format!("http://{}/some/path", name)), 404).await;
        send(api.get(&format!("http://v1.rest.api/resolve/{}", name)), 404).await;

        // the record never changes, but leads to the new key once the identity is rotated
        let claims = json!({ "nickname": "rotated" });
        let rotated = send_json(api.put(&format!("http://v1.rest.api/identities/{}", d0))
            .json(&json!({ "next_seed": unique_name("next-seed"), "claims": claims })), 200).await;
        let d1 = str_field(&rotated, "document");
        let identity = get_record(&api, &name, "id").await["identity"].clone();
        assert_eq!((&identity["identity"], &identity["document"], &identity["head"], &identity["key_status"]), (&json!(d0), &json!(d1), &json!(d1), &json!("current")));
        assert_eq!((&identity["public_key"], &identity["previous"]), (&rotated["public_key"], &json!(d0)));
        let served = served_head(&api, &name, &d0, d1).await;
        assert_eq!(served["claims"]["nickname"], "rotated");

        // a later document doesn't lead to the whole chain
        let later = send(create(&api, "immutable", &unique_name("pnr-id-later"), json!({ "": id_record(d1) })), 400).await;
        assert!(later.text().await.unwrap().contains("not the first document"));
    }

    #[tokio::test]
    async fn id_records_are_only_allowed_in_immutable_zones() {
        let api = api();
        let (d0, _) = identity_of_its_own(&api).await;
        let message = "only allowed in immutable zones";
        send_json_error(create(&api, "mutable", &unique_name("pnr-id-mutable"), json!({ "": id_record(&d0) })), message).await;

        let name = unique_name("pnr-id-mutable");
        let address = create_chunk(&api, "pnr id mutable").await;
        send_json(create(&api, "mutable", &name, json!({ "": record(&address) })), 201).await;
        let zone_url = format!("http://v1.rest.api/pnr/{}", name);
        send_json_error(api.put(&format!("{}/id", zone_url)).json(&id_record(&d0)), message).await;
        send_json_error(api.patch(&zone_url).json(&json!({ "name": name, "records": { "id": id_record(&d0) } })), message).await;
        send_json_error(api.put(&zone_url).json(&json!({ "name": name, "records": { "": id_record(&d0) } })), message).await;
        assert_eq!(send_json(api.get(&zone_url), 200).await["records"].as_object().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn id_records_need_the_first_document_of_an_identity() {
        let api = api();
        let not_a_document = create_chunk(&api, "not an identity document").await;
        // a missing document is looked up on the network, which may be unreachable (502), so the unit
        // tests cover it
        for address in ["ab", &"g".repeat(64), &not_a_document] {
            send(create(&api, "immutable", &unique_name("pnr-id-invalid"), json!({ "": id_record(address) })), 400).await;
        }
        for invalid in [json!({ "record_type": "ID", "ttl": 60 }), json!({ "record_type": "ID", "ttl": 60, "address": "ab".repeat(32), "text": "hi" })] {
            send(create(&api, "immutable", &unique_name("pnr-id-invalid"), json!({ "": invalid })), 400).await;
        }
    }
}

/// Zones signed with the app key, referring to its identity document (#333). A key has one identity
/// document, so each test that signs starts a server of its own, with an app key of its own.
mod signing {
    use ant_core::data::ml_dsa_65;
    use super::*;
    use crate::identity::{create_identity, server_with_own_key};

    fn zone_url(name: &str) -> String {
        format!("http://v1.rest.api/pnr/{}", name)
    }

    fn text(text: &str) -> Value {
        json!({ "text": text, "record_type": "TXT", "ttl": 60 })
    }

    async fn get(api: &Api, url: &str, signer: Option<&str>) -> Value {
        let request = api.get(url);
        let request = match signer {
            Some(signer) => request.header("x-signer-public-key", signer),
            None => request,
        };
        send_json(request, 200).await
    }

    #[tokio::test]
    async fn signed_zone_is_verified_and_stays_signed() {
        let server = server_with_own_key("pnr-signed");
        let api = Api::new(&server, "disk");
        let identity = create_identity(&api).await;
        let document = str_field(&identity, "document").to_string();
        let name = unique_name("pnr-signed");

        let created = send_json(api.post("http://v1.rest.api/pnr/mutable")
            .json(&json!({ "name": name, "records": { "": text("release 1.0"), "note": text("hello") }, "is_signed": true })), 201).await;
        assert_eq!((&created["is_signed"], &created["version"]), (&json!(true), &json!(0)));
        assert_eq!((&created["signature"]["document"], &created["signature"]["key_status"]), (&json!(document), &json!("current")));

        // nothing is verified unless asked, but the signer that the zone declares is returned
        for url in [zone_url(&name), format!("{}/note", zone_url(&name))] {
            assert_eq!(get(&api, &url, None).await["signature"], json!({ "document": document, "identity": null, "head": null }));
        }

        let fetched = get(&api, &zone_url(&name), Some("declared")).await;
        assert_eq!((&fetched["is_signed"], &fetched["version"]), (&json!(true), &json!(0)));
        let signature = &fetched["signature"];
        assert_eq!((&signature["verified"], &signature["key_status"]), (&json!(true), &json!("current")));
        assert_eq!((&signature["document"], &signature["identity"], &signature["head"]), (&json!(document), &json!(document), &json!(document)));
        assert_eq!(fetched["records"]["note"], text("hello"));

        // a single record has the same signer and result
        let record = get(&api, &format!("{}/note", zone_url(&name)), Some("declared")).await;
        assert_eq!((&record["is_signed"], &record["signature"]), (&json!(true), signature));
        assert_eq!(record_of(record), text("hello"));

        // the signer can be expected by its identity or its key
        let other_key = hex::encode(ml_dsa_65().generate_keypair().unwrap().0.to_bytes());
        for (signer, verified) in [
            (document.clone(), true), (crate::crypto::public_key(&api).await, true), (other_key, false), ("ab".repeat(32), false),
        ] {
            for url in [zone_url(&name), format!("{}/note", zone_url(&name))] {
                let fetched = get(&api, &url, Some(&signer)).await;
                let signature = &fetched["signature"];
                assert_eq!(signature["verified"], verified, "{} {}", url, signer);
                assert_eq!(signature["invalid_reason"].is_string(), !verified, "{} {}", url, signer);
            }
        }

        // an update keeps it signed, with a higher version
        let updated = send_json(api.put(&format!("{}/note", zone_url(&name))).json(&text("bye")), 200).await;
        assert_eq!((&updated["is_signed"], &updated["version"]), (&json!(true), &json!(1)));
        let fetched = get(&api, &zone_url(&name), Some("declared")).await;
        assert_eq!((&fetched["version"], &fetched["signature"]["verified"]), (&json!(1), &json!(true)));
        assert_eq!(fetched["records"]["note"], text("bye"));
        // and hosts are resolved as for any zone
        assert_eq!(send(api.get(&format!("http://note.{}/", name)), 200).await.text().await.unwrap(), "bye");

        // until it is updated with is_signed false
        let unsigned = send_json(api.put(&zone_url(&name))
            .json(&json!({ "name": name, "records": { "": text("release 1.1") }, "is_signed": false })), 200).await;
        assert_eq!(unsigned["is_signed"], false);
        let fetched = get(&api, &zone_url(&name), Some(&document)).await;
        assert_eq!((&fetched["is_signed"], &fetched["version"]), (&json!(false), &json!(2)));
        assert!(fetched.get("signature").is_none(), "{}", fetched);
    }

    #[tokio::test]
    async fn signing_without_an_identity_is_refused() {
        let server = server_with_own_key("pnr-signed-no-identity");
        let api = Api::new(&server, "disk");
        let name = unique_name("pnr-no-identity");
        let zone = |is_signed: Option<bool>| {
            let mut zone = json!({ "name": name, "records": { "": text("hello") } });
            if let Some(is_signed) = is_signed {
                zone["is_signed"] = json!(is_signed);
            }
            zone
        };
        for kind in ["mutable", "immutable"] {
            send(api.post(&format!("http://v1.rest.api/pnr/{}", kind)).json(&zone(Some(true))), 404).await;
        }
        // nothing was written, so the name is still free
        let created = send_json(api.post("http://v1.rest.api/pnr/mutable").json(&zone(None)), 201).await;
        assert_eq!(created["is_signed"], false);
        send(api.put(&zone_url(&name)).json(&zone(Some(true))), 404).await;
        assert_eq!(get(&api, &zone_url(&name), None).await["version"], 0);
    }

    #[tokio::test]
    async fn unsigned_zone_is_reported_as_not_signed() {
        let api = api();
        let name = unique_name("pnr-unsigned");
        send_json(api.post("http://v1.rest.api/pnr/immutable").json(&json!({ "name": name, "records": { "note": text("hello") } })), 201).await;
        for signer in [None, Some("ab".repeat(32))] {
            let fetched = get(&api, &zone_url(&name), signer.as_deref()).await;
            assert_eq!(fetched["is_signed"], false);
            assert!(fetched.get("signature").is_none(), "{}", fetched);
            // the final counter of its pointer
            assert_eq!(fetched["version"], json!(u64::MAX));
        }
    }
}
