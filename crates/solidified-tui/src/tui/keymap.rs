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
//! The leader (Space by default) starts a which-key sequence for the long
//! tail (`␣ g m` go to Messenger); a plain leader is ignored while typing.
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

/// Every action but the `go.<page>` ones: id, label (lower case: hints use it).
pub const ACTIONS: &[(&str, &str)] = &[
    // Anywhere.
    ("quit", "quit"),
    ("help", "keys"),
    ("palette", "command palette"),
    ("sync", "sync"),
    ("reload", "reload"),
    ("compose", "new post"),
    ("theme.next", "next theme"),
    ("view.toggle", "cards / list"),
    ("sort.next", "next sort"),
    ("layout.edit", "edit layout"),
    ("account.next", "next account"),
    ("window.restore", "restore window"),
    ("focus.next", "next panel"),
    ("focus.prev", "previous panel"),
    ("focus.left", "panel to the left"),
    ("focus.right", "panel to the right"),
    ("history.back", "previous page"),
    ("history.forward", "next page"),
    ("nav.1", "nav entry 1"),
    ("nav.2", "nav entry 2"),
    ("nav.3", "nav entry 3"),
    ("nav.4", "nav entry 4"),
    ("nav.5", "nav entry 5"),
    ("nav.6", "nav entry 6"),
    ("nav.7", "nav entry 7"),
    ("nav.8", "nav entry 8"),
    ("nav.9", "nav entry 9"),
    ("go.matrix", "Matrix"),
    ("player.toggle", "pause / resume"),
    ("player.next", "next track"),
    ("player.prev", "previous track"),
    ("player.fwd", "seek forward"),
    ("player.back", "seek back"),
    ("player.vol+", "volume up"),
    ("player.vol-", "volume down"),
    ("player.stop", "stop"),
    ("player.fav", "favourite"),
    // Shared by views.
    ("back", "back"),
    ("open", "open"),
    ("list.down", "down"),
    ("list.up", "up"),
    ("list.top", "top"),
    ("list.bottom", "bottom"),
    ("list.page_down", "page down"),
    ("list.page_up", "page up"),
    ("scroll.down", "scroll down"),
    ("scroll.up", "scroll up"),
    ("item.new", "new"),
    ("item.edit", "edit"),
    ("item.delete", "delete"),
    ("search", "search"),
    ("tab.next", "next tab"),
    ("tab.prev", "previous tab"),
    ("post.reply", "reply"),
    ("post.like", "like"),
    ("post.dislike", "dislike"),
    ("post.repeat", "repeat"),
    ("post.menu", "actions"),
    ("post.links", "links"),
    ("post.reveal", "reveal"),
    ("post.link1", "open link 1"),
    ("post.link2", "open link 2"),
    ("post.link3", "open link 3"),
    ("post.link4", "open link 4"),
    ("post.link5", "open link 5"),
    ("post.link6", "open link 6"),
    ("post.link7", "open link 7"),
    ("post.link8", "open link 8"),
    ("post.link9", "open link 9"),
    // One view each.
    ("feed.save_search", "save search"),
    ("outbox.retry", "retry"),
    ("outbox.discard", "discard"),
    ("notif.all_read", "mark all read"),
    ("notif.web", "open on web"),
    ("conn.approve", "approve"),
    ("conn.connect", "connect to…"),
    ("conn.menu", "actions"),
    ("files.confirm", "confirm held deletes"),
    ("cal.next", "next month"),
    ("cal.prev", "previous month"),
    ("cal.today", "today"),
    ("cal.task", "new task"),
    ("coll.open", "comments / web"),
    ("manage.default", "make default"),
    ("mod.approve", "approve"),
    ("photo.title", "title"),
    ("photo.desc", "description"),
    ("jf.mix", "instant mix"),
    ("jf.lyrics", "lyrics"),
    ("jf.share", "share"),
    ("jf.audience", "profile audience"),
    ("mx.reply", "reply"),
    ("mx.edit", "edit"),
    ("mx.react", "react"),
    ("mx.view", "view image"),
    ("mx.type", "type"),
    ("win.mode", "modal / dock / page"),
    ("win.minimise", "minimise"),
    ("compose.send", "send"),
    ("compose.preview", "preview"),
    ("compose.title", "title / body"),
    ("compose.audience", "audience"),
    ("compose.options", "show/hide fields"),
    ("line.submit", "ok"),
    ("chat.send", "send"),
    ("chat.newline", "new line"),
    ("chat.older", "scroll up"),
    ("chat.newer", "scroll down"),
    ("chat.retry", "retry failed"),
    ("chat.drop", "drop failed"),
    ("widget.settings", "settings"),
    ("widget.reset", "reset"),
];

/// (context, space-separated keys, action).
const DEFAULTS: &[(Ctx, &str, &str)] = &[
    (Ctx::Global, "ctrl+q", "quit"),
    (Ctx::Global, "f1", "help"),
    (Ctx::Global, "ctrl+k", "palette"),
    (Ctx::Global, "f5", "sync"),
    (Ctx::Global, "tab alt+j", "focus.next"),
    (Ctx::Global, "backtab alt+k", "focus.prev"),
    (Ctx::Global, "alt+h", "focus.left"),
    (Ctx::Global, "alt+l", "focus.right"),
    (Ctx::Global, "alt+left", "history.back"),
    (Ctx::Global, "alt+right", "history.forward"),
    (Ctx::Global, "ctrl+up", "window.restore"),
    (Ctx::Global, "alt+1", "nav.1"),
    (Ctx::Global, "alt+2", "nav.2"),
    (Ctx::Global, "alt+3", "nav.3"),
    (Ctx::Global, "alt+4", "nav.4"),
    (Ctx::Global, "alt+5", "nav.5"),
    (Ctx::Global, "alt+6", "nav.6"),
    (Ctx::Global, "alt+7", "nav.7"),
    (Ctx::Global, "alt+8", "nav.8"),
    (Ctx::Global, "alt+9", "nav.9"),
    (Ctx::Page, "esc q", "back"),
    (Ctx::Page, "s", "sync"),
    (Ctx::Page, "c", "compose"),
    (Ctx::Page, "?", "help"),
    (Ctx::List, "j down", "list.down"),
    (Ctx::List, "k up", "list.up"),
    (Ctx::List, "g home", "list.top"),
    (Ctx::List, "G end", "list.bottom"),
    (Ctx::List, "pagedown", "list.page_down"),
    (Ctx::List, "pageup", "list.page_up"),
    (Ctx::List, "enter", "open"),
    (Ctx::Nav, "enter l right", "open"),
    (Ctx::Reader, "J", "scroll.down"),
    (Ctx::Reader, "K", "scroll.up"),
    (Ctx::Items, "n", "item.new"),
    (Ctx::Items, "e", "item.edit"),
    (Ctx::Items, "d", "item.delete"),
    (Ctx::Tabs, "right", "tab.next"),
    (Ctx::Tabs, "left", "tab.prev"),
    (Ctx::Post, "r", "post.reply"),
    (Ctx::Post, "l", "post.like"),
    (Ctx::Post, "d", "post.dislike"),
    (Ctx::Post, "b", "post.repeat"),
    (Ctx::Post, ".", "post.menu"),
    (Ctx::Post, "L", "post.links"),
    (Ctx::Post, "v", "post.reveal"),
    (Ctx::Post, "1", "post.link1"),
    (Ctx::Post, "2", "post.link2"),
    (Ctx::Post, "3", "post.link3"),
    (Ctx::Post, "4", "post.link4"),
    (Ctx::Post, "5", "post.link5"),
    (Ctx::Post, "6", "post.link6"),
    (Ctx::Post, "7", "post.link7"),
    (Ctx::Post, "8", "post.link8"),
    (Ctx::Post, "9", "post.link9"),
    (Ctx::Feed, "/", "search"),
    (Ctx::Feed, "+", "feed.save_search"),
    (Ctx::Outbox, "r", "outbox.retry"),
    (Ctx::Manage, "*", "manage.default"),
    (Ctx::Moderate, "a", "mod.approve"),
    (Ctx::Outbox, "d", "outbox.discard"),
    (Ctx::Notifications, "a", "notif.all_read"),
    (Ctx::Notifications, "o", "notif.web"),
    (Ctx::Connections, "a", "conn.approve"),
    (Ctx::Connections, "n", "conn.connect"),
    (Ctx::Connections, ".", "conn.menu"),
    (Ctx::Files, "D", "files.confirm"),
    (Ctx::Calendar, "l ] right", "cal.next"),
    (Ctx::Calendar, "h [ left", "cal.prev"),
    (Ctx::Calendar, "t", "cal.today"),
    (Ctx::Calendar, "T", "cal.task"),
    (Ctx::Collection, "o", "coll.open"),
    (Ctx::Directory, "/", "search"),
    (Ctx::Photos, "t", "photo.title"),
    (Ctx::Photos, "D", "photo.desc"),
    (Ctx::Jellyfin, "/", "search"),
    (Ctx::Jellyfin, "i", "jf.mix"),
    (Ctx::Jellyfin, "l", "jf.lyrics"),
    (Ctx::Jellyfin, "P", "jf.share"),
    (Ctx::Jellyfin, "A", "jf.audience"),
    (Ctx::Jellyfin, "backspace", "back"),
    (Ctx::Player, "p", "player.toggle"),
    (Ctx::Player, ">", "player.next"),
    (Ctx::Player, "<", "player.prev"),
    (Ctx::Player, "]", "player.fwd"),
    (Ctx::Player, "[", "player.back"),
    (Ctx::Player, "+ =", "player.vol+"),
    (Ctx::Player, "-", "player.vol-"),
    (Ctx::Player, "x", "player.stop"),
    (Ctx::Player, "*", "player.fav"),
    (Ctx::Matrix, "r", "mx.reply"),
    (Ctx::Matrix, "e", "mx.edit"),
    (Ctx::Matrix, "+", "mx.react"),
    (Ctx::Matrix, "v", "mx.view"),
    (Ctx::Matrix, "i", "mx.type"),
    (Ctx::Window, "ctrl+t m", "win.mode"),
    (Ctx::Window, "ctrl+down _", "win.minimise"),
    (Ctx::Composer, "ctrl+s", "compose.send"),
    (Ctx::Composer, "ctrl+p", "compose.preview"),
    (Ctx::Composer, "ctrl+l", "compose.audience"),
    (Ctx::Composer, "ctrl+o", "compose.options"),
    (Ctx::Composer, "tab backtab", "compose.title"),
    (Ctx::Composer, "esc", "back"),
    (Ctx::Line, "enter", "line.submit"),
    (Ctx::Line, "esc", "back"),
    (Ctx::Chat, "enter", "chat.send"),
    (Ctx::Chat, "alt+enter", "chat.newline"),
    (Ctx::Chat, "esc", "back"),
    (Ctx::Chat, "pageup", "chat.older"),
    (Ctx::Chat, "pagedown", "chat.newer"),
    (Ctx::Chat, "ctrl+r", "chat.retry"),
    (Ctx::Chat, "ctrl+x", "chat.drop"),
    (Ctx::Chat, "tab", "focus.next"),
    (Ctx::Chat, "backtab", "focus.prev"),
    (Ctx::Widget, "e", "widget.settings"),
    (Ctx::Widget, "d", "item.delete"),
    (Ctx::Widget, "a", "notif.all_read"),
    (Ctx::Widget, "n", "item.new"),
    (Ctx::Widget, "x", "widget.reset"),
];

/// After the leader: sequence (characters) → action or "+Group".
const LEADER: &[(&str, &str)] = &[
    ("g", "+Go"),
    ("gn", "go.network"),
    ("gm", "go.messenger"),
    ("gM", "go.matrix"),
    ("gi", "go.notifications"),
    ("gc", "go.chat"),
    ("gC", "go.calendar"),
    ("gw", "go.channel"),
    ("gp", "go.connections"),
    ("gd", "go.directory"),
    ("gs", "go.pubstream"),
    ("gf", "go.files"),
    ("go", "go.outbox"),
    ("gh", "go.hq"),
    ("gt", "go.notepad"),
    ("ga", "go.articles"),
    ("gk", "go.cards"),
    ("gb", "go.webpages"),
    ("gW", "go.wiki"),
    ("gP", "go.photos"),
    ("gB", "go.bookmarks"),
    ("gA", "go.manage"),
    ("gI", "go.siteinfo"),
    ("gO", "go.moderate"),
    ("gu", "go.profile"),
    ("gH", "go.help"),
    ("gr", "go.addressbook"),
    ("gj", "go.jellyfin"),
    ("j", "+Jellyfin"),
    ("jp", "player.toggle"),
    ("jn", "player.next"),
    ("jN", "player.prev"),
    ("jl", "player.fwd"),
    ("jh", "player.back"),
    ("j+", "player.vol+"),
    ("j-", "player.vol-"),
    ("js", "player.stop"),
    ("jf", "player.fav"),
    ("u", "+UI"),
    ("ut", "theme.next"),
    ("uv", "view.toggle"),
    ("us", "sort.next"),
    ("ue", "layout.edit"),
    ("ua", "account.next"),
    ("c", "compose"),
    ("s", "sync"),
    ("r", "reload"),
    ("k", "palette"),
    ("w", "window.restore"),
    ("?", "help"),
    ("q", "quit"),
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

/// The known action id (static), from a user's string.
pub fn action(s: &str) -> Option<&'static str> {
    ACTIONS
        .iter()
        .map(|a| a.0)
        .chain(PAGES.iter().map(|p| p.0))
        .find(|a| *a == s)
}

pub fn label(id: &str) -> String {
    if let Some(p) = PAGES.iter().find(|p| p.0 == id) {
        return format!("go to {}", p.1.label());
    }
    ACTIONS
        .iter()
        .find(|a| a.0 == id)
        .map_or_else(|| id.to_owned(), |a| a.1.to_owned())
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
    /// The file and its mtime when read (re-read when it changes).
    path: Option<PathBuf>,
    mtime: Option<SystemTime>,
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
        let mut warn = Vec::new();
        let file: toml::Table = toml::from_str(text).unwrap_or_else(|e| {
            warn.push(e.message().to_owned());
            toml::Table::new()
        });
        let mut binds: Vec<(Ctx, Key, &'static str)> = DEFAULTS
            .iter()
            .flat_map(|(c, keys, a)| {
                keys.split_whitespace()
                    .map(move |k| (*c, Key::parse(k).expect("valid default key"), *a))
            })
            .collect();
        let mut leader = Key(KeyCode::Char(' '), KeyModifiers::NONE);
        let seq_bind = |v: &str| match v.strip_prefix('+') {
            Some(g) => Some(Bind::Group(g.to_owned())),
            None => action(v).map(Bind::Do),
        };
        let mut seqs: BTreeMap<String, Bind> = LEADER
            .iter()
            .map(|(k, v)| ((*k).to_owned(), seq_bind(v).expect("valid default")))
            .collect();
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
            path: None,
            mtime: None,
        };
        (km, warn)
    }

    /// `keybinds.toml` beside `config` (missing: the defaults).
    pub fn load(config: Option<&Path>) -> (Keymap, Vec<String>) {
        let Some(path) = config.map(|c| c.with_file_name("keybinds.toml")) else {
            return Keymap::parse("");
        };
        let mtime = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
        let (mut k, w) = match std::fs::read_to_string(&path) {
            Ok(t) => {
                let (k, w) = Keymap::parse(&t);
                let w = w
                    .into_iter()
                    .map(|w| format!("{}: {w}", path.display()))
                    .collect();
                (k, w)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Keymap::parse(""),
            Err(e) => (Keymap::default(), vec![format!("{}: {e}", path.display())]),
        };
        k.path = Some(path);
        k.mtime = mtime;
        (k, w)
    }

    /// Re-reads the file when it changed since. `Some(warnings)` when it did.
    pub fn reload_if_changed(&mut self) -> Option<Vec<String>> {
        let path = self.path.clone()?;
        let now = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
        if now == self.mtime {
            return None;
        }
        let (k, w) = Keymap::load(Some(&path.with_file_name("config.toml")));
        *self = k;
        Some(w)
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
        let anywhere = ACTIONS
            .iter()
            .take_while(|a| a.0 != "back")
            .map(|a| a.0)
            .chain(PAGES.iter().map(|p| p.0));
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
        out.retain(|o| !matches!(o.0, "quit" | "palette"));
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
        let Some(Popup::Leader(mut seq)) = self.popup.take() else {
            return Ok(true);
        };
        if self.keymap.is_leader(&key) {
            return Ok(true); // the leader again closes it
        }
        match key.code {
            KeyCode::Esc => {}
            KeyCode::Backspace if !seq.is_empty() => {
                seq.pop();
                self.popup = Some(Popup::Leader(seq));
            }
            KeyCode::Char(c) => {
                seq.push(c);
                match self.keymap.get(&seq).cloned() {
                    Some(Bind::Do(act)) => return self.global_act(act),
                    _ if !self.keymap.next(&seq).is_empty() => {
                        self.popup = Some(Popup::Leader(seq));
                    }
                    _ => {
                        let l = self.keymap.leader_label();
                        let shown: Vec<String> = seq.chars().map(String::from).collect();
                        self.notice = Some(format!("{l} {}: not bound", shown.join(" ")));
                    }
                }
            }
            _ => self.popup = Some(Popup::Leader(seq)),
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
            "help" => {
                let ctxs = self.contexts();
                self.popup = Some(Popup::Help { ctxs, scroll: 0 });
            }
            "palette" => self.open_palette(),
            "sync" => self.sync_now(),
            "reload" => self.reload()?,
            "compose" => self.new_post()?,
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
                    Mode::Connections { .. } => vec![Connections, Tabs, List, Page],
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
    let Some(Popup::Leader(seq)) = &app.popup else {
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
    let mut title = app.keymap.leader_label();
    for c in seq.chars() {
        title.push(' ');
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
        for (_, _, a) in DEFAULTS {
            assert!(action(a).is_some(), "{a}");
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
        assert_eq!(k.resolve(&feed, &key('j')), Some("list.down"));
        assert_eq!(k.resolve(&feed, &key('?')), Some("help"));
        assert_eq!(
            k.resolve(&feed, &ev(KeyCode::Char('K'), SHIFT)),
            Some("scroll.up")
        );
        assert_eq!(
            k.resolve(&feed, &ev(KeyCode::Char('k'), CTRL)),
            Some("palette")
        );
        assert_eq!(
            k.resolve(&feed, &ev(KeyCode::Char('1'), ALT)),
            Some("nav.1")
        );
        // Calendar's l is "next month", not a like.
        let cal = [Ctx::Calendar, Ctx::Items, Ctx::List, Ctx::Page, Ctx::Global];
        assert_eq!(k.resolve(&cal, &key('l')), Some("cal.next"));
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
        assert_eq!(k.key_for(&feed, "open").as_deref(), Some("Enter"));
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
        assert_eq!(k.next("x"), vec![('y', "sync".into(), false)]);
        let post = [Ctx::Post, Ctx::List, Ctx::Global];
        let key = |c| ev(KeyCode::Char(c), KeyModifiers::NONE);
        assert_eq!(k.resolve(&post, &key('f')), Some("post.like"));
        assert_eq!(k.resolve(&post, &key('l')), None);
        assert_eq!(
            k.resolve(&post, &ev(KeyCode::Char('m'), ALT)),
            Some("go.messenger")
        );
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
