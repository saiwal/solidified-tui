//! Section pages built from one hub doc each (`tui/sheet.rs` draws them):
//! the rest of Settings (profiles, account, channel, privacy, locations,
//! blocked), Directory (contact roles, privacy groups, guest access, channel
//! sources, invite, hubs), Admin, and the address book module.
//!
//! Every write is a form (`settings::FormSpec`) or a one-shot `Act::Write`,
//! both through the outbox: kind `setting` for `/spa/settings/<section>`,
//! `hub_write` / `hub_create` for the other routes (`Action::Hub`). Pages
//! with sub-pages (an address book's cards, a group's members, one profile)
//! keep the sub-page in `Sheet::sub`.

use serde_json::{Value, json};
use solidified_store::Action;

use super::App;
use super::nav::Module;
use super::settings::{Field, FieldKind, FormSpec, Save};
use super::sheet::{Act, Local, Row, Sheet, head, row};

/// Sections (and sheet modules) this file draws.
pub fn has_view(m: Module, key: &str) -> bool {
    matches!(
        (m, key),
        (
            Module::Settings,
            "profile" | "account" | "channel" | "privacy" | "locations" | "blocked"
        ) | (
            Module::Connections | Module::Directory,
            "contact-roles" | "privacy-groups" | "guest-access" | "sources" | "invite" | "hubs"
        ) | (Module::Admin, _)
            | (Module::Addressbook, _)
    )
}

/// The hub doc a page shows.
pub fn doc(s: &Sheet) -> Option<String> {
    let sub = s.sub.as_deref();
    Some(match (s.module, s.key, sub) {
        (Module::Settings, "profile", None) => "profiles".into(),
        (Module::Settings, "profile", Some(id)) => format!("profiles:{id}"),
        (Module::Settings, "blocked", _) => "blocked".into(),
        (Module::Settings, k @ ("account" | "channel" | "privacy" | "locations"), _) => {
            format!("set_{k}")
        }
        (Module::Connections | Module::Directory, k, sub) => match (k, sub) {
            ("contact-roles", _) => "permcats".into(),
            ("privacy-groups", None) => "groups".into(),
            ("privacy-groups", Some(id)) => match id.strip_suffix('+') {
                Some(id) => format!("groupadd:{id}"),
                None => format!("groups:{id}"),
            },
            ("guest-access", _) => "tokens".into(),
            ("sources", _) => "sources".into(),
            ("invite", _) => "invite".into(),
            ("hubs", _) => "pubsites".into(),
            _ => return None,
        },
        (Module::Admin, k, _) => format!("adm_{k}"),
        (Module::Addressbook, _, None) => "addressbooks".into(),
        (Module::Addressbook, _, Some(id)) => format!("addressbook:{id}"),
        _ => return None,
    })
}

/// A sub-page's title (the section label otherwise).
pub fn title(app: &App, s: &Sheet) -> Option<String> {
    let sub = s.sub.as_deref()?;
    let a = app.acct()?;
    let name = |doc: &str, find: &dyn Fn(&Value) -> bool, key: &str| {
        app.doc_json(a, &format!("w:{doc}")).and_then(|d| {
            list_of(&d)
                .iter()
                .find(|x| find(x))
                .and_then(|x| x[key].as_str().map(str::to_owned))
        })
    };
    let id = sub.trim_end_matches('+');
    let is = |x: &Value| x["id"].as_i64().is_some() && x["id"].as_i64() == id.parse().ok();
    Some(match s.key {
        "profile" => name("profiles", &is, "profile_name").unwrap_or("Profile".into()),
        "privacy-groups" if sub.ends_with('+') => format!(
            "Add to {}",
            name("groups", &is, "name").unwrap_or("group".into())
        ),
        "privacy-groups" => name("groups", &is, "name").unwrap_or("Group".into()),
        _ if s.module == Module::Addressbook => {
            name("addressbooks", &is, "displayname").unwrap_or("Address book".into())
        }
        _ => return None,
    })
}

/// The keys shown in the hint line.
pub fn hints(s: &Sheet) -> Vec<&'static str> {
    let mut v = vec!["list.next", "list.open"];
    let (new, del) = match (s.key, s.sub.as_deref()) {
        ("profile", None) | ("guest-access", _) | ("privacy-groups", None) => (true, true),
        ("privacy-groups", Some(x)) if !x.ends_with('+') => (true, true),
        ("blocked", _) | ("invite", _) => (true, s.key == "blocked"),
        ("sources", _) | ("contact-roles", _) | ("locations", _) => (false, true),
        ("accounts" | "channels", _) => (false, true),
        _ if s.module == Module::Addressbook => (true, true),
        _ => (false, false),
    };
    if new {
        v.push("page.primary");
    }
    if del {
        v.push("item.delete");
    }
    v.push("back");
    v
}

/// A doc's list: itself, or its `data` (envelopes kept whole).
fn list_of(d: &Value) -> Vec<Value> {
    d.as_array()
        .or_else(|| d["data"].as_array())
        .cloned()
        .unwrap_or_default()
}

fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or("")
}

/// A hub date, or "never" for its null date.
fn when(d: &str) -> &str {
    if d.is_empty() || d.starts_with("0001-01-01") || d.starts_with("0000-00-00") {
        "never"
    } else {
        d
    }
}

fn yes(v: &Value) -> bool {
    v.as_bool() == Some(true) || v.as_i64() == Some(1) || v.as_str() == Some("1")
}

/// A one-shot write; `ask`: the question asked first.
fn write(path: String, body: Value, label: String, forget: &str, ask: Option<String>) -> Act {
    write_as("POST", false, path, body, label, forget, ask)
}

fn write_as(
    method: &str,
    create: bool,
    path: String,
    body: Value,
    label: String,
    forget: &str,
    ask: Option<String>,
) -> Act {
    Act::Write(
        Box::new(Action::Hub {
            create,
            method: method.into(),
            path,
            body: body.to_string(),
            label,
            forget: forget.into(),
        }),
        ask,
    )
}

fn form(title: impl Into<String>, fields: &'static [Field], config: Value, save: Save) -> Act {
    Act::Form(Box::new(FormSpec {
        title: title.into(),
        fields,
        config,
        save,
    }))
}

fn hub_save(create: bool, path: String, label: &str, forget: &str, extra: Value) -> Save {
    Save::Hub {
        create,
        path,
        label: label.into(),
        forget: forget.into(),
        extra,
        map: None,
        partial: false,
    }
}

/// A save to a route that keeps what it isn't sent: only the changes go.
fn partial_save(path: String, label: &str, forget: &str) -> Save {
    match hub_save(false, path, label, forget, json!({})) {
        Save::Hub {
            create,
            path,
            label,
            forget,
            extra,
            map,
            ..
        } => Save::Hub {
            create,
            path,
            label,
            forget,
            extra,
            map,
            partial: true,
        },
        s => s,
    }
}

/// An address card's save: its lines become the hub's arrays.
fn card_save(create: bool, path: String, label: &str, extra: Value) -> Save {
    match hub_save(create, path, label, "addressbook", extra) {
        Save::Hub {
            create,
            path,
            label,
            forget,
            extra,
            ..
        } => Save::Hub {
            create,
            path,
            label,
            forget,
            extra,
            map: Some(card_body),
            partial: false,
        },
        s => s,
    }
}

const fn f(key: &'static str, label: &'static str, kind: FieldKind) -> Field {
    Field { key, label, kind }
}

use FieldKind::{Bool, Choice, Multi, Number, Text};

/// `Handlers/Profiles.php` updateProfile: every key optional.
const PROFILE_FIELDS: &[Field] = &[
    f("profile_name", "Profile name", Text),
    f("fullname", "Display name", Text),
    f("pdesc", "Short description", Text),
    f("gender", "Gender", Text),
    f("dob", "Birthday (YYYY-MM-DD)", Text),
    f("hometown", "Hometown", Text),
    f("homepage", "Homepage", Text),
    f("about", "About", Multi),
    f("keywords", "Keywords (comma separated)", Text),
    f("marital", "Relationship status", Text),
    f("sexual", "Sexual preference", Text),
    f("politic", "Political views", Text),
    f("religion", "Religious views", Text),
    f("interest", "Hobbies and interests", Multi),
    f("likes", "Likes", Multi),
    f("dislikes", "Dislikes", Multi),
    f("music", "Music", Multi),
    f("book", "Books and literature", Multi),
    f("tv", "Television", Multi),
    f("film", "Film and dance", Multi),
    f("romance", "Love and romance", Multi),
    f("employment", "Work and employment", Multi),
    f("education", "School and education", Multi),
    f("contact", "Contact information", Multi),
    f("channels", "Other channels", Multi),
    f("hide_friends", "Hide my connections from viewers", Bool),
    f("publish", "List this profile in the directory", Bool),
];

const NEW_PROFILE: &[Field] = &[f("profile_name", "Profile name", Text)];

const ROLES: &[(&str, &str)] = &[
    ("personal", "Personal"),
    ("public", "Public"),
    ("group", "Community forum"),
    ("custom", "Custom"),
];

/// `Handlers/Settings.php` postChannelSettings (the custom role's
/// permission limits stay on the web).
const CHANNEL_FIELDS: &[Field] = &[
    f(
        "permissions_role",
        "Channel role (changing it resets permission limits)",
        Choice(ROLES),
    ),
    f("timezone", "Channel timezone (e.g. Europe/Berlin)", Text),
    f("defloc", "Default post location", Text),
    f("allow_location", "Use browser location", Bool),
    f("adult", "Adult content", Bool),
    f(
        "maxreq",
        "Maximum friend requests per day (0: no limit)",
        Number,
    ),
    f(
        "expire",
        "Expire other channel content after days (0: never)",
        Number,
    ),
    f("photo_path", "Default photo upload folder", Text),
    f("attach_path", "Default file upload folder", Text),
    f(
        "message_filter_incl",
        "Only import posts with these words (one per line)",
        Multi,
    ),
    f(
        "message_filter_excl",
        "Don't import posts with these words (one per line)",
        Multi,
    ),
];

/// `PrivacySection.tsx` toggles, with the web's labels.
const PRIVACY: [(&str, &str); 8] = [
    ("autoperms", "Automatic permissions"),
    ("permit_all_mentions", "Permit all mentions"),
    (
        "moderate_unsolicited_comments",
        "Moderate unsolicited comments",
    ),
    ("index_opt_out", "Opt out of search indexing"),
    (
        "suggestme",
        "Suggest me as a potential contact to new members",
    ),
    ("show_online_status", "Reveal my online status"),
    ("ocap_enabled", "Enable object capabilities (ocap)"),
    ("local_only_posts", "Allow local-only posts"),
];

const NSFW_FIELDS: &[Field] = &[f(
    "nsfw_words",
    "Words that hide a post (comma separated)",
    Text,
)];

const BLOCK_FIELDS: &[Field] = &[f("author", "Channel address to block (name@hub)", Text)];

const GROUP_FIELDS: &[Field] = &[
    f("name", "Group name", Text),
    f("visible", "Members can see who else is in it", Bool),
];

/// `Handlers/Tokens.php` save.
const TOKEN_FIELDS: &[Field] = &[
    f("name", "Login name (no @)", Text),
    f("token", "Password", Text),
    f("expires", "Expires (YYYY-MM-DD HH:MM, empty: never)", Text),
    f("role", "Contact role (empty: the default)", Text),
];

const SOURCE_FIELDS: &[Field] = &[
    f(
        "words",
        "Only import posts with these words (one per line)",
        Multi,
    ),
    f("tags", "Add these tags (comma separated)", Text),
    f("resend", "Repost to my connections", Bool),
];

/// `Handlers/Invite.php` send.
const INVITE_FIELDS: &[Field] = &[
    f("recipients", "Email addresses (one per line)", Multi),
    f("subject", "Subject", Text),
    f("message", "Your message", Multi),
];

const BOOK_FIELDS: &[Field] = &[f("name", "Address book name", Text)];

/// `Handlers/Addressbook.php` fieldsFromBody: lists as `type | value` lines.
const CARD_FIELDS: &[Field] = &[
    f("fn", "Name", Text),
    f("org", "Organisation", Text),
    f("title", "Title", Text),
    f("tel", "Phones (one per line: type | number)", Multi),
    f("email", "Emails (one per line: type | address)", Multi),
    f(
        "impp",
        "Instant messengers (one per line: type | address)",
        Multi,
    ),
    f("url", "Websites (one per line: type | url)", Multi),
    f("note", "Note", Multi),
];

/// `Handlers/Admin.php` postSite: the everyday part (the rest stays web).
const SITE_FIELDS: &[Field] = &[
    f("sitename", "Site name", Text),
    f("banner", "Banner", Text),
    f("siteinfo", "About this site (BBCode)", Multi),
    f("admininfo", "Administrator info (BBCode)", Multi),
    f("site_location", "Site location", Text),
    f("register_policy", "Registration", Choice(REGISTER)),
    f("register_text", "Registration text", Multi),
    f(
        "max_daily_registrations",
        "Maximum daily registrations",
        Number,
    ),
    f("minimum_age", "Minimum age", Number),
    f("verify_email", "Verify email addresses", Bool),
    f("invitation_only", "Invitation only", Bool),
    f("invitation_also", "Also allow invitations", Bool),
    f(
        "disable_discover_tab",
        "Disable the public stream tab",
        Bool,
    ),
    f("site_firehose", "Site-wide public stream", Bool),
    f("open_pubstream", "Public stream without login", Bool),
    f("from_email", "Sender email", Text),
    f("from_email_name", "Sender name", Text),
    f(
        "maximagesize",
        "Maximum image size (bytes, 0: no limit)",
        Number,
    ),
    f(
        "default_expire_days",
        "Expire network content after days",
        Number,
    ),
];

const REGISTER: &[(&str, &str)] = &[("0", "Closed"), ("1", "Needs approval"), ("2", "Open")];

/// `Handlers/Admin.php` postSecurity.
const SECURITY_FIELDS: &[Field] = &[
    f("block_public", "Block public access to pages", Bool),
    f(
        "allowed_email",
        "Allowed email domains (comma separated)",
        Text,
    ),
    f(
        "not_allowed_email",
        "Refused email domains (comma separated)",
        Text,
    ),
    f("whitelisted_sites", "Allowed sites (one per line)", Multi),
    f("blacklisted_sites", "Blocked sites (one per line)", Multi),
    f(
        "whitelisted_channels",
        "Allowed channels (one per line)",
        Multi,
    ),
    f(
        "blacklisted_channels",
        "Blocked channels (one per line)",
        Multi,
    ),
    f("embed_allow", "Allowed embeds (one per line)", Multi),
    f("embed_deny", "Refused embeds (one per line)", Multi),
    f("embed_sslonly", "Only embed over https", Bool),
    f("cloud_disable_siteroot", "Hide the cloud root", Bool),
    f(
        "transport_security_header",
        "Send Strict-Transport-Security",
        Bool,
    ),
    f(
        "content_security_policy",
        "Send a Content-Security-Policy",
        Bool,
    ),
];

/// A queued settings form's body, over the fetched doc.
fn with_queued(doc: &Value, queued: &[(String, Value)], section: &str) -> Value {
    let mut d = doc.clone();
    let target = format!("{section}/form");
    if let (Some(o), Some((_, q))) = (d.as_object_mut(), queued.iter().rfind(|q| q.0 == target))
        && let Some(q) = q.as_object()
    {
        o.extend(q.clone());
    }
    d
}

/// Rows of the fields of `fields` with values, Enter opening `edit`.
fn field_rows(fields: &[Field], d: &Value, edit: &Act) -> Vec<Row> {
    fields
        .iter()
        .filter_map(|fl| {
            let v = &d[fl.key];
            let text = match (fl.kind, v) {
                (Bool, _) => if yes(v) { "yes" } else { "no" }.to_owned(),
                (Choice(opts), _) => {
                    let cur = v.as_str().map(str::to_owned).unwrap_or(v.to_string());
                    opts.iter()
                        .find(|o| o.0 == cur)
                        .map_or(cur, |o| o.1.to_owned())
                }
                (_, Value::String(x)) => x.lines().next().unwrap_or("").to_owned(),
                (_, Value::Array(a)) => format!("{} entries", a.len()),
                (_, Value::Null) => return None,
                (_, x) => x.to_string(),
            };
            let label = fl.label.split(" (").next().unwrap_or(fl.label);
            Some(Row {
                act: edit.clone(),
                ..row(label, text)
            })
        })
        .collect()
}

/// A card's `tels`/`emails`… as `type | value` lines.
fn typed_lines(v: &Value) -> String {
    list_of(v)
        .iter()
        .map(|x| format!("{} | {}", s(x, "type"), s(x, "value")))
        .collect::<Vec<_>>()
        .join("\n")
}

/// A card form's text back into the hub's `tel[]` + `tel_type[]` pairs.
pub fn card_body(c: &Value) -> Value {
    let mut out = json!({
        "fn": c["fn"], "org": c["org"], "title": c["title"], "note": c["note"],
    });
    for k in ["tel", "email", "impp", "url"] {
        let (mut vals, mut types) = (Vec::new(), Vec::new());
        for l in c[k].as_str().unwrap_or("").lines() {
            let (t, v) = l.split_once('|').unwrap_or(("", l));
            if !v.trim().is_empty() {
                types.push(t.trim().to_uppercase());
                vals.push(v.trim().to_owned());
            }
        }
        out[k] = json!(vals);
        out[format!("{k}_type")] = json!(types);
    }
    out
}

/// A page's rows.
pub fn rows(app: &App, sh: &Sheet, d: &Value, queued: &[(String, Value)]) -> Vec<Row> {
    let sub = sh.sub.as_deref();
    match (sh.module, sh.key) {
        (Module::Settings, "profile") => profile_rows(d, sub),
        (Module::Settings, "account") => account_rows(d),
        (Module::Settings, "channel") => {
            let d = with_queued(d, queued, "channel");
            let edit = form(
                "Channel",
                CHANNEL_FIELDS,
                d.clone(),
                Save::Setting("channel"),
            );
            let mut v = vec![Row {
                act: edit.clone(),
                note: "Enter edits; the custom role's permission limits are on the web".into(),
                ..row("Edit channel settings", "")
            }];
            v.extend(field_rows(CHANNEL_FIELDS, &d, &edit));
            v
        }
        (Module::Settings, "privacy") => {
            let mut v: Vec<Row> = PRIVACY
                .iter()
                .map(|&(k, label)| {
                    let target = format!("privacy/{k}");
                    let on = yes(&queued.iter().rfind(|q| q.0 == target).map_or(d, |q| &q.1)[k]);
                    Row {
                        act: Act::Set {
                            target,
                            body: json!({ k: i32::from(!on) }),
                            local: Local::None,
                        },
                        ..row(label, if on { "on" } else { "off" })
                    }
                })
                .collect();
            if yes(&d["nsfw_installed"]) {
                let edit = form(
                    "NSFW words",
                    NSFW_FIELDS,
                    d.clone(),
                    Save::Setting("privacy"),
                );
                v.push(Row {
                    act: edit,
                    ..row("NSFW words", s(d, "nsfw_words"))
                });
            }
            v
        }
        (Module::Settings, "locations") => {
            let mut v: Vec<Row> = list_of(&d["locations"])
                .iter()
                .map(|l| {
                    let id = l["id"].as_i64().unwrap_or(0);
                    let addr = s(l, "addr").to_owned();
                    let primary = yes(&l["primary"]);
                    Row {
                        note: s(l, "url").to_owned(),
                        act: if primary {
                            Act::None
                        } else {
                            write(
                                "/spa/settings/locations".into(),
                                json!({"action": "set_primary", "id": id}),
                                format!("make {addr} the primary location"),
                                "set_locations",
                                Some(format!("Make {addr} your primary location?")),
                            )
                        },
                        del: (!yes(&l["isLocal"])).then(|| {
                            write(
                                "/spa/settings/locations".into(),
                                json!({"action": "drop", "id": id}),
                                format!("drop the location {addr}"),
                                "set_locations",
                                Some(format!("Drop the location {addr}?")),
                            )
                        }),
                        ..row(
                            addr.clone(),
                            match (primary, yes(&l["isLocal"])) {
                                (true, true) => "primary · this hub",
                                (true, false) => "primary",
                                (false, true) => "this hub",
                                _ => "",
                            },
                        )
                    }
                })
                .collect();
            v.push(Row {
                act: write(
                    "/spa/settings/locations".into(),
                    json!({"action": "sync"}),
                    "sync channel locations".into(),
                    "",
                    None,
                ),
                note: "tells your connections where your channel lives".into(),
                ..row("Sync all locations", "")
            });
            v
        }
        (Module::Settings, "blocked") => list_of(d)
            .iter()
            .map(|b| {
                let who = s(b, "address").to_owned();
                Row {
                    note: b["until"]
                        .as_str()
                        .map(|u| format!("until {u}"))
                        .unwrap_or_default(),
                    del: Some(write(
                        "/spa/blocklist".into(),
                        json!({"action": "unblock", "author": s(b, "hash")}),
                        format!("unblock {who}"),
                        "blocked",
                        Some(format!("Unblock {who}?")),
                    )),
                    ..row(s(b, "name"), who.clone())
                }
            })
            .collect(),
        (Module::Connections | Module::Directory, k) => directory_rows(app, k, sub, d),
        (Module::Admin, k) => admin_rows(k, d),
        (Module::Addressbook, _) => book_rows(d, sub),
        _ => Vec::new(),
    }
}

fn profile_rows(d: &Value, sub: Option<&str>) -> Vec<Row> {
    let Some(id) = sub else {
        return list_of(d)
            .iter()
            .map(|p| {
                let id = p["id"].as_i64().unwrap_or(0);
                let name = s(p, "profile_name").to_owned();
                Row {
                    note: s(p, "pdesc").to_owned(),
                    act: Act::Sub(id.to_string()),
                    del: (!yes(&p["is_default"])).then(|| {
                        write(
                            format!("/spa/profiles/{id}/delete"),
                            json!({}),
                            format!("delete the profile {name}"),
                            "profiles",
                            Some(format!("Delete the profile \u{201c}{name}\u{201d}?")),
                        )
                    }),
                    ..row(
                        name.clone(),
                        if yes(&p["is_default"]) {
                            format!("{} · default", s(p, "fullname"))
                        } else {
                            s(p, "fullname").to_owned()
                        },
                    )
                }
            })
            .collect();
    };
    let edit = form(
        format!("Profile \u{201c}{}\u{201d}", s(d, "profile_name")),
        PROFILE_FIELDS,
        d.clone(),
        partial_save(format!("/spa/profiles/{id}"), "profile change", "profiles"),
    );
    let mut v = vec![Row {
        act: edit.clone(),
        note: "Enter on any field edits the profile".into(),
        ..row("Edit this profile", "")
    }];
    v.extend(
        field_rows(PROFILE_FIELDS, d, &edit)
            .into_iter()
            .filter(|r| !r.value.is_empty()),
    );
    v
}

fn account_rows(d: &Value) -> Vec<Row> {
    let mut v = vec![row("Email", s(d, "$email"))];
    let quotas = list_of(&d["quotas"]);
    if !quotas.is_empty() {
        v.push(head("Limits"));
    }
    for q in quotas {
        let lim = match q["limit"].as_f64() {
            Some(l) if l > 0.0 => l.to_string(),
            _ => "no limit".into(),
        };
        v.push(row(
            s(&q, "key").replace('_', " "),
            match q["usage"].as_f64() {
                Some(u) => format!("{u} of {lim}"),
                None => lim,
            },
        ));
    }
    let types = list_of(&d["storage"]["types"]);
    if !types.is_empty() {
        v.push(head("Storage"));
    }
    for t in types {
        v.push(row(
            s(&t, "kind"),
            format!(
                "{} in {} files",
                human_bytes(t["bytes"].as_f64().unwrap_or(0.0)),
                t["files"]
            ),
        ));
    }
    v
}

fn human_bytes(n: f64) -> String {
    let mut v = n;
    for unit in ["B", "KB", "MB", "GB"] {
        if v < 1024.0 {
            return format!("{v:.0} {unit}");
        }
        v /= 1024.0;
    }
    format!("{v:.1} TB")
}

fn directory_rows(app: &App, k: &str, sub: Option<&str>, d: &Value) -> Vec<Row> {
    match (k, sub) {
        ("contact-roles", _) => list_of(d)
            .iter()
            .map(|r| {
                let name = s(r, "name").to_owned();
                let mut note = vec![];
                if yes(&r["is_default"]) {
                    note.push("default for new connections");
                }
                if yes(&r["system"]) {
                    note.push("built in");
                }
                Row {
                    note: note.join(" · "),
                    act: Act::Web("/directory/contact-roles".into()),
                    del: (!yes(&r["system"])).then(|| {
                        write_as(
                            "DELETE",
                            false,
                            format!("/spa/connections/permcats?name={}", urlenc(&name)),
                            json!({}),
                            format!("delete the contact role {name}"),
                            "permcats",
                            Some(format!("Delete the contact role \u{201c}{name}\u{201d}?")),
                        )
                    }),
                    ..row(s(r, "label"), format!("{} connections", r["count"]))
                }
            })
            .collect(),
        ("privacy-groups", None) => list_of(d)
            .iter()
            .map(|g| {
                let id = g["id"].as_i64().unwrap_or(0);
                let name = s(g, "name").to_owned();
                let mut note = vec![];
                if yes(&g["is_default_acl"]) {
                    note.push("default audience of new posts");
                }
                if yes(&g["is_default_group"]) {
                    note.push("new connections join it");
                }
                if yes(&g["visible"]) {
                    note.push("members see each other");
                }
                Row {
                    note: note.join(" · "),
                    act: Act::Sub(id.to_string()),
                    del: Some(write_as(
                        "DELETE",
                        false,
                        format!("/spa/privacy-groups/{id}"),
                        json!({}),
                        format!("delete the group {name}"),
                        "groups",
                        Some(format!("Delete the group \u{201c}{name}\u{201d}?")),
                    )),
                    ..row(name.clone(), format!("{} members", g["member_count"]))
                }
            })
            .collect(),
        ("privacy-groups", Some(id)) if id.ends_with('+') => {
            let id = id.trim_end_matches('+');
            list_of(d)
                .iter()
                .map(|c| {
                    let who = s(c, "name").to_owned();
                    Row {
                        act: write(
                            format!("/spa/privacy-groups/{id}/toggle"),
                            json!({"xchan_hash": s(c, "xchan_hash")}),
                            format!("add {who} to a group"),
                            "group",
                            None,
                        ),
                        ..row(who.clone(), s(c, "addr"))
                    }
                })
                .collect()
        }
        ("privacy-groups", Some(id)) => {
            let g = &d["group"];
            let flag = |key: &str, set: &'static str, label: &str| {
                let on = yes(&g[key]);
                Row {
                    act: write(
                        format!("/spa/privacy-groups/{id}"),
                        json!({ set: !on }),
                        format!("group setting: {label}"),
                        "group",
                        None,
                    ),
                    ..row(label, if on { "yes" } else { "no" })
                }
            };
            let mut v = vec![
                Row {
                    act: form(
                        "Group",
                        GROUP_FIELDS,
                        g.clone(),
                        partial_save(format!("/spa/privacy-groups/{id}"), "group change", "group"),
                    ),
                    ..row("Name", s(g, "name"))
                },
                flag("visible", "visible", "Members see each other"),
                flag(
                    "is_default_acl",
                    "set_default_acl",
                    "Default audience of new posts",
                ),
                flag(
                    "is_default_group",
                    "set_default_group",
                    "New connections join it",
                ),
                head("Members (n adds, d removes)"),
            ];
            // `visible` is sent as 0/1 by the web; the hub reads intval.
            if let Some(Act::Write(a, _)) = v.get_mut(1).map(|r| &mut r.act)
                && let Action::Hub { body, .. } = a.as_mut()
            {
                *body = json!({"visible": i32::from(!yes(&g["visible"]))}).to_string();
            }
            v.extend(list_of(&d["members"]).iter().map(|c| {
                let who = s(c, "name").to_owned();
                Row {
                    del: Some(write(
                        format!("/spa/privacy-groups/{id}/toggle"),
                        json!({"xchan_hash": s(c, "xchan_hash")}),
                        format!("remove {who} from a group"),
                        "group",
                        None,
                    )),
                    ..row(who.clone(), s(c, "addr"))
                }
            }));
            v
        }
        ("guest-access", _) => {
            let roles: Vec<String> = list_of(&d["meta"]["roles"])
                .iter()
                .map(|r| s(r, "name").to_owned())
                .collect();
            let mut v: Vec<Row> = list_of(d)
                .iter()
                .map(|t| {
                    let id = t["id"].as_i64().unwrap_or(0);
                    let name = s(t, "name").to_owned();
                    let mut cfg = t.clone();
                    cfg["expires"] = t["expires"].as_str().unwrap_or("").into();
                    Row {
                        note: format!(
                            "{}{}",
                            s(t, "guest_addr"),
                            match t["expires"].as_str() {
                                Some(e) if yes(&t["expired"]) => format!(" · expired {e}"),
                                Some(e) => format!(" · expires {e}"),
                                None => String::new(),
                            }
                        ),
                        act: form(
                            format!("Guest {name}"),
                            TOKEN_FIELDS,
                            cfg,
                            hub_save(
                                false,
                                format!("/spa/tokens/{id}"),
                                "guest change",
                                "tokens",
                                json!({}),
                            ),
                        ),
                        del: Some(write(
                            format!("/spa/tokens/{id}/delete"),
                            json!({}),
                            format!("remove the guest {name}"),
                            "tokens",
                            Some(format!("Remove guest access for {name}?")),
                        )),
                        ..row(name.clone(), s(t, "role"))
                    }
                })
                .collect();
            if let Some(q) = d["meta"]["quota"].as_object() {
                v.push(Row {
                    note: format!("contact roles: {}", roles.join(", ")),
                    ..row(
                        "Guests",
                        match q.get("limit").and_then(Value::as_i64) {
                            Some(l) => format!("{} of {l}", q["used"]),
                            None => q["used"].to_string(),
                        },
                    )
                });
            }
            v
        }
        ("sources", _) => list_of(d)
            .iter()
            .map(|src| {
                let id = src["id"].as_i64().unwrap_or(0);
                let name = src["name"].as_str().unwrap_or("Any channel").to_owned();
                Row {
                    note: [s(src, "words"), s(src, "tags")]
                        .iter()
                        .filter(|x| !x.is_empty())
                        .map(|x| x.replace('\n', ", "))
                        .collect::<Vec<_>>()
                        .join(" · "),
                    act: form(
                        format!("Source {name}"),
                        SOURCE_FIELDS,
                        src.clone(),
                        hub_save(
                            false,
                            "/spa/sources".into(),
                            "channel source change",
                            "sources",
                            json!({"id": id, "xchan": src["xchan"]}),
                        ),
                    ),
                    del: Some(write_as(
                        "DELETE",
                        false,
                        format!("/spa/sources/{id}"),
                        json!({}),
                        format!("remove the source {name}"),
                        "sources",
                        Some(format!("Stop sourcing {name}?")),
                    )),
                    ..row(name.clone(), src["addr"].as_str().unwrap_or("*"))
                }
            })
            .collect(),
        ("invite", _) => {
            let q = &d["quota"];
            vec![
                row(
                    "Your invitations",
                    match q["my_max"].as_i64() {
                        Some(m) => format!("{} of {m}", q["mine"]),
                        None => format!("{} (no limit)", q["mine"]),
                    },
                ),
                row("Valid until", s(&d["expire"], "due")),
                Row {
                    act: new_invite(d),
                    note: "n or Enter: write one (sends email from the hub)".into(),
                    ..row("Invite people", "")
                },
            ]
        }
        ("hubs", _) => list_of(&d["sites"])
            .iter()
            .map(|h| Row {
                note: [s(h, "location"), s(h, "access"), s(h, "register")]
                    .iter()
                    .filter(|x| !x.is_empty())
                    .copied()
                    .collect::<Vec<_>>()
                    .join(" · "),
                act: Act::Web(s(h, "url").to_owned()),
                ..row(
                    s(h, "host"),
                    format!("{} {}", s(h, "project"), s(h, "version")),
                )
            })
            .collect(),
        _ => {
            let _ = app;
            Vec::new()
        }
    }
}

fn new_invite(d: &Value) -> Act {
    form(
        "Invite people",
        INVITE_FIELDS,
        json!({}),
        hub_save(
            true,
            "/spa/invite".into(),
            "invitations",
            "invite",
            json!({"lang": d["default_lang"], "style": d["default_style"]}),
        ),
    )
}

fn urlenc(x: &str) -> String {
    x.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

fn admin_rows(k: &str, d: &Value) -> Vec<Row> {
    let adm = |what: &str, body: Value, label: String, ask: Option<String>| {
        write(
            format!("/spa/admin/{what}"),
            body,
            label,
            &format!("adm_{what}"),
            ask,
        )
    };
    match k {
        "site" | "security" => {
            let (fields, title) = if k == "site" {
                (SITE_FIELDS, "Site")
            } else {
                (SECURITY_FIELDS, "Security")
            };
            let mut cfg = d.clone();
            if let Some(p) = cfg["register_policy"].as_i64() {
                cfg["register_policy"] = p.to_string().into();
            }
            let edit = form(
                title,
                fields,
                cfg.clone(),
                partial_save(
                    format!("/spa/admin/{k}"),
                    "site settings",
                    &format!("adm_{k}"),
                ),
            );
            let mut v = vec![Row {
                act: edit.clone(),
                note: "the other settings are on the web".into(),
                ..row(format!("Edit {}", title.to_lowercase()), "")
            }];
            v.extend(field_rows(fields, &cfg, &edit));
            v
        }
        "accounts" => {
            let mut v = Vec::new();
            let pending = list_of(&d["pending"]);
            if !pending.is_empty() {
                v.push(head("Waiting for approval (Enter approves, d denies)"));
            }
            for p in pending {
                let email = s(&p, "reg_email").to_owned();
                v.push(Row {
                    note: format!("{} · {}", s(&p, "reg_created"), s(&p, "msg")),
                    act: adm(
                        "accounts",
                        json!({"action": "approve", "reg_id": p["reg_id"]}),
                        format!("approve {email}"),
                        Some(format!("Approve the registration of {email}?")),
                    ),
                    del: Some(adm(
                        "accounts",
                        json!({"action": "deny", "reg_id": p["reg_id"]}),
                        format!("deny {email}"),
                        Some(format!("Deny the registration of {email}?")),
                    )),
                    ..row(
                        email.clone(),
                        if yes(&p["unverified"]) {
                            "unverified"
                        } else {
                            ""
                        },
                    )
                });
            }
            v.push(head("Accounts (Enter blocks or unblocks, d deletes)"));
            for a in list_of(&d["data"]) {
                let id = a["account_id"].as_i64().unwrap_or(0);
                let email = s(&a, "account_email").to_owned();
                let blocked = yes(&a["blocked"]);
                v.push(Row {
                    note: format!(
                        "channels: {} · last login {}",
                        s(&a, "channels").trim(),
                        when(s(&a, "account_lastlog"))
                    ),
                    act: adm(
                        "accounts",
                        json!({"action": if blocked {"unblock"} else {"block"}, "account_id": id}),
                        format!("{} {email}", if blocked { "unblock" } else { "block" }),
                        Some(format!(
                            "{} the account {email}?",
                            if blocked { "Unblock" } else { "Block" }
                        )),
                    ),
                    del: Some(adm(
                        "accounts",
                        json!({"action": "delete", "account_id": id}),
                        format!("delete the account {email}"),
                        Some(format!(
                            "Delete the account {email} and all its channels? This can't be undone."
                        )),
                    )),
                    ..row(email.clone(), if blocked { "blocked" } else { "" })
                });
            }
            v
        }
        "channels" => list_of(d)
            .iter()
            .map(|c| {
                let id = c["channel_id"].as_i64().unwrap_or(0);
                let nick = s(c, "channel_address").to_owned();
                let blocked = yes(&c["blocked"]);
                Row {
                    note: format!(
                        "@{nick} · account {} · last post {}",
                        c["channel_account_id"],
                        when(s(c, "channel_lastpost"))
                    ),
                    act: adm(
                        "channels",
                        json!({"action": if blocked {"unblock"} else {"block"}, "channel_id": id}),
                        format!("{} {nick}", if blocked { "unblock" } else { "block" }),
                        Some(format!(
                            "{} the channel {nick}?",
                            if blocked { "Unblock" } else { "Block" }
                        )),
                    ),
                    del: Some(adm(
                        "channels",
                        json!({"action": "delete", "channel_id": id}),
                        format!("delete the channel {nick}"),
                        Some(format!("Delete the channel {nick}? This can't be undone.")),
                    )),
                    ..row(
                        s(c, "channel_name"),
                        [
                            blocked.then_some("blocked"),
                            yes(&c["allowcode"]).then_some("may post code"),
                        ]
                        .into_iter()
                        .flatten()
                        .collect::<Vec<_>>()
                        .join(" · "),
                    )
                }
            })
            .collect(),
        "service-classes" => list_of(&d["classes"])
            .iter()
            .map(|c| {
                let name = s(c, "name").to_owned();
                Row {
                    note: c["properties"]
                        .as_object()
                        .map(|p| {
                            p.iter()
                                .map(|(k, v)| {
                                    format!(
                                        "{k} {}",
                                        v.as_str().map_or(v.to_string(), str::to_owned)
                                    )
                                })
                                .collect::<Vec<_>>()
                                .join(" · ")
                        })
                        .unwrap_or_default(),
                    act: adm(
                        "service-classes",
                        json!({"action": "set_default", "name": name}),
                        format!("make {name} the default service class"),
                        Some(format!("Make {name} the default service class?")),
                    ),
                    ..row(
                        name.clone(),
                        format!(
                            "{} accounts{}",
                            c["account_count"],
                            if yes(&c["is_default"]) {
                                " · default"
                            } else {
                                ""
                            }
                        ),
                    )
                }
            })
            .collect(),
        "features" => list_of(&d["sections"])
            .iter()
            .flat_map(|sec| {
                std::iter::once(head(s(sec, "label"))).chain(
                    list_of(&sec["items"]).into_iter().map(|it| {
                        let id = s(&it, "id").to_owned();
                        let on = yes(&it["enabled"]);
                        Row {
                            note: s(&it, "desc").to_owned(),
                            act: adm(
                                "features",
                                json!({ id.clone(): !on }),
                                format!("feature {id} {}", if on { "off" } else { "on" }),
                                None,
                            ),
                            ..row(s(&it, "label"), if on { "on" } else { "off" })
                        }
                    }),
                )
            })
            .collect(),
        "addons" => list_of(&d["addons"])
            .iter()
            .map(|a| {
                let slug = s(a, "slug").to_owned();
                let on = yes(&a["active"]);
                Row {
                    note: s(a, "description").to_owned(),
                    act: adm(
                        "addons",
                        json!({"action": "toggle", "name": slug}),
                        format!("addon {slug} {}", if on { "off" } else { "on" }),
                        Some(format!(
                            "Turn the addon {slug} {}?",
                            if on { "off" } else { "on" }
                        )),
                    ),
                    ..row(
                        s(a, "name"),
                        format!("{} {}", if on { "on" } else { "off" }, s(a, "version")),
                    )
                }
            })
            .collect(),
        "themes" => list_of(&d["themes"])
            .iter()
            .map(|t| {
                let name = s(t, "name").to_owned();
                let on = yes(&t["allowed"]);
                Row {
                    note: s(t, "description").to_owned(),
                    act: adm(
                        "themes",
                        json!({"action": "toggle", "theme": name}),
                        format!(
                            "theme {name} {}",
                            if on { "not allowed" } else { "allowed" }
                        ),
                        None,
                    ),
                    ..row(
                        name.clone(),
                        [
                            Some(if on { "allowed" } else { "not allowed" }),
                            yes(&t["current"]).then_some("site default"),
                        ]
                        .into_iter()
                        .flatten()
                        .collect::<Vec<_>>()
                        .join(" · "),
                    )
                }
            })
            .collect(),
        "profile-fields" => {
            let mut v = vec![
                Row {
                    note: s(d, "basic").to_owned(),
                    ..row("Basic", "")
                },
                Row {
                    note: s(d, "advanced").to_owned(),
                    ..row("Advanced", "")
                },
            ];
            let custom = list_of(&d["custom_fields"]);
            if !custom.is_empty() {
                v.push(head("Custom fields"));
            }
            v.extend(custom.iter().map(|c| {
                row(
                    c["field_desc"]
                        .as_str()
                        .or(c["field_name"].as_str())
                        .unwrap_or(""),
                    s(c, "field_name"),
                )
            }));
            v
        }
        "db-updates" => {
            let mut u = list_of(&d["updates"]);
            u.sort_by_key(|x| x["status"] == "success");
            u.iter()
                .map(|x| row(format!("Update {}", x["update"]), s(x, "status")))
                .collect()
        }
        "logs" => {
            let mut v = vec![
                row("Log file", d["logfile"].as_str().unwrap_or("(none)")),
                row(
                    "Debugging",
                    format!(
                        "{} · level {}",
                        if yes(&d["debugging"]) { "on" } else { "off" },
                        d["loglevel"]
                    ),
                ),
            ];
            if !list_of(&d["entries"]).is_empty() {
                v.push(head("Newest first"));
            }
            v.extend(list_of(&d["entries"]).iter().take(200).map(|e| Row {
                note: s(e, "message").chars().take(300).collect(),
                ..row(e["ts"].as_str().unwrap_or(""), s(e, "level"))
            }));
            v
        }
        _ => Vec::new(),
    }
}

fn book_rows(d: &Value, sub: Option<&str>) -> Vec<Row> {
    let Some(id) = sub else {
        return list_of(d)
            .iter()
            .map(|b| {
                let id = b["id"].as_i64().unwrap_or(0);
                let name = s(b, "displayname").to_owned();
                Row {
                    act: Act::Sub(id.to_string()),
                    del: Some(write(
                        format!("/spa/addressbook/{id}/delete"),
                        json!({}),
                        format!("delete the address book {name}"),
                        "addressbook",
                        Some(format!(
                            "Delete the address book \u{201c}{name}\u{201d} and its cards?"
                        )),
                    )),
                    ..row(name.clone(), "")
                }
            })
            .collect();
    };
    list_of(&d["cards"])
        .iter()
        .map(|c| {
            let name = s(c, "fn").to_owned();
            let uri = s(c, "uri");
            let mut cfg = c.clone();
            for (k, list) in [
                ("tel", "tels"),
                ("email", "emails"),
                ("impp", "impps"),
                ("url", "urls"),
            ] {
                cfg[k] = typed_lines(&c[list]).into();
            }
            let first = |k: &str| {
                list_of(&c[k])
                    .first()
                    .map(|x| s(x, "value").to_owned())
                    .unwrap_or_default()
            };
            Row {
                note: [first("emails"), first("tels"), s(c, "org").to_owned()]
                    .into_iter()
                    .filter(|x| !x.is_empty())
                    .collect::<Vec<_>>()
                    .join(" · "),
                act: form(
                    format!("Contact {name}"),
                    CARD_FIELDS,
                    cfg,
                    card_save(
                        false,
                        format!("/spa/addressbook/{id}/card/update"),
                        "contact change",
                        // Addresses aren't in the form: send them back as
                        // they are, or the hub drops them (it rebuilds ADR
                        // from the request, `fieldsFromBody`).
                        json!({
                            "uri": uri,
                            "adr": list_of(&c["adrs"]).iter().map(|x| x["parts"].clone()).collect::<Vec<_>>(),
                            "adr_type": list_of(&c["adrs"]).iter().map(|x| x["type"].clone()).collect::<Vec<_>>(),
                        }),
                    ),
                ),
                del: Some(write(
                    format!("/spa/addressbook/{id}/card/delete"),
                    json!({"uri": uri}),
                    format!("delete the contact {name}"),
                    "addressbook",
                    Some(format!("Delete the contact {name}?")),
                )),
                ..row(name.clone(), s(c, "title"))
            }
        })
        .collect()
}

/// What `n` does on a page.
pub fn new_act(app: &App, sh: &Sheet) -> Option<Act> {
    let sub = sh.sub.as_deref();
    let d = app
        .acct()
        .and_then(|a| app.doc_json(a, &format!("w:{}", doc(sh)?)))
        .unwrap_or_default();
    Some(match (sh.key, sub) {
        ("profile", None) => form(
            "New profile",
            NEW_PROFILE,
            json!({}),
            hub_save(
                true,
                "/spa/profiles/new".into(),
                "new profile",
                "profiles",
                json!({}),
            ),
        ),
        ("blocked", _) => form(
            "Block a channel",
            BLOCK_FIELDS,
            json!({}),
            hub_save(
                false,
                "/spa/blocklist".into(),
                "block a channel",
                "blocked",
                json!({"action": "block"}),
            ),
        ),
        ("privacy-groups", None) => form(
            "New privacy group",
            GROUP_FIELDS,
            json!({}),
            hub_save(
                true,
                "/spa/privacy-groups".into(),
                "new privacy group",
                "groups",
                json!({}),
            ),
        ),
        ("privacy-groups", Some(id)) if !id.ends_with('+') => Act::Sub(format!("{id}+")),
        ("guest-access", _) => form(
            "New guest",
            TOKEN_FIELDS,
            json!({"token": random_token()}),
            hub_save(true, "/spa/tokens".into(), "new guest", "tokens", json!({})),
        ),
        ("invite", _) => new_invite(&d),
        _ if sh.module == Module::Addressbook => match sub {
            None => form(
                "New address book",
                BOOK_FIELDS,
                json!({}),
                hub_save(
                    true,
                    "/spa/addressbook/create".into(),
                    "new address book",
                    "addressbook",
                    json!({}),
                ),
            ),
            Some(id) => form(
                "New contact",
                CARD_FIELDS,
                json!({}),
                card_save(
                    true,
                    format!("/spa/addressbook/{id}/card/create"),
                    "new contact",
                    json!({}),
                ),
            ),
        },
        _ => return None,
    })
}

/// A guest password (the web asks the hub, `GET /spa/tokens/new`; any
/// unguessable string works: `Handlers/Tokens.php` save only needs one).
fn random_token() -> String {
    use std::hash::{BuildHasher, RandomState};
    let mut out = String::new();
    for i in 0..2u8 {
        let mut n = RandomState::new().hash_one(i);
        for _ in 0..8 {
            out.push(b"abcdefghijkmnpqrstuvwxyz23456789"[(n % 32) as usize] as char);
            n /= 32;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn card_lines_become_typed_pairs() {
        let b = card_body(&json!({"fn": "Ann", "tel": "cell | 123\n | 456\nwork|", "email": ""}));
        assert_eq!(b["tel"], json!(["123", "456"]));
        assert_eq!(b["tel_type"], json!(["CELL", ""]));
        assert_eq!(b["email"], json!([]));
    }

    #[test]
    fn docs_follow_sub_pages() {
        let mut sh = Sheet::new(Module::Directory, "privacy-groups");
        assert_eq!(doc(&sh).as_deref(), Some("groups"));
        sh.sub = Some("4".into());
        assert_eq!(doc(&sh).as_deref(), Some("groups:4"));
        sh.sub = Some("4+".into());
        assert_eq!(doc(&sh).as_deref(), Some("groupadd:4"));
        assert_eq!(
            doc(&Sheet::new(Module::Admin, "logs")).as_deref(),
            Some("adm_logs")
        );
    }

    #[test]
    fn partial_saves_send_only_changes() {
        let spec = FormSpec {
            title: String::new(),
            fields: PROFILE_FIELDS,
            config: json!({"fullname": "A", "pdesc": "", "hide_friends": 0}),
            save: partial_save("/spa/profiles/1".into(), "x", "profiles"),
        };
        let mut c = super::super::settings::form_values(PROFILE_FIELDS, &spec.config);
        c["pdesc"] = "new".into();
        assert_eq!(spec.body(&c), json!({"pdesc": "new"}));
        let full = FormSpec {
            save: hub_save(false, "/spa/x".into(), "x", "", json!({"id": 3})),
            fields: GROUP_FIELDS,
            ..spec
        };
        assert_eq!(
            full.body(&json!({"name": "G"})),
            json!({"name": "G", "visible": false, "id": 3})
        );
    }

    #[test]
    fn tokens_are_long_and_plain() {
        let t = random_token();
        assert_eq!(t.len(), 16);
        assert!(t.bytes().all(|b| b.is_ascii_alphanumeric()));
    }
}
