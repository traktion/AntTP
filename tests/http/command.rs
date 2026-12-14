use crate::api;
use std::path::Path;
use std::time::Duration;
use serde_json::Value;
use crate::common::{send_json, unique_name, Api};
use crate::server;

#[tokio::test]
async fn get_commands_returns_list() {
    // cache only store types never queue network commands
    let commands = send_json(api().get("/anttp-0/command"), 200).await;
    assert!(commands.is_array(), "expected a list of commands but got {}", commands);
}

/// Network writes wait for a batch to fill, so nothing connects to the network or needs a wallet.
/// The only test that queues network writes, as it clears them all.
#[tokio::test]
async fn cleared_writes_are_dropped_without_being_sent() {
    let api = Api::new(server(), "network");
    let queued = |kind: &str| {
        let queue = Path::new(env!("CARGO_TARGET_TMPDIR")).join("anttp-http-cache").join("queue");
        std::fs::read_dir(queue.join(kind)).unwrap().count()
    };
    let content = unique_name("cleared");
    for path in ["/anttp-0/binary/chunk", "/anttp-0/binary/public_data"] {
        send_json(api.post(path).body(content.clone()), 201).await;
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    let commands = async || send_json(api.get("/anttp-0/command"), 200).await.as_array().unwrap().clone();
    let in_state = |commands: &[Value], state: &str| commands.iter().filter(|command| command["state"] == state).count();
    assert_eq!(in_state(&commands().await, "WAITING"), 2);
    assert!(queued("commands") == 2 && queued("chunks") >= 2);

    let cleared = send_json(api.post("/anttp-0/command/clear"), 200).await;
    assert_eq!(cleared["commands"], 2);
    for _ in 0..50 {
        if in_state(&commands().await, "ABORTED") == 2 { break }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let commands = commands().await;
    assert_eq!(in_state(&commands, "ABORTED"), 2);
    assert!(commands.iter().all(|command| command["running_at"].is_null()), "never ran: {:?}", commands);
    assert_eq!((queued("commands"), queued("chunks"), queued("batches")), (0, 0, 0));

    assert_eq!(send_json(api.post("/anttp-0/command/flush"), 200).await["commands"], 0);
}
