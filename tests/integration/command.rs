use serde_json::{json, Value};
use crate::api;
use crate::common::{send, send_json, str_field, unique_name};
use crate::pnr::{create_chunk, record};

#[tokio::test]
async fn get_commands_returns_list() {
    // cache only store types never queue network commands
    let commands = send_json(api().get("http://v1.rest.api/commands"), 200).await;
    assert_eq!(commands, json!({ "items": [], "total": 0, "limit": 100, "offset": 0 }));
}

#[tokio::test]
async fn get_commands_takes_repeated_filters() {
    let url = "http://v1.rest.api/commands?state=FAILED&state=ABORTED&stage=CHECKING_PAYMENT&queue=KEYED&name=A&name=B\
        &address=ab&batch_id=b&from=1&to=2&updated_since=3&order=asc&limit=5000&offset=10";
    let commands = send_json(api().get(url), 200).await;
    // a limit over the maximum is lowered to it
    assert_eq!(commands, json!({ "items": [], "total": 0, "limit": 1000, "offset": 10 }));
}

#[tokio::test]
async fn get_commands_refuses_invalid_parameters() {
    for query in ["limit=-1", "limit=x", "offset=x", "order=up", "state=failed", "stage=x", "queue=x", "from=x", "updated_since=x", "stat=FAILED"] {
        let error = send_json(api().get(&format!("http://v1.rest.api/commands?{}", query)), 400).await;
        assert!(error["BadRequest"].is_string(), "{}: {}", query, error);
    }
}

#[tokio::test]
async fn get_command_that_is_not_listed() {
    send(api().get("http://v1.rest.api/commands/1"), 404).await;
    send(api().get("http://v1.rest.api/commands/abc"), 400).await;
}

#[tokio::test]
async fn get_queues_lists_empty_queues() {
    let queues = send_json(api().get("http://v1.rest.api/queues"), 200).await;
    let queues = queues["items"].as_array().unwrap();
    // the default 4 lanes, and the one for chunks
    let types: Vec<_> = queues.iter().map(|queue| queue["type"].as_str().unwrap()).collect();
    assert_eq!(types, ["BULK", "KEYED", "KEYED", "KEYED", "UNORDERED"]);
    for queue in queues {
        assert_eq!((&queue["capacity"], &queue["waiting"], &queue["current"]), (&json!(128), &json!(0), &json!([])), "{}", queue);
    }
}

fn assert_no_commands_queued(response: &Value) {
    assert_eq!(response["command_ids"], json!([]), "expected an empty list of command IDs in {}", response);
}

#[tokio::test]
async fn writes_kept_locally_return_no_command_ids() {
    let api = api();
    let chunk = send_json(api.post("http://v1.rest.api/binary/chunks").body("command ids"), 201).await;
    assert_no_commands_queued(&chunk);

    let public_data = send_json(api.post("http://v1.rest.api/binary/public_data").body("command ids"), 201).await;
    assert_no_commands_queued(&public_data);

    let pointer = send_json(api.post("http://v1.rest.api/pointers")
        .json(&json!({ "name": unique_name("command-ids"), "content": str_field(&chunk, "address") })), 201).await;
    assert_no_commands_queued(&pointer);

    let home = create_chunk(&api, "command ids home").await;
    let pnr = send_json(api.post("http://v1.rest.api/pnr/mutable")
        .json(&json!({ "name": unique_name("command-ids"), "records": { "": record(&home) } })), 201).await;
    assert_no_commands_queued(&pnr);
}

#[tokio::test]
async fn reads_return_no_command_ids() {
    let api = api();
    let chunk = send_json(api.post("http://v1.rest.api/binary/chunks").body("read without command ids"), 201).await;
    let fetched = send_json(api.get(&format!("http://v1.rest.api/chunks/{}", str_field(&chunk, "address"))), 200).await;
    assert!(fetched.get("command_ids").is_none(), "expected no command IDs in {}", fetched);
}
