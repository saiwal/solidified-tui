//! A composer's options, as the web's composers have them, for every
//! composer the terminal has (`Kind`): the audience (`AclPicker`: public,
//! connections, only me, or custom allow/deny lists of people and privacy
//! groups; new posts, articles, cards and webpages) and the ⋯ fields of each
//! (`PostComposer`: summary, categories, location, expiry, delayed
//! publishing, no comments, local only, poll; `ArticleComposer`: summary,
//! slug, categories, series, expiry, delayed publishing, no comments;
//! `CardComposer`: summary, slug, categories, deck; `WebpageComposer`:
//! summary, page address; `NoteComposer`: notebooks; `WikiComposer`: commit
//! message). Edits offer only what the hub's item edit changes (summary,
//! categories).
//!
//! The composer keeps them as `opts`, a JSON object in the web's draft
//! `extra` shape (`aclMode`, `allow`/`deny` as `c:<xid>`/`g:<xid>`, `expiry`,
//! `publishAt` as `YYYY-MM-DDTHH:MM`, `noComment`, `localOnly`, `poll
//! {answers, expireValue, expireUnit, multiple}`, `series`/`seriesOrder`,
//! `deck`/`deckOrder`), plus the draft's own `summary`, `slug`, `category`
//! (pulled into `extra` locally; `Client::draft_save` lifts them out), so
//! a draft carries them both ways.

use anyhow::Result;
use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph};
use serde_json::{Map, Value, json};

use super::collection::Coll;
use super::settings::{Field, FieldKind};
use super::windows::{Popup, WinKind};
use super::{App, edit_key, editor};

pub const MODES: [(&str, &str); 3] = [
    ("public", "Public"),
    ("connections", "Connections"),
    ("me", "Only me"),
];

const UNITS: &[(&str, &str)] = &[
    ("Days", "days"),
    ("Hours", "hours"),
    ("Minutes", "minutes"),
    ("Weeks", "weeks"),
];

const fn f(key: &'static str, label: &'static str, kind: FieldKind) -> Field {
    Field { key, label, kind }
}

const AUDIENCE: Field = f("aclMode", "Audience", FieldKind::Audience);
const SUMMARY: Field = f("summary", "Summary", FieldKind::Multi);
const SLUG: Field = f("slug", "Slug", FieldKind::Text);
const CATEGORY: Field = f("category", "Categories", FieldKind::Text);
const EXPIRY: Field = f("expiry", "Expires", FieldKind::Text);
const PUBLISH: Field = f("publishAt", "Publish at", FieldKind::Text);
const NOCOMMENT: Field = f("noComment", "No comments", FieldKind::Bool);
// Local paths split by ";": staged into the outbox row's `files` and
// uploaded when it's sent (`flush::attach_files`).
const FILES: Field = f("files", "Files", FieldKind::Text);

static POST: &[Field] = &[
    AUDIENCE,
    SUMMARY,
    CATEGORY,
    f("location", "Location", FieldKind::Text),
    EXPIRY,
    PUBLISH,
    NOCOMMENT,
    f("localOnly", "Local only", FieldKind::Bool),
    // One line, answers split by ";" (the form keeps them one per line).
    f("pollAnswers", "Poll answers", FieldKind::Text),
    f("pollFor", "Poll open for", FieldKind::Number),
    f("pollUnit", "Poll unit", FieldKind::Choice(UNITS)),
    f("pollMultiple", "Several answers", FieldKind::Bool),
    FILES,
];
static ARTICLE_NEW: &[Field] = &[
    AUDIENCE,
    SUMMARY,
    SLUG,
    CATEGORY,
    f("series", "Series", FieldKind::Text),
    f("seriesOrder", "Part #", FieldKind::Number),
    // `Handlers/Articles.php` requires one; empty: the hub's language.
    f("lang", "Language", FieldKind::Text),
    EXPIRY,
    PUBLISH,
    NOCOMMENT,
    FILES,
];
static CARD_NEW: &[Field] = &[
    AUDIENCE,
    SUMMARY,
    SLUG,
    CATEGORY,
    f("deck", "Deck", FieldKind::Text),
    f("deckOrder", "Position", FieldKind::Number),
    // The web's card templates (`lib/cardTemplates.ts`), built at send:
    // the body is the quote, the definition or the link's note.
    f("template", "Template", FieldKind::Choice(TEMPLATES)),
    f(
        "templateDetail",
        "Quote by / term / link URL",
        FieldKind::Text,
    ),
    FILES,
];
const TEMPLATES: &[(&str, &str)] = &[
    ("freeform", "Freeform"),
    ("quote", "Quote"),
    ("definition", "Definition"),
    ("link", "Link"),
];
static WEBPAGE_NEW: &[Field] = &[
    AUDIENCE,
    SUMMARY,
    f("slug", "Address", FieldKind::Text),
    // A widget template's name (`Handlers/WidgetTemplates.php`), sent as its id.
    f("layout", "Layout", FieldKind::Text),
    FILES,
];
static PLAIN: &[Field] = &[FILES];
/// `DMComposer.tsx`: delayed delivery, Bcc as one more DM per person.
static DM: &[Field] = &[PUBLISH, f("bcc", "Bcc", FieldKind::Text), FILES];
static ITEM_EDIT: &[Field] = &[SUMMARY, CATEGORY];
static WEBPAGE_EDIT: &[Field] = &[SUMMARY];
static NOTE: &[Field] = &[f("category", "Notebooks", FieldKind::Text)];
static WIKI: &[Field] = &[f("commitMsg", "Commit message", FieldKind::Text)];

/// Which composer a slot belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Post,
    Coll {
        c: Coll,
        edit: bool,
    },
    Note,
    Wiki,
    /// Replies: attachments only.
    Plain,
    /// A new direct message.
    Dm,
}

impl Kind {
    pub fn of(target: &Option<(String, String)>) -> Kind {
        let Some((slot, _)) = target else {
            return Kind::Post;
        };
        if let Some((c, uuid)) = super::collection::of_slot(slot) {
            Kind::Coll {
                c,
                edit: !uuid.is_empty(),
            }
        } else if super::notepad::of_slot(slot).is_some() {
            Kind::Note
        } else if super::wiki::of_slot(slot).is_some() {
            Kind::Wiki
        } else if super::recipients::of_slot(slot).is_some() {
            Kind::Dm
        } else {
            Kind::Plain
        }
    }

    /// The web lets you pick who sees it (new items only: edits keep it).
    pub fn has_audience(self) -> bool {
        matches!(self, Kind::Post | Kind::Coll { edit: false, .. })
    }

    fn all_fields(self) -> &'static [Field] {
        match self {
            Kind::Post => POST,
            Kind::Coll {
                c: Coll::Articles,
                edit: false,
            } => ARTICLE_NEW,
            Kind::Coll {
                c: Coll::Cards,
                edit: false,
            } => CARD_NEW,
            Kind::Coll {
                c: Coll::Webpages,
                edit: false,
            } => WEBPAGE_NEW,
            Kind::Coll {
                c: Coll::Webpages,
                edit: true,
            } => WEBPAGE_EDIT,
            Kind::Coll { edit: true, .. } => ITEM_EDIT,
            Kind::Note => NOTE,
            Kind::Wiki => WIKI,
            Kind::Plain => PLAIN,
            Kind::Dm => DM,
        }
    }

    pub fn has_options(self) -> bool {
        !self.all_fields().is_empty()
    }

    /// The ⋯ fields, minus those `hide` names.
    pub fn fields(self, hide: &[&str]) -> Vec<&'static Field> {
        self.all_fields()
            .iter()
            .filter(|f| !hide.contains(&f.key))
            .collect()
    }
}

/// Form keys the web hides for this channel (its feature toggles; local
/// only is a Settings → Privacy opt-in).
pub fn hidden(app: &App) -> Vec<&'static str> {
    let mut h = Vec::new();
    let off = |f: &str| !app.features.iter().any(|x| x == f);
    if off("content_expire") {
        h.push("expiry");
    }
    if off("delayed_posting") {
        h.push("publishAt");
    }
    if off("disable_comments") {
        h.push("noComment");
    }
    if !app.local_only_posts {
        h.push("localOnly");
    }
    h
}

/// The channel's default audience (the web's `useDefaultAclMode`).
pub fn default_mode(app: &App) -> &'static str {
    let nav: Value = app
        .acct()
        .and_then(|a| app.store.doc(a, "nav").ok().flatten())
        .and_then(|(v, _)| serde_json::from_str(&v).ok())
        .unwrap_or_default();
    if nav["viewer"]["default_scope"] == "public" {
        "public"
    } else {
        "connections"
    }
}

fn mode<'a>(opts: &'a Value, default: &'a str) -> &'a str {
    opts["aclMode"].as_str().unwrap_or(default)
}

fn keys(opts: &Value, list: &str) -> Vec<String> {
    opts[list]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|k| k.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or("").trim()
}

/// Form date text (`YYYY-MM-DD HH:MM`, a `T` allowed) as the web's value,
/// `YYYY-MM-DDTHH:MM`, this computer's local time: the form drafts keep.
fn web_time(t: &str) -> Result<String, String> {
    chrono::NaiveDateTime::parse_from_str(&t.replace('T', " "), "%Y-%m-%d %H:%M")
        .map(|d| d.format("%Y-%m-%dT%H:%M").to_string())
        .map_err(|_| format!("{t:?} isn't YYYY-MM-DD HH:MM"))
}

/// Form date text as the UTC instant to send (the web's `pickedToUtc`): the
/// hub would read a bare time in the channel's zone, which may not be ours.
fn utc_time(t: &str) -> Result<String, String> {
    chrono::NaiveDateTime::parse_from_str(&web_time(t)?, "%Y-%m-%dT%H:%M")
        .ok()
        .and_then(|d| d.and_local_timezone(chrono::Local).earliest())
        .map(|d| d.to_utc().format("%Y-%m-%dT%H:%M:%SZ").to_string())
        .ok_or_else(|| format!("{t:?} is skipped by a clock change here"))
}

/// The `POST /spa/item` fields for these options (the web's submit in
/// `PostComposer.tsx`), or what's wrong with them.
pub fn request(opts: &Value, default: &str) -> Result<Value, String> {
    let mut r = Map::new();
    match mode(opts, default) {
        "public" => {
            r.insert("scope".into(), "public".into());
        }
        "me" => {
            r.insert("scope".into(), "private".into());
        }
        "custom" => {
            let split = |list: &str, t: &str| -> Vec<String> {
                keys(opts, list)
                    .iter()
                    .filter_map(|k| k.strip_prefix(t).map(str::to_owned))
                    .collect()
            };
            let (ca, ga) = (split("allow", "c:"), split("allow", "g:"));
            if ca.is_empty() && ga.is_empty() {
                return Err("Pick at least one person or group to allow (Ctrl+L).".into());
            }
            r.insert("scope".into(), "custom".into());
            r.insert("contact_allow".into(), json!(ca));
            r.insert("group_allow".into(), json!(ga));
            r.insert("contact_deny".into(), json!(split("deny", "c:")));
            r.insert("group_deny".into(), json!(split("deny", "g:")));
        }
        _ => {
            r.insert("scope".into(), "contacts".into());
        }
    }
    for (from, to) in [
        ("summary", "summary"),
        ("category", "category"),
        ("location", "location"),
        ("coord", "coord"),
    ] {
        if !s(opts, from).is_empty() {
            r.insert(to.into(), s(opts, from).into());
        }
    }
    if !s(opts, "expiry").is_empty() {
        r.insert("expire".into(), utc_time(s(opts, "expiry"))?.into());
    }
    if !s(opts, "publishAt").is_empty() {
        r.insert("created".into(), utc_time(s(opts, "publishAt"))?.into());
        r.insert("delayed".into(), 1.into());
    }
    if opts["noComment"] == true {
        r.insert("nocomment".into(), 1.into());
    }
    if opts["localOnly"] == true {
        r.insert("local_only".into(), 1.into());
    }
    if let Some(p) = opts["poll"].as_object() {
        let answers: Vec<&str> = p
            .get("answers")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).map(str::trim).collect())
            .unwrap_or_default();
        let answers: Vec<&str> = answers.into_iter().filter(|a| !a.is_empty()).collect();
        if answers.len() < 2 {
            return Err("A poll needs at least two answers.".into());
        }
        r.insert("poll_answers".into(), json!(answers));
        let value = p.get("expireValue").and_then(Value::as_str).unwrap_or("1");
        r.insert(
            "poll_expire_value".into(),
            value.parse::<u64>().unwrap_or(1).into(),
        );
        let unit = p
            .get("expireUnit")
            .and_then(Value::as_str)
            .unwrap_or("Days");
        r.insert("poll_expire_unit".into(), unit.into());
        let multiple = p.get("multiple") == Some(&Value::Bool(true));
        r.insert("poll_multiple_answers".into(), u8::from(multiple).into());
    }
    Ok(Value::Object(r))
}

/// A card's body from its template (`composeTemplate` in the web's
/// `lib/cardTemplates.ts`): `body` is the quote, the definition or the
/// link's note; `title` labels a link.
pub fn card_body(opts: &Value, title: &str, body: &str) -> Result<String, String> {
    let detail = s(opts, "templateDetail");
    let body = body.trim();
    Ok(match s(opts, "template") {
        "quote" if detail.is_empty() => format!("[quote]{body}[/quote]"),
        "quote" => format!("[quote={detail}]{body}[/quote]"),
        "definition" if detail.is_empty() => {
            return Err("A definition needs its term (the template field).".into());
        }
        "definition" => format!("[b]{detail}[/b]\n{body}"),
        "link" if detail.is_empty() => return Err("A link card needs its URL.".into()),
        "link" => {
            let label = if title.trim().is_empty() {
                detail
            } else {
                title.trim()
            };
            let note = if body.is_empty() {
                String::new()
            } else {
                format!("\n{body}")
            };
            format!("[url={detail}]{label}[/url]{note}")
        }
        _ => body.to_owned(),
    })
}

/// A DM's delivery time, for `/spa/item` (`created` + `delayed`, as posts).
pub fn dm_extras(opts: &Value) -> Result<Option<Value>, String> {
    if s(opts, "publishAt").is_empty() {
        return Ok(None);
    }
    Ok(Some(
        json!({"created": utc_time(s(opts, "publishAt"))?, "delayed": 1}),
    ))
}

/// The Bcc field's people (names or addresses split by ";"), as the DM
/// recipients doc names them (`{name, xid, link}`); `Err` names one it
/// doesn't know.
pub fn bcc(opts: &Value, known: &Value) -> Result<Vec<String>, String> {
    s(opts, "bcc")
        .split(';')
        .map(str::trim)
        .filter(|w| !w.is_empty())
        .map(|w| {
            let lw = w.to_lowercase();
            known
                .as_array()
                .into_iter()
                .flatten()
                .find(|r| {
                    r["name"].as_str().is_some_and(|n| n.to_lowercase() == lw)
                        || r["xid"].as_str() == Some(w)
                        || r["link"]
                            .as_str()
                            .is_some_and(|l| l.to_lowercase().contains(&lw))
                })
                .and_then(|r| r["xid"].as_str().map(str::to_owned))
                .ok_or_else(|| {
                    format!("Bcc: {w} can't get DMs from you (not in the recipients list).")
                })
        })
        .collect()
}

/// The audience as words, people and groups named from the `acl` doc.
pub fn audience(app: &App, opts: &Value) -> String {
    let m = mode(opts, default_mode(app));
    if m != "custom" {
        return MODES
            .iter()
            .find(|x| x.0 == m)
            .map_or("Connections", |x| x.1)
            .into();
    }
    let list = acl_list(app).unwrap_or_default();
    let name = |k: &String| {
        list.iter()
            .find(|e| key(e) == *k)
            .and_then(|e| e["name"].as_str())
            .unwrap_or("someone")
            .to_owned()
    };
    let allow: Vec<String> = keys(opts, "allow").iter().map(name).collect();
    let deny: Vec<String> = keys(opts, "deny")
        .iter()
        .map(|k| format!("not {}", name(k)))
        .collect();
    let all = [allow, deny].concat();
    if all.is_empty() {
        "Custom (nobody yet)".into()
    } else {
        all.join(", ")
    }
}

/// The audience as the article/card/webpage create requests take it
/// (`ArticleComposer`/`CardComposer` aclPayload: raw lists plus
/// `public_policy`; `WebpageComposer` aclJson: a scope plus `allow_cid`…).
fn coll_acl(c: Coll, opts: &Value, default: &str) -> Result<Map<String, Value>, String> {
    let split = |list: &str, t: &str| -> Vec<String> {
        keys(opts, list)
            .iter()
            .filter_map(|k| k.strip_prefix(t).map(str::to_owned))
            .collect()
    };
    let m = mode(opts, default);
    let (ca, ga) = (split("allow", "c:"), split("allow", "g:"));
    if m == "custom" && ca.is_empty() && ga.is_empty() {
        return Err("Pick at least one person or group to allow (Ctrl+L).".into());
    }
    let (cd, gd) = (split("deny", "c:"), split("deny", "g:"));
    let v = if c == Coll::Webpages {
        match m {
            "public" => json!({"scope": "public"}),
            "me" => json!({"scope": "private"}),
            "custom" => json!({"scope": "custom", "allow_cid": ca, "allow_gid": ga,
                               "deny_cid": cd, "deny_gid": gd}),
            _ => json!({"scope": "connections"}),
        }
    } else {
        let empty: Vec<String> = Vec::new();
        match m {
            "me" => json!({"scope": "private"}),
            "custom" => json!({"contact_allow": ca, "group_allow": ga, "contact_deny": cd,
                               "group_deny": gd, "public_policy": ""}),
            p => json!({"contact_allow": empty, "group_allow": empty, "contact_deny": empty,
                        "group_deny": empty,
                        "public_policy": if p == "public" { "" } else { "contacts" }}),
        }
    };
    Ok(v.as_object().cloned().unwrap_or_default())
}

/// A new article/card/webpage's create request (`create`, as
/// `collection::create_body` builds it) with these options applied.
pub fn coll_create(c: Coll, create: &str, opts: &Value, default: &str) -> Result<String, String> {
    let mut b: Value = serde_json::from_str(create).unwrap_or(json!({}));
    let o = b.as_object_mut().ok_or("bad create body")?;
    for k in [
        "contact_allow",
        "group_allow",
        "contact_deny",
        "group_deny",
        "public_policy",
        "scope",
    ] {
        o.remove(k);
    }
    o.extend(coll_acl(c, opts, default)?);
    if !s(opts, "summary").is_empty() {
        o.insert("summary".into(), s(opts, "summary").into());
    }
    if c == Coll::Articles && !s(opts, "lang").is_empty() {
        o.insert("lang".into(), s(opts, "lang").into());
    }
    if let Some(id) = opts["layout_template"].as_str() {
        o.insert("layout_template".into(), id.into());
    }
    if !s(opts, "slug").is_empty() {
        let k = if c == Coll::Webpages {
            "pagetitle"
        } else {
            "slug"
        };
        o.insert(k.into(), s(opts, "slug").into());
    }
    if c == Coll::Webpages {
        return Ok(b.to_string());
    }
    o.insert("category".into(), s(opts, "category").into());
    let group = if c == Coll::Articles {
        "series"
    } else {
        "deck"
    };
    if !s(opts, group).is_empty() {
        o.insert(group.into(), s(opts, group).into());
        let n = opts[format!("{group}Order")].as_u64().unwrap_or(1).max(1);
        o.insert(format!("{group}_order"), n.into());
    }
    if c == Coll::Articles {
        if !s(opts, "expiry").is_empty() {
            o.insert("expire".into(), utc_time(s(opts, "expiry"))?.into());
        }
        if !s(opts, "publishAt").is_empty() {
            o.insert("created".into(), utc_time(s(opts, "publishAt"))?.into());
        }
        if opts["noComment"] == true {
            o.insert("nocomment".into(), 1.into());
        }
    }
    Ok(b.to_string())
}

/// The options an edit starts from when its draft has none: the item's
/// summary and categories (so sending them keeps or changes them knowingly).
pub fn seed(app: &App, kind: Kind, slot: &str) -> Value {
    let cats = |v: &Value| {
        v["categories"].as_array().map(|c| {
            c.iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        })
    };
    match kind {
        Kind::Coll { c, edit: true } => {
            let uuid = super::collection::of_slot(slot).map_or("", |x| x.1);
            let Some(p) = super::collection::page_json(app, c, uuid) else {
                return json!({});
            };
            let mut o = json!({"summary": p["summary"].as_str().unwrap_or("")});
            if let Some(cs) = cats(&p).filter(|_| c != Coll::Webpages) {
                o["category"] = cs.into();
            }
            o
        }
        Kind::Note => {
            let uuid = super::notepad::of_slot(slot).unwrap_or("");
            if uuid.is_empty() {
                return json!({});
            }
            super::notepad::note_json(app, uuid)
                .and_then(|n| cats(&n))
                .map_or(json!({}), |c| json!({ "category": c }))
        }
        _ => json!({}),
    }
}

/// The composer's options line: the audience (when it has one), then what
/// else is set. `None`: nothing to show.
pub fn line(app: &App, kind: Kind, opts: &Value) -> Option<(String, String)> {
    let mut rest = Vec::new();
    if !s(opts, "summary").is_empty() {
        rest.push("summary".to_owned());
    }
    if !s(opts, "slug").is_empty() {
        rest.push(format!("/{}", s(opts, "slug")));
    }
    if !s(opts, "category").is_empty() {
        let what = if kind == Kind::Note {
            app.theme.body.icons.notebook
        } else {
            "#"
        };
        rest.push(format!("{what} {}", s(opts, "category")));
    }
    for (k, what) in [("series", "series"), ("deck", "deck")] {
        if !s(opts, k).is_empty() {
            rest.push(format!("{what} {}", s(opts, k)));
        }
    }
    if !s(opts, "location").is_empty() || !s(opts, "coord").is_empty() {
        rest.push(format!("at {}", s(opts, "location")).trim_end().to_owned());
    }
    if !s(opts, "expiry").is_empty() {
        rest.push(format!("expires {}", s(opts, "expiry").replace('T', " ")));
    }
    if !s(opts, "publishAt").is_empty() {
        rest.push(format!(
            "publish {}",
            s(opts, "publishAt").replace('T', " ")
        ));
    }
    if opts["noComment"] == true {
        rest.push("no comments".into());
    }
    if opts["localOnly"] == true {
        rest.push("local only".into());
    }
    if opts["poll"].is_object() {
        rest.push("poll".into());
    }
    let n = files(opts).len();
    if n > 0 {
        rest.push(format!(
            "{} {n} file{}",
            app.theme.body.icons.attach,
            if n == 1 { "" } else { "s" }
        ));
    }
    if !s(opts, "commitMsg").is_empty() {
        rest.push(format!("“{}”", s(opts, "commitMsg")));
    }
    let who = if kind.has_audience() {
        let m = mode(opts, default_mode(app));
        let ic = app.theme.body.icons;
        let icon = if m == "public" { ic.public } else { ic.lock };
        format!("{icon} {}", audience(app, opts))
    } else {
        String::new()
    };
    (!who.is_empty() || !rest.is_empty()).then(|| (who, rest.join(" · ")))
}

const DATES: [&str; 2] = ["expiry", "publishAt"];

/// The fields a composer of `kind` shows inline (features applied).
pub fn visible(app: &App, kind: Kind) -> Vec<&'static Field> {
    let hide = if matches!(kind, Kind::Post | Kind::Coll { .. }) {
        hidden(app)
    } else {
        Vec::new()
    };
    kind.fields(&hide)
}

/// What an empty field shows (muted).
pub fn placeholder(key: &str) -> &'static str {
    match key {
        "expiry" | "publishAt" => "YYYY-MM-DD HH:MM",
        "category" => "a, b",
        "slug" => "url-slug, blank uses the id",
        "pollAnswers" => "yes; no; maybe",
        "pollFor" => "1",
        "files" => "~/photo.jpg; ~/notes.pdf",
        "lang" => "en; blank: the hub's language",
        "layout" => "a widget template's name; blank: none",
        "bcc" => "Ann; bob@hub.example",
        "templateDetail" => "who said it / the term / https://…",
        _ => "",
    }
}

/// A field's value as one line of text (poll answers joined by "; ").
pub fn field_text(kind: Kind, opts: &Value, fl: &Field) -> String {
    let c = to_form(kind, opts);
    let v = &c[fl.key];
    match fl.kind {
        FieldKind::Bool => if v == true { "yes" } else { "no" }.into(),
        FieldKind::Number => v.as_u64().map(|n| n.to_string()).unwrap_or_default(),
        FieldKind::Choice(o) => {
            let cur = v.as_str().unwrap_or(o[0].0);
            o.iter()
                .find(|x| x.0 == cur)
                .map_or(cur, |x| x.1)
                .to_owned()
        }
        _ if fl.key == "pollAnswers" => v
            .as_str()
            .unwrap_or("")
            .lines()
            .collect::<Vec<_>>()
            .join("; "),
        _ => v.as_str().unwrap_or("").to_owned(),
    }
}

/// Sets a typed field from its line of text, or says what's wrong.
pub fn set_field(
    kind: Kind,
    fields: &[&Field],
    opts: &Value,
    fl: &Field,
    text: &str,
) -> Result<Value, String> {
    let mut c = to_form(kind, opts);
    let t = text.trim();
    c[fl.key] = match fl.kind {
        FieldKind::Number if t.is_empty() => Value::Null,
        FieldKind::Number => t
            .parse::<u64>()
            .map(Value::from)
            .map_err(|_| format!("{}: a number, please.", fl.label))?,
        _ if fl.key == "files" => file_list(t)?.join("; ").into(),
        _ if fl.key == "pollAnswers" => t
            .split(';')
            .map(str::trim)
            .collect::<Vec<_>>()
            .join("\n")
            .into(),
        _ => t.into(),
    };
    from_form(kind, &keys_of(fields), opts, &c)
}

/// The attachments' paths (absolute, checked when typed).
pub fn files(opts: &Value) -> Vec<String> {
    s(opts, "files")
        .split(';')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Typed paths (split by ";", `~/` for home) as absolute paths of files
/// that exist, or which one doesn't.
fn file_list(t: &str) -> Result<Vec<String>, String> {
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    t.split(';')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(|p| {
            let path = match (p.strip_prefix("~/"), &home) {
                (Some(rest), Some(h)) => h.join(rest),
                _ => p.into(),
            };
            if !path.is_file() {
                return Err(format!("Files: no file at {p}"));
            }
            std::path::absolute(&path)
                .map(|a| a.to_string_lossy().into_owned())
                .map_err(|e| format!("Files: {p}: {e}"))
        })
        .collect()
}

/// A yes/no or pick-one field flipped to its next value.
pub fn cycle_field(kind: Kind, fields: &[&Field], opts: &Value, fl: &Field) -> Value {
    let mut c = to_form(kind, opts);
    c[fl.key] = match fl.kind {
        FieldKind::Bool => (c[fl.key] != true).into(),
        FieldKind::Choice(o) => {
            let cur = c[fl.key].as_str().unwrap_or(o[0].0);
            let i = o.iter().position(|x| x.0 == cur).map_or(0, |i| i + 1);
            o[i % o.len()].0.into()
        }
        _ => return opts.clone(),
    };
    from_form(kind, &keys_of(fields), opts, &c).unwrap_or_else(|_| opts.clone())
}

/// `hide` for `from_form`: every field of the kind not in `fields`.
fn keys_of(fields: &[&Field]) -> Vec<&'static str> {
    let shown: Vec<&str> = fields.iter().map(|f| f.key).collect();
    [
        POST,
        ARTICLE_NEW,
        CARD_NEW,
        WEBPAGE_NEW,
        ITEM_EDIT,
        NOTE,
        WIKI,
    ]
    .iter()
    .flat_map(|l| l.iter())
    .map(|f| f.key)
    .filter(|k| !shown.contains(k))
    .collect()
}

/// The options as the ⋯ form's flat config.
fn to_form(kind: Kind, opts: &Value) -> Value {
    let mut c = json!({});
    for fl in kind.all_fields() {
        let v = &opts[fl.key];
        if DATES.contains(&fl.key) {
            if !s(opts, fl.key).is_empty() {
                c[fl.key] = s(opts, fl.key).replace('T', " ").into();
            }
        } else if !v.is_null() {
            c[fl.key] = v.clone();
        }
    }
    if let Some(p) = opts["poll"].as_object() {
        let answers: Vec<&str> = p
            .get("answers")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        c["pollAnswers"] = answers.join("\n").into();
        if let Some(n) = p
            .get("expireValue")
            .and_then(Value::as_str)
            .and_then(|v| v.parse::<u64>().ok())
        {
            c["pollFor"] = n.into();
        }
        c["pollUnit"] = p.get("expireUnit").cloned().unwrap_or("Days".into());
        c["pollMultiple"] = p.get("multiple").cloned().unwrap_or(false.into());
    }
    c
}

/// The ⋯ form's config merged back into the options (the audience and
/// anything the form doesn't show kept), or what's wrong with it.
pub fn from_form(kind: Kind, hide: &[&str], opts: &Value, c: &Value) -> Result<Value, String> {
    let mut o = if opts.is_object() {
        opts.clone()
    } else {
        json!({})
    };
    let m = o.as_object_mut().expect("an object");
    for fl in kind.fields(hide) {
        let k = fl.key;
        if k.starts_with("poll") || fl.kind == FieldKind::Audience {
            continue;
        }
        match fl.kind {
            FieldKind::Bool => match c[k] == true {
                true => m.insert(k.into(), true.into()),
                false => m.remove(k),
            },
            FieldKind::Number => match c[k].as_u64() {
                Some(n) => m.insert(k.into(), n.into()),
                None => m.remove(k),
            },
            // Kept blank when it was known (an edit's seed): there "" removes
            // every category, where leaving the key out keeps them.
            _ if k == "category" && m.contains_key(k) => m.insert(k.into(), s(c, k).into()),
            _ => match s(c, k) {
                "" => m.remove(k),
                v if DATES.contains(&k) => m.insert(k.into(), web_time(v)?.into()),
                v => m.insert(k.into(), v.into()),
            },
        };
    }
    if kind != Kind::Post {
        return Ok(o);
    }
    let answers: Vec<&str> = s(c, "pollAnswers")
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    match answers.len() {
        0 => {
            m.remove("poll");
        }
        1 => return Err("A poll needs at least two answers.".into()),
        11.. => return Err("A poll has at most ten answers.".into()),
        _ => {
            m.insert(
                "poll".into(),
                json!({
                    "answers": answers,
                    "expireValue": c["pollFor"].as_u64().unwrap_or(1).max(1).to_string(),
                    "expireUnit": c["pollUnit"].as_str().unwrap_or("Days"),
                    "multiple": c["pollMultiple"] == true,
                }),
            );
        }
    }
    Ok(o)
}

/// The audience picker (the web's `AclPicker`): the three plain audiences,
/// then privacy groups and connections (hub doc `acl`, core's `/acl`).
#[derive(Debug, Clone)]
pub struct Audience {
    /// The composer it is for.
    pub slot: String,
    pub input: editor::Editor,
    pub sel: usize,
    pub mode: String,
    pub allow: Vec<String>,
    pub deny: Vec<String>,
}

enum Row {
    Mode(&'static str, &'static str),
    Entry {
        key: String,
        name: String,
        link: String,
        group: bool,
    },
}

fn key(e: &Value) -> String {
    format!(
        "{}:{}",
        e["type"].as_str().unwrap_or("c"),
        e["xid"].as_str().unwrap_or("")
    )
}

fn acl_list(app: &App) -> Option<Vec<Value>> {
    let a = app.acct()?;
    let (v, _) = app.store.doc(a, "w:acl").ok().flatten()?;
    serde_json::from_str(&v).ok()
}

fn rows(app: &App, au: &Audience) -> (Vec<Row>, bool) {
    let q = au.input.text().trim().to_lowercase();
    let mut out: Vec<Row> = if q.is_empty() {
        MODES.iter().map(|&(k, l)| Row::Mode(k, l)).collect()
    } else {
        Vec::new()
    };
    let list = acl_list(app);
    let fetched = list.is_some();
    let st = |e: &Value, k: &str| e[k].as_str().unwrap_or("").to_owned();
    out.extend(
        list.unwrap_or_default()
            .iter()
            .filter(|e| {
                q.is_empty()
                    || st(e, "name").to_lowercase().contains(&q)
                    || st(e, "link").to_lowercase().contains(&q)
            })
            .map(|e| Row::Entry {
                key: key(e),
                name: st(e, "name"),
                link: st(e, "link"),
                group: e["type"] == "g",
            }),
    );
    (out, fetched)
}

/// The window index of the composer for `slot` ("" the new post).
fn composer(app: &App, slot: &str) -> Option<usize> {
    app.windows.iter().position(|w| {
        matches!(&w.kind, WinKind::Compose { target, .. }
            if target.as_ref().map_or("", |t| t.0.as_str()) == slot)
    })
}

impl App {
    /// Ctrl+L in a composer that has an audience.
    pub(super) fn open_audience(&mut self, slot: &str, opts: &Value) {
        let d = default_mode(self);
        self.popup = Some(Popup::Audience(Box::new(Audience {
            slot: slot.to_owned(),
            input: editor::Editor::single_line(""),
            sel: 0,
            mode: mode(opts, d).to_owned(),
            allow: keys(opts, "allow"),
            deny: keys(opts, "deny"),
        })));
        if let Some(a) = self.acct().cloned() {
            self.want_docs(&a);
        }
    }

    /// The options of the composer for `slot`.
    pub(super) fn compose_opts(&self, slot: &str) -> Value {
        composer(self, slot)
            .and_then(|i| match &self.windows[i].kind {
                WinKind::Compose { opts, .. } => Some(opts.clone()),
                _ => None,
            })
            .unwrap_or_default()
    }

    /// Sets a composer's options and keeps them with its draft.
    pub(super) fn set_compose_opts(&mut self, slot: &str, opts: Value) -> Result<()> {
        let Some(i) = composer(self, slot) else {
            return Ok(());
        };
        if let WinKind::Compose { opts: o, .. } = &mut self.windows[i].kind {
            *o = opts;
        }
        self.save_compose_draft(i)
    }

    /// Keys while picking. Returns false once it closed (saving the pick).
    pub(super) fn audience_key(&mut self, au: &mut Audience, key: KeyEvent) -> Result<bool> {
        let (all, _) = rows(self, au);
        let last = all.len().saturating_sub(1);
        match key.code {
            KeyCode::Esc => {
                let mut o = self.compose_opts(&au.slot);
                if !o.is_object() {
                    o = json!({});
                }
                o["aclMode"] = au.mode.clone().into();
                o["allow"] = json!(au.allow);
                o["deny"] = json!(au.deny);
                if au.mode != "custom" {
                    let m = o.as_object_mut().expect("an object");
                    m.remove("allow");
                    m.remove("deny");
                }
                self.set_compose_opts(&au.slot.clone(), o)?;
                return Ok(false);
            }
            KeyCode::Down | KeyCode::Tab => au.sel = (au.sel + 1).min(last),
            KeyCode::Up | KeyCode::BackTab => au.sel = au.sel.saturating_sub(1),
            KeyCode::Enter => match all.get(au.sel) {
                Some(Row::Mode(k, _)) => au.mode = (*k).into(),
                // Enter cycles: allowed → denied → neither.
                Some(Row::Entry { key, .. }) => {
                    if let Some(i) = au.allow.iter().position(|k| k == key) {
                        au.allow.remove(i);
                        au.deny.push(key.clone());
                    } else if let Some(i) = au.deny.iter().position(|k| k == key) {
                        au.deny.remove(i);
                    } else {
                        au.allow.push(key.clone());
                    }
                    au.mode = "custom".into();
                }
                None => {}
            },
            _ => {
                edit_key(&mut au.input, key);
                au.sel = 0;
            }
        }
        Ok(true)
    }
}

/// A centred window: the filter, then the audiences, groups and people.
pub fn draw(f: &mut Frame, app: &mut App, body: Rect) {
    let t = app.theme.clone();
    let Some(Popup::Audience(au)) = &app.popup else {
        return;
    };
    let mut au = (**au).clone(); // the editor's view needs it mutable
    let (all, fetched) = rows(app, &au);
    let w = body.width.min(80);
    let h = (all.len() as u16 + 5).clamp(8, body.height.saturating_sub(2).max(8));
    let area = Rect {
        x: body.x + (body.width - w) / 2,
        y: body.y + body.height.saturating_sub(h) / 4,
        width: w,
        height: h,
    };
    f.render_widget(Clear, area);
    let block = super::draw::block(app, "Who can see this", true).style(t.base);
    let inner = block.inner(area);
    f.render_widget(block, area);
    let [prompt, sep, list, note] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Fill(1),
        Constraint::Length(1),
    ])
    .areas(inner);
    let lead = "  Find: ";
    let (text, cur) = au
        .input
        .view(prompt.width.saturating_sub(9).max(2) as usize, 1);
    let shown = text.into_iter().next().unwrap_or_default();
    f.render_widget(
        Line::from(vec![
            Span::styled(lead, t.muted),
            if shown.is_empty() {
                Span::styled("a person or group", t.muted)
            } else {
                Span::styled(shown, t.base)
            },
        ]),
        prompt,
    );
    f.set_cursor_position((prompt.x + lead.len() as u16 + cur.1 as u16, prompt.y));
    f.render_widget(
        Line::from(Span::styled("─".repeat(sep.width as usize), t.rule)),
        sep,
    );
    if !fetched {
        f.render_widget(
            Line::from(Span::styled(
                "  People and groups aren't fetched yet (the daemon asks the hub while this shows).",
                t.muted,
            )),
            note,
        );
    }
    let sel = au.sel.min(all.len().saturating_sub(1));
    let lines: Vec<Line> = all
        .iter()
        .enumerate()
        .map(|(i, row)| {
            let selected = i == sel;
            let mut l = vec![Span::styled(if selected { "▌ " } else { "  " }, t.accent)];
            match row {
                Row::Mode(k, label) => {
                    let on = au.mode == *k;
                    l.push(Span::styled(if on { "● " } else { "○ " }, t.accent));
                    let st = if on {
                        t.base.add_modifier(Modifier::BOLD)
                    } else {
                        t.base
                    };
                    l.push(Span::styled(*label, st));
                }
                Row::Entry {
                    key,
                    name,
                    link,
                    group,
                } => {
                    let custom = au.mode == "custom";
                    let (mark, st) = if au.allow.contains(key) {
                        ("✓ ", if custom { t.accent } else { t.muted })
                    } else if au.deny.contains(key) {
                        ("✗ ", if custom { t.accent } else { t.muted })
                    } else {
                        ("  ", t.base)
                    };
                    l.push(Span::styled(mark, st));
                    l.push(Span::styled(
                        name.clone(),
                        t.base.add_modifier(Modifier::BOLD),
                    ));
                    l.push(Span::styled(" · ", t.rule));
                    l.push(Span::styled(
                        if *group { "group" } else { link.as_str() }.to_owned(),
                        t.muted,
                    ));
                }
            }
            let line = Line::from(l);
            if selected {
                super::post::raise(line, list.width, &t)
            } else {
                line
            }
        })
        .collect();
    let scroll = (sel as u16).saturating_sub(list.height.saturating_sub(1));
    f.render_widget(Paragraph::new(lines).scroll((scroll, 0)), list);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn card_templates_build_the_body() {
        let o = |t: &str, d: &str| json!({"template": t, "templateDetail": d});
        assert_eq!(
            card_body(&o("quote", "Ann"), "", "Be kind").unwrap(),
            "[quote=Ann]Be kind[/quote]"
        );
        assert_eq!(
            card_body(&o("quote", ""), "", "x").unwrap(),
            "[quote]x[/quote]"
        );
        assert_eq!(
            card_body(&o("definition", "TUI"), "", "a terminal UI").unwrap(),
            "[b]TUI[/b]\na terminal UI"
        );
        assert!(card_body(&o("definition", ""), "", "x").is_err());
        assert_eq!(
            card_body(&o("link", "https://e.x"), "Site", "worth a read").unwrap(),
            "[url=https://e.x]Site[/url]\nworth a read"
        );
        assert_eq!(
            card_body(&o("link", "https://e.x"), "", "").unwrap(),
            "[url=https://e.x]https://e.x[/url]"
        );
        assert_eq!(card_body(&json!({}), "", " plain ").unwrap(), "plain");
    }

    #[test]
    fn bcc_names_resolve_to_recipients() {
        let known = json!([
            {"name": "Utsukta Friend", "xid": "hf", "link": "utsuktafriend@hub"},
            {"name": "Third", "xid": "ht", "link": "utsuktathird@hub"}
        ]);
        let o = json!({"bcc": "utsukta friend; utsuktathird@hub"});
        assert_eq!(bcc(&o, &known).unwrap(), ["hf", "ht"]);
        assert!(bcc(&json!({"bcc": "nobody"}), &known).is_err());
        assert!(bcc(&json!({}), &known).unwrap().is_empty());
        assert_eq!(
            dm_extras(&json!({"publishAt": "2027-01-02 09:30"})).unwrap(),
            Some(json!({"created": utc_time("2027-01-02 09:30").unwrap(), "delayed": 1}))
        );
        assert_eq!(dm_extras(&json!({})).unwrap(), None);
    }

    /// Holds in any zone; run with `TZ=` set to try another.
    #[test]
    fn sent_times_are_the_local_instant_in_utc() {
        let sent = utc_time("2027-01-02 09:30").unwrap();
        assert!(sent.ends_with('Z'), "{sent}");
        let at: chrono::DateTime<chrono::Utc> = sent.parse().unwrap();
        let here = at.with_timezone(&chrono::Local);
        assert_eq!(
            here.format("%Y-%m-%d %H:%M").to_string(),
            "2027-01-02 09:30"
        );
        assert!(utc_time("tomorrow").is_err());
    }

    #[test]
    fn request_follows_the_web_composer() {
        let r = request(&json!({}), "public").unwrap();
        assert_eq!(r, json!({"scope": "public"}));
        assert_eq!(
            request(&json!({}), "connections").unwrap()["scope"],
            "contacts"
        );
        assert_eq!(
            request(&json!({"aclMode": "me"}), "public").unwrap()["scope"],
            "private"
        );
        let custom = json!({"aclMode": "custom", "allow": ["c:a/b", "g:G1"], "deny": ["c:x"]});
        assert_eq!(
            request(&custom, "public").unwrap(),
            json!({"scope": "custom", "contact_allow": ["a/b"], "group_allow": ["G1"],
                   "contact_deny": ["x"], "group_deny": []})
        );
        assert!(request(&json!({"aclMode": "custom", "deny": ["c:x"]}), "public").is_err());
        let full = json!({"summary": " s ", "category": "a,b", "expiry": "2030-01-02T03:04",
            "publishAt": "2030-01-01T00:00", "noComment": true, "localOnly": false,
            "poll": {"answers": ["y", " ", "n"], "expireValue": "3", "expireUnit": "Hours", "multiple": true}});
        let r = request(&full, "connections").unwrap();
        assert_eq!(r["summary"], "s");
        assert_eq!(r["expire"], utc_time("2030-01-02T03:04").unwrap());
        assert_eq!(
            (r["created"].clone(), r["delayed"].clone()),
            (json!(utc_time("2030-01-01T00:00").unwrap()), json!(1))
        );
        assert_eq!(r["nocomment"], 1);
        assert!(r.get("local_only").is_none());
        assert_eq!(r["poll_answers"], json!(["y", "n"]));
        assert_eq!(
            (
                r["poll_expire_value"].clone(),
                r["poll_multiple_answers"].clone()
            ),
            (json!(3), json!(1))
        );
    }

    #[test]
    fn collection_creates_follow_the_web_composers() {
        let base = r#"{"title":"T","body":"b","summary":"","contact_allow":[],"group_allow":[],"contact_deny":[],"group_deny":[],"public_policy":"contacts","lang":"en"}"#;
        let opts = json!({"aclMode": "me", "summary": "S", "slug": "t-1", "category": "a, b",
            "series": "Ser", "publishAt": "2030-01-01 09:00", "noComment": true});
        let r: Value =
            serde_json::from_str(&coll_create(Coll::Articles, base, &opts, "public").unwrap())
                .unwrap();
        assert_eq!(r["scope"], "private");
        assert!(
            r.get("contact_allow").is_none(),
            "only me is a scope, as on the web"
        );
        assert_eq!(
            (
                r["slug"].clone(),
                r["series"].clone(),
                r["series_order"].clone()
            ),
            (json!("t-1"), json!("Ser"), json!(1))
        );
        assert_eq!(
            (r["created"].clone(), r["nocomment"].clone()),
            (json!(utc_time("2030-01-01T09:00").unwrap()), json!(1))
        );
        assert_eq!(r["lang"], "en");
        let r: Value = serde_json::from_str(
            &coll_create(
                Coll::Cards,
                base,
                &json!({"deck": "D", "deckOrder": 3}),
                "public",
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            (r["public_policy"].clone(), r["deck_order"].clone()),
            (json!(""), json!(3))
        );
        assert!(
            r.get("created").is_none(),
            "cards have no delayed publishing"
        );
        let custom = json!({"aclMode": "custom", "allow": ["g:G"], "slug": "home"});
        let r: Value = serde_json::from_str(
            &coll_create(
                Coll::Webpages,
                r#"{"action":"create","scope":"connections","pagetitle":"x"}"#,
                &custom,
                "public",
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            r,
            json!({"action": "create", "pagetitle": "home", "scope": "custom",
            "allow_cid": [], "allow_gid": ["G"], "deny_cid": [], "deny_gid": []})
        );
    }

    #[test]
    fn edits_send_categories_only_when_known() {
        let edit = Kind::Coll {
            c: Coll::Articles,
            edit: true,
        };
        let c = json!({"summary": "", "category": ""});
        assert_eq!(from_form(edit, &[], &json!({}), &c).unwrap(), json!({}));
        let seeded = json!({"summary": "s", "category": "a"});
        assert_eq!(
            from_form(edit, &[], &seeded, &c).unwrap(),
            json!({"category": ""})
        );
    }

    #[test]
    fn form_round_trips_and_keeps_the_audience() {
        let opts = json!({"aclMode": "me", "expiry": "2030-01-02T03:04",
            "poll": {"answers": ["y", "n"], "expireValue": "2", "expireUnit": "Weeks", "multiple": false}});
        let mut c = to_form(Kind::Post, &opts);
        assert_eq!(c["expiry"], "2030-01-02 03:04");
        assert_eq!(from_form(Kind::Post, &[], &opts, &c).unwrap(), opts);
        c["pollAnswers"] = "".into();
        c["expiry"] = "tomorrow".into();
        assert!(from_form(Kind::Post, &[], &opts, &c).is_err());
        c["expiry"] = "".into();
        assert_eq!(
            from_form(Kind::Post, &[], &opts, &c).unwrap(),
            json!({"aclMode": "me"})
        );
    }
}
