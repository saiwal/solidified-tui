//! Outbox flushing against a mock hub (SYNC-DESIGN A2/A3).

use std::time::Duration;

use serde_json::{Value, json};
use solidified_api::{Client, Cookies, Hub, SessionAuth};
use solidified_store::{Account, Action, OutboxState, Store, Verb};
use solidified_sync::{UNKNOWN_DELAY, flush_outbox};
use wiremock::matchers::{header_exists, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

const NOW: i64 = 1_000_000;

fn server_item(
    uuid: &str,
    body: &str,
    created: &str,
    addr: &str,
    liked: bool,
    likes: u32,
) -> Value {
    json!({
        "uuid": uuid, "mid": format!("https://hub/item/{uuid}"), "parent_mid": format!("https://hub/item/{uuid}"),
        "thr_parent": format!("https://hub/item/{uuid}"), "created": created, "edited": created,
        "commented": created, "title": "", "body": body, "mimetype": "text/bbcode",
        "viewer_liked": liked, "like_count": likes,
        "author": {"name": "Alice", "address": addr}, "flags": ["thread_parent"]
    })
}

struct Hubby {
    server: MockServer,
    client: Client<SessionAuth>,
    acct: Account,
    store: Store,
}

/// `timeout`: the client's request timeout, short so tests can simulate a lost response.
async fn setup(timeout: Duration) -> Hubby {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/spa/csrf"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": {"token": "c"}})))
        .mount(&server)
        .await;
    let hub = Hub::parse(&server.uri()).unwrap();
    let http = reqwest::Client::builder().timeout(timeout).build().unwrap();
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
    let store = Store::open_in_memory().unwrap();
    store.add_account(&acct, "Alice").unwrap();
    Hubby {
        client: Client::new(http, hub, auth),
        server,
        acct,
        store,
    }
}

fn addr(h: &Hubby) -> String {
    format!("alice@{}", h.acct.hub.split("://").nth(1).unwrap())
}

fn post(body: &str) -> Action {
    Action::Post {
        title: String::new(),
        body: body.into(),
        opts: String::new(),
    }
}

fn states(h: &Hubby) -> Vec<OutboxState> {
    h.store
        .outbox_open(&h.acct)
        .unwrap()
        .into_iter()
        .map(|r| r.state)
        .collect()
}

#[tokio::test]
async fn post_and_dependent_reply_are_sent_in_one_flush() {
    let mut h = setup(Duration::from_secs(5)).await;
    let a = addr(&h);
    Mock::given(method("POST"))
        .and(path("/spa/item"))
        .and(header_exists("idempotency-key"))
        .and(header_exists("x-csrf-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": {"post": server_item("p-srv", "hello #tag", "2026-01-01 00:00:00", &a, false, 0), "comments": []}
        })))
        .expect(1)
        .mount(&h.server)
        .await;
    Mock::given(method("POST"))
        .and(path("/spa/item/p-srv/comment"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "success": true, "iid": 2, "mid": "https://hub/item/c-srv", "uuid": "c-srv"
        })))
        .expect(1)
        .mount(&h.server)
        .await;

    h.store.enqueue(&h.acct, &post("hello #tag")).unwrap();
    let local = h.store.outbox_open(&h.acct).unwrap()[0].local_uuid.clone();
    h.store
        .enqueue(
            &h.acct,
            &Action::Comment {
                parent: local,
                body: "first!".into(),
            },
        )
        .unwrap();

    let r = flush_outbox(&h.client, &mut h.store, &h.acct, NOW)
        .await
        .unwrap();
    assert_eq!((r.sent, r.failed, r.unknown), (2, 0, 0));
    assert!(states(&h).is_empty());
    let feed = h.store.stream(&h.acct, "network", 10, 0).unwrap();
    assert_eq!(feed[0].uuid, "p-srv");
    assert_eq!(
        h.store.item(&h.acct, "c-srv").unwrap().unwrap().local_state,
        "synced"
    );
}

#[tokio::test]
async fn rejected_post_fails_and_keeps_its_text() {
    let mut h = setup(Duration::from_secs(5)).await;
    Mock::given(method("POST"))
        .and(path("/spa/item"))
        .respond_with(
            ResponseTemplate::new(400)
                .set_body_json(json!({"error": {"status": 400, "message": "body is required"}})),
        )
        .mount(&h.server)
        .await;
    h.store.enqueue(&h.acct, &post("x")).unwrap();
    let r = flush_outbox(&h.client, &mut h.store, &h.acct, NOW)
        .await
        .unwrap();
    assert_eq!(r.failed, 1);
    let row = &h.store.outbox_open(&h.acct).unwrap()[0];
    assert_eq!(row.state, OutboxState::Failed);
    assert!(row.last_error.contains("body is required"));
    assert_eq!(
        h.store.stream(&h.acct, "network", 10, 0).unwrap()[0].local_state,
        "failed"
    );
}

#[tokio::test]
async fn lost_response_is_found_on_the_server_instead_of_reposted() {
    let mut h = setup(Duration::from_millis(300)).await;
    let a = addr(&h);
    // The POST lands but the response is too slow: the client sees a timeout.
    Mock::given(method("POST"))
        .and(path("/spa/item"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_secs(2))
                .set_body_json(json!({})),
        )
        .expect(1)
        .mount(&h.server)
        .await;
    h.store
        .enqueue(&h.acct, &post("did it land? #tag"))
        .unwrap();
    let r = flush_outbox(&h.client, &mut h.store, &h.acct, NOW)
        .await
        .unwrap();
    assert_eq!(r.unknown, 1);
    assert_eq!(states(&h), [OutboxState::Unknown]);

    // Not retried before the delay.
    let r = flush_outbox(&h.client, &mut h.store, &h.acct, NOW + 1)
        .await
        .unwrap();
    assert_eq!(r.sent + r.unknown, 0);

    // The hub stored it (with linkified tag); the lookup finds it and nothing is reposted.
    Mock::given(method("GET"))
        .and(path("/spa/network"))
        .and(query_param("order", "created"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [server_item("p-srv", "did it land? #[zrl=https://hub/search?tag=tag]tag[/zrl]", "2099-01-01 00:00:00", &a, false, 0)],
            "meta": {"offset": 0, "limit": 10, "count": 1, "root_count": 1, "has_more": false}
        })))
        .mount(&h.server)
        .await;
    let r = flush_outbox(&h.client, &mut h.store, &h.acct, NOW + UNKNOWN_DELAY)
        .await
        .unwrap();
    assert_eq!(r.sent, 1);
    assert!(states(&h).is_empty());
    assert_eq!(
        h.store.stream(&h.acct, "network", 10, 0).unwrap()[0].uuid,
        "p-srv"
    );
}

#[tokio::test]
async fn lost_response_not_found_is_sent_again() {
    let mut h = setup(Duration::from_secs(5)).await;
    let a = addr(&h);
    Mock::given(method("POST"))
        .and(path("/spa/item"))
        .respond_with(ResponseTemplate::new(502).set_body_string("<html>bad gateway</html>"))
        .up_to_n_times(1)
        .mount(&h.server)
        .await;
    Mock::given(method("GET"))
        .and(path("/spa/network"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [], "meta": {"offset": 0, "limit": 10, "count": 0, "root_count": 0, "has_more": false}
        })))
        .mount(&h.server)
        .await;
    h.store.enqueue(&h.acct, &post("retry me")).unwrap();
    let r = flush_outbox(&h.client, &mut h.store, &h.acct, NOW)
        .await
        .unwrap();
    assert_eq!(r.unknown, 1, "a 5xx on a post may have landed");

    Mock::given(method("POST"))
        .and(path("/spa/item"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": {"post": server_item("p2", "retry me", "2099-01-01 00:00:00", &a, false, 0), "comments": []}
        })))
        .expect(1)
        .mount(&h.server)
        .await;
    let r = flush_outbox(&h.client, &mut h.store, &h.acct, NOW + UNKNOWN_DELAY)
        .await
        .unwrap();
    assert_eq!(r.sent, 1);
}

#[tokio::test]
async fn like_reads_state_first_and_never_toggles_blindly() {
    let mut h = setup(Duration::from_secs(5)).await;
    let a = addr(&h);
    let p = solidified_store::ItemRow {
        uuid: "p1".into(),
        created: "2026-01-01 00:00:00".into(),
        commented: "2026-01-01 00:00:00".into(),
        flags: "[]".into(),
        raw_json: "{}".into(),
        local_state: "synced".into(),
        ..Default::default()
    };
    h.store.upsert_stream(&h.acct, "network", &[p]).unwrap();

    // Server already shows it liked (e.g. a previous attempt landed): no toggle.
    Mock::given(method("GET"))
        .and(path("/spa/item/p1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!({"item": server_item("p1", "x", "2026-01-01 00:00:00", &a, true, 3)}),
        ))
        .up_to_n_times(1)
        .mount(&h.server)
        .await;
    Mock::given(method("POST"))
        .and(path("/spa/item/p1/like"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"success": true, "state": "removed", "like_count": 2})),
        )
        .expect(1) // only for the unlike below
        .mount(&h.server)
        .await;
    h.store
        .enqueue(
            &h.acct,
            &Action::React {
                target: "p1".into(),
                like: true,
            },
        )
        .unwrap();
    let r = flush_outbox(&h.client, &mut h.store, &h.acct, NOW)
        .await
        .unwrap();
    assert_eq!(r.sent, 1);
    let it = h.store.item(&h.acct, "p1").unwrap().unwrap();
    assert_eq!((it.viewer_liked, it.like_count), (true, 3));

    // Unlike: state differs, so exactly one toggle is sent.
    Mock::given(method("GET"))
        .and(path("/spa/item/p1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!({"item": server_item("p1", "x", "2026-01-01 00:00:00", &a, true, 3)}),
        ))
        .mount(&h.server)
        .await;
    h.store
        .enqueue(
            &h.acct,
            &Action::React {
                target: "p1".into(),
                like: false,
            },
        )
        .unwrap();
    let r = flush_outbox(&h.client, &mut h.store, &h.acct, NOW)
        .await
        .unwrap();
    assert_eq!(r.sent, 1);
    let it = h.store.item(&h.acct, "p1").unwrap().unwrap();
    assert_eq!((it.viewer_liked, it.like_count), (false, 2));
}

#[tokio::test]
async fn repeat_toggles_once_and_keeps_the_hubs_count() {
    let mut h = setup(Duration::from_secs(5)).await;
    let a = addr(&h);
    let p = solidified_store::ItemRow {
        uuid: "p1".into(),
        created: "2026-01-01 00:00:00".into(),
        commented: "2026-01-01 00:00:00".into(),
        flags: "[]".into(),
        raw_json: "{}".into(),
        local_state: "synced".into(),
        ..Default::default()
    };
    h.store.upsert_stream(&h.acct, "network", &[p]).unwrap();
    let mut it = server_item("p1", "x", "2026-01-01 00:00:00", &a, false, 0);
    it["viewer_repeated"] = json!(false);
    it["announce_count"] = json!(1);
    Mock::given(method("GET"))
        .and(path("/spa/item/p1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "item": it })))
        .mount(&h.server)
        .await;
    // `Item.php` toggleReaction answers with every fresh count.
    Mock::given(method("POST"))
        .and(path("/spa/item/p1/repeat"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "success": true, "state": "added", "like_count": 0,
            "dislike_count": 0, "announce_count": 2
        })))
        .expect(1)
        .mount(&h.server)
        .await;
    h.store
        .enqueue(
            &h.acct,
            &Action::Reaction {
                target: "p1".into(),
                verb: Verb::Repeat,
                on: true,
            },
        )
        .unwrap();
    let r = flush_outbox(&h.client, &mut h.store, &h.acct, NOW)
        .await
        .unwrap();
    assert_eq!(r.sent, 1);
    let v: Value =
        serde_json::from_str(&h.store.item(&h.acct, "p1").unwrap().unwrap().raw_json).unwrap();
    assert_eq!(
        (v["viewer_repeated"].as_bool(), v["announce_count"].as_u64()),
        (Some(true), Some(2))
    );
}

#[tokio::test]
async fn unreachable_hub_retries_later_without_marking_unknown() {
    // Port 1 on loopback: nothing listens, so the connection is refused.
    let hub = Hub::parse("http://127.0.0.1:1").unwrap();
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let auth = SessionAuth::new(
        http.clone(),
        hub.clone(),
        Cookies::parse("PHPSESSID=s"),
        None,
    );
    let client = Client::new(http, hub.clone(), auth);
    let acct = Account {
        hub: hub.to_string(),
        channel: "alice".into(),
    };
    let mut store = Store::open_in_memory().unwrap();
    store.enqueue(&acct, &post("offline")).unwrap();

    let r = flush_outbox(&client, &mut store, &acct, NOW).await.unwrap();
    assert_eq!(r.retrying, 1);
    let row = &store.outbox_open(&acct).unwrap()[0];
    assert_eq!(row.state, OutboxState::RetryWait);
    assert!(
        row.last_error.contains("cannot connect"),
        "{}",
        row.last_error
    );
    assert!(store.due(&acct, NOW).unwrap().is_empty());
}

#[tokio::test]
async fn a_new_dm_goes_to_its_recipients_only_and_stays_among_dms() {
    let mut h = setup(Duration::from_secs(5)).await;
    let a = addr(&h);
    // Only contact_allow: what makes core store it as a DM (`NewDmPane.tsx`).
    Mock::given(method("POST"))
        .and(path("/spa/item"))
        .and(wiremock::matchers::body_partial_json(json!({
            "scope": "custom", "contact_allow": ["h1", "h2"], "group_allow": [], "title": "Hi"
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": {"post": server_item("dm-srv", "psst", "2026-01-01 00:00:00", &a, false, 0)}
        })))
        .expect(1)
        .mount(&h.server)
        .await;
    let dm = Action::Dm {
        to: r#"["h1","h2"]"#.into(),
        title: "Hi".into(),
        body: "psst".into(),
    };
    h.store.enqueue(&h.acct, &dm).unwrap();
    assert_eq!(h.store.stream(&h.acct, "direct", 10, 0).unwrap().len(), 1);
    assert!(
        h.store
            .stream(&h.acct, "network", 10, 0)
            .unwrap()
            .is_empty()
    );
    flush_outbox(&h.client, &mut h.store, &h.acct, NOW)
        .await
        .unwrap();
    assert!(states(&h).is_empty());
    let dms = h.store.stream(&h.acct, "direct", 10, 0).unwrap();
    assert_eq!(dms.len(), 1);
    assert_eq!(dms[0].uuid, "dm-srv");
    assert!(
        h.store
            .stream(&h.acct, "network", 10, 0)
            .unwrap()
            .is_empty()
    );

    // A discarded DM's text goes back to that DM's composer draft.
    let id = h.store.enqueue(&h.acct, &dm).unwrap();
    h.store.discard(&h.acct, id).unwrap();
    let drafts = h.store.drafts(&h.acct).unwrap();
    assert_eq!(drafts[0].0, r#"dm:["h1","h2"]"#);
    assert!(h.store.stream(&h.acct, "direct", 10, 0).unwrap().len() == 1);
}

#[tokio::test]
async fn attachments_upload_once_then_ride_in_the_post() {
    use wiremock::matchers::body_string_contains;
    let mut h = setup(Duration::from_secs(5)).await;
    let a = addr(&h);
    let dir = std::env::temp_dir().join(format!("sut-attach-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (fa, fb) = (dir.join("a.txt"), dir.join("b.txt"));
    std::fs::write(&fa, "aaa").unwrap();
    std::fs::write(&fb, "bbb").unwrap();
    let opts = json!({"scope": "contacts", "files": [{"path": fa}, {"path": fb}]});
    h.store
        .enqueue(
            &h.acct,
            &Action::Post {
                title: String::new(),
                body: "see files".into(),
                opts: opts.to_string(),
            },
        )
        .unwrap();

    // First flush: a.txt lands, b.txt fails; a.txt's tag is kept.
    Mock::given(method("POST"))
        .and(path("/wall_attach/alice"))
        .and(body_string_contains("filename=\"a.txt\""))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"message": "[attachment]ha,0[/attachment]"})),
        )
        .expect(1)
        .mount(&h.server)
        .await;
    Mock::given(method("POST"))
        .and(path("/wall_attach/alice"))
        .and(body_string_contains("filename=\"b.txt\""))
        .respond_with(ResponseTemplate::new(500))
        .up_to_n_times(1)
        .mount(&h.server)
        .await;
    let r = flush_outbox(&h.client, &mut h.store, &h.acct, NOW)
        .await
        .unwrap();
    // A 5xx may hide a stored file, never a stored post: the post goes
    // "unknown", is looked for first, then sent.
    assert_eq!((r.sent, r.unknown), (0, 1));
    let row = &h.store.outbox_open(&h.acct).unwrap()[0];
    assert!(row.target.contains("[attachment]ha,0"), "{}", row.target);

    // Second flush: not on the hub, so only b.txt uploads, then the post
    // carries both tags.
    Mock::given(method("GET"))
        .and(path("/spa/network"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [], "meta": {"offset": 0, "limit": 10, "count": 0, "root_count": 0, "has_more": false}
        })))
        .mount(&h.server)
        .await;
    Mock::given(method("POST"))
        .and(path("/wall_attach/alice"))
        .and(body_string_contains("filename=\"b.txt\""))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"message": "[attachment]hb,0[/attachment]"})),
        )
        .expect(1)
        .mount(&h.server)
        .await;
    Mock::given(method("POST"))
        .and(path("/spa/item"))
        .and(body_string_contains(
            r#""body":"see files\n[attachment]ha,0[/attachment]\n[attachment]hb,0[/attachment]""#,
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": {"post": server_item("p-srv", "see files", "2026-01-01 00:00:00", &a, false, 0), "comments": []}
        })))
        .expect(1)
        .mount(&h.server)
        .await;
    let r = flush_outbox(&h.client, &mut h.store, &h.acct, NOW + UNKNOWN_DELAY + 1)
        .await
        .unwrap();
    assert_eq!((r.sent, r.failed), (1, 0));
    assert!(!fa.exists() && !fb.exists() && !dir.exists());
}

#[tokio::test]
async fn a_reply_carries_its_attachments_from_the_files_column() {
    use wiremock::matchers::body_string_contains;
    let mut h = setup(Duration::from_secs(5)).await;
    let dir = std::env::temp_dir().join(format!("sut-reply-attach-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let f = dir.join("c.txt");
    std::fs::write(&f, "ccc").unwrap();
    Mock::given(method("POST"))
        .and(path("/wall_attach/alice"))
        .and(body_string_contains("filename=\"c.txt\""))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"message": "[attachment]hc,0[/attachment]"})),
        )
        .expect(1)
        .mount(&h.server)
        .await;
    Mock::given(method("POST"))
        .and(path("/spa/item/p-srv/comment"))
        .and(body_string_contains(
            r#"nice\n[attachment]hc,0[/attachment]"#,
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "success": true, "iid": 2, "mid": "https://hub/item/c-srv", "uuid": "c-srv"
        })))
        .expect(1)
        .mount(&h.server)
        .await;

    let files = json!([{ "path": f }]).to_string();
    h.store
        .enqueue_files(
            &h.acct,
            &Action::Comment {
                parent: "p-srv".into(),
                body: "nice".into(),
            },
            &files,
        )
        .unwrap();
    assert_eq!(h.store.outbox_open(&h.acct).unwrap()[0].files, files);
    let r = flush_outbox(&h.client, &mut h.store, &h.acct, NOW)
        .await
        .unwrap();
    assert_eq!((r.sent, r.failed, r.unknown), (1, 0, 0));
    assert!(!f.exists() && !dir.exists());
}

#[tokio::test]
async fn a_scheduled_dm_sends_its_time_and_only_people_as_recipients() {
    let mut h = setup(Duration::from_secs(5)).await;
    let a = addr(&h);
    Mock::given(method("POST"))
        .and(path("/spa/item"))
        .and(wiremock::matchers::body_partial_json(json!({
            "scope": "custom", "contact_allow": ["h1"], "created": "2027-01-02T09:30", "delayed": 1
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": {"post": server_item("dm-later", "later", "2027-01-02 09:30:00", &a, false, 0)}
        })))
        .expect(1)
        .mount(&h.server)
        .await;
    let dm = Action::Dm {
        to: r#"["h1",{"created":"2027-01-02T09:30","delayed":1}]"#.into(),
        title: String::new(),
        body: "later".into(),
    };
    h.store.enqueue(&h.acct, &dm).unwrap();
    let r = flush_outbox(&h.client, &mut h.store, &h.acct, NOW)
        .await
        .unwrap();
    assert_eq!((r.sent, r.failed), (1, 0));

    // Discarded, its text goes back to the composer of those recipients.
    let id = h.store.enqueue(&h.acct, &dm).unwrap();
    h.store.discard(&h.acct, id).unwrap();
    assert_eq!(h.store.drafts(&h.acct).unwrap()[0].0, r#"dm:["h1"]"#);
}

#[tokio::test]
async fn a_bcc_copy_waits_out_duplicate_suppression_a_post_does_not() {
    let mut h = setup(Duration::from_secs(5)).await;
    Mock::given(method("POST"))
        .and(path("/spa/item"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "error": {"status": 400, "message": "Post cancelled: you posted the same text less than 2 minutes ago (duplicate suppression), or an addon blocked it."}
        })))
        .mount(&h.server)
        .await;
    h.store
        .enqueue(
            &h.acct,
            &Action::Dm {
                to: r#"["h3",{"bcc":true}]"#.into(),
                title: String::new(),
                body: "same".into(),
            },
        )
        .unwrap();
    h.store.enqueue(&h.acct, &post("same")).unwrap();
    let r = flush_outbox(&h.client, &mut h.store, &h.acct, NOW)
        .await
        .unwrap();
    assert_eq!((r.sent, r.failed, r.retrying), (0, 1, 1));
    assert_eq!(states(&h), [OutboxState::RetryWait, OutboxState::Failed]);

    // Scheduled, the hub's check never lapses before its time: fail, say why.
    h.store
        .enqueue(
            &h.acct,
            &Action::Dm {
                to: r#"["h4",{"bcc":true,"created":"2027-01-02T09:30","delayed":1}]"#.into(),
                title: String::new(),
                body: "same".into(),
            },
        )
        .unwrap();
    flush_outbox(&h.client, &mut h.store, &h.acct, NOW)
        .await
        .unwrap();
    let rows = h.store.outbox_open(&h.acct).unwrap();
    let last = rows.last().unwrap();
    assert_eq!(last.state, OutboxState::Failed);
    assert!(
        last.last_error.contains("Suppress duplicates"),
        "{}",
        last.last_error
    );
}
