// matrix-sdk's sync futures nest deeper than the default 128 (mxworker.rs).
#![recursion_limit = "256"]

mod config;
mod daemon;
mod doctor;
mod files;
mod ipc;
mod matrix;
mod media;
#[cfg(all(unix, not(target_os = "macos")))]
mod mpris;
mod mxworker;
mod notify;
mod player;
mod secrets;
mod service;
mod tui;

use std::io::{BufRead, IsTerminal, Read, Write};
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use daemon::{Session, try_lock, unix_now};
use secrets::Kind;
use solidified_api::{Client, Credentials, Hub, SessionAuth, http_client};
use solidified_store::{Account, Action, OutboxState, Store};

#[derive(Parser)]
#[command(version, about = "Terminal client for Hubzilla-Solidified hubs")]
struct Cli {
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Open the terminal UI (the default)
    Tui,
    /// Log in to a hub; the session and password go to the OS keyring
    Login {
        /// Hub address, e.g. hub.example.org
        hub: Option<String>,
        /// Email address or channel nickname
        #[arg(long)]
        user: Option<String>,
        /// Read the password from the first line of stdin instead of prompting
        #[arg(long)]
        password_stdin: bool,
    },
    /// Remove an account's stored session and password (cached posts stay)
    Logout {
        /// `channel` or `channel@host`; may be omitted when there is one account
        account: Option<String>,
    },
    /// Send queued posts and fetch new ones now (asks the daemon if it is running)
    Sync,
    /// Queue a new post and send it (offline: it is sent at the next sync)
    Post {
        /// Post text (BBCode). Omit or use `-` to read it from stdin
        text: Option<String>,
        #[arg(long, default_value = "")]
        title: String,
        /// `channel` or `channel@host`; may be omitted when there is one account
        #[arg(long)]
        account: Option<String>,
    },
    /// Run the background sync daemon in the foreground, or `daemon install`
    /// to start it at login (systemd user unit / launchd agent)
    Daemon {
        #[command(subcommand)]
        action: Option<DaemonCmd>,
    },
    /// Show daemon state and queued or failed actions
    Status,
    /// Check the setup: config, database, daemon, keyring, hub, WebDAV,
    /// notifications, images; exit 1 on a problem
    Doctor,
    /// Synced folders: status, or `files sync [--confirm-deletes]`
    Files {
        #[command(subcommand)]
        action: Option<FilesCmd>,
    },
    /// List the colour themes for `[ui] theme` in config.toml
    Themes,
    /// Print every key binding (keybinds.toml merged over the defaults)
    Keys {
        /// Only check keybinds.toml; exit 1 on a problem
        #[arg(long)]
        check: bool,
    },
    /// Jellyfin: `jf login [server]`, `jf logout`
    Jf {
        #[command(subcommand)]
        action: JfCmd,
    },
    /// Matrix (Messenger's Matrix tab): `mx login @you:server`, `mx recover`, `mx logout`
    Mx {
        #[command(subcommand)]
        action: MxCmd,
    },
    /// The daemon's Matrix process (started by the daemon, not by hand)
    #[command(hide = true)]
    MatrixWorker {
        /// Desktop alerts only for events after this (Unix ms)
        #[arg(long, default_value_t = 0)]
        since: u64,
    },
}

#[derive(Subcommand)]
enum DaemonCmd {
    /// Start the daemon at login and now (systemd user unit / launchd agent)
    Install,
    /// Stop it and remove the service file
    Uninstall,
}

#[derive(Subcommand)]
enum MxCmd {
    /// Sign in as a new device of this data dir; the token and the key of the
    /// local E2EE store go to the OS keyring (the password is not stored).
    Login {
        /// Your Matrix ID, e.g. @alice:matrix.org
        user: Option<String>,
        /// Homeserver URL, when the ID's server has no .well-known
        #[arg(long)]
        homeserver: Option<String>,
        /// Read the password from the first line of stdin instead of prompting
        #[arg(long)]
        password_stdin: bool,
        /// Sign in through the browser (single sign-on) even if the server
        /// also takes passwords; used anyway when it offers only SSO
        #[arg(long)]
        sso: bool,
    },
    /// Verify this device and unlock older encrypted messages with your
    /// recovery key or passphrase (Element: Settings → Encryption)
    Recover {
        /// Read the key from the first line of stdin instead of prompting
        #[arg(long)]
        key_stdin: bool,
    },
    /// Verify this device by comparing emoji with another of your devices
    Verify,
    /// Sign out: ends the device on the server and deletes its keys here
    Logout,
}

#[derive(Subcommand)]
enum JfCmd {
    /// Sign in to a Jellyfin server; the token goes to the OS keyring (the
    /// password is used once and not stored). Replaces an earlier sign-in.
    Login {
        /// Server address, e.g. jellyfin.lan:8096 (https:// unless given)
        server: Option<String>,
        #[arg(long)]
        user: Option<String>,
        /// Read the password from the first line of stdin instead of prompting
        #[arg(long)]
        password_stdin: bool,
    },
    /// Sign out: ends the session on the server and forgets the token
    Logout,
}

#[derive(Subcommand)]
enum FilesCmd {
    /// Sync the folders now (asks the daemon if it is running)
    Sync {
        /// Also run deletes that were held by the mass-delete guard
        #[arg(long)]
        confirm_deletes: bool,
    },
}

fn main() -> Result<()> {
    match Cli::parse().cmd.unwrap_or(Cmd::Tui) {
        Cmd::Tui => {
            let cfg = config::load(config::path().as_deref())?;
            let store = open_store()?;
            let accounts = store.accounts()?;
            let dir = ensure_data_dir()?;
            let roots = files::configured(&cfg.files, &store, &dir)?;
            tui::run(
                store,
                accounts,
                ipc::socket_path(&dir),
                media::dir(&dir),
                &cfg.ui,
                roots,
            )
        }
        Cmd::Themes => {
            for name in solidified_render::builtin_names() {
                println!("{name}");
            }
            if let Some(d) = config::themes_dir() {
                println!(
                    "(custom palettes: {}/<name>.toml, same keys as the built-ins)",
                    d.display()
                );
            }
            Ok(())
        }
        Cmd::Login {
            hub,
            user,
            password_stdin,
        } => login(hub, user, password_stdin),
        Cmd::Logout { account } => logout(account.as_deref()),
        Cmd::Sync => sync(),
        Cmd::Post {
            text,
            title,
            account,
        } => post(text, title, account.as_deref()),
        Cmd::Daemon { action: None } => daemon::run(&ensure_data_dir()?),
        Cmd::Daemon {
            action: Some(DaemonCmd::Install),
        } => service::install(&ensure_data_dir()?),
        Cmd::Daemon {
            action: Some(DaemonCmd::Uninstall),
        } => service::uninstall(),
        Cmd::Status => status(),
        Cmd::Doctor => doctor::run(),
        Cmd::Keys { check } => tui::keys(check),
        Cmd::Files { action: None } => {
            let cfg = config::load(config::path().as_deref())?;
            let store = open_store()?;
            files::print_status(
                &store,
                &files::configured(&cfg.files, &store, &ensure_data_dir()?)?,
            );
            Ok(())
        }
        Cmd::Files {
            action: Some(FilesCmd::Sync { confirm_deletes }),
        } => files_sync(confirm_deletes),
        Cmd::Jf {
            action:
                JfCmd::Login {
                    server,
                    user,
                    password_stdin,
                },
        } => jf_login(server, user, password_stdin),
        Cmd::Jf {
            action: JfCmd::Logout,
        } => jf_logout(),
        Cmd::Mx { action } => mx(action),
        Cmd::MatrixWorker { since } => mxworker::run(&ensure_data_dir()?, since),
    }
}

/// The password from stdin (piped or `--password-stdin`) or a hidden prompt.
fn read_password(from_stdin: bool) -> Result<String> {
    Ok(if from_stdin || !std::io::stdin().is_terminal() {
        let mut s = String::new();
        std::io::stdin().lock().read_line(&mut s)?;
        s.trim_end_matches(['\r', '\n']).to_owned()
    } else {
        rpassword::prompt_password("Password: ")?
    })
}

fn jf_login(server: Option<String>, user: Option<String>, password_stdin: bool) -> Result<()> {
    use std::hash::{BuildHasher, Hasher};
    let server = match server {
        Some(s) => s,
        None => prompt("Jellyfin server")?,
    };
    let user = match user {
        Some(u) => u,
        None => prompt("User")?,
    };
    let password = read_password(password_stdin)?;
    if server.is_empty() || user.is_empty() {
        bail!("server and user are required");
    }
    // One device id per sign-in: Jellyfin keys sessions (and SyncPlay) by it.
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u128(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos(),
    );
    let device_id = format!("solidified-tui-{:016x}", h.finish());
    let http = http_client()?;
    let s = runtime()?.block_on(solidified_api::jellyfin::authenticate(
        &http,
        &server,
        &user,
        &password,
        &device_id,
        "solidified-tui",
    ))?;
    // Replacing a sign-in: end the old session on its server (best effort).
    if let Ok(Some(old)) = secrets::jellyfin_load()
        && let Ok(old) = serde_json::from_str(&old)
    {
        let _ = runtime()?.block_on(solidified_api::jellyfin::Jellyfin::new(http, old).logout());
    }
    secrets::jellyfin_save(Some(&serde_json::to_string(&s)?))?;
    let _ = ipc::call(&ipc::socket_path(&ensure_data_dir()?), "jf_reload");
    println!("Signed in to {} ({}) as {}.", s.name, s.server, s.user_name);
    Ok(())
}

fn jf_logout() -> Result<()> {
    let Some(raw) = secrets::jellyfin_load()? else {
        println!("Not signed in to Jellyfin.");
        return Ok(());
    };
    if let Ok(s) = serde_json::from_str(&raw) {
        let jf = solidified_api::jellyfin::Jellyfin::new(http_client()?, s);
        if let Err(e) = runtime()?.block_on(jf.logout()) {
            eprintln!("Couldn't end the session on the server ({e}); forgetting it here anyway.");
        }
    }
    secrets::jellyfin_save(None)?;
    let _ = ipc::call(&ipc::socket_path(&ensure_data_dir()?), "jf_reload");
    println!("Signed out of Jellyfin.");
    Ok(())
}

fn mx(action: MxCmd) -> Result<()> {
    let dir = ensure_data_dir()?;
    let socket = ipc::socket_path(&dir);
    // The daemon's worker holds the SDK store: let it go first.
    let _ = ipc::call(&socket, "mx_reload");
    let r = match action {
        MxCmd::Login {
            user,
            homeserver,
            password_stdin,
            sso,
        } => {
            let user = match user {
                Some(u) => u,
                None => prompt("Matrix ID (@you:server)")?,
            };
            if !user.starts_with('@') || !user.contains(':') {
                bail!("a Matrix ID looks like @you:matrix.org");
            }
            mxworker::login(&dir, &user, homeserver.as_deref(), sso, || {
                read_password(password_stdin)
            })
            .map(|id| {
                println!("Signed in to Matrix as {id}.");
                println!(
                    "Encrypted rooms: run `solidified-tui mx recover` with your recovery key to read older messages."
                );
            })
        }
        MxCmd::Recover { key_stdin } => {
            let key = if key_stdin || !std::io::stdin().is_terminal() {
                read_password(true)?
            } else {
                rpassword::prompt_password("Recovery key or passphrase: ")?
            };
            mxworker::recover(&dir, key.trim()).map(|()| {
                println!("This device is verified; older encrypted messages will decrypt.")
            })
        }
        MxCmd::Verify => mxworker::verify(&dir, |emoji| {
            println!("\n  {emoji}\n");
            print!("Does your other device show the same emoji, in this order? [y/N] ");
            let _ = std::io::stdout().flush();
            let mut a = String::new();
            let _ = std::io::stdin().lock().read_line(&mut a);
            a.trim().eq_ignore_ascii_case("y")
        })
        .map(|()| println!("This device is verified.")),
        MxCmd::Logout => mxworker::logout(&dir).map(|was| {
            println!(
                "{}",
                if was {
                    "Signed out of Matrix."
                } else {
                    "Not signed in to Matrix."
                }
            )
        }),
    };
    let _ = ipc::call(&socket, "mx_reload");
    r
}

fn runtime() -> Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?)
}

fn data_dir() -> Result<PathBuf> {
    if let Some(d) = std::env::var_os("SOLIDIFIED_TUI_DATA_DIR") {
        return Ok(d.into());
    }
    directories::ProjectDirs::from("", "", "solidified-tui")
        .map(|p| p.data_dir().to_owned())
        .context("cannot determine a data directory; set SOLIDIFIED_TUI_DATA_DIR")
}

fn ensure_data_dir() -> Result<PathBuf> {
    let dir = data_dir()?;
    std::fs::create_dir_all(&dir).with_context(|| format!("cannot create {}", dir.display()))?;
    Ok(dir)
}

fn open_store() -> Result<Store> {
    let path = ensure_data_dir()?.join("solidified-tui.db");
    Store::open(&path).with_context(|| format!("cannot open {}", path.display()))
}

fn prompt(label: &str) -> Result<String> {
    print!("{label}: ");
    std::io::stdout().flush()?;
    let mut s = String::new();
    std::io::stdin().lock().read_line(&mut s)?;
    Ok(s.trim().to_owned())
}

fn login(hub: Option<String>, user: Option<String>, password_stdin: bool) -> Result<()> {
    let hub = Hub::parse(&match hub {
        Some(h) => h,
        None => prompt("Hub")?,
    })?;
    let username = match user {
        Some(u) => u,
        None => prompt("Email or channel")?,
    };
    let password = read_password(password_stdin)?;
    if username.is_empty() || password.is_empty() {
        bail!("username and password are required");
    }
    let creds = Credentials { username, password };

    let http = http_client()?;
    let (auth, nick, viewer) = runtime()?.block_on(async {
        let (auth, nick) = SessionAuth::login(http.clone(), hub.clone(), creds.clone()).await?;
        let client = Client::new(http, hub.clone(), auth);
        let viewer = client.viewer().await?;
        anyhow::Ok((client, nick, viewer))
    })?;
    if viewer.uid == 0 {
        bail!("the hub accepted the login but the session is not authenticated");
    }

    let acct = Account {
        hub: hub.to_string(),
        channel: nick,
    };
    secrets::save(&acct, Kind::Session, &auth.auth().session().to_string())?;
    secrets::save(&acct, Kind::Password, &creds.password)?;
    open_store()?.add_account(&acct, &viewer.name)?;
    println!(
        "Logged in as {} ({}). Run `solidified-tui sync` to fetch posts.",
        viewer.name, viewer.addr
    );
    Ok(())
}

pub(crate) fn find_account(store: &Store, query: Option<&str>) -> Result<Account> {
    let all = store.accounts()?;
    let host = |a: &Account| a.hub.split("://").nth(1).unwrap_or(&a.hub).to_owned();
    let matches: Vec<_> = all
        .into_iter()
        .filter(|a| match query {
            None => true,
            Some(q) => q == a.channel || q == format!("{}@{}", a.channel, host(a)),
        })
        .collect();
    match matches.as_slice() {
        [a] => Ok(a.clone()),
        [] => bail!("no matching account; see `solidified-tui login`"),
        _ => bail!(
            "several accounts match; name one of: {}",
            matches
                .iter()
                .map(|a| format!("{}@{}", a.channel, host(a)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

fn logout(query: Option<&str>) -> Result<()> {
    let acct = find_account(&open_store()?, query)?;
    secrets::delete(&acct, Kind::Session)?;
    secrets::delete(&acct, Kind::Password)?;
    println!(
        "Removed stored credentials for {} on {}.",
        acct.channel, acct.hub
    );
    Ok(())
}

fn sync() -> Result<()> {
    let dir = ensure_data_dir()?;
    let Some(_lock) = try_lock(&dir)? else {
        ipc::call(&ipc::socket_path(&dir), "sync_now").context(
            "another solidified-tui process holds the data directory and isn't answering",
        )?;
        println!("The daemon is running; asked it to sync now.");
        return Ok(());
    };
    let cfg = config::load(config::path().as_deref())?;
    let images = cfg.ui.images;
    let mut store = open_store()?;
    let roots = files::configured(&cfg.files, &store, &dir)?;
    let accounts = store.accounts()?;
    if accounts.is_empty() {
        bail!("no accounts; run `solidified-tui login` first");
    }
    let rt = runtime()?;
    let http = http_client()?;
    let mut failed = false;
    for acct in accounts {
        let name = format!("{}@{}", acct.channel, acct.hub);
        let Some(mut s) = Session::load(&acct, &http)? else {
            println!("{name}: logged out, skipped");
            continue;
        };
        let result = rt.block_on(async {
            let r = solidified_sync::sync_account(&s.client, &mut store, &acct, unix_now()).await?;
            // Same image cache the daemon fills, so the TUI shows them either way.
            let media = match images {
                true => Some(
                    media::prefetch(&store, &s.client, &acct, &media::dir(&dir), media::PER_SYNC)
                        .await,
                ),
                false => None,
            };
            Ok::<_, solidified_sync::SyncError>((r, media))
        });
        if let Some(cookie) = s.changed_session() {
            secrets::save(&acct, Kind::Session, &cookie)?;
        }
        match result {
            Ok(((f, p), media)) => {
                println!(
                    "{name}: {} posts fetched, {} new or changed",
                    p.fetched, p.changed
                );
                if let Some(m) = media.filter(|m| m.fetched + m.failed > 0) {
                    println!(
                        "{name}: {} images cached, {} not available (retried tomorrow)",
                        m.fetched, m.failed
                    );
                }
                if f.sent + f.failed + f.unknown + f.retrying > 0 {
                    println!(
                        "{name}: outbox: {} sent, {} failed, {} retrying, {} awaiting check",
                        f.sent, f.failed, f.retrying, f.unknown
                    );
                }
                failed |= f.failed > 0 || f.auth_failed;
            }
            Err(e) => {
                failed = true;
                eprintln!("{name}: {e}");
            }
        }
        failed |= file_passes(&rt, &store, &s, &roots, false);
        if let Some(cookie) = s.changed_session() {
            secrets::save(&acct, Kind::Session, &cookie)?;
        }
    }
    if failed {
        std::process::exit(1);
    }
    Ok(())
}

/// Runs the account's synced folders and prints each result. True if any stopped or failed.
fn file_passes(
    rt: &tokio::runtime::Runtime,
    store: &Store,
    s: &Session,
    roots: &[files::Configured],
    confirm: bool,
) -> bool {
    let mut failed = false;
    for c in roots.iter().filter(|c| c.acct == s.acct) {
        let r = rt.block_on(files::pass(store, &s.client, c, confirm, unix_now()));
        println!("{}: {}", files::label(c), r.summary());
        if r.held_deletes > 0 {
            println!(
                "  deletes held for safety; `solidified-tui files sync --confirm-deletes` runs them"
            );
        }
        failed |= r.aborted.is_some() || r.errors > 0;
    }
    failed
}

fn files_sync(confirm: bool) -> Result<()> {
    let dir = ensure_data_dir()?;
    let Some(_lock) = try_lock(&dir)? else {
        let op = if confirm {
            "confirm_deletes"
        } else {
            "sync_now"
        };
        ipc::call(&ipc::socket_path(&dir), op).context(
            "another solidified-tui process holds the data directory and isn't answering",
        )?;
        println!("The daemon is running; asked it to sync the folders now.");
        return Ok(());
    };
    let cfg = config::load(config::path().as_deref())?;
    let store = open_store()?;
    let roots = files::configured(&cfg.files, &store, &dir)?;
    if roots.is_empty() {
        files::print_status(&store, &roots);
        return Ok(());
    }
    let rt = runtime()?;
    let http = http_client()?;
    let mut failed = false;
    let mut accounts: Vec<Account> = roots.iter().map(|c| c.acct.clone()).collect();
    accounts.dedup();
    for acct in accounts {
        let Some(mut s) = Session::load(&acct, &http)? else {
            println!("{}: logged out, skipped", acct.channel);
            continue;
        };
        failed |= file_passes(&rt, &store, &s, &roots, confirm);
        if let Some(cookie) = s.changed_session() {
            secrets::save(&acct, Kind::Session, &cookie)?;
        }
    }
    if failed {
        std::process::exit(1);
    }
    Ok(())
}

fn post(text: Option<String>, title: String, account: Option<&str>) -> Result<()> {
    let body = match text.as_deref() {
        Some(t) if t != "-" => t.to_owned(),
        _ => {
            let mut s = String::new();
            std::io::stdin().read_to_string(&mut s)?;
            s
        }
    };
    if body.trim().is_empty() {
        bail!("nothing to post");
    }
    let dir = ensure_data_dir()?;
    let mut store = open_store()?;
    let acct = find_account(&store, account)?;
    let id = store.enqueue(
        &acct,
        &Action::Post {
            title,
            body,
            opts: String::new(),
        },
    )?;

    let Some(_lock) = try_lock(&dir)? else {
        let _ = ipc::call(&ipc::socket_path(&dir), "flush");
        println!("Queued; the daemon is sending it.");
        return Ok(());
    };
    let http = http_client()?;
    let Some(mut s) = Session::load(&acct, &http)? else {
        println!(
            "Queued, but {} is logged out; it is sent after `solidified-tui login`.",
            acct.channel
        );
        return Ok(());
    };
    let r = runtime()?.block_on(solidified_sync::flush_outbox(
        &s.client,
        &mut store,
        &acct,
        unix_now(),
    ));
    if let Some(cookie) = s.changed_session() {
        secrets::save(&acct, Kind::Session, &cookie)?;
    }
    r?;
    let row = store.outbox_open(&acct)?.into_iter().find(|r| r.id == id);
    match row {
        None => println!("Posted."),
        Some(r) if r.state == OutboxState::Failed => bail!("rejected by the hub: {}", r.last_error),
        Some(r) => println!("Queued ({}); it is sent at the next sync.", r.last_error),
    }
    Ok(())
}

fn status() -> Result<()> {
    let dir = ensure_data_dir()?;
    match ipc::call(&ipc::socket_path(&dir), "status") {
        Ok(v) => {
            let online = match v["online"].as_bool() {
                Some(true) => "online",
                Some(false) => "offline",
                None => "starting",
            };
            let last = v["last_sync"].as_i64().map_or("never".into(), ago);
            println!("daemon: running, {online}, last sync {last}");
            if let Some(e) = v["error"].as_str() {
                println!("daemon: {e}");
            }
        }
        Err(_) => println!("daemon: not running (start it with `solidified-tui daemon`)"),
    }
    let store = open_store()?;
    for acct in store.accounts()? {
        let open = store.outbox_open(&acct)?;
        let failed: Vec<_> = open
            .iter()
            .filter(|r| r.state == OutboxState::Failed)
            .collect();
        println!(
            "{}@{}: {} unread notifications, {} queued, {} failed",
            acct.channel,
            acct.hub,
            store.unseen_count(&acct)?,
            open.len() - failed.len(),
            failed.len()
        );
        for r in failed {
            println!("  failed {:?} #{}: {}", r.kind, r.id, r.last_error);
        }
    }
    Ok(())
}

/// `1700000000` → `3 min ago`.
pub(crate) fn ago(unix: i64) -> String {
    let s = (unix_now() - unix).max(0);
    match s {
        0..60 => "just now".into(),
        60..3600 => format!("{} min ago", s / 60),
        3600..86400 => format!("{} h ago", s / 3600),
        _ => format!("{} d ago", s / 86400),
    }
}
