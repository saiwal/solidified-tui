//! The connection ⋯ menu (`.` on the Connections page): block, ignore,
//! archive, hide, change the contact role, remove, open on the web. The web's
//! connection editor (`modules/directory`, `POST /spa/connections/:id` with
//! any of `blocked`, `ignored`, `archived`, `hidden`, `role`;
//! `DELETE /spa/connections/:id`, `Handlers/Connections.php`). Writes go
//! through the outbox (`hub_write`); flush then pulls the list again.

use ratatui::widgets::ListState;
use serde_json::{Value, json};
use solidified_store::{Action, ConnectionRow};

use super::App;
use super::windows::{MenuAct, Popup};

fn has(c: &ConnectionRow, flag: &str) -> bool {
    c.status.contains(&format!("\"{flag}\""))
}

fn write(method: &str, id: i64, body: Value, label: String) -> MenuAct {
    MenuAct::Hub(Box::new(Action::Hub {
        create: false,
        method: method.into(),
        path: format!("/spa/connections/{id}"),
        body: body.to_string(),
        label,
        forget: String::new(),
    }))
}

fn menu(title: String, items: Vec<(char, String, MenuAct)>) -> Popup {
    let mut list = ListState::default();
    list.select(Some(0));
    Popup::Menu { title, items, list }
}

/// The flag toggles, in menu order: (key, flag, verb on, verb off).
const FLAGS: [(char, &str, &str, &str); 4] = [
    ('b', "blocked", "Block", "Unblock"),
    ('i', "ignored", "Ignore", "Stop ignoring"),
    ('a', "archived", "Archive", "Unarchive"),
    ('h', "hidden", "Hide", "Unhide"),
];

/// The ⋯ menu of one connection.
pub fn menu_for(c: &ConnectionRow) -> Popup {
    let mut items: Vec<(char, String, MenuAct)> = FLAGS
        .iter()
        .map(|&(k, flag, on, off)| {
            let set = !has(c, flag);
            let verb = if set { on } else { off };
            (
                k,
                verb.to_owned(),
                write(
                    "POST",
                    c.id,
                    json!({ flag: set }),
                    format!("{} {}", verb.to_lowercase(), c.name),
                ),
            )
        })
        .collect();
    items.push((
        'r',
        format!(
            "Contact role… ({})",
            if c.role.is_empty() {
                "default"
            } else {
                &c.role
            }
        ),
        MenuAct::ConnRoles(c.id, c.name.clone()),
    ));
    items.push((
        'x',
        "Remove connection…".into(),
        MenuAct::ConnRemove(c.id, c.name.clone()),
    ));
    if !c.url.is_empty() {
        items.push((
            'w',
            "Open their channel on the web".into(),
            MenuAct::Web(c.url.clone()),
        ));
    }
    menu(c.name.clone(), items)
}

/// The contact roles to pick from (hub doc `permcats`, `{data, meta}`).
pub fn roles_menu(app: &App, id: i64, name: &str) -> Popup {
    let roles: Vec<Value> = app
        .acct()
        .and_then(|a| app.doc_json(a, "w:permcats"))
        .and_then(|d| d["data"].as_array().cloned())
        .unwrap_or_default();
    let keys = "123456789abcdefghijklmnopqrstuvwxyz";
    let mut items: Vec<(char, String, MenuAct)> = roles
        .iter()
        .zip(keys.chars())
        .map(|(r, k)| {
            let role = r["name"].as_str().unwrap_or("").to_owned();
            let label = r["label"].as_str().unwrap_or(&role).to_owned();
            (
                k,
                label.clone(),
                write(
                    "POST",
                    id,
                    json!({ "role": role }),
                    format!("make {name}'s role {label}"),
                ),
            )
        })
        .collect();
    if items.is_empty() {
        items.push((
            'n',
            "Roles not fetched yet: try again in a moment".into(),
            MenuAct::Nothing,
        ));
    }
    menu(format!("Contact role for {name}"), items)
}

/// "Remove …?" (the web asks too; the hub drops their posts from your stream).
pub fn remove_confirm(id: i64, name: &str) -> Popup {
    menu(
        format!("Remove {name}? Their posts leave your stream."),
        vec![
            (
                'y',
                "Remove".into(),
                write("DELETE", id, json!({}), format!("remove {name}")),
            ),
            ('n', "Keep".into(), MenuAct::Nothing),
        ],
    )
}

/// Status words for the list row (pending has its own badge).
pub fn badges(c: &ConnectionRow) -> Vec<&'static str> {
    FLAGS.iter().filter(|f| has(c, f.1)).map(|f| f.1).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn conn(status: &str) -> ConnectionRow {
        ConnectionRow {
            id: 7,
            name: "Ann".into(),
            address: "ann@h".into(),
            url: "https://h/channel/ann".into(),
            photo: String::new(),
            network: "zot6".into(),
            is_forum: false,
            connected: String::new(),
            role: String::new(),
            pending: false,
            status: status.into(),
            unreachable: false,
        }
    }

    #[test]
    fn menu_flips_each_flag() {
        let Popup::Menu { items, .. } = menu_for(&conn(r#"["blocked"]"#)) else {
            panic!("a menu");
        };
        assert_eq!(items[0].1, "Unblock");
        assert_eq!(items[1].1, "Ignore");
        match &items[0].2 {
            MenuAct::Hub(a) => match a.as_ref() {
                Action::Hub { path, body, .. } => {
                    assert_eq!(path, "/spa/connections/7");
                    assert_eq!(body, r#"{"blocked":false}"#);
                }
                _ => panic!("a hub write"),
            },
            _ => panic!("a write"),
        }
        assert_eq!(badges(&conn(r#"["pending","hidden"]"#)), ["hidden"]);
    }
}
