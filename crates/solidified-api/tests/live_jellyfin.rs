//! Against a THROWAWAY Jellyfin (see scripts/capture-jellyfin-fixtures.sh):
//! JF_URL=http://127.0.0.1:8096 JF_USER=… JF_PASS=… cargo test -p solidified-api --test live_jellyfin -- --ignored
use solidified_api::jellyfin::{Jellyfin, authenticate};

#[tokio::test]
#[ignore]
async fn sign_in_browse_stream_report() {
    let env = |k: &str| std::env::var(k).unwrap_or_else(|_| panic!("{k} unset"));
    let http = solidified_api::http_client().unwrap();
    let s = authenticate(
        &http,
        &env("JF_URL"),
        &env("JF_USER"),
        &env("JF_PASS"),
        "live-test",
        "test",
    )
    .await
    .unwrap();
    let jf = Jellyfin::new(http.clone(), s);
    assert!(!jf.artists(0).await.unwrap().items.is_empty());
    let album = jf.albums(0, None).await.unwrap().items.remove(0);
    let tracks = jf.album_tracks(&album.id).await.unwrap().items;
    assert!(!tracks.is_empty());
    assert!(!jf.search("Tone").await.unwrap().is_empty());
    let res = http.get(jf.stream_url(&tracks[0])).send().await.unwrap();
    assert!(res.status().is_success(), "stream: {}", res.status());
    assert!(res.bytes().await.unwrap().len() > 10_000);
    jf.report("start", &tracks[0].id, 0.0, false).await.unwrap();
    jf.report("progress", &tracks[0].id, 5.0, true)
        .await
        .unwrap();
    jf.report("stopped", &tracks[0].id, 5.0, false)
        .await
        .unwrap();
    assert!(jf.set_favorite(&tracks[0].id, true).await.unwrap());
    assert!(!jf.set_favorite(&tracks[0].id, false).await.unwrap());
    jf.logout().await.unwrap();
    assert!(
        jf.artists(0).await.is_err(),
        "token still valid after logout"
    );
}
