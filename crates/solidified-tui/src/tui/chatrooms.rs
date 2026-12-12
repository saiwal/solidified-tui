//! Making, changing and deleting our chat rooms from the room list (`n`,
//! `e`, `d`), as the web's chat module: `POST /spa/chat/:nick/new {name,
//! expire, visibility}`, `POST /spa/chat/:nick/:id/update {name, expire}`
//! (every key optional), `POST /spa/chat/:nick/:id/drop` (`Handlers/Chat.php`;
//! a custom audience stays on the web). Through the outbox (`hub_write` /
//! `hub_create`); flush then has the daemon pull the rooms again.

use serde_json::json;
use solidified_store::{Action, ChatRoomRow};

use super::settings::{Field, FieldKind, FormSpec, Save};
use super::sheet::Act;

const VISIBILITY: &[(&str, &str)] = &[
    ("public", "Anyone who can see the channel"),
    ("connections", "My connections"),
    ("private", "Only me"),
];

const NEW_ROOM: &[Field] = &[
    Field {
        key: "name",
        label: "Room name",
        kind: FieldKind::Text,
    },
    Field {
        key: "expire",
        label: "Delete messages after (minutes, 0: never)",
        kind: FieldKind::Number,
    },
    Field {
        key: "visibility",
        label: "Who may enter",
        kind: FieldKind::Choice(VISIBILITY),
    },
];

const EDIT_ROOM: &[Field] = &[
    Field {
        key: "name",
        label: "Room name",
        kind: FieldKind::Text,
    },
    Field {
        key: "expire",
        label: "Delete messages after (minutes, 0: never)",
        kind: FieldKind::Number,
    },
];

fn save(create: bool, path: String, label: &str, partial: bool) -> Save {
    Save::Hub {
        create,
        path,
        label: label.into(),
        forget: String::new(),
        extra: json!({}),
        map: None,
        partial,
    }
}

/// What `n` (new), `e` (edit) or `d` (delete) does on the room list.
pub fn room_act(nick: &str, action: &str, sel: Option<&ChatRoomRow>) -> Option<Act> {
    Some(match (action, sel) {
        ("page.primary", _) => Act::Form(Box::new(FormSpec {
            title: "New chat room".into(),
            fields: NEW_ROOM,
            // The hub's default expiry (`createRoom`: 120).
            config: json!({"expire": 120, "visibility": "connections"}),
            save: save(
                true,
                format!("/spa/chat/{nick}/new"),
                "new chat room",
                false,
            ),
        })),
        ("item.edit", Some(r)) => Act::Form(Box::new(FormSpec {
            title: format!("Room \u{201c}{}\u{201d}", r.name),
            fields: EDIT_ROOM,
            config: json!({"name": r.name, "expire": r.expire}),
            save: save(
                false,
                format!("/spa/chat/{nick}/{}/update", r.id),
                "chat room change",
                true,
            ),
        })),
        ("item.delete", Some(r)) => Act::Write(
            Box::new(Action::Hub {
                create: false,
                method: "POST".into(),
                path: format!("/spa/chat/{nick}/{}/drop", r.id),
                body: "{}".into(),
                label: format!("delete the chat room {}", r.name),
                forget: String::new(),
            }),
            Some(format!(
                "Delete the room \u{201c}{}\u{201d} and its messages?",
                r.name
            )),
        ),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn room_writes_go_to_the_rooms_routes() {
        let r = ChatRoomRow {
            id: 4,
            name: "Lobby".into(),
            expire: 120,
            in_room: 0,
        };
        let Some(Act::Form(spec)) = room_act("me", "item.edit", Some(&r)) else {
            panic!("a form");
        };
        // Only what changed goes (the route keeps the rest).
        let mut c = super::super::settings::form_values(spec.fields, &spec.config);
        c["name"] = "Hall".into();
        assert_eq!(spec.body(&c), json!({"name": "Hall"}));
        match room_act("me", "item.delete", Some(&r)) {
            Some(Act::Write(a, Some(_))) => match *a {
                Action::Hub { path, .. } => assert_eq!(path, "/spa/chat/me/4/drop"),
                _ => panic!("a hub write"),
            },
            _ => panic!("a confirmed write"),
        }
        assert!(room_act("me", "item.edit", None).is_none());
    }
}
