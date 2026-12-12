//! The help page (the web's `help` module, `/help`): the hub's user docs.
//! The topic tree (`GET /spa/help/nav`, hub doc `help_nav`) beside the
//! selected topic (`GET /spa/help/topic?format=raw`, hub doc
//! `help:<path>`), both fetched while the page shows. Topics are Markdown,
//! shown as typed (it reads fine as plain text). Read only.

use anyhow::Result;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use ratatui::widgets::{ListState, Paragraph, Wrap};
use serde_json::Value;

use super::{App, Mode};

#[derive(Debug, Clone, Default)]
pub struct Help {
    pub sel: usize,
    pub scroll: u16,
}

/// One line of the tree: depth, label, topic path (`None`: a folder
/// without a page of its own).
type Node = (usize, String, Option<String>);

fn flatten(nodes: &Value, depth: usize, out: &mut Vec<Node>) {
    for n in nodes.as_array().into_iter().flatten() {
        let path = (n["hasContent"] == true)
            .then(|| {
                n["path"]
                    .as_str()
                    .unwrap_or("")
                    .trim_matches('/')
                    .to_owned()
            })
            .filter(|p| !p.is_empty());
        out.push((depth, n["label"].as_str().unwrap_or("").to_owned(), path));
        flatten(&n["children"], depth + 1, out);
    }
}

fn doc(app: &App, name: &str) -> Option<Value> {
    let a = app.acct()?;
    app.doc_json(a, &format!("w:{name}"))
}

fn tree(app: &App) -> Vec<Node> {
    let mut out = Vec::new();
    if let Some(d) = doc(app, "help_nav") {
        flatten(&d["tree"], 0, &mut out);
    }
    out
}

impl Help {
    pub fn docs(&self, app: &App) -> Vec<String> {
        let t = tree(app);
        let mut v = vec!["help_nav".to_owned()];
        if let Some((_, _, Some(p))) = t.get(self.sel.min(t.len().saturating_sub(1))) {
            v.push(format!("help:{p}"));
        }
        v
    }
}

impl App {
    pub(super) fn help_act(&mut self, a: &str) -> Result<bool> {
        let last = tree(self).len().saturating_sub(1);
        let Mode::Help(h) = &mut self.mode else {
            return Ok(false);
        };
        match a {
            "reader.down" => h.scroll = h.scroll.saturating_add(10),
            "reader.up" => h.scroll = h.scroll.saturating_sub(10),
            _ if super::sel_act(&mut h.sel, last, a) => h.scroll = 0,
            _ => return Ok(false),
        }
        if let Some(acct) = self.acct().cloned() {
            self.want_docs(&acct);
        }
        Ok(true)
    }
}

pub fn draw(f: &mut Frame, app: &mut App, area: Rect) {
    let t = app.theme.clone();
    let Mode::Help(h) = &app.mode else {
        return;
    };
    let h = h.clone();
    let focused = app.focus == super::Focus::Main;
    let blk = super::draw::block(app, "Help", focused).style(t.base);
    let inner = blk.inner(area);
    f.render_widget(blk, area);
    let nodes = tree(app);
    if nodes.is_empty() {
        f.render_widget(
            Paragraph::new(Line::from(vec![
                Span::raw("  "),
                Span::styled(
                    "Not fetched yet (the daemon fetches it while this page shows).",
                    t.muted,
                ),
            ])),
            inner,
        );
        return;
    }
    let [list_area, sep, read_area] = Layout::horizontal([
        Constraint::Percentage(30),
        Constraint::Length(3),
        Constraint::Fill(1),
    ])
    .areas(inner);
    let sel = h.sel.min(nodes.len() - 1);
    let grid = nodes
        .iter()
        .map(|(depth, label, path)| {
            let style = if path.is_some() {
                t.base
            } else {
                t.body.heading.add_modifier(Modifier::BOLD)
            };
            super::draw::GridRow::new(vec![Line::from(Span::styled(
                format!("{}{label}", "  ".repeat(*depth)),
                style,
            ))])
        })
        .collect();
    let mut list = ListState::default();
    list.select(focused.then_some(sel));
    super::draw::grid_list(f, app, list_area, grid, &mut list, false);
    let rule: Vec<Line> = (0..sep.height)
        .map(|_| Line::from(Span::styled(" │ ", t.rule)))
        .collect();
    f.render_widget(Paragraph::new(rule), sep);

    let width = read_area.width.min(super::post::MEASURE);
    let lines: Vec<Line> = match &nodes[sel].2 {
        None => vec![Line::from(Span::styled(
            "A folder: pick one of its topics.",
            t.muted,
        ))],
        Some(p) => match doc(app, &format!("help:{p}")) {
            None => vec![Line::from(Span::styled("Not fetched yet.", t.muted))],
            Some(d) => {
                let mut v = vec![
                    Line::from(Span::styled(
                        d["title"].as_str().unwrap_or(&nodes[sel].1).to_owned(),
                        t.body.heading,
                    )),
                    Line::raw(""),
                ];
                v.extend(
                    d["content"]
                        .as_str()
                        .unwrap_or("")
                        .lines()
                        // Section markers for the web's anchors.
                        .filter(|l| !(l.starts_with("<!--") && l.ends_with("-->")))
                        .map(|l| Line::from(Span::styled(l.to_owned(), t.base))),
                );
                v
            }
        },
    };
    f.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .scroll((h.scroll, 0)),
        Rect { width, ..read_area },
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn tree_flattens_with_depth() {
        let t = json!([
            {"label": "Basics", "path": "1-basics", "hasContent": false, "children": [
                {"label": "Network", "path": "1-basics/network", "hasContent": true, "children": []}
            ]}
        ]);
        let mut out = Vec::new();
        flatten(&t, 0, &mut out);
        assert_eq!(out[0], (0, "Basics".into(), None));
        assert_eq!(
            out[1],
            (1, "Network".into(), Some("1-basics/network".into()))
        );
    }
}
