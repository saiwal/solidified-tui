//! The articles, cards and webpages pages (the web's `articles` / `cards` /
//! `webpages` modules): the channel's own items from
//! `GET /spa/{articles|cards|webpages}/:nick` (hub docs of the same names,
//! fetched by the daemon while the page shows), with queued changes shown
//! from the outbox until they're sent. New and edited ones are written in the
//! post composer (`articles:` / `cards:` / `webpages:` draft slots, with a
//! title). The webpage list carries no text: the selected page's comes from
//! `?iid=` (doc `webpage:<iid>`, `Handlers/Webpages.php` formatDetail).

use anyhow::Result;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use ratatui::widgets::{ListState, Paragraph, Wrap};
use serde_json::{Value, json};
use solidified_render::{Options, plain_text, render};
use solidified_store::{ItemRow, OutboxKind};

use super::windows::{MenuAct, Popup};
use super::{App, Mode};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Coll {
    Articles,
    Cards,
    Webpages,
}

impl Coll {
    /// The API's and the web's name (`/spa/articles`, module `articles`).
    pub fn plural(self) -> &'static str {
        match self {
            Coll::Articles => "articles",
            Coll::Cards => "cards",
            Coll::Webpages => "webpages",
        }
    }

    pub fn one(self) -> &'static str {
        match self {
            Coll::Articles => "article",
            Coll::Cards => "card",
            Coll::Webpages => "webpage",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Coll::Articles => "Articles",
            Coll::Cards => "Cards",
            Coll::Webpages => "Webpages",
        }
    }

    /// The response key of an item's group (a series of articles, a deck of cards).
    fn group(self) -> &'static str {
        match self {
            Coll::Articles => "series",
            Coll::Cards => "deck",
            Coll::Webpages => "",
        }
    }

    /// Composer draft slot: `articles:` new, `articles:<uuid>` an edit.
    fn slot(self, uuid: &str) -> String {
        format!("{}:{uuid}", self.plural())
    }
}

/// The page a composer slot writes, and the item (`""` for a new one).
pub fn of_slot(slot: &str) -> Option<(Coll, &str)> {
    [Coll::Articles, Coll::Cards, Coll::Webpages]
        .into_iter()
        .find_map(|c| {
            slot.strip_prefix(c.plural())
                .and_then(|r| r.strip_prefix(':'))
                .map(|u| (c, u))
        })
}

/// An item shown, and its pending state ("" when synced).
#[derive(Debug, Clone)]
pub struct Page {
    pub v: Value,
    pub note: &'static str,
}

impl Page {
    fn s(&self, k: &str) -> &str {
        self.v[k].as_str().unwrap_or("")
    }

    fn uuid(&self) -> &str {
        self.s("uuid")
    }

    fn strs(&self, k: &str) -> Vec<&str> {
        self.v[k]
            .as_array()
            .map(|c| c.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default()
    }

    /// The title, else the first line of text.
    fn heading(&self) -> String {
        let t = self.s("title").trim();
        if !t.is_empty() {
            return t.to_owned();
        }
        plain_text(self.s("body"))
            .lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or(if self.v.get("pagelink").is_some() {
                "Untitled"
            } else {
                ""
            })
            .trim()
            .to_owned()
    }

    fn matches(&self, q: &str) -> bool {
        let q = q.to_lowercase();
        self.s("title").to_lowercase().contains(&q)
            || self.s("body").to_lowercase().contains(&q)
            || self
                .strs("categories")
                .iter()
                .chain(self.strs("tags").iter())
                .any(|n| n.to_lowercase() == q)
    }

    /// Only BBCode is edited here (the composer writes BBCode), and only
    /// once its text is here (a webpage's comes with its own fetch).
    fn editable(&self) -> bool {
        !self.uuid().is_empty()
            && self.note != "deleting"
            && self.v.get("body").is_some()
            && matches!(self.s("mimetype"), "" | "text/bbcode")
    }

    /// A webpage's item id (its text is fetched by it).
    fn iid(&self) -> Option<i64> {
        self.v["iid"].as_i64()
    }
}

/// Cached items overlaid with queued changes (new ones first), limited to the
/// search / tag / category picked in a widget.
/// One item of `c` as listed (queued edits applied), by uuid.
pub fn page_json(app: &App, c: Coll, uuid: &str) -> Option<Value> {
    pages(app, c)
        .into_iter()
        .find(|p| p.uuid() == uuid)
        .map(|p| p.v)
}

pub fn pages(app: &App, c: Coll) -> Vec<Page> {
    let Some(a) = app.acct() else {
        return Vec::new();
    };
    let doc: Value = app
        .store
        .doc(a, &format!("w:{}", c.plural()))
        .ok()
        .flatten()
        .and_then(|(v, _)| serde_json::from_str(&v).ok())
        .unwrap_or_default();
    let mut out: Vec<Page> = doc
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .map(|v| Page {
            v: if c == Coll::Webpages {
                webpage(app, a, v)
            } else {
                v.clone()
            },
            note: "",
        })
        .collect();
    let mut new = Vec::new();
    for r in app.store.outbox_open(a).unwrap_or_default() {
        let p: Value = serde_json::from_str(&r.body).unwrap_or_default();
        match r.kind {
            OutboxKind::CollCreate if r.target == c.plural() => new.push(Page {
                v: p,
                note: "queued",
            }),
            OutboxKind::CollEdit => {
                for n in out.iter_mut().filter(|n| n.uuid() == r.target) {
                    for k in ["title", "summary", "body"] {
                        n.v[k] = p[k].clone();
                    }
                    n.note = "changing";
                }
            }
            OutboxKind::CollDelete => {
                for n in out.iter_mut().filter(|n| n.uuid() == r.target) {
                    n.note = "deleting";
                }
            }
            _ => {}
        }
    }
    new.reverse();
    new.extend(out);
    if let Some(q) = &app.search {
        new.retain(|n| n.matches(q));
    }
    new
}

/// A webpage list entry in the shape the page uses: `uuid` from its `mid`
/// (`Webpages.php` makes it `<hub>/item/<uuid>`; the list has no uuid),
/// `item_private` from `is_private`, and its text and summary once fetched.
fn webpage(app: &App, a: &solidified_store::Account, v: &Value) -> Value {
    let mut v = v.clone();
    let mid = v["mid"].as_str().unwrap_or("");
    v["uuid"] = mid.rsplit('/').next().unwrap_or("").into();
    v["item_private"] = i64::from(v["is_private"].as_bool().unwrap_or(false)).into();
    let doc = v["iid"]
        .as_i64()
        .and_then(|i| app.store.doc(a, &format!("w:webpage:{i}")).ok().flatten())
        .and_then(|(d, _)| serde_json::from_str::<Value>(&d).ok());
    if let Some(d) = doc {
        for k in ["uuid", "body", "summary", "mimetype"] {
            if !d[k].is_null() {
                v[k] = d[k].clone();
            }
        }
    }
    v
}

/// The hub doc with the selected webpage's text, while it isn't here.
pub fn webpage_doc(app: &App, sel: usize) -> Option<String> {
    let p = pages(app, Coll::Webpages).into_iter().nth(sel)?;
    (p.v.get("body").is_none())
        .then(|| p.iid().map(|i| format!("webpage:{i}")))
        .flatten()
}

/// `My page` → `my-page`: a webpage's address (`/page/<nick>/<slug>`). The web
/// asks for one with SlugField's ↻; without one the hub uses the uuid.
pub fn slug(title: &str) -> String {
    let mut out = String::new();
    for ch in title.trim().to_lowercase().chars() {
        if ch.is_alphanumeric() {
            out.push(ch);
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
    }
    out.trim_end_matches('-').chars().take(60).collect()
}

/// An item as a thread top for the post window (`ItemCollection.php`
/// formatCollectionItem has the same fields as a post, less `commented`).
fn as_item(p: &Page) -> ItemRow {
    let n = |k: &str| p.v[k].as_u64().unwrap_or(0) as u32;
    ItemRow {
        uuid: p.uuid().to_owned(),
        mid: p.s("mid").to_owned(),
        parent_mid: p.s("parent_mid").to_owned(),
        thr_parent: p.s("thr_parent").to_owned(),
        created: p.s("created").to_owned(),
        edited: p.s("edited").to_owned(),
        commented: p.s("edited").to_owned(),
        title: p.s("title").to_owned(),
        body: p.s("body").to_owned(),
        mimetype: p.s("mimetype").to_owned(),
        author_name: p.v["author"]["name"].as_str().unwrap_or("").to_owned(),
        author_addr: p.v["author"]["address"].as_str().unwrap_or("").to_owned(),
        comment_count: n("comment_count"),
        like_count: n("like_count"),
        viewer_liked: p.v["viewer_liked"].as_bool().unwrap_or(false),
        flags: "[]".into(),
        raw_json: p.v.to_string(),
        local_state: "synced".into(),
    }
}

/// The request body of a new one, as the web's composers send it
/// (`ArticleComposer.tsx`, `CardComposer.tsx`): the audience the web
/// preselects (`useDefaultAclMode`: public only when the hub says so, else
/// connections), and for articles the hub's language (required).
/// A widget template's id by its name (hub doc `widget_templates`,
/// `Handlers/WidgetTemplates.php`: `{templates: {<id>: {name, slots}}}`),
/// for a new webpage's layout.
pub fn layout_id(app: &App, name: &str) -> Result<String, String> {
    let d = app
        .acct()
        .and_then(|a| app.doc_json(a, "w:widget_templates"))
        .ok_or("The layouts aren't fetched yet: try again in a moment.")?;
    let all = d["templates"].as_object().cloned().unwrap_or_default();
    all.iter()
        .find(|(_, t)| {
            t["name"]
                .as_str()
                .is_some_and(|n| n.trim().eq_ignore_ascii_case(name.trim()))
        })
        .map(|(id, _)| id.clone())
        .ok_or_else(|| {
            let names: Vec<&str> = all.values().filter_map(|t| t["name"].as_str()).collect();
            if names.is_empty() {
                "You have no layouts yet (they're made on the web).".to_owned()
            } else {
                format!("No layout named {name}; yours: {}.", names.join(", "))
            }
        })
}

pub fn create_body(app: &App, c: Coll, title: &str, body: &str) -> String {
    let nav: Value = app
        .acct()
        .and_then(|a| app.store.doc(a, "nav").ok().flatten())
        .and_then(|(v, _)| serde_json::from_str(&v).ok())
        .unwrap_or_default();
    let public = nav["viewer"]["default_scope"] == "public";
    // `WebpageComposer.tsx`: one POST with an action, the audience as a scope.
    if c == Coll::Webpages {
        return json!({
            "action": "create",
            "nick": app.acct().map_or("", |a| a.channel.as_str()),
            "title": title,
            "summary": "",
            "body": body,
            "mimetype": "text/bbcode",
            "pagetitle": slug(title),
            "scope": if public { "public" } else { "connections" },
        })
        .to_string();
    }
    let mut b = json!({
        "title": title,
        "summary": "",
        "body": body,
        "mimetype": "text/bbcode",
        "contact_allow": [], "group_allow": [], "contact_deny": [], "group_deny": [],
        "public_policy": if public { "" } else { "contacts" },
    });
    match c {
        Coll::Articles => {
            let lang = nav["language"].as_str().filter(|l| !l.is_empty());
            b["lang"] = lang.unwrap_or("en").into();
        }
        Coll::Cards => b["template"] = "freeform".into(),
        Coll::Webpages => {}
    }
    b.to_string()
}

/// The queued body of an edit: the new title and text, the summary kept, and
/// which page it is (the daemon refreshes only that one after sending).
pub fn edit_body(app: &App, c: Coll, uuid: &str, title: &str, body: &str) -> String {
    let summary = pages(app, c)
        .into_iter()
        .find(|p| p.uuid() == uuid)
        .map(|p| p.s("summary").to_owned())
        .unwrap_or_default();
    json!({"title": title, "summary": summary, "body": body, "plural": c.plural()}).to_string()
}

impl App {
    /// Opens the composer on a new item, or on an edit of `p` (its text
    /// unless a draft of that edit was kept).
    fn compose_page(&mut self, c: Coll, p: Option<&Page>) -> Result<()> {
        let slot = c.slot(p.map_or("", |p| p.uuid()));
        if let (Some(p), Some(a)) = (p, self.acct().cloned())
            && self.store.draft(&a, &slot)?.is_none_or(|d| d.is_empty())
        {
            self.store.seed_draft(&a, &slot, p.s("body"))?;
            self.store
                .seed_draft(&a, &format!("{slot}{}", super::TITLE_DRAFT), p.s("title"))?;
        }
        self.compose(Some((slot, String::new())))
    }

    /// Keys of the articles / cards page.
    pub(super) fn collection_act(&mut self, a: &str) -> Result<bool> {
        let Mode::Collection { coll, sel, scroll } = self.mode else {
            return Ok(false);
        };
        let all = pages(self, coll);
        let last = all.len().saturating_sub(1);
        let cur = all.get(sel.min(last)).cloned();
        let (mut sel, mut scroll) = (sel, scroll);
        match a {
            "back" if self.search.is_some() => {
                self.search = None;
                sel = 0;
            }
            "back" => {
                self.mode = Mode::Feed;
                return Ok(true);
            }
            "reader.down" => scroll = scroll.saturating_add(10),
            "reader.up" => scroll = scroll.saturating_sub(10),
            "page.primary" => self.compose_page(coll, None)?,
            "list.open" | "item.edit" => match &cur {
                Some(p) if p.editable() => self.compose_page(coll, Some(p))?,
                Some(p) if p.uuid().is_empty() => {
                    self.notice = Some("Not sent yet: edit it once it's on the hub.".into())
                }
                Some(p) if p.note == "deleting" => {}
                Some(p) if p.v.get("body").is_none() => {
                    self.notice = Some("Still fetching its text.".into())
                }
                Some(p) => {
                    self.notice = Some(format!(
                        "Written as {} on the web: edit it there.",
                        p.s("mimetype")
                    ))
                }
                None => {}
            },
            "item.delete" => {
                if let Some(p) = cur.filter(|p| !p.uuid().is_empty() && p.note != "deleting") {
                    self.popup = Some(delete_confirm(coll, &p));
                }
            }
            // With its comments, in the post window (reply and like there).
            // A webpage is a page of the channel's site: the web shows it.
            "collection.open" if coll == Coll::Webpages => match &cur {
                Some(p) if !p.s("view_url").is_empty() => {
                    let url = p.s("view_url").to_owned();
                    self.notice = Some(match super::open_url(&url) {
                        Ok(()) => format!("Opened {url}"),
                        Err(e) => format!("Couldn't open {url}: {e}"),
                    });
                }
                Some(_) => self.notice = Some("Not sent yet.".into()),
                None => {}
            },
            "collection.open" => match &cur {
                Some(p) if !p.uuid().is_empty() => self.open_thread(as_item(p))?,
                Some(_) => self.notice = Some("Not sent yet.".into()),
                None => {}
            },
            _ if super::sel_act(&mut sel, last, a) => {}
            _ => return Ok(false),
        }
        if let Mode::Collection {
            sel: s, scroll: sc, ..
        } = &mut self.mode
        {
            if *s != sel {
                scroll = 0;
            }
            *s = sel;
            *sc = scroll;
        }
        Ok(true)
    }
}

/// "Delete this article?" (the web asks too).
fn delete_confirm(c: Coll, p: &Page) -> Popup {
    let mut list = ListState::default();
    list.select(Some(0));
    let first: String = p.heading().chars().take(40).collect();
    Popup::Menu {
        title: format!("Delete the {} \u{201c}{first}\u{201d}?", c.one()),
        items: vec![
            ('n', "Keep it".into(), MenuAct::Nothing),
            (
                'y',
                "Delete it".into(),
                MenuAct::ConfirmDeletePage(c.plural().into(), p.uuid().to_owned()),
            ),
        ],
        list,
    }
}

/// The page: the list beside the selected item.
pub fn draw(f: &mut Frame, app: &mut App, area: Rect) {
    let t = app.theme.clone();
    let Mode::Collection { coll, sel, scroll } = app.mode else {
        return;
    };
    let all = pages(app, coll);
    let sel = sel.min(all.len().saturating_sub(1));
    let title = match &app.search {
        Some(q) => format!("{} · \u{201c}{q}\u{201d} (Esc shows all)", coll.label()),
        None => format!("{} · newest first", coll.label()),
    };
    let focused = app.focus == super::Focus::Main;
    let b = super::draw::block(app, &title, focused).style(t.base);
    let inner = b.inner(area);
    f.render_widget(b, area);
    if all.is_empty() {
        let fetched = app
            .acct()
            .and_then(|a| {
                app.store
                    .doc(a, &format!("w:{}", coll.plural()))
                    .ok()
                    .flatten()
            })
            .is_some();
        let msg = match (fetched, &app.search) {
            (_, Some(_)) => "Nothing matches. Esc shows all.".to_owned(),
            (false, _) => "Not fetched yet (the daemon fetches it while this page shows).".into(),
            (true, _) => format!("No {} yet. n writes one.", coll.plural()),
        };
        f.render_widget(
            Paragraph::new(Line::from(vec![
                Span::raw("  "),
                Span::styled(msg, t.muted),
            ])),
            inner,
        );
        return;
    }
    // The list on the grid (no avatars: they're all yours), the item beside
    // it behind a rule, at the measure.
    let [list_area, sep, read_area] = Layout::horizontal([
        Constraint::Percentage(38),
        Constraint::Length(3),
        Constraint::Fill(1),
    ])
    .areas(inner);
    let w = list_area.width.saturating_sub(super::post::GUTTER + 1) as usize;
    let now = chrono::Utc::now().naive_utc();
    let rows: Vec<super::draw::GridRow> = all
        .iter()
        .map(|p| {
            let head: String = p.heading().chars().take(w).collect();
            super::draw::GridRow::new(vec![
                Line::from(Span::styled(head, t.base.add_modifier(Modifier::BOLD))),
                Line::from(meta(&t, coll, p, now)),
            ])
        })
        .collect();
    let mut list = ListState::default();
    list.select(focused.then_some(sel));
    super::draw::grid_list(f, app, list_area, rows, &mut list, true);
    let rule: Vec<Line> = (0..sep.height)
        .map(|_| Line::from(Span::styled(" │ ", t.rule)))
        .collect();
    f.render_widget(Paragraph::new(rule), sep);

    let p = &all[sel];
    let width = read_area.width.min(super::post::MEASURE);
    let mut lines = Vec::new();
    if !p.s("title").trim().is_empty() {
        lines.push(Line::from(Span::styled(
            p.s("title").trim().to_owned(),
            t.body.heading,
        )));
    }
    lines.push(Line::from(meta(&t, coll, p, now)));
    if !p.s("summary").trim().is_empty() {
        lines.push(Line::raw(""));
        lines.push(Line::from(Span::styled(
            p.s("summary").trim().to_owned(),
            t.muted.add_modifier(Modifier::ITALIC),
        )));
    }
    lines.push(Line::raw(""));
    if p.v.get("body").is_none() {
        lines.push(Line::from(Span::styled(
            "Fetching the page\u{2026}",
            t.muted,
        )));
    }
    let mime = match p.s("mimetype") {
        "" => "text/bbcode",
        m => m,
    };
    lines.extend(
        render(
            p.s("body"),
            mime,
            &Options {
                width: width.max(10),
                reveal: true,
                styles: &t.body,
                colors: app.color != solidified_render::ColorMode::None,
            },
        )
        .lines,
    );
    let counts: Vec<String> = [
        (t.body.icons.like, "like_count"),
        (t.body.icons.reply, "comment_count"),
    ]
    .iter()
    .filter_map(|(g, k)| {
        let n = p.v[k].as_i64().unwrap_or(0);
        (n > 0).then(|| format!("{g} {n}"))
    })
    .collect();
    if !counts.is_empty() {
        lines.push(Line::raw(""));
        lines.push(Line::from(Span::styled(counts.join("  "), t.muted)));
    }
    f.render_widget(
        Paragraph::new(lines)
            .style(t.base)
            .wrap(Wrap { trim: false })
            .scroll((scroll, 0)),
        Rect { width, ..read_area },
    );
}

/// `when · lock · Series #2 · categories  state`, defaults left out.
fn meta(
    t: &solidified_render::Theme,
    c: Coll,
    p: &Page,
    now: chrono::NaiveDateTime,
) -> Vec<Span<'static>> {
    let mut parts = vec![super::post::when(
        if c == Coll::Webpages && !p.s("edited").is_empty() {
            p.s("edited")
        } else {
            p.s("created")
        },
        now,
    )];
    if p.v["item_private"].as_i64().unwrap_or(0) > 0 {
        parts.push(t.body.icons.lock.into());
    }
    let g = &p.v[c.group()];
    if let Some(name) = g["name"].as_str() {
        parts.push(match g["order"].as_i64() {
            Some(o) if o > 0 => format!("{name} #{o}"),
            _ => name.to_owned(),
        });
    }
    if !p.s("pagelink").is_empty() {
        parts.push(format!("/{}", p.s("pagelink")));
    }
    let cats = p.strs("categories");
    if !cats.is_empty() {
        parts.push(cats.join(", "));
    }
    parts.retain(|p| !p.is_empty());
    let mut spans = Vec::new();
    for (i, s) in parts.into_iter().take(3).enumerate() {
        if i > 0 {
            spans.push(Span::styled(" · ", t.rule));
        }
        spans.push(Span::styled(s, t.muted));
    }
    if !p.note.is_empty() {
        let gap = if spans.is_empty() { "" } else { "  " };
        spans.push(Span::styled(
            format!("{gap}{}", p.note),
            t.warning.add_modifier(Modifier::ITALIC),
        ));
    }
    spans
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slots_and_matching() {
        assert_eq!(of_slot("articles:"), Some((Coll::Articles, "")));
        assert_eq!(of_slot("cards:abc"), Some((Coll::Cards, "abc")));
        assert_eq!(of_slot("note:abc"), None);
        assert_eq!(of_slot("articlesx:abc"), None);
        let p = Page {
            v: json!({"uuid": "u", "title": "Hello", "body": "x", "tags": ["Rust"], "mimetype": "text/markdown"}),
            note: "",
        };
        assert!(p.matches("hell") && p.matches("rust") && !p.matches("rus"));
        assert!(!p.editable());
        assert_eq!(of_slot("webpages:"), Some((Coll::Webpages, "")));
        assert_eq!(slug("  My  Home Page! "), "my-home-page");
        assert_eq!(slug("Über uns"), "über-uns");
    }
}
