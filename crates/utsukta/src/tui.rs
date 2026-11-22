//! Read-only feed view. Reads SQLite only; never touches the network (handoff §2.4).

use anyhow::Result;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Style, Stylize};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, List, ListItem, ListState, Paragraph, Wrap};
use ratatui::{DefaultTerminal, Frame};
use solidified_render::plain_text;
use solidified_store::{Account, ItemRow, Store};

/// ponytail: the feed loads one fixed window; paging on scroll comes with the real Feed view.
const FEED_WINDOW: u32 = 500;

struct App<'a> {
    store: &'a Store,
    accounts: Vec<Account>,
    current: usize,
    rows: Vec<ItemRow>,
    list: ListState,
}

impl App<'_> {
    fn reload(&mut self) -> Result<()> {
        self.rows = match self.accounts.get(self.current) {
            Some(a) => self.store.stream(a, "network", FEED_WINDOW, 0)?,
            None => Vec::new(),
        };
        let sel = self.list.selected().unwrap_or(0);
        self.list
            .select((!self.rows.is_empty()).then(|| sel.min(self.rows.len() - 1)));
        Ok(())
    }

    fn move_by(&mut self, delta: isize) {
        if self.rows.is_empty() {
            return;
        }
        let max = self.rows.len() as isize - 1;
        let cur = self.list.selected().unwrap_or(0) as isize;
        self.list.select(Some((cur + delta).clamp(0, max) as usize));
    }
}

pub fn run(store: &Store, accounts: Vec<Account>) -> Result<()> {
    let mut app = App {
        store,
        accounts,
        current: 0,
        rows: Vec::new(),
        list: ListState::default(),
    };
    app.reload()?;
    let mut terminal = ratatui::init();
    let result = event_loop(&mut terminal, &mut app);
    ratatui::restore();
    result
}

/// Redraws only after an event (key or resize); blocks otherwise, so idle CPU is ~0.
fn event_loop(terminal: &mut DefaultTerminal, app: &mut App) -> Result<()> {
    loop {
        terminal.draw(|f| draw(f, app))?;
        let Event::Key(key) = event::read()? else {
            continue; // resize etc.: just redraw
        };
        if key.kind != KeyEventKind::Press {
            continue;
        }
        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => return Ok(()),
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => return Ok(()),
            KeyCode::Char('j') | KeyCode::Down => app.move_by(1),
            KeyCode::Char('k') | KeyCode::Up => app.move_by(-1),
            KeyCode::PageDown => app.move_by(10),
            KeyCode::PageUp => app.move_by(-10),
            KeyCode::Char('g') | KeyCode::Home => app.move_by(isize::MIN / 2),
            KeyCode::Char('G') | KeyCode::End => app.move_by(isize::MAX / 2),
            KeyCode::Char('r') => app.reload()?,
            KeyCode::Tab if app.accounts.len() > 1 => {
                app.current = (app.current + 1) % app.accounts.len();
                app.list.select(Some(0));
                app.reload()?;
            }
            _ => {}
        }
    }
}

/// `2026-11-22 17:17:44` → `2026-11-22 17:17`.
fn short_time(ts: &str) -> &str {
    ts.get(..16).unwrap_or(ts)
}

fn count(n: u32, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

fn draw(f: &mut Frame, app: &mut App) {
    let [header, body, footer] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(3),
        Constraint::Length(1),
    ])
    .areas(f.area());

    let who = app
        .accounts
        .get(app.current)
        .map(|a| format!("{} on {}", a.channel, a.hub))
        .unwrap_or_else(|| "no account".into());
    f.render_widget(
        Line::from(vec![
            " utsukta ".bold().reversed(),
            format!("  Feed · {who} · {} posts", app.rows.len()).into(),
        ]),
        header,
    );
    let mut keys = " j/k move  g/G top/bottom  r reload  q quit".to_owned();
    if app.accounts.len() > 1 {
        keys.push_str("  Tab account");
    }
    // Keys first so they survive narrow terminals; the status is truncated instead.
    f.render_widget(
        Line::from(vec![
            keys.into(),
            // ponytail: no daemon exists yet (delivery step 3); the badge says so honestly.
            "  │  offline cache, no daemon: `utsukta sync` refreshes".dim(),
        ]),
        footer,
    );

    if app.rows.is_empty() {
        let msg = if app.accounts.is_empty() {
            "No accounts. Run `utsukta login`."
        } else {
            "No cached posts. Run `utsukta sync`."
        };
        f.render_widget(Paragraph::new(msg).block(Block::bordered()), body);
        return;
    }

    // Side by side when there is room, stacked on narrow terminals.
    let [list_area, preview_area]: [Rect; 2] = if body.width >= 100 {
        Layout::horizontal([Constraint::Percentage(45), Constraint::Percentage(55)]).areas(body)
    } else {
        Layout::vertical([Constraint::Percentage(40), Constraint::Percentage(60)]).areas(body)
    };

    let width = list_area.width.saturating_sub(4) as usize;
    let items: Vec<ListItem> = app
        .rows
        .iter()
        .map(|r| {
            let summary = if r.title.is_empty() {
                plain_text(&r.body)
            } else {
                r.title.clone()
            };
            let summary: String = summary
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .chars()
                .take(width)
                .collect();
            let mut meta = vec![
                Span::from(r.author_name.clone()).bold(),
                format!("  {}", short_time(&r.commented)).dim(),
            ];
            if r.comment_count > 0 {
                meta.push(format!("  {}", count(r.comment_count, "reply", "replies")).dim());
            }
            ListItem::new(Text::from(vec![
                Line::from(meta),
                Line::from(format!("  {summary}")),
            ]))
        })
        .collect();
    f.render_stateful_widget(
        List::new(items)
            .block(Block::bordered().title(" Network "))
            .highlight_style(Style::new().reversed())
            .highlight_symbol("▌"),
        list_area,
        &mut app.list,
    );

    let Some(r) = app.list.selected().and_then(|i| app.rows.get(i)) else {
        return;
    };
    let mut text = Text::default();
    if !r.title.is_empty() {
        text.push_line(Line::from(r.title.clone()).bold());
    }
    text.push_line(Line::from(vec![
        Span::from(r.author_name.clone()).bold(),
        format!(" <{}>", r.author_addr).dim(),
    ]));
    text.push_line(
        format!(
            "posted {} UTC · {} · {}",
            short_time(&r.created),
            count(r.comment_count, "reply", "replies"),
            count(r.like_count, "like", "likes")
        )
        .dim(),
    );
    text.push_line("");
    for l in plain_text(&r.body).lines() {
        text.push_line(l.to_owned());
    }
    f.render_widget(
        Paragraph::new(text)
            .wrap(Wrap { trim: false })
            .block(Block::bordered().title(" Post ")),
        preview_area,
    );
}
