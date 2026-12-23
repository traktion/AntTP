//! The MCP tools, called with an MCP client. `reserved_host` checks the handshake without one.
use rmcp::ServiceError;
use rmcp::model::ErrorCode;
use serde_json::{json, Value};
use crate::common::{call_tool, mcp_client, unique_name};
use crate::server;

fn error_code(result: Result<Value, ServiceError>) -> ErrorCode {
    match result {
        Err(ServiceError::McpError(error)) => error.code,
        other => panic!("expected an MCP error but got {:?}", other),
    }
}

#[tokio::test]
async fn command_tools_are_listed() {
    let mcp = mcp_client(server()).await;
    let tools = mcp.list_all_tools().await.unwrap();
    for name in ["get_commands", "get_command", "get_queues"] {
        assert!(tools.iter().any(|tool| tool.name == name), "[{}] is not listed", name);
    }
}

#[tokio::test]
async fn get_commands_takes_filters() {
    let mcp = mcp_client(server()).await;
    let commands = call_tool(&mcp, "get_commands", json!({})).await.unwrap();
    assert_eq!(commands, json!({ "items": [], "total": 0, "limit": 100, "offset": 0 }));

    let filters = json!({
        "state": ["FAILED", "ABORTED"], "stage": ["CHECKING_PAYMENT"], "queue": ["KEYED"], "name": ["A"], "address": "ab",
        "batch_id": "b", "from": 1, "to": 2, "updated_since": 3, "order": "asc", "limit": 5000, "offset": 10
    });
    let commands = call_tool(&mcp, "get_commands", filters).await.unwrap();
    // a limit over the maximum is lowered to it
    assert_eq!(commands, json!({ "items": [], "total": 0, "limit": 1000, "offset": 10 }));
}

#[tokio::test]
async fn get_commands_refuses_invalid_parameters() {
    let mcp = mcp_client(server()).await;
    for arguments in [json!({ "limit": -1 }), json!({ "state": ["failed"] }), json!({ "order": "up" }), json!({ "stat": ["FAILED"] })] {
        let code = error_code(call_tool(&mcp, "get_commands", arguments.clone()).await);
        assert_eq!(code, ErrorCode::INVALID_PARAMS, "{}", arguments);
    }
}

#[tokio::test]
async fn get_command_that_is_not_listed() {
    let mcp = mcp_client(server()).await;
    for (id, code) in [("1", ErrorCode::RESOURCE_NOT_FOUND), ("abc", ErrorCode::INVALID_PARAMS)] {
        assert_eq!(error_code(call_tool(&mcp, "get_command", json!({ "id": id })).await), code, "{}", id);
    }
}

#[tokio::test]
async fn get_queues_lists_empty_queues() {
    let mcp = mcp_client(server()).await;
    let queues = call_tool(&mcp, "get_queues", json!({})).await.unwrap();
    let types: Vec<_> = queues["items"].as_array().unwrap().iter().map(|queue| queue["type"].as_str().unwrap()).collect();
    assert_eq!(types, ["BULK", "KEYED", "KEYED", "KEYED", "UNORDERED"]);
}

#[tokio::test]
async fn pointer_tools_take_an_optional_data_seed() {
    let mcp = mcp_client(server()).await;
    let name = unique_name("mcp-seed");
    let target = "ab".repeat(32);
    let mut addresses = vec![];
    for seed in [json!({}), json!({ "data_seed": "My-Recipes" })] {
        let with_seed = |mut arguments: Value| {
            arguments.as_object_mut().unwrap().extend(seed.as_object().unwrap().clone());
            arguments
        };
        let write = with_seed(json!({ "address": name, "name": name, "content": target, "store_type": "memory" }));
        let created = call_tool(&mcp, "create_pointer", write.clone()).await.unwrap();
        let updated = call_tool(&mcp, "update_pointer", write).await.unwrap();
        let fetched = call_tool(&mcp, "get_pointer", with_seed(json!({ "address": name }))).await.unwrap();
        assert_eq!(updated["address"], created["address"]);
        assert_eq!(fetched["address"], created["address"]);
        addresses.push(created["address"].clone());
    }
    assert_ne!(addresses[0], addresses[1]);

    let personal = call_tool(&mcp, "get_pointer", json!({ "address": name, "data_seed": "personal" })).await.unwrap();
    assert_eq!(personal["address"], addresses[0]);

    // not a custom seed, which anyone could guess
    assert!(call_tool(&mcp, "get_pointer", json!({ "address": name, "data_seed": "personal " })).await.is_err());

    // another seed, so there is no pointer to update
    let mistyped = json!({ "address": name, "name": name, "content": target, "store_type": "memory", "data_seed": "my-recipes" });
    assert!(call_tool(&mcp, "update_pointer", mistyped).await.is_err());
    assert!(call_tool(&mcp, "get_pointer", json!({ "address": name, "data_seed": "my-recipes" })).await.is_err());
}

#[tokio::test]
async fn pnr_tools_take_an_optional_data_seed() {
    let mcp = mcp_client(server()).await;
    for seed in [None, Some("my-recipes"), Some("personal")] {
        let name = unique_name("mcp-pnr");
        let mut write = json!({ "name": name, "record": "www", "address": "ab".repeat(32), "ttl": 60, "store_type": "memory" });
        if let Some(seed) = seed {
            write["data_seed"] = json!(seed);
        }
        let created = call_tool(&mcp, "create_pnr_zone", write.clone()).await.unwrap();
        call_tool(&mcp, "update_pnr_zone", write.clone()).await.unwrap();
        call_tool(&mcp, "update_pnr_record", write).await.unwrap();

        // the public namespace is the default
        let get = json!({ "name": name, "data_seed": seed.unwrap_or("resolver") });
        let fetched = call_tool(&mcp, "get_pnr_zone", get).await.unwrap();
        assert_eq!(fetched["resolver_address"], created["resolver_address"]);
        assert_eq!(fetched["records"].as_object().unwrap().len(), 2);
        assert_eq!(created["resolver_address"] == created["personal_address"], seed == Some("personal"));
    }

    assert!(call_tool(&mcp, "get_pnr_zone", json!({ "name": "any", "data_seed": "personal " })).await.is_err());
}

#[tokio::test]
async fn pnr_tools_take_id_records_in_immutable_zones() {
    let mcp = mcp_client(server()).await;
    let (d0, _) = crate::identity::identity_of_its_own(&crate::api()).await;
    let name = unique_name("mcp-id");
    let id = json!({ "address": d0, "record_type": "ID" });
    let created = call_tool(&mcp, "create_immutable_pnr_zone", json!({ "name": name, "records": { "": id }, "store_type": "memory" })).await.unwrap();
    assert_eq!(created["records"][""], json!({ "address": d0, "record_type": "ID", "ttl": 60 }));
    assert!(created["personal_address"].is_null());

    let fetched = call_tool(&mcp, "get_pnr_record", json!({ "name": name, "record": "", "store_type": "memory" })).await.unwrap();
    assert_eq!((&fetched["identity"]["head"], &fetched["identity"]["key_status"]), (&json!(d0), &json!("current")));
    // never in a mutable zone
    let update = json!({ "name": name, "record": "id", "address": d0, "record_type": "ID", "ttl": 60, "store_type": "memory" });
    assert!(call_tool(&mcp, "update_pnr_record", update).await.is_err());
}

#[tokio::test]
async fn pnr_tools_take_text_records() {
    let mcp = mcp_client(server()).await;
    let name = unique_name("mcp-text");
    let address = "ab".repeat(32);
    call_tool(&mcp, "create_pnr_zone", json!({ "name": name, "address": address, "ttl": 60, "store_type": "memory" })).await.unwrap();
    let update = |fields: Value| {
        let mut arguments = json!({ "name": name, "record": "note", "ttl": 60, "store_type": "memory" });
        arguments.as_object_mut().unwrap().extend(fields.as_object().unwrap().clone());
        call_tool(&mcp, "update_pnr_record", arguments)
    };
    update(json!({ "record_type": "TXT", "text": "hello" })).await.unwrap();
    for (record, expected) in [
        ("", json!({ "address": address, "record_type": "A", "ttl": 60 })),
        ("note", json!({ "text": "hello", "record_type": "TXT", "ttl": 60 })),
    ] {
        let fetched = call_tool(&mcp, "get_pnr_record", json!({ "name": name, "record": record })).await.unwrap();
        assert_eq!((&fetched["is_signed"], &fetched["version"]), (&json!(false), &json!(1)));
        assert_eq!(crate::pnr::record_of(fetched), expected);
    }
    assert!(call_tool(&mcp, "get_pnr_record", json!({ "name": name, "record": "missing" })).await.is_err());

    for invalid in [
        json!({ "record_type": "X", "address": address }), json!({ "record_type": "TXT" }), json!({ "text": "hello" }),
        json!({ "record_type": "TXT", "text": "hello", "address": address }), json!({}),
    ] {
        assert!(update(invalid.clone()).await.is_err(), "{}", invalid);
    }
}

#[tokio::test]
async fn pnr_tools_sign_zones() {
    // a key has one identity document, so this has a server of its own
    let server = crate::identity::server_with_own_key("mcp-pnr-signed");
    let identity = crate::identity::create_identity(&crate::common::Api::new(&server, "memory")).await;
    let document = identity["document"].as_str().unwrap();
    let mcp = mcp_client(&server).await;
    let name = unique_name("mcp-signed");
    let write = json!({ "name": name, "address": "ab".repeat(32), "ttl": 60, "store_type": "memory", "is_signed": true });
    let created = call_tool(&mcp, "create_pnr_zone", write).await.unwrap();
    assert_eq!((&created["is_signed"], &created["signature"]["document"]), (&json!(true), &json!(document)));

    for (signer, verified) in [(document.to_string(), true), ("declared".to_string(), true), ("ab".repeat(32), false)] {
        let get = json!({ "name": name, "store_type": "memory", "signer_public_key": signer });
        let fetched = call_tool(&mcp, "get_pnr_zone", get.clone()).await.unwrap();
        assert_eq!((&fetched["is_signed"], &fetched["signature"]["verified"]), (&json!(true), &json!(verified)), "{}", fetched);
        let mut get_record = get;
        get_record["record"] = json!("");
        let record = call_tool(&mcp, "get_pnr_record", get_record).await.unwrap();
        assert_eq!(record["signature"], fetched["signature"]);
    }

    // an update keeps it signed
    let update = json!({ "name": name, "address": "cd".repeat(32), "ttl": 60, "store_type": "memory" });
    let updated = call_tool(&mcp, "update_pnr_zone", update).await.unwrap();
    assert_eq!((&updated["is_signed"], &updated["version"]), (&json!(true), &json!(1)));
}
