# solidified-tui

An offline-first terminal client for [Hubzilla](https://hubzilla.org) hubs that run the
[Solidified](https://github.com/saiwal/Hubzilla-Solidified-Source) theme and its `/spa/*` API.

- Everything you have synced is readable offline. Posts, replies, likes and other writes go into
  an outbox and are sent when the hub is reachable again.
- A small background daemon syncs content, shows desktop notifications and runs two-way
  WebDAV sync of local folders with your channel's files.
- It uses the web's layout, widgets and themes: the widget layout is shared with the web UI, and
  the 26 web colour themes are available. Inline images work in Kitty, Sixel and iTerm2 terminals.

> **Requirement:** the hub must run the Solidified theme. Classic Hubzilla's `/api/z/1.0/` is not
> supported.

## Install

You need Rust 1.89 or newer (stable).

```sh
git clone https://github.com/saiwal/solidified-tui
cd solidified-tui
cargo install --path crates/solidified-tui
```

This installs a single binary, `solidified-tui`. TLS uses rustls, so OpenSSL isn't needed. On
Linux, an OS keyring is required (Secret Service, e.g. GNOME Keyring or KWallet).

## Quick start

```sh
solidified-tui login hub.example.org --user alice   # prompts for the password
solidified-tui daemon &                              # background sync + notifications
solidified-tui                                       # open the UI
```

The session and password are stored only in the OS keyring. The UI works without the daemon:
you can read cached content and queue writes, and a banner shows that you are offline.

## Commands

| Command | What it does |
|---|---|
| `solidified-tui` / `tui` | Open the terminal UI |
| `login <hub> --user <name> [--password-stdin]` | Log in; credentials go to the keyring |
| `logout [channel[@host]]` | Forget an account's credentials (cached posts stay) |
| `daemon` | Run the sync daemon in the foreground (log: `<data dir>/daemon.log`) |
| `sync` | Send queued actions and fetch new content now |
| `post [text\|-]` | Queue a post (BBCode; `-` or no text reads stdin) |
| `status` | Daemon state and queued or failed actions |
| `files status` / `files sync [--confirm-deletes]` | WebDAV folder sync |
| `themes` | List colour themes |

Run `solidified-tui --help` or `<command> --help` for every option.

## Keys

| Key | Action |
|---|---|
| `j` / `k`, `g` / `G` | Move, first / last |
| `Enter` | Open the post's thread |
| `c` | New post |
| `r` / `l` / `d` / `b` | Reply / like / dislike / repeat |
| `.` | Post action menu |
| `/` | Offline full-text search (`+` saves the search) |
| `s` | Sync now |
| `S` / `V` | Cycle feed sort / switch between cards and list |
| `P` / `C` / `H` / `F` | Connections / chat / direct messages / file sync |
| `o` | Outbox |
| `E` | Edit the page's widget layout |
| `Ctrl+K` | Command palette (apps and cached posts) |
| `q` / `Esc` | Close / quit |

Other pages, such as calendar, channel, notepad, articles, cards, wiki, webpages, photos, the
public stream and the directory, open from the nav column.

## Configuration

`config.toml` lives in the platform config directory (e.g. `~/.config/solidified-tui/` on
Linux). Override the path with `$SOLIDIFIED_TUI_CONFIG`. Every key is optional:

```toml
[notifications]
desktop = true
quiet_hours = "22:00-07:00"

[ui]
theme = "terminal"      # or nord, dracula, stardate… (see `solidified-tui themes`)
color = "auto"          # auto | truecolor | 256 | none (NO_COLOR always wins)
images = true
sort = "activity"       # activity | newest | replies | likes
view = "cards"          # cards | list

[[files]]               # one table per synced folder
local = "~/Hubzilla"
remote = ""             # folder in the channel's cloud; "" = all of it
```

Every key is documented in [`crates/solidified-tui/src/config.rs`](crates/solidified-tui/src/config.rs).
Set `SOLIDIFIED_TUI_DATA_DIR` to keep the database, daemon socket and config in a separate
directory, for example when testing.

File sync never silently destroys data. Deleted files go to a local trash, conflicts keep both
copies, and a mass-delete guard holds large deletions until you run
`files sync --confirm-deletes`.

## Status

Developed and tested on Linux. macOS should work but is untested. Not built yet: Windows IPC (the daemon), `daemon install`
(systemd/launchd units), OAuth2 login and packaging.

## Development

```sh
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt --check
```

The workspace is split into crates for the API client, store, sync, WebDAV, render and the TUI
binary. Design docs are in [`docs/`](docs/): `ARCHITECTURE.md`, `API-ASSUMPTIONS.md` (verified
server facts), `SERVER-GAPS.md`, `SYNC-DESIGN.md` and `TUI-DESIGN.md`.

## License

MIT, see [LICENSE](LICENSE).
