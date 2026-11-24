//! Notification transport and mark-seen flushing against a mock hub.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use serde_json::json;
use solidified_api::{Client, Cookies, Hub, SessionAuth, http_client};
use solidified_store::{Account, Action, Store};
use solidified_sync::{PollingTransport, Transport, flush_outbox, store_notifications};
use wiremock::matchers::{body_json, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn fixture() -> serde_json::Value {
    let p = format!(
        "{}/../../fixtures/api/notifications.json",
        env!("CARGO_MANIFEST_DIR")
    );
    serde_json::from_slice(&std::fs::read(p).unwrap()).unwrap()
}

async fn setup() -> (MockServer, Arc<Client<SessionAuth>>, Account) {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/spa/csrf"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": {"token": "c"}})))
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
    let acct = Account {
        hub: hub.to_string(),
        channel: "alice".into(),
    };
    (server, Arc::new(Client::new(http, hub, auth)), acct)
}

#[tokio::test]
async fn polling_returns_only_when_the_list_changes() {
    let (server, client, acct) = setup().await;
    let before = fixture();
    let mut after = before.clone();
    after["data"][0]["seen"] = json!(true); // read in the browser meanwhile
    Mock::given(method("GET"))
        .and(path("/spa/notifications"))
        .respond_with(ResponseTemplate::new(200).set_body_json(&before))
        .up_to_n_times(3)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/spa/notifications"))
        .respond_with(ResponseTemplate::new(200).set_body_json(&after))
        .with_priority(10)
        .mount(&server)
        .await;

    let mut t = PollingTransport::new(client, Arc::new(AtomicBool::new(true)))
        .with_intervals(Duration::from_millis(20), Duration::from_millis(20));
    let first = t.next().await.unwrap();
    assert_eq!(first.iter().filter(|n| !n.seen).count(), 2);
    // Two identical polls are swallowed; the next call returns only after the change.
    let second = t.next().await.unwrap();
    assert_eq!(second.iter().filter(|n| !n.seen).count(), 1);
    assert_eq!(
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.url.path() == "/spa/notifications")
            .count(),
        4
    );

    let mut store = Store::open_in_memory().unwrap();
    store_notifications(&mut store, &acct, &second).unwrap();
    assert_eq!(store.unseen_count(&acct).unwrap(), 1);
}

#[tokio::test]
async fn mark_seen_kinds_flush_and_tolerate_missing_rows() {
    let (server, client, acct) = setup().await;
    Mock::given(method("GET"))
        .and(path("/spa/notify/358"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": {"link": "x"}})))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/spa/notify/999"))
        .respond_with(
            ResponseTemplate::new(404)
                .set_body_json(json!({"error": {"status": 404, "message": "Not found"}})),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/spa/notifications/markread"))
        .and(body_json(json!({"keys": ["notify"]})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": {"ok": true}})))
        .expect(1)
        .mount(&server)
        .await;

    let mut store = Store::open_in_memory().unwrap();
    store
        .enqueue(&acct, &Action::NotifySeen { notify_id: 358 })
        .unwrap();
    store
        .enqueue(&acct, &Action::NotifySeen { notify_id: 999 })
        .unwrap();
    store.enqueue(&acct, &Action::NotifyAllSeen).unwrap();
    let r = flush_outbox(&client, &mut store, &acct, 0).await.unwrap();
    assert_eq!((r.sent, r.failed), (3, 0));
    assert!(store.outbox_open(&acct).unwrap().is_empty());
}

#[tokio::test]
async fn connect_and_approve_flush_and_flag_a_refresh() {
    let (server, client, acct) = setup().await;
    Mock::given(method("POST"))
        .and(path("/spa/connections/connect"))
        .and(body_json(json!({"url": "friend@hub.example"})))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"data": {"abook_id": 7, "xchan": "x"}})),
        )
        .expect(1)
        .mount(&server)
        .await;
    // Approved meanwhile (e.g. in the browser): the hub says 409, which is done.
    Mock::given(method("POST"))
        .and(path("/spa/connections/9/approve"))
        .respond_with(ResponseTemplate::new(409).set_body_json(
            json!({"error": {"status": 409, "message": "Connection is not pending"}}),
        ))
        .expect(1)
        .mount(&server)
        .await;
    let mut store = Store::open_in_memory().unwrap();
    store
        .enqueue(
            &acct,
            &Action::Connect {
                address: " friend@hub.example ".into(),
            },
        )
        .unwrap();
    store.enqueue(&acct, &Action::Approve { id: 9 }).unwrap();
    let r = flush_outbox(&client, &mut store, &acct, 0).await.unwrap();
    assert_eq!((r.sent, r.failed), (2, 0));
    assert!(r.connections_changed);
}

fn chat_fixture(name: &str) -> serde_json::Value {
    let p = format!("{}/../../fixtures/api/{name}", env!("CARGO_MANIFEST_DIR"));
    serde_json::from_slice(&std::fs::read(p).unwrap()).unwrap()
}

#[tokio::test]
async fn chat_pull_and_a_lost_send_is_not_resent() {
    let (server, client, acct) = setup().await;
    Mock::given(method("GET"))
        .and(path("/spa/chat/alice"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_fixture("chat-rooms.json")))
        .mount(&server)
        .await;
    // The captured page holds our "Hello from [b]spike[/b]".
    Mock::given(method("POST"))
        .and(path("/spa/chat/alice/75/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_fixture("chat-messages.json")))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/spa/chat/alice/75/send"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_fixture("chat-send.json")))
        .expect(1) // only the second message; the first had landed
        .mount(&server)
        .await;
    let mut store = Store::open_in_memory().unwrap();
    assert_eq!(
        solidified_sync::pull_chat_rooms(&client, &mut store, &acct)
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        solidified_sync::pull_chat(&client, &mut store, &acct, 75)
            .await
            .unwrap(),
        2
    );
    assert_eq!(
        solidified_sync::pull_chat(&client, &mut store, &acct, 75)
            .await
            .unwrap(),
        0
    );
    let (present, me) = store.chat_presence(&acct, 75).unwrap();
    assert_eq!(present, "Utsukta Spike, Utsukta Friend");
    assert!(!me.is_empty());

    let lost = store
        .enqueue(
            &acct,
            &Action::Chat {
                room: 75,
                body: "Hello from [b]spike[/b]".into(),
            },
        )
        .unwrap();
    store.set_unknown(lost, 0, "timeout").unwrap();
    store
        .enqueue(
            &acct,
            &Action::Chat {
                room: 75,
                body: "a new one".into(),
            },
        )
        .unwrap();
    let r = flush_outbox(&client, &mut store, &acct, 1).await.unwrap();
    assert_eq!((r.sent, r.failed), (2, 0));
    assert!(r.chat_sent);
}
