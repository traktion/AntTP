use crate::api;
use crate::common::send_json;

#[tokio::test]
async fn get_commands_returns_list() {
    // cache only store types never queue network commands
    let commands = send_json(api().get("http://v1.rest.api/command"), 200).await;
    assert!(commands.is_array(), "expected a list of commands but got {}", commands);
}
