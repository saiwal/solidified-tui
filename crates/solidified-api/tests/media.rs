//! `fetch_media`: size cap, content-type check, and no session leak to other hosts.

use solidified_api::{ApiError, Client, Cookies, Hub, SessionAuth, http_client};
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn client(hub: &MockServer) -> Client<SessionAuth> {
    let hub = Hub::parse(&hub.uri()).unwrap();
    let http = http_client().unwrap();
    let auth = SessionAuth::new(
        http.clone(),
        hub.clone(),
        Cookies::parse("PHPSESSID=secret"),
        None,
    );
    Client::new(http, hub, auth)
}

async fn fetch(c: &Client<SessionAuth>, url: &str, max: u64) -> Result<Vec<u8>, ApiError> {
    let mut buf = Vec::new();
    c.fetch_media(url, max, |b| {
        buf.extend_from_slice(b);
        Ok(())
    })
    .await?;
    Ok(buf)
}

#[tokio::test]
async fn cookies_only_go_to_the_hub() {
    let hub = MockServer::start().await;
    let other = MockServer::start().await;
    let png = ResponseTemplate::new(200)
        .insert_header("content-type", "image/png")
        .set_body_bytes(vec![1u8; 10]);
    Mock::given(method("GET"))
        .and(path("/photo/a-2.png"))
        .and(header("cookie", "PHPSESSID=secret"))
        .respond_with(png.clone())
        .expect(1)
        .mount(&hub)
        .await;
    Mock::given(method("GET"))
        .and(path("/x.png"))
        .respond_with(png)
        .mount(&other)
        .await;

    let c = client(&hub);
    assert_eq!(
        fetch(&c, &format!("{}/photo/a-2.png", hub.uri()), 100)
            .await
            .unwrap()
            .len(),
        10
    );
    fetch(&c, &format!("{}/x.png", other.uri()), 100)
        .await
        .unwrap();
    let leaked = other.received_requests().await.unwrap();
    assert!(
        leaked.iter().all(|r| !r.headers.contains_key("cookie")),
        "session leaked to a third party"
    );
}

#[tokio::test]
async fn rejects_non_images_and_oversized_files() {
    let hub = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/page"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/html")
                .set_body_string("<html>"),
        )
        .mount(&hub)
        .await;
    Mock::given(method("GET"))
        .and(path("/big.jpg"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "image/jpeg")
                .set_body_bytes(vec![0u8; 2000]),
        )
        .mount(&hub)
        .await;
    Mock::given(method("GET"))
        .and(path("/gone.jpg"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&hub)
        .await;
    let c = client(&hub);
    assert!(matches!(
        fetch(&c, &format!("{}/page", hub.uri()), 100).await,
        Err(ApiError::Rejected { .. })
    ));
    assert!(matches!(
        fetch(&c, &format!("{}/big.jpg", hub.uri()), 1000).await,
        Err(ApiError::Rejected { .. })
    ));
    assert!(matches!(
        fetch(&c, &format!("{}/gone.jpg", hub.uri()), 1000).await,
        Err(ApiError::Rejected { status: 404, .. })
    ));
}
