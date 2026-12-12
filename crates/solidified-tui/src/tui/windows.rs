//! Opened posts and composers as windows over the page, like the web's
//! `ModalHost` (`src/shared/views/modal-host.ts`): each opens as a centred
//! modal, a dock panel at the bottom right (the page stays usable), a page
//! takeover of the main column, or minimised to a pill. Windows stack, so a
//! reply written from an opened post returns to it. The default modes are the
//! web's own settings (pconfig `spa.post_mode` / `spa.composer_mode`).

use anyhow::Result;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::widgets::ListState;
use serde_json::Value;
use solidified_store::{Action, ItemRow, Verb};

use super::settings::{Field, FieldKind};
use super::widgets::{self, EDIT_SLOTS};

use super::{App, Daemon, Focus, TITLE_DRAFT, edit_key, editor, ipc, open_url, thread_entries};

/// How a window is shown (the web's `ComposerMode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WinMode {
    Modal,
    Dock,
    Page,
    Min,
}

impl WinMode {
    /// The web's setting value; unknown or empty → modal (the web default).
    pub fn parse(s: &str) -> WinMode {
        match s {
            "dock" => WinMode::Dock,
            "page" => WinMode::Page,
            _ => WinMode::Modal,
        }
    }

    /// Modal → dock → page → modal (minimise is its own key).
    pub(super) fn next(self) -> WinMode {
        match self {
            WinMode::Modal => WinMode::Dock,
            WinMode::Dock => WinMode::Page,
            _ => WinMode::Modal,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            WinMode::Modal => "modal",
            WinMode::Dock => "dock",
            WinMode::Page => "page",
            WinMode::Min => "minimised",
        }
    }
}

// A handful of windows at most: the composer's editors inline are fine.
#[allow(clippy::large_enum_variant)]
pub enum WinKind {
    /// A post and its comments, nested by reply.
    Thread {
        /// The top post first (depth 0), then comments depth-first.
        entries: Vec<(ItemRow, usize)>,
        sel: usize,
        scroll: u16,
        /// Selection the scroll was last fitted to (re-fit only when it moves).
        fitted: Option<usize>,
    },
    /// `target`: parent uuid and author name for a reply; `None` for a new post.
    Compose {
        target: Option<(String, String)>,
        /// New posts only.
        title: editor::Editor,
        body: editor::Editor,
        title_focus: bool,
        /// Show the rendered BBCode next to the text (Ctrl+P).
        preview: bool,
        /// Edits since the draft was last saved (autosave, `AUTOSAVE_EVERY`).
        unsaved: u32,
        /// The composer's audience and options (`tui/postopts.rs`); null
        /// for composers without any.
        opts: Value,
        /// The options' fields show under the title (Ctrl+O hides them).
        fields_open: bool,
        /// The focused field (index into `postopts::visible`), being typed
        /// into `field_ed`; `None`: the title or body has focus.
        field: Option<usize>,
        field_ed: editor::Editor,
    },
}

pub struct Win {
    pub id: u64,
    pub kind: WinKind,
    pub mode: WinMode,
    /// The mode to restore from a pill.
    pub restore: WinMode,
}

impl Win {
    /// Short name for its pill and title.
    pub fn name(&self) -> String {
        match &self.kind {
            WinKind::Thread { entries, .. } => {
                let top = &entries[0].0;
                let t = if top.title.is_empty() {
                    solidified_render::plain_text(&top.body)
                } else {
                    top.title.clone()
                };
                format!("{}: {}", top.author_name, t)
            }
            WinKind::Compose {
                target: Some((slot, _)),
                ..
            } if super::notepad::of_slot(slot).is_some() => "Note".into(),
            WinKind::Compose {
                target: Some((slot, _)),
                ..
            } if super::wiki::of_slot(slot).is_some() => "Wiki page".into(),
            WinKind::Compose {
                target: Some((slot, _)),
                ..
            } if super::collection::of_slot(slot).is_some() => {
                let (c, uuid) = super::collection::of_slot(slot).expect("guarded");
                format!(
                    "{} {}",
                    if uuid.is_empty() { "New" } else { "Edit" },
                    c.one()
                )
            }
            WinKind::Compose {
                target: Some((_, who)),
                ..
            } => format!("Reply to {who}"),
            WinKind::Compose { .. } => "New post".into(),
        }
    }

    pub fn typing(&self) -> bool {
        matches!(self.kind, WinKind::Compose { .. })
    }
}

/// Small pop-ups over everything: a post's links, or its ⋯ menu.
pub enum Popup {
    Links {
        links: Vec<String>,
        list: ListState,
    },
    Menu {
        title: String,
        items: Vec<(char, String, MenuAct)>,
        list: ListState,
    },
    /// Edit mode for the current page's widgets (the web's pencil). `adding`:
    /// the slot whose "add a widget" list is open.
    Layout {
        list: ListState,
        adding: Option<(&'static str, ListState)>,
    },
    /// A placed widget's settings.
    Settings(Box<super::settings::Form>),
    /// Ctrl+K: go to an app or a cached post.
    Palette(Box<super::palette::Palette>),
    /// A new DM's recipients.
    Recipients(Box<super::recipients::Recipients>),
    /// A new post's audience.
    Audience(Box<super::postopts::Audience>),
    /// After the leader: the keys typed so far (`tui/keymap.rs`).
    /// Keys typed so far; true when it began with a plain key ("g"), not the leader.
    Leader(String, bool),
    /// `?`: the keys of the contexts it was opened in.
    Help {
        ctxs: Vec<super::keymap::Ctx>,
        scroll: u16,
    },
}

/// A row of the layout editor: a slot heading, or one of its entries.
pub type LayoutRow = (&'static str, Option<usize>);

/// What a ⋯ menu entry does.
#[derive(Clone)]
pub enum MenuAct {
    Open(Box<ItemRow>),
    Reply(String, String),
    Like(String, bool),
    React(String, Verb, bool),
    Star(String, bool),
    Links,
    Reveal,
    Author(String, String),
    Web(String),
    /// An information line: nothing to run.
    Nothing,
    EditEvent(Box<serde_json::Value>),
    /// Ask before deleting (id, title).
    DeleteEvent(i64, String),
    ConfirmDeleteEvent(i64),
    ConfirmDeleteNote(String),
    /// Plural ("articles" | "cards"), uuid.
    ConfirmDeletePage(String, String),
    /// A saved search's hub id.
    DeleteSavedSearch(i64),
    /// A photo's resource id.
    ConfirmDeletePhoto(String),
    /// A bookmark's item id, or `folder/<menu id>`.
    ConfirmDeleteBookmark(String),
    /// Send a connection request to this address.
    ConnectTo(String),
    /// Wiki, page (url names).
    ConfirmDeleteWikiPage(String, String),
    /// Stream filters to apply (`tui/netfilter.rs`).
    Net(Box<super::netfilter::NetFilter>),
    /// A confirmed write (`tui/pages.rs`).
    Hub(Box<Action>),
    /// A connection's role picker, and its removal question (id, name).
    ConnRoles(i64, String),
    ConnRemove(i64, String),
}

/// The ⋯ menu of a post or comment (the web's "more actions" plus the action bar).
/// `dislike`: the channel's dislike feature is on.
pub fn post_menu(it: &ItemRow, in_window: bool, dislike: bool) -> Popup {
    let mut items = Vec::new();
    if !in_window {
        items.push((
            'o',
            "Open post".to_owned(),
            MenuAct::Open(Box::new(it.clone())),
        ));
    }
    let posted = !it.uuid.starts_with("local:");
    if posted {
        items.push((
            'r',
            "Reply".to_owned(),
            MenuAct::Reply(it.uuid.clone(), it.author_name.clone()),
        ));
        items.push((
            'l',
            if it.viewer_liked { "Unlike" } else { "Like" }.to_owned(),
            MenuAct::Like(it.uuid.clone(), !it.viewer_liked),
        ));
        let x = super::post::reactions(&it.raw_json);
        if dislike {
            items.push((
                'd',
                if x.viewer_disliked {
                    "Undo dislike"
                } else {
                    "Dislike"
                }
                .to_owned(),
                MenuAct::React(it.uuid.clone(), Verb::Dislike, !x.viewer_disliked),
            ));
        }
        // The hub refuses to repeat a private post (`Item.php` toggleReaction).
        if !it.flags.contains("\"private\"") {
            items.push((
                'b',
                if x.viewer_repeated {
                    "Undo repeat"
                } else {
                    "Repeat"
                }
                .to_owned(),
                MenuAct::React(it.uuid.clone(), Verb::Repeat, !x.viewer_repeated),
            ));
        }
    }
    if posted {
        let starred = it.flags.contains("\"starred\"");
        items.push((
            '*',
            if starred { "Unstar" } else { "Star" }.to_owned(),
            MenuAct::Star(it.uuid.clone(), !starred),
        ));
    }
    items.push(('L', "Links in this post".to_owned(), MenuAct::Links));
    items.push(('v', "Show/hide spoilers".to_owned(), MenuAct::Reveal));
    items.push((
        'a',
        format!("Posts by {}", it.author_name),
        MenuAct::Author(it.author_addr.clone(), it.author_name.clone()),
    ));
    if let Some(url) = serde_json::from_str::<serde_json::Value>(&it.raw_json)
        .ok()
        .and_then(|v| v["permalink"].as_str().map(str::to_owned))
    {
        items.push(('w', "Open on the web".to_owned(), MenuAct::Web(url)));
    }
    let mut list = ListState::default();
    list.select(Some(0));
    Popup::Menu {
        title: format!("{} · actions", it.author_name),
        items,
        list,
    }
}

/// Copies an item's attachments into `<data>/outbox-files/<n>/` (beside
/// `media_dir`) so the queued item still has them if the originals move;
/// flush uploads the copies and deletes them once the item is on the hub.
/// As the outbox row's `files` entries.
// ponytail: copies of an item discarded from the outbox stay behind;
// sweep outbox-files for dirs no open row names if that ever adds up.
fn stage_files(media_dir: &std::path::Path, paths: &[String]) -> Result<Vec<Value>, String> {
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = media_dir
        .with_file_name("outbox-files")
        .join(stamp.to_string());
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    paths
        .iter()
        .map(|p| {
            let src = std::path::Path::new(p);
            let to = dir.join(src.file_name().unwrap_or_default());
            std::fs::copy(src, &to).map_err(|e| format!("{p}: {e}"))?;
            Ok(serde_json::json!({"path": to.to_string_lossy()}))
        })
        .collect()
}

impl App {
    fn push_win(&mut self, kind: WinKind, mode: WinMode) {
        self.next_win += 1;
        let id = self.next_win;
        self.windows.push(Win {
            id,
            kind,
            mode,
            restore: mode,
        });
        if mode == WinMode::Dock {
            self.focus = Focus::Window(id);
        }
    }

    /// Brings an open window to the front (restoring it from a pill).
    fn raise(&mut self, i: usize) {
        let mut w = self.windows.remove(i);
        if w.mode == WinMode::Min {
            w.mode = w.restore;
        }
        if w.mode == WinMode::Dock {
            self.focus = Focus::Window(w.id);
        }
        self.windows.push(w);
    }

    pub(super) fn close_win(&mut self, i: usize) {
        let w = self.windows.remove(i);
        if self.focus == Focus::Window(w.id) {
            self.focus = Focus::Main;
        }
    }

    /// The window that gets the keys: the topmost modal or page window, else a
    /// focused dock. `None`: the page has them.
    pub(super) fn active_win(&self) -> Option<usize> {
        self.windows
            .iter()
            .rposition(|w| matches!(w.mode, WinMode::Modal | WinMode::Page))
            .or_else(|| match self.focus {
                Focus::Window(id) => self.windows.iter().position(|w| w.id == id),
                _ => None,
            })
    }

    /// Opens a post (or a comment's thread) and asks the daemon for its latest comments.
    pub(super) fn open_thread(&mut self, top: ItemRow) -> Result<()> {
        let Some(a) = self.acct().cloned() else {
            return Ok(());
        };
        // A comment (from search): open its thread, if the top is cached,
        // with the comment selected.
        let hit = top.uuid.clone();
        let top = if top.parent_mid.is_empty() || top.parent_mid == top.mid {
            top
        } else {
            self.store.item_by_mid(&a, &top.parent_mid)?.unwrap_or(top)
        };
        let at = |entries: &[(ItemRow, usize)]| entries.iter().position(|e| e.0.uuid == hit);
        if let Some(i) = self.windows.iter().position(
            |w| matches!(&w.kind, WinKind::Thread { entries, .. } if entries[0].0.uuid == top.uuid),
        ) {
            if let WinKind::Thread { entries, sel, .. } = &mut self.windows[i].kind {
                *sel = at(entries).unwrap_or(*sel);
            }
            self.raise(i);
            return Ok(());
        }
        let comments = if top.mid.is_empty() {
            Vec::new()
        } else {
            self.store.thread(&a, &top.mid)?
        };
        let refresh = !top.uuid.starts_with("local:");
        let uuid = top.uuid.clone();
        let entries = thread_entries(top, comments);
        self.push_win(
            WinKind::Thread {
                sel: at(&entries).unwrap_or(0),
                entries,
                scroll: 0,
                fitted: None,
            },
            self.post_mode,
        );
        if refresh {
            match self.daemon {
                Daemon::Running { .. } => {
                    let _ = ipc::call_with(
                        &self.socket,
                        "fetch_thread",
                        serde_json::json!({ "uuid": uuid }),
                    );
                }
                Daemon::NotRunning => {
                    self.notice = Some("Cached comments; start the daemon for fresh ones.".into())
                }
            }
        }
        Ok(())
    }

    /// `c`: a new post, or in the DM stream a new direct message.
    pub(super) fn new_post(&mut self) -> Result<()> {
        if self.stream == "direct" && matches!(self.mode, super::Mode::Feed) {
            self.open_recipients();
            Ok(())
        } else {
            self.compose(None)
        }
    }

    /// Opens the composer for a new post (`None`) or a reply, with any draft.
    pub(super) fn compose(&mut self, target: Option<(String, String)>) -> Result<()> {
        let Some(a) = self.acct().cloned() else {
            return Ok(());
        };
        let slot = target.as_ref().map(|t| t.0.clone()).unwrap_or_default();
        if let Some(i) = self.windows.iter().position(|w| {
            matches!(&w.kind, WinKind::Compose { target: t, .. }
                if t.as_ref().map(|t| t.0.as_str()).unwrap_or("") == slot)
        }) {
            self.raise(i);
            return Ok(());
        }
        let mut body = editor::Editor::new(&self.store.draft(&a, &slot)?.unwrap_or_default());
        body.doc_end();
        let title = if titled(&target) {
            let key = format!("{slot}{TITLE_DRAFT}");
            editor::Editor::single_line(&self.store.draft(&a, &key)?.unwrap_or_default())
        } else {
            editor::Editor::single_line("")
        };
        // Options for the composers that have them (`postopts`): the draft's,
        // else what an edit starts from (stored quietly: not a draft yet).
        let kind = super::postopts::Kind::of(&target);
        let opts = if matches!(
            kind,
            super::postopts::Kind::Plain | super::postopts::Kind::Dm
        ) {
            Value::Null
        } else {
            match serde_json::from_str::<Value>(&self.store.draft_extra(&a, &slot)?) {
                Ok(o) if o.is_object() => o,
                _ => {
                    let o = super::postopts::seed(self, kind, &slot);
                    self.store.seed_draft_extra(&a, &slot, &o.to_string())?;
                    o
                }
            }
        };
        self.push_win(
            WinKind::Compose {
                target,
                title,
                body,
                title_focus: false,
                preview: false,
                unsaved: 0,
                opts,
                fields_open: kind.has_options(),
                field: None,
                field_ed: editor::Editor::single_line(""),
            },
            self.composer_mode,
        );
        Ok(())
    }

    /// Saves composer `i`'s text as a draft (title too, for new posts).
    pub(super) fn save_compose_draft(&mut self, i: usize) -> Result<()> {
        let Some(a) = self.acct().cloned() else {
            return Ok(());
        };
        if let Some(Win {
            kind:
                WinKind::Compose {
                    target,
                    title,
                    body,
                    unsaved,
                    opts,
                    ..
                },
            ..
        }) = self.windows.get_mut(i)
        {
            let slot = target.as_ref().map(|t| t.0.clone()).unwrap_or_default();
            self.store.save_draft(&a, &slot, &body.text())?;
            if opts.is_object() {
                self.store.set_draft_extra(&a, &slot, &opts.to_string())?;
            }
            if titled(target) {
                self.store
                    .save_draft(&a, &format!("{slot}{TITLE_DRAFT}"), &title.text())?;
            }
            *unsaved = 0;
        }
        Ok(())
    }

    /// Saves and closes every composer, so drafts can move between slots.
    pub(super) fn park_composers(&mut self) -> Result<()> {
        while let Some(i) = self
            .windows
            .iter()
            .position(|w| matches!(w.kind, WinKind::Compose { .. }))
        {
            self.save_compose_draft(i)?;
            self.close_win(i);
        }
        Ok(())
    }

    /// Ctrl+↑: the newest minimised window comes back.
    pub(super) fn restore_newest(&mut self) -> bool {
        match self.windows.iter().rposition(|w| w.mode == WinMode::Min) {
            Some(i) => {
                self.raise(i);
                true
            }
            None => false,
        }
    }

    pub(super) fn minimise(&mut self, i: usize) {
        let w = &mut self.windows[i];
        w.restore = w.mode;
        w.mode = WinMode::Min;
        if self.focus == Focus::Window(w.id) {
            self.focus = Focus::Main;
        }
    }

    fn cycle_mode(&mut self, i: usize) {
        let w = &mut self.windows[i];
        w.mode = w.mode.next();
        let (id, mode) = (w.id, w.mode);
        self.notice = Some(format!("Shown as {}", mode.label()));
        if mode == WinMode::Dock {
            self.focus = Focus::Window(id);
        }
    }

    /// An action for window `i`; false: not one of its own.
    pub(super) fn win_act(&mut self, i: usize, a: &str) -> Result<bool> {
        match a {
            "win.minimise" => self.minimise(i),
            "win.mode" => self.cycle_mode(i),
            _ if self.windows[i].typing() => return self.compose_act(i, a),
            _ => {
                let WinKind::Thread {
                    entries,
                    sel,
                    scroll,
                    ..
                } = &mut self.windows[i].kind
                else {
                    return Ok(false);
                };
                let last = entries.len().saturating_sub(1);
                let picked = entries.get(*sel).map(|e| e.0.clone());
                match a {
                    "back" => self.close_win(i),
                    "list.next" => *sel = (*sel + 1).min(last),
                    "list.prev" => *sel = sel.saturating_sub(1),
                    "list.top" => *sel = 0,
                    "list.bottom" => *sel = last,
                    "list.page_down" | "reader.down" => *scroll = scroll.saturating_add(3),
                    "list.page_up" | "reader.up" => *scroll = scroll.saturating_sub(3),
                    "post.menu" => {
                        if let Some(it) = picked {
                            self.popup = Some(post_menu(&it, true, self.dislike));
                        }
                    }
                    _ if a.starts_with("post.") => {
                        if let Some(it) = picked {
                            return self.post_act(a, &it);
                        }
                    }
                    _ => return Ok(false),
                }
            }
        }
        Ok(true)
    }

    /// Post actions shared by the feed, opened posts and the ⋯ menu.
    /// False: `a` isn't a post action.
    pub(super) fn post_act(&mut self, a: &str, it: &ItemRow) -> Result<bool> {
        match a {
            "post.reveal" => {
                self.reveal = !self.reveal;
                self.scroll = 0;
            }
            "post.links" => self.show_links(),
            "post.star" => {
                if it.uuid.starts_with("local:") {
                    self.notice = Some("Not posted yet; star it once it's on the hub.".into());
                } else {
                    self.enqueue(Action::Star {
                        target: it.uuid.clone(),
                        on: !it.flags.contains("\"starred\""),
                    })?;
                }
            }
            "post.reply" => {
                if it.uuid.starts_with("local:") {
                    self.notice = Some("Not posted yet; reply once it's on the hub.".into());
                } else {
                    self.compose(Some((it.uuid.clone(), it.author_name.clone())))?;
                }
            }
            "post.like" => {
                if it.uuid.starts_with("local:") {
                    self.notice = Some("Not posted yet; like it once it's on the hub.".into());
                } else {
                    self.enqueue(Action::React {
                        target: it.uuid.clone(),
                        like: !it.viewer_liked,
                    })?;
                }
            }
            "post.dislike" | "post.repeat" => {
                let x = super::post::reactions(&it.raw_json);
                let (verb, on) = if a == "post.dislike" {
                    (Verb::Dislike, !x.viewer_disliked)
                } else {
                    (Verb::Repeat, !x.viewer_repeated)
                };
                if it.uuid.starts_with("local:") {
                    self.notice = Some("Not posted yet; react once it's on the hub.".into());
                } else if verb == Verb::Dislike && !self.dislike {
                    self.notice = Some("Dislikes are off for this channel (hub feature).".into());
                } else if verb == Verb::Repeat && it.flags.contains("\"private\"") {
                    self.notice = Some("Private posts can't be repeated.".into());
                } else {
                    self.enqueue(Action::Reaction {
                        target: it.uuid.clone(),
                        verb,
                        on,
                    })?;
                }
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    pub(super) fn show_links(&mut self) {
        let mut list = ListState::default();
        list.select((!self.links.is_empty()).then_some(0));
        self.popup = Some(Popup::Links {
            links: self.links.clone(),
            list,
        });
    }

    /// The fields composer `i` shows, and its kind.
    fn compose_fields(&self, i: usize) -> (super::postopts::Kind, Vec<&'static Field>) {
        let WinKind::Compose { target, .. } = &self.windows[i].kind else {
            return (super::postopts::Kind::Plain, Vec::new());
        };
        let kind = super::postopts::Kind::of(target);
        (kind, super::postopts::visible(self, kind))
    }

    /// Stores the focused field's typed text into composer `i`'s options.
    /// False (with a toast) when it isn't valid; it keeps focus then.
    fn commit_field(&mut self, i: usize) -> Result<bool> {
        let (kind, fields) = self.compose_fields(i);
        let WinKind::Compose {
            opts,
            field: Some(f),
            field_ed,
            ..
        } = &mut self.windows[i].kind
        else {
            return Ok(true);
        };
        let Some(fl) = fields.get(*f) else {
            return Ok(true);
        };
        if matches!(
            fl.kind,
            FieldKind::Bool | FieldKind::Choice(_) | FieldKind::Audience
        ) {
            return Ok(true);
        }
        if field_ed.text() == super::postopts::field_text(kind, opts, fl) {
            return Ok(true);
        }
        match super::postopts::set_field(kind, &fields, opts, fl, &field_ed.text()) {
            Ok(o) => {
                *opts = o;
                self.save_compose_draft(i)?;
                Ok(true)
            }
            Err(e) => {
                self.notice = Some(e);
                Ok(false)
            }
        }
    }

    /// Moves composer `i`'s focus to field `to` (`None`: the body), storing
    /// the field left first.
    fn focus_field(&mut self, i: usize, to: Option<usize>) -> Result<()> {
        if !self.commit_field(i)? {
            return Ok(());
        }
        let (kind, fields) = self.compose_fields(i);
        if let WinKind::Compose {
            opts,
            field,
            field_ed,
            title_focus,
            ..
        } = &mut self.windows[i].kind
        {
            *field = to.filter(|&f| f < fields.len());
            *title_focus = false;
            if let Some(f) = *field {
                let text = super::postopts::field_text(kind, opts, fields[f]);
                *field_ed = if fields[f].kind == FieldKind::Multi {
                    editor::Editor::new(&text)
                } else {
                    editor::Editor::single_line(&text)
                };
                field_ed.doc_end();
            }
        }
        Ok(())
    }

    /// Typed text for composer window `i` (autosaves every few keys).
    pub(super) fn compose_type(&mut self, i: usize, key: KeyEvent) -> Result<()> {
        if let WinKind::Compose { field: Some(f), .. } = self.windows[i].kind {
            return self.field_type(i, f, key);
        }
        let WinKind::Compose {
            title,
            body,
            title_focus,
            unsaved,
            ..
        } = &mut self.windows[i].kind
        else {
            return Ok(());
        };
        if *title_focus && matches!(key.code, KeyCode::Enter | KeyCode::Down) {
            // On to the fields when they show, else the body.
            let to = self.fields_after_title(i);
            if let WinKind::Compose { title_focus, .. } = &mut self.windows[i].kind {
                *title_focus = false;
            }
            return self.focus_field(i, to);
        }
        edit_key(if *title_focus { title } else { body }, key);
        *unsaved += 1;
        if *unsaved >= super::AUTOSAVE_EVERY {
            self.save_compose_draft(i)?;
        }
        Ok(())
    }

    /// The first field, when composer `i` shows its fields.
    fn fields_after_title(&self, i: usize) -> Option<usize> {
        let open = matches!(
            self.windows[i].kind,
            WinKind::Compose {
                fields_open: true,
                ..
            }
        );
        (open && !self.compose_fields(i).1.is_empty()).then_some(0)
    }

    /// A key in a focused field: ↑/↓ and Enter move between fields (Enter
    /// flips a yes/no or pick-one field), anything else edits it.
    fn field_type(&mut self, i: usize, f: usize, key: KeyEvent) -> Result<()> {
        let (kind, fields) = self.compose_fields(i);
        let Some(fl) = fields.get(f).copied() else {
            return self.focus_field(i, None);
        };
        let pick = matches!(fl.kind, FieldKind::Bool | FieldKind::Choice(_));
        // A multi-line field keeps ↑/↓ inside its text and Enter for new
        // lines; Tab (or ↑/↓ past its first/last line) moves on.
        let inside = match &self.windows[i].kind {
            WinKind::Compose { field_ed, .. } if fl.kind == FieldKind::Multi => match key.code {
                KeyCode::Up => !field_ed.at_top(),
                KeyCode::Down => !field_ed.at_bottom(),
                KeyCode::Enter => true,
                _ => false,
            },
            _ => false,
        };
        if inside {
            if let WinKind::Compose { field_ed, .. } = &mut self.windows[i].kind {
                edit_key(field_ed, key);
            }
            return Ok(());
        }
        match key.code {
            KeyCode::Up if f == 0 => {
                if !self.commit_field(i)? {
                    return Ok(());
                }
                if let WinKind::Compose {
                    target,
                    field,
                    title_focus,
                    ..
                } = &mut self.windows[i].kind
                {
                    *field = None;
                    *title_focus = titled(target);
                }
            }
            KeyCode::Up => self.focus_field(i, Some(f - 1))?,
            KeyCode::Down => self.focus_field(i, Some(f + 1))?,
            KeyCode::Enter | KeyCode::Char(' ') if fl.kind == FieldKind::Audience => {
                let (slot, o) = match &self.windows[i].kind {
                    WinKind::Compose { target, opts, .. } => (slot_of(target), opts.clone()),
                    _ => return Ok(()),
                };
                self.open_audience(&slot, &o);
            }
            _ if fl.kind == FieldKind::Audience => {}
            KeyCode::Enter | KeyCode::Char(' ') if pick => {
                if let WinKind::Compose { opts, .. } = &mut self.windows[i].kind {
                    *opts = super::postopts::cycle_field(kind, &fields, opts, fl);
                }
                self.save_compose_draft(i)?;
            }
            KeyCode::Enter => self.focus_field(i, Some(f + 1))?,
            _ if pick => {}
            _ => {
                if let WinKind::Compose { field_ed, .. } = &mut self.windows[i].kind {
                    edit_key(field_ed, key);
                }
            }
        }
        Ok(())
    }

    fn compose_act(&mut self, i: usize, a: &str) -> Result<bool> {
        // Sending, leaving or moving on stores the field being typed first.
        if matches!(
            a,
            "composer.send" | "back" | "composer.title" | "composer.options" | "composer.audience"
        ) && !self.commit_field(i)?
            && a != "back"
        {
            return Ok(true);
        }
        if a == "composer.title" {
            // Tab: title → fields → body → title.
            let (_, fields) = self.compose_fields(i);
            let (titled_, open, title_focus, field) = match &self.windows[i].kind {
                WinKind::Compose {
                    target,
                    fields_open,
                    title_focus,
                    field,
                    ..
                } => (titled(target), *fields_open, *title_focus, *field),
                _ => return Ok(false),
            };
            let n = if open { fields.len() } else { 0 };
            let next = if title_focus {
                if n > 0 { Some(Some(0)) } else { Some(None) }
            } else {
                match field {
                    Some(f) if f + 1 < n => Some(Some(f + 1)),
                    Some(_) => Some(None),
                    None if titled_ => None, // body → title
                    None if n > 0 => Some(Some(0)),
                    None => return Ok(true),
                }
            };
            match next {
                Some(to) => self.focus_field(i, to)?,
                None => {
                    if let WinKind::Compose {
                        title_focus, field, ..
                    } = &mut self.windows[i].kind
                    {
                        *field = None;
                        *title_focus = true;
                    }
                }
            }
            return Ok(true);
        }
        if a == "composer.options" {
            if let WinKind::Compose {
                target,
                fields_open,
                field,
                ..
            } = &mut self.windows[i].kind
                && super::postopts::Kind::of(target).has_options()
            {
                *fields_open = !*fields_open;
                *field = None;
            }
            return Ok(true);
        }
        let WinKind::Compose {
            target,
            title,
            body,
            preview,
            opts,
            ..
        } = &mut self.windows[i].kind
        else {
            return Ok(false);
        };
        match a {
            "composer.send" => {
                if body.is_blank() {
                    self.notice = Some("Nothing to send.".into());
                    return Ok(true);
                }
                let text = body.text();
                let opts = opts.clone();
                // Attachments (the Files field) go with any composer that has one.
                let files = match stage_files(&self.media_dir, &super::postopts::files(&opts)) {
                    Ok(f) if f.is_empty() => String::new(),
                    Ok(f) => Value::Array(f).to_string(),
                    Err(e) => {
                        self.notice = Some(e);
                        return Ok(true);
                    }
                };
                let ostr = |k: &str| opts[k].as_str().map(|s| s.trim().to_owned());
                // Sent after the main action: a DM's Bcc copies.
                let mut later: Vec<(Action, String)> = Vec::new();
                let (action, draft) = match target.clone() {
                    Some((slot, _)) if super::notepad::of_slot(&slot).is_some() => {
                        let uuid = super::notepad::of_slot(&slot)
                            .filter(|u| !u.is_empty())
                            .map(str::to_owned);
                        // A new note's notebooks only when named; an edit's
                        // when known (seeded or set), "" then clears them.
                        let category = ostr("category").filter(|c| uuid.is_some() || !c.is_empty());
                        (
                            Action::NoteSave {
                                uuid,
                                body: text,
                                category,
                            },
                            slot,
                        )
                    }
                    Some((slot, _)) if super::wiki::of_slot(&slot).is_some() => {
                        let (w, p) = super::wiki::of_slot(&slot).expect("guarded");
                        (
                            Action::WikiSave {
                                wiki: w.to_owned(),
                                page: p.to_owned(),
                                content: text,
                                commit: ostr("commitMsg").unwrap_or_default(),
                            },
                            slot,
                        )
                    }
                    Some((slot, _)) if super::collection::of_slot(&slot).is_some() => {
                        let (c, uuid) = super::collection::of_slot(&slot).expect("guarded");
                        let t = title.text().trim().to_owned();
                        let page = if uuid.is_empty() {
                            let text = match c {
                                super::collection::Coll::Cards => {
                                    match super::postopts::card_body(&opts, &t, &text) {
                                        Ok(b) => b,
                                        Err(e) => {
                                            self.notice = Some(e);
                                            return Ok(true);
                                        }
                                    }
                                }
                                _ => text.clone(),
                            };
                            let mut opts = opts.clone();
                            if let Some(name) = ostr("layout").filter(|n| !n.is_empty()) {
                                match super::collection::layout_id(self, &name) {
                                    Ok(id) => opts["layout_template"] = id.into(),
                                    Err(e) => {
                                        self.notice = Some(e);
                                        return Ok(true);
                                    }
                                }
                            }
                            let base = super::collection::create_body(self, c, &t, &text);
                            let d = super::postopts::default_mode(self);
                            match super::postopts::coll_create(c, &base, &opts, d) {
                                Ok(p) => p,
                                Err(e) => {
                                    self.notice = Some(e);
                                    return Ok(true);
                                }
                            }
                        } else {
                            let mut p: Value = serde_json::from_str(&super::collection::edit_body(
                                self, c, uuid, &t, &text,
                            ))
                            .unwrap_or_default();
                            if let Some(s) = ostr("summary") {
                                p["summary"] = s.into();
                            }
                            if let Some(cat) = ostr("category") {
                                p["category"] = cat.into();
                            }
                            p.to_string()
                        };
                        (
                            Action::CollSave {
                                plural: c.plural().into(),
                                uuid: (!uuid.is_empty()).then(|| uuid.to_owned()),
                                page,
                            },
                            slot,
                        )
                    }
                    Some((slot, _)) if super::recipients::of_slot(&slot).is_some() => {
                        let title = title.text().trim().to_owned();
                        let to = super::recipients::of_slot(&slot).expect("guarded");
                        let known = self
                            .acct()
                            .and_then(|a| self.doc_json(a, "w:dm_recipients"))
                            .unwrap_or_default();
                        let (extras, bcc) = match super::postopts::dm_extras(&opts)
                            .and_then(|x| Ok((x, super::postopts::bcc(&opts, &known)?)))
                        {
                            Ok(v) => v,
                            Err(e) => {
                                self.notice = Some(e);
                                return Ok(true);
                            }
                        };
                        let to: Vec<Value> = serde_json::from_str(to).unwrap_or_default();
                        // Recipients, then the options object (`created`…),
                        // which flush strips off (`flush::dm_target`).
                        let target = |people: Vec<Value>| -> String {
                            let mut v = people;
                            v.extend(extras.clone());
                            Value::Array(v).to_string()
                        };
                        // Bcc: one more DM each after the visible one, as the
                        // web (`DMComposer.tsx`), never to someone already in
                        // To. Marked `bcc`: flush waits out core's duplicate
                        // suppression for them. Each copy gets its own staged
                        // files: a sent copy deletes its own.
                        let mut bcc_opts = extras.clone().unwrap_or_else(|| serde_json::json!({}));
                        bcc_opts["bcc"] = true.into();
                        for x in bcc.iter().filter(|x| !to.iter().any(|t| t == x.as_str())) {
                            let files = match stage_files(
                                &self.media_dir,
                                &super::postopts::files(&opts),
                            ) {
                                Ok(f) if f.is_empty() => String::new(),
                                Ok(f) => Value::Array(f).to_string(),
                                Err(e) => {
                                    self.notice = Some(e);
                                    return Ok(true);
                                }
                            };
                            later.push((
                                Action::Dm {
                                    to: Value::Array(vec![
                                        Value::String(x.clone()),
                                        bcc_opts.clone(),
                                    ])
                                    .to_string(),
                                    title: title.clone(),
                                    body: text.clone(),
                                },
                                files,
                            ));
                        }
                        (
                            Action::Dm {
                                to: target(to),
                                title,
                                body: text,
                            },
                            slot,
                        )
                    }
                    Some((parent, _)) => (
                        Action::Comment {
                            parent: parent.clone(),
                            body: text,
                        },
                        parent,
                    ),
                    None => {
                        let title = title.text().trim().to_owned();
                        let r =
                            super::postopts::request(&opts, super::postopts::default_mode(self));
                        match r {
                            Ok(r) => (
                                Action::Post {
                                    title,
                                    body: text,
                                    opts: r.to_string(),
                                },
                                String::new(),
                            ),
                            Err(e) => {
                                self.notice = Some(e);
                                return Ok(true);
                            }
                        }
                    }
                };
                if let Some(a) = self.acct().cloned() {
                    self.store.save_draft(&a, &draft, "")?;
                    self.store
                        .save_draft(&a, &format!("{draft}{TITLE_DRAFT}"), "")?;
                }
                self.notice = None;
                self.close_win(i);
                self.enqueue_files(action, &files)?;
                for (a, f) in later {
                    self.enqueue_files(a, &f)?;
                }
            }
            "back" => {
                // Never lose typed text: body and title go to drafts.
                let typed = !body.is_blank() || !title.is_blank();
                self.save_compose_draft(i)?;
                if typed {
                    self.notice = Some("Draft saved.".into());
                    self.kick(); // to the hub now, so the web has it
                }
                self.close_win(i);
            }
            "composer.preview" => *preview = !*preview,
            "composer.audience" if super::postopts::Kind::of(target).has_audience() => {
                let (slot, o) = (slot_of(target), opts.clone());
                self.open_audience(&slot, &o);
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    /// Keys for the open pop-up (links list or ⋯ menu).
    pub(super) fn popup_key(&mut self, key: KeyEvent) -> Result<()> {
        if let Some(Popup::Settings(mut form)) =
            self.popup.take_if(|p| matches!(p, Popup::Settings(_)))
        {
            if self.form_key(key, &mut form)? {
                self.popup = Some(Popup::Settings(form));
            }
            return Ok(());
        }
        if let Some(Popup::Palette(mut p)) = self.popup.take_if(|p| matches!(p, Popup::Palette(_)))
        {
            if self.palette_key(&mut p, key)? && self.popup.is_none() {
                self.popup = Some(Popup::Palette(p));
            }
            return Ok(());
        }
        if let Some(Popup::Recipients(mut r)) =
            self.popup.take_if(|p| matches!(p, Popup::Recipients(_)))
        {
            if self.recipients_key(&mut r, key)? && self.popup.is_none() {
                self.popup = Some(Popup::Recipients(r));
            }
            return Ok(());
        }
        if let Some(Popup::Audience(mut au)) =
            self.popup.take_if(|p| matches!(p, Popup::Audience(_)))
        {
            if self.audience_key(&mut au, key)? && self.popup.is_none() {
                self.popup = Some(Popup::Audience(au));
            }
            return Ok(());
        }
        if matches!(self.popup, Some(Popup::Layout { .. })) {
            let Some(Popup::Layout {
                mut list,
                mut adding,
            }) = self.popup.take()
            else {
                unreachable!("just matched");
            };
            if self.layout_key(key, &mut list, &mut adding)? {
                self.popup = Some(Popup::Layout { list, adding });
            }
            return Ok(());
        }
        let Some(p) = &mut self.popup else {
            return Ok(());
        };
        match p {
            Popup::Links { list, .. } => match key.code {
                KeyCode::Esc | KeyCode::Char('L') | KeyCode::Char('q') => self.popup = None,
                KeyCode::Enter => {
                    let n = list.selected().map_or(0, |i| i + 1);
                    self.open_link(n);
                }
                KeyCode::Char(c @ '1'..='9') => self.open_link(c as usize - '0' as usize),
                c => super::list_keys(list, c),
            },
            Popup::Layout { .. }
            | Popup::Settings(_)
            | Popup::Palette(_)
            | Popup::Recipients(_)
            | Popup::Audience(_)
            | Popup::Leader(..)
            | Popup::Help { .. } => {
                unreachable!("handled above")
            }
            Popup::Menu { items, list, .. } => {
                let chosen = match key.code {
                    KeyCode::Esc | KeyCode::Char('q') => {
                        self.popup = None;
                        return Ok(());
                    }
                    KeyCode::Enter => list.selected().and_then(|i| items.get(i)),
                    KeyCode::Char(c) if !"jk".contains(c) => items.iter().find(|i| i.0 == c),
                    c => {
                        super::list_keys(list, c);
                        None
                    }
                };
                if let Some((_, _, act)) = chosen.cloned() {
                    self.popup = None;
                    self.menu_act(act)?;
                }
            }
        }
        Ok(())
    }

    /// Keys of the layout editor; false closes it.
    fn layout_key(
        &mut self,
        key: KeyEvent,
        list: &mut ListState,
        adding: &mut Option<(&'static str, ListState)>,
    ) -> Result<bool> {
        let module = self.module().web_id();
        if let Some((slot, st)) = adding {
            let slot = *slot;
            let (mut cur, _) = widgets::entries(self.layout.as_ref(), module, slot);
            let add = widgets::addable(module, slot, &cur);
            match key.code {
                KeyCode::Esc | KeyCode::Char('q') => *adding = None,
                KeyCode::Enter => {
                    if let Some((w, _)) = st.selected().and_then(|i| add.get(i)) {
                        // Widgets with settings get an instance entry and
                        // their form right away, as the web opens its panel.
                        if super::settings::schema(w.id).is_empty() {
                            cur.push(Value::from(w.id));
                            *adding = None;
                            self.edit_slot(slot, Some(cur))?;
                        } else {
                            let key = super::settings::instance_key(w.id);
                            cur.push(serde_json::json!({"id": w.id, "key": key}));
                            self.edit_slot(slot, Some(cur))?;
                            self.open_settings(&key);
                            return Ok(false);
                        }
                    }
                }
                c => super::list_keys(st, c),
            }
            return Ok(true);
        }
        let rows = self.layout_rows();
        super::clamp(list, rows.len());
        let Some(&(slot, at)) = list.selected().and_then(|i| rows.get(i)) else {
            return Ok(false);
        };
        let (mut cur, saved) = widgets::entries(self.layout.as_ref(), module, slot);
        match (key.code, at) {
            (KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('E'), _) => return Ok(false),
            (KeyCode::Char('e'), Some(i)) => {
                let key = cur[i]["key"]
                    .as_str()
                    .or_else(|| widgets::entry_id(&cur[i]))
                    .unwrap_or("")
                    .to_owned();
                self.open_settings(&key);
                if matches!(self.popup, Some(Popup::Settings(_))) {
                    return Ok(false);
                }
            }
            // The web offers widths in its grid slots only (`Slot.tsx` isFullWidth).
            (KeyCode::Char('w'), Some(i)) if slot != "right" => {
                if let Some(d) = widgets::entry_id(&cur[i]).and_then(widgets::def) {
                    cur[i] = widgets::next_span(&cur[i], d);
                    self.edit_slot(slot, Some(cur))?;
                }
            }
            (KeyCode::Char('a') | KeyCode::Enter, _) => {
                let mut st = ListState::default();
                st.select(Some(0));
                *adding = Some((slot, st));
            }
            (KeyCode::Char('d') | KeyCode::Char('x') | KeyCode::Delete, Some(i))
                if widgets::note(&cur[i], module) != "locked" =>
            {
                cur.remove(i);
                self.edit_slot(slot, Some(cur))?;
            }
            (KeyCode::Char('K'), Some(i)) if i > 0 => {
                cur.swap(i, i - 1);
                list.select_previous();
                self.edit_slot(slot, Some(cur))?;
            }
            (KeyCode::Char('J'), Some(i)) if i + 1 < cur.len() => {
                cur.swap(i, i + 1);
                list.select_next();
                self.edit_slot(slot, Some(cur))?;
            }
            (KeyCode::Char('r'), _) if saved => self.edit_slot(slot, None)?,
            (c, _) => super::list_keys(list, c),
        }
        Ok(true)
    }

    /// The layout editor's rows: each editable slot, then its entries.
    pub(super) fn layout_rows(&self) -> Vec<LayoutRow> {
        let module = self.module().web_id();
        EDIT_SLOTS
            .iter()
            .flat_map(|&(slot, _)| {
                let n = widgets::entries(self.layout.as_ref(), module, slot).0.len();
                std::iter::once((slot, None)).chain((0..n).map(move |i| (slot, Some(i))))
            })
            .collect()
    }

    /// Saves one slot of this page (`None`: back to the defaults) through the
    /// outbox, applied to the local copy at once.
    pub(super) fn edit_slot(&mut self, slot: &str, entries: Option<Vec<Value>>) -> Result<()> {
        let target = format!("{}/{slot}", self.module().web_id());
        let entries = entries.map_or(Value::Null, Value::Array);
        let cur = self
            .layout
            .as_ref()
            .map(Value::to_string)
            .unwrap_or_default();
        let layout = solidified_sync::set_slot(&cur, &target, &entries);
        self.enqueue(Action::WidgetSlot {
            target,
            entries: entries.to_string(),
            layout,
        })
    }

    fn menu_act(&mut self, act: MenuAct) -> Result<()> {
        match act {
            MenuAct::Open(it) => self.open_thread(*it)?,
            MenuAct::Reply(uuid, who) => self.compose(Some((uuid, who)))?,
            MenuAct::Like(target, like) => self.enqueue(Action::React { target, like })?,
            MenuAct::React(target, verb, on) => {
                self.enqueue(Action::Reaction { target, verb, on })?
            }
            MenuAct::Star(target, on) => self.enqueue(Action::Star { target, on })?,
            MenuAct::Links => self.show_links(),
            MenuAct::Reveal => self.reveal = !self.reveal,
            MenuAct::Author(addr, name) => {
                self.windows
                    .retain(|w| matches!(w.mode, WinMode::Min | WinMode::Dock));
                self.author_filter = Some((addr, name));
                self.open_module(super::Module::Network)?;
            }
            MenuAct::Web(url) => {
                self.notice = Some(match open_url(&url) {
                    Ok(()) => format!("Opened {url}"),
                    Err(e) => format!("Couldn't open {url}: {e}"),
                });
            }
            MenuAct::Nothing => {}
            MenuAct::EditEvent(ev) => self.open_event_form(Some(&ev), None),
            MenuAct::DeleteEvent(id, title) => {
                self.popup = Some(super::calendar::delete_confirm(id, &title))
            }
            MenuAct::ConfirmDeleteEvent(id) => self.delete_event(id)?,
            MenuAct::ConfirmDeleteNote(uuid) => self.delete_note(uuid)?,
            MenuAct::ConfirmDeletePhoto(id) => self.enqueue(Action::PhotoDelete { id })?,
            MenuAct::ConfirmDeleteBookmark(target) => {
                self.enqueue(Action::BookmarkDelete { target })?
            }
            MenuAct::DeleteSavedSearch(id) => self.enqueue(Action::SavedSearchDelete { id })?,
            MenuAct::Hub(a) => {
                self.enqueue(*a)?;
                self.reload()?;
                self.kick();
            }
            MenuAct::ConnRoles(id, name) => {
                self.popup = Some(super::connections::roles_menu(self, id, &name));
            }
            MenuAct::ConnRemove(id, name) => {
                self.popup = Some(super::connections::remove_confirm(id, &name));
            }
            MenuAct::ConnectTo(address) => {
                self.notice = Some(format!("Connection request to {address} queued."));
                self.enqueue(Action::Connect { address })?
            }
            MenuAct::ConfirmDeleteWikiPage(wiki, page) => {
                self.enqueue(Action::WikiDelete { wiki, page })?
            }
            MenuAct::ConfirmDeletePage(plural, uuid) => {
                self.enqueue(Action::CollDelete { plural, uuid })?
            }
            MenuAct::Net(f) => self.apply_net(*f)?,
        }
        Ok(())
    }
}

/// Composers with a title field: new posts, articles and cards.
/// A composer's draft slot ("" the new post).
pub fn slot_of(target: &Option<(String, String)>) -> String {
    target.as_ref().map(|t| t.0.clone()).unwrap_or_default()
}

pub fn titled(target: &Option<(String, String)>) -> bool {
    target.as_ref().is_none_or(|t| {
        super::collection::of_slot(&t.0).is_some() || super::recipients::of_slot(&t.0).is_some()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modes_follow_the_web_setting_and_cycle() {
        assert_eq!(WinMode::parse(""), WinMode::Modal, "web default");
        assert_eq!(WinMode::parse("dock"), WinMode::Dock);
        assert_eq!(WinMode::parse("bogus"), WinMode::Modal);
        assert_eq!(WinMode::Modal.next().next().next(), WinMode::Modal);
    }

    #[test]
    fn menu_hides_actions_a_queued_post_cannot_take() {
        let mut it = ItemRow {
            uuid: "local:1".into(),
            author_name: "Amy".into(),
            raw_json: r#"{"permalink":"https://h/item/1"}"#.into(),
            ..Default::default()
        };
        let keys = |p: &Popup| match p {
            Popup::Menu { items, .. } => items.iter().map(|i| i.0).collect::<String>(),
            _ => String::new(),
        };
        assert_eq!(keys(&post_menu(&it, false, true)), "oLvaw");
        it.uuid = "u1".into();
        assert_eq!(
            keys(&post_menu(&it, true, true)),
            "rldb*Lvaw",
            "no 'open' inside the post"
        );
        it.flags = r#"["private"]"#.into();
        assert_eq!(
            keys(&post_menu(&it, true, false)),
            "rl*Lvaw",
            "no repeat of a private post, no dislike while the feature is off"
        );
    }
}
