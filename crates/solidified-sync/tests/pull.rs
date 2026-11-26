use serde_json::{Value, json};
use solidified_api::{Client, Cookies, Hub, SessionAuth, http_client};
use solidified_store::{Account, Store};
use solidified_sync::{pull_channel, pull_direct, pull_network};
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn item(uuid: &str, commented: &str) -> Value {
    json!({
        "uuid": uuid, "mid": format!("m-{uuid}"), "parent_mid": format!("m-{uuid}"),
        "thr_parent": format!("m-{uuid}"), "created": "2026-01-01 00:00:00",
        "edited": "2026-01-01 00:00:00", "commented": commented, "body": "[b]hi[/b]",
        "author": {"name": "Alice", "address": "alice@hub"}, "flags": ["thread_parent"]
    })
}

/// Pages of 2 roots each; `has_more` follows the server rule `root_count >= limit`.
async fn serve(server: &MockServer, pages: &[Vec<Value>]) {
    server.reset().await;
    for (i, items) in pages.iter().enumerate() {
        let start = (i * 2).to_string();
        let n = items.len();
        Mock::given(method("GET"))
            .and(path("/spa/network"))
            .and(query_param("order", "commented"))
            .and(query_param("start", start.as_str()))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": items,
                "meta": {"offset": i * 2, "limit": 2, "count": n, "root_count": n, "has_more": n >= 2}
            })))
            .mount(server)
            .await;
    }
}

fn setup(server: &MockServer) -> (Client<SessionAuth>, Account) {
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
    (Client::new(http, hub, auth), acct)
}

#[tokio::test]
async fn pull_stops_at_unchanged_page_and_page_cap() {
    let server = MockServer::start().await;
    let (client, acct) = setup(&server);
    let mut store = Store::open_in_memory().unwrap();
    let p = |a: &str, b: &str, t: &str| vec![item(a, t), item(b, t)];

    // First sync: 4 full pages exist, only MAX_PAGES (3) are read.
    let t0 = "2026-01-01 00:00:00";
    serve(
        &server,
        &[
            p("a", "b", t0),
            p("c", "d", t0),
            p("e", "f", t0),
            p("g", "h", t0),
        ],
    )
    .await;
    let r = pull_network(&client, &mut store, &acct).await.unwrap();
    assert_eq!((r.pages, r.fetched, r.changed), (3, 6, 6));

    // Nothing changed: one page, then stop.
    let r = pull_network(&client, &mut store, &acct).await.unwrap();
    assert_eq!((r.pages, r.changed), (1, 0));

    // New activity on "e" brings it to the top; page 2 is unchanged → stop after 2.
    let t1 = "2026-01-02 00:00:00";
    serve(
        &server,
        &[
            vec![item("e", t1), item("a", t0)],
            p("b", "c", t0),
            p("d", "f", t0),
        ],
    )
    .await;
    let r = pull_network(&client, &mut store, &acct).await.unwrap();
    assert_eq!((r.pages, r.changed), (2, 1));

    let rows = store.stream(&acct, "network", 10, 0).unwrap();
    assert_eq!(rows[0].uuid, "e");
    assert_eq!(rows.len(), 6);
    assert_eq!(rows[0].body, "[b]hi[/b]");
    assert_eq!(rows[0].flags, r#"["thread_parent"]"#);
}

#[tokio::test]
async fn short_page_ends_the_pull() {
    let server = MockServer::start().await;
    let (client, acct) = setup(&server);
    let mut store = Store::open_in_memory().unwrap();
    serve(&server, &[vec![item("a", "2026-01-01 00:00:00")]]).await;
    let r = pull_network(&client, &mut store, &acct).await.unwrap();
    assert_eq!((r.pages, r.fetched, r.changed), (1, 1, 1));
}

#[tokio::test]
async fn changed_threads_get_their_comments() {
    let server = MockServer::start().await;
    let (client, acct) = setup(&server);
    let mut store = Store::open_in_memory().unwrap();
    // The captured /comments response; its root is "First fixture post".
    let p = format!(
        "{}/../../fixtures/api/item-comments.json",
        env!("CARGO_MANIFEST_DIR")
    );
    let comments: Value = serde_json::from_slice(&std::fs::read(p).unwrap()).unwrap();
    let root_mid = comments["mid"].as_str().unwrap().to_owned();
    let root_uuid = root_mid.rsplit('/').next().unwrap().to_owned();
    let mut root = item(&root_uuid, "2026-01-01 00:00:00");
    root["mid"] = json!(root_mid);
    root["parent_mid"] = json!(root_mid);
    root["comment_count"] = json!(comments["comments"].as_array().unwrap().len());
    serve(&server, &[vec![root]]).await;
    Mock::given(method("GET"))
        .and(path(format!("/spa/item/{root_uuid}/comments")))
        .respond_with(ResponseTemplate::new(200).set_body_json(&comments))
        .expect(1) // the second pull sees no change and doesn't refetch
        .mount(&server)
        .await;

    let r = pull_network(&client, &mut store, &acct).await.unwrap();
    assert_eq!(r.threads, 1);
    let thread = store.thread(&acct, &root_mid).unwrap();
    assert_eq!(thread.len(), comments["comments"].as_array().unwrap().len());
    assert!(thread.iter().all(|c| c.parent_mid == root_mid));
    let r = pull_network(&client, &mut store, &acct).await.unwrap();
    assert_eq!(r.threads, 0);
}

#[tokio::test]
async fn direct_messages_pull_into_their_own_stream() {
    let server = MockServer::start().await;
    let (client, acct) = setup(&server);
    let mut store = Store::open_in_memory().unwrap();
    Mock::given(method("GET"))
        .and(path("/spa/network"))
        .and(query_param("dm", "1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [item("dm1", "2026-01-01 00:00:00")],
            "meta": {"offset": 0, "limit": 2, "count": 1, "root_count": 1, "has_more": false}
        })))
        .mount(&server)
        .await;
    let r = pull_direct(&client, &mut store, &acct).await.unwrap();
    assert_eq!(r.changed, 1);
    assert_eq!(store.stream(&acct, "direct", 10, 0).unwrap()[0].uuid, "dm1");
    assert!(store.stream(&acct, "network", 10, 0).unwrap().is_empty());
}

#[tokio::test]
async fn own_wall_pulls_pinned_first_into_channel_stream() {
    let server = MockServer::start().await;
    let (client, acct) = setup(&server);
    let mut store = Store::open_in_memory().unwrap();
    let mut pin = item("pin", "2025-01-01 00:00:00");
    pin["flags"] = json!(["thread_parent", "pinned"]);
    Mock::given(method("GET"))
        .and(path("/spa/channel/alice"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [item("w1", "2026-01-01 00:00:00")],
            "meta": {"offset": 0, "limit": 2, "count": 1, "root_count": 1, "has_more": false,
                     "pinned": [pin]}
        })))
        .mount(&server)
        .await;
    let r = pull_channel(&client, &mut store, &acct).await.unwrap();
    assert_eq!(r.changed, 2);
    let wall = store.stream(&acct, "channel", 10, 0).unwrap();
    assert_eq!(wall.len(), 2);
    assert!(
        wall.iter()
            .any(|i| i.uuid == "pin" && i.flags.contains("pinned"))
    );
    assert!(store.stream(&acct, "network", 10, 0).unwrap().is_empty());
}
