mod secrets;
mod tui;

use std::io::{BufRead, IsTerminal, Write};
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use secrets::Kind;
use solidified_api::{Client, Cookies, Credentials, Hub, SessionAuth, http_client};
use solidified_store::{Account, Store};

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
    /// Fetch new posts for all accounts now
    Sync,
}

fn main() -> Result<()> {
    match Cli::parse().cmd.unwrap_or(Cmd::Tui) {
        Cmd::Tui => {
            let store = open_store()?;
            tui::run(&store, store.accounts()?)
        }
        Cmd::Login {
            hub,
            user,
            password_stdin,
        } => login(hub, user, password_stdin),
        Cmd::Logout { account } => logout(account.as_deref()),
        Cmd::Sync => sync(),
    }
}

fn runtime() -> Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?)
}

fn data_dir() -> Result<PathBuf> {
    if let Some(d) = std::env::var_os("UTSUKTA_DATA_DIR") {
        return Ok(d.into());
    }
    directories::ProjectDirs::from("", "", "utsukta")
        .map(|p| p.data_dir().to_owned())
        .context("cannot determine a data directory; set UTSUKTA_DATA_DIR")
}

fn open_store() -> Result<Store> {
    let dir = data_dir()?;
    std::fs::create_dir_all(&dir).with_context(|| format!("cannot create {}", dir.display()))?;
    let path = dir.join("utsukta.db");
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
    let password = if password_stdin || !std::io::stdin().is_terminal() {
        let mut s = String::new();
        std::io::stdin().lock().read_line(&mut s)?;
        s.trim_end_matches(['\r', '\n']).to_owned()
    } else {
        rpassword::prompt_password("Password: ")?
    };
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
        "Logged in as {} ({}). Run `utsukta sync` to fetch posts.",
        viewer.name, viewer.addr
    );
    Ok(())
}

fn find_account(store: &Store, query: Option<&str>) -> Result<Account> {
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
        [] => bail!("no matching account; see `utsukta login`"),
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
    let mut store = open_store()?;
    let accounts = store.accounts()?;
    if accounts.is_empty() {
        bail!("no accounts; run `utsukta login` first");
    }
    let rt = runtime()?;
    let http = http_client()?;
    let mut failed = false;
    for acct in accounts {
        let session = secrets::load(&acct, Kind::Session)?;
        let password = secrets::load(&acct, Kind::Password)?;
        if session.is_none() && password.is_none() {
            println!("{}@{}: logged out, skipped", acct.channel, acct.hub);
            continue;
        }
        let hub = Hub::parse(&acct.hub)?;
        let creds = password.map(|password| Credentials {
            username: acct.channel.clone(),
            password,
        });
        let cookies = Cookies::parse(session.as_deref().unwrap_or(""));
        let client = Client::new(
            http.clone(),
            hub.clone(),
            SessionAuth::new(http.clone(), hub, cookies.clone(), creds),
        );
        let result = rt.block_on(solidified_sync::pull_network(&client, &mut store, &acct));
        let now = client.auth().session();
        if now != cookies && !now.is_empty() {
            secrets::save(&acct, Kind::Session, &now.to_string())?;
        }
        match result {
            Ok(r) => println!(
                "{}@{}: {} posts fetched, {} new or changed",
                acct.channel, acct.hub, r.fetched, r.changed
            ),
            Err(e) => {
                failed = true;
                eprintln!("{}@{}: {e}", acct.channel, acct.hub);
            }
        }
    }
    if failed {
        std::process::exit(1);
    }
    Ok(())
}
