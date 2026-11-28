//! Stream filters, as the web's `StreamFiltersWidget`: its URL params, sent
//! to `/spa/network` (`Concerns/StreamFilters.php`). The daemon fetches the
//! filtered stream into stream `"filtered"` (hub doc `net?<query>`); until it
//! has, or offline, the cache is filtered by the params it can answer here.

use std::collections::BTreeMap;

use ratatui::widgets::ListState;
use serde_json::{Value, json};
use solidified_store::ItemRow;
use solidified_sync::enc;

use super::settings::{Form, Target};
use super::windows::{MenuAct, Popup};
use super::{App, Mode};

/// On/off chips: the web's Show group (all must match) and Type group
/// (Events + Polls: either).
pub const CHIPS: [(&str, &str); 5] = [
    ("star", "Starred"),
    ("pf", "Following"),
    ("conv", "Conversations"),
    ("event", "Events"),
    ("poll", "Polls"),
];

/// One source at a time (the web's From group).
const SOURCES: [&str; 4] = ["cid", "gid", "forums", "rss"];

/// Closeness presets: the web slider's marks (`cmax`, with `cmin` 0).
pub const CLOSENESS: &[(&str, &str)] = &[
    ("", "Anyone"),
    ("0", "Me"),
    ("25", "Family"),
    ("50", "Friends"),
    ("75", "Acquaintances"),
];

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NetFilter {
    /// The web's URL params (`star`, `cid`, `tag`, `dbegin`, …), raw values.
    pub p: BTreeMap<&'static str, String>,
    /// The From source as shown, and the address a `cid` stands for (the
    /// local fallback matches authors by it).
    pub source: Option<(String, String)>,
}

impl NetFilter {
    pub fn is_empty(&self) -> bool {
        self.p.is_empty()
    }

    pub fn on(&self, key: &str) -> bool {
        self.p.contains_key(key)
    }

    pub fn toggle(&mut self, key: &'static str) {
        if self.p.remove(key).is_none() {
            self.p.insert(key, "1".into());
        }
    }

    /// Sets a param; empty clears it.
    pub fn set(&mut self, key: &'static str, v: &str) {
        let v = v.trim();
        if v.is_empty() {
            self.p.remove(key);
        } else {
            self.p.insert(key, v.to_owned());
        }
    }

    /// Picks the From source (`None`: anyone): `(param, value, label, address)`.
    pub fn with_source(&self, s: Option<(&'static str, String, String, String)>) -> Self {
        let mut f = self.clone();
        for k in SOURCES {
            f.p.remove(k);
        }
        f.source = None;
        if let Some((k, v, label, addr)) = s {
            f.p.insert(k, v);
            f.source = Some((label, addr));
        }
        f
    }

    pub fn source_label(&self) -> &str {
        self.source.as_ref().map_or("Anyone", |s| s.0.as_str())
    }

    /// The hub query (`a=1&b=2`), as the web sends it: Events/Polls become
    /// one `verb` list, RSS `net=rss`, closeness `cmin=0&cmax=N`; `dm`: the
    /// direct-message stream.
    pub fn query(&self, dm: bool) -> String {
        let mut q: Vec<(String, String)> = Vec::new();
        let verbs: Vec<&str> = [("event", ".Event"), ("poll", ".Question")]
            .iter()
            .filter(|(k, _)| self.on(k))
            .map(|(_, v)| *v)
            .collect();
        for (k, v) in &self.p {
            match *k {
                "event" | "poll" => {}
                "rss" => q.push(("net".into(), "rss".into())),
                "cmax" => {
                    q.push(("cmin".into(), "0".into()));
                    q.push(("cmax".into(), v.clone()));
                }
                k => q.push((k.into(), v.clone())),
            }
        }
        if !verbs.is_empty() {
            q.push(("verb".into(), verbs.join(",")));
        }
        if dm {
            q.push(("dm".into(), "1".into()));
        }
        q.sort();
        q.iter()
            .map(|(k, v)| format!("{k}={}", enc(v)))
            .collect::<Vec<_>>()
            .join("&")
    }

    /// The filters the cache can't answer (ignored by `keep`), as labels.
    pub fn local_gaps(&self) -> Vec<&'static str> {
        self.p
            .keys()
            .filter_map(|k| match *k {
                "pf" => Some("Following"),
                "event" => Some("Events"),
                "poll" => Some("Polls"),
                "gid" => Some("group"),
                "forums" => Some("forums"),
                "rss" => Some("RSS"),
                "file" => Some("folder"),
                "lang" => Some("language"),
                "cmax" => Some("closeness"),
                "cid" if self.source.as_ref().is_none_or(|s| s.1.is_empty()) => Some("source"),
                _ => None,
            })
            .collect()
    }

    /// The cache's answer: what it can check (starred, own posts or mentions
    /// of us, a connection's posts, hashtag, dates); the rest is let through.
    pub fn keep(&self, r: &ItemRow, me: &str) -> bool {
        let date = |k: &str| self.p.get(k).map(|d| d.as_str());
        (!self.on("star") || r.flags.contains("\"starred\""))
            && (!self.on("conv") || r.author_addr == me || r.body.contains(me))
            && self.p.get("cid").is_none_or(|_| {
                self.source
                    .as_ref()
                    .is_none_or(|s| s.1.is_empty() || r.author_addr == s.1)
            })
            && self.p.get("tag").is_none_or(|t| {
                let t = format!("#{}", t.trim_start_matches('#')).to_lowercase();
                r.body.to_lowercase().contains(&t)
            })
            // `created` is `YYYY-MM-DD HH:MM:SS`, so dates compare as text.
            && date("dbegin").is_none_or(|d| r.created.as_str() >= d)
            && date("dend").is_none_or(|d| r.created.get(..d.len()).is_some_and(|c| c <= d))
    }
}

/// The pickers behind the widget's rows: `"from"` (anyone, all forums, RSS,
/// a privacy group, a forum or any connection), `"file"`, `"lang"`.
pub fn menu(app: &App, which: &str) -> Popup {
    let f = &app.net;
    let doc = |k: &str| -> Value {
        app.acct()
            .and_then(|a| app.store.doc(a, &format!("w:{k}")).ok().flatten())
            .and_then(|(v, _)| serde_json::from_str(&v).ok())
            .unwrap_or_default()
    };
    let pick = |label: String, nf: NetFilter| (' ', label, MenuAct::Net(Box::new(nf)));
    let head = |t: &str| (' ', format!("── {t}"), MenuAct::Nothing);
    let mut items = Vec::new();
    let title = match which {
        "from" => {
            items.push(pick("Anyone".into(), f.with_source(None)));
            let all = |k, l: &str| Some((k, "1".to_owned(), l.to_owned(), String::new()));
            items.push(pick(
                "All forums".into(),
                f.with_source(all("forums", "All forums")),
            ));
            items.push(pick(
                "RSS feeds".into(),
                f.with_source(all("rss", "RSS feeds")),
            ));
            let groups = doc("privacy_groups");
            let groups = groups.as_array().map(Vec::as_slice).unwrap_or_default();
            if !groups.is_empty() {
                items.push(head("Privacy groups"));
            }
            for g in groups {
                let (Some(id), Some(name)) = (g["id"].as_i64(), g["name"].as_str()) else {
                    continue;
                };
                let s = ("gid", id.to_string(), name.to_owned(), String::new());
                items.push(pick(name.to_owned(), f.with_source(Some(s))));
            }
            let conns = app
                .acct()
                .and_then(|a| app.store.connections(a).ok())
                .unwrap_or_default();
            // Forums first, as the web lists them in their own group.
            for forums in [true, false] {
                let cs: Vec<_> = conns
                    .iter()
                    .filter(|c| c.is_forum == forums && !c.pending)
                    .collect();
                if !cs.is_empty() {
                    items.push(head(if forums { "Forums" } else { "Connections" }));
                }
                for c in cs {
                    let s = ("cid", c.id.to_string(), c.name.clone(), c.address.clone());
                    items.push(pick(c.name.clone(), f.with_source(Some(s))));
                }
            }
            "Posts from"
        }
        "file" => {
            let mut any = f.clone();
            any.p.remove("file");
            items.push(pick("Any folder".into(), any));
            for name in doc("folders").as_array().into_iter().flatten() {
                let Some(name) = name.as_str() else { continue };
                let mut nf = f.clone();
                nf.set("file", name);
                items.push(pick(name.to_owned(), nf));
            }
            "Folder"
        }
        _ => {
            let mut any = f.clone();
            any.p.remove("lang");
            items.push(pick("Any language".into(), any));
            for l in doc("stream_langs").as_array().into_iter().flatten() {
                let Some(code) = l["lang"].as_str() else {
                    continue;
                };
                let mut nf = f.clone();
                nf.set("lang", code);
                let n = l["total"].as_i64().unwrap_or(0);
                items.push(pick(format!("{code} ({n})"), nf));
            }
            "Language"
        }
    };
    if items.len() <= 3 && which != "from" {
        items.push((
            ' ',
            "(none listed yet: the daemon fetches them)".into(),
            MenuAct::Nothing,
        ));
    }
    let mut list = ListState::default();
    list.select(Some(0));
    Popup::Menu {
        title: title.into(),
        items,
        list,
    }
}

impl App {
    /// Tag, dates and closeness: a form over the current params.
    pub(super) fn open_refine(&mut self) {
        let g = |k: &str| self.net.p.get(k).cloned().unwrap_or_default();
        let config = json!({
            "tag": g("tag"), "dbegin": g("dbegin"), "dend": g("dend"), "cmax": g("cmax"),
        });
        self.popup = Some(Popup::Settings(Box::new(Form::new(
            Target::NetRefine,
            config,
        ))));
    }

    /// Saves the refine form; `Err`: a date isn't one.
    pub(super) fn save_refine(&mut self, c: &Value) -> Result<(), String> {
        let s = |k: &str| c[k].as_str().unwrap_or("").trim().to_owned();
        for k in ["dbegin", "dend"] {
            let d = s(k);
            if !d.is_empty() && chrono::NaiveDate::parse_from_str(&d, "%Y-%m-%d").is_err() {
                return Err(format!("{d:?} isn't YYYY-MM-DD."));
            }
        }
        for k in ["tag", "dbegin", "dend", "cmax"] {
            let v = s(k);
            self.net.set(k, v.trim_start_matches('#'));
        }
        Ok(())
    }

    /// A picked filter: shown in the feed at once.
    pub(super) fn apply_net(&mut self, f: NetFilter) -> anyhow::Result<()> {
        self.net = f;
        if !matches!(self.mode, Mode::Feed) || !matches!(self.stream, "network" | "direct") {
            self.open_module(super::Module::Network)?;
        }
        self.list.select(Some(0));
        self.reload()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_matches_the_web_and_local_answers_what_it_can() {
        let mut f = NetFilter::default();
        f.toggle("star");
        f.toggle("event");
        f.toggle("poll");
        f.set("tag", "rust lang");
        f.set("cmax", "25");
        let f = f.with_source(Some(("cid", "7".into(), "Amy".into(), "amy@h".into())));
        assert_eq!(
            f.query(true),
            "cid=7&cmax=25&cmin=0&dm=1&star=1&tag=rust%20lang&verb=.Event%2C.Question"
        );
        assert_eq!(f.local_gaps(), ["closeness", "Events", "Polls"]);
        let r = |addr: &str, body: &str, flags: &str| ItemRow {
            author_addr: addr.into(),
            body: body.into(),
            flags: flags.into(),
            created: "2026-11-02 10:00:00".into(),
            ..Default::default()
        };
        assert!(f.keep(&r("amy@h", "about #Rust lang", r#"["starred"]"#), "me@h"));
        assert!(!f.keep(&r("bob@h", "#rust lang", r#"["starred"]"#), "me@h"));
        assert!(!f.keep(&r("amy@h", "#rust lang", "[]"), "me@h"));
        let mut d = NetFilter::default();
        d.set("dbegin", "2026-11-01");
        d.set("dend", "2026-11-02");
        assert!(d.keep(&r("a", "", ""), "me"), "the end day counts whole");
        d.set("dend", "2026-11-01");
        assert!(!d.keep(&r("a", "", ""), "me"));
        assert!(!f.with_source(None).query(false).contains("cid"));
    }
}
