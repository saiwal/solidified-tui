//! The live socket against a mock hub (wiremock) and a mock sidecar (a local
//! websocket server speaking hubzilla-spa's `live-protocol.md`).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use solidified_api::{Client, Cookies, Hub, SessionAuth, http_client};
use solidified_sync::live::{LiveCmd, LiveEvent, run};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use wiremock::matchers::{body_partial_json, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

async fn hub() -> (MockServer, Arc<Client<SessionAuth>>) {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/spa/csrf"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": {"token": "c"}})))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/spa/pconfig"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": {"hash": "me"}})))
        .mount(&server)
        .await;
    let hub = Hub::parse(&server.uri()).unwrap();
    let http = http_client().unwrap();
    let auth = SessionAuth::new(
        http.clone(),
        hub.clone(),
        Cookies::parse("PHPSESSID=s"),
        None,
    );
    (server, Arc::new(Client::new(http, hub, auth)))
}

async fn token(server: &MockServer, topic: &str, data: Value) {
    Mock::given(method("POST"))
        .and(path("/spa/live/token"))
        .and(body_partial_json(json!({"topics": [topic]})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": data})))
        .mount(server)
        .await;
}

async fn next(rx: &mut mpsc::UnboundedReceiver<LiveEvent>) -> LiveEvent {
    timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("event in time")
        .unwrap()
}

fn frame(v: Value) -> Message {
    Message::text(v.to_string())
}

// The handshake callback's error type is tungstenite's, not ours.
#[allow(clippy::result_large_err)]
#[tokio::test]
async fn socket_reports_events_joins_rooms_and_signals() {
    let (server, client) = hub().await;
    let sidecar = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/live", sidecar.local_addr().unwrap());
    token(
        &server,
        "user:me",
        json!({"url": url, "v": 1, "token": "t1", "topics": ["user:me"]}),
    )
    .await;
    token(
        &server,
        "room:7",
        json!({"url": url, "v": 1, "token": "t2", "topics": ["room:7"]}),
    )
    .await;

    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
    let open = Arc::new(AtomicBool::new(false));
    let task = tokio::spawn(run(
        client,
        cmd_rx,
        move |e| drop(ev_tx.send(e)),
        open.clone(),
    ));

    let (tcp, _) = sidecar.accept().await.unwrap();
    let mut asked = String::new();
    let mut ws = tokio_tungstenite::accept_hdr_async(
        tcp,
        |req: &tokio_tungstenite::tungstenite::handshake::server::Request, resp| {
            asked = req.uri().to_string();
            Ok(resp)
        },
    )
    .await
    .unwrap();
    assert_eq!(asked, "/live?token=t1");
    assert_eq!(next(&mut ev_rx).await, LiveEvent::Open(true));
    assert_eq!(next(&mut ev_rx).await, LiveEvent::Joined(None));
    assert!(open.load(Ordering::Relaxed));

    ws.send(frame(
        json!({"v":1,"type":"hello","id":"h","topics":["user:me"]}),
    ))
    .await
    .unwrap();
    let dm = json!({"v":1,"type":"dm","id":"d1","topic":"user:me","data":{"mid":"m"}});
    ws.send(frame(dm.clone())).await.unwrap();
    ws.send(frame(dm)).await.unwrap(); // at least once: the repeat is dropped
    assert_eq!(
        next(&mut ev_rx).await,
        LiveEvent::Changed {
            topic: "user:me".into(),
            kind: "dm".into(),
            data: json!({"mid":"m"})
        }
    );

    // Open a room: a fresh token for it, sent as `sub` on the same socket.
    cmd_tx.send(LiveCmd::Room(Some(7))).unwrap();
    let sub: Value =
        serde_json::from_str(ws.next().await.unwrap().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(sub, json!({"type": "sub", "token": "t2"}));
    assert_eq!(next(&mut ev_rx).await, LiveEvent::Joined(Some(7)));

    cmd_tx.send(LiveCmd::Typing(true)).unwrap();
    let sig: Value =
        serde_json::from_str(ws.next().await.unwrap().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(
        sig,
        json!({"type": "signal", "topic": "room:7", "data": {"typing": true}})
    );

    ws.send(frame(json!({"v":1,"type":"signal","id":"s1","topic":"room:7","from":"bob","data":{"typing":true}})))
        .await
        .unwrap();
    assert_eq!(
        next(&mut ev_rx).await,
        LiveEvent::Typing {
            room: 7,
            hashes: vec!["bob".into()]
        }
    );

    ws.close(None).await.unwrap();
    assert_eq!(next(&mut ev_rx).await, LiveEvent::Open(false));
    assert!(!open.load(Ordering::Relaxed));
    drop(cmd_tx);
    timeout(Duration::from_secs(5), task)
        .await
        .expect("ends with the daemon")
        .unwrap();
}

#[tokio::test]
async fn no_live_layer_means_no_socket() {
    for answer in [
        ResponseTemplate::new(200).set_body_json(json!({"data": null})),
        ResponseTemplate::new(404),
    ] {
        let (server, client) = hub().await;
        Mock::given(method("POST"))
            .and(path("/spa/live/token"))
            .respond_with(answer)
            .mount(&server)
            .await;
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
        let task = tokio::spawn(run(
            client,
            cmd_rx,
            move |e| drop(ev_tx.send(e)),
            Arc::new(AtomicBool::new(false)),
        ));
        // It asked once and now waits OFF_RETRY; nothing to report.
        assert!(
            timeout(Duration::from_millis(300), ev_rx.recv())
                .await
                .is_err()
        );
        let asked = server.received_requests().await.unwrap();
        assert_eq!(
            asked
                .iter()
                .filter(|r| r.url.path() == "/spa/live/token")
                .count(),
            1
        );
        drop(cmd_tx);
        timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap();
    }
}
