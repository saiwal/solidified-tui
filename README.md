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

Arch Linux: `yay -S solidified-tui-bin` (AUR). Prebuilt binaries for Linux (x86_64, aarch64) and macOS (Intel, Apple Silicon) are on the
[releases page](https://github.com/saiwal/solidified-tui/releases), with an installer that puts
the binary in `~/.local/bin`:

```sh
curl --proto '=https' --tlsv1.2 -LsSf https://github.com/saiwal/solidified-tui/releases/latest/download/solidified-tui-installer.sh | sh
```

From source (Rust 1.96 or newer, stable):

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
solidified-tui daemon install                        # background sync + notifications, at login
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
| `daemon install` / `uninstall` | Start the daemon at login (systemd user unit / launchd agent) |
| `sync` | Send queued actions and fetch new content now |
| `post [text\|-]` | Queue a post (BBCode; `-` or no text reads stdin) |
| `status` | Daemon state and queued or failed actions |
| `files status` / `files sync [--confirm-deletes]` | WebDAV folder sync |
| `themes` | List colour themes |

Run `solidified-tui --help` or `<command> --help` for every option.

## Keys

Every key runs a named action (`post.like`, `list.down`, `go.messenger`). What
a key does depends on what has the focus: the focused window or widget first,
then the page, then shared contexts (lists, posts, …), then the keys that work
everywhere. `?` (or `F1`) shows every key that works where you are; the hint
line and `Ctrl+K` show them too. `solidified-tui keys` prints the whole map.

Everywhere, even while typing:

| Key | Action |
|---|---|
| `Alt+1` … `Alt+9` | The nav's entries, in order |
| `Alt+←` / `Alt+→` | Previous / next page |
| `Tab` / `Shift+Tab`, `Alt+j` / `Alt+k` | Next / previous panel |
| `Alt+h` / `Alt+l` | Panel to the left / right (nav, page, widgets) |
| `Ctrl+K` | Command palette: apps, every action (bound or not), cached posts |
| `F1` | Keys here · `F5` sync · `Ctrl+↑` restore a minimised window |
| `Ctrl+Q` | Quit |

On any page (not while typing): `j`/`k`/`g`/`G`/PgUp/PgDn move, `Enter` opens,
`Esc` or `q` goes back (never quits), `s` syncs, `c` writes a new post, `?` lists the keys.
Posts: `r` reply, `l` like, `d` dislike, `b` repeat, `.` actions, `L` links,
`1`-`9` open a link, `v` reveal, `J`/`K` scroll. Items (notes, events, pages):
`n` new, `e` edit, `d` delete. Header switchers: `←`/`→`.

In a text field, letters are text: only chords (Ctrl, Alt, F-keys) and the
field's own keys (`Enter`, `Esc`, the composer's `Ctrl+S`) act. `Ctrl+W`,
`Ctrl+U`, `Ctrl+K` and Ctrl+arrows always edit.

The leader (`Space`) opens a which-key popup for everything else:

| Keys | Action |
|---|---|
| `␣ g` + key | Go to a page: `n` network, `m` messenger, `M` Matrix, `i` notifications, `c` chat, `C` calendar, `w` channel, `p` connections, `d` directory, `s` public stream, `f` files, `o` outbox, `h` HQ, `t` notepad, `a` articles, `k` cards, `b` webpages, `W` wiki, `P` photos, `j` Jellyfin |
| `␣ j` + key | Jellyfin player: `p` pause/resume, `n`/`N` next/previous, `l`/`h` seek, `+`/`-` volume, `s` stop, `f` favourite |
| `␣ u` + key | UI: `t` theme, `v` cards/list, `s` sort, `e` edit the page's widget layout, `a` next account |
| `␣ c` / `s` / `r` / `k` / `w` / `?` / `q` | New post / sync / reload / palette / restore a window / keys / quit |

Rebind in `keybinds.toml` next to `config.toml` (re-read when it changes; a
mistake falls back to the default and says so). One section per context, as
`?` and `solidified-tui keys` name them; `solidified-tui keys --check` checks the file:

```toml
[leader]
key = "space"            # or "ctrl+b", ","
"g m" = "go.messenger"   # characters split by spaces; "+Label" names a group

[global]
"alt+m" = "go.messenger" # any action can be bound in any context

[post]
"f" = "post.like"
"l" = "none"             # unbind a default
```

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

Developed and tested on Linux. macOS should work but is untested. Not built yet: Windows IPC (the daemon)
and OAuth2 login.

Releases: `dist` (`dist-workspace.toml`, `.github/workflows/release.yml`). Bump the workspace
version, then push a `vX.Y.Z` tag; CI builds the archives and the installer and publishes the
GitHub release. `dist plan` shows what a tag would build. Then update the AUR package
`solidified-tui-bin`: `scripts/aur-bump.sh X.Y.Z` (sets the version, checksums and `.SRCINFO` in
`packaging/aur/`), and push both files to the AUR repo.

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
