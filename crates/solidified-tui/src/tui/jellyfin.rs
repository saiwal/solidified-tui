//! The Jellyfin page (the web's `jellyfin` module): browse the library, play
//! through the daemon's mpv (`crate::player`), see what plays with its cover,
//! the queue or lyrics. Library lists are hub docs under
//! `player::doc_account()` (keys `jf:<doc>`), fetched by the daemon on ask
//! (IPC `jf_fetch`); the player state arrives as `player` events.
//!
//! Also: favourites (`*`), instant mix (`i`), share as a post (`P`, the web's
//! wording from `share.tsx`), and who sees "now playing" on the profile (`A`,
//! outbox kind `np_audience`).

use anyhow::Result;
use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use ratatui::widgets::{ListState, Paragraph, Wrap};
use serde_json::{Value, json};
use solidified_api::jellyfin::{JfItem, JfLyric, TICKS_PER_SECOND};
use solidified_store::{Action, OutboxKind};

use super::{App, Daemon, Mode, edit_key, editor};
use crate::ipc;
use crate::player::{cover_key, doc_account};

const TABS: [(&str, &str); 6] = [
    ("albums", "Albums"),
    ("artists", "Artists"),
    ("playlists", "Playlists"),
    ("favorites", "Favourites"),
    ("movies", "Movies"),
    ("shows", "Shows"),
];

const AUDIENCES: [&str; 4] = ["off", "self", "connections", "public"];

/// Library documents older than this are fetched again when shown.
const STALE: i64 = 30 * 60;

#[derive(Debug, Clone, Default)]
pub struct Jf {
    tab: usize,
    /// Drilled-in lists over the tab: (doc, title, selection to return to).
    stack: Vec<(String, String, usize)>,
    sel: usize,
    /// The search being typed.
    input: Option<editor::Editor>,
    /// Lyrics instead of the queue beside the list.
    lyrics: bool,
}

impl Jf {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn typing(&self) -> bool {
        self.input.is_some()
    }

    /// The doc the list shows.
    pub fn doc(&self) -> String {
        self.stack
            .last()
            .map_or_else(|| TABS[self.tab].0.to_owned(), |s| s.0.clone())
    }

    fn push(&mut self, doc: String, title: String) {
        self.stack.push((doc, title, self.sel));
        self.sel = 0;
    }
}

/// A cached library doc (`None`: not fetched yet), with its age.
fn doc<T: serde::de::DeserializeOwned>(app: &App, name: &str) -> Option<(T, i64)> {
    let (v, age) = app
        .store
        .doc(&doc_account(), &format!("jf:{name}"))
        .ok()
        .flatten()?;
    Some((serde_json::from_str(&v).ok()?, age))
}

fn items(app: &App, name: &str) -> Option<Vec<JfItem>> {
    doc(app, name).map(|(v, _)| v)
}

/// Opens into a list rather than playing.
fn container(i: &JfItem) -> Option<&'static str> {
    Some(match i.kind.as_str() {
        "MusicArtist" => "artist",
        "MusicAlbum" => "album",
        "Playlist" => "playlist",
        "Series" => "series",
        _ => return None,
    })
}

fn clock(secs: f64) -> String {
    let s = secs.max(0.0) as u64;
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

/// The web's share wording (`share.tsx` statusText, `en/jellyfin.ts`).
pub fn share_text(t: &JfItem) -> String {
    let artist = t.artist_line();
    let by = |what: &str| {
        if artist.is_empty() {
            format!("Listening to {what}")
        } else {
            format!("Listening to {what} by {artist}")
        }
    };
    match t.kind.as_str() {
        "MusicAlbum" => format!("🎶 {} #NowPlaying", by(&t.name)),
        "Playlist" => format!("🎶 Listening to my playlist {} #NowPlaying", t.name),
        "MusicArtist" => format!("🎶 Listening to {} #NowPlaying", t.name),
        "Movie" => match t.production_year {
            Some(y) => format!("🎬 Watching {} ({y}) #NowWatching", t.name),
            None => format!("🎬 Watching {} #NowWatching", t.name),
        },
        "Series" => format!("📺 Watching {} #NowWatching", t.name),
        "Episode" => {
            let se = match (t.parent_index_number, t.index_number) {
                (Some(s), Some(e)) => format!(" S{s}E{e}"),
                _ => String::new(),
            };
            format!(
                "📺 Watching {}{se} – {} #NowWatching",
                t.series_name.as_deref().unwrap_or(""),
                t.name
            )
        }
        _ => {
            let album = t
                .album
                .as_ref()
                .map_or(String::new(), |a| format!(" ({a})"));
            format!("🎵 {}{album} #NowPlaying", by(&t.name))
        }
    }
}

/// The playing item, from the daemon's state.
fn playing(app: &App) -> Option<JfItem> {
    let p = &app.player;
    if p["active"] != true {
        return None;
    }
    let i = p["index"].as_u64()? as usize;
    serde_json::from_value(p["queue"].get(i)?.clone()).ok()
}

impl App {
    /// The profile's "now playing" audience, with a queued change over the cached one.
    fn np_audience(&self) -> Option<String> {
        let a = self.acct()?;
        let queued = self
            .store
            .outbox_open(a)
            .unwrap_or_default()
            .into_iter()
            .rfind(|r| r.kind == OutboxKind::NpAudience)
            .map(|r| r.body);
        queued.or_else(|| {
            let (v, _) = self.store.doc(a, "w:jf_np").ok().flatten()?;
            serde_json::from_str::<Value>(&v).ok()?["audience"]
                .as_str()
                .map(str::to_owned)
        })
    }

    fn jf_call(&mut self, op: &str, args: Value) {
        if !matches!(self.daemon, Daemon::Running { .. }) {
            self.notice =
                Some("The player runs in the daemon: start `solidified-tui daemon`.".into());
            return;
        }
        if let Err(e) = ipc::call_with(&self.socket, op, args) {
            self.notice = Some(format!("{e}"));
        }
    }

    /// Asks the daemon for what the page shows and lacks: the list, the
    /// selected entry's cover, the lyrics. At most every 5 s per doc.
    pub(super) fn jf_want(&mut self) {
        let Mode::Jellyfin(j) = &self.mode else {
            return;
        };
        if !matches!(self.daemon, Daemon::Running { .. }) || self.player["server"].is_null() {
            return;
        }
        let j = j.clone();
        let mut want: Vec<String> = Vec::new();
        let list = j.doc();
        if doc::<Value>(self, &list).is_none_or(|(_, age)| age > STALE) {
            want.push(list.clone());
        }
        let shown = items(self, &list).unwrap_or_default();
        let cur = playing(self);
        if self.picker.is_some() {
            for i in [shown.get(j.sel), cur.as_ref()].into_iter().flatten() {
                if let Some(id) = i.cover_id()
                    && !crate::media::path_for(&self.media_dir, &cover_key(id)).exists()
                {
                    want.push(format!("cover:{id}"));
                }
            }
        }
        if j.lyrics
            && let Some(c) = &cur
            && doc::<Value>(self, &format!("lyrics:{}", c.id)).is_none()
        {
            want.push(format!("lyrics:{}", c.id));
        }
        for d in want {
            let k = format!("jf:{d}");
            if self
                .asked
                .get(&k)
                .is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(5))
            {
                continue;
            }
            self.asked.insert(k, std::time::Instant::now());
            let _ = ipc::call_with(&self.socket, "jf_fetch", json!({ "doc": d }));
        }
    }

    /// Player keys that work on any page focus (Space, n, p, …); false: not one.
    fn jf_player_key(&mut self, key: KeyEvent) -> bool {
        let cmd = match key.code {
            KeyCode::Char(' ') => "toggle",
            KeyCode::Char('>') => "next",
            KeyCode::Char('<') => "prev",
            KeyCode::Char(']') => "fwd",
            KeyCode::Char('[') => "back",
            KeyCode::Char('+') | KeyCode::Char('=') => "vol+",
            KeyCode::Char('-') => "vol-",
            KeyCode::Char('x') => "stop",
            KeyCode::Char('*') => "fav",
            _ => return false,
        };
        self.jf_call("jf_ctl", json!({ "cmd": cmd }));
        true
    }

    pub(super) fn jellyfin_key(&mut self, key: KeyEvent) -> Result<bool> {
        let Mode::Jellyfin(j) = &self.mode else {
            return Ok(true);
        };
        let mut j = j.clone();
        let list = items(self, &j.doc()).unwrap_or_default();
        let last = list.len().saturating_sub(1);
        let sel = list.get(j.sel.min(last)).cloned();
        let mut leave = false;
        if let Some(ed) = &mut j.input {
            match key.code {
                KeyCode::Esc => j.input = None,
                KeyCode::Enter => {
                    let q = ed.text().trim().to_owned();
                    j.input = None;
                    if !q.is_empty() {
                        j.push(format!("search:{q}"), format!("\u{201c}{q}\u{201d}"));
                    }
                }
                _ => edit_key(ed, key),
            }
        } else if !self.jf_player_key(key) {
            match key.code {
                KeyCode::Char('q') => return Ok(false),
                KeyCode::Esc | KeyCode::Backspace => match j.stack.pop() {
                    Some((_, _, s)) => j.sel = s,
                    None if key.code == KeyCode::Esc => leave = true,
                    None => {}
                },
                KeyCode::Char('j') | KeyCode::Down => j.sel = (j.sel + 1).min(last),
                KeyCode::Char('k') | KeyCode::Up => j.sel = j.sel.saturating_sub(1),
                KeyCode::Char('g') | KeyCode::Home => j.sel = 0,
                KeyCode::Char('G') | KeyCode::End => j.sel = last,
                KeyCode::PageDown => j.sel = (j.sel + 10).min(last),
                KeyCode::PageUp => j.sel = j.sel.saturating_sub(10),
                KeyCode::Left | KeyCode::Right => {
                    let step = if key.code == KeyCode::Left {
                        TABS.len() - 1
                    } else {
                        1
                    };
                    j.tab = (j.tab + step) % TABS.len();
                    j.stack.clear();
                    j.sel = 0;
                }
                KeyCode::Char('/') => j.input = Some(editor::Editor::single_line("")),
                KeyCode::Char('l') => j.lyrics = !j.lyrics,
                KeyCode::Enter => {
                    if let Some(i) = sel {
                        match container(&i) {
                            Some(k) => j.push(format!("{k}:{}", i.id), i.name.clone()),
                            None => {
                                // Play the list's playable entries from this one.
                                let playable: Vec<&JfItem> =
                                    list.iter().filter(|x| container(x).is_none()).collect();
                                let index = playable.iter().position(|x| x.id == i.id).unwrap_or(0);
                                self.jf_call(
                                    "jf_play",
                                    json!({ "items": playable, "index": index }),
                                );
                            }
                        }
                    }
                }
                KeyCode::Char('i') => {
                    if let Some(i) = sel {
                        j.push(format!("mix:{}", i.id), format!("Mix from {}", i.name));
                    }
                }
                KeyCode::Char('s') => {
                    let d = j.doc();
                    let _ = self.store.forget_doc(&doc_account(), &format!("jf:{d}"));
                    self.asked.remove(&format!("jf:{d}"));
                }
                KeyCode::Char('P') => {
                    // What plays, else the selected entry (an album, a film…).
                    match playing(self).or(sel) {
                        Some(i) => self.share(&share_text(&i))?,
                        None => self.notice = Some("Nothing to share.".into()),
                    }
                }
                KeyCode::Char('A') => {
                    if self.acct().is_some() {
                        let cur = self.np_audience().unwrap_or_else(|| "off".into());
                        let i = AUDIENCES.iter().position(|a| *a == cur).unwrap_or(0);
                        let audience = AUDIENCES[(i + 1) % AUDIENCES.len()].to_owned();
                        self.notice = Some(format!("Now playing on your profile: {audience}"));
                        self.enqueue(Action::NpAudience { audience })?;
                    }
                }
                _ => {}
            }
        }
        if leave {
            self.mode = Mode::Feed;
            return Ok(true);
        }
        if let Mode::Jellyfin(m) = &mut self.mode {
            *m = j;
        }
        self.jf_want();
        Ok(true)
    }

    /// Opens the post composer with `text` added to the new-post draft.
    fn share(&mut self, text: &str) -> Result<()> {
        let Some(a) = self.acct().cloned() else {
            return Ok(());
        };
        let draft = self.store.draft(&a, "")?.unwrap_or_default();
        let body = if draft.trim().is_empty() {
            text.to_owned()
        } else {
            format!("{}\n{text}", draft.trim_end())
        };
        self.store.save_draft(&a, "", &body)?;
        self.compose(None)
    }
}

/// The page: the library list, and beside it what plays, then the queue or lyrics.
pub fn draw(f: &mut Frame, app: &mut App, area: Rect) {
    let t = app.theme.clone();
    let Mode::Jellyfin(j) = &app.mode else {
        return;
    };
    let j = j.clone();
    let focused = app.focus == super::Focus::Main;
    let b = super::draw::block(app, "Jellyfin", focused).style(t.base);
    let mut inner = b.inner(area);
    f.render_widget(b, area);
    let segs: Vec<String> = TABS.iter().map(|(_, l)| (*l).to_owned()).collect();
    let server = &app.player["server"];
    let note = match server["name"].as_str() {
        Some(n) => format!("{n} · {}", server["user"].as_str().unwrap_or("")),
        None => String::new(),
    };
    inner = super::draw::switcher(f, app, inner, &segs, j.tab, &note);

    if server.is_null() {
        let msg = if matches!(app.daemon, Daemon::Running { .. }) {
            "Not signed in. Run `solidified-tui jf login <server>` in a shell."
        } else {
            "The player runs in the daemon: start `solidified-tui daemon`."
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

    let [left, sep, right] = Layout::horizontal([
        Constraint::Percentage(55),
        Constraint::Length(3),
        Constraint::Fill(1),
    ])
    .areas(inner);
    let rule: Vec<Line> = (0..sep.height)
        .map(|_| Line::from(Span::styled(" │ ", t.rule)))
        .collect();
    f.render_widget(Paragraph::new(rule), sep);
    draw_list(f, app, &j, left);
    draw_player(f, app, &j, right);
}

fn draw_list(f: &mut Frame, app: &mut App, j: &Jf, mut area: Rect) {
    let t = app.theme.clone();
    // Breadcrumb while drilled in.
    if !j.stack.is_empty() || j.input.is_some() {
        let [top, _, rest] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Fill(1),
        ])
        .areas(area);
        area = rest;
        let line = if let Some(ed) = &j.input {
            let label = "Search: ";
            let mut ed = ed.clone();
            let (rows, cur) = ed.view(top.width.saturating_sub(12).max(2) as usize, 1);
            f.set_cursor_position((top.x + 2 + label.len() as u16 + cur.1 as u16, top.y));
            Line::from(vec![
                Span::raw("  "),
                Span::styled(label, t.muted),
                Span::styled(rows.into_iter().next().unwrap_or_default(), t.base),
            ])
        } else {
            let mut spans = vec![Span::raw("  "), Span::styled(TABS[j.tab].1, t.muted)];
            for (_, title, _) in &j.stack {
                spans.push(Span::styled(" › ", t.rule));
                spans.push(Span::styled(title.clone(), t.base));
            }
            Line::from(spans)
        };
        f.render_widget(line, top);
    }
    let Some(list) = items(app, &j.doc()) else {
        f.render_widget(
            Line::from(vec![Span::raw("  "), Span::styled("Loading…", t.muted)]),
            area,
        );
        return;
    };
    if list.is_empty() {
        f.render_widget(
            Line::from(vec![
                Span::raw("  "),
                Span::styled("Nothing here.", t.muted),
            ]),
            area,
        );
        return;
    }
    let cur = playing(app).map(|p| p.id);
    let rows: Vec<super::draw::GridRow> = list
        .iter()
        .map(|i| {
            let mut head = vec![];
            if cur.as_deref() == Some(i.id.as_str()) {
                head.push(Span::styled("▶ ", t.accent));
            }
            if let (Some(n), "Audio" | "Episode") = (i.index_number, i.kind.as_str()) {
                head.push(Span::styled(format!("{n:>2}. "), t.muted));
            }
            head.push(Span::styled(
                i.name.clone(),
                t.base.add_modifier(Modifier::BOLD),
            ));
            if i.is_favorite() {
                head.push(Span::styled(" ♥", t.accent));
            }
            let mut meta: Vec<String> = Vec::new();
            match i.kind.as_str() {
                "MusicAlbum" | "Audio" => {
                    let a = i.artist_line();
                    if !a.is_empty() {
                        meta.push(a);
                    }
                }
                "Episode" => meta.extend(i.series_name.clone()),
                "MusicArtist" | "Playlist" | "Series" | "Movie" => {}
                k => meta.push(k.to_owned()),
            }
            if let Some(y) = i.production_year
                && i.kind != "Audio"
            {
                meta.push(y.to_string());
            }
            if i.run_time_ticks.is_some() {
                meta.push(clock(i.seconds()));
            }
            if i.resume_at() > 0.0 {
                meta.push(format!("resume at {}", clock(i.resume_at())));
            }
            if let Some(n) = i.child_count.filter(|_| container(i).is_some()) {
                meta.push(format!("{n} items"));
            }
            let mut lines = vec![Line::from(head)];
            if !meta.is_empty() {
                lines.push(Line::from(Span::styled(meta.join(" · "), t.muted)));
            }
            super::draw::GridRow::new(lines)
        })
        .collect();
    let mut st = ListState::default();
    st.select(Some(j.sel.min(list.len() - 1)));
    super::draw::grid_list(f, app, area, rows, &mut st, false);
}

fn draw_player(f: &mut Frame, app: &mut App, j: &Jf, area: Rect) {
    let t = app.theme.clone();
    let p = app.player.clone();
    let mut lines: Vec<Line> = Vec::new();
    let cur = playing(app);
    let art = 12u16.min(area.height / 3);
    let [cover, info, rest] = Layout::vertical([
        Constraint::Length(if app.picker.is_some() && cur.is_some() {
            art
        } else {
            0
        }),
        Constraint::Length(5),
        Constraint::Fill(1),
    ])
    .areas(area);
    if let Some(id) = cur.as_ref().and_then(|c| c.cover_id())
        && app.picker.is_some()
    {
        let key = cover_key(id);
        if crate::media::path_for(&app.media_dir, &key).exists() {
            super::draw::draw_thumb(
                f,
                app,
                &key,
                Rect {
                    width: art * 2,
                    ..cover
                },
            );
        }
    }
    match &cur {
        None => lines.push(Line::from(Span::styled(
            "Nothing playing. Enter plays the selected entry.",
            t.muted,
        ))),
        Some(c) => {
            let mut head = vec![Span::styled(
                c.name.clone(),
                t.base.add_modifier(Modifier::BOLD),
            )];
            if c.is_favorite() {
                head.push(Span::styled(" ♥", t.accent));
            }
            lines.push(Line::from(head));
            let mut by = c.artist_line();
            if let Some(a) = &c.album {
                by = format!("{by} · {a}");
            }
            lines.push(Line::from(Span::styled(by, t.muted)));
            let (pos, dur) = (
                p["pos"].as_f64().unwrap_or(0.0),
                p["dur"].as_f64().unwrap_or(0.0),
            );
            let w = info.width.saturating_sub(14) as usize;
            let done = if dur > 0.0 {
                ((pos / dur) * w as f64) as usize
            } else {
                0
            }
            .min(w);
            lines.push(Line::from(vec![
                Span::styled(format!("{} ", clock(pos)), t.base),
                Span::styled("━".repeat(done), t.accent),
                Span::styled("─".repeat(w - done), t.rule),
                Span::styled(format!(" {}", clock(dur)), t.muted),
            ]));
            let state = if p["paused"] == true {
                "⏸ paused"
            } else {
                "▶ playing"
            };
            let mut status = vec![
                Span::styled(state, t.accent),
                Span::styled(
                    format!("  vol {}", p["volume"].as_f64().unwrap_or(100.0) as i64),
                    t.muted,
                ),
            ];
            if c.is_video() {
                status.push(Span::styled("  (in mpv's window)", t.muted));
            }
            lines.push(Line::from(status));
        }
    }
    if let Some(e) = p["error"].as_str() {
        lines.push(Line::from(Span::styled(e.to_owned(), t.warning)));
    }
    f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: true }), info);

    // The queue (or lyrics), below a rule.
    let mut below: Vec<Line> = vec![Line::from(Span::styled(
        if j.lyrics { "Lyrics" } else { "Queue" },
        t.muted.add_modifier(Modifier::BOLD),
    ))];
    let index = p["index"].as_u64().unwrap_or(0) as usize;
    if j.lyrics {
        let pos_ticks = (p["pos"].as_f64().unwrap_or(0.0) * TICKS_PER_SECOND) as i64;
        match cur
            .as_ref()
            .map(|c| doc::<Vec<JfLyric>>(app, &format!("lyrics:{}", c.id)))
        {
            None => below.push(Line::from(Span::styled("Nothing playing.", t.muted))),
            Some(None) => below.push(Line::from(Span::styled("Loading…", t.muted))),
            Some(Some((l, _))) if l.is_empty() => below.push(Line::from(Span::styled(
                "No lyrics for this track.",
                t.muted,
            ))),
            Some(Some((l, _))) => {
                // Synced lyrics: the current line bold, kept a third down.
                let now = l
                    .iter()
                    .rposition(|x| x.start.is_some_and(|s| s <= pos_ticks));
                let skip = now.map_or(0, |n| n.saturating_sub(rest.height as usize / 3));
                for (k, x) in l.iter().enumerate().skip(skip) {
                    let style = if Some(k) == now {
                        t.base.add_modifier(Modifier::BOLD)
                    } else {
                        t.muted
                    };
                    below.push(Line::from(Span::styled(x.text.clone(), style)));
                }
            }
        }
    } else {
        let queue = p["queue"].as_array().cloned().unwrap_or_default();
        if queue.is_empty() {
            below.push(Line::from(Span::styled("Empty.", t.muted)));
        }
        let skip = index.saturating_sub(2);
        for (k, q) in queue.iter().enumerate().skip(skip) {
            let name = q["Name"].as_str().unwrap_or("");
            let style = if k == index && p["active"] == true {
                t.accent.add_modifier(Modifier::BOLD)
            } else {
                t.base
            };
            let mark = if k == index { "▶ " } else { "  " };
            below.push(Line::from(vec![
                Span::styled(mark, t.accent),
                Span::styled(name.to_owned(), style),
            ]));
        }
    }
    let rest = Rect {
        y: rest.y + 1,
        height: rest.height.saturating_sub(1),
        ..rest
    };
    f.render_widget(Paragraph::new(below).wrap(Wrap { trim: true }), rest);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn share_wording_matches_the_web() {
        let track = JfItem {
            name: "Song".into(),
            kind: "Audio".into(),
            artists: vec!["A".into(), "B".into()],
            album: Some("LP".into()),
            ..Default::default()
        };
        assert_eq!(
            share_text(&track),
            "🎵 Listening to Song by A, B (LP) #NowPlaying"
        );
        let ep = JfItem {
            name: "Pilot".into(),
            kind: "Episode".into(),
            series_name: Some("Show".into()),
            parent_index_number: Some(1),
            index_number: Some(2),
            ..Default::default()
        };
        assert_eq!(
            share_text(&ep),
            "📺 Watching Show S1E2 – Pilot #NowWatching"
        );
        assert_eq!(clock(3725.0), "1:02:05");
        assert_eq!(clock(65.4), "1:05");
    }

    #[test]
    fn docs_and_drilling() {
        let mut j = Jf::new();
        assert_eq!(j.doc(), "albums");
        j.sel = 3;
        j.push("album:x".into(), "X".into());
        assert_eq!((j.doc().as_str(), j.sel), ("album:x", 0));
        assert_eq!(j.stack.pop().map(|s| s.2), Some(3));
    }
}
