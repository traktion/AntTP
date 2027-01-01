//! AntTP inside another app, which opens the listeners itself.
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::Duration;
use anttp::Listeners;
use crate::common::{configure, send_json, start_embedded, Api, ServerOptions};

/// The first byte of a TLS alert, which is how a TLS listener refuses what isn't TLS.
const TLS_ALERT: u8 = 21;

fn connect(address: &str) -> TcpStream {
    let connection = TcpStream::connect(address).unwrap();
    connection.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    connection
}

#[tokio::test]
async fn embedded_server_uses_the_listeners_it_is_given() {
    let open = || TcpListener::bind("127.0.0.1:0").unwrap();
    let listeners = Listeners { http: open(), https: open() };
    let (http, https) = (listeners.http.local_addr().unwrap().to_string(), listeners.https.local_addr().unwrap().to_string());

    // a client that doesn't wait for AntTP to be ready
    let mut early = connect(&http);
    early.write_all(b"GET http://v1.rest.api/commands HTTP/1.1\r\nhost: v1.rest.api\r\nconnection: close\r\n\r\n").unwrap();

    let (config, server) = configure(ServerOptions { name: "embedded-listeners", extra_args: vec![] });
    let configured = [config.listen_address, config.https_listen_address];
    let (server, _) = start_embedded((config, server), Some(listeners));
    let mut answer = String::new();
    early.read_to_string(&mut answer).unwrap();
    assert!(answer.starts_with("HTTP/1.1 200"), "{}", answer);

    assert_eq!(server.base_url, format!("http://{}", http));
    send_json(Api::new(&server, "disk").get("http://v1.rest.api/commands"), 200).await;
    for address in configured {
        assert!(TcpListener::bind(address).is_ok(), "AntTP opened [{}], which is only in the config", address);
    }

    // directly, and through a tunnel, which only leads to the HTTPS listener
    let direct = connect(&https);
    let mut tunnel = connect(&http);
    tunnel.write_all(b"CONNECT v1.rest.api:443 HTTP/1.1\r\nhost: v1.rest.api:443\r\n\r\n").unwrap();
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        let mut byte = [0];
        tunnel.read_exact(&mut byte).unwrap();
        head.extend(byte);
    }
    assert!(head.starts_with(b"HTTP/1.1 200"), "{}", String::from_utf8_lossy(&head));
    for mut connection in [direct, tunnel] {
        connection.write_all(b"this is not TLS\r\n\r\n").unwrap();
        let mut answer = [0];
        connection.read_exact(&mut answer).unwrap();
        assert_eq!(answer, [TLS_ALERT]);
    }
}
