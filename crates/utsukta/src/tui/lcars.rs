//! The LCARS frame (`[ui] frame = "lcars"`), after the web SPA's Stardate theme
//! (`hubzilla-spa/themes/stardate`): an elbow joining a top bar and a left
//! column of pills, a lower elbow into a bottom bar, upper-case labels on the
//! chrome only, and a live stardate. Works with any palette: the frame colours
//! come from `Theme::frame` (accent, accent text, muted, subtle, warning), which
//! for the `stardate` palette are LCARS orange, peach, lavender, violet, tan.

use chrono::{DateTime, Datelike, TimeZone, Utc};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Block;
use unicode_width::UnicodeWidthStr;

use super::draw::{key_hint, status_spans};
use super::{App, Mode};

/// Width of the left column (pills).
const COL: u16 = 16;

/// The web theme's stardate (`themes/stardate/src/stardate.ts`): TNG-aligned,
/// 41000.0 at the start of 1987, +1000 per year, the year's elapsed fraction after.
pub fn stardate(now: DateTime<Utc>) -> String {
    let y = now.year();
    let start = Utc.with_ymd_and_hms(y, 1, 1, 0, 0, 0).single();
    let end = Utc.with_ymd_and_hms(y + 1, 1, 1, 0, 0, 0).single();
    let frac = match (start, end) {
        (Some(s), Some(e)) => {
            (now - s).num_milliseconds() as f64 / (e - s).num_milliseconds() as f64
        }
        _ => 0.0,
    };
    format!("{:.1}", 1000.0 * f64::from(y - 1946) + 1000.0 * frac)
}

/// Draws the chrome and returns the content area, or `None` when the terminal
/// is too small for it (the caller falls back to the plain frame).
pub(super) fn chrome(f: &mut Frame, app: &App, area: Rect) -> Option<Rect> {
    if area.width < 60 || area.height < 12 {
        return None;
    }
    let t = &app.theme;
    let colour = |i: usize| t.frame[i % t.frame.len()];
    // No palette (terminal theme, NO_COLOR): reverse video keeps the shapes.
    let solid = |c: Color| match c {
        Color::Reset => Style::new().add_modifier(Modifier::REVERSED),
        c => Style::new().bg(c).fg(t.frame_fg),
    };
    let (x0, y0, w, h) = (area.x, area.y, area.width, area.height);
    let bottom = y0 + h - 2;
    let row = |y: u16, x: u16, width: u16| Rect::new(x, y, width, 1);
    let fill = |f: &mut Frame, r: Rect, s: Style| f.render_widget(Block::new().style(s), r);
    let text = |f: &mut Frame, r: Rect, s: &str, st: Style| {
        f.render_widget(Line::from(Span::styled(s.to_owned(), st)), r)
    };

    // Top bar, joined to the column by the upper elbow.
    let top = solid(colour(0));
    fill(f, row(y0, x0, w), top);
    text(
        f,
        row(y0, x0 + 1, COL),
        "UTSUKTA",
        top.add_modifier(Modifier::BOLD),
    );
    let view = match app.mode {
        Mode::Feed => "NETWORK",
        Mode::Compose { .. } => "COMPOSE",
        Mode::Outbox { .. } => "OUTBOX",
        Mode::Notifications { .. } => "NOTIFICATIONS",
        Mode::Links { .. } => "LINKS",
        Mode::Files { .. } => "FILES",
        Mode::Thread { .. } => "THREAD",
        Mode::Connections { .. } => "CONNECTIONS",
        Mode::Chat { .. } | Mode::ChatRoom { .. } => "CHAT",
    };
    let who = app
        .acct()
        .map(|a| {
            format!(
                "{}@{}",
                a.channel,
                a.hub.split("://").nth(1).unwrap_or(&a.hub)
            )
        })
        .unwrap_or_default()
        .to_uppercase();
    text(
        f,
        row(y0, x0 + COL + 2, w.saturating_sub(COL + 2)),
        &format!("{view} · {who}"),
        top,
    );
    let sd = format!(" STARDATE {} ", stardate(Utc::now()));
    let sdw = sd.width() as u16;
    if w > COL + sdw + 30 {
        let x = x0 + w - sdw - 2;
        fill(f, row(y0, x - 1, 1), t.base); // the gap between bar segments
        text(
            f,
            row(y0, x, sdw),
            &sd,
            solid(colour(1)).add_modifier(Modifier::BOLD),
        );
    }
    fill(f, row(y0 + 1, x0, COL - 1), top);
    f.render_widget(
        Span::styled("▀", Style::new().fg(colour(0)).patch(t.base)),
        row(y0 + 1, x0 + COL - 1, 1),
    );

    // Pills: one per view, the active one in the accent colour.
    let pills: [(&str, &str, bool); 8] = [
        ("NETWORK", "", matches!(app.mode, Mode::Feed)),
        (
            "NOTIFY",
            "N",
            matches!(app.mode, Mode::Notifications { .. }),
        ),
        ("OUTBOX", "O", matches!(app.mode, Mode::Outbox { .. })),
        ("COMPOSE", "C", matches!(app.mode, Mode::Compose { .. })),
        ("LINKS", "L", matches!(app.mode, Mode::Links { .. })),
        ("FILES", "F", matches!(app.mode, Mode::Files { .. })),
        ("SYNC", "S", false),
        ("THEME", "T", false),
    ];
    let mut y = y0 + 3;
    for (i, (label, key, active)) in pills.iter().enumerate() {
        if y + 2 >= bottom {
            break;
        }
        let st = if *active {
            solid(colour(0)).add_modifier(Modifier::BOLD)
        } else {
            solid(colour(1 + i % 4))
        };
        fill(f, row(y, x0, COL - 1), st);
        let pad = (COL as usize).saturating_sub(label.len() + key.len() + 3);
        text(
            f,
            row(y, x0, COL - 1),
            &format!(" {label}{}{key} ", " ".repeat(pad)),
            st,
        );
        y += 2;
    }
    // The column continues down to the lower elbow.
    let filler = solid(colour(3));
    for yy in y..bottom.saturating_sub(1) {
        fill(f, row(yy, x0, COL - 1), filler);
    }

    // Lower elbow into the bottom bar, which carries the status line.
    let low = solid(colour(2));
    fill(f, row(bottom - 1, x0, COL - 1), low);
    f.render_widget(
        Span::styled("▄", Style::new().fg(colour(2)).patch(t.base)),
        row(bottom - 1, x0 + COL - 1, 1),
    );
    fill(f, row(bottom, x0, w), low);
    let accounts = format!(" {} ACCT", app.accounts.len());
    text(
        f,
        row(bottom, x0, COL),
        &accounts,
        low.add_modifier(Modifier::BOLD),
    );
    // Status on the bar: keep the words and weights, drop per-state colours
    // (they'd clash with the bar colour); OFFLINE/FAILED stay upper-case and bold.
    let spans: Vec<Span> = status_spans(app, low)
        .into_iter()
        .map(|s| Span::styled(s.content, low.add_modifier(s.style.add_modifier)))
        .collect();
    f.render_widget(
        Line::from(spans),
        row(bottom, x0 + COL + 1, w.saturating_sub(COL + 1)),
    );
    f.render_widget(
        Line::from(key_hint(app)).style(t.muted),
        row(y0 + h - 1, x0, w),
    );

    Some(Rect::new(
        x0 + COL + 1,
        y0 + 1,
        w.saturating_sub(COL + 1),
        h.saturating_sub(3),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stardate_matches_the_web_formula() {
        let at = |y, m, d| Utc.with_ymd_and_hms(y, m, d, 0, 0, 0).unwrap();
        assert_eq!(stardate(at(1987, 1, 1)), "41000.0");
        assert_eq!(stardate(at(2026, 1, 1)), "80000.0");
        // 2026 isn't a leap year: day 182 of 365 → .4986
        assert_eq!(stardate(at(2026, 7, 2)), "80498.6");
    }
}
