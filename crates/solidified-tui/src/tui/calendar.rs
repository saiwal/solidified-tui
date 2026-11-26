//! The calendar page (the web's `cal` module, `/cdav/calendar`): a month grid
//! and that month's agenda from the channel calendar (`GET /spa/cal/:nick`,
//! fetched by the daemon per month as `cal:YYYY-MM`), with queued changes
//! shown from the outbox until they're sent.

use anyhow::Result;
use chrono::{Datelike, Local, NaiveDate};
use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use serde_json::{Value, json};
use solidified_store::{Action, OutboxKind};

use super::settings::{Form, Target, form_time};
use super::windows::{MenuAct, Popup};
use super::{App, Mode};

/// The calendar view's state.
#[derive(Debug, Clone, Copy)]
pub struct Cal {
    pub year: i32,
    pub month: u32,
    /// Selected event (index into `events`).
    pub sel: usize,
}

impl Cal {
    pub fn today() -> Self {
        let d = Local::now().date_naive();
        Cal {
            year: d.year(),
            month: d.month(),
            sel: 0,
        }
    }

    /// The hub document of this month.
    pub fn doc(&self) -> String {
        format!("cal:{:04}-{:02}", self.year, self.month)
    }

    fn first(&self) -> NaiveDate {
        NaiveDate::from_ymd_opt(self.year, self.month, 1).expect("valid month")
    }

    fn shift(&mut self, months: i32) {
        let m = self.year * 12 + self.month as i32 - 1 + months;
        self.year = m.div_euclid(12);
        self.month = m.rem_euclid(12) as u32 + 1;
        self.sel = 0;
    }
}

/// An event shown, and its pending state ("" when synced).
#[derive(Debug, Clone)]
pub struct CalEv {
    pub ev: Value,
    pub note: &'static str,
}

impl CalEv {
    fn all_day(&self) -> bool {
        self.ev["allDay"].as_bool() == Some(true)
    }

    /// Local start (all-day events at midnight).
    fn start(&self) -> Option<chrono::NaiveDateTime> {
        let s = self.ev["start"].as_str()?;
        if self.all_day() || s.len() == 10 {
            return NaiveDate::parse_from_str(&s[..10.min(s.len())], "%Y-%m-%d")
                .ok()?
                .and_hms_opt(0, 0, 0);
        }
        Some(
            chrono::DateTime::parse_from_rfc3339(s)
                .ok()?
                .with_timezone(&Local)
                .naive_local(),
        )
    }

    fn when(&self) -> String {
        if self.all_day() {
            return "all day".into();
        }
        let t = |k: &str| {
            let s = form_time(self.ev[k].as_str().unwrap_or(""), false);
            s.get(11..).unwrap_or("").to_owned()
        };
        match self.ev["end"].as_str() {
            Some(_) if self.ev["nofinish"] != true => format!("{}–{}", t("start"), t("end")),
            _ => t("start"),
        }
    }

    fn id(&self) -> i64 {
        self.ev["id"].as_i64().unwrap_or(0)
    }
}

/// The month's events, cached ones overlaid with queued changes, by start.
/// ponytail: an event shows on its start day only; multi-day spans are not drawn.
pub fn events(app: &App, cal: &Cal) -> Vec<CalEv> {
    let Some(a) = app.acct() else {
        return Vec::new();
    };
    let doc: Value = app
        .store
        .doc(a, &format!("w:{}", cal.doc()))
        .ok()
        .flatten()
        .and_then(|(v, _)| serde_json::from_str(&v).ok())
        .unwrap_or_default();
    let mut out: Vec<CalEv> = doc
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .map(|ev| CalEv {
            ev: ev.clone(),
            note: "",
        })
        .collect();
    let prefix = format!("{:04}-{:02}", cal.year, cal.month);
    for r in app.store.outbox_open(a).unwrap_or_default() {
        let body: Value = serde_json::from_str(&r.body).unwrap_or_default();
        match r.kind {
            OutboxKind::EventDelete => {
                for e in out.iter_mut().filter(|e| e.id().to_string() == r.target) {
                    e.note = "deleting";
                }
            }
            OutboxKind::EventEdit => {
                for e in out.iter_mut().filter(|e| e.id().to_string() == r.target) {
                    for (k, v) in body.as_object().into_iter().flatten() {
                        e.ev[k] = v.clone();
                    }
                    e.note = "changing";
                }
            }
            OutboxKind::EventCreate => {
                let e = CalEv {
                    ev: body,
                    note: "queued",
                };
                if e.start()
                    .is_some_and(|s| s.format("%Y-%m").to_string() == prefix)
                {
                    out.push(e);
                }
            }
            _ => {}
        }
    }
    out.sort_by_key(|e| e.start());
    out
}

/// Details and actions of one event, as a ⋯ menu.
fn event_menu(app: &App, e: &CalEv) -> Popup {
    let ev = &e.ev;
    let mut items: Vec<(char, String, MenuAct)> = Vec::new();
    let info = |s: String| (' ', s, MenuAct::Nothing);
    let day = e
        .start()
        .map(|s| s.format("%A %-d %B %Y").to_string())
        .unwrap_or_default();
    items.push(info(format!("{day}, {}", e.when())));
    for k in ["location", "description"] {
        let v = ev[k].as_str().unwrap_or("").trim();
        for l in v.lines().filter(|l| !l.trim().is_empty()).take(4) {
            items.push(info(l.to_owned()));
        }
    }
    if let Some(c) = ev["categories"].as_array().filter(|c| !c.is_empty()) {
        let names: Vec<&str> = c.iter().filter_map(Value::as_str).collect();
        items.push(info(format!("Categories: {}", names.join(", "))));
    }
    if e.id() > 0 && e.note != "deleting" {
        if ev["editable"] != false {
            items.push(('e', "Edit".into(), MenuAct::EditEvent(Box::new(ev.clone()))));
        }
        if ev["rw"] != false {
            items.push((
                'd',
                "Delete…".into(),
                MenuAct::DeleteEvent(e.id(), ev["title"].as_str().unwrap_or("").to_owned()),
            ));
        }
    }
    let url = match ev["plink"].as_str().filter(|p| !p.is_empty()) {
        Some(p) => p.to_owned(),
        None => format!(
            "{}/cdav/calendar",
            app.acct().map_or("", |a| a.hub.as_str())
        ),
    };
    items.push(('o', "Open on the web".into(), MenuAct::Web(url)));
    let mut list = ratatui::widgets::ListState::default();
    list.select(items.iter().position(|i| i.0 != ' '));
    Popup::Menu {
        title: ev["title"].as_str().unwrap_or("Event").to_owned(),
        items,
        list,
    }
}

impl App {
    pub(super) fn open_event_form(&mut self, ev: Option<&Value>, day: Option<NaiveDate>) {
        let (target, config) = match ev {
            Some(ev) => {
                let all_day = ev["allDay"].as_bool() == Some(true);
                let t = |k: &str| form_time(ev[k].as_str().unwrap_or(""), all_day);
                let cats: Vec<&str> = ev["categories"]
                    .as_array()
                    .map(|c| c.iter().filter_map(Value::as_str).collect())
                    .unwrap_or_default();
                (
                    Target::Event(ev["id"].as_i64()),
                    json!({
                        "title": ev["title"],
                        "start": t("start"),
                        "end": if ev["nofinish"] == true { String::new() } else { t("end") },
                        "location": ev["location"],
                        "description": ev["description"],
                        "categories": cats.join(", "),
                    }),
                )
            }
            None => {
                let d = day.unwrap_or_else(|| Local::now().date_naive());
                (
                    Target::Event(None),
                    json!({"start": format!("{} 09:00", d.format("%Y-%m-%d"))}),
                )
            }
        };
        self.popup = Some(Popup::Settings(Box::new(Form::new(target, config))));
    }

    pub(super) fn open_task_form(&mut self) {
        self.popup = Some(Popup::Settings(Box::new(Form::new(
            Target::Task,
            json!({}),
        ))));
    }

    pub(super) fn delete_event(&mut self, id: i64) -> Result<()> {
        self.enqueue(Action::EventDelete { id })
    }

    /// Keys of the calendar page.
    pub(super) fn calendar_key(&mut self, key: KeyEvent) -> Result<bool> {
        let Mode::Calendar(cal) = &mut self.mode else {
            return Ok(true);
        };
        let mut cal = *cal;
        let evs = events(self, &cal);
        let sel = evs.get(cal.sel.min(evs.len().saturating_sub(1))).cloned();
        match key.code {
            KeyCode::Char('q') => return Ok(false),
            KeyCode::Esc => {
                self.mode = Mode::Feed;
                return Ok(true);
            }
            KeyCode::Char('j') | KeyCode::Down => {
                cal.sel = (cal.sel + 1).min(evs.len().saturating_sub(1))
            }
            KeyCode::Char('k') | KeyCode::Up => cal.sel = cal.sel.saturating_sub(1),
            KeyCode::Char('h') | KeyCode::Char('[') | KeyCode::Left => cal.shift(-1),
            KeyCode::Char('l') | KeyCode::Char(']') | KeyCode::Right => cal.shift(1),
            KeyCode::Char('t') => {
                cal = Cal::today();
                let today = Local::now().date_naive();
                cal.sel = events(self, &cal)
                    .iter()
                    .position(|e| e.start().is_some_and(|s| s.date() >= today))
                    .unwrap_or(0);
            }
            KeyCode::Enter => {
                if let Some(e) = &sel {
                    self.popup = Some(event_menu(self, e));
                }
            }
            KeyCode::Char('n') => {
                let today = Local::now().date_naive();
                let day = sel
                    .as_ref()
                    .and_then(|e| e.start())
                    .map(|s| s.date())
                    .or((today.year() == cal.year && today.month() == cal.month)
                        .then_some(today)
                        .or(Some(cal.first())));
                self.open_event_form(None, day);
            }
            KeyCode::Char('e') => match &sel {
                Some(e) if e.id() > 0 && e.ev["editable"] != false => {
                    self.open_event_form(Some(&e.ev), None)
                }
                Some(_) => self.notice = Some("Not yours to edit (or not sent yet).".into()),
                None => {}
            },
            KeyCode::Char('d') => {
                if let Some(e) = sel.filter(|e| e.id() > 0) {
                    let title = e.ev["title"].as_str().unwrap_or("").to_owned();
                    self.popup = Some(delete_confirm(e.id(), &title));
                }
            }
            KeyCode::Char('T') => self.open_task_form(),
            KeyCode::Char('s') => self.sync_now(),
            _ => {}
        }
        if let Mode::Calendar(c) = &mut self.mode {
            *c = cal;
        }
        if let Some(a) = self.acct().cloned() {
            self.want_docs(&a);
        }
        Ok(true)
    }
}

/// "Delete this event?" (the web asks too).
pub fn delete_confirm(id: i64, title: &str) -> Popup {
    let mut list = ratatui::widgets::ListState::default();
    list.select(Some(0));
    Popup::Menu {
        title: format!("Delete \u{201c}{title}\u{201d}?"),
        items: vec![
            ('y', "Delete it".into(), MenuAct::ConfirmDeleteEvent(id)),
            ('n', "Keep it".into(), MenuAct::Nothing),
        ],
        list,
    }
}

/// The page: month grid on the left, the month's agenda beside it.
pub fn draw(f: &mut Frame, app: &mut App, area: Rect) {
    let t = app.theme.clone();
    let Mode::Calendar(cal) = &app.mode else {
        return;
    };
    let cal = *cal;
    let evs = events(app, &cal);
    let sel = cal.sel.min(evs.len().saturating_sub(1));
    let first = cal.first();
    let title = format!("Calendar · {}", first.format("%B %Y"));
    let focused = app.focus == super::Focus::Main;
    let b = super::draw::block(app, &title, focused).style(t.base);
    let inner = b.inner(area);
    f.render_widget(b, area);
    let [_, grid, _, agenda] = Layout::horizontal([
        Constraint::Length(super::post::GUTTER),
        Constraint::Length(21),
        Constraint::Length(2),
        Constraint::Fill(1),
    ])
    .areas(inner);

    // Month grid, weeks from Monday.
    let today = Local::now().date_naive();
    let sel_day = evs.get(sel).and_then(|e| e.start()).map(|s| s.date());
    let has = |d: NaiveDate| evs.iter().any(|e| e.start().is_some_and(|s| s.date() == d));
    let mut lines = vec![Line::from(Span::styled("Mo Tu We Th Fr Sa Su", t.muted))];
    let lead = first.weekday().num_days_from_monday() as usize;
    let days = (first + chrono::Months::new(1) - chrono::Days::new(1)).day() as usize;
    let mut row: Vec<Span> = vec![Span::raw("   ".repeat(lead))];
    for day in 1..=days {
        let d = first + chrono::Days::new(day as u64 - 1);
        let mut style = if has(d) {
            t.accent.add_modifier(Modifier::BOLD)
        } else {
            t.base
        };
        if d == today {
            style = style.add_modifier(Modifier::REVERSED);
        }
        if Some(d) == sel_day {
            style = style.add_modifier(Modifier::UNDERLINED);
        }
        row.push(Span::styled(format!("{day:>2}"), style));
        row.push(Span::raw(" "));
        if (lead + day).is_multiple_of(7) {
            lines.push(Line::from(std::mem::take(&mut row)));
        }
    }
    if !row.is_empty() {
        lines.push(Line::from(row));
    }
    lines.push(Line::default());
    lines.push(Line::from(Span::styled("bold: has events", t.muted)));
    f.render_widget(Paragraph::new(lines), grid);

    // Agenda, grouped by day.
    if evs.is_empty() {
        let msg = match app
            .acct()
            .and_then(|a| app.store.doc(a, &format!("w:{}", cal.doc())).ok().flatten())
        {
            None => "Not fetched yet (the daemon fetches the month you look at).",
            Some(_) => "No events this month. n adds one.",
        };
        f.render_widget(
            Paragraph::new(Line::from(vec![
                Span::raw("  "),
                Span::styled(msg, t.muted),
            ])),
            agenda,
        );
        return;
    }
    let mut lines: Vec<Line> = Vec::new();
    let mut sel_line = 0;
    let mut last_day = None;
    for (i, e) in evs.iter().enumerate() {
        let day = e.start().map(|s| s.date());
        if day != last_day {
            if last_day.is_some() {
                lines.push(Line::default());
            }
            let label = day.map_or("?".into(), |d| d.format("%a %-d %b").to_string());
            let mark = if day == Some(today) { "  today" } else { "" };
            lines.push(Line::from(vec![
                Span::raw("  "),
                Span::styled(label, t.base.add_modifier(Modifier::BOLD)),
                Span::styled(mark, t.accent),
            ]));
            last_day = day;
        }
        if i == sel {
            sel_line = lines.len();
        }
        // The grid's gutter marks the selected event (TUI-DESIGN).
        let selected = i == sel && focused;
        let place = e.ev["location"].as_str().filter(|l| !l.is_empty());
        let mut spans = vec![
            Span::styled(if selected { "▌ " } else { "  " }, t.accent),
            Span::styled(format!("  {:<13} ", e.when()), t.muted),
            Span::styled(e.ev["title"].as_str().unwrap_or("").to_owned(), t.base),
        ];
        if let Some(p) = place {
            spans.push(Span::styled(" · ", t.rule));
            spans.push(Span::styled(p.to_owned(), t.muted));
        }
        if !e.note.is_empty() {
            spans.push(Span::styled(
                format!("  {}", e.note),
                t.warning.add_modifier(Modifier::ITALIC),
            ));
        }
        let line = Line::from(spans);
        lines.push(if selected {
            super::post::raise(line, agenda.width, &t)
        } else {
            line
        });
    }
    let h = agenda.height as usize;
    let scroll = (sel_line + 2).saturating_sub(h) as u16;
    f.render_widget(Paragraph::new(lines).scroll((scroll, 0)), agenda);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn months_shift_across_years() {
        let mut c = Cal {
            year: 2026,
            month: 12,
            sel: 3,
        };
        c.shift(1);
        assert_eq!((c.year, c.month, c.sel), (2027, 1, 0));
        c.shift(-2);
        assert_eq!((c.year, c.month), (2026, 11));
        assert_eq!(c.doc(), "cal:2026-11");
    }

    #[test]
    fn event_times() {
        let e = CalEv {
            ev: json!({"start": "2026-12-24", "allDay": true}),
            note: "",
        };
        assert_eq!(e.when(), "all day");
        assert_eq!(e.start().unwrap().date().day(), 24);
    }
}
