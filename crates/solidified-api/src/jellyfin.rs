//! Jellyfin REST client. Mirrors the web player (`hubzilla-spa/src/modules/jellyfin/api.ts`):
//! the client talks to the user's Jellyfin server directly, never through the hub,
//! and each device signs in on its own (one token per device, like Jellyfin's apps).

use reqwest::{Method, StatusCode};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::ApiError;

const CLIENT: &str = "solidified-tui";
const PAGE_SIZE: u32 = 100;
pub const TICKS_PER_SECOND: f64 = 10_000_000.0;

/// One signed-in server. Stored whole (it holds the token) in the OS keyring.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JfSession {
    /// Jellyfin's ServerId.
    pub id: String,
    pub name: String,
    /// Normalised base URL, no trailing slash.
    pub server: String,
    pub token: String,
    pub user_id: String,
    pub user_name: String,
    pub device_id: String,
}

/// BaseItemDto, only the fields we read.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct JfItem {
    pub id: String,
    pub name: String,
    #[serde(rename = "Type")]
    pub kind: String,
    pub album: Option<String>,
    pub album_id: Option<String>,
    pub album_artist: Option<String>,
    pub artists: Vec<String>,
    pub production_year: Option<i32>,
    pub run_time_ticks: Option<i64>,
    pub index_number: Option<i32>,
    pub parent_index_number: Option<i32>,
    pub child_count: Option<i32>,
    pub media_type: Option<String>,
    pub series_name: Option<String>,
    pub series_id: Option<String>,
    pub series_primary_image_tag: Option<String>,
    pub image_tags: std::collections::HashMap<String, String>,
    pub album_primary_image_tag: Option<String>,
    pub has_lyrics: Option<bool>,
    pub user_data: Option<JfUserData>,
}

impl JfItem {
    pub fn seconds(&self) -> f64 {
        self.run_time_ticks.unwrap_or(0) as f64 / TICKS_PER_SECOND
    }
    pub fn is_video(&self) -> bool {
        self.media_type.as_deref() == Some("Video")
    }
    /// Seconds to resume from (videos and audiobooks; Jellyfin keeps none for
    /// finished items).
    pub fn resume_at(&self) -> f64 {
        self.user_data
            .as_ref()
            .map_or(0, |u| u.playback_position_ticks) as f64
            / TICKS_PER_SECOND
    }
    pub fn is_favorite(&self) -> bool {
        self.user_data.as_ref().is_some_and(|u| u.is_favorite)
    }
    /// The item whose Primary image stands for this one: its own, else its
    /// album's (tracks), else its series' (episodes).
    pub fn cover_id(&self) -> Option<&str> {
        if self.image_tags.contains_key("Primary") {
            Some(&self.id)
        } else if self.album_primary_image_tag.is_some() {
            self.album_id.as_deref()
        } else if self.series_primary_image_tag.is_some() {
            self.series_id.as_deref()
        } else {
            None
        }
    }
    /// "Artist A, Artist B", falling back to the album artist.
    pub fn artist_line(&self) -> String {
        if self.artists.is_empty() {
            self.album_artist
                .clone()
                .or_else(|| self.series_name.clone())
                .unwrap_or_default()
        } else {
            self.artists.join(", ")
        }
    }
}

/// One lyric line; `start` in ticks for synced lyrics.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct JfLyric {
    pub text: String,
    pub start: Option<i64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct JfUserData {
    pub is_favorite: bool,
    pub play_count: i64,
    pub playback_position_ticks: i64,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct JfPage {
    pub items: Vec<JfItem>,
    pub total_record_count: u32,
}

/// `https://` unless a scheme is given; no trailing slash.
pub fn normalise_server(url: &str) -> String {
    let s = url.trim().trim_end_matches('/');
    let lower = s.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        s.to_owned()
    } else {
        format!("https://{s}")
    }
}

fn auth_header(device_id: &str, device: &str, token: Option<&str>) -> String {
    let mut h = format!(
        r#"MediaBrowser Client="{CLIENT}", Device="{device}", DeviceId="{device_id}", Version="{}""#,
        env!("CARGO_PKG_VERSION")
    );
    if let Some(t) = token {
        h.push_str(&format!(r#", Token="{t}""#));
    }
    h
}

fn check(status: StatusCode, body: &[u8]) -> Result<(), ApiError> {
    if status.is_success() {
        return Ok(());
    }
    let message = String::from_utf8_lossy(body)
        .chars()
        .take(200)
        .collect::<String>();
    let message = if message.trim().is_empty() {
        status.canonical_reason().unwrap_or("error").to_owned()
    } else {
        message
    };
    Err(match status.as_u16() {
        401 => ApiError::Auth(message),
        s @ 500..=599 => ApiError::Server { status: s, message },
        s => ApiError::Rejected { status: s, message },
    })
}

fn decode<T: DeserializeOwned>(body: &[u8]) -> Result<T, ApiError> {
    serde_json::from_slice(body).map_err(|e| ApiError::Decode(e.to_string()))
}

async fn send(rb: reqwest::RequestBuilder) -> Result<Vec<u8>, ApiError> {
    let res = rb.send().await.map_err(ApiError::from_reqwest)?;
    let status = res.status();
    let body = res.bytes().await.map_err(ApiError::from_reqwest)?;
    check(status, &body)?;
    Ok(body.to_vec())
}

/// Sign in with a password (used once, never stored). `device` labels the
/// session in Jellyfin's dashboard.
pub async fn authenticate(
    http: &reqwest::Client,
    server: &str,
    user: &str,
    password: &str,
    device_id: &str,
    device: &str,
) -> Result<JfSession, ApiError> {
    let server = normalise_server(server);
    let body = send(
        http.post(format!("{server}/Users/AuthenticateByName"))
            .header("Authorization", auth_header(device_id, device, None))
            .json(&json!({ "Username": user, "Pw": password })),
    )
    .await?;
    let v: Value = decode(&body)?;
    let s = |p: &str| {
        v.pointer(p)
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned()
    };
    let token = s("/AccessToken");
    if token.is_empty() {
        return Err(ApiError::Decode(
            "no AccessToken in the sign-in reply".into(),
        ));
    }
    // The name is cosmetic: fall back to the host.
    let info: Value = match send(http.get(format!("{server}/System/Info/Public"))).await {
        Ok(b) => decode(&b).unwrap_or(Value::Null),
        Err(_) => Value::Null,
    };
    let name = info
        .get("ServerName")
        .and_then(Value::as_str)
        .filter(|n| !n.trim().is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| server.split("://").nth(1).unwrap_or(&server).to_owned());
    Ok(JfSession {
        id: Some(s("/ServerId"))
            .filter(|i| !i.is_empty())
            .unwrap_or_else(|| server.clone()),
        name,
        token,
        user_id: s("/User/Id"),
        user_name: s("/User/Name"),
        device_id: device_id.to_owned(),
        server,
    })
}

/// A signed-in Jellyfin server.
#[derive(Clone)]
pub struct Jellyfin {
    http: reqwest::Client,
    pub session: JfSession,
}

impl Jellyfin {
    pub fn new(http: reqwest::Client, session: JfSession) -> Self {
        Self { http, session }
    }

    async fn call(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<Vec<u8>, ApiError> {
        let s = &self.session;
        let mut rb = self
            .http
            .request(method, format!("{}{path}", s.server))
            .header(
                "Authorization",
                auth_header(&s.device_id, "Terminal", Some(&s.token)),
            );
        if let Some(b) = body {
            rb = rb.json(&b);
        }
        send(rb).await
    }

    async fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T, ApiError> {
        decode(&self.call(Method::GET, path, None).await?)
    }

    fn items_query(&self, params: &[(&str, &str)]) -> String {
        let mut q = url_query(&[("userId", &self.session.user_id), ("Recursive", "true")]);
        q.push('&');
        q.push_str(&url_query(params));
        format!("/Items?{q}")
    }

    pub async fn artists(&self, start: u32) -> Result<JfPage, ApiError> {
        let q = url_query(&[
            ("userId", &self.session.user_id),
            ("SortBy", "SortName"),
            ("StartIndex", &start.to_string()),
            ("Limit", &PAGE_SIZE.to_string()),
        ]);
        self.get(&format!("/Artists/AlbumArtists?{q}")).await
    }

    /// All albums, or one artist's (by year).
    pub async fn albums(&self, start: u32, artist_id: Option<&str>) -> Result<JfPage, ApiError> {
        let start = start.to_string();
        let limit = PAGE_SIZE.to_string();
        let mut p = vec![
            ("IncludeItemTypes", "MusicAlbum"),
            (
                "SortBy",
                if artist_id.is_some() {
                    "ProductionYear,SortName"
                } else {
                    "SortName"
                },
            ),
            ("StartIndex", start.as_str()),
            ("Limit", limit.as_str()),
        ];
        if let Some(a) = artist_id {
            p.push(("AlbumArtistIds", a));
        }
        self.get(&self.items_query(&p)).await
    }

    pub async fn album_tracks(&self, album_id: &str) -> Result<JfPage, ApiError> {
        self.get(&self.items_query(&[
            ("ParentId", album_id),
            ("IncludeItemTypes", "Audio"),
            ("SortBy", "ParentIndexNumber,IndexNumber,SortName"),
        ]))
        .await
    }

    pub async fn favorites(&self) -> Result<JfPage, ApiError> {
        self.get(&self.items_query(&[
            ("Filters", "IsFavorite"),
            (
                "IncludeItemTypes",
                "MusicArtist,MusicAlbum,Audio,Movie,Series,Episode",
            ),
            ("SortBy", "SortName"),
            ("Limit", "200"),
        ]))
        .await
    }

    /// Movies or shows (`kind` "Movie" / "Series"), by name.
    pub async fn videos(&self, kind: &str, start: u32) -> Result<JfPage, ApiError> {
        let start = start.to_string();
        let limit = PAGE_SIZE.to_string();
        self.get(&self.items_query(&[
            ("IncludeItemTypes", kind),
            ("SortBy", "SortName"),
            ("StartIndex", &start),
            ("Limit", &limit),
        ]))
        .await
    }

    /// Every episode of a series, in order (seasons flattened).
    pub async fn episodes(&self, series_id: &str) -> Result<JfPage, ApiError> {
        let q = url_query(&[("userId", &self.session.user_id)]);
        self.get(&format!("/Shows/{}/Episodes?{q}", enc(series_id)))
            .await
    }

    /// Lyrics; empty when the track has none (Jellyfin answers 404).
    pub async fn lyrics(&self, id: &str) -> Result<Vec<JfLyric>, ApiError> {
        #[derive(Deserialize)]
        struct L {
            #[serde(rename = "Lyrics", default)]
            lyrics: Vec<JfLyric>,
        }
        match self.get::<L>(&format!("/Audio/{}/Lyrics", enc(id))).await {
            Ok(l) => Ok(l.lyrics),
            Err(ApiError::Rejected { status: 404, .. }) => Ok(Vec::new()),
            Err(e) => Err(e),
        }
    }

    /// A small Primary image of `cover_id` (see `JfItem::cover_id`), bounded.
    pub async fn cover(&self, cover_id: &str, px: u32, max: usize) -> Result<Vec<u8>, ApiError> {
        let path = format!(
            "/Items/{}/Images/Primary?fillHeight={px}&fillWidth={px}&quality=85",
            enc(cover_id)
        );
        let body = self.call(Method::GET, &path, None).await?;
        if body.len() > max {
            return Err(ApiError::Rejected {
                status: 200,
                message: "cover too large".into(),
            });
        }
        Ok(body)
    }

    pub async fn playlists(&self) -> Result<JfPage, ApiError> {
        self.get(&self.items_query(&[
            ("IncludeItemTypes", "Playlist"),
            ("SortBy", "SortName"),
            ("Limit", "200"),
        ]))
        .await
    }

    pub async fn playlist_items(&self, id: &str) -> Result<JfPage, ApiError> {
        let q = url_query(&[("userId", &self.session.user_id)]);
        self.get(&format!("/Playlists/{}/Items?{q}", enc(id))).await
    }

    /// "Radio" seeded from a track, album, artist or playlist.
    pub async fn instant_mix(&self, id: &str) -> Result<JfPage, ApiError> {
        let q = url_query(&[("userId", &self.session.user_id), ("Limit", "50")]);
        self.get(&format!("/Items/{}/InstantMix?{q}", enc(id)))
            .await
    }

    /// Artists come from their own endpoint: /Items never matches a MusicArtist (10.10).
    pub async fn search(&self, term: &str) -> Result<Vec<JfItem>, ApiError> {
        let q = url_query(&[
            ("userId", &self.session.user_id),
            ("searchTerm", term),
            ("Limit", "20"),
        ]);
        let artists: JfPage = self.get(&format!("/Artists?{q}")).await?;
        let rest: JfPage = self
            .get(&self.items_query(&[
                ("SearchTerm", term),
                ("IncludeItemTypes", "MusicAlbum,Audio,Movie,Series,Episode"),
                ("Limit", "50"),
            ]))
            .await?;
        Ok(artists.items.into_iter().chain(rest.items).collect())
    }

    /// Set or clear a favourite; returns the new state.
    pub async fn set_favorite(&self, id: &str, fav: bool) -> Result<bool, ApiError> {
        let q = url_query(&[("userId", &self.session.user_id)]);
        let m = if fav { Method::POST } else { Method::DELETE };
        let v: Value = decode(
            &self
                .call(m, &format!("/UserFavoriteItems/{}?{q}", enc(id)), None)
                .await?,
        )?;
        Ok(v.get("IsFavorite")
            .and_then(Value::as_bool)
            .unwrap_or(false))
    }

    /// Progressive HTTP stream for mpv. The token rides in the URL as `ApiKey`
    /// (12.x refuses the legacy `api_key`). mpv decodes anything, so `static`
    /// direct-plays the original file: no server transcode.
    pub fn stream_url(&self, item: &JfItem) -> String {
        let s = &self.session;
        let q = url_query(&[
            ("static", "true"),
            ("DeviceId", &s.device_id),
            ("ApiKey", &s.token),
        ]);
        let kind = if item.is_video() { "Videos" } else { "Audio" };
        format!("{}/{kind}/{}/stream?{q}", s.server, enc(&item.id))
    }

    /// Playback reporting (play counts, resume points, "now playing" in the
    /// dashboard). `what` is `start`, `progress` or `stopped`.
    pub async fn report(
        &self,
        what: &str,
        item_id: &str,
        seconds: f64,
        paused: bool,
    ) -> Result<(), ApiError> {
        let path = match what {
            "start" => "/Sessions/Playing",
            "progress" => "/Sessions/Playing/Progress",
            _ => "/Sessions/Playing/Stopped",
        };
        let body = json!({
            "ItemId": item_id,
            "PositionTicks": (seconds * TICKS_PER_SECOND).round() as i64,
            "IsPaused": paused,
            "CanSeek": true,
            "PlayMethod": "DirectPlay",
        });
        self.call(Method::POST, path, Some(body)).await.map(drop)
    }

    /// End this device's session on the server.
    pub async fn logout(&self) -> Result<(), ApiError> {
        self.call(Method::POST, "/Sessions/Logout", None)
            .await
            .map(drop)
    }
}

/// Percent-encode one path segment.
fn enc(s: &str) -> String {
    let mut u = reqwest::Url::parse("http://x/").expect("static url");
    u.path_segments_mut().expect("base url").pop().push(s);
    u.path()[1..].to_owned()
}

fn url_query(params: &[(&str, &str)]) -> String {
    let mut u = reqwest::Url::parse("http://x/").expect("static url");
    u.query_pairs_mut().extend_pairs(params);
    u.query().unwrap_or("").to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> Vec<u8> {
        std::fs::read(format!(
            "{}/../../fixtures/jellyfin/{name}",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap()
    }

    fn jf() -> Jellyfin {
        Jellyfin::new(
            reqwest::Client::new(),
            JfSession {
                id: "srv".into(),
                name: "n".into(),
                server: "http://jf.local".into(),
                token: "tok".into(),
                user_id: "u1".into(),
                user_name: "me".into(),
                device_id: "dev".into(),
            },
        )
    }

    #[test]
    fn normalises() {
        assert_eq!(normalise_server(" jf.lan:8096/ "), "https://jf.lan:8096");
        assert_eq!(normalise_server("HTTP://jf.lan"), "HTTP://jf.lan");
    }

    #[test]
    fn decodes_captures() {
        let albums: JfPage = decode(&fixture("albums.json")).unwrap();
        assert_eq!(albums.items[0].kind, "MusicAlbum");
        let tracks: JfPage = decode(&fixture("album-tracks.json")).unwrap();
        assert_eq!(tracks.items.len(), 3);
        let t = &tracks.items[0];
        assert_eq!((t.kind.as_str(), t.index_number), ("Audio", Some(1)));
        assert!(t.seconds() > 19.0 && !t.is_video());
        assert!(t.user_data.is_some());
        #[derive(Deserialize)]
        struct L {
            #[serde(rename = "Lyrics")]
            lyrics: Vec<JfLyric>,
        }
        let l: L = decode(&fixture("lyrics.json")).unwrap();
        assert_eq!(l.lyrics[1].text, "Second line rising");
        assert_eq!(l.lyrics[1].start, Some(40_000_000));
        let artists: JfPage = decode(&fixture("artists.json")).unwrap();
        assert!(artists.items[0].name.contains("Test Artist"));
    }

    #[test]
    fn urls() {
        let j = jf();
        let item = JfItem {
            id: "a b".into(),
            ..Default::default()
        };
        assert_eq!(
            j.stream_url(&item),
            "http://jf.local/Audio/a%20b/stream?static=true&DeviceId=dev&ApiKey=tok"
        );
        assert!(
            j.items_query(&[("SearchTerm", "x&y")])
                .ends_with("Recursive=true&SearchTerm=x%26y")
        );
        assert!(auth_header("d", "T", Some("k")).ends_with(r#", Token="k""#));
    }

    #[test]
    fn errors() {
        assert!(matches!(
            check(StatusCode::UNAUTHORIZED, b""),
            Err(ApiError::Auth(_))
        ));
        assert!(check(StatusCode::NO_CONTENT, b"").is_ok());
        assert!(matches!(
            check(StatusCode::BAD_GATEWAY, b"x"),
            Err(ApiError::Server { status: 502, .. })
        ));
    }
}
