//! Which apps may write, with `--app-permissions`. The decisions are read from a file when AntTP starts.
use std::path::PathBuf;
use reqwest::Method;
use reqwest::multipart::{Form, Part};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use crate::api;
use crate::common::{send, send_json, start_server, str_field, unique_name, Api, ServerOptions, TestServer};
use crate::pnr::{create_chunk, record};

/// A server that keeps its decisions in a file, which allows clients without an origin (as the tests are),
/// unless `apps` says otherwise.
fn server_with_permissions(server_name: &'static str, mut apps: serde_json::Value) -> (TestServer, PathBuf) {
    if apps.get("(none)").is_none() {
        apps["(none)"] = json!({ "write": "allowed" });
    }
    let file = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("anttp-{}-permissions.json", server_name));
    std::fs::write(&file, json!({ "version": 1, "apps": apps }).to_string()).unwrap();
    let extra_args = vec!["--app-permissions".into(), "--permissions-file".into(), file.to_string_lossy().into_owned()];
    (start_server(ServerOptions { name: server_name, extra_args }), file)
}

async fn state(api: &Api, origin: &str) -> String {
    let response = send(api.get("http://v1.rest.api/permissions").header("origin", origin), 200).await;
    assert_eq!(response.headers()["access-control-allow-origin"], origin);
    assert_eq!(response.headers()["cache-control"], "no-store");
    str_field(&response.json().await.unwrap(), "state").to_string()
}

#[tokio::test]
async fn app_has_to_be_allowed_again_once_its_name_leads_elsewhere() {
    let name = unique_name("app");
    let origin = format!("http://{}", name);
    // the address is that of the content, so it is the same on both servers
    let first = create_chunk(&api(), "first version").await;
    let (server, file) = server_with_permissions("permissions-name", json!({ &name: { "write": "allowed", "content": first } }));
    let api = Api::new(&server, "disk");
    let write = || api.post("http://v1.rest.api/binary/chunks").header("origin", &origin).body("written by the app");
    let open_app = async |content: &str| {
        let response = send(api.get(&format!("{}/", origin)), 200).await;
        assert_eq!(response.text().await.unwrap(), content);
    };
    let lead_to = async |address: &str| {
        send_json(api.put(&format!("http://v1.rest.api/pnr/{}", name)).json(&json!({ "name": name, "records": { "": record(address) } })), 200).await;
    };

    assert_eq!(create_chunk(&api, "first version").await, first);
    send_json(api.post("http://v1.rest.api/pnr/mutable").json(&json!({ "name": name, "records": { "": record(&first) } })), 201).await;
    open_app("first version").await;
    assert_eq!(state(&api, &origin).await, "allowed");
    let response = send(write(), 201).await;
    assert_eq!(response.headers()["access-control-allow-origin"], origin.as_str());

    let second = create_chunk(&api, "second version").await;
    lead_to(&second).await;
    // only the version that was allowed has been opened
    send(write(), 201).await;
    open_app("second version").await;
    assert_eq!(state(&api, &origin).await, "undecided");
    send(write(), 403).await;

    // the second version may still be open
    lead_to(&first).await;
    open_app("first version").await;
    send(write(), 403).await;
    assert!(!std::fs::read_to_string(&file).unwrap().contains(&name));
}

#[tokio::test]
async fn refused_app_changes_nothing_and_sees_only_its_own_state() {
    let (server, file) = server_with_permissions("permissions-refused", json!({ "blocked": { "write": "blocked" } }));
    let api = Api::new(&server, "disk");
    let saved = std::fs::read_to_string(&file).unwrap();
    let content = "not stored";
    let address = create_chunk(&crate::api(), content).await;

    for (origin, expected) in [("http://other", "undecided"), ("anttp://blocked", "blocked"), ("null", "blocked")] {
        assert_eq!(state(&api, origin).await, expected);
        // multipart uploads and plain text are sent without a preflight
        let form = Form::new().part("files", Part::text("app").file_name("app.txt"));
        for request in [
            api.post("http://v1.rest.api/multipart/archives").multipart(form),
            api.post("http://v1.rest.api/binary/chunks").body(content),
            api.post("http://v1.rest.api/crypto/sign").json(&json!({ "data": { "00": null } })),
            api.request(Method::OPTIONS, "http://v1.rest.api/pointers").header("access-control-request-method", "POST"),
            api.get("http://v1.rest.api/commands"),
            api.get("http://v1.rest.api/commands/1"),
            api.get("http://v1.rest.api/queues"),
            // an app can't allow itself
            api.put("http://v1.rest.api/permissions").json(&json!({ "origin": origin, "state": "allowed" })),
        ] {
            let response = send(request.header("origin", origin), 403).await;
            assert!(!response.headers().contains_key("access-control-allow-origin"), "{}", origin);
        }
    }
    send(api.get(&format!("http://v1.rest.api/binary/chunks/{}", address)), 404).await;
    assert_eq!(std::fs::read_to_string(&file).unwrap(), saved);
}

/// The client gets the refusal even if it sends the whole upload before it reads the response, rather
/// than a dropped connection.
#[tokio::test]
async fn large_upload_is_refused_with_a_response() {
    let (server, _) = server_with_permissions("permissions-upload", json!({}));
    const SIZE: usize = 100 * 1024 * 1024;
    for framing in [format!("content-length: {}", SIZE), "transfer-encoding: chunked".to_string()] {
        let mut connection = TcpStream::connect(server.base_url.strip_prefix("http://").unwrap()).await.unwrap();
        let head = format!("POST http://v1.rest.api/multipart/archives HTTP/1.1\r\nhost: v1.rest.api\r\norigin: http://other\r\n\
            content-type: multipart/form-data; boundary=x\r\n{}\r\n\r\n", framing);
        connection.write_all(head.as_bytes()).await.unwrap();
        let is_chunked = framing.contains("chunked");
        let part = vec![b'x'; 1024 * 1024];
        for _ in 0..SIZE / part.len() {
            if is_chunked { connection.write_all(b"100000\r\n").await.unwrap(); }
            connection.write_all(&part).await.unwrap_or_else(|e| panic!("dropped during the upload, with [{}]: {}", framing, e));
            if is_chunked { connection.write_all(b"\r\n").await.unwrap(); }
        }
        if is_chunked { connection.write_all(b"0\r\n\r\n").await.unwrap(); }
        let mut response = vec![0; 12];
        connection.read_exact(&mut response).await.unwrap();
        assert_eq!(String::from_utf8_lossy(&response), "HTTP/1.1 403", "{}", framing);
    }
}

#[tokio::test]
async fn there_are_no_permissions_unless_they_are_turned_on() {
    send(api().get("http://v1.rest.api/permissions"), 404).await;
}

#[tokio::test]
async fn https_tunnel_to_the_api_can_be_opened_without_permission() {
    let (server, _) = server_with_permissions("permissions-tunnel", json!({ "(none)": { "write": "blocked" } }));
    let api = Api::new(&server, "disk");
    let body = send_json(api.post("http://v1.rest.api/binary/chunks").body("not stored"), 403).await;
    assert!(str_field(&body, "error").contains("anttp apps allow none"), "{}", body);

    let mut connection = TcpStream::connect(server.base_url.strip_prefix("http://").unwrap()).await.unwrap();
    connection.write_all(b"CONNECT v1.rest.api:443 HTTP/1.1\r\nhost: v1.rest.api:443\r\n\r\n").await.unwrap();
    let mut response = vec![0; 12];
    connection.read_exact(&mut response).await.unwrap();
    assert_eq!(String::from_utf8_lossy(&response), "HTTP/1.1 200");
}
