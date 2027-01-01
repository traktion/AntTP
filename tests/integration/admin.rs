//! The private admin API, and its command line.
use reqwest::{Client, Method, RequestBuilder};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use anttp::admin::permission::AppUpdate;
use anttp::admin::permission::AppState;
use crate::common::{send, send_json, start_embedded_server, start_server, str_field, unique_name, Api, ServerOptions, TestServer};
use crate::pnr::{create_chunk, record};

fn options(name: &'static str) -> ServerOptions {
    let file = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("anttp-{}-permissions.json", name));
    let _ = std::fs::remove_file(&file);
    ServerOptions { name, extra_args: vec!["--app-permissions".into(), "--permissions-file".into(), file.to_string_lossy().into_owned()] }
}

pub fn token(server: &TestServer) -> String {
    std::fs::read_to_string(&server.admin_token_file).unwrap()
}

/// A request to the admin port, with its token.
pub fn admin(server: &TestServer, method: Method, path: &str) -> RequestBuilder {
    Client::builder().no_proxy().build().unwrap()
        .request(method, format!("http://{}{}", server.admin_address, path)).bearer_auth(token(server))
}

async fn put(server: &TestServer, update: Value, expected_status: u16) -> Value {
    send_json(admin(server, Method::PUT, "/apps").json(&update), expected_status).await
}

/// Writes as an app does.
async fn write(api: &Api, origin: &str, expected_status: u16) {
    send(api.post("http://v1.rest.api/binary/chunks").header("origin", origin).body("written by an app"), expected_status).await;
}

#[tokio::test]
async fn app_is_allowed_blocked_and_removed_without_a_restart() {
    let server = start_server(options("admin-apps"));
    let api = Api::new(&server, "disk");
    let name = unique_name("app");
    let (origin, shown) = (format!("http://{}", name), format!("anttp://{}", name));
    let app = format!("/apps?origin={}", origin);
    let undecided = json!({ "origin": shown, "write": "undecided" });

    write(&api, &origin, 403).await;
    assert_eq!(send_json(admin(&server, Method::GET, "/apps"), 200).await, json!({ "apps": [] }));
    assert_eq!(send_json(admin(&server, Method::GET, &app), 200).await, undecided);
    // its name leads nowhere yet
    let error = put(&server, json!({ "origin": origin, "write": "allowed" }), 404).await;
    assert!(str_field(&error, "error").contains(&shown), "{}", error);

    put(&server, json!({ "origin": "none", "write": "allowed" }), 200).await;
    let content = create_chunk(&api, "an app").await;
    send_json(api.post("http://v1.rest.api/pnr/mutable").json(&json!({ "name": name, "records": { "": record(&content) } })), 201).await;
    send_json(admin(&server, Method::DELETE, "/apps?origin=none"), 200).await;

    let allowed = json!({ "origin": shown, "write": "allowed", "content": content });
    assert_eq!(put(&server, json!({ "origin": origin, "write": "allowed" }), 200).await, allowed);
    assert_eq!(send_json(admin(&server, Method::GET, "/apps"), 200).await, json!({ "apps": [allowed] }));
    // what is served is what was allowed
    send(api.get(&format!("{}/", origin)), 200).await;
    write(&api, &origin, 201).await;

    assert_eq!(put(&server, json!({ "origin": shown, "write": "blocked" }), 200).await["write"], "blocked");
    write(&api, &origin, 403).await;
    assert_eq!(send_json(admin(&server, Method::DELETE, &app), 200).await, undecided);
    write(&api, &origin, 403).await;

    put(&server, json!({ "origin": origin, "write": "allowed", "expires_in": 2 }), 200).await;
    write(&api, &origin, 201).await;
    tokio::time::sleep(std::time::Duration::from_millis(2100)).await;
    write(&api, &origin, 403).await;
    assert_eq!(send_json(admin(&server, Method::GET, &app), 200).await, undecided);
}

#[tokio::test]
async fn requests_that_may_not_be_the_users_are_refused_and_change_nothing() {
    let server = start_server(options("admin-refused"));
    assert!(server.admin_address.ip().is_loopback());
    let update = json!({ "origin": "none", "write": "allowed" });
    let untrusted = |method: Method| Client::builder().no_proxy().build().unwrap()
        .request(method, format!("http://{}/apps", server.admin_address)).json(&update);

    for (request, status) in [
        (untrusted(Method::PUT), 401),
        (untrusted(Method::PUT).bearer_auth("0".repeat(64)), 401),
        (untrusted(Method::GET), 401),
        (untrusted(Method::PUT).bearer_auth(token(&server)).header("origin", "http://my-app"), 403),
        (untrusted(Method::PUT).bearer_auth(token(&server)).header("host", "my-app"), 403),
        (untrusted(Method::OPTIONS).header("origin", "http://my-app").header("access-control-request-method", "PUT"), 403),
        // accepted, but invalid
        (admin(&server, Method::PUT, "/apps").json(&json!({ "origin": "none", "write": "allowed", "expire_in": 60 })), 400),
        (admin(&server, Method::PUT, "/apps").json(&json!({ "origin": "http://localhost:4200", "write": "allowed" })), 400),
        (admin(&server, Method::GET, "/apps?orign=none"), 400),
        (admin(&server, Method::DELETE, "/apps"), 400),
        (admin(&server, Method::GET, "/other"), 404),
    ] {
        let response = send(request, status).await;
        assert!(!response.headers().keys().any(|name| name.as_str().starts_with("access-control-")));
        assert!(!str_field(&response.json().await.unwrap(), "error").is_empty());
    }
    assert_eq!(send_json(admin(&server, Method::GET, "/apps"), 200).await, json!({ "apps": [] }));

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&server.admin_token_file).unwrap().permissions().mode() & 0o777, 0o600);
    }
}

#[tokio::test]
async fn admin_api_cannot_be_reached_through_the_proxy() {
    let server = start_server(options("admin-proxy"));
    let api = Api::new(&server, "disk");
    let admin_url = format!("http://{}/apps", server.admin_address);
    for url in [admin_url.as_str(), "http://localhost/apps", "http://v1.rest.api/apps", "http://admin.anttp/apps"] {
        send(api.get(url).bearer_auth(token(&server)), 404).await;
    }

    // a tunnel to the admin port only leads to AntTP's HTTPS listener, which doesn't understand this
    let mut connection = TcpStream::connect(server.base_url.strip_prefix("http://").unwrap()).await.unwrap();
    connection.write_all(format!("CONNECT {0} HTTP/1.1\r\nhost: {0}\r\n\r\n", server.admin_address).as_bytes()).await.unwrap();
    let mut response = vec![0; 1024];
    let length = connection.read(&mut response).await.unwrap();
    assert!(response[..length].starts_with(b"HTTP/1.1 200"));
    let request = format!("GET /apps HTTP/1.1\r\nhost: {}\r\nauthorization: Bearer {}\r\nconnection: close\r\n\r\n", server.admin_address, token(&server));
    connection.write_all(request.as_bytes()).await.unwrap();
    let mut answer = vec![];
    let _ = tokio::time::timeout(std::time::Duration::from_secs(3), connection.read_to_end(&mut answer)).await;
    let answer = String::from_utf8_lossy(&answer);
    assert!(!answer.contains("HTTP/1.1") && !answer.contains("apps"), "{}", answer);
}

#[tokio::test]
async fn apps_are_managed_from_the_command_line() {
    let server = start_server(options("admin-cli"));
    let api = Api::new(&server, "disk");
    let run = |args: &[&str]| {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_anttp")).arg("apps").args(args)
            .args(["--admin-port", &server.admin_address.port().to_string(), "--admin-token-file", &server.admin_token_file.to_string_lossy()])
            // the token must not be sent to a proxy
            .env("http_proxy", "http://127.0.0.1:1").output().unwrap();
        let text = if output.status.success() { &output.stdout } else { &output.stderr };
        (output.status.success(), String::from_utf8_lossy(text).trim().to_string())
    };
    let ok = |text: &str| (true, text.to_string());

    assert_eq!(run(&["list"]), ok("No apps are allowed or blocked"));
    write(&api, "http://localhost:4200", 403).await;
    // the command that a refusal gives has to work
    for (origin, expected) in [(Some("http://localhost:4300"), "anttp://localhost:4300 allowed, for 3600 seconds"), (None, "none allowed")] {
        let mut request = api.post("http://v1.rest.api/binary/chunks").body("refused");
        if let Some(origin) = origin {
            request = request.header("origin", origin);
        }
        let refusal = send_json(request, 403).await;
        let command = str_field(&refusal, "error").split_once("anttp apps ").unwrap().1;
        assert_eq!(run(&command.split(' ').collect::<Vec<_>>()), ok(expected));
        run(&["remove", origin.unwrap_or("none")]);
    }
    let (_, allowed) = run(&["allow", "http://localhost:4200", "--expires-in", "900"]);
    assert_eq!(allowed, "anttp://localhost:4200 allowed, for 900 seconds");
    write(&api, "http://localhost:4200", 201).await;
    assert_eq!(run(&["allow", "none"]), ok("none allowed"));
    assert_eq!(run(&["block", "anttp://my-app"]), ok("anttp://my-app blocked"));
    let (_, list) = run(&["list"]);
    assert_eq!(list.lines().count(), 3, "{}", list);
    assert_eq!(run(&["remove", "none"]), ok("none undecided"));

    let (is_ok, error) = run(&["allow", "http://localhost:4300"]);
    assert!(!is_ok && error.contains("--expires-in"), "{}", error);
    let (is_ok, error) = run(&["allow", "my-app"]);
    assert!(!is_ok && error.contains("is not the origin of an app"), "{}", error);
}

#[tokio::test]
async fn embedded_server_has_the_same_calls_as_functions() {
    let (server, services) = start_embedded_server(options("admin-embedded"));
    let api = Api::new(&server, "disk");
    assert!(TcpStream::connect(server.admin_address).await.is_err(), "the admin port is open");
    assert!(!server.admin_token_file.exists());

    let permission_service = services.permission_service.clone().unwrap();
    let origin = "http://localhost:4200";
    write(&api, origin, 403).await;
    permission_service.update(&AppUpdate { origin: origin.to_string(), write: AppState::Allowed, expires_in: Some(60) }).await.unwrap();
    write(&api, origin, 201).await;
    permission_service.remove(origin).unwrap();
    write(&api, origin, 403).await;

    // an AntTP that can't have the port leaves the token of the one that has it
    let running = start_server(options("admin-running"));
    let before = token(&running);
    let result = anttp::admin::start(running.admin_address.port(), &running.admin_token_file.to_string_lossy(), services);
    assert!(result.err().unwrap().to_string().contains("cannot listen on"));
    assert_eq!(token(&running), before);
}
