//! The private list of contacts, on the admin API, without `--app-permissions`.
use std::time::Duration;
use reqwest::Method;
use serde_json::{json, Value};
use anttp::admin::contact::{ContactState, NewContact};
use crate::admin::{admin, token};
use crate::common::{configure, run_server, send, send_json, start_embedded_server, start_server, str_field, Api, ServerOptions};
use crate::identity::{create_identity, identity_of_its_own, identity_rotating_to_app_key};

fn options(name: &'static str) -> ServerOptions {
    ServerOptions { name, extra_args: vec![] }
}

fn new(address: &str) -> Value {
    json!({ "address": address, "nickname": "alice", "state": "known", "notes": "met in person" })
}

#[tokio::test]
async fn contact_is_added_changed_and_removed() {
    let server = start_server(options("contacts-changes"));
    let api = Api::new(&server, "disk");
    let created = create_identity(&api).await;
    let identity = str_field(&created, "document");
    let one = format!("/contacts?identity={}", identity);

    assert_eq!(send_json(admin(&server, Method::GET, "/contacts"), 200).await["contacts"], json!([]));
    let added = send_json(admin(&server, Method::POST, "/contacts").json(&new(identity)), 201).await;
    for (field, expected) in [("identity", identity), ("nickname", "alice"), ("state", "known"), ("notes", "met in person"),
        ("head", identity), ("public_key", str_field(&created, "public_key"))] {
        assert_eq!(str_field(&added, field), expected);
    }
    assert_eq!(added["claims"]["nickname"], "nick", "what it claims is kept apart from the user's name for it");
    send_json(admin(&server, Method::POST, "/contacts").json(&new(identity)), 409).await;
    assert_eq!(send_json(admin(&server, Method::GET, &one), 200).await, added);

    let blocked = send_json(admin(&server, Method::PUT, "/contacts").json(&json!({ "identity": identity, "state": "blocked" })), 200).await;
    assert_eq!((str_field(&blocked, "state"), str_field(&blocked, "nickname")), ("blocked", "alice"));
    assert_eq!(send_json(admin(&server, Method::GET, "/contacts"), 200).await["contacts"], json!([blocked]));

    assert_eq!(send_json(admin(&server, Method::DELETE, &one), 200).await, blocked);
    for method in [Method::GET, Method::DELETE] {
        send_json(admin(&server, method, &one), 404).await;
    }
}

#[tokio::test]
async fn invalid_and_untrusted_requests_change_nothing() {
    let server = start_server(options("contacts-refused"));
    let api = Api::new(&server, "disk");
    let (identity, _) = identity_of_its_own(&api).await;
    let chunk = str_field(&send_json(api.post("http://v1.rest.api/binary/chunks").body("not an identity"), 201).await, "address").to_string();
    let post = |body: Value| admin(&server, Method::POST, "/contacts").json(&body);
    for (request, status) in [
        (post(new(&chunk)), 400),
        (post(new("alice")), 400),
        (post(json!({ "address": identity, "state": "known" })), 400),
        (post(json!({ "address": identity, "nickname": "alice", "state": "friend" })), 400),
        (post(json!({ "address": identity, "nickname": "alice", "state": "known", "note": "" })), 400),
        (admin(&server, Method::GET, "/contacts?after=1&identity=1"), 400),
        (admin(&server, Method::DELETE, "/contacts"), 400),
        (post(new(&identity)).header("origin", "http://my-app"), 403),
        (reqwest::Client::builder().no_proxy().build().unwrap().get(format!("http://{}/contacts", server.admin_address)), 401),
        // the rest of the admin API says why it is off
        (admin(&server, Method::GET, "/apps"), 404),
    ] {
        assert!(!str_field(&send_json(request, status).await, "error").is_empty());
    }
    assert_eq!(send_json(admin(&server, Method::GET, "/contacts"), 200).await["contacts"], json!([]));

    // neither the list nor what is in it can be reached by apps
    send_json(post(new(&identity)), 201).await;
    for url in ["http://v1.rest.api/contacts", "http://v1.rest.api/contacts/refresh", "http://localhost/contacts", &format!("http://{}/contacts", server.admin_address)] {
        let response = send(api.get(url).bearer_auth(token(&server)), 404).await;
        assert!(!response.text().await.unwrap().contains("alice"));
    }
    let public = send(api.get(&format!("http://v1.rest.api/identities/{}", identity)), 200).await.text().await.unwrap();
    assert!(!public.contains("alice") && !public.contains("met in person"), "{}", public);
}

#[tokio::test]
async fn watching_returns_once_a_contact_changes() {
    let server = start_server(options("contacts-watch"));
    let (identity, _) = identity_of_its_own(&Api::new(&server, "disk")).await;
    let revision = send_json(admin(&server, Method::GET, "/contacts"), 200).await["revision"].as_u64().unwrap();
    let watching = tokio::spawn(send_json(admin(&server, Method::GET, &format!("/contacts?after={}", revision)), 200));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!watching.is_finished());
    send_json(admin(&server, Method::POST, "/contacts").json(&new(&identity)), 201).await;
    let changed = tokio::time::timeout(Duration::from_secs(5), watching).await.unwrap().unwrap();
    assert_eq!(str_field(&changed["contacts"][0], "identity"), identity);
    assert_ne!(changed["revision"], revision);
}

#[tokio::test]
async fn contacts_are_managed_from_the_command_line() {
    let server = start_server(options("contacts-cli"));
    let api = Api::new(&server, "disk");
    let created = create_identity(&api).await;
    let known = str_field(&created, "document");
    let (stranger, _) = identity_of_its_own(&api).await;
    let content = json!({ "type": "\u{1b}[2Jfake", "public_key": "", "next_key_digest": "", "previous": null, "compromised": [], "claims": {} }).to_string();
    let document = json!({ "content": content, "signature": "" }).to_string();
    let malicious = send_json(api.post("http://v1.rest.api/binary/chunks").body(document), 201).await;
    let run = |args: &[&str]| {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_anttp")).arg("contacts").args(args)
            .args(["--admin-port", &server.admin_address.port().to_string(), "--admin-token-file", &server.admin_token_file.to_string_lossy()])
            .output().unwrap();
        let text = if output.status.success() { &output.stdout } else { &output.stderr };
        (output.status.success(), String::from_utf8_lossy(text).trim().to_string())
    };
    let ok = |text: String| (true, text);

    assert_eq!(run(&["list"]), ok("You have no contacts".to_string()));
    assert_eq!(run(&["add", known, "alice", "--notes", "met"]), ok(format!("{} known as alice", known)));
    assert_eq!(run(&["block", &stranger]), ok(format!("{} blocked", stranger)), "one that isn't a contact yet");
    assert_eq!(run(&["block", known]), ok(format!("{} blocked as alice", known)));
    assert_eq!(run(&["update", known, "--state", "known", "--nickname", "al"]), ok(format!("{} known as al", known)));
    let (_, shown) = run(&["get", known]);
    assert!(shown.contains("notes: met") && shown.contains("claims nickname: nick"), "{}", shown);
    assert_eq!(run(&["list"]).1.lines().count(), 2);
    assert_eq!(run(&["remove", known]), ok(format!("{} removed", known)));
    let (is_ok, error) = run(&["get", known]);
    assert!(!is_ok && error.contains("is not a contact"), "{}", error);

    // an error that quotes a stranger's document can't control the terminal
    for args in [vec!["add", str_field(&malicious, "address"), "mallory"], vec!["block", str_field(&malicious, "address")]] {
        let (is_ok, error) = run(&args);
        assert!(!is_ok && error.contains("[2Jfake") && !error.contains('\u{1b}'), "{:?}", error);
    }
}

#[tokio::test]
async fn contact_is_blocked_by_the_address_of_a_later_document() {
    let server = start_server(options("contacts-block-later"));
    let api = Api::new(&server, "disk");
    let (identity, _) = identity_rotating_to_app_key(&api).await;
    let rotated = send_json(api.put(&format!("http://v1.rest.api/identities/{}", identity)).json(&json!({ "next_seed": "the next seed of the later document test" })), 200).await;
    let later = str_field(&rotated, "document");
    assert_ne!(later, identity);
    send_json(admin(&server, Method::POST, "/contacts").json(&new(&identity)), 201).await;
    let refused = send_json(admin(&server, Method::POST, "/contacts").json(&new(later)), 409).await;
    assert_eq!(str_field(&refused, "identity"), identity);

    let output = std::process::Command::new(env!("CARGO_BIN_EXE_anttp")).args(["contacts", "block", later])
        .args(["--admin-port", &server.admin_address.port().to_string(), "--admin-token-file", &server.admin_token_file.to_string_lossy()])
        .output().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let contact = send_json(admin(&server, Method::GET, &format!("/contacts?identity={}", identity)), 200).await;
    assert_eq!((str_field(&contact, "state"), str_field(&contact, "nickname")), ("blocked", "alice"));
}

#[tokio::test]
async fn embedded_server_has_contacts_without_app_permissions() {
    let (server, services) = start_embedded_server(options("contacts-embedded"));
    assert!(services.permission_service.is_none());
    assert!(tokio::net::TcpStream::connect(server.admin_address).await.is_err(), "the admin port is open");
    let (address, _) = identity_of_its_own(&Api::new(&server, "disk")).await;
    let new = NewContact { address: address.clone(), nickname: Some("alice".to_string()), state: ContactState::Known, notes: None };
    assert_eq!(services.contact_service.add(new).await.unwrap().identity, address);
    assert_eq!(services.contact_service.list().contacts.len(), 1);
}

#[tokio::test]
async fn anttp_only_runs_without_the_admin_api_if_no_app_needs_it() {
    let running = start_server(options("contacts-port-taken"));
    let api = Api::new(&running, "disk");
    let (address, _) = identity_of_its_own(&api).await;
    // whether it stops, after the time it would take to
    let run = |name, extra_args| {
        let (mut config, server) = configure(ServerOptions { name, extra_args });
        config.admin_port = running.admin_address.port();
        let stopped = std::thread::spawn(move || actix_web::rt::System::new().block_on(run_server(config)));
        (server, stopped)
    };

    let permissions_file = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("anttp-contacts-port-taken-permissions.json");
    let (_, stopped) = run("contacts-port-needed", vec!["--app-permissions".into(), "--permissions-file".into(), permissions_file.to_string_lossy().into_owned()]);
    let error = tokio::time::timeout(Duration::from_secs(20), tokio::task::spawn_blocking(|| stopped.join().unwrap())).await.unwrap().unwrap().unwrap_err();
    assert!(error.to_string().contains("cannot listen on"), "{}", error);

    let (server, stopped) = run("contacts-port-not-needed", vec![]);
    let api = Api::new(&server, "disk");
    let mut is_answered = false;
    for _ in 0..200 {
        is_answered = api.get("http://v1.rest.api/api-docs/openapi.json").send().await.is_ok_and(|response| response.status() == 200);
        if is_answered || stopped.is_finished() { break; }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(is_answered && !stopped.is_finished());
    assert!(!server.admin_token_file.exists());
    // the one that has the port is not affected
    send_json(admin(&running, Method::POST, "/contacts").json(&new(&address)), 201).await;
}
