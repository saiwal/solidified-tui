//! Outbox flushing (SYNC-DESIGN A2, A3).

use std::collections::hash_map::RandomState;
use std::hash::BuildHasher;

use serde_json::{Value, json};
use solidified_api::{ApiError, AuthProvider, Client, Item, Order};
use solidified_render::plain_text;
use solidified_store::{Account, DRAFT_TYPES, OutboxKind, OutboxRow, OutboxState, Store, Verb};

use crate::{SyncError, item_row};

/// Wait before looking for a write whose response was lost, so a request still
/// being processed has time to land (SYNC-DESIGN A3).
pub const UNKNOWN_DELAY: i64 = 30;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct FlushReport {
    pub sent: usize,
    pub retrying: usize,
    pub unknown: usize,
    pub failed: usize,
    /// The hub rejected our credentials; the remaining rows were left for later.
    pub auth_failed: bool,
    /// A connect/approve went out: the connection list is stale.
    pub connections_changed: bool,
    /// A chat room was made, renamed or deleted (`hub_write` under `/spa/chat/`).
    pub chat_rooms_changed: bool,
    /// A chat message went out: the room has news.
    pub chat_sent: bool,
}

/// Sends every due outbox row of `acct`. `now` is unix seconds.
///
/// Rows are sent one at a time, oldest first; a reply that was waiting on a post
/// becomes due as soon as the post is sent, within the same call.
/// ponytail: one request in flight; SYNC-DESIGN allows 2 if flushing ever feels slow.
pub async fn flush_outbox<A: AuthProvider>(
    client: &Client<A>,
    store: &mut Store,
    acct: &Account,
    now: i64,
) -> Result<FlushReport, SyncError> {
    let mut report = FlushReport::default();
    loop {
        let mut progressed = false;
        for row in store.due(acct, now)? {
            if !store.claim(row.id)? {
                continue; // another flusher has it
            }
            match send(client, store, acct, &row).await {
                Ok(()) => {
                    report.sent += 1;
                    report.connections_changed |= matches!(row.kind, OutboxKind::Connect | OutboxKind::Approve)
                            // `tui/connections.rs`: block, role, remove…
                            || (matches!(row.kind, OutboxKind::HubWrite | OutboxKind::HubCreate)
                                && row.target.contains(" /spa/connections/"));
                    report.chat_sent |= row.kind == OutboxKind::Chat;
                    report.chat_rooms_changed |=
                        matches!(row.kind, OutboxKind::HubWrite | OutboxKind::HubCreate)
                            && row.target.contains(" /spa/chat/");
                    progressed = true;
                }
                Err(SyncError::Api(e)) => {
                    let auth = matches!(e, ApiError::Auth(_));
                    match on_error(store, &row, e, now)? {
                        OutboxState::Unknown => report.unknown += 1,
                        OutboxState::Failed => report.failed += 1,
                        _ => report.retrying += 1,
                    }
                    if auth {
                        report.auth_failed = true;
                        return Ok(report);
                    }
                }
                Err(e) => return Err(e),
            }
        }
        if !progressed {
            return Ok(report);
        }
    }
}

async fn send<A: AuthProvider>(
    client: &Client<A>,
    store: &mut Store,
    acct: &Account,
    row: &OutboxRow,
) -> Result<(), SyncError> {
    let key = &row.idempotency_key;
    match row.kind {
        OutboxKind::Post => {
            let server = match row.state {
                OutboxState::Unknown => find_post(client, acct, row).await?,
                _ => None,
            };
            let server = match server {
                Some(s) => s,
                // Target: "" a plain post, `{…}` a post with options
                // (audience, poll, …), `[…]` a DM's recipients.
                None if !row.target.starts_with('[') => {
                    let mut opts: Value = match row.target.as_str() {
                        "" => json!({}),
                        t => serde_json::from_str(t)
                            .map_err(|e| ApiError::Invalid(format!("post options: {e}")))?,
                    };
                    let body = upload_files(client, store, acct, row, &mut opts).await?;
                    let body = attach_files(client, store, acct, row, &body).await?;
                    client.create_post(&row.title, &body, &opts, key).await?
                }
                None => {
                    let (to, extra) = dm_target(&row.target);
                    if to.is_empty() {
                        return Err(ApiError::Invalid("a DM without recipients".into()).into());
                    }
                    let body = attach_files(client, store, acct, row, &row.body).await?;
                    match client
                        .create_dm(&to, &row.title, &body, extra.as_ref(), key)
                        .await
                    {
                        // A Bcc copy has the visible copy's text, which core's
                        // "suppress duplicates" refuses for 2 minutes
                        // (`Handlers/Item.php`): send it once that's over.
                        Err(ApiError::Rejected {
                            status: 400,
                            message,
                        }) if message.contains("duplicate")
                            && extra.as_ref().is_some_and(|e| e["bcc"] == true) =>
                        {
                            // Core compares `created` with now, so a scheduled
                            // copy counts as just posted until its time:
                            // waiting can't help (SERVER-GAPS G14).
                            let scheduled =
                                extra.as_ref().is_some_and(|e| e["created"].is_string());
                            return Err(if scheduled || row.attempts >= 3 {
                                ApiError::Invalid(
                                    "the hub refused this Bcc copy as a duplicate of the visible one \
                                     (Settings → Features: \"Suppress duplicates\"; a scheduled copy \
                                     can't wait it out). Retry after turning that off, or discard it."
                                        .into(),
                                )
                            } else {
                                ApiError::RateLimited {
                                    retry_after: Some(DUPLICATE_WINDOW),
                                }
                            }
                            .into());
                        }
                        r => r?,
                    }
                }
            };
            store.finish_post(acct, row.id, &item_row(&server))?;
            remove_files(&row.target);
            remove_files(&row.files);
        }
        OutboxKind::Comment => {
            let found = match row.state {
                OutboxState::Unknown => client
                    .comments(&row.target)
                    .await?
                    .into_iter()
                    .find(|c| is_ours(c, acct, row)),
                _ => None,
            };
            let (uuid, mid) = match found {
                Some(c) => (c.uuid, c.mid),
                None => {
                    let body = attach_files(client, store, acct, row, &row.body).await?;
                    let c = client.comment(&row.target, &body, key).await?;
                    (c.uuid, c.mid)
                }
            };
            store.finish_comment(acct, row.id, &uuid, &mid)?;
            remove_files(&row.files);
        }
        OutboxKind::React => {
            // The endpoint toggles, so read first and only send on a difference.
            let want = row.desired.unwrap_or(true);
            let item = read_item(client, acct, &row.target).await?;
            if item.viewer_liked == want {
                store.finish_react(acct, row.id, want, item.like_count)?;
            } else {
                let r = client.toggle_like(&row.target, key).await?;
                if r.liked() != want {
                    // Changed elsewhere between our read and toggle; re-read next time.
                    return Err(ApiError::Server {
                        status: 409,
                        message: "like state changed concurrently".into(),
                    }
                    .into());
                }
                store.finish_react(acct, row.id, r.liked(), r.like_count)?;
            }
        }
        OutboxKind::Dislike | OutboxKind::Repeat => {
            // Same toggle as a like; the state is in the item's JSON.
            let verb = row.kind.verb().expect("reaction kind");
            let want = row.desired.unwrap_or(true);
            let item = read_item(client, acct, &row.target).await?;
            let count = |v: &serde_json::Value| v[verb.count()].as_u64().unwrap_or(0) as u32;
            if item.raw[verb.flag()].as_bool().unwrap_or(false) == want {
                store.finish_reaction(acct, row.id, verb, want, count(&item.raw))?;
            } else {
                let r = client
                    .toggle_reaction(&row.target, verb.as_str(), key)
                    .await?;
                if r.liked() != want {
                    return Err(ApiError::Server {
                        status: 409,
                        message: format!("{} state changed concurrently", verb.as_str()),
                    }
                    .into());
                }
                let n = match verb {
                    Verb::Dislike => r.dislike_count,
                    Verb::Repeat => r.announce_count,
                };
                store.finish_reaction(acct, row.id, verb, want, n)?;
            }
        }
        OutboxKind::Star => {
            client
                .set_star(&row.target, row.desired.unwrap_or(true), key)
                .await?;
            store.finish_simple(row.id)?;
        }
        OutboxKind::NotifySeen => {
            let id: i64 = row
                .target
                .parse()
                .map_err(|_| ApiError::Invalid(format!("bad notification id {:?}", row.target)))?;
            match client.mark_notification_seen(id).await {
                // Already gone on the hub: nothing left to mark.
                Ok(()) | Err(ApiError::Rejected { status: 404, .. }) => {}
                Err(e) => return Err(e.into()),
            }
            store.finish_simple(row.id)?;
        }
        OutboxKind::NotifyAllSeen => {
            client.mark_all_notifications_seen().await?;
            store.finish_simple(row.id)?;
        }
        OutboxKind::Connect => {
            client.connect(&row.target).await?;
            store.finish_simple(row.id)?;
        }
        OutboxKind::Approve => {
            let id: i64 = row
                .target
                .parse()
                .map_err(|_| ApiError::Invalid(format!("bad connection id {:?}", row.target)))?;
            client.approve_connection(id).await?;
            store.finish_simple(row.id)?;
        }
        OutboxKind::Chat => {
            let room: i64 = row
                .target
                .parse()
                .map_err(|_| ApiError::Invalid(format!("bad chat room {:?}", row.target)))?;
            let landed = match row.state {
                OutboxState::Unknown => {
                    let page = client
                        .chat_messages(&acct.channel, room, Some(&row.lookup_since), None)
                        .await?;
                    page.messages.iter().any(|m| {
                        m.author_hash == page.viewer_hash
                            && fingerprint(&m.body) == fingerprint(&row.body)
                    })
                }
                _ => false,
            };
            if !landed {
                client
                    .chat_send(&acct.channel, room, &row.body, key)
                    .await?;
            }
            store.finish_simple(row.id)?;
        }
        OutboxKind::EventCreate => {
            let ev: serde_json::Value = serde_json::from_str(&row.body).unwrap_or_default();
            let landed = match row.state {
                OutboxState::Unknown => event_exists(client, acct, &ev).await?,
                _ => false,
            };
            if !landed {
                client.event_create(&ev).await?;
            }
            calendar_sent(store, acct, row.id)?;
        }
        OutboxKind::EventEdit => {
            client
                .event_edit(
                    parse_id(&row.target)?,
                    &serde_json::from_str(&row.body).unwrap_or_default(),
                )
                .await?;
            calendar_sent(store, acct, row.id)?;
        }
        OutboxKind::EventDelete => {
            client.event_delete(parse_id(&row.target)?).await?;
            calendar_sent(store, acct, row.id)?;
        }
        OutboxKind::TaskCreate => {
            let task: serde_json::Value = serde_json::from_str(&row.body).unwrap_or_default();
            let landed = match row.state {
                OutboxState::Unknown => client
                    .tasks(false)
                    .await?
                    .as_array()
                    .is_some_and(|l| l.iter().any(|t| t["summary"] == task["summary"])),
                _ => false,
            };
            if !landed {
                client.task_create(&task).await?;
            }
            calendar_sent(store, acct, row.id)?;
        }
        OutboxKind::TaskDone => {
            // The endpoint toggles, so read first and only send on a difference.
            let want = row.desired.unwrap_or(true);
            let r: serde_json::Value = serde_json::from_str(&row.target).unwrap_or_default();
            let all = client.tasks(true).await?;
            let current = all.as_array().and_then(|l| {
                l.iter().find(|t| {
                    t["source"] == r["source"]
                        && (if r["source"] == "channel" {
                            t["id"] == r["id"]
                        } else {
                            t["uri"] == r["uri"] && t["calendarId"] == r["calendarId"]
                        })
                })
            });
            match current {
                // Gone (deleted elsewhere): nothing left to mark.
                None => {}
                Some(t) if t["done"].as_bool() == Some(want) => {}
                Some(_) => {
                    let now_done = client.task_toggle(&r).await?;
                    if now_done != want {
                        return Err(ApiError::Server {
                            status: 409,
                            message: "task state changed concurrently".into(),
                        }
                        .into());
                    }
                }
            }
            calendar_sent(store, acct, row.id)?;
        }
        OutboxKind::NoteCreate => {
            // After a lost response, look for a note with the same text.
            let landed = match row.state {
                OutboxState::Unknown => client
                    .get_data("/spa/notes?limit=50")
                    .await?
                    .as_array()
                    .is_some_and(|l| {
                        l.iter().any(|n| {
                            fingerprint(n["body"].as_str().unwrap_or("")) == fingerprint(&row.body)
                        })
                    }),
                _ => false,
            };
            if !landed {
                // The title column carries `#<categories>` (notebooks).
                let cat = row.title.strip_prefix('#').unwrap_or("");
                client.note_create(&row.body, cat).await?;
            }
            notes_sent(store, acct, row.id)?;
        }
        OutboxKind::NoteEdit => {
            let cat = row.title.strip_prefix('#');
            client
                .item_edit(&row.target, &row.body, "", "", cat)
                .await?;
            notes_sent(store, acct, row.id)?;
        }
        OutboxKind::NoteDelete => {
            client.item_delete(&row.target).await?;
            notes_sent(store, acct, row.id)?;
        }
        OutboxKind::CollCreate => {
            let mut page: serde_json::Value = serde_json::from_str(&row.body)
                .map_err(|e| ApiError::Invalid(format!("queued page: {e}")))?;
            let text = fingerprint(page["body"].as_str().unwrap_or(""));
            // After a lost response, look for one with the same title and text.
            let landed = match row.state {
                OutboxState::Unknown => client
                    .get_data(&format!("/spa/{}/{}", row.target, acct.channel))
                    .await?
                    .as_array()
                    .is_some_and(|l| {
                        l.iter().any(|p| {
                            p["title"] == page["title"]
                                && if row.target == "webpages" {
                                    // The list has no text; the address tells them apart.
                                    page["pagetitle"]
                                        .as_str()
                                        .is_some_and(|s| !s.is_empty() && p["pagelink"] == s)
                                } else {
                                    let theirs = fingerprint(p["body"].as_str().unwrap_or(""));
                                    theirs == text
                                        || (!row.files.is_empty() && theirs.starts_with(&text))
                                }
                        })
                    }),
                _ => false,
            };
            if !landed {
                let body = page["body"].as_str().unwrap_or("").to_owned();
                page["body"] = attach_files(client, store, acct, row, &body).await?.into();
                client
                    .collection_create(&row.target, &acct.channel, &page)
                    .await?;
            }
            collection_sent(store, acct, row.id, &row.target)?;
            remove_files(&row.files);
        }
        OutboxKind::CollEdit => {
            let p: serde_json::Value = serde_json::from_str(&row.body).unwrap_or_default();
            let s = |k: &str| p[k].as_str().unwrap_or("").to_owned();
            client
                .item_edit(
                    &row.target,
                    &s("body"),
                    &s("title"),
                    &s("summary"),
                    p["category"].as_str(),
                )
                .await?;
            collection_sent(store, acct, row.id, &s("plural"))?;
        }
        OutboxKind::CollDelete => {
            client.item_delete(&row.target).await?;
            collection_sent(store, acct, row.id, &row.body)?;
        }
        OutboxKind::WikiSave | OutboxKind::WikiDelete => {
            let (wiki, page) = row
                .target
                .split_once('/')
                .ok_or_else(|| ApiError::Invalid(format!("bad wiki page {:?}", row.target)))?;
            if row.kind == OutboxKind::WikiSave {
                client
                    .wiki_save(&acct.channel, wiki, page, &row.body, &row.title)
                    .await?;
            } else {
                client.wiki_delete(&acct.channel, wiki, page).await?;
            }
            wiki_sent(store, acct, row.id)?;
        }
        OutboxKind::WikiCreate => {
            // After a lost response, look for a wiki with that name.
            let landed = match row.state {
                OutboxState::Unknown => client
                    .get_data(&format!("/spa/wiki/{}", acct.channel))
                    .await?["wikis"]
                    .as_array()
                    .is_some_and(|l| l.iter().any(|w| w["name"] == row.body.as_str())),
                _ => false,
            };
            if !landed {
                client.wiki_create(&acct.channel, &row.body).await?;
            }
            wiki_sent(store, acct, row.id)?;
        }
        OutboxKind::PhotoEdit => {
            let (id, field) = row
                .target
                .split_once('/')
                .ok_or_else(|| ApiError::Invalid(format!("bad photo edit {:?}", row.target)))?;
            client
                .photo_set(&acct.channel, id, field, &row.body)
                .await?;
            photos_sent(store, acct, row.id)?;
        }
        OutboxKind::PhotoDelete => {
            client.photo_delete(&acct.channel, &row.target).await?;
            photos_sent(store, acct, row.id)?;
        }
        OutboxKind::BookmarkAdd | OutboxKind::BookmarkEdit | OutboxKind::BookmarkDelete => {
            let body: serde_json::Value = serde_json::from_str(&row.body).unwrap_or_default();
            match row.kind {
                OutboxKind::BookmarkAdd => client.bookmark_add(&body).await?,
                OutboxKind::BookmarkEdit => client.bookmark_edit(&row.target, &body).await?,
                _ => client.bookmark_delete(&row.target).await?,
            }
            store.finish_simple(row.id)?;
            store.forget_docs(acct, "w:bookmarks")?;
        }
        // Queued under the Matrix pseudo account, which no hub flush visits:
        // the daemon's Matrix task sends these (solidified-tui `matrix.rs`).
        OutboxKind::MxSend => {
            store.set_failed(row.id, "a Matrix message in a hub's outbox")?;
        }
        OutboxKind::NpAudience => {
            client.set_np_audience(&row.body).await?;
            store.finish_simple(row.id)?;
            store.put_doc(
                acct,
                "w:jf_np",
                &serde_json::json!({ "audience": row.body }).to_string(),
            )?;
        }
        OutboxKind::Setting => {
            let section = row.target.split('/').next().unwrap_or_default();
            let body = serde_json::from_str(&row.body).unwrap_or_default();
            client.post_settings(section, &body).await?;
            store.finish_simple(row.id)?;
            store.forget_docs(acct, &format!("w:set_{section}"))?;
        }
        OutboxKind::ManageDefault => {
            client.manage_set_default(parse_id(&row.body)?).await?;
            store.finish_simple(row.id)?;
            store.forget_docs(acct, "w:manage")?;
        }
        OutboxKind::HubWrite | OutboxKind::HubCreate => {
            // A create whose answer was lost may have landed: never resend it
            // blindly; the user checks and retries or discards it.
            if row.kind == OutboxKind::HubCreate && row.state == OutboxState::Unknown {
                return Err(ApiError::Invalid(
                    "no answer when it was sent: check on the hub, then retry or discard".into(),
                )
                .into());
            }
            let (method, path) = row.target.split_once(' ').unwrap_or(("POST", &row.target));
            let body = serde_json::from_str(&row.body).unwrap_or_else(|_| json!({}));
            client.hub_write(method, path, &body).await?;
            store.finish_simple(row.id)?;
            let forget = row.title.split_once('\n').map_or("", |x| x.1);
            for name in forget.split(',').filter(|n| !n.is_empty()) {
                store.forget_docs(acct, &format!("w:{name}"))?;
            }
        }
        OutboxKind::Moderate => {
            client
                .moderate(parse_id(&row.target)?, row.body == "approve")
                .await?;
            store.finish_simple(row.id)?;
            store.forget_docs(acct, "w:moderate")?;
        }
        OutboxKind::SavedSearchAdd | OutboxKind::SavedSearchDelete => {
            if row.kind == OutboxKind::SavedSearchAdd {
                let params = serde_json::from_str(&row.body).unwrap_or_default();
                client.saved_search_add(&row.target, &params).await?;
            } else {
                client.saved_search_delete(parse_id(&row.target)?).await?;
            }
            store.finish_simple(row.id)?;
            // The list the widget shows, right away (not at the next nav pull).
            let saved = client.saved_searches().await?;
            store.put_doc(acct, "saved_searches", &saved.to_string())?;
        }
        OutboxKind::DraftSave => draft_save(client, store, acct, row).await?,
        OutboxKind::DraftDelete => {
            match client.draft_delete(&row.target).await {
                // Refused (not just gone): retrying won't help, and a stuck
                // row would hold back the posts queued after it.
                Ok(()) | Err(ApiError::Rejected { .. }) => {}
                Err(e) => return Err(e.into()),
            }
            store.finish_simple(row.id)?;
        }
        OutboxKind::WidgetSlot => {
            // Applied to the hub's current layout, so edits made on the web
            // to other slots meanwhile survive.
            let spa = client.spa_prefs().await?;
            let current = spa["widget_layout"].as_str().unwrap_or_default();
            let entries = serde_json::from_str(&row.body).unwrap_or_default();
            let next = crate::set_slot(current, &row.target, &entries);
            let body = serde_json::from_str(&next).unwrap_or_default();
            client.save_widget_layout(&body).await?;
            store.finish_simple(row.id)?;
        }
    }
    Ok(())
}

/// Pushes a draft row as it is now: updates its hub copy, or creates one
/// (again, when the hub dropped it). A refusal keeps it local only.
async fn draft_save<A: AuthProvider>(
    client: &Client<A>,
    store: &mut Store,
    acct: &Account,
    row: &OutboxRow,
) -> Result<(), SyncError> {
    let Some(d) = store.draft_push(acct, &row.target)? else {
        store.finish_simple(row.id)?;
        return Ok(());
    };
    // A DM's recipients in the web's shape; any other extra (a post's
    // audience, poll, … in `PostComposer`'s draft shape) as stored.
    let extra = match dm_extra(store, acct, &row.target, &d.extra)? {
        None => serde_json::from_str::<Value>(&d.extra)
            .ok()
            .filter(Value::is_object),
        x => x,
    };
    let mut mid = (!d.mid.is_empty()).then(|| d.mid.clone());
    if mid.is_none() && row.state == OutboxState::Unknown {
        // After a lost response our create may have landed: adopt it.
        mid = client
            .drafts(DRAFT_TYPES)
            .await?
            .into_iter()
            .find(|s| s.scope == d.scope && fingerprint(&s.body) == fingerprint(&d.body))
            .map(|s| s.server_mid);
    }
    let (scope, title, body, x) = (&d.scope, &d.title, &d.body, extra.as_ref());
    let r = match mid.as_deref() {
        Some(m) => match client.draft_save(Some(m), scope, title, body, x).await {
            // Deleted on the web meanwhile: the text lives on as a new draft.
            Err(ApiError::Rejected { status: 404, .. }) => {
                client.draft_save(None, scope, title, body, x).await
            }
            r => r,
        },
        None => client.draft_save(None, scope, title, body, x).await,
    };
    match r {
        Ok(mid) => {
            store.draft_pushed(acct, row.id, &row.target, &mid, &d.body)?;
        }
        Err(ApiError::Rejected { .. }) => store.finish_simple(row.id)?,
        Err(e) => return Err(e.into()),
    }
    Ok(())
}

/// A DM draft's recipients in the web's shape (`extra.to`, whole ACL entries
/// so the web shows names), its other extras kept. `None`: not a DM slot.
fn dm_extra(
    store: &Store,
    acct: &Account,
    target: &str,
    stored: &str,
) -> Result<Option<Value>, SyncError> {
    let Some(xids) = target.strip_prefix("dm:") else {
        return Ok(None);
    };
    let xids: Vec<String> = serde_json::from_str(xids).unwrap_or_default();
    let mut extra: Value = serde_json::from_str(stored).unwrap_or(json!({}));
    if !extra.is_object() {
        extra = json!({});
    }
    let known: Vec<Value> = store
        .doc(acct, "w:dm_recipients")?
        .and_then(|(v, _)| serde_json::from_str(&v).ok())
        .unwrap_or_default();
    let old = extra["to"].as_array().cloned().unwrap_or_default();
    let to: Vec<Value> = xids
        .iter()
        .map(|x| {
            old.iter()
                .chain(&known)
                .find(|e| e["xid"] == x.as_str())
                .cloned()
                .map(|mut e| {
                    if e["type"].is_null() {
                        e["type"] = json!("c");
                    }
                    e
                })
                .unwrap_or_else(
                    || json!({"type": "c", "xid": x, "id": x, "name": x, "nick": "", "link": ""}),
                )
        })
        .collect();
    extra["to"] = Value::Array(to);
    Ok(Some(extra))
}

fn parse_id(s: &str) -> Result<i64, ApiError> {
    s.parse()
        .map_err(|_| ApiError::Invalid(format!("bad id {s:?}")))
}

/// A calendar or task write went out: the cached months, upcoming events and
/// tasks are stale, so the TUI fetches them again.
fn calendar_sent(store: &mut Store, acct: &Account, id: i64) -> Result<(), SyncError> {
    store.finish_simple(id)?;
    for prefix in ["w:cal:", "w:events", "w:tasks"] {
        store.forget_docs(acct, prefix)?;
    }
    Ok(())
}

/// A notepad write went out: the cached notes and their widgets are stale.
fn notes_sent(store: &mut Store, acct: &Account, id: i64) -> Result<(), SyncError> {
    store.finish_simple(id)?;
    store.forget_docs(acct, "w:note")?;
    Ok(())
}

/// An article or card write went out: that page's cached list and widgets
/// (`w:articles`, `w:article_tags`…) are stale.
fn collection_sent(
    store: &mut Store,
    acct: &Account,
    id: i64,
    plural: &str,
) -> Result<(), SyncError> {
    store.finish_simple(id)?;
    match plural {
        "articles" => store.forget_docs(acct, "w:article")?,
        "cards" => store.forget_docs(acct, "w:card")?,
        "webpages" => store.forget_docs(acct, "w:webpage")?,
        _ => {
            store.forget_docs(acct, "w:article")?;
            store.forget_docs(acct, "w:card")?;
            store.forget_docs(acct, "w:webpage")?;
        }
    }
    Ok(())
}

/// A photo write went out: the cached albums and album lists are stale.
fn photos_sent(store: &mut Store, acct: &Account, id: i64) -> Result<(), SyncError> {
    store.finish_simple(id)?;
    store.forget_docs(acct, "w:photos")?;
    store.forget_docs(acct, "w:album:")?;
    Ok(())
}

/// A wiki write went out: the cached wiki list, page lists and pages
/// (`w:wikis`, `w:wiki:…`, `w:wikipage:…`) are stale.
fn wiki_sent(store: &mut Store, acct: &Account, id: i64) -> Result<(), SyncError> {
    store.finish_simple(id)?;
    store.forget_docs(acct, "w:wiki")?;
    Ok(())
}

/// Whether an event with this title already starts on the same day (a lost
/// create that did land).
async fn event_exists<A: AuthProvider>(
    client: &Client<A>,
    acct: &Account,
    ev: &serde_json::Value,
) -> Result<bool, SyncError> {
    let day: String = ev["start"]
        .as_str()
        .unwrap_or("")
        .chars()
        .take(10)
        .collect();
    let path = format!(
        "/spa/cal/{}?start={day}T00:00:00&end={day}T23:59:59",
        acct.channel
    );
    let list = client.get_data(&path).await?;
    Ok(list
        .as_array()
        .is_some_and(|l| l.iter().any(|e| e["title"] == ev["title"])))
}

/// Our own recent post with the same text, if the lost request did land.
async fn find_post<A: AuthProvider>(
    client: &Client<A>,
    acct: &Account,
    row: &OutboxRow,
) -> Result<Option<Item>, SyncError> {
    // The plain stream fences DMs out; they have their own.
    let page = if !row.target.starts_with('[') {
        client.network(0, Order::Created).await?
    } else {
        client.direct(0, Order::Created).await?
    };
    Ok(page.items.into_iter().find(|i| is_ours(i, acct, row)))
}

fn is_ours(item: &Item, acct: &Account, row: &OutboxRow) -> bool {
    let host = acct.hub.split("://").nth(1).unwrap_or(&acct.hub);
    let (theirs, ours) = (fingerprint(&item.body), fingerprint(&row.body));
    item.author.address == format!("{}@{host}", acct.channel)
        && item.created.as_str() >= row.lookup_since.as_str()
        && item.title.trim() == row.title.trim()
        // Attached photos add their file names after the text.
        && (theirs == ours
            || ((has_files(&row.target) || !row.files.is_empty()) && theirs.starts_with(&ours)))
}

fn has_files(target: &str) -> bool {
    target.starts_with('{') && target.contains("\"files\"")
}

/// Uploads a post's attachments (target `{"files": [{"path"}, …]}`, copies
/// the TUI made in the data dir) that aren't up yet, recording each one's
/// BBCode in the row as it lands, and returns the body with them appended.
/// `files` is taken out of `opts`.
async fn upload_files<A: AuthProvider>(
    client: &Client<A>,
    store: &Store,
    acct: &Account,
    row: &OutboxRow,
    opts: &mut Value,
) -> Result<String, SyncError> {
    let Some(mut files) = opts.as_object_mut().and_then(|o| o.remove("files")) else {
        return Ok(row.body.clone());
    };
    let n = files.as_array().map_or(0, Vec::len);
    let mut tags = Vec::new();
    for i in 0..n {
        let f = &mut files[i];
        if f["bb"].as_str().is_none() {
            let bb = upload_one(client, acct, f).await?;
            f["bb"] = bb.into();
            let mut t = opts.clone();
            t["files"] = files.clone();
            store.set_target(row.id, &t.to_string())?;
        }
        tags.push(files[i]["bb"].as_str().unwrap_or("").to_owned());
    }
    Ok([row.body.as_str()]
        .into_iter()
        .chain(tags.iter().map(String::as_str))
        .collect::<Vec<_>>()
        .join("\n"))
}

/// Seconds core's duplicate suppression refuses the same text (2 minutes),
/// plus a margin.
const DUPLICATE_WINDOW: u64 = 150;

/// A queued DM's target split: the recipients (xchan hashes) and the
/// options object that may follow them (`{"created", "delayed"}` for a
/// scheduled one).
fn dm_target(target: &str) -> (Vec<String>, Option<Value>) {
    let v: Vec<Value> = serde_json::from_str(target).unwrap_or_default();
    let to = v
        .iter()
        .filter_map(|x| x.as_str().map(str::to_owned))
        .collect();
    (to, v.into_iter().find(Value::is_object))
}

/// Uploads a row's files (`OutboxRow::files`) that aren't up yet,
/// recording each one's BBCode in the row as it lands (a retry skips it),
/// and returns `body` with their BBCode appended, as the web's composers do.
async fn attach_files<A: AuthProvider>(
    client: &Client<A>,
    store: &Store,
    acct: &Account,
    row: &OutboxRow,
    body: &str,
) -> Result<String, SyncError> {
    if row.files.is_empty() {
        return Ok(body.to_owned());
    }
    let mut files: Value = serde_json::from_str(&row.files)
        .map_err(|e| ApiError::Invalid(format!("queued files: {e}")))?;
    let n = files.as_array().map_or(0, Vec::len);
    let mut tags = Vec::new();
    for i in 0..n {
        if files[i]["bb"].as_str().is_none() {
            let bb = upload_one(client, acct, &files[i]).await?;
            files[i]["bb"] = bb.into();
            store.set_files(row.id, &files.to_string())?;
        }
        tags.push(files[i]["bb"].as_str().unwrap_or("").to_owned());
    }
    Ok(std::iter::once(body)
        .chain(tags.iter().map(String::as_str))
        .collect::<Vec<_>>()
        .join("\n"))
}

/// Uploads one staged file (`{path}`) through core's `/wall_attach`.
async fn upload_one<A: AuthProvider>(
    client: &Client<A>,
    acct: &Account,
    f: &Value,
) -> Result<String, SyncError> {
    let path = std::path::PathBuf::from(f["path"].as_str().unwrap_or(""));
    let gone = |e: std::io::Error| ApiError::Invalid(format!("{}: {e}", path.display()));
    let file = tokio::fs::File::open(&path).await.map_err(gone)?;
    let len = file.metadata().await.map_err(gone)?.len();
    let name = path
        .file_name()
        .map_or("file".into(), |s| s.to_string_lossy().into_owned());
    Ok(client.wall_attach(&acct.channel, &name, file, len).await?)
}

/// Deletes a sent item's staged file copies and their folder: `files` is a
/// post target `{"files": […]}` (rows queued before migration 11) or a
/// row's `files` list.
fn remove_files(files: &str) {
    let v: Value = serde_json::from_str(files).unwrap_or_default();
    let list = if v.is_array() { &v } else { &v["files"] };
    for f in list.as_array().into_iter().flatten() {
        let Some(p) = f["path"].as_str().map(std::path::Path::new) else {
            continue; // a DM's recipients, not files
        };
        let _ = std::fs::remove_file(p);
        if let Some(d) = p.parent() {
            let _ = std::fs::remove_dir(d); // only once empty
        }
    }
}

/// Text as the user sees it, so the hub's save-time rewriting (linkified tags and
/// URLs, markdown → BBCode) doesn't break the match.
fn fingerprint(body: &str) -> String {
    plain_text(body)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(200)
        .collect()
}

/// Records a failed attempt and returns the state the row ended in.
fn on_error(
    store: &mut Store,
    row: &OutboxRow,
    e: ApiError,
    now: i64,
) -> Result<OutboxState, SyncError> {
    let msg = e.to_string();
    let may_have_landed = !row.kind.is_idempotent();
    let state = match &e {
        ApiError::Connect(_) | ApiError::Csrf => OutboxState::RetryWait,
        // Possibly processed: never resend a post or comment blindly.
        ApiError::Network(_) | ApiError::Server { .. } | ApiError::Decode(_) if may_have_landed => {
            OutboxState::Unknown
        }
        ApiError::Network(_) | ApiError::Server { .. } | ApiError::Decode(_) => {
            OutboxState::RetryWait
        }
        ApiError::Auth(_) | ApiError::RateLimited { .. } => OutboxState::RetryWait,
        ApiError::Rejected { status: 408, .. } => OutboxState::RetryWait,
        ApiError::Rejected { .. } | ApiError::Invalid(_) => OutboxState::Failed,
    };
    match state {
        OutboxState::Unknown => store.set_unknown(row.id, now + UNKNOWN_DELAY, &msg)?,
        OutboxState::Failed => store.set_failed(row.id, &msg)?,
        _ => {
            let wait = match e {
                ApiError::RateLimited {
                    retry_after: Some(s),
                } => s as i64,
                ApiError::Auth(_) => 300,
                _ => backoff(row.attempts),
            };
            store.set_retry(row.id, now + wait, &msg)?;
        }
    }
    Ok(state)
}

/// Full-jitter exponential backoff: random in [1, min(900, 2·2^(attempts-1))] seconds.
fn backoff(attempts: u32) -> i64 {
    let cap = 2i64
        .saturating_mul(1 << attempts.saturating_sub(1).min(20))
        .min(900);
    let r = RandomState::new().hash_one(attempts) as i64;
    1 + r.rem_euclid(cap)
}

/// An item for its reaction state: posts and comments from the item route,
/// articles and cards from theirs (SERVER-GAPS G13).
async fn read_item<A: AuthProvider>(
    client: &Client<A>,
    acct: &Account,
    uuid: &str,
) -> Result<Item, SyncError> {
    match client.item(uuid).await {
        Ok(it) => Ok(it),
        Err(ApiError::Rejected { .. }) => {
            match client
                .collection_thread("articles", &acct.channel, uuid)
                .await
            {
                Ok((it, _)) => Ok(it),
                Err(ApiError::Rejected { .. }) => Ok(client
                    .collection_thread("cards", &acct.channel, uuid)
                    .await?
                    .0),
                Err(e) => Err(e.into()),
            }
        }
        Err(e) => Err(e.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_grows_and_is_capped() {
        for a in 0..40 {
            let b = backoff(a);
            let cap = 2i64
                .saturating_mul(1 << a.saturating_sub(1).min(20))
                .min(900);
            assert!((1..=cap).contains(&b), "attempt {a}: {b}");
        }
    }

    #[test]
    fn fingerprint_ignores_hub_rewriting() {
        assert_eq!(
            fingerprint("see #tag and https://x.org"),
            fingerprint(
                "see #[zrl=https://hub/search?tag=tag]tag[/zrl] and [url=https://x.org]https://x.org[/url]"
            )
        );
        assert_ne!(fingerprint("a"), fingerprint("b"));
    }
}
