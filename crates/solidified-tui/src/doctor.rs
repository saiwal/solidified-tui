//! `solidified-tui doctor` (handoff §13): versions, paths, daemon, database,
//! keyring, hub and WebDAV access, notifications, image protocol.
//!
//! Changes nothing but a renewed session cookie, prints no secrets, and creates
//! no data dir or database. Every check runs even when an earlier one failed.

use std::io::IsTerminal;
use std::path::Path;

use anyhow::{Result, bail};
use solidified_store::{Account, Store};

use crate::config::{self, Config};
use crate::daemon::{Session, try_lock};
use crate::secrets::{self, Kind};
use crate::{files, ipc, notify, service};

#[derive(Default)]
struct Report {
    failed: usize,
}

impl Report {
    fn line(&self, mark: &str, what: &str, text: impl std::fmt::Display) {
        println!("{mark:<4}  {what:<13}  {text}");
    }
    fn ok(&self, what: &str, text: impl std::fmt::Display) {
        self.line("ok", what, text);
    }
    /// Worth knowing, but nothing is broken.
    fn note(&self, what: &str, text: impl std::fmt::Display) {
        self.line("note", what, text);
    }
    fn fail(&mut self, what: &str, text: impl std::fmt::Display) {
        self.failed += 1;
        self.line("FAIL", what, text);
    }
}

pub fn run() -> Result<()> {
    let mut r = Report::default();
    r.ok(
        "version",
        format!(
            "solidified-tui {} ({} {})",
            env!("CARGO_PKG_VERSION"),
            std::env::consts::OS,
            std::env::consts::ARCH
        ),
    );
    let cfg = check_config(&mut r);
    let dir = crate::data_dir()?;
    if dir.is_dir() {
        r.ok("data", dir.display());
        check_daemon(&mut r, &dir);
        if let Some(store) = check_db(&mut r, &dir.join("solidified-tui.db")) {
            check_accounts(&mut r, &cfg, &store, &dir)?;
        }
    } else {
        r.note(
            "data",
            format!("{} doesn't exist yet; run `login`", dir.display()),
        );
    }
    match notify::probe() {
        _ if !cfg.notifications.desktop => r.note("notifications", "off in config.toml"),
        Ok(server) => r.ok("notifications", server),
        Err(e) => r.note("notifications", format!("no desktop alerts: {e}")),
    }
    // Last: the query reads the terminal's answer from stdin.
    check_images(&r, &cfg);
    if r.failed > 0 {
        bail!("{} check(s) failed", r.failed);
    }
    Ok(())
}

fn check_config(r: &mut Report) -> Config {
    let path = config::path();
    let shown = path
        .as_deref()
        .map_or("no config directory".into(), |p| p.display().to_string());
    for w in crate::tui::key_problems() {
        r.fail("keybinds", w);
    }
    match config::load(path.as_deref()) {
        Ok(c) => {
            let absent = path.is_none_or(|p| !p.exists());
            let tail = if absent { " (absent: defaults)" } else { "" };
            r.ok("config", format!("{shown}{tail}"));
            c
        }
        Err(e) => {
            r.fail("config", format!("{e:#}"));
            Config::default()
        }
    }
}

fn check_daemon(r: &mut Report, dir: &Path) {
    match ipc::call(&ipc::socket_path(dir), "status") {
        Ok(v) => {
            let last = v["last_sync"].as_i64().map_or("never".into(), crate::ago);
            r.ok("daemon", format!("running, last sync {last}"));
            if let Some(e) = v["error"].as_str() {
                r.fail("daemon", e);
            }
        }
        Err(e) => match try_lock(dir) {
            Ok(Some(_)) => r.note("daemon", "not running (`solidified-tui daemon install`)"),
            Ok(None) => r.fail(
                "daemon",
                format!("a process holds the data dir but isn't answering: {e:#}"),
            ),
            Err(e) => r.fail("daemon", format!("{e:#}")),
        },
    }
    match service::installed() {
        Some(p) => r.ok("service", p.display()),
        None => r.note(
            "service",
            "not installed; the daemon doesn't start at login",
        ),
    }
}

fn check_db(r: &mut Report, path: &Path) -> Option<Store> {
    if !path.exists() {
        r.note("database", "not created yet; run `solidified-tui login`");
        return None;
    }
    let size = std::fs::metadata(path).map_or(0, |m| m.len()) as f64 / 1e6;
    let store = match Store::open(path) {
        Ok(s) => s,
        Err(e) => {
            r.fail("database", format!("{}: {e}", path.display()));
            return None;
        }
    };
    match store.integrity() {
        Ok(p) if p.is_empty() => r.ok("database", format!("intact, {size:.1} MB")),
        Ok(p) => r.fail("database", format!("damaged: {}", p.join("; "))),
        Err(e) => r.fail("database", e),
    }
    Some(store)
}

fn check_accounts(r: &mut Report, cfg: &Config, store: &Store, dir: &Path) -> Result<()> {
    let roots = match files::configured(&cfg.files, store, dir) {
        Ok(v) => v,
        Err(e) => {
            r.fail("files", format!("{e:#}"));
            Vec::new()
        }
    };
    for c in &roots {
        if c.root.local.is_dir() {
            r.ok("files", files::label(c));
        } else {
            r.fail("files", format!("{}: no local folder", files::label(c)));
        }
    }
    let accounts = match store.accounts() {
        Ok(a) => a,
        Err(e) => {
            r.fail("accounts", e);
            return Ok(());
        }
    };
    if accounts.is_empty() {
        r.note("accounts", "none; run `solidified-tui login`");
    }
    let http = solidified_api::http_client()?;
    let rt = crate::runtime()?;
    for acct in accounts {
        let syncs = roots.iter().any(|c| c.acct == acct);
        check_account(r, &rt, &http, &acct, syncs);
    }
    Ok(())
}

fn check_account(
    r: &mut Report,
    rt: &tokio::runtime::Runtime,
    http: &solidified_api::HttpClient,
    acct: &Account,
    syncs_files: bool,
) {
    let name = format!("{} on {}", acct.channel, acct.hub);
    let mut s = match Session::load(acct, http) {
        Ok(Some(s)) => s,
        Ok(None) => return r.note("account", format!("{name}: logged out")),
        Err(e) => return r.fail("keyring", format!("{name}: {e:#}")),
    };
    // Needs a login (`Handlers/Notifications.php` `requireLocalGet`; `/spa/nav`
    // and `/spa/pconfig` also answer guests), so an expired session is renewed
    // here like in a sync. Marks nothing seen.
    let hub = rt.block_on(s.client.notifications());
    if let Some(cookie) = s.changed_session()
        && let Err(e) = secrets::save(acct, Kind::Session, &cookie)
    {
        r.fail("keyring", format!("{name}: {e:#}"));
    }
    if let Err(e) = hub {
        return r.fail("hub", format!("{name}: {e}"));
    }
    r.ok("hub", format!("{name}: signed in"));

    let dav = solidified_dav::Dav::new(s.client.clone(), &acct.channel);
    let problem = match rt.block_on(dav.stat("")) {
        Ok(Some(_)) => {
            return r.ok(
                "webdav",
                format!("{name}: reachable (signs in with your full account password)"),
            );
        }
        Ok(None) => "no such folder on the hub".to_owned(),
        Err(e) => e.to_string(),
    };
    if syncs_files {
        r.fail("webdav", format!("{name}: {problem}"));
    } else {
        r.note("webdav", format!("{name}: {problem} (no synced folders)"));
    }
}

fn check_images(r: &Report, cfg: &Config) {
    if !cfg.ui.images {
        return r.note("images", "off in config.toml");
    }
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        return r.note("images", "not checked: run doctor in a terminal");
    }
    match ratatui_image::picker::Picker::from_query_stdio() {
        Ok(p) => r.ok("images", format!("{:?}", p.protocol_type())),
        Err(e) => r.note(
            "images",
            format!("Halfblocks (the terminal query failed: {e})"),
        ),
    }
}
