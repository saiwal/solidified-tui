//! The channels page (the web's `manage` module, `/manage`): the channels of
//! this hub account (`GET /spa/manage`, hub doc `manage`, fetched while the
//! page shows) and the channels that made you their delegate.
//!
//! Switching works differently from the web, which moves the one browser
//! session to the other channel (`POST /spa/manage {switch_to}`). Here every
//! channel is its own account with its own session: Enter on a channel the
//! terminal already has switches to it; on another one the daemon signs it in
//! with this channel's stored password (IPC `add_channel`), then the TUI
//! switches when the `accounts` event arrives. `*` makes a channel the
//! account's default (outbox kind `manage_default`). New channels and
//! delegate access open on the web.

use anyhow::Result;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use ratatui::widgets::{ListState, Paragraph, Wrap};
use serde_json::Value;
use solidified_store::{Account, Action, OutboxKind};

use super::{App, Mode};

#[derive(Debug, Clone)]
pub enum Row {
    Channel(Value),
    Heading,
    Delegate(Value),
}

fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or("").trim()
}

/// The cached `/spa/manage` data, `None` before the first fetch.
fn doc(app: &App) -> Option<Value> {
    let a = app.acct()?;
    let (d, _) = app.store.doc(a, "w:manage").ok().flatten()?;
    serde_json::from_str(&d).ok()
}

/// Channels, then (when any) a heading and the delegates. A queued default
/// change shows as the default already.
fn rows(doc: &Value, queued_default: Option<i64>) -> Vec<Row> {
    let mut out: Vec<Row> = doc["channels"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|c| {
            let mut c = c.clone();
            if let Some(id) = queued_default {
                c["is_default"] = (c["channel_id"].as_i64() == Some(id)).into();
            }
            Row::Channel(c)
        })
        .collect();
    let dels = doc["delegates"].as_array().cloned().unwrap_or_default();
    if !dels.is_empty() {
        out.push(Row::Heading);
        out.extend(dels.into_iter().map(Row::Delegate));
    }
    out
}

fn queued_default(app: &App) -> Option<i64> {
    let a = app.acct()?;
    app.store
        .outbox_open(a)
        .ok()?
        .iter()
        .rev()
        .find(|r| r.kind == OutboxKind::ManageDefault)
        .and_then(|r| r.body.parse().ok())
}

fn list(app: &App) -> Option<(Value, Vec<Row>)> {
    let d = doc(app)?;
    let r = rows(&d, queued_default(app));
    Some((d, r))
}

/// Magic auth into a delegate's channel, as core's classic manage page builds
/// it (`Module/Manage.php`, with `zid` = our address): `bdest` is hex (`Module/Magic.php` hex2bin). The SPA's
/// `buildDelegateSwitchUrl` sends base64 there, which core can't decode.
fn delegate_url(me: &Account, v: &Value) -> String {
    let enc = |x: &str| {
        x.bytes()
            .map(|b| match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                    (b as char).to_string()
                }
                _ => format!("%{b:02X}"),
            })
            .collect::<String>()
    };
    let addr = enc(s(v, "address"));
    let host = me.hub.split("://").nth(1).unwrap_or(&me.hub);
    let zid = enc(&format!("{}@{host}", me.channel));
    let dest = format!("{}?zid={zid}&delegate={addr}", s(v, "url"));
    let hex: String = dest.bytes().map(|b| format!("{b:02x}")).collect();
    format!("{}/magic?f=&bdest={hex}&delegate={addr}", me.hub)
}

impl App {
    /// Makes `acct` the shown account.
    pub(super) fn switch_account(&mut self, acct: &Account) -> Result<()> {
        self.accounts = self.store.accounts()?;
        if let Some(i) = self.accounts.iter().position(|a| a == acct) {
            self.current = i;
            self.list.select(Some(0));
            self.notice = Some(format!("Now on {}.", acct.channel));
            self.reload()?;
        }
        Ok(())
    }

    /// The daemon's answer to `add_channel` (event `accounts`).
    pub(super) fn accounts_changed(&mut self, v: &Value) -> Result<()> {
        let cur = self.acct().cloned();
        self.accounts = self.store.accounts()?;
        if let Some(c) = cur
            && let Some(i) = self.accounts.iter().position(|a| *a == c)
        {
            self.current = i;
        }
        if let Some(e) = v["error"].as_str() {
            self.notice = Some(e.to_owned());
        } else if let (Some(hub), Some(nick)) = (v["hub"].as_str(), v["added"].as_str()) {
            self.switch_account(&Account {
                hub: hub.into(),
                channel: nick.into(),
            })?;
        }
        Ok(())
    }

    pub(super) fn manage_act(&mut self, a: &str) -> Result<bool> {
        let Mode::Manage(mut sel) = self.mode else {
            return Ok(false);
        };
        let Some(me) = self.acct().cloned() else {
            return Ok(false);
        };
        let rows = list(self).map(|l| l.1).unwrap_or_default();
        let last = rows.len().saturating_sub(1);
        let cur = rows.get(sel.min(last)).cloned();
        match a {
            "back" => {
                self.mode = Mode::Feed;
                return Ok(true);
            }
            "list.open" => match &cur {
                Some(Row::Channel(c)) if c["is_current"] == true => {
                    self.notice = Some("You're on this channel.".into());
                }
                Some(Row::Channel(c)) => {
                    let acct = Account {
                        hub: me.hub.clone(),
                        channel: s(c, "channel_address").to_owned(),
                    };
                    if self.store.accounts()?.contains(&acct) {
                        self.switch_account(&acct)?;
                        self.mode = Mode::Manage(0);
                        return Ok(true);
                    }
                    let args = serde_json::json!({
                        "hub": me.hub, "channel": me.channel, "nick": acct.channel,
                    });
                    self.notice = Some(
                        match super::ipc::call_with(&self.socket, "add_channel", args) {
                            Ok(_) => format!("Signing in {}…", acct.channel),
                            Err(_) => format!(
                                "No daemon: run `solidified-tui login {} --user {}`.",
                                me.hub, acct.channel
                            ),
                        },
                    );
                }
                Some(Row::Delegate(d)) => {
                    let url = delegate_url(&me, d);
                    self.notice = Some(match super::open_url(&url) {
                        Ok(()) => format!("Opened {} on the web.", s(d, "name")),
                        Err(e) => format!("Couldn't open {url}: {e}"),
                    });
                }
                _ => {}
            },
            "manage.default" => {
                if let Some(Row::Channel(c)) = &cur
                    && c["is_default"] != true
                    && let Some(id) = c["channel_id"].as_i64()
                {
                    self.enqueue(Action::ManageDefault { channel_id: id })?;
                }
            }
            "page.primary" => {
                let path = doc(self)
                    .map(|d| s(&d, "create_url").to_owned())
                    .filter(|p| p.starts_with('/'))
                    .unwrap_or_else(|| "/new_channel".into());
                let url = format!("{}{path}", me.hub);
                self.notice = Some(match super::open_url(&url) {
                    Ok(()) => "Opened the new channel form on the web.".into(),
                    Err(e) => format!("Couldn't open {url}: {e}"),
                });
            }
            _ if super::sel_act(&mut sel, last, a) => {}
            _ => return Ok(false),
        }
        if let Mode::Manage(m) = &mut self.mode {
            *m = sel;
        }
        Ok(true)
    }
}

pub fn draw(f: &mut Frame, app: &mut App, area: Rect) {
    let t = app.theme.clone();
    let Mode::Manage(sel) = app.mode else {
        return;
    };
    let focused = app.focus == super::Focus::Main;
    let blk = super::draw::block(app, "Channels", focused).style(t.base);
    let inner = blk.inner(area);
    f.render_widget(blk, area);
    let Some((d, rows)) = list(app) else {
        f.render_widget(
            Paragraph::new(Line::from(vec![
                Span::raw("  "),
                Span::styled(
                    "Not fetched yet (the daemon fetches it while this page shows).",
                    t.muted,
                ),
            ]))
            .wrap(Wrap { trim: false }),
            inner,
        );
        return;
    };
    let here = app.store.accounts().unwrap_or_default();
    let hub = app.acct().map(|a| a.hub.clone()).unwrap_or_default();
    let badge = |txt: String, st| vec![Span::styled(" · ", t.rule), Span::styled(txt, st)];
    let mut grid: Vec<super::draw::GridRow> = rows
        .iter()
        .map(|r| match r {
            Row::Channel(c) => {
                let name = s(c, "channel_name");
                let mut meta = vec![Span::styled(
                    format!("@{}", s(c, "channel_address")),
                    t.muted,
                )];
                if c["is_current"] == true {
                    meta.extend(badge("current".into(), t.accent));
                } else if here
                    .iter()
                    .any(|a| a.hub == hub && a.channel == s(c, "channel_address"))
                {
                    meta.extend(badge("signed in here".into(), t.muted));
                }
                if c["is_default"] == true {
                    meta.extend(badge("default".into(), t.muted));
                }
                for (k, what) in [("intros", "new connections"), ("notices", "unseen")] {
                    if let Some(n) = c[k].as_i64().filter(|n| *n > 0) {
                        meta.extend(badge(format!("{n} {what}"), t.warning));
                    }
                }
                super::draw::GridRow::person(
                    name,
                    s(c, "photo"),
                    vec![
                        Line::from(Span::styled(
                            name.to_owned(),
                            t.base.add_modifier(Modifier::BOLD),
                        )),
                        Line::from(meta),
                    ],
                )
            }
            Row::Heading => super::draw::GridRow::new(vec![
                Line::default(),
                Line::from(Span::styled(
                    "Delegated to you (opens on the web)",
                    t.body.heading.add_modifier(Modifier::BOLD),
                )),
            ]),
            Row::Delegate(v) => super::draw::GridRow::person(
                s(v, "name"),
                s(v, "photo"),
                vec![
                    Line::from(Span::styled(
                        s(v, "name").to_owned(),
                        t.base.add_modifier(Modifier::BOLD),
                    )),
                    Line::from(Span::styled(s(v, "address").to_owned(), t.muted)),
                ],
            ),
        })
        .collect();
    if let (Some(total), Some(limit)) = (d["total_channels"].as_i64(), d["limit"].as_i64()) {
        grid.push(super::draw::GridRow::new(vec![
            Line::default(),
            Line::from(Span::styled(
                format!("{total} of {limit} channels used"),
                t.muted,
            )),
        ]));
    }
    let mut st = ListState::default();
    st.select(focused.then_some(sel.min(rows.len().saturating_sub(1))));
    super::draw::grid_list(f, app, inner, grid, &mut st, true);
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn queued_default_wins_and_delegates_follow() {
        let doc = json!({
            "channels": [
                {"channel_id": 1, "channel_address": "a", "is_default": true},
                {"channel_id": 2, "channel_address": "b", "is_default": false}
            ],
            "delegates": [{"name": "D", "address": "d@h", "url": "https://h/channel/d"}]
        });
        let r = rows(&doc, Some(2));
        let def: Vec<bool> = r
            .iter()
            .filter_map(|r| match r {
                Row::Channel(c) => Some(c["is_default"] == true),
                _ => None,
            })
            .collect();
        assert_eq!(def, [false, true]);
        assert!(matches!(r[2], Row::Heading) && matches!(r[3], Row::Delegate(_)));
        assert_eq!(
            rows(&json!({"channels": [], "delegates": []}), None).len(),
            0
        );
    }

    #[test]
    fn delegate_link_is_core_magic_auth() {
        let v = json!({"address": "d@h", "url": "https://h/channel/d"});
        let me = Account {
            hub: "https://me.example".into(),
            channel: "spike".into(),
        };
        let hex: String = "https://h/channel/d?zid=spike%40me.example&delegate=d%40h"
            .bytes()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert_eq!(
            delegate_url(&me, &v),
            format!("https://me.example/magic?f=&bdest={hex}&delegate=d%40h")
        );
    }
}
