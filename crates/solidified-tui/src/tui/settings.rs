//! Per-placement widget settings (the web's widget config panels, e.g.
//! `blocks/widgets/*Config.tsx`): a small form over the layout entry's
//! `config`, saved through the layout like any other edit.

use std::hash::{BuildHasher, RandomState};

use anyhow::Result;
use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, List, ListItem, ListState, Paragraph};
use serde_json::{Map, Value, json};

use super::widgets::{self, PRESETS};
use super::windows::Popup;
use super::{App, edit_key, editor};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldKind {
    Text,
    Number,
    Bool,
    Choice(&'static [(&'static str, &'static str)]),
    /// One entry per line, `label | <value>`: an array of `{label, <value>}`.
    Lines(&'static str),
    /// Multi-line text.
    Multi,
    /// A saved search id.
    SavedSearch,
    /// One of our chat rooms (id).
    Room,
    /// A composer's audience (`postopts`): Enter opens its picker.
    Audience,
}

#[derive(Debug)]
pub struct Field {
    pub key: &'static str,
    pub label: &'static str,
    pub kind: FieldKind,
}

const UNITS: &[(&str, &str)] = &[("c", "°C"), ("f", "°F")];
const MODES: &[(&str, &str)] = &[
    ("clock", "Clock"),
    ("countdown", "Countdown"),
    ("world", "World clock"),
];

/// The settings a widget has (empty: none).
pub fn schema(id: &str) -> &'static [Field] {
    use FieldKind::*;
    match id {
        "blocks.links" => &[
            Field {
                key: "title",
                label: "Title",
                kind: Text,
            },
            Field {
                key: "links",
                label: "Links (one per line: label | url)",
                kind: Lines("url"),
            },
        ],
        "blocks.html" => &[
            Field {
                key: "title",
                label: "Title",
                kind: Text,
            },
            Field {
                key: "html",
                label: "HTML",
                kind: Multi,
            },
        ],
        "blocks.rss" => &[
            Field {
                key: "url",
                label: "Feed URL",
                kind: Text,
            },
            Field {
                key: "count",
                label: "Items",
                kind: Number,
            },
        ],
        "blocks.weather" => &[
            Field {
                key: "location",
                label: "Place",
                kind: Text,
            },
            Field {
                key: "unit",
                label: "Unit",
                kind: Choice(UNITS),
            },
        ],
        "blocks.embed" => &[
            Field {
                key: "title",
                label: "Title",
                kind: Text,
            },
            Field {
                key: "url",
                label: "URL",
                kind: Text,
            },
        ],
        "blocks.clock" => &[
            Field {
                key: "mode",
                label: "Mode",
                kind: Choice(MODES),
            },
            Field {
                key: "timezone",
                label: "Timezone (clock, e.g. Europe/Berlin; empty: local)",
                kind: Text,
            },
            Field {
                key: "label",
                label: "Label (countdown)",
                kind: Text,
            },
            Field {
                key: "target",
                label: "Until (countdown, YYYY-MM-DDTHH:MM)",
                kind: Text,
            },
            Field {
                key: "zones",
                label: "Zones (world, one per line: label | timezone)",
                kind: Lines("timezone"),
            },
        ],
        "blocks.pomodoro" => &[
            Field {
                key: "work",
                label: "Work minutes",
                kind: Number,
            },
            Field {
                key: "break",
                label: "Break minutes",
                kind: Number,
            },
        ],
        "chat.room_card" => &[Field {
            key: "room",
            label: "Room",
            kind: Room,
        }],
        "hq.filter_posts" => &[
            Field {
                key: "preset",
                label: "Filter",
                kind: Choice(&PRESETS),
            },
            Field {
                key: "unseen",
                label: "Unseen only",
                kind: Bool,
            },
            Field {
                key: "count",
                label: "Posts shown",
                kind: Number,
            },
        ],
        "hq.saved_search_posts" => &[
            Field {
                key: "searchId",
                label: "Saved search",
                kind: SavedSearch,
            },
            Field {
                key: "unseen",
                label: "Unseen only",
                kind: Bool,
            },
            Field {
                key: "count",
                label: "Posts shown",
                kind: Number,
            },
        ],
        _ => &[],
    }
}

/// What a form edits.
pub enum Target {
    /// One layout entry's settings.
    Widget {
        module: &'static str,
        slot: &'static str,
        index: usize,
        entry: Value,
    },
    /// A calendar event: new (`None`) or that event's id.
    Event(Option<i64>),
    /// A new task.
    Task,
    /// The stream filters' refinements (`tui/netfilter.rs`).
    NetRefine,
    /// A hub object edited through the outbox (`tui/pages.rs`).
    Hub(Box<FormSpec>),
    /// A post to import by its URL (online only: the daemon's `import_post`).
    Import,
}

/// A form over a hub object: its fields, and where saving sends them.
#[derive(Debug, Clone)]
pub struct FormSpec {
    pub title: String,
    pub fields: &'static [Field],
    /// The values it starts with (a hub doc; only `fields` keys are sent).
    pub config: Value,
    pub save: Save,
}

#[derive(Debug, Clone)]
pub enum Save {
    /// `POST /spa/settings/<section>` (outbox kind `setting`).
    Setting(&'static str),
    /// A plain SPA write (outbox kind `hub_write` / `hub_create`); `extra`
    /// is merged into the body (an action name, an id…).
    Hub {
        create: bool,
        path: String,
        label: String,
        forget: String,
        extra: Value,
        /// Reshapes the body before sending (an address card's lines).
        map: Option<fn(&Value) -> Value>,
        /// Only the changed fields: the route keeps what it isn't sent.
        partial: bool,
    },
}

impl FormSpec {
    /// The body to send: the fields' values (bools as the hub reads them:
    /// `true`/`false` → `intval` 1/0), plus `extra`.
    pub fn body(&self, config: &Value) -> Value {
        let mut out = Map::new();
        let before = form_values(self.fields, &self.config);
        let partial = matches!(self.save, Save::Hub { partial: true, .. });
        for f in self.fields {
            if partial && config.get(f.key) == before.get(f.key) {
                continue;
            }
            let v = config.get(f.key).cloned().unwrap_or(match f.kind {
                FieldKind::Bool => Value::Bool(false),
                _ => Value::String(String::new()),
            });
            out.insert(f.key.to_owned(), v);
        }
        let mut out = Value::Object(out);
        if let Save::Hub { extra, map, .. } = &self.save {
            if let Some(m) = map {
                out = m(&out);
            }
            if let (Some(o), Some(e)) = (out.as_object_mut(), extra.as_object()) {
                o.extend(e.clone());
            }
        }
        out
    }
}

/// A hub doc's values as a form shows them: 0/1 as booleans, numbers as
/// numbers, lists as one entry per line.
pub fn form_values(fields: &[Field], doc: &Value) -> Value {
    let mut out = Map::new();
    for f in fields {
        let v = &doc[f.key];
        let v = match (f.kind, v) {
            (FieldKind::Bool, Value::Number(n)) => Value::Bool(n.as_i64() == Some(1)),
            (FieldKind::Bool, Value::String(s)) => Value::Bool(s == "1"),
            (FieldKind::Number, Value::String(s)) => {
                s.parse::<u64>().map_or(Value::Null, Value::from)
            }
            (FieldKind::Number, Value::Number(n)) if n.as_u64().is_none() => {
                Value::from(n.as_f64().unwrap_or(0.0).max(0.0) as u64)
            }
            (FieldKind::Multi | FieldKind::Text, Value::Array(a)) => Value::String(
                a.iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join("\n"),
            ),
            (FieldKind::Multi | FieldKind::Text, Value::Number(n)) => Value::String(n.to_string()),
            _ => v.clone(),
        };
        if !v.is_null() {
            out.insert(f.key.to_owned(), v);
        }
    }
    Value::Object(out)
}

/// A small form: typed fields over a JSON object (`config`).
pub struct Form {
    pub target: Target,
    pub config: Value,
    pub list: ListState,
    /// The field being typed into.
    pub edit: Option<editor::Editor>,
}

const EVENT_FIELDS: &[Field] = &[
    Field {
        key: "title",
        label: "Title",
        kind: FieldKind::Text,
    },
    Field {
        key: "start",
        label: "Starts (YYYY-MM-DD HH:MM, or YYYY-MM-DD for all day)",
        kind: FieldKind::Text,
    },
    Field {
        key: "end",
        label: "Ends (same format; empty: no end)",
        kind: FieldKind::Text,
    },
    Field {
        key: "location",
        label: "Location",
        kind: FieldKind::Text,
    },
    Field {
        key: "description",
        label: "Description",
        kind: FieldKind::Multi,
    },
    Field {
        key: "categories",
        label: "Categories (comma separated)",
        kind: FieldKind::Text,
    },
];

const IMPORT_FIELDS: &[Field] = &[Field {
    key: "url",
    label: "Post URL (https://…, any Hubzilla or fediverse server)",
    kind: FieldKind::Text,
}];

const TASK_FIELDS: &[Field] = &[
    Field {
        key: "summary",
        label: "Task",
        kind: FieldKind::Text,
    },
    Field {
        key: "due",
        label: "Due (YYYY-MM-DD, optional)",
        kind: FieldKind::Text,
    },
];

const REFINE_FIELDS: &[Field] = &[
    Field {
        key: "tag",
        label: "Hashtag",
        kind: FieldKind::Text,
    },
    Field {
        key: "dbegin",
        label: "From date (YYYY-MM-DD)",
        kind: FieldKind::Text,
    },
    Field {
        key: "dend",
        label: "To date (YYYY-MM-DD)",
        kind: FieldKind::Text,
    },
    Field {
        key: "cmax",
        label: "Closeness",
        kind: FieldKind::Choice(super::netfilter::CLOSENESS),
    },
];

impl Form {
    pub fn new(target: Target, config: Value) -> Self {
        let mut list = ListState::default();
        list.select(Some(0));
        Form {
            target,
            config: if config.is_object() {
                config
            } else {
                json!({})
            },
            list,
            edit: None,
        }
    }

    /// A form over a hub object.
    pub fn hub(spec: FormSpec) -> Self {
        let config = form_values(spec.fields, &spec.config);
        Form::new(Target::Hub(Box::new(spec)), config)
    }

    pub fn fields(&self) -> Vec<&'static Field> {
        match &self.target {
            Target::Hub(s) => s.fields.iter().collect(),
            Target::Widget { entry, .. } => schema(widgets::entry_id(entry).unwrap_or(""))
                .iter()
                .collect(),
            Target::Event(_) => EVENT_FIELDS.iter().collect(),
            Target::Task => TASK_FIELDS.iter().collect(),
            Target::NetRefine => REFINE_FIELDS.iter().collect(),
            Target::Import => IMPORT_FIELDS.iter().collect(),
        }
    }

    pub fn title(&self) -> String {
        match &self.target {
            Target::Widget { entry, .. } => {
                let id = widgets::entry_id(entry).unwrap_or("");
                format!("Settings · {}", widgets::def(id).map_or(id, |w| w.label))
            }
            Target::Event(None) => "New event".into(),
            Target::Event(Some(_)) => "Edit event".into(),
            Target::Task => "New task".into(),
            Target::NetRefine => "Refine the stream".into(),
            Target::Import => "Import post".into(),
            Target::Hub(s) => s.title.clone(),
        }
    }
}

/// A form's local date-time text (`YYYY-MM-DD HH:MM` or `YYYY-MM-DD`) as the
/// hub's event `start`/`end`: RFC 3339 with the local offset, or a bare date
/// for all-day events. `Err`: not a date.
pub fn hub_time(s: &str) -> Result<(String, bool), String> {
    let s = s.trim();
    if let Ok(d) = chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        return Ok((d.format("%Y-%m-%d").to_string(), true));
    }
    let n = chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M")
        .or_else(|_| chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M"))
        .map_err(|_| format!("{s:?} isn't YYYY-MM-DD HH:MM"))?;
    let local = n
        .and_local_timezone(chrono::Local)
        .earliest()
        .ok_or_else(|| format!("{s:?} doesn't exist here (a clock change)"))?;
    Ok((local.to_rfc3339(), false))
}

/// The hub's event time as form text, in local time.
pub fn form_time(iso: &str, all_day: bool) -> String {
    if all_day {
        return iso.chars().take(10).collect();
    }
    chrono::DateTime::parse_from_rfc3339(iso)
        .map(|d| {
            d.with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M")
                .to_string()
        })
        .unwrap_or_else(|_| iso.chars().take(16).collect::<String>().replace('T', " "))
}

/// This machine's IANA zone name (the event's display metadata), or UTC.
fn local_zone() -> String {
    std::env::var("TZ")
        .ok()
        .filter(|z| z.contains('/'))
        .or_else(|| {
            let link = std::fs::read_link("/etc/localtime").ok()?;
            let s = link.to_string_lossy();
            Some(s.split_once("zoneinfo/")?.1.to_owned())
        })
        .unwrap_or_else(|| "UTC".into())
}

/// The API body of an event form, or what's wrong with it.
pub fn event_body(c: &Value) -> Result<Value, String> {
    let s = |k: &str| c[k].as_str().unwrap_or("").trim().to_owned();
    if s("title").is_empty() {
        return Err("An event needs a title.".into());
    }
    let (start, all_day) = hub_time(&s("start"))?;
    let end = match s("end") {
        e if e.is_empty() => None,
        e => Some(hub_time(&e)?.0),
    };
    Ok(json!({
        "title": s("title"),
        "start": start,
        "end": end,
        "allDay": all_day,
        "nofinish": end.is_none(),
        "location": s("location"),
        "description": s("description"),
        "categories": s("categories"),
        "timezone": local_zone(),
    }))
}

/// A fresh instance key for a multi-instance widget (the web's `makeInstanceKey`).
pub fn instance_key(id: &str) -> String {
    let mut n = RandomState::new().hash_one(id);
    let s: String = (0..6)
        .map(|_| {
            let c = b"0123456789abcdefghijklmnopqrstuvwxyz"[(n % 36) as usize] as char;
            n /= 36;
            c
        })
        .collect();
    format!("{id}#{s}")
}

/// A field's value as text, for showing and editing.
fn text(app: &App, field: &Field, c: &Value) -> String {
    let v = &c[field.key];
    match field.kind {
        FieldKind::Text | FieldKind::Multi => v.as_str().unwrap_or("").to_owned(),
        FieldKind::Number => v.as_u64().map(|n| n.to_string()).unwrap_or_default(),
        FieldKind::Bool => if v.as_bool() == Some(true) {
            "yes"
        } else {
            "no"
        }
        .into(),
        FieldKind::Choice(opts) => {
            let cur = v.as_str().unwrap_or(opts[0].0);
            opts.iter()
                .find(|o| o.0 == cur)
                .map_or(cur, |o| o.1)
                .to_owned()
        }
        FieldKind::Lines(second) => v
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default()
            .iter()
            .map(|e| {
                format!(
                    "{} | {}",
                    e["label"].as_str().unwrap_or(""),
                    e[second].as_str().unwrap_or("")
                )
            })
            .collect::<Vec<_>>()
            .join("\n"),
        FieldKind::SavedSearch => v
            .as_i64()
            .and_then(|id| app.saved_ids.iter().find(|s| s.0 == id))
            .map_or("(pick one)".into(), |s| s.1.clone()),
        FieldKind::Room => {
            let id = v.as_i64();
            app.acct()
                .and_then(|a| app.store.chat_rooms(a).ok())
                .unwrap_or_default()
                .into_iter()
                .find(|r| Some(r.id) == id)
                .map_or("(pick one)".into(), |r| r.name)
        }
        FieldKind::Audience => String::new(),
    }
}

/// Stores typed text into a field (blank removes it).
fn set_text(field: &Field, c: &mut Map<String, Value>, s: &str) {
    let s = s.trim();
    let v = match field.kind {
        FieldKind::Number => s.parse::<u64>().ok().map(Value::from),
        FieldKind::Lines(second) => {
            let rows: Vec<Value> = s
                .lines()
                .filter(|l| !l.trim().is_empty())
                .map(|l| {
                    let (label, value) = l.split_once('|').unwrap_or(("", l));
                    json!({"label": label.trim(), second: value.trim()})
                })
                .collect();
            (!rows.is_empty()).then_some(Value::Array(rows))
        }
        _ => (!s.is_empty()).then(|| Value::from(s)),
    };
    match v {
        Some(v) => c.insert(field.key.to_owned(), v),
        None => c.remove(field.key),
    };
}

/// Enter on a pick-one field: the next option.
fn cycle(app: &App, field: &Field, c: &mut Map<String, Value>) {
    let next = |ids: Vec<Value>, cur: &Value| -> Option<Value> {
        let i = ids.iter().position(|v| v == cur).map_or(0, |i| i + 1);
        ids.get(i % ids.len().max(1)).cloned()
    };
    let cur = c.get(field.key).cloned().unwrap_or_default();
    let v = match field.kind {
        FieldKind::Bool => Some(Value::from(cur.as_bool() != Some(true))),
        FieldKind::Choice(opts) => next(opts.iter().map(|o| Value::from(o.0)).collect(), &cur),
        FieldKind::SavedSearch => next(
            app.saved_ids.iter().map(|s| Value::from(s.0)).collect(),
            &cur,
        ),
        FieldKind::Room => next(
            app.acct()
                .and_then(|a| app.store.chat_rooms(a).ok())
                .unwrap_or_default()
                .into_iter()
                .map(|r| Value::from(r.id))
                .collect(),
            &cur,
        ),
        _ => None,
    };
    if let Some(v) = v {
        c.insert(field.key.to_owned(), v);
    }
}

impl App {
    /// Opens the settings of the layout entry with instance `key` on this page.
    pub(super) fn open_settings(&mut self, key: &str) {
        let module = self.module().web_id();
        let found = widgets::EDIT_SLOTS
            .iter()
            .map(|s| s.0)
            .chain(["leftBottom"])
            .find_map(|slot| {
                let (entries, _) = widgets::entries(self.layout.as_ref(), module, slot);
                let i = entries
                    .iter()
                    .position(|e| e["key"].as_str().or_else(|| e.as_str()) == Some(key))?;
                Some((slot, i, entries[i].clone()))
            });
        let Some((slot, index, entry)) = found else {
            self.notice = Some("Global widgets have no settings.".into());
            return;
        };
        let id = widgets::entry_id(&entry).unwrap_or("");
        if schema(id).is_empty() {
            self.notice = Some("This widget has no settings.".into());
            return;
        }
        let config = entry["config"].clone();
        self.popup = Some(Popup::Settings(Box::new(Form::new(
            Target::Widget {
                module,
                slot,
                index,
                entry,
            },
            config,
        ))));
    }

    /// Keys of the settings form; false closes it.
    pub(super) fn form_key(&mut self, key: KeyEvent, form: &mut Form) -> Result<bool> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let fields = form.fields();
        let i = form.list.selected().unwrap_or(0).min(fields.len() - 1);
        let field = fields[i];
        let config = form.config.as_object_mut().expect("an object");
        if let Some(ed) = &mut form.edit {
            let single = matches!(field.kind, FieldKind::Text | FieldKind::Number);
            match key.code {
                KeyCode::Esc => form.edit = None,
                KeyCode::Enter if single => {
                    set_text(field, config, &ed.text());
                    form.edit = None;
                }
                KeyCode::Char('s') if ctrl => {
                    set_text(field, config, &ed.text());
                    form.edit = None;
                }
                _ => edit_key(ed, key),
            }
            return Ok(true);
        }
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => return Ok(false),
            KeyCode::Char('s') => {
                return match &form.target {
                    Target::Widget { .. } => self.save_settings(form).map(|()| false),
                    Target::Hub(spec) => {
                        let body = spec.body(&form.config);
                        let action = match &spec.save {
                            Save::Setting(section) => solidified_store::Action::Setting {
                                target: format!("{section}/form"),
                                body: body.to_string(),
                            },
                            Save::Hub {
                                create,
                                path,
                                label,
                                forget,
                                ..
                            } => solidified_store::Action::Hub {
                                create: *create,
                                method: "POST".into(),
                                path: path.clone(),
                                body: body.to_string(),
                                label: label.clone(),
                                forget: forget.clone(),
                            },
                        };
                        self.enqueue(action)?;
                        self.notice = Some("Saved (sent when online).".into());
                        self.reload()?;
                        self.kick();
                        Ok(false)
                    }
                    Target::NetRefine => match self.save_refine(&form.config) {
                        Ok(()) => {
                            let f = self.net.clone();
                            self.apply_net(f)?;
                            Ok(false)
                        }
                        Err(e) => {
                            self.notice = Some(e);
                            Ok(true)
                        }
                    },
                    Target::Event(id) => match event_body(&form.config) {
                        Ok(event) => {
                            self.enqueue(solidified_store::Action::EventSave {
                                id: *id,
                                event: event.to_string(),
                            })?;
                            self.notice = Some("Event saved.".into());
                            Ok(false)
                        }
                        Err(e) => {
                            self.notice = Some(e);
                            Ok(true)
                        }
                    },
                    Target::Import => {
                        let url = form.config["url"].as_str().unwrap_or("").trim();
                        if !url.starts_with("https://") {
                            self.notice = Some("Paste the post's https:// link.".into());
                            return Ok(true);
                        }
                        let Some(a) = self.acct().cloned() else {
                            return Ok(false);
                        };
                        self.notice = Some(
                            match crate::ipc::call_with(
                                &self.socket,
                                "import_post",
                                json!({"hub": a.hub, "channel": a.channel, "url": url}),
                            ) {
                                Ok(_) => "Importing… it opens when it's here.".into(),
                                Err(_) => "Importing needs the daemon (and the hub online).".into(),
                            },
                        );
                        Ok(false)
                    }
                    Target::Task => {
                        let summary = form.config["summary"].as_str().unwrap_or("").trim();
                        if summary.is_empty() {
                            self.notice = Some("A task needs a text.".into());
                            return Ok(true);
                        }
                        let mut task = json!({ "summary": summary });
                        if let Some(due) = form.config["due"].as_str().filter(|d| !d.is_empty()) {
                            match chrono::NaiveDate::parse_from_str(due.trim(), "%Y-%m-%d") {
                                Ok(d) => task["due"] = d.format("%Y-%m-%d").to_string().into(),
                                Err(_) => {
                                    self.notice = Some("Due must be YYYY-MM-DD.".into());
                                    return Ok(true);
                                }
                            }
                        }
                        self.enqueue(solidified_store::Action::TaskCreate {
                            task: task.to_string(),
                        })?;
                        self.notice = Some("Task added.".into());
                        Ok(false)
                    }
                };
            }
            KeyCode::Enter => match field.kind {
                FieldKind::Text | FieldKind::Number => {
                    form.edit = Some(editor::Editor::single_line(&text(
                        self,
                        field,
                        &form.config,
                    )))
                }
                FieldKind::Lines(_) | FieldKind::Multi => {
                    form.edit = Some(editor::Editor::new(&text(self, field, &form.config)))
                }
                _ => cycle(self, field, config),
            },
            c => super::list_keys(&mut form.list, c),
        }
        Ok(true)
    }

    fn save_settings(&mut self, form: &Form) -> Result<()> {
        let Target::Widget {
            module,
            slot,
            index,
            entry,
        } = &form.target
        else {
            return Ok(());
        };
        if self.module().web_id() != *module {
            return Ok(()); // the page changed under the form
        }
        let (mut entries, _) = widgets::entries(self.layout.as_ref(), module, slot);
        let id = widgets::entry_id(entry).unwrap_or("").to_owned();
        let Some(e) = entries.get_mut(*index) else {
            return Ok(());
        };
        let mut next = json!({
            "id": id,
            "key": entry["key"].as_str().unwrap_or(&id),
            "config": form.config,
        });
        if let Some(span) = entry.get("span") {
            next["span"] = span.clone();
        }
        *e = next;
        // What it shows depends on the settings: fetch it anew.
        let name = format!("i:{}", entry["key"].as_str().unwrap_or(&id));
        if let Some(a) = self.acct().cloned() {
            self.store.forget_doc(&a, &format!("w:{name}"))?;
        }
        self.asked.remove(&name);
        self.edit_slot(slot, Some(entries))?;
        self.notice = Some("Settings saved (shared with the web).".into());
        Ok(())
    }
}

/// The form, over the page.
pub fn draw(f: &mut Frame, app: &mut App, area: Rect) {
    let t = app.theme.clone();
    let Some(Popup::Settings(form)) = &app.popup else {
        return;
    };
    let fields = form.fields();
    let title = form.title();
    let items: Vec<ListItem> = fields
        .iter()
        .map(|fl| {
            let v = text(app, fl, &form.config);
            let n = v.lines().count();
            let first = v.lines().next().unwrap_or("").to_owned();
            let shown = if n > 1 {
                format!("{first}  (+{} lines)", n - 1)
            } else {
                first
            };
            ListItem::new(vec![
                Line::from(Span::styled(fl.label, t.muted)),
                Line::from(Span::styled(format!("  {shown}"), t.base)),
            ])
        })
        .collect();
    let edit_h = match (&form.edit, form.list.selected().and_then(|i| fields.get(i))) {
        (Some(_), Some(fl)) if matches!(fl.kind, FieldKind::Lines(_) | FieldKind::Multi) => 10,
        (Some(_), _) => 3,
        _ => 0,
    };
    let height = (fields.len() as u16 * 2 + 2 + edit_h).min(area.height);
    let width = (area.width * 7 / 10).max(40).min(area.width);
    let r = Rect {
        x: area.x + (area.width - width) / 2,
        y: area.y + (area.height - height) / 2,
        width,
        height,
    };
    f.render_widget(Clear, r);
    let block = super::draw::popup(app, title);
    let inner = block.inner(r);
    f.render_widget(block, r);
    let list_area = Rect {
        height: inner.height.saturating_sub(edit_h),
        ..inner
    };
    let Some(Popup::Settings(form)) = &mut app.popup else {
        return;
    };
    f.render_stateful_widget(
        List::new(items).style(t.base).highlight_style(t.selected),
        list_area,
        &mut form.list,
    );
    if let Some(ed) = &mut form.edit {
        let er = Rect {
            y: list_area.y + list_area.height,
            height: edit_h.min(inner.height),
            ..inner
        };
        let eb = ratatui::widgets::Block::bordered()
            .border_type(ratatui::widgets::BorderType::Rounded)
            .border_style(t.accent);
        let ei = eb.inner(er);
        let (rows, cur) = ed.view(ei.width.max(2) as usize, ei.height.max(1) as usize);
        f.render_widget(
            Paragraph::new(rows.into_iter().map(Line::from).collect::<Vec<_>>())
                .style(t.base)
                .block(eb),
            er,
        );
        f.set_cursor_position((ei.x + cur.1 as u16, ei.y + cur.0 as u16));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_and_numbers_round_trip() {
        let links = &schema("blocks.links")[1];
        let mut c = Map::new();
        set_text(links, &mut c, "Docs | https://a.org\n\nhttps://b.org\n");
        assert_eq!(
            Value::Object(c.clone())["links"],
            json!([{"label": "Docs", "url": "https://a.org"}, {"label": "", "url": "https://b.org"}])
        );
        let count = &schema("blocks.rss")[1];
        set_text(count, &mut c, "7");
        assert_eq!(c["count"], 7);
        set_text(count, &mut c, "");
        assert!(!c.contains_key("count"), "blank removes");
        assert!(instance_key("blocks.rss").starts_with("blocks.rss#"));
        assert_eq!(instance_key("x").len(), "x#".len() + 6);
    }

    #[test]
    fn event_forms_become_hub_bodies() {
        assert_eq!(hub_time("2026-12-24").unwrap(), ("2026-12-24".into(), true));
        let (t, all_day) = hub_time("2026-12-24 18:30").unwrap();
        assert!(!all_day);
        assert!(t.starts_with("2026-12-24T18:30:00"), "{t}");
        assert_eq!(form_time(&t, false), "2026-12-24 18:30", "round trip");
        assert!(hub_time("24.12.2026").is_err());
        let b = event_body(&json!({"title": "Party", "start": "2026-12-24"})).unwrap();
        assert_eq!(b["allDay"], true);
        assert_eq!(b["nofinish"], true);
        assert!(
            event_body(&json!({"start": "2026-12-24"})).is_err(),
            "title required"
        );
    }
}
