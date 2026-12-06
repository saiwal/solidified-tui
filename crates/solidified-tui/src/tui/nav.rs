//! The left nav column, mirroring the web's (`spa-core/src/lib/useNav.ts`,
//! owner view): pinned apps as Favorites, then the installed featured apps
//! grouped by category (`layout/app-categories.ts`). Entries the TUI has a view
//! for open it; the rest open on the web.

use serde_json::Value;

/// The views the TUI has.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Module {
    Network,
    Direct,
    Notifications,
    Chat,
    Connections,
    Files,
    Outbox,
    Hq,
    Calendar,
    /// Our own channel's wall (`/channel/:nick`).
    Channel,
    Notepad,
    Articles,
    Cards,
    Webpages,
    Wiki,
    Pubstream,
    Directory,
    Photos,
    Bookmarks,
    /// The account's channels (`/manage`; hidden from the nav, like the web's).
    Manage,
    /// About this hub (`/siteinfo`; hidden from the nav, like the web's).
    Siteinfo,
    /// Unsolicited comments and reactions held for the owner (`/moderate`).
    Moderate,
    /// Our own profile (`/profile`; hidden from the nav, like the web's).
    Profile,
    /// The people a channel is connected to (`/viewconnections/:nick`).
    ViewConnections,
    /// The hub's user docs (`/help`).
    Help,
    /// CardDAV contacts (`/cdav/addressbook`).
    Addressbook,
    Jellyfin,
    /// Sections only (`tui/sheet.rs`), like Admin.
    Settings,
    Admin,
}

impl Module {
    pub fn label(self) -> &'static str {
        match self {
            Module::Network => "Network",
            Module::Direct => "Messenger",
            Module::Notifications => "Notifications",
            Module::Chat => "Chat",
            Module::Connections => "Connections",
            Module::Files => "Files",
            Module::Outbox => "Outbox",
            Module::Hq => "HQ",
            Module::Calendar => "Calendar",
            Module::Channel => "Channel",
            Module::Notepad => "Notepad",
            Module::Articles => "Articles",
            Module::Cards => "Cards",
            Module::Webpages => "Webpages",
            Module::Wiki => "Wiki",
            Module::Pubstream => "Public stream",
            Module::Directory => "Directory",
            Module::Photos => "Photos",
            Module::Bookmarks => "Bookmarks",
            Module::Manage => "Channels",
            Module::Siteinfo => "Site info",
            Module::Moderate => "Moderate",
            Module::Profile => "Profile",
            Module::ViewConnections => "Connections list",
            Module::Help => "Help",
            Module::Addressbook => "Address book",
            Module::Jellyfin => "Jellyfin",
            Module::Settings => "Settings",
            Module::Admin => "Admin",
        }
    }

    /// The web module id, which keys its widget layout. Connections is the
    /// web's /connections page, served by the directory module.
    pub fn web_id(self) -> &'static str {
        match self {
            Module::Network => "network",
            Module::Direct => "messenger",
            Module::Notifications => "notify",
            Module::Chat => "chat",
            Module::Connections => "directory",
            Module::Files => "cloud",
            Module::Outbox => "outbox",
            Module::Hq => "hq",
            Module::Calendar => "cal",
            Module::Channel => "channel",
            Module::Notepad => "notepad",
            Module::Articles => "articles",
            Module::Cards => "cards",
            Module::Webpages => "webpages",
            Module::Wiki => "wiki",
            Module::Pubstream => "pubstream",
            // The web's /directory pages, like Connections.
            Module::Directory => "directory",
            Module::Photos => "photos",
            Module::Bookmarks => "bookmarks",
            Module::Manage => "manage",
            Module::Siteinfo => "siteinfo",
            Module::Moderate => "moderate",
            Module::Profile => "profile",
            Module::ViewConnections => "viewconnections",
            Module::Help => "help",
            Module::Addressbook => "addressbook",
            Module::Jellyfin => "jellyfin",
            Module::Settings => "settings",
            Module::Admin => "admin",
        }
    }

    /// Which view a hub path opens (first path segment).
    fn for_path(path: &str) -> Option<Module> {
        Some(match root(path) {
            "network" => Module::Network,
            "messenger" | "inbox" => Module::Direct,
            "notifications" | "notify" => Module::Notifications,
            "chat" => Module::Chat,
            "connections" => Module::Connections,
            "cloud" => Module::Files,
            "outbox" => Module::Outbox,
            "hq" => Module::Hq,
            "cal" => Module::Calendar,
            "channel" => Module::Channel,
            "notepad" => Module::Notepad,
            "articles" => Module::Articles,
            "cards" => Module::Cards,
            "webpages" => Module::Webpages,
            "wiki" => Module::Wiki,
            "pubstream" => Module::Pubstream,
            "directory" => Module::Directory,
            "photos" => Module::Photos,
            "bookmarks" => Module::Bookmarks,
            "manage" => Module::Manage,
            "siteinfo" => Module::Siteinfo,
            "moderate" => Module::Moderate,
            "profile" => Module::Profile,
            "viewconnections" => Module::ViewConnections,
            "help" => Module::Help,
            "cdav" if path.trim_start_matches('/').starts_with("cdav/addressbook") => {
                Module::Addressbook
            }
            "jellyfin" => Module::Jellyfin,
            "settings" => Module::Settings,
            "admin" => Module::Admin,
            "cdav" if path.trim_start_matches('/').starts_with("cdav/calendar") => Module::Calendar,
            _ => return None,
        })
    }
}

/// One section of a module with sub-pages (the web's `SubPageItem`,
/// `shared/views/SubPageLayout.tsx`): `key` is its path under the module's
/// base (`/directory/<key>`). Whether the terminal has a view for it is the
/// TUI's call (`App::section_open`); the rest open on the web.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Section {
    pub key: &'static str,
    pub label: &'static str,
    /// The hub app that must be installed (`requiresApp`, matched as a
    /// substring of the installed app URLs like `isAppInstalled`).
    pub requires_app: Option<&'static str>,
    pub divider_after: bool,
}

const fn sec(
    key: &'static str,
    label: &'static str,
    requires_app: Option<&'static str>,
) -> Section {
    Section {
        key,
        label,
        requires_app,
        divider_after: false,
    }
}

/// `modules/directory/index.ts` CONNECTIONS_ITEMS (owner's view).
const DIRECTORY_SECTIONS: [Section; 9] = [
    sec("connections", "Connections", Some("/connections")),
    sec("contact-roles", "Contact roles", Some("/permcats")),
    sec("privacy-groups", "Privacy groups", Some("/group")),
    sec("guest-access", "Guest access", Some("/tokens")),
    Section {
        divider_after: true,
        ..sec("sources", "Channel sources", Some("/sources"))
    },
    sec("people", "People & Groups", None),
    sec("suggest", "Suggestions", Some("/suggest")),
    sec("invite", "Invite", Some("/invite")),
    sec("hubs", "Hubs", None),
];

/// `modules/settings/index.ts` SETTINGS_ITEMS, after the terminal's own
/// section (local config, not on the web).
const SETTINGS_SECTIONS: [Section; 13] = [
    Section {
        divider_after: true,
        ..sec("terminal", "Terminal", None)
    },
    sec("profile", "Profile", None),
    sec("account", "Account", None),
    sec("channel", "Channel", None),
    sec("privacy", "Privacy", None),
    sec("locations", "Locations", None),
    sec("notifications", "Notifications", None),
    sec("display", "Display", None),
    sec("integrations", "Apps & integrations", None),
    sec("features", "Features", None),
    sec("blocked", "Blocked", Some("/superblock")),
    sec("portability", "Export & import", None),
    sec("danger", "Danger zone", None),
];

/// `modules/admin/index.ts` ADMIN_ITEMS.
const ADMIN_SECTIONS: [Section; 14] = [
    sec("summary", "Summary", None),
    sec("site", "Site", None),
    sec("accounts", "Accounts", None),
    sec("service-classes", "Service classes", None),
    sec("channels", "Channels", None),
    sec("security", "Security", None),
    sec("features", "Features", None),
    sec("addons", "Addons", None),
    sec("themes", "Themes", None),
    sec("inspect-queue", "Inspect queue", None),
    sec("queueworker", "Queueworker", None),
    sec("profile-fields", "Profile fields", None),
    sec("db-updates", "DB updates", None),
    sec("logs", "Logs", None),
];

impl Module {
    /// The module's sections and the web base path they sit under (empty
    /// for modules without sub-pages). Connections is a section of the
    /// directory on the web, so it shares the directory's list.
    pub fn sections(self) -> (&'static str, &'static [Section]) {
        match self {
            Module::Connections | Module::Directory => ("/directory", &DIRECTORY_SECTIONS),
            Module::Settings => ("/settings", &SETTINGS_SECTIONS),
            Module::Admin => ("/admin", &ADMIN_SECTIONS),
            _ => ("", &[]),
        }
    }
}

/// The sections shown: those whose app is installed. `installed` empty
/// (nav not synced yet) shows them all.
pub fn visible_sections(m: Module, installed: &[String]) -> Vec<Section> {
    m.sections()
        .1
        .iter()
        .filter(|s| match s.requires_app {
            Some(slug) if !installed.is_empty() => installed.iter().any(|u| u.contains(slug)),
            _ => true,
        })
        .copied()
        .collect()
}

/// The installed app URLs from the cached `/spa/nav` document.
pub fn installed_apps(doc: Option<&Value>) -> Vec<String> {
    doc.and_then(|d| d["installed_apps"].as_array())
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Module(Module),
    Web(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub label: String,
    pub target: Target,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Group {
    pub title: &'static str,
    pub entries: Vec<Entry>,
}

fn root(path: &str) -> &str {
    path.trim_start_matches('/')
        .split(['/', '?'])
        .next()
        .unwrap_or("")
}

/// `https://hub/cdav/calendar, https://hub/settings/calendar` → `/cdav/calendar`.
fn app_path(url: &str) -> String {
    let first = url.split(',').next().unwrap_or("").trim();
    match first.find("://") {
        Some(i) => first[i + 3..]
            .find('/')
            .map_or("/".into(), |j| first[i + 3 + j..].to_owned()),
        None => first.to_owned(),
    }
}

/// `app-categories.ts` BY_MODULE, keyed by path.
fn category(path: &str) -> usize {
    const SOCIAL: usize = 0;
    const PRODUCTIVITY: usize = 1;
    const ENTERTAINMENT: usize = 2;
    const SYSTEM: usize = 3;
    if path.starts_with("/cdav/addressbook") {
        return SOCIAL;
    }
    match root(path) {
        "channel" | "network" | "pubstream" | "directory" | "viewconnections" | "connections"
        | "messenger" | "chat" | "hq" | "inbox" | "notify" | "notifications" | "openstreetmap" => {
            SOCIAL
        }
        "articles" | "cards" | "cal" | "cdav" | "cloud" | "bookmarks" | "webpages" | "wiki"
        | "notepad" | "graph" | "cart" | "blocks" | "photos" => PRODUCTIVITY,
        "games" | "jellyfin" => ENTERTAINMENT,
        _ => SYSTEM,
    }
}

const TITLES: [&str; 4] = ["Social", "Productivity", "Entertainment", "System"];

/// TUI views always listed, even when the hub nav has no app for them
/// (Messenger, Notifications and Notepad are SPA-only modules on the web too:
/// `useNav.ts` lists those with `hidden: false` for the owner).
const ALWAYS: [(Module, &str); 9] = [
    (Module::Moderate, "/moderate"),
    (Module::Settings, "/settings"),
    (Module::Network, "/network"),
    (Module::Notepad, "/notepad"),
    (Module::Channel, "/channel"),
    (Module::Direct, "/messenger"),
    (Module::Notifications, "/notifications"),
    (Module::Chat, "/chat"),
    (Module::Outbox, "/outbox"),
];

/// Frontend-only web modules that are off unless switched on (Settings →
/// Integrations): listed only then, like the web (`frontendFeature` with
/// `defaultEnabled: false`, e.g. `modules/jellyfin/index.ts`).
const DEFAULT_OFF: [(Module, &str, &str); 1] = [(Module::Jellyfin, "jellyfin", "/jellyfin")];

/// The ids in pconfig `spa/disabled_frontend_modules`: modules switched away
/// from their default. A JSON string or an array (`parseIds` on the web).
pub fn frontend_overrides(raw: &Value) -> Vec<String> {
    let parsed;
    let v = match raw.as_str() {
        Some(s) => {
            parsed = serde_json::from_str::<Value>(s).unwrap_or_default();
            &parsed
        }
        None => raw,
    };
    v.as_array()
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn entry(label: &str, path: &str, url: &str) -> Entry {
    Entry {
        label: label.to_owned(),
        target: match Module::for_path(path) {
            Some(m) => Target::Module(m),
            None => Target::Web(url.to_owned()),
        },
    }
}

/// Builds the nav from the cached `/spa/nav` document (`None`: never synced).
/// `overrides`: see [`frontend_overrides`].
pub fn build(doc: Option<&Value>, hub: &str, overrides: &[String]) -> Vec<Group> {
    let apps = |k: &str| -> Vec<Value> {
        doc.and_then(|d| d[k].as_array())
            .cloned()
            .unwrap_or_default()
    };
    let installed_apps = apps("installed_apps");
    let installed: Vec<&str> = installed_apps.iter().filter_map(Value::as_str).collect();
    let mut seen: Vec<String> = Vec::new();
    let mut favorites = Vec::new();
    for a in &apps("pinned") {
        let url = a["url"].as_str().unwrap_or("");
        let path = app_path(url);
        let label = a["label"].as_str().unwrap_or(&path).to_owned();
        favorites.push(entry(&label, &path, url.split(',').next().unwrap_or("")));
        seen.push(path);
    }
    for p in apps("pinned_paths").iter().filter_map(Value::as_str) {
        let label = Module::for_path(p).map_or(p.to_owned(), |m| m.label().to_owned());
        favorites.push(entry(&label, p, &format!("{hub}{p}")));
        seen.push(p.to_owned());
    }

    let mut groups: Vec<Vec<Entry>> = vec![Vec::new(); TITLES.len()];
    for a in &apps("featured") {
        let url = a["url"].as_str().unwrap_or("");
        if !installed.is_empty() && !installed.contains(&url) {
            continue;
        }
        let path = app_path(url);
        if seen.contains(&path) {
            continue;
        }
        let label = a["label"].as_str().unwrap_or(&path);
        groups[category(&path)].push(entry(label, &path, url.split(',').next().unwrap_or("")));
        seen.push(path);
    }
    let on = DEFAULT_OFF
        .into_iter()
        .filter(|(_, id, _)| overrides.iter().any(|o| o == id))
        .map(|(m, _, p)| (m, p));
    // The web's admin navItem (`modules/admin/index.ts`, context admin).
    let admin = doc
        .is_some_and(|d| d["viewer"]["is_admin"] == true)
        .then_some((Module::Admin, "/admin"));
    // Module pages the web lists when their app is installed
    // (`modules/addressbook/index.ts`: the CardDAV app).
    let apps = [(Module::Addressbook, "/cdav/addressbook")]
        .into_iter()
        .filter(|(_, p)| installed.iter().any(|u| u.contains(p)));
    for (m, path) in ALWAYS.into_iter().chain(on).chain(admin).chain(apps) {
        let listed = |e: &Entry| e.target == Target::Module(m);
        if !favorites.iter().any(listed) && !groups.iter().flatten().any(listed) {
            groups[category(path)].push(entry(m.label(), path, ""));
        }
    }

    let mut out = Vec::new();
    if !favorites.is_empty() {
        out.push(Group {
            title: "Favorites",
            entries: favorites,
        });
    }
    for (title, mut entries) in TITLES.into_iter().zip(groups) {
        entries.sort_by_key(|e| e.label.to_lowercase());
        if !entries.is_empty() {
            out.push(Group { title, entries });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(g: &Group) -> Vec<&str> {
        g.entries.iter().map(|e| e.label.as_str()).collect()
    }

    #[test]
    fn mirrors_the_hub_nav() {
        let raw = include_str!("../../../../fixtures/api/nav.json");
        let doc: Value = serde_json::from_str(raw).unwrap();
        let nav = build(Some(&doc["data"]), "https://hz-ddev.ddev.site", &[]);
        let titles: Vec<_> = nav.iter().map(|g| g.title).collect();
        assert_eq!(titles, ["Favorites", "Social", "Productivity", "System"]);
        assert_eq!(labels(&nav[0]), ["HQ"]);
        assert_eq!(nav[0].entries[0].target, Target::Module(Module::Hq));
        assert_eq!(
            labels(&nav[1]),
            [
                "Channel",
                "Chat",
                "Connections",
                "Directory",
                "Messenger",
                "Network",
                "Notifications"
            ]
        );
        assert_eq!(nav[1].entries[0].target, Target::Module(Module::Channel));
        let files = nav[2].entries.iter().find(|e| e.label == "Files").unwrap();
        assert_eq!(files.target, Target::Module(Module::Files));
        assert_eq!(labels(&nav[3]), ["Help", "Moderate", "Outbox", "Settings"]);
        assert_eq!(nav[3].entries[2].target, Target::Module(Module::Outbox));
    }

    #[test]
    fn default_off_modules_follow_the_web_toggle() {
        let has = |nav: &[Group]| {
            nav.iter()
                .flat_map(|g| &g.entries)
                .any(|e| e.target == Target::Module(Module::Jellyfin))
        };
        assert!(!has(&build(None, "https://hub", &[])));
        let on = frontend_overrides(&Value::String(r#"["games","jellyfin"]"#.into()));
        let nav = build(None, "https://hub", &on);
        assert!(has(&nav));
        assert!(nav.iter().any(|g| g.title == "Entertainment"));
        assert_eq!(frontend_overrides(&serde_json::json!(["x"])), ["x"]);
        assert!(frontend_overrides(&Value::Null).is_empty());
    }

    #[test]
    fn sections_follow_installed_apps() {
        let raw = include_str!("../../../../fixtures/api/nav.json");
        let doc: Value = serde_json::from_str(raw).unwrap();
        let installed = installed_apps(Some(&doc["data"]));
        let keys = |m| -> Vec<_> {
            visible_sections(m, &installed)
                .iter()
                .map(|s| s.key)
                .collect()
        };
        let dir = keys(Module::Connections);
        assert!(dir.contains(&"connections") && dir.contains(&"people") && dir.contains(&"hubs"));
        assert_eq!(dir, keys(Module::Directory));
        // Not synced: everything.
        assert_eq!(visible_sections(Module::Directory, &[]).len(), 9);
        assert_eq!(keys(Module::Settings)[0], "terminal");
        assert!(keys(Module::Network).is_empty());
        // Admin only for admins.
        let has_admin = |nav: &[Group]| {
            nav.iter()
                .flat_map(|g| &g.entries)
                .any(|e| e.target == Target::Module(Module::Admin))
        };
        assert!(!has_admin(&build(Some(&doc["data"]), "https://h", &[])));
        let mut admin = doc["data"].clone();
        admin["viewer"]["is_admin"] = Value::Bool(true);
        assert!(has_admin(&build(Some(&admin), "https://h", &[])));
    }

    #[test]
    fn unsynced_nav_still_lists_the_tui_views() {
        let nav = build(None, "https://hub", &[]);
        let n: usize = nav.iter().map(|g| g.entries.len()).sum();
        assert_eq!(n, ALWAYS.len());
        assert_eq!(
            app_path("https://h/cloud/x, https://h/settings"),
            "/cloud/x"
        );
    }
}
