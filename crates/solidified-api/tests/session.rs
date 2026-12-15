//! Session auth against a mock hub that behaves like `Handlers/Login.php` + `Csrf.php`.

use serde_json::json;
use solidified_api::{
    ApiError, Client, Cookies, Credentials, Hub, Order, SessionAuth, http_client,
};
use wiremock::matchers::{body_partial_json, header, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn creds(password: &str) -> Credentials {
    Credentials {
        username: "alice".into(),
        password: password.into(),
    }
}

fn empty_page() -> serde_json::Value {
    json!({"data": [], "meta": {"offset": 0, "limit": 10, "count": 0, "root_count": 0, "has_more": false}})
}

/// Login endpoints issuing session `PHPSESSID=<session>`.
async fn mount_login(server: &MockServer, session: &str) {
    Mock::given(method("GET"))
        .and(path("/spa/login"))
        .respond_with(
            ResponseTemplate::new(200)
                .append_header("set-cookie", "PHPSESSID=anon; path=/")
                .append_header("set-cookie", "spa_login_tok=t1; Max-Age=600; path=/")
                .set_body_json(json!({"data": {"token": "t1"}})),
        )
        .mount(server)
        .await;
    Mock::given(method("POST"))
        .and(path("/spa/login"))
        .and(header("cookie", "PHPSESSID=anon; spa_login_tok=t1"))
        .and(body_partial_json(
            json!({"username": "alice", "password": "pw", "token": "t1", "remember": true}),
        ))
        .respond_with(
            ResponseTemplate::new(200)
                .append_header("set-cookie", "spa_login_tok=deleted; Max-Age=0; path=/")
                .append_header(
                    "set-cookie",
                    format!("PHPSESSID={session}; path=/").as_str(),
                )
                .set_body_json(json!({"data": {"nick": "alice"}})),
        )
        .mount(server)
        .await;
    Mock::given(method("POST"))
        .and(path("/spa/login"))
        .respond_with(ResponseTemplate::new(401).set_body_json(
            json!({"error": {"status": 401, "message": "Invalid username or password"}}),
        ))
        .with_priority(10)
        .mount(server)
        .await;
}

#[tokio::test]
async fn login_keeps_only_the_session_cookie() {
    let server = MockServer::start().await;
    mount_login(&server, "s1").await;
    let hub = Hub::parse(&server.uri()).unwrap();
    let (auth, nick) = SessionAuth::login(http_client().unwrap(), hub, creds("pw"))
        .await
        .unwrap();
    assert_eq!(nick, "alice");
    assert_eq!(auth.session().to_string(), "PHPSESSID=s1");
}

#[tokio::test]
async fn wrong_password_is_an_auth_error() {
    let server = MockServer::start().await;
    mount_login(&server, "s1").await;
    let hub = Hub::parse(&server.uri()).unwrap();
    let err = SessionAuth::login(http_client().unwrap(), hub, creds("bad"))
        .await
        .err()
        .unwrap();
    assert!(matches!(err, ApiError::Auth(m) if m == "Invalid username or password"));
}

#[tokio::test]
async fn expired_session_logs_in_again_and_retries() {
    let server = MockServer::start().await;
    mount_login(&server, "fresh").await;
    Mock::given(method("GET"))
        .and(path("/spa/network"))
        .and(header("cookie", "PHPSESSID=fresh"))
        .respond_with(ResponseTemplate::new(200).set_body_json(empty_page()))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/spa/network"))
        .respond_with(
            ResponseTemplate::new(401).set_body_json(
                json!({"error": {"status": 401, "message": "Authentication required"}}),
            ),
        )
        .with_priority(10)
        .mount(&server)
        .await;

    let hub = Hub::parse(&server.uri()).unwrap();
    let http = http_client().unwrap();
    let auth = SessionAuth::new(
        http.clone(),
        hub.clone(),
        Cookies::parse("PHPSESSID=stale"),
        Some(creds("pw")),
    );
    let client = Client::new(http, hub, auth);
    let page = client.network(0, Order::Commented).await.unwrap();
    assert!(page.items.is_empty());
    assert_eq!(client.auth().session().to_string(), "PHPSESSID=fresh");
}

#[tokio::test]
async fn expired_session_without_password_fails_cleanly() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/spa/network"))
        .respond_with(
            ResponseTemplate::new(401).set_body_json(
                json!({"error": {"status": 401, "message": "Authentication required"}}),
            ),
        )
        .expect(1)
        .mount(&server)
        .await;
    let hub = Hub::parse(&server.uri()).unwrap();
    let http = http_client().unwrap();
    let auth = SessionAuth::new(
        http.clone(),
        hub.clone(),
        Cookies::parse("PHPSESSID=stale"),
        None,
    );
    let err = Client::new(http, hub, auth)
        .network(0, Order::Created)
        .await
        .err()
        .unwrap();
    assert!(matches!(err, ApiError::Auth(_)));
}

#[tokio::test]
async fn csrf_token_is_fetched_once_and_renewed_on_rejection() {
    use solidified_api::AuthProvider;
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/spa/csrf"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": {"token": "c1"}})))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/spa/csrf"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": {"token": "c2"}})))
        .with_priority(10)
        .mount(&server)
        .await;

    let hub = Hub::parse(&server.uri()).unwrap();
    let auth = SessionAuth::new(
        http_client().unwrap(),
        hub,
        Cookies::parse("PHPSESSID=s"),
        None,
    );
    let token = |h: &reqwest::header::HeaderMap| h["x-csrf-token"].to_str().unwrap().to_owned();
    assert_eq!(token(&auth.headers(true).await.unwrap()), "c1");
    assert_eq!(token(&auth.headers(true).await.unwrap()), "c1"); // cached
    assert!(
        auth.headers(false)
            .await
            .unwrap()
            .get("x-csrf-token")
            .is_none()
    );
    auth.csrf_rejected();
    assert_eq!(token(&auth.headers(true).await.unwrap()), "c2");
}

#[tokio::test]
async fn import_url_sends_the_url_as_one_query_value() {
    let server = MockServer::start().await;
    let url = "https://mastodon.example/@a/1?x=1&y=2";
    Mock::given(method("GET"))
        .and(path("/spa/search"))
        .and(query_param("url", url))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": {"uuid": "u-1"}})))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/spa/search"))
        .respond_with(
            ResponseTemplate::new(404)
                .set_body_json(json!({"error": {"status": 404, "message": "Post not found"}})),
        )
        .with_priority(10)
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
    let client = Client::new(http, hub, auth);
    assert_eq!(client.import_url(url).await.unwrap(), "u-1");
    assert!(matches!(
        client.import_url("https://elsewhere.example/p/2").await,
        Err(ApiError::Rejected { status: 404, .. })
    ));
    assert!(matches!(
        client.import_url("http://plain.example/p").await,
        Err(ApiError::Invalid(_))
    ));
}
