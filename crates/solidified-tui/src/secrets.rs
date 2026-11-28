//! Secrets live only in the OS keyring (handoff §2.6), one entry per
//! `solidified-tui / <hub>/<channel>/<kind>`.
//!
//! Call these outside the tokio runtime: the Secret Service backend runs its own.

use anyhow::{Context, Result};
use keyring::Entry;
use solidified_store::Account;

const SERVICE: &str = "solidified-tui";

#[derive(Debug, Clone, Copy)]
pub enum Kind {
    /// Session cookies (`Cookies` display form).
    Session,
    /// Account password, for re-login when the session expires.
    Password,
}

impl Kind {
    fn as_str(self) -> &'static str {
        match self {
            Kind::Session => "session",
            Kind::Password => "password",
        }
    }
}

fn entry(acct: &Account, kind: Kind) -> Result<Entry> {
    Entry::new(
        SERVICE,
        &format!("{}/{}/{}", acct.hub, acct.channel, kind.as_str()),
    )
    .context("cannot open the OS keyring")
}

pub fn save(acct: &Account, kind: Kind, value: &str) -> Result<()> {
    entry(acct, kind)?
        .set_password(value)
        .with_context(|| format!("cannot store the {} in the OS keyring", kind.as_str()))
}

pub fn load(acct: &Account, kind: Kind) -> Result<Option<String>> {
    match entry(acct, kind)?.get_password() {
        Ok(v) => Ok(Some(v)),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(e) => {
            Err(e).with_context(|| format!("cannot read the {} from the OS keyring", kind.as_str()))
        }
    }
}

pub fn delete(acct: &Account, kind: Kind) -> Result<()> {
    match entry(acct, kind)?.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(e) => Err(e).context("cannot delete from the OS keyring"),
    }
}

/// The Jellyfin sign-in (`JfSession` as JSON, it holds the token): one server,
/// independent of hub accounts. `None`: not signed in.
pub fn jellyfin_load() -> Result<Option<String>> {
    let e = Entry::new(SERVICE, "jellyfin/session").context("cannot open the OS keyring")?;
    match e.get_password() {
        Ok(v) => Ok(Some(v)),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(e) => Err(e).context("cannot read the Jellyfin session from the OS keyring"),
    }
}

/// Stores the Jellyfin session; `None` deletes it.
pub fn jellyfin_save(value: Option<&str>) -> Result<()> {
    let e = Entry::new(SERVICE, "jellyfin/session").context("cannot open the OS keyring")?;
    match value {
        Some(v) => e
            .set_password(v)
            .context("cannot store the Jellyfin session in the OS keyring"),
        None => match e.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(e).context("cannot delete from the OS keyring"),
        },
    }
}

/// The Matrix session (`mxworker::Saved` as JSON: access token, device, store
/// passphrase). Per data dir, since each data dir is its own Matrix device
/// with its own crypto store. `None`: not signed in.
fn matrix_entry(data_dir: &std::path::Path) -> Result<Entry> {
    Entry::new(SERVICE, &format!("matrix/{}", data_dir.display()))
        .context("cannot open the OS keyring")
}

pub fn matrix_load(data_dir: &std::path::Path) -> Result<Option<String>> {
    match matrix_entry(data_dir)?.get_password() {
        Ok(v) => Ok(Some(v)),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(e) => Err(e).context("cannot read the Matrix session from the OS keyring"),
    }
}

/// Stores the Matrix session; `None` deletes it.
pub fn matrix_save(data_dir: &std::path::Path, value: Option<&str>) -> Result<()> {
    let e = matrix_entry(data_dir)?;
    match value {
        Some(v) => e
            .set_password(v)
            .context("cannot store the Matrix session in the OS keyring"),
        None => match e.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(e).context("cannot delete from the OS keyring"),
        },
    }
}
