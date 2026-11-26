//! File-sync glue (SYNC-DESIGN Part B): `[[files]]` config → sync roots,
//! running a pass, and status output. The engine is `solidified_dav::sync_root`.

use std::path::Path;
use std::sync::Arc;

use anyhow::Result;
use solidified_api::{Client, SessionAuth};
use solidified_dav::{Dav, Options, Report, Root, sync_root};
use solidified_store::{Account, RootStatus, Store};

use crate::config::FilesConfig;

/// A configured root and the account it syncs with.
#[derive(Debug, Clone)]
pub struct Configured {
    pub acct: Account,
    pub root: Root,
}

/// This computer's name, for conflict copies. Best effort; std has no API.
pub fn hostname() -> String {
    let from_env = std::env::var("HOSTNAME")
        .or_else(|_| std::env::var("COMPUTERNAME"))
        .ok();
    let from_file = || std::fs::read_to_string("/etc/hostname").ok();
    from_env
        .or_else(from_file)
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "this-computer".into())
}

/// Resolves every `[[files]]` table. An entry whose account isn't logged in
/// here is an error, so a typo doesn't silently sync nothing.
pub fn configured(cfg: &[FilesConfig], store: &Store, data_dir: &Path) -> Result<Vec<Configured>> {
    let host = hostname();
    cfg.iter()
        .map(|f| {
            let acct = crate::find_account(store, f.account.as_deref())?;
            let local = f.local_path();
            let remote = f.remote.trim_matches('/').to_owned();
            let hub_host = acct.hub.split("://").nth(1).unwrap_or(&acct.hub).to_owned();
            Ok(Configured {
                root: Root {
                    // Stable across runs: changing any part starts a fresh sync history.
                    id: format!(
                        "{}/{}:{}|{}",
                        acct.hub,
                        acct.channel,
                        remote,
                        local.display()
                    ),
                    local,
                    remote,
                    trash: data_dir.join("trash").join(hub_host).join(&acct.channel),
                    host: host.clone(),
                },
                acct,
            })
        })
        .collect()
}

/// One pass of one root; records its result for `solidified-tui files` and the TUI.
pub async fn pass(
    store: &Store,
    client: &Arc<Client<SessionAuth>>,
    c: &Configured,
    confirm_deletes: bool,
    now: i64,
) -> Report {
    let dav = Dav::new(client.clone(), &c.acct.channel);
    let r = sync_root(
        &dav,
        store,
        &c.root,
        Options {
            confirm_deletes,
            now,
        },
    )
    .await;
    let _ = store.put_root_status(&RootStatus {
        root: c.root.id.clone(),
        at: now,
        summary: r.summary(),
        held_deletes: r.held_deletes as u32,
        error: r.aborted.clone().unwrap_or_default(),
    });
    r
}

/// A root as one line: `~/Hubzilla ↔ alice@hub:/Documents`.
pub fn label(c: &Configured) -> String {
    let host = c.acct.hub.split("://").nth(1).unwrap_or(&c.acct.hub);
    format!(
        "{} ↔ {}@{}:/{}",
        c.root.local.display(),
        c.acct.channel,
        host,
        c.root.remote
    )
}

/// Problem paths of a root (anything not synced), for status displays.
pub fn problems(store: &Store, c: &Configured) -> Vec<(String, String, String)> {
    store
        .file_states(&c.root.id)
        .unwrap_or_default()
        .into_iter()
        .filter(|f| f.state != "synced")
        .map(|f| (f.state, f.path, f.error))
        .collect()
}

pub fn print_status(store: &Store, roots: &[Configured]) {
    if roots.is_empty() {
        println!("No synced folders. Add a [[files]] table to config.toml:");
        println!("  [[files]]\n  local = \"~/Hubzilla\"\n  remote = \"\"");
        return;
    }
    for c in roots {
        println!("{}", label(c));
        match store.root_status(&c.root.id).ok().flatten() {
            Some(s) => {
                println!("  last sync {}: {}", crate::ago(s.at), s.summary);
                if s.held_deletes > 0 {
                    println!(
                        "  {} deletes are held for safety; `solidified-tui files sync --confirm-deletes` runs them",
                        s.held_deletes
                    );
                }
            }
            None => println!("  not synced yet"),
        }
        for (state, path, error) in problems(store, c) {
            println!("  {state}: {path}: {error}");
        }
    }
}
