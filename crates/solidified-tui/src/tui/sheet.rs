//! Modules with sections (the web's `SubPageLayout`: a section list beside
//! the section's page; tables in `nav.rs`) and the Settings and Admin
//! section pages ("sheets": rows of label, value and an Enter action).
//!
//! Sections the terminal has no page for open on the web. Settings sheets
//! cover what the terminal uses: its own config (Terminal), the window modes
//! (Display), what the hub counts as a notification, features (dislike…)
//! and the default-off modules (Jellyfin, Matrix). Admin sheets are read-only.

use anyhow::Result;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, ListState, Paragraph};
use serde_json::{Value, json};
use solidified_store::{Action, OutboxKind};

use super::draw::{GridRow, block, grid_list};
use super::nav::{Module, Section, visible_sections};
use super::windows::WinMode;
use super::{App, Focus, Mode};

/// The section list's width.
pub const SECTIONS_W: u16 = 26;

/// A settings or admin section page.
#[derive(Debug, Clone)]
pub struct Sheet {
    pub module: Module,
    pub key: &'static str,
    pub sel: usize,
    /// A sub-page (one address book, group, profile…; `tui/pages.rs`).
    pub sub: Option<String>,
}

impl Sheet {
    pub fn new(module: Module, key: &'static str) -> Sheet {
        Sheet {
            module,
            key,
            sel: 0,
            sub: None,
        }
    }

    /// The hub doc it shows (`solidified_sync::widget_doc_path` names).
    pub fn doc(&self) -> Option<String> {
        match (self.module, self.key) {
            (Module::Settings, "notifications" | "features") => Some(format!("set_{}", self.key)),
            _ => super::pages::doc(self),
        }
    }
}

/// Sections with a terminal page.
fn has_view(m: Module, key: &str) -> bool {
    matches!(
        (m, key),
        (
            Module::Connections | Module::Directory,
            "connections" | "people" | "suggest"
        ) | (
            Module::Settings,
            "terminal" | "display" | "notifications" | "features" | "integrations"
        )
    ) || super::pages::has_view(m, key)
}

#[derive(Debug, Clone)]
pub enum Act {
    None,
    /// Runs a key action (Terminal: theme, view, sort).
    Run(&'static str),
    /// Queues a hub setting (`target` = `<section>/<key>`), then patches the
    /// cached copy the terminal reads it from.
    Set {
        target: String,
        body: Value,
        local: Local,
    },
    /// Opens a form over the page.
    Form(Box<super::settings::FormSpec>),
    /// Queues a write; with a question, asks it first (y/n).
    Write(Box<Action>, Option<String>),
    /// Opens a hub page in the browser.
    Web(String),
    /// Opens a sub-page of this section.
    Sub(String),
}

#[derive(Debug, Clone)]
pub enum Local {
    None,
    /// `spa_prefs[key] = value` (what `App::reload` reads modes and
    /// modules from).
    Pref(&'static str, Value),
    /// The enabled-features list (`features` doc).
    Feature(String, bool),
}

pub struct Row {
    pub label: String,
    pub value: String,
    pub note: String,
    pub act: Act,
    /// What `d` does on this row.
    pub del: Option<Act>,
    /// A heading row (bold, nothing to run).
    pub head: bool,
}

pub fn row(label: impl Into<String>, value: impl Into<String>) -> Row {
    Row {
        label: label.into(),
        value: value.into(),
        note: String::new(),
        act: Act::None,
        del: None,
        head: false,
    }
}

pub fn head(label: impl Into<String>) -> Row {
    Row {
        head: true,
        ..row(label, "")
    }
}

/// `settings.notif_visual_*` / `notif_*` (web `NotificationsSection.tsx`): the
/// toggles that change what `/spa/notifications` returns. Email ones stay web.
const NOTIFY: [(&str, &str); 17] = [
    ("vnotify1", "Unseen stream activity"),
    ("vnotify2", "Unseen channel activity"),
    ("vnotify3", "Unseen private messages"),
    ("vnotify4", "Upcoming events"),
    ("vnotify5", "Events today"),
    ("vnotify6", "Upcoming birthdays"),
    ("vnotify7", "System notifications"),
    ("vnotify8", "System info messages"),
    ("vnotify9", "System critical alerts"),
    ("vnotify10", "New connections"),
    ("vnotify12", "Unseen shared files"),
    ("vnotify14", "Unseen likes and dislikes"),
    ("vnotify15", "Unseen forum posts"),
    ("vnotify11", "System registrations (admin)"),
    ("vnotify13", "Unseen public stream activity"),
    (
        "always_show_in_notices",
        "Show new wall posts and messages under Notices",
    ),
    (
        "update_notices_per_parent",
        "Mark entire thread read when opening a notice",
    ),
];

/// Default-off frontend modules the terminal has (`nav::DEFAULT_OFF`, Matrix).
const MODULES: [(&str, &str); 2] = [("jellyfin", "Jellyfin"), ("matrix", "Matrix")];

fn on_off(b: bool) -> &'static str {
    if b { "on" } else { "off" }
}

fn toggle(label: &str, on: bool, target: String, body: Value, local: Local) -> Row {
    Row {
        act: Act::Set {
            target,
            body,
            local,
        },
        ..row(label, on_off(on))
    }
}

impl App {
    /// The shown module's sections (none: it has no sub-pages).
    pub(super) fn sections(&self) -> Vec<Section> {
        visible_sections(self.module(), &self.installed)
    }

    /// The section shown now.
    pub(super) fn section_here(&self) -> Option<&'static str> {
        Some(match &self.mode {
            Mode::Connections { .. } => "connections",
            Mode::Directory(d) if d.view == super::directory::View::Suggest => "suggest",
            Mode::Directory(_) => "people",
            Mode::Sheet(s) => s.key,
            _ => return None,
        })
    }

    /// Opens a module with sections at its last shown (else first terminal)
    /// section.
    pub(super) fn open_sections(&mut self, m: Module) -> Result<()> {
        let secs = visible_sections(m, &self.installed);
        let key = self
            .sec_last
            .get(&m)
            .copied()
            .filter(|k| secs.iter().any(|s| s.key == *k))
            .or_else(|| secs.iter().find(|s| has_view(m, s.key)).map(|s| s.key))
            .unwrap_or("");
        self.mode = Mode::Sheet(Sheet::new(m, key));
        Ok(())
    }

    /// Enter on a section: its terminal page, else the web's.
    fn section_open(&mut self, s: Section) -> Result<()> {
        let m = self.module();
        if !has_view(m, s.key) {
            let base = m.sections().0;
            let url = self.acct().map(|a| format!("{}{base}/{}", a.hub, s.key));
            return self.open_target(super::nav::Target::Web(url.unwrap_or_default()));
        }
        match s.key {
            "connections" => self.open_target(super::nav::Target::Module(Module::Connections))?,
            "people" | "suggest" => {
                self.open_target(super::nav::Target::Module(Module::Directory))?;
                if let Mode::Directory(d) = &mut self.mode {
                    d.view = if s.key == "suggest" {
                        super::directory::View::Suggest
                    } else {
                        super::directory::View::All
                    };
                    d.sel = 0;
                }
            }
            key => {
                self.focus = Focus::Main;
                self.mode = Mode::Sheet(Sheet::new(m, key));
            }
        }
        self.sec_last.insert(self.module(), s.key);
        if let Some(a) = self.acct().cloned() {
            self.want_docs(&a);
        }
        Ok(())
    }

    /// Keys of the section list.
    pub(super) fn sections_act(&mut self, a: &str) -> Result<bool> {
        let secs = self.sections();
        match a {
            "back" => self.focus = Focus::Nav,
            "list.open" => {
                if let Some(s) = secs.get(self.sec_sel).copied() {
                    self.section_open(s)?;
                }
            }
            _ => {
                return Ok(super::sel_act(
                    &mut self.sec_sel,
                    secs.len().saturating_sub(1),
                    a,
                ));
            }
        }
        Ok(true)
    }

    /// Keys of a sheet.
    pub(super) fn sheet_act(&mut self, a: &str) -> Result<bool> {
        let Mode::Sheet(s) = &self.mode else {
            return Ok(false);
        };
        let s = s.clone();
        let rows = self.sheet_rows(&s).unwrap_or_default();
        let last = rows.len().saturating_sub(1);
        let cur = rows.get(s.sel.min(last));
        match a {
            "list.open" => {
                if let Some(act) = cur.map(|r| r.act.clone()) {
                    self.sheet_run(act)?;
                }
            }
            "item.delete" => match cur.and_then(|r| r.del.clone()) {
                Some(act) => self.sheet_run(act)?,
                None => return Ok(false),
            },
            "page.primary" => match super::pages::new_act(self, &s) {
                Some(act) => self.sheet_run(act)?,
                None => return Ok(false),
            },
            "back" if s.sub.is_some() => {
                if let Mode::Sheet(m) = &mut self.mode {
                    // An add list (`<id>+`) goes back to its page.
                    m.sub = m
                        .sub
                        .as_deref()
                        .and_then(|x| x.strip_suffix('+'))
                        .map(str::to_owned);
                    m.sel = 0;
                }
            }
            _ => {
                let Mode::Sheet(m) = &mut self.mode else {
                    return Ok(false);
                };
                return Ok(super::sel_act(&mut m.sel, last, a));
            }
        }
        Ok(true)
    }

    /// Runs a row's action.
    pub(super) fn sheet_run(&mut self, act: Act) -> Result<()> {
        match act {
            Act::None => {}
            Act::Run(id) => {
                self.dispatch(id)?;
            }
            Act::Set {
                target,
                body,
                local,
            } => self.set_setting(target, body, local)?,
            Act::Form(spec) => {
                self.popup = Some(super::windows::Popup::Settings(Box::new(
                    super::settings::Form::hub(*spec),
                )))
            }
            Act::Write(action, None) => {
                self.enqueue(*action)?;
                self.reload()?;
                self.kick();
            }
            Act::Write(action, Some(q)) => {
                let mut list = ListState::default();
                list.select(Some(0));
                self.popup = Some(super::windows::Popup::Menu {
                    title: q,
                    items: vec![
                        ('y', "Yes".into(), super::windows::MenuAct::Hub(action)),
                        ('n', "No".into(), super::windows::MenuAct::Nothing),
                    ],
                    list,
                });
            }
            Act::Web(url) => {
                let url = match self.acct() {
                    Some(a) if url.starts_with('/') => format!("{}{url}", a.hub),
                    _ => url,
                };
                self.notice = Some(match super::open_url(&url) {
                    Ok(()) => "Opened it on the web.".into(),
                    Err(e) => format!("Couldn't open {url}: {e}"),
                });
            }
            Act::Sub(sub) => {
                if let Mode::Sheet(m) = &mut self.mode {
                    m.sub = Some(sub);
                    m.sel = 0;
                }
                if let Some(a) = self.acct().cloned() {
                    self.want_docs(&a);
                }
            }
        }
        Ok(())
    }

    fn set_setting(&mut self, target: String, body: Value, local: Local) -> Result<()> {
        let Some(a) = self.acct().cloned() else {
            return Ok(());
        };
        self.enqueue(Action::Setting {
            target,
            body: body.to_string(),
        })?;
        // ponytail: the local copy is overwritten if a nav pull lands before
        // the flush; re-apply queued settings there if that ever shows.
        match local {
            Local::None => {}
            Local::Pref(k, v) => {
                let mut p = self.doc_json(&a, "spa_prefs").unwrap_or_else(|| json!({}));
                p[k] = v;
                self.store.put_doc(&a, "spa_prefs", &p.to_string())?;
            }
            Local::Feature(name, on) => {
                let mut f: Vec<Value> = self
                    .doc_json(&a, "features")
                    .and_then(|v| v.as_array().cloned())
                    .unwrap_or_default();
                f.retain(|x| x != name.as_str());
                if on {
                    f.push(Value::String(name));
                }
                self.store
                    .put_doc(&a, "features", &Value::Array(f).to_string())?;
            }
        }
        self.reload()?;
        self.kick();
        Ok(())
    }

    pub(super) fn doc_json(&self, a: &solidified_store::Account, key: &str) -> Option<Value> {
        let (v, _) = self.store.doc(a, key).ok().flatten()?;
        serde_json::from_str(&v).ok()
    }

    /// A sheet's rows (`None`: its doc isn't fetched yet).
    pub(super) fn sheet_rows(&self, s: &Sheet) -> Option<Vec<Row>> {
        let a = self.acct()?;
        let doc = match s.doc() {
            Some(d) => Some(self.doc_json(a, &format!("w:{d}"))?),
            None => None,
        };
        let doc = doc.unwrap_or_default();
        // Queued settings over the fetched values.
        let queued: Vec<(String, Value)> = self
            .store
            .outbox_open(a)
            .unwrap_or_default()
            .into_iter()
            .filter(|r| r.kind == OutboxKind::Setting)
            .map(|r| (r.target, serde_json::from_str(&r.body).unwrap_or_default()))
            .collect();
        let pending = |target: &str| queued.iter().rfind(|q| q.0 == target).map(|q| &q.1);
        let prefs = self.doc_json(a, "spa_prefs").unwrap_or_default();
        Some(match (s.module, s.key) {
            (Module::Settings, "terminal") => {
                let path = |p: Option<std::path::PathBuf>| {
                    p.map_or("(none)".into(), |p| p.display().to_string())
                };
                vec![
                    Row {
                        act: Act::Run("theme.next"),
                        note: "Enter: next theme; [ui] theme in config.toml keeps it".into(),
                        ..row("Theme", self.theme.id.clone())
                    },
                    Row {
                        act: Act::Run("view.toggle"),
                        note: "[ui] view".into(),
                        ..row(
                            "Feed view",
                            match self.view {
                                crate::config::FeedView::Cards => "cards",
                                crate::config::FeedView::List => "list",
                            },
                        )
                    },
                    Row {
                        act: Act::Run("sort.next"),
                        note: "[ui] sort".into(),
                        ..row("Feed sort", self.sort.label())
                    },
                    Row {
                        note: "keybinds.toml sits beside it; `solidified-tui keys --check`".into(),
                        ..row("Config file", path(crate::config::path()))
                    },
                ]
            }
            (Module::Settings, "display") => {
                let mode = |k: &'static str, label: &str, cur: WinMode| {
                    let cur = pending(&format!("display/{k}"))
                        .and_then(|v| v[k].as_str())
                        .map_or(cur, WinMode::parse);
                    let next = Value::String(cur.next().label().into());
                    Row {
                        act: Act::Set {
                            target: format!("display/{k}"),
                            body: json!({ k: next }),
                            local: Local::Pref(k, next),
                        },
                        note: "modal, dock or page; shared with the web".into(),
                        ..row(label, cur.label())
                    }
                };
                vec![
                    mode("post_mode", "Open posts as", self.post_mode),
                    mode("composer_mode", "Open the composer as", self.composer_mode),
                ]
            }
            (Module::Settings, "notifications") => NOTIFY
                .iter()
                .filter(|(k, _)| !doc[*k].is_null())
                .map(|&(k, label)| {
                    let target = format!("notifications/{k}");
                    let on = pending(&target).unwrap_or(&doc)[k].as_i64() == Some(1);
                    toggle(label, on, target, json!({ k: i32::from(!on) }), Local::None)
                })
                .collect(),
            (Module::Settings, "features") => doc["features"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|f| {
                    let name = f["name"].as_str().unwrap_or("").to_owned();
                    let target = format!("features/{name}");
                    let on = pending(&target)
                        .map_or(f["enabled"].as_bool(), |p| p["enabled"].as_bool())
                        == Some(true);
                    let label = f["label"].as_str().unwrap_or(&name);
                    let mut r = if f["locked"] == true {
                        Row {
                            note: "locked by the hub admin".into(),
                            ..row(label, on_off(on))
                        }
                    } else {
                        toggle(
                            label,
                            on,
                            target,
                            json!({ "feature": name, "enabled": !on }),
                            Local::Feature(name.clone(), !on),
                        )
                    };
                    if r.note.is_empty() {
                        r.note = f["group"].as_str().unwrap_or("").to_owned();
                    }
                    r
                })
                .collect(),
            (Module::Settings, "integrations") => {
                let list = super::nav::frontend_overrides(&prefs["disabled_frontend_modules"]);
                MODULES
                    .iter()
                    .map(|&(id, label)| {
                        // Default off: listed = switched on.
                        let on = list.iter().any(|o| o == id);
                        let mut next: Vec<&str> = list
                            .iter()
                            .map(String::as_str)
                            .filter(|o| *o != id)
                            .collect();
                        if !on {
                            next.push(id);
                        }
                        let next = Value::String(json!(next).to_string());
                        let mut r = toggle(
                            label,
                            on,
                            format!("integrations/{id}"),
                            json!({ "action": "toggle-frontend", "id": id, "override": !on }),
                            Local::Pref("disabled_frontend_modules", next),
                        );
                        r.note = "a module, off by default; shared with the web".into();
                        r
                    })
                    .collect()
            }
            (Module::Admin, "summary") => {
                let acc = &doc["accounts"];
                let n = |v: &Value| v.as_i64().unwrap_or(0).to_string();
                let plugins: Vec<&str> = doc["plugins"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .collect();
                vec![
                    row("Version", doc["version"].as_str().unwrap_or("")),
                    row("Accounts", n(&acc["total"])),
                    row("  blocked", n(&acc["blocked"])),
                    row("  expired", n(&acc["expired"])),
                    row("  expiring", n(&acc["expiring"])),
                    row("Pending registrations", n(&doc["pending"])),
                    row("Channels", n(&doc["channels"])),
                    row("Undelivered (queue)", n(&doc["queue"])),
                    Row {
                        note: plugins.join(", "),
                        ..row("Addons", plugins.len().to_string())
                    },
                ]
            }
            (Module::Admin, "inspect-queue") => {
                let mut v = vec![row("Undelivered", doc["total"].to_string())];
                v.extend(doc["items"].as_array().into_iter().flatten().map(|i| {
                    let s = |k: &str| i[k].as_str().unwrap_or("").to_owned();
                    Row {
                        note: format!(
                            "created {} · updated {} · priority {}",
                            s("outq_created"),
                            s("outq_updated"),
                            i["outq_priority"]
                        ),
                        ..row(s("outq_posturl"), "")
                    }
                }));
                v
            }
            (Module::Admin, "queueworker") => {
                let mut v = vec![
                    row("Jobs", doc["total"].to_string()),
                    row("Active workers", doc["active_workers"].to_string()),
                ];
                v.extend(doc["by_command"].as_array().into_iter().flatten().map(|c| {
                    row(
                        format!("  {}", c["cmd"].as_str().unwrap_or("")),
                        c["total"].to_string(),
                    )
                }));
                if let Some(o) = doc["settings"].as_object() {
                    v.extend(
                        o.iter()
                            .map(|(k, x)| row(k.replace('_', " "), x.to_string())),
                    );
                }
                v
            }
            _ => super::pages::rows(self, s, &doc, &queued),
        })
    }
}

/// Splits the section list off the left of the main column when the module
/// has sections and there is room (else it shows only while focused, over
/// the page). Returns the page's area.
pub fn draw_sections(f: &mut Frame, app: &mut App, main: Rect) -> Rect {
    let secs = app.sections();
    let focused = app.focus == Focus::Sections;
    if secs.is_empty() {
        return main;
    }
    let roomy = main.width >= SECTIONS_W + 60;
    if !roomy && !focused {
        return main;
    }
    let w = SECTIONS_W.min(main.width);
    let list = Rect { width: w, ..main };
    let t = app.theme.clone();
    let here = app.section_here();
    // The module the sections belong to (Connections is the directory's).
    let title = match app.module() {
        Module::Connections => "Directory",
        m => m.label(),
    };
    let b = block(app, title, focused);
    let inner = b.inner(list);
    f.render_widget(Clear, list);
    f.render_widget(b.style(t.base), list);
    let mut lines = Vec::new();
    let mut sel_line = 0;
    for (i, s) in secs.iter().enumerate() {
        let is_here = here == Some(s.key);
        let web = !has_view(app.module(), s.key);
        let style = if focused && i == app.sec_sel {
            sel_line = lines.len();
            t.selected
        } else if is_here {
            t.accent.add_modifier(Modifier::BOLD)
        } else if web {
            t.muted
        } else {
            t.base
        };
        lines.push(Line::from(vec![
            Span::styled(if is_here { "▌" } else { " " }, t.accent),
            Span::styled(format!("{}{}", s.label, if web { " ↗" } else { "" }), style),
        ]));
        if s.divider_after {
            lines.push(Line::default());
        }
    }
    let scroll = (sel_line + 1).saturating_sub(inner.height as usize) as u16;
    f.render_widget(Paragraph::new(lines).scroll((scroll, 0)), inner);
    if roomy {
        Rect {
            x: main.x + w + 1,
            width: main.width - w - 1,
            ..main
        }
    } else {
        main
    }
}

/// A sheet: one row per setting on the grid, value right of the label, its
/// note muted below.
pub fn draw(f: &mut Frame, app: &mut App, area: Rect) {
    let Mode::Sheet(s) = &app.mode else {
        return;
    };
    let s = s.clone();
    let t = app.theme.clone();
    let title = app
        .sections()
        .iter()
        .find(|x| x.key == s.key)
        .map_or(s.module.label(), |x| x.label)
        .to_owned();
    let title = super::pages::title(app, &s).unwrap_or(title);
    let b = block(app, &title, app.focus == Focus::Main).style(t.base);
    let inner = b.inner(area);
    f.render_widget(b, area);
    let Some(rows) = app.sheet_rows(&s) else {
        let msg = "  Not fetched yet (the daemon fetches it while it's shown).";
        f.render_widget(Paragraph::new(Span::styled(msg, t.muted)), inner);
        return;
    };
    if rows.is_empty() {
        let msg = "  Nothing here yet.";
        f.render_widget(Paragraph::new(Span::styled(msg, t.muted)), inner);
        return;
    }
    let lw = rows
        .iter()
        .filter(|r| !r.head)
        .map(|r| r.label.chars().count())
        .max()
        .unwrap_or(0)
        .min(40);
    let grid = rows
        .iter()
        .map(|r| {
            if r.head {
                return GridRow::new(vec![
                    Line::default(),
                    Line::from(Span::styled(
                        r.label.clone(),
                        t.body.heading.add_modifier(Modifier::BOLD),
                    )),
                ]);
            }
            let pad = lw.saturating_sub(r.label.chars().count()) + 2;
            let value_style = match r.act {
                Act::None => t.base,
                _ => t.accent.add_modifier(Modifier::BOLD),
            };
            let mut lines = vec![Line::from(vec![
                Span::styled(r.label.clone(), t.base),
                Span::raw(" ".repeat(pad)),
                Span::styled(r.value.clone(), value_style),
            ])];
            if !r.note.is_empty() {
                lines.push(Line::from(Span::styled(r.note.clone(), t.muted)));
            }
            GridRow::new(lines)
        })
        .collect();
    let mut st = ListState::default();
    st.select(Some(s.sel.min(rows.len() - 1)));
    grid_list(f, app, inner, grid, &mut st, false);
    if let Mode::Sheet(m) = &mut app.mode {
        m.sel = st.selected().unwrap_or(0);
    }
}
