//! Keys: every key press resolves to a named action (`list.down`,
//! `post.like`, `go.messenger`) through a stack of contexts, most specific
//! first: the focused window or widget, the page, shared traits (list, post,
//! reader, items, tabs), then `page` and `global`. The first context that
//! binds the key wins; the view handles the action, or `App::global_act`
//! does. Hints, the `?` help overlay and the palette are all built from this
//! map, so a rebinding shows everywhere.
//!
//! Text fields (`line`, `chat`, `composer`) take every plain key: there only
//! their own context and chords (Ctrl/Alt/F-keys) resolve, and the editing
//! chords (`EDITING`) always stay with the field.
//!
//! The defaults are the web's: `keys_gen.rs` is generated from the SPA's
//! `keymap.json` (`scripts/gen-keys.py`), action ids included — never
//! rename one. The keys a user changed in the web's Settings → Keyboard
//! (pconfig `spa/keymap`, synced) are laid over them; `keybinds.toml` over
//! both.
//!
//! Two-key sequences (`g n` go to Network, `g g` top) are typed as they are
//! on the web, and also work after the leader (Space by default), which adds
//! the terminal's own long tail (`␣ j p` play/pause); a plain leader is
//! ignored while typing.
//!
//! `keybinds.toml` beside `config.toml`, merged over the defaults and
//! re-read when it changes:
//!
//! ```toml
//! [leader]
//! key = "space"            # or "ctrl+b", ","
//! "g"   = "+Go"            # "+Label" names a group
//! "g m" = "go.messenger"   # space-separated characters
//!
//! [global]                 # a section per context (`solidified-tui keys`)
//! "alt+m" = "go.messenger"
//!
//! [post]
//! "f" = "post.like"
//! "l" = "none"             # unbind a default
//! ```

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::Result;
use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::ListState;
use ratatui::widgets::{Clear, Paragraph};
use solidified_render::builtin_names;

use super::keys_gen::{DEFAULTS, GROUPS, LABELS, SEQS};
use super::nav::{Module, Target};
use super::windows::{Popup, WinMode};
use super::{App, Focus};
use crate::config::FeedView;

const CTRL: KeyModifiers = KeyModifiers::CONTROL;
const ALT: KeyModifiers = KeyModifiers::ALT;
const SHIFT: KeyModifiers = KeyModifiers::SHIFT;

/// Where a binding applies. `App::contexts` builds the stack for the
/// current focus.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Ctx {
    Composer,
    Line,
    Chat,
    Window,
    Widget,
    Nav,
    Feed,
    Outbox,
    Notifications,
    Connections,
    Files,
    Calendar,
    Collection,
    Directory,
    Photos,
    Manage,
    Moderate,
    Jellyfin,
    Player,
    Matrix,
    Post,
    Items,
    Tabs,
    Reader,
    List,
    Page,
    Global,
}

const CTXS: [(Ctx, &str, &str); 27] = [
    (Ctx::Composer, "composer", "Composer"),
    (Ctx::Line, "line", "Text line"),
    (Ctx::Chat, "chat", "Chat line"),
    (Ctx::Window, "window", "Window"),
    (Ctx::Widget, "widget", "Widget"),
    (Ctx::Nav, "nav", "Nav"),
    (Ctx::Feed, "feed", "Feed"),
    (Ctx::Outbox, "outbox", "Outbox"),
    (Ctx::Notifications, "notifications", "Notifications"),
    (Ctx::Connections, "connections", "Connections"),
    (Ctx::Files, "files", "Files"),
    (Ctx::Calendar, "calendar", "Calendar"),
    (Ctx::Collection, "collection", "Articles, cards, webpages"),
    (Ctx::Directory, "directory", "Directory"),
    (Ctx::Photos, "photos", "Photos"),
    (Ctx::Manage, "manage", "Channels"),
    (Ctx::Moderate, "moderate", "Moderation"),
    (Ctx::Jellyfin, "jellyfin", "Jellyfin"),
    (Ctx::Player, "player", "Player"),
    (Ctx::Matrix, "matrix", "Matrix messages"),
    (Ctx::Post, "post", "Posts"),
    (Ctx::Items, "items", "Items"),
    (Ctx::Tabs, "tabs", "Header switcher"),
    (Ctx::Reader, "reader", "Reading pane"),
    (Ctx::List, "list", "Lists"),
    (Ctx::Page, "page", "Any page"),
    (Ctx::Global, "global", "Everywhere"),
];

impl Ctx {
    pub fn name(self) -> &'static str {
        CTXS.iter().find(|c| c.0 == self).map_or("", |c| c.1)
    }

    pub fn label(self) -> &'static str {
        CTXS.iter().find(|c| c.0 == self).map_or("", |c| c.2)
    }

    fn parse(s: &str) -> Option<Ctx> {
        CTXS.iter().find(|c| c.1 == s).map(|c| c.0)
    }

    /// A text field: plain keys are typed, not looked up elsewhere.
    pub fn is_text(self) -> bool {
        matches!(self, Ctx::Composer | Ctx::Line | Ctx::Chat)
    }
}

const PAGES: [(&str, Module); 26] = [
    ("go.network", Module::Network),
    ("go.messenger", Module::Direct),
    ("go.notifications", Module::Notifications),
    ("go.chat", Module::Chat),
    ("go.connections", Module::Connections),
    ("go.files", Module::Files),
    ("go.outbox", Module::Outbox),
    ("go.hq", Module::Hq),
    ("go.calendar", Module::Calendar),
    ("go.channel", Module::Channel),
    ("go.notepad", Module::Notepad),
    ("go.articles", Module::Articles),
    ("go.cards", Module::Cards),
    ("go.webpages", Module::Webpages),
    ("go.wiki", Module::Wiki),
    ("go.directory", Module::Directory),
    ("go.pubstream", Module::Pubstream),
    ("go.photos", Module::Photos),
    ("go.bookmarks", Module::Bookmarks),
    ("go.manage", Module::Manage),
    ("go.siteinfo", Module::Siteinfo),
    ("go.moderate", Module::Moderate),
    ("go.profile", Module::Profile),
    ("go.help", Module::Help),
    ("go.addressbook", Module::Addressbook),
    ("go.jellyfin", Module::Jellyfin),
];

/// Terminal-only actions the shared map doesn't name: (id, label).
const OWN: &[(&str, &str)] = &[("reload", "reload")];

/// `nav.tab` (1-9 in the shared map) is one action per digit here.
const NAV: [&str; 9] = [
    "nav.1", "nav.2", "nav.3", "nav.4", "nav.5", "nav.6", "nav.7", "nav.8", "nav.9",
];

/// After the leader, on top of every `SEQS` sequence ("␣ g n" = "g n"):
/// sequence (characters) → action or "+Group".
const LEADER: &[(&str, &str)] = &[
    ("j", "+Player"),
    ("jp", "player.toggle"),
    ("jn", "player.next"),
    ("jN", "player.previous"),
    ("jl", "player.forward"),
    ("jh", "player.back"),
    ("j+", "player.volume_up"),
    ("j-", "player.volume_down"),
    ("jm", "player.mute"),
    ("js", "player.stop"),
    ("jf", "player.fav"),
    ("c", "post.new"),
    ("s", "sync"),
    ("r", "reload"),
    ("k", "palette.toggle"),
    ("w", "window.restore"),
    ("?", "keys.sheet"),
    ("q", "quit"),
];

/// The terminal's ids before it took the shared map's: `keybinds.toml`
/// written for them keeps working.
const RENAMED: &[(&str, &str)] = &[
    ("help", "keys.sheet"),
    ("palette", "palette.toggle"),
    ("compose", "post.new"),
    ("open", "list.open"),
    ("search", "page.search"),
    ("list.down", "list.next"),
    ("list.up", "list.prev"),
    ("tab.next", "page.tab_next"),
    ("tab.prev", "page.tab_prev"),
    ("scroll.down", "reader.down"),
    ("scroll.up", "reader.up"),
    ("item.new", "page.primary"),
    ("notif.all_read", "notifications.read_all"),
    ("notif.web", "notifications.web"),
    ("conn.approve", "connections.approve"),
    ("conn.connect", "page.primary"),
    ("conn.menu", "item.menu"),
    ("cal.next", "calendar.next"),
    ("cal.prev", "calendar.previous"),
    ("cal.today", "calendar.today"),
    ("cal.task", "calendar.task"),
    ("coll.open", "collection.open"),
    ("mod.approve", "moderate.approve"),
    ("jf.mix", "jellyfin.mix"),
    ("jf.lyrics", "jellyfin.lyrics"),
    ("jf.share", "jellyfin.share"),
    ("jf.audience", "jellyfin.audience"),
    ("mx.reply", "messenger.reply"),
    ("mx.edit", "messenger.edit"),
    ("mx.react", "messenger.react"),
    ("mx.view", "messenger.view"),
    ("mx.type", "messenger.input"),
    ("compose.send", "composer.send"),
    ("compose.preview", "composer.preview"),
    ("compose.title", "composer.title"),
    ("compose.audience", "composer.audience"),
    ("compose.options", "composer.options"),
    ("player.fwd", "player.forward"),
    ("player.prev", "player.previous"),
    ("player.vol+", "player.volume_up"),
    ("player.vol-", "player.volume_down"),
];

/// Chords a text field keeps for editing (`edit_key`), whatever is bound.
const EDITING: [(KeyCode, KeyModifiers); 8] = [
    (KeyCode::Char('w'), CTRL),
    (KeyCode::Char('u'), CTRL),
    (KeyCode::Char('k'), CTRL),
    (KeyCode::Backspace, CTRL),
    (KeyCode::Left, CTRL),
    (KeyCode::Right, CTRL),
    (KeyCode::Home, CTRL),
    (KeyCode::End, CTRL),
];

/// The known action id (static), from a user's string (old ids too).
pub fn action(s: &str) -> Option<&'static str> {
    let s = RENAMED.iter().find(|r| r.0 == s).map_or(s, |r| r.1);
    LABELS
        .iter()
        .chain(OWN)
        .map(|a| a.0)
        .chain(NAV)
        .chain(PAGES.iter().map(|p| p.0))
        .find(|a| *a == s)
}

/// An action's label, lower case (hints use it).
pub fn label(id: &str) -> String {
    if let Some(p) = PAGES.iter().find(|p| p.0 == id) {
        return format!("go to {}", p.1.label());
    }
    if let Some(n) = id.strip_prefix("nav.") {
        return format!("nav entry {n}");
    }
    match LABELS.iter().chain(OWN).find(|a| a.0 == id) {
        Some((_, l)) => {
            let mut c = l.chars();
            c.next()
                .map_or_else(String::new, |f| f.to_lowercase().chain(c).collect())
        }
        None => id.to_owned(),
    }
}

/// A key with only the modifiers that matter (Shift lives in a char's case).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Key(KeyCode, KeyModifiers);

impl Key {
    pub fn of(ev: &KeyEvent) -> Key {
        let mut m = ev.modifiers & (CTRL | ALT | SHIFT);
        let code = match ev.code {
            KeyCode::Char(c) => {
                m.remove(SHIFT);
                KeyCode::Char(if m.contains(CTRL) {
                    c.to_ascii_lowercase()
                } else {
                    c
                })
            }
            KeyCode::BackTab => {
                m.remove(SHIFT);
                KeyCode::BackTab
            }
            c => c,
        };
        Key(code, m)
    }

    /// "j", "G", "ctrl+k", "alt+1", "shift+enter", "pagedown", "f5", "+".
    pub fn parse(s: &str) -> Option<Key> {
        let (mods, last) = if s == "+" {
            ("", "+")
        } else if s.len() > 1 && s.ends_with("++") {
            (&s[..s.len() - 2], "+")
        } else {
            match s.rfind('+') {
                Some(i) => (&s[..i], &s[i + 1..]),
                None => ("", s),
            }
        };
        let mut m = KeyModifiers::NONE;
        for t in mods.split('+').filter(|t| !t.is_empty()) {
            m |= match t.to_ascii_lowercase().as_str() {
                "ctrl" | "c" => CTRL,
                "alt" | "a" | "meta" => ALT,
                "shift" | "s" => SHIFT,
                _ => return None,
            };
        }
        let mut chars = last.chars();
        let code = match (chars.next(), chars.next()) {
            (Some(c), None) => {
                let c = if m.contains(SHIFT) {
                    c.to_ascii_uppercase()
                } else {
                    c
                };
                m.remove(SHIFT);
                KeyCode::Char(if m.contains(CTRL) {
                    c.to_ascii_lowercase()
                } else {
                    c
                })
            }
            _ => match last.to_ascii_lowercase().as_str() {
                "space" => KeyCode::Char(' '),
                "enter" | "return" => KeyCode::Enter,
                "esc" | "escape" => KeyCode::Esc,
                "tab" if m.contains(SHIFT) => {
                    m.remove(SHIFT);
                    KeyCode::BackTab
                }
                "tab" => KeyCode::Tab,
                "backtab" => KeyCode::BackTab,
                "backspace" => KeyCode::Backspace,
                "delete" | "del" => KeyCode::Delete,
                "insert" => KeyCode::Insert,
                "up" => KeyCode::Up,
                "down" => KeyCode::Down,
                "left" => KeyCode::Left,
                "right" => KeyCode::Right,
                "home" => KeyCode::Home,
                "end" => KeyCode::End,
                "pageup" | "pgup" => KeyCode::PageUp,
                "pagedown" | "pgdn" => KeyCode::PageDown,
                f => match f.strip_prefix('f').and_then(|n| n.parse::<u8>().ok()) {
                    Some(n @ 1..=24) => KeyCode::F(n),
                    _ => return None,
                },
            },
        };
        Some(Key(code, m))
    }

    /// Ctrl/Alt or an F-key: never typed text.
    fn chord(self) -> bool {
        self.1.intersects(CTRL | ALT) || matches!(self.0, KeyCode::F(_))
    }

    /// "j", "Ctrl+K", "Alt+1", "↓", "PgDn", "␣".
    pub fn label(self) -> String {
        let mut s = String::new();
        if self.1.contains(CTRL) {
            s.push_str("Ctrl+");
        }
        if self.1.contains(ALT) {
            s.push_str("Alt+");
        }
        if self.1.contains(SHIFT) {
            s.push_str("Shift+");
        }
        let name = match self.0 {
            KeyCode::Char(' ') if s.is_empty() => "␣".into(),
            KeyCode::Char(' ') => "Space".into(),
            KeyCode::Char(c) if !s.is_empty() => c.to_ascii_uppercase().to_string(),
            KeyCode::Char(c) => c.to_string(),
            KeyCode::Enter => "Enter".into(),
            KeyCode::Esc => "Esc".into(),
            KeyCode::Tab => "Tab".into(),
            KeyCode::BackTab => "S-Tab".into(),
            KeyCode::Backspace => "Bksp".into(),
            KeyCode::Delete => "Del".into(),
            KeyCode::Up => "↑".into(),
            KeyCode::Down => "↓".into(),
            KeyCode::Left => "←".into(),
            KeyCode::Right => "→".into(),
            KeyCode::Home => "Home".into(),
            KeyCode::End => "End".into(),
            KeyCode::PageUp => "PgUp".into(),
            KeyCode::PageDown => "PgDn".into(),
            KeyCode::F(n) => format!("F{n}"),
            other => format!("{other:?}"),
        };
        s + name.as_str()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Bind {
    Group(String),
    Do(&'static str),
}

#[derive(Debug, Clone)]
pub struct Keymap {
    leader: Key,
    seqs: BTreeMap<String, Bind>,
    binds: Vec<(Ctx, Key, &'static str)>,
    /// Keys that start a sequence without the leader ("g n").
    plain: Vec<char>,
    /// The file and its mtime when read (re-read when it changes).
    path: Option<PathBuf>,
    mtime: Option<SystemTime>,
    /// The hub's pconfig `spa/keymap`, as last synced.
    synced: Option<serde_json::Value>,
}

impl Default for Keymap {
    fn default() -> Self {
        Keymap::parse("").0
    }
}

impl Keymap {
    /// The defaults with `text` (a `keybinds.toml`) merged over them, and
    /// what in it was not understood.
    pub fn parse(text: &str) -> (Keymap, Vec<String>) {
        Keymap::parse_with(text, None)
    }

    /// The defaults, then `synced` (the keys the user changed in the web's
    /// Settings → Keyboard), then `text` (`keybinds.toml`): the file wins.
    pub fn parse_with(text: &str, synced: Option<&serde_json::Value>) -> (Keymap, Vec<String>) {
        let mut warn = Vec::new();
        let file: toml::Table = toml::from_str(text).unwrap_or_else(|e| {
            warn.push(e.message().to_owned());
            toml::Table::new()
        });
        let mut binds: Vec<(Ctx, Key, &'static str)> = DEFAULTS
            .iter()
            .flat_map(|(c, keys, a, _)| {
                keys.split_whitespace()
                    .map(move |k| (*c, Key::parse(k).expect("valid default key"), *a))
            })
            .collect();
        let mut leader = Key(KeyCode::Char(' '), KeyModifiers::NONE);
        let seq_bind = |v: &str| match v.strip_prefix('+') {
            Some(g) => Some(Bind::Group(g.to_owned())),
            None => action(v).map(Bind::Do),
        };
        let mut seqs: BTreeMap<String, Bind> = GROUPS
            .iter()
            .map(|(g, l)| ((*g).to_owned(), Bind::Group((*l).to_owned())))
            .chain(SEQS.iter().map(|(_, k, a)| ((*k).to_owned(), Bind::Do(a))))
            .chain(
                LEADER
                    .iter()
                    .map(|(k, v)| ((*k).to_owned(), seq_bind(v).expect("valid default"))),
            )
            .collect();
        let mut plain: Vec<char> = GROUPS.iter().filter_map(|g| g.0.chars().next()).collect();
        if let Some(v) = synced {
            apply_synced(&mut binds, &mut seqs, &mut plain, v);
        }
        for (section, table) in &file {
            let Some(table) = table.as_table() else {
                warn.push(format!("{section}: expected a [{section}] section"));
                continue;
            };
            if section == "leader" {
                for (k, v) in table {
                    let Some(v) = v.as_str() else {
                        warn.push(format!("[leader] {k}: expected a string"));
                        continue;
                    };
                    if k == "key" {
                        match Key::parse(v) {
                            Some(l) => leader = l,
                            None => warn.push(format!("[leader] key {v:?} isn't a key")),
                        }
                        continue;
                    }
                    let seq: String = k.split_whitespace().collect();
                    if seq.is_empty() || k.split_whitespace().any(|t| t.chars().count() != 1) {
                        warn.push(format!(
                            "[leader] {k:?}: use single characters split by spaces"
                        ));
                        continue;
                    }
                    if v == "none" {
                        seqs.retain(|x, _| !x.starts_with(seq.as_str()));
                        continue;
                    }
                    match seq_bind(v) {
                        Some(b) => {
                            // An action on a prefix: the keys under it can't be reached.
                            if matches!(b, Bind::Do(_)) {
                                seqs.retain(|x, _| x == &seq || !x.starts_with(seq.as_str()));
                            }
                            seqs.insert(seq, b);
                        }
                        None => warn.push(format!("[leader] {k} = {v:?}: unknown action")),
                    }
                }
                continue;
            }
            let Some(ctx) = Ctx::parse(section) else {
                warn.push(format!("[{section}]: unknown context"));
                continue;
            };
            for (k, v) in table {
                let Some(key) = Key::parse(k) else {
                    warn.push(format!("[{section}] {k:?} isn't a key"));
                    continue;
                };
                let v = v.as_str().unwrap_or("");
                let act = if v == "none" { None } else { action(v) };
                if v != "none" && act.is_none() {
                    warn.push(format!("[{section}] {k} = {v:?}: unknown action"));
                    continue;
                }
                binds.retain(|b| !(b.0 == ctx && b.1 == key));
                if let Some(a) = act {
                    binds.push((ctx, key, a));
                }
            }
        }
        // A sequence under an action on a shorter one can't be reached.
        let actions: Vec<String> = seqs
            .iter()
            .filter(|(_, b)| matches!(b, Bind::Do(_)))
            .map(|(k, _)| k.clone())
            .collect();
        seqs.retain(|x, _| {
            let hidden = actions.iter().any(|a| x != a && x.starts_with(a.as_str()));
            if hidden {
                warn.push(format!(
                    "[leader] {x}: hidden by an action on a shorter key"
                ));
            }
            !hidden
        });
        let km = Keymap {
            leader,
            seqs,
            binds,
            plain,
            path: None,
            mtime: None,
            synced: None,
        };
        (km, warn)
    }

    /// `keybinds.toml` beside `config` (missing: the defaults).
    pub fn load(config: Option<&Path>) -> (Keymap, Vec<String>) {
        let mut k = Keymap {
            path: config.map(|c| c.with_file_name("keybinds.toml")),
            ..Keymap::default()
        };
        let w = k.rebuild();
        (k, w)
    }

    /// Reads `keybinds.toml` again over the defaults and the synced keys.
    fn rebuild(&mut self) -> Vec<String> {
        let synced = self.synced.take();
        let path = self.path.take();
        let mtime = path
            .as_ref()
            .and_then(|p| std::fs::metadata(p).and_then(|m| m.modified()).ok());
        let read = path.as_ref().map(std::fs::read_to_string);
        let (k, w) = match (&path, read) {
            (Some(p), Some(Ok(t))) => {
                let (k, w) = Keymap::parse_with(&t, synced.as_ref());
                let w = w
                    .into_iter()
                    .map(|w| format!("{}: {w}", p.display()))
                    .collect();
                (k, w)
            }
            (Some(p), Some(Err(e))) if e.kind() != std::io::ErrorKind::NotFound => (
                Keymap::parse_with("", synced.as_ref()).0,
                vec![format!("{}: {e}", p.display())],
            ),
            _ => Keymap::parse_with("", synced.as_ref()),
        };
        *self = Keymap {
            path,
            mtime,
            synced,
            ..k
        };
        w
    }

    /// Re-reads the file when it changed since. `Some(warnings)` when it did.
    pub fn reload_if_changed(&mut self) -> Option<Vec<String>> {
        let path = self.path.as_ref()?;
        let now = std::fs::metadata(path).and_then(|m| m.modified()).ok();
        if now == self.mtime {
            return None;
        }
        Some(self.rebuild())
    }

    /// The hub's pconfig `spa/keymap` (synced with the other hub documents):
    /// rebuilds the map when it changed. `Some(warnings)` when it did.
    pub fn set_synced(&mut self, v: Option<serde_json::Value>) -> Option<Vec<String>> {
        if v == self.synced {
            return None;
        }
        self.synced = v;
        Some(self.rebuild())
    }

    /// `ev` starts a plain sequence ("g n") here: called when nothing in the
    /// stack binds it.
    pub fn starts_seq(&self, ev: &KeyEvent) -> Option<char> {
        let key = Key::of(ev);
        match key.0 {
            KeyCode::Char(c)
                if key.1.is_empty()
                    && self.plain.contains(&c)
                    && matches!(self.seqs.get(c.to_string().as_str()), Some(Bind::Group(_))) =>
            {
                Some(c)
            }
            _ => None,
        }
    }

    /// The action `key` means in `stack` (most specific context first).
    /// While a text field leads the stack, plain keys only resolve in text
    /// contexts and the editing chords not at all.
    pub fn resolve(&self, stack: &[Ctx], ev: &KeyEvent) -> Option<&'static str> {
        let key = Key::of(ev);
        let typing = stack.first().is_some_and(|c| c.is_text());
        if typing && EDITING.contains(&(key.0, key.1)) {
            return None;
        }
        stack
            .iter()
            .filter(|c| !typing || key.chord() || c.is_text())
            .find_map(|c| self.binds.iter().find(|b| b.0 == *c && b.1 == key))
            .map(|b| b.2)
    }

    /// The first key for `act` in `stack`, as shown in hints.
    pub fn key_for(&self, stack: &[Ctx], act: &str) -> Option<String> {
        stack.iter().find_map(|c| {
            self.binds
                .iter()
                .find(|b| b.0 == *c && b.2 == act && self.resolves_to(stack, b.1, *c))
                .map(|b| b.1.label())
        })
    }

    /// `key` in `ctx` isn't shadowed by an earlier context of `stack`.
    fn resolves_to(&self, stack: &[Ctx], key: Key, ctx: Ctx) -> bool {
        stack
            .iter()
            .take_while(|c| **c != ctx)
            .all(|c| !self.binds.iter().any(|b| b.0 == *c && b.1 == key))
    }

    /// One context's bindings, grouped by action: (keys, action, shadowed).
    pub fn listing(&self, stack: &[Ctx], ctx: Ctx) -> Vec<(String, &'static str, bool)> {
        let mut out: Vec<(String, &'static str, bool)> = Vec::new();
        for b in self.binds.iter().filter(|b| b.0 == ctx) {
            let shadowed = !self.resolves_to(stack, b.1, ctx);
            match out.iter_mut().find(|o| o.1 == b.2) {
                Some(o) => {
                    o.0.push(' ');
                    o.0.push_str(&b.1.label());
                    o.2 &= shadowed;
                }
                None => out.push((b.1.label(), b.2, shadowed)),
            }
        }
        out
    }

    pub fn is_leader(&self, ev: &KeyEvent) -> bool {
        Key::of(ev) == self.leader
    }

    /// The leader has Ctrl/Alt, so it can't be typed text.
    pub fn leader_chord(&self) -> bool {
        self.leader.chord()
    }

    pub fn leader_label(&self) -> String {
        self.leader.label()
    }

    pub fn get(&self, seq: &str) -> Option<&Bind> {
        self.seqs.get(seq)
    }

    /// The keys that may follow `prefix`: (key, label, is a group).
    pub fn next(&self, prefix: &str) -> Vec<(char, String, bool)> {
        let mut out: BTreeMap<(char, char), (char, String, bool)> = BTreeMap::new();
        for (k, b) in self.seqs.range(prefix.to_owned()..) {
            let Some(rest) = k.strip_prefix(prefix) else {
                break;
            };
            let mut chars = rest.chars();
            let Some(c) = chars.next() else { continue };
            let sort = (c.to_ascii_lowercase(), c);
            if chars.next().is_none() {
                let entry = match b {
                    Bind::Group(g) => (c, g.clone(), true),
                    Bind::Do(d) => (c, label(d), false),
                };
                out.insert(sort, entry);
            } else {
                out.entry(sort).or_insert((c, "…".into(), true));
            }
        }
        out.into_values().collect()
    }

    fn group_label(&self, seq: &str) -> String {
        match self.seqs.get(seq) {
            Some(Bind::Group(g)) => g.clone(),
            _ => String::new(),
        }
    }

    /// What the palette offers here: the actions bound in `stack`, then
    /// every action that works anywhere (bound or not), with their keys.
    pub fn palette_actions(&self, stack: &[Ctx]) -> Vec<(&'static str, String)> {
        let mut out: Vec<(&'static str, String)> = Vec::new();
        for ctx in stack {
            for (keys, act, shadowed) in self.listing(stack, *ctx) {
                if !shadowed && !out.iter().any(|o| o.0 == act) {
                    out.push((act, keys));
                }
            }
        }
        // Bound everywhere or by sequence (not the list's "g g").
        let anywhere = DEFAULTS
            .iter()
            .filter(|d| d.0 == Ctx::Global && d.2 != "back")
            .map(|d| d.2)
            .chain(OWN.iter().map(|a| a.0))
            .chain(PAGES.iter().map(|p| p.0))
            .chain(SEQS.iter().filter(|s| s.0 == Ctx::Global).map(|s| s.2));
        for act in anywhere {
            if !out.iter().any(|o| o.0 == act) {
                let seq = self.seqs.iter().find(|(_, b)| **b == Bind::Do(act));
                let keys = seq.map_or_else(String::new, |(s, _)| {
                    let k: Vec<String> = s.chars().map(String::from).collect();
                    format!("{} {}", self.leader.label(), k.join(" "))
                });
                out.push((act, keys));
            }
        }
        out.retain(|o| !matches!(o.0, "quit" | "palette.toggle"));
        out
    }

    /// Every context with its bindings, then the leader sequences: for
    /// `solidified-tui keys`.
    pub fn dump(&self) -> String {
        let mut s = String::new();
        for (ctx, name, title) in CTXS {
            s.push_str(&format!("[{name}]  # {title}\n"));
            for (keys, act, _) in self.listing(&[ctx], ctx) {
                s.push_str(&format!("  {keys:<22} {act:<20} {}\n", label(act)));
            }
            s.push('\n');
        }
        s.push_str(&format!("[leader]  key = {}\n", self.leader.label()));
        for (seq, b) in &self.seqs {
            let keys: Vec<String> = seq.chars().map(String::from).collect();
            let what = match b {
                Bind::Group(g) => format!("+{g}"),
                Bind::Do(a) => format!("{a:<20} {}", label(a)),
            };
            s.push_str(&format!("  {:<22} {what}\n", keys.join(" ")));
        }
        s
    }
}

/// The keys a user changed on the web (pconfig `spa/keymap`,
/// `{version, enabled, keys: {action: key}}`, only differences): each takes
/// the place of the action's shared key — terminal alternatives (arrows,
/// F-keys) stay — and `""` unbinds it. `enabled: false` is the web's answer
/// to browser and screen-reader clashes, so the terminal keeps its keys.
fn apply_synced(
    binds: &mut Vec<(Ctx, Key, &'static str)>,
    seqs: &mut BTreeMap<String, Bind>,
    plain: &mut Vec<char>,
    v: &serde_json::Value,
) {
    // pconfig values arrive as JSON text.
    let v = match v {
        serde_json::Value::String(t) => serde_json::from_str(t).unwrap_or_default(),
        v => v.clone(),
    };
    let Some(keys) = v["keys"].as_object() else {
        return;
    };
    for (id, k) in keys {
        let (Some(act), Some(k)) = (action(id), k.as_str()) else {
            continue; // web-only, or not a key
        };
        if act == "nav.tab" {
            if k.is_empty() {
                binds.retain(|b| !(b.0 == Ctx::Global && NAV.contains(&b.2)));
            }
            continue; // 1-9 can be switched off, not moved
        }
        let shared = || DEFAULTS.iter().filter(move |d| d.2 == act && d.3);
        let ctxs: Vec<Ctx> = shared()
            .map(|d| d.0)
            .chain(SEQS.iter().filter(|s| s.2 == act).map(|s| s.0))
            .collect();
        for d in shared() {
            if let Some(first) = d.1.split_whitespace().next().and_then(Key::parse) {
                binds.retain(|b| !(b.0 == d.0 && b.1 == first && b.2 == act));
            }
        }
        seqs.retain(|_, b| *b != Bind::Do(act));
        let steps: Vec<&str> = k.split(' ').collect();
        match steps[..] {
            [""] => {}
            [a, b] if a.chars().count() == 1 && b.chars().count() == 1 => {
                if !seqs.contains_key(a) {
                    seqs.insert(a.to_owned(), Bind::Group("…".into()));
                }
                plain.extend(a.chars());
                seqs.insert(format!("{a}{b}"), Bind::Do(act));
            }
            [one] => {
                if let Some(key) = Key::parse(&one.replace("mod+", "ctrl+")) {
                    for c in ctxs {
                        binds.retain(|b| !(b.0 == c && b.1 == key));
                        binds.push((c, key, act));
                    }
                }
            }
            _ => {}
        }
    }
}

impl App {
    /// The hint line: each action's first key here, then its label.
    pub(super) fn hint(&self, acts: &[&str]) -> String {
        let parts: Vec<String> = self
            .hint_pairs(acts)
            .into_iter()
            .map(|(k, l)| format!("{k} {l}"))
            .collect();
        parts.join("  ")
    }

    /// (key, label) for each bound action, for the styled hint bar.
    pub(super) fn hint_pairs(&self, acts: &[&str]) -> Vec<(String, String)> {
        let stack = self.contexts();
        acts.iter()
            .filter_map(|a| Some((self.keymap.key_for(&stack, a)?, label(a))))
            .collect()
    }

    /// Keys while the which-key popup is open. Returns false to quit.
    pub(super) fn leader_key(&mut self, key: KeyEvent) -> Result<bool> {
        let Some(Popup::Leader(mut seq, plain)) = self.popup.take() else {
            return Ok(true);
        };
        if self.keymap.is_leader(&key) {
            return Ok(true); // the leader again closes it
        }
        match key.code {
            KeyCode::Esc => {}
            KeyCode::Backspace if !seq.is_empty() => {
                seq.pop();
                if !(plain && seq.is_empty()) {
                    self.popup = Some(Popup::Leader(seq, plain));
                }
            }
            KeyCode::Char(c) => {
                seq.push(c);
                match self.keymap.get(&seq).cloned() {
                    // The view first: "g g" is the list's top.
                    Some(Bind::Do(act)) => return self.dispatch(act),
                    _ if !self.keymap.next(&seq).is_empty() => {
                        self.popup = Some(Popup::Leader(seq, plain));
                    }
                    _ => {
                        let mut shown: Vec<String> = seq.chars().map(String::from).collect();
                        if !plain {
                            shown.insert(0, self.keymap.leader_label());
                        }
                        self.notice = Some(format!("{}: not bound", shown.join(" ")));
                    }
                }
            }
            _ => self.popup = Some(Popup::Leader(seq, plain)),
        }
        Ok(true)
    }

    /// Keys while the help overlay is open.
    pub(super) fn help_key(&mut self, key: KeyEvent) {
        let Some(Popup::Help { scroll, .. }) = &mut self.popup else {
            return;
        };
        match key.code {
            KeyCode::Char('j') | KeyCode::Down => *scroll = scroll.saturating_add(1),
            KeyCode::Char('k') | KeyCode::Up => *scroll = scroll.saturating_sub(1),
            KeyCode::PageDown | KeyCode::Char(' ') => *scroll = scroll.saturating_add(10),
            KeyCode::PageUp => *scroll = scroll.saturating_sub(10),
            KeyCode::Char('g') | KeyCode::Home => *scroll = 0,
            _ => self.popup = None,
        }
    }

    /// Runs an action nothing more specific took. Returns false to quit.
    pub(super) fn global_act(&mut self, act: &str) -> Result<bool> {
        if let Some((_, m)) = PAGES.iter().find(|p| p.0 == act) {
            let m = *m;
            let listed = self
                .nav_entries()
                .iter()
                .any(|e| e.target == Target::Module(m));
            // Channels is reached by key or palette only, as on the web.
            if !listed
                && !matches!(
                    m,
                    Module::Files
                        | Module::Manage
                        | Module::Siteinfo
                        | Module::Profile
                        | Module::Help
                )
            {
                self.notice = Some(format!(
                    "{} isn't in your nav (not installed or switched off on the hub).",
                    m.label()
                ));
                return Ok(true);
            }
            self.uncover();
            self.notice = None;
            self.focus = Focus::Main;
            self.open_module(m)?;
            return Ok(true);
        }
        if let Some(cmd) = act.strip_prefix("player.") {
            // The daemon's command names (`player.rs`).
            let cmd = match cmd {
                "forward" => "fwd",
                "previous" => "prev",
                "volume_up" => "vol+",
                "volume_down" => "vol-",
                c => c,
            };
            self.jf_call("jf_ctl", serde_json::json!({ "cmd": cmd }));
            return Ok(true);
        }
        if let Some(n) = act.strip_prefix("nav.") {
            let n: usize = n.parse().unwrap_or(0);
            match self
                .nav_entries()
                .get(n.wrapping_sub(1))
                .map(|e| e.target.clone())
            {
                Some(t) => self.open_target(t)?,
                None => self.notice = Some(format!("No nav entry {n}.")),
            }
            return Ok(true);
        }
        match act {
            "go.matrix" if !self.matrix_on => {
                self.notice = Some("Matrix is off (web Settings → Integrations).".into());
            }
            "go.matrix" => {
                self.uncover();
                self.focus = Focus::Main;
                if !matches!(self.mode, super::Mode::Matrix(_)) {
                    self.open_module(Module::Direct)?;
                    self.open_matrix();
                }
            }
            "quit" => return Ok(false),
            "keys.sheet" => {
                let ctxs = self.contexts();
                self.popup = Some(Popup::Help { ctxs, scroll: 0 });
            }
            "palette.toggle" => self.open_palette(),
            "sync" => self.sync_now(),
            "reload" => self.reload()?,
            "post.new" => self.new_post()?,
            "page.search" => self.notice = Some("Nothing to search on this page.".into()),
            "theme.next" => {
                let names = builtin_names();
                let i = names
                    .iter()
                    .position(|n| *n == self.theme.id)
                    .map_or(0, |i| i + 1);
                let next = names[i % names.len()].clone();
                self.set_theme(&next);
            }
            "view.toggle" => {
                self.view = match self.view {
                    FeedView::Cards => FeedView::List,
                    FeedView::List => FeedView::Cards,
                };
                let (name, key) = match self.view {
                    FeedView::Cards => ("Card", "cards"),
                    FeedView::List => ("List", "list"),
                };
                self.notice = Some(format!(
                    "{name} view ([ui] view = \"{key}\" in config.toml to keep it)"
                ));
            }
            "sort.next" => {
                self.sort = self.sort.next();
                self.list.select(Some(0));
                self.reload()?;
                self.notice = Some(format!(
                    "Sorted by {} ([ui] sort = \"{}\" in config.toml to keep it)",
                    self.sort.label(),
                    self.sort.name()
                ));
            }
            "layout.edit" => {
                let mut list = ListState::default();
                list.select(Some(0));
                self.popup = Some(Popup::Layout { list, adding: None });
            }
            "account.next" if self.accounts.len() < 2 => {
                self.notice = Some("Only one account is signed in.".into());
            }
            "account.next" => {
                self.current = (self.current + 1) % self.accounts.len();
                self.list.select(Some(0));
                self.reload()?;
            }
            "window.restore" => {
                if !self.restore_newest() {
                    self.notice = Some("No minimised window.".into());
                }
            }
            "focus.next" | "focus.prev" => self.cycle_focus(act == "focus.next"),
            "focus.left" | "focus.right" => self.focus_side(act == "focus.right"),
            "history.back" | "history.forward" => self.history(act == "history.back")?,
            // Back with nothing left to close: the section list, then the nav.
            "back" if self.focus == Focus::Main && !self.sections().is_empty() => {
                self.set_focus(Focus::Sections)
            }
            "back" if self.focus != Focus::Nav => self.focus = Focus::Nav,
            _ => {}
        }
        Ok(true)
    }

    /// The contexts keys resolve in now, most specific first.
    pub(super) fn contexts(&self) -> Vec<Ctx> {
        use super::Mode;
        use Ctx::*;
        let mut s = if let Some(i) = self.active_win() {
            if self.windows[i].typing() {
                vec![Composer, Window]
            } else {
                vec![Window, Post, Reader, List, Page]
            }
        } else {
            match self.focus {
                Focus::Nav | Focus::Sections => vec![Nav, List, Page],
                Focus::Widget(_) => vec![Widget, List, Page],
                Focus::Main | Focus::Window(_) if self.search_input.is_some() => vec![Line],
                Focus::Main | Focus::Window(_) => match &self.mode {
                    Mode::Feed => {
                        let mut v = vec![Feed, Post, Reader];
                        if self.stream == "direct" && self.matrix_on {
                            v.push(Tabs);
                        }
                        v.extend([List, Page]);
                        v
                    }
                    Mode::Outbox { .. } => vec![Outbox, List, Page],
                    Mode::Notifications { .. } => vec![Notifications, List, Page],
                    Mode::Chat { .. } => vec![Items, List, Page],
                    Mode::ChatRoom { .. } => vec![Chat],
                    Mode::Connections { input: Some(_), .. } => vec![Line],
                    Mode::Connections { .. } => vec![Connections, Items, Tabs, List, Page],
                    Mode::Files { .. } => vec![Files, List, Page],
                    Mode::Widgets(_) => vec![Page],
                    Mode::Calendar(_) => vec![Calendar, Items, List, Page],
                    Mode::Notepad { .. } => vec![Items, List, Page],
                    Mode::Collection { .. } => vec![Collection, Items, Reader, List, Page],
                    Mode::Wiki(v) if v.input.is_some() => vec![Line],
                    Mode::Wiki(_) => vec![Items, Reader, List, Page],
                    Mode::Directory(d) if d.input.is_some() => vec![Line],
                    Mode::Directory(_) => vec![Directory, Tabs, List, Page],
                    Mode::Photos(p) if p.input.is_some() => vec![Line],
                    Mode::Photos(_) => vec![Photos, Items, List, Page],
                    Mode::Bookmarks(b) if b.input.is_some() => vec![Line],
                    Mode::Bookmarks(_) => vec![Items, List, Page],
                    Mode::Manage(_) => vec![Manage, Items, List, Page],
                    Mode::Moderate(_) => vec![Moderate, Items, List, Page],
                    Mode::Help(_) => vec![Reader, List, Page],
                    Mode::Jellyfin(j) if j.typing() => vec![Line],
                    Mode::Jellyfin(_) => vec![Jellyfin, Player, Tabs, List, Page],
                    Mode::Sheet(_) => vec![Items, List, Page],
                    Mode::Matrix(m) if m.typing() => vec![Chat],
                    Mode::Matrix(m) if m.room().is_some() => vec![Matrix, List, Page],
                    Mode::Matrix(_) => vec![Tabs, List, Page],
                },
            }
        };
        // The player keys work on every page while something is loaded.
        if self.player["active"] == true && !s.contains(&Player) && !s[0].is_text() {
            s.push(Player);
        }
        s.push(Global);
        s
    }

    /// Any text field has the keys.
    pub(super) fn typing_any(&self) -> bool {
        self.contexts()[0].is_text()
    }

    pub(super) fn set_focus(&mut self, f: Focus) {
        self.focus = f;
        if f == Focus::Sections {
            let here = self.section_here();
            if let Some(i) = self.sections().iter().position(|s| Some(s.key) == here) {
                self.sec_sel = i;
            }
        }
        if f == Focus::Nav {
            // Start on the current view's entry.
            let m = self.module();
            if let Some(i) = self
                .nav_entries()
                .iter()
                .position(|e| e.target == Target::Module(m))
            {
                self.nav_sel = i;
            }
        }
    }

    /// Tab order: nav, widgets, the view, docked windows. A modal or page
    /// window keeps the focus.
    fn cycle_focus(&mut self, forward: bool) {
        if let Some(i) = self.active_win()
            && self.windows[i].mode != WinMode::Dock
        {
            return;
        }
        let order = self.focus_order();
        let n = order.len();
        let i = order.iter().position(|f| *f == self.focus).unwrap_or(0);
        self.set_focus(
            order[if forward {
                (i + 1) % n
            } else {
                (i + n - 1) % n
            }],
        );
    }

    /// Alt+h / Alt+l: the column to the left or right (nav, page, widgets).
    fn focus_side(&mut self, right: bool) {
        if let Some(i) = self.active_win()
            && self.windows[i].mode != WinMode::Dock
        {
            return;
        }
        // The section list sits between the nav and the page.
        match (self.focus, right) {
            (Focus::Main, false) if !self.sections().is_empty() => {
                return self.set_focus(Focus::Sections);
            }
            (Focus::Sections, true) => return self.set_focus(Focus::Main),
            _ => {}
        }
        let p = self.page();
        let col = |f: Focus| -> usize {
            match f {
                Focus::Nav => 0,
                Focus::Widget(id) if p.left_bottom.iter().any(|w| w.wkey() == id) => 0,
                Focus::Widget(id) if p.right.iter().any(|w| w.wkey() == id) => 2,
                _ => 1,
            }
        };
        let want = if right {
            (col(self.focus) + 1).min(2)
        } else {
            col(self.focus).saturating_sub(1)
        };
        let order = self.focus_order();
        let target = if want == 1 && order.contains(&Focus::Main) {
            Some(Focus::Main)
        } else if want == 0 {
            Some(Focus::Nav)
        } else {
            order.iter().copied().find(|f| col(*f) == want)
        };
        if let Some(t) = target {
            self.set_focus(t);
        }
    }

    /// Alt+← / Alt+→: the page before or after in this session.
    fn history(&mut self, back: bool) -> Result<()> {
        let to = if back {
            self.back_hist.pop()
        } else {
            self.fwd_hist.pop()
        };
        let Some(m) = to else {
            self.notice = Some(if back {
                "No earlier page.".into()
            } else {
                "No later page.".into()
            });
            return Ok(());
        };
        let cur = self.module();
        if back {
            self.fwd_hist.push(cur);
        } else {
            self.back_hist.push(cur);
        }
        self.uncover();
        self.focus = Focus::Main;
        self.hist_walk = true;
        let r = self.open_module(m);
        self.hist_walk = false;
        r
    }

    /// A nav entry: its view, or the web for one the terminal hasn't.
    pub(super) fn open_target(&mut self, t: Target) -> Result<()> {
        match t {
            Target::Module(m) => {
                self.uncover();
                self.notice = None;
                self.focus = Focus::Main;
                self.open_module(m)?;
            }
            Target::Web(url) => {
                self.notice = Some(match super::open_url(&url) {
                    Ok(()) => format!("Opened {url} (no terminal view for it)"),
                    Err(e) => format!("Couldn't open {url}: {e}"),
                });
            }
        }
        Ok(())
    }

    /// Going to a page: modal and page windows are minimised so it shows.
    fn uncover(&mut self) {
        for i in 0..self.windows.len() {
            if matches!(self.windows[i].mode, WinMode::Modal | WinMode::Page) {
                self.minimise(i);
            }
        }
    }
}

/// The which-key popup: docked at the bottom, the keys that may follow in columns.
pub fn draw(f: &mut Frame, app: &App, body: Rect) {
    let Some(Popup::Leader(seq, plain)) = &app.popup else {
        return;
    };
    let t = &app.theme;
    let next = app.keymap.next(seq);
    let cell = next
        .iter()
        .map(|(_, l, g)| l.chars().count() + if *g { 6 } else { 5 })
        .max()
        .unwrap_or(10)
        .max(16) as u16;
    let inner_w = body.width.saturating_sub(4).max(1);
    let cols = (inner_w / cell).max(1) as usize;
    let rows = next.len().div_ceil(cols).max(1);
    let h = (rows as u16 + 2).min(body.height);
    let area = Rect {
        x: body.x,
        y: body.y + body.height - h,
        width: body.width,
        height: h,
    };
    let mut title = if *plain {
        String::new()
    } else {
        app.keymap.leader_label()
    };
    for c in seq.chars() {
        if !title.is_empty() {
            title.push(' ');
        }
        title.push(c);
    }
    let group = app.keymap.group_label(seq);
    if !group.is_empty() {
        title = format!("{title}  {group}");
    }
    f.render_widget(Clear, area);
    let block = super::draw::popup(app, title);
    let inner = block.inner(area);
    f.render_widget(block, area);
    let lines: Vec<Line> = (0..rows)
        .map(|r| {
            let mut spans = vec![Span::raw(" ")];
            for (c, label, g) in next.iter().skip(r).step_by(rows) {
                let text = if *g {
                    format!("+{label}")
                } else {
                    label.clone()
                };
                let pad = (cell as usize).saturating_sub(text.chars().count() + 3);
                spans.push(Span::styled(format!("{c}"), t.accent));
                spans.push(Span::raw("  "));
                spans.push(Span::styled(text, if *g { t.title } else { t.base }));
                spans.push(Span::raw(" ".repeat(pad)));
            }
            Line::from(spans)
        })
        .collect();
    f.render_widget(Paragraph::new(lines).style(t.base), inner);
}

/// The `?` overlay: what every key does here, by context, most specific
/// first; keys an earlier context takes are marked "(hidden)".
pub fn draw_help(f: &mut Frame, app: &App, body: Rect) {
    let Some(Popup::Help { ctxs, scroll }) = &app.popup else {
        return;
    };
    let t = &app.theme;
    let mut lines: Vec<Line> = Vec::new();
    for ctx in ctxs {
        let rows = app.keymap.listing(ctxs, *ctx);
        if rows.is_empty() {
            continue;
        }
        if !lines.is_empty() {
            lines.push(Line::raw(""));
        }
        lines.push(Line::from(Span::styled(
            format!(" {}  [{}]", ctx.label(), ctx.name()),
            t.title,
        )));
        for (mut keys, act, shadowed) in rows {
            // The nine link keys as one row.
            let mut l = label(act);
            if act.starts_with("post.link") {
                if act != "post.link1" {
                    continue;
                }
                keys = "1-9".into();
                l = "open link 1-9".into();
            }
            if shadowed {
                l.push_str("  (hidden)");
            }
            lines.push(Line::from(vec![
                Span::styled(format!("   {keys:<18}"), t.accent),
                Span::styled(l, if shadowed { t.muted } else { t.base }),
                Span::styled(format!("  {act}"), t.muted),
            ]));
        }
    }
    lines.push(Line::raw(""));
    lines.push(Line::from(Span::styled(
        format!(
            " {} then a key: everything else (which-key). Rebind in keybinds.toml; `solidified-tui keys` lists all.",
            app.keymap.leader_label()
        ),
        t.muted,
    )));
    let w = body.width.min(90);
    let h = body.height.saturating_sub(2).min(lines.len() as u16 + 2);
    let area = Rect {
        x: body.x + (body.width - w) / 2,
        y: body.y + (body.height - h) / 2,
        width: w,
        height: h,
    };
    f.render_widget(Clear, area);
    let block = super::draw::popup(app, " Keys here ".into());
    let inner = block.inner(area);
    f.render_widget(block, area);
    let max = (lines.len() as u16).saturating_sub(inner.height);
    f.render_widget(
        Paragraph::new(lines)
            .style(t.base)
            .scroll(((*scroll).min(max), 0)),
        inner,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(c: KeyCode, m: KeyModifiers) -> KeyEvent {
        KeyEvent::new(c, m)
    }

    #[test]
    fn defaults_are_valid_and_unambiguous() {
        let (k, warn) = Keymap::parse("");
        assert!(warn.is_empty(), "{warn:?}");
        // No key bound twice in one context.
        for (i, a) in k.binds.iter().enumerate() {
            for b in &k.binds[i + 1..] {
                assert!(!(a.0 == b.0 && a.1 == b.1), "{a:?} vs {b:?}");
            }
        }
        // Every default action is known; every group leads somewhere.
        for (_, _, a, _) in DEFAULTS {
            assert!(action(a).is_some(), "{a}");
        }
        for (_, _, a) in SEQS {
            assert!(action(a).is_some(), "{a}");
        }
        // A plain sequence key is bound nowhere, or "g n" couldn't start.
        for (g, _) in GROUPS {
            let key = Key::parse(g).unwrap();
            assert!(!k.binds.iter().any(|b| b.1 == key), "{g} is bound");
        }
        for (g, b) in &k.seqs {
            if matches!(b, Bind::Group(_)) {
                assert!(!k.next(g).is_empty(), "empty group {g}");
            }
        }
        assert_eq!(k.get("gm"), Some(&Bind::Do("go.messenger")));
        assert!(k.is_leader(&ev(KeyCode::Char(' '), KeyModifiers::NONE)));
    }

    #[test]
    fn stack_order_and_text_fields() {
        let k = Keymap::default();
        let feed = [
            Ctx::Feed,
            Ctx::Post,
            Ctx::Reader,
            Ctx::List,
            Ctx::Page,
            Ctx::Global,
        ];
        let key = |c| ev(KeyCode::Char(c), KeyModifiers::NONE);
        assert_eq!(k.resolve(&feed, &key('l')), Some("post.like"));
        assert_eq!(k.resolve(&feed, &key('j')), Some("list.next"));
        assert_eq!(k.resolve(&feed, &key('?')), Some("keys.sheet"));
        assert_eq!(
            k.resolve(&feed, &ev(KeyCode::Char('K'), SHIFT)),
            Some("reader.up")
        );
        assert_eq!(
            k.resolve(&feed, &ev(KeyCode::Char('k'), CTRL)),
            Some("palette.toggle")
        );
        assert_eq!(k.resolve(&feed, &key('1')), Some("nav.1"));
        assert_eq!(k.resolve(&feed, &key('o')), Some("post.menu"));
        // Calendar's ] and l are "next period", not a like.
        let cal = [Ctx::Calendar, Ctx::Items, Ctx::List, Ctx::Page, Ctx::Global];
        assert_eq!(k.resolve(&cal, &key('l')), Some("calendar.next"));
        assert_eq!(k.resolve(&cal, &key(']')), Some("calendar.next"));
        // Typing: letters are text, chords still work, editing chords stay.
        let line = [Ctx::Line, Ctx::Global];
        assert_eq!(k.resolve(&line, &key('q')), None);
        assert_eq!(
            k.resolve(&line, &ev(KeyCode::Tab, KeyModifiers::NONE)),
            None
        );
        assert_eq!(
            k.resolve(&line, &ev(KeyCode::Esc, KeyModifiers::NONE)),
            Some("back")
        );
        assert_eq!(
            k.resolve(&line, &ev(KeyCode::Char('q'), CTRL)),
            Some("quit")
        );
        assert_eq!(k.resolve(&line, &ev(KeyCode::Char('k'), CTRL)), None);
        let chat = [Ctx::Chat, Ctx::Global];
        assert_eq!(
            k.resolve(&chat, &ev(KeyCode::Tab, KeyModifiers::NONE)),
            Some("focus.next")
        );
        assert_eq!(k.resolve(&chat, &ev(KeyCode::Enter, SHIFT)), None);
        // Hints name the key that really runs it here.
        assert_eq!(k.key_for(&feed, "post.like").as_deref(), Some("l"));
        assert_eq!(k.key_for(&feed, "list.open").as_deref(), Some("Enter"));
        // "g g" and "g n": plain sequences.
        assert_eq!(k.starts_seq(&key('g')), Some('g'));
        assert_eq!(k.starts_seq(&key('x')), None);
        assert_eq!(k.get("gg"), Some(&Bind::Do("list.top")));
        assert_eq!(k.get("ut"), Some(&Bind::Do("theme.next")));
        assert_eq!(k.key_for(&cal, "post.like"), None);
    }

    #[test]
    fn keys_parse_and_print() {
        let p = |s| Key::parse(s).map(Key::label);
        assert_eq!(p("ctrl+K").as_deref(), Some("Ctrl+K"));
        assert_eq!(p("alt+1").as_deref(), Some("Alt+1"));
        assert_eq!(p("+").as_deref(), Some("+"));
        assert_eq!(p("ctrl++").as_deref(), Some("Ctrl++"));
        assert_eq!(p("shift+tab").as_deref(), Some("S-Tab"));
        assert_eq!(p("shift+g").as_deref(), Some("G"));
        assert_eq!(p("pagedown").as_deref(), Some("PgDn"));
        assert_eq!(p("f12").as_deref(), Some("F12"));
        assert_eq!(p("space").as_deref(), Some("␣"));
        assert_eq!(p("hyper+x"), None);
        assert_eq!(p("nope"), None);
        // A terminal's Ctrl+Shift+K matches "ctrl+k".
        assert_eq!(
            Key::of(&ev(KeyCode::Char('K'), CTRL | SHIFT)),
            Key::parse("ctrl+k").unwrap()
        );
    }

    #[test]
    fn user_file_merges_over_defaults() {
        let (k, warn) = Keymap::parse(
            r#"
            [leader]
            key = "ctrl+B"
            "g m" = "go.calendar"
            "u v" = "none"
            "x" = "+Extra"
            "x y" = "sync"
            "j" = "go.jellyfin"
            "g z" = "go.nowhere"

            [post]
            "f" = "post.like"
            "l" = "none"

            [list]
            "n" = "list.down"

            [global]
            "alt+m" = "go.messenger"

            [bogus]
            "a" = "sync"
            "#,
        );
        assert_eq!(
            warn,
            vec![
                "[bogus]: unknown context".to_owned(),
                r#"[leader] g z = "go.nowhere": unknown action"#.to_owned(),
            ]
        );
        assert!(k.is_leader(&ev(KeyCode::Char('b'), CTRL)));
        assert_eq!(k.leader_label(), "Ctrl+B");
        assert_eq!(k.get("gm"), Some(&Bind::Do("go.calendar")));
        assert_eq!(k.get("uv"), None);
        assert_eq!(
            k.get("jp"),
            None,
            "an action on the prefix drops what's under it"
        );
        assert_eq!(k.next("x"), vec![('y', "sync now".into(), false)]);
        let post = [Ctx::Post, Ctx::List, Ctx::Global];
        let key = |c| ev(KeyCode::Char(c), KeyModifiers::NONE);
        assert_eq!(k.resolve(&post, &key('f')), Some("post.like"));
        // A pre-shared-map id still works.
        assert_eq!(k.resolve(&post, &key('n')), Some("list.next"));
        assert_eq!(k.resolve(&post, &key('l')), None);
        assert_eq!(
            k.resolve(&post, &ev(KeyCode::Char('m'), ALT)),
            Some("go.messenger")
        );
    }

    #[test]
    fn synced_keys_sit_between_defaults_and_file() {
        let synced = serde_json::json!(
            r#"{"version":1,"enabled":false,"keys":{"post.like":"f","go.hq":"g q","list.next":"","nav.tab":"","help.toggle":"x"}}"#
        );
        let (k, warn) = Keymap::parse_with("", Some(&synced));
        assert!(warn.is_empty(), "{warn:?}");
        let feed = [Ctx::Feed, Ctx::Post, Ctx::Reader, Ctx::List, Ctx::Global];
        let key = |c| ev(KeyCode::Char(c), KeyModifiers::NONE);
        assert_eq!(k.resolve(&feed, &key('f')), Some("post.like"));
        assert_eq!(k.resolve(&feed, &key('l')), None);
        assert_eq!(k.get("gq"), Some(&Bind::Do("go.hq")));
        assert_eq!(k.get("gh"), None);
        // Off: j goes, the terminal's ↓ stays; 1-9 off; enabled:false ignored.
        assert_eq!(k.resolve(&feed, &key('j')), None);
        assert_eq!(
            k.resolve(&feed, &ev(KeyCode::Down, KeyModifiers::NONE)),
            Some("list.next")
        );
        assert_eq!(k.resolve(&feed, &key('1')), None);
        assert_eq!(k.resolve(&feed, &key('r')), Some("post.reply"));
        // keybinds.toml wins.
        let (k, _) = Keymap::parse_with("[post]\n\"f\" = \"post.reply\"\n", Some(&synced));
        assert_eq!(k.resolve(&feed, &key('f')), Some("post.reply"));
    }

    #[test]
    fn bad_input_falls_back_to_defaults() {
        let (k, warn) =
            Keymap::parse("[leader]\nkey = \"space bar\"\n[list]\n\"hyper+j\" = \"list.down\"\n");
        assert_eq!(warn.len(), 2, "{warn:?}");
        assert!(k.is_leader(&ev(KeyCode::Char(' '), KeyModifiers::NONE)));
        let (k, warn) = Keymap::parse("not toml [");
        assert_eq!(warn.len(), 1);
        assert_eq!(k.binds.len(), Keymap::default().binds.len());
    }
}
