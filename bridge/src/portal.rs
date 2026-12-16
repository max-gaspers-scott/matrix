//! Phase 4: a Bens Chat chat for every new portal room, plus the initial copy
//! of its last few messages.
//!
//! - When a puppet is invited to a room (or, on startup, is in an unmapped
//!   room), the room's state decides: a mautrix portal (`m.bridge` state, not
//!   a space) gets a chat created by the bridge account, the owner added, and
//!   the mapping stored. Anything else (the bridge's management room, the
//!   personal space) is remembered in `ignored_rooms`. A mapped room whose
//!   owner's puppet has left and another user's puppet was invited (the same
//!   remote account linked again) moves to a new chat for the new owner.
//! - The initial copy runs `initial_copy_delay_secs` later (so mautrix's
//!   backfill has landed): the last `INITIAL_COPY` messages from before the
//!   chat existed, oldest first, as `(<Mon D>) <name>: <text>`, then any
//!   message that arrived in the meantime. Until it has run, the live path
//!   leaves the room alone; afterwards it skips anything older than the chat.
//!   Posted event ids are recorded, so nothing is posted twice. A message
//!   that was edited is posted with its latest text (edits in the same page
//!   of events).
//!
//! Everything is driven from the Path B worker (`incoming::run`), so it is
//! ordered with the live events and never runs concurrently with them.

use std::collections::HashMap;

use serde_json::{Value, json};

use crate::State;
use crate::config::network_label;
use crate::db::{Chat, now_ms};
use crate::edits::edit_of;
use crate::incoming::body_text;
use crate::names::sender_name;

/// Messages from before the chat existed that are copied into it.
pub const INITIAL_COPY: usize = 3;
/// How many recent `m.room.message` events the initial copy looks at.
const COPY_LOOKBACK: u32 = 50;
const COPY_RETRY_MS: i64 = 60_000;
const COPY_MAX_ATTEMPTS: i64 = 5;

pub struct PortalInfo {
    pub network: &'static str,
    pub name: Option<String>,
}

/// Decide from a room's full state whether it is a portal we bridge.
/// `Err` carries the reason it is ignored.
pub fn classify(state: &[Value], puppet: &str) -> Result<PortalInfo, &'static str> {
    let find = |ty: &str| state.iter().find(|e| e["type"] == ty);
    if find("m.room.create").is_some_and(|e| e["content"]["type"] == "m.space") {
        return Err("space");
    }
    let Some(bridge) = find("m.bridge").or_else(|| find("uk.half-shot.bridge")) else {
        // the mautrix management / status room is a plain DM with the bot
        return Err("not a portal (no m.bridge state; management room?)");
    };
    let c = &bridge["content"];
    let bot = c["bridgebot"].as_str().unwrap_or_default();
    // protocol id first, the bot's localpart as a fallback
    let protocol = c["protocol"]["id"].as_str().unwrap_or_default();
    let bot_local = bot
        .trim_start_matches('@')
        .split(':')
        .next()
        .unwrap_or_default();
    let Some(network) = [protocol, bot_local].iter().find_map(|h| {
        let h = h.to_ascii_lowercase();
        if h.contains("whatsapp") {
            Some("whatsapp")
        } else if h.contains("gmessages") {
            Some("gmessages")
        } else {
            None
        }
    }) else {
        return Err("unknown network");
    };

    let name = find("m.room.name")
        .and_then(|e| e["content"]["name"].as_str())
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            // unnamed DM: the other members' display names
            let names: Vec<&str> = state
                .iter()
                .filter(|e| e["type"] == "m.room.member")
                .filter(|e| matches!(e["content"]["membership"].as_str(), Some("join" | "invite")))
                .filter(|e| e["state_key"] != puppet && e["state_key"] != bot)
                .filter_map(|e| e["content"]["displayname"].as_str())
                .filter(|n| !n.trim().is_empty())
                .collect();
            (!names.is_empty()).then(|| names.join(", "))
        });
    Ok(PortalInfo { network, name })
}

/// `user`'s membership in a room, from its full state.
pub fn membership<'a>(state: &'a [Value], user: &str) -> Option<&'a str> {
    state
        .iter()
        .find(|e| e["type"] == "m.room.member" && e["state_key"] == user)
        .and_then(|e| e["content"]["membership"].as_str())
}

/// Create (once) the Bens Chat chat for a room `puppet` is in. Events in the
/// room older than `pivot_ms` count as history.
pub async fn auto_create(
    st: &State,
    room_id: &str,
    puppet: &str,
    pivot_ms: i64,
) -> Result<(), crate::Error> {
    if st.db.room_ignored(room_id).await? {
        return Ok(());
    }
    let existing = st.db.chat_by_room(room_id).await?;
    let Some(owner) = st.db.user_by_matrix(puppet).await? else {
        if existing.is_none() {
            tracing::warn!(
                room_id,
                puppet,
                "puppet has no Bens Chat user; not creating a chat"
            );
        }
        return Ok(());
    };
    if existing.as_ref().is_some_and(|c| c.owner == owner) {
        return Ok(());
    }
    let state = st.mx.room_state(room_id, puppet).await?;
    if let Some(old) = &existing {
        // mautrix reuses portal rooms when the same remote account logs in
        // again (relink, or a new Bens Chat user linking the same phone). If
        // the previous owner's puppet has left, the room is now the new
        // owner's: give them a fresh chat. If it is still joined, the room is
        // shared (group portal without split_portals) and stays with them.
        let old_puppet = st.mx.puppet_id(&old.owner);
        if membership(&state, &old_puppet) == Some("join") {
            tracing::warn!(
                room_id,
                owner = old.owner,
                new_user = owner,
                "portal room is shared with another user (split_portals off?); not bridging it for the new user"
            );
            return Ok(());
        }
    }
    let info = match classify(&state, puppet) {
        Ok(i) => i,
        Err(reason) => {
            tracing::info!(room_id, reason, "not bridging room");
            st.db.ignore_room(room_id, reason).await?;
            return Ok(());
        }
    };
    let title = format!(
        "{} ({})",
        info.name.as_deref().unwrap_or("Chat"),
        network_label(info.network)
    );
    let chat_id = st.bc.send(None, json!({"title": title})).await?;
    if let Some(old) = &existing {
        // the old chat stays in Bens Chat but gets nothing new from now on;
        // its message ids are dropped so the initial copy and edits only
        // look at the new chat
        st.db.delete_chat(old.chat_id).await?;
        tracing::info!(
            room_id,
            old_chat = %old.chat_id,
            old_owner = old.owner,
            new_owner = owner,
            "portal room changed owner; moving it to a new chat"
        );
        let note = format!(
            "This chat is no longer connected to {}: the account was linked again by {owner}.",
            network_label(info.network)
        );
        if let Err(e) = st.bc.send(Some(old.chat_id), json!({"text": note})).await {
            tracing::warn!(chat = %old.chat_id, "posting disconnect note: {e}");
        }
    }
    let chat = Chat {
        chat_id,
        room_id: room_id.to_owned(),
        network: info.network.to_owned(),
        owner: owner.clone(),
        created_at: pivot_ms,
        copy_pending: true,
    };
    let copy_at = now_ms() + st.cfg.initial_copy_delay_secs as i64 * 1000;
    st.db
        .insert_chat(&chat, owner == st.bc.user(), Some(copy_at))
        .await?;
    tracing::info!(room_id, chat = %chat_id, owner, title, "created Bens Chat chat for portal");
    if owner != st.bc.user() {
        add_owner(st, &chat).await;
    }
    Ok(())
}

/// Add the owner to the chat; on failure it's retried on the next startup.
async fn add_owner(st: &State, chat: &Chat) {
    match st.bc.add_participant(chat.chat_id, &chat.owner).await {
        Ok(()) => {
            if let Err(e) = st.db.set_owner_added(chat.chat_id).await {
                tracing::error!(chat = %chat.chat_id, "recording owner added: {e}");
            }
        }
        Err(e) => tracing::error!(
            chat = %chat.chat_id,
            owner = chat.owner,
            "adding owner to chat failed (retried on restart): {e}"
        ),
    }
}

/// On startup: finish interrupted setups and pick up portal rooms whose
/// invite we missed or failed to handle.
pub async fn startup(st: &State) {
    match st.db.chats_missing_owner().await {
        Ok(chats) => {
            for c in chats {
                add_owner(st, &c).await;
            }
        }
        Err(e) => tracing::error!("loading chats: {e}"),
    }
    let users = match st.db.users().await {
        Ok(u) => u,
        Err(e) => return tracing::error!("loading users: {e}"),
    };
    for (_, puppet) in users {
        let rooms = match st.mx.joined_rooms(&puppet).await {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(puppet, "listing rooms: {e}");
                continue;
            }
        };
        for room in rooms {
            if let Err(e) = auto_create(st, &room, &puppet, now_ms()).await {
                tracing::error!(room, "creating chat for portal: {e}");
            }
        }
    }
}

/// Which events the initial copy posts, oldest first, and whether each is
/// pre-existing history (gets the date prefix). `events` is newest first.
pub fn plan_copy(
    events: &[Value],
    created_at: i64,
    is_puppet: impl Fn(&str) -> bool,
) -> Vec<(&Value, bool)> {
    let mut history = Vec::new();
    let mut fresh = Vec::new();
    for ev in events {
        if ev["type"] != "m.room.message"
            || ev["event_id"].as_str().is_none()
            || ev["sender"].as_str().is_none_or(&is_puppet)
            || body_text(&ev["content"]).is_none()
        {
            continue;
        }
        if ev["origin_server_ts"].as_i64().unwrap_or(0) < created_at {
            if history.len() < INITIAL_COPY {
                history.push(ev);
            }
        } else {
            fresh.push(ev);
        }
    }
    history
        .into_iter()
        .rev()
        .map(|e| (e, true))
        .chain(fresh.into_iter().rev().map(|e| (e, false)))
        .collect()
}

/// The latest text of every edited message among `events` (newest first),
/// keyed by the edited event id. Edits by anyone but the original sender are
/// ignored by `initial_copy`, so the sender is kept too.
pub fn latest_edits(events: &[Value]) -> HashMap<&str, (&str, String)> {
    let mut out = HashMap::new();
    for ev in events {
        if ev["type"] != "m.room.message" {
            continue;
        }
        if let (Some(sender), Some((target, text))) =
            (ev["sender"].as_str(), edit_of(&ev["content"]))
        {
            // newest first: the first edit seen for a target is the latest
            out.entry(target).or_insert((sender, text));
        }
    }
    out
}

/// Post the initial copy for one chat; returns how many messages were posted.
async fn initial_copy(
    st: &State,
    chat: &Chat,
    names: &mut HashMap<String, String>,
) -> Result<usize, crate::Error> {
    let puppet = st.mx.puppet_id(&chat.owner);
    let events = st
        .mx
        .recent_messages(&chat.room_id, &puppet, COPY_LOOKBACK)
        .await?;
    let edits = latest_edits(&events);
    let mut posted = 0;
    for (ev, history) in plan_copy(&events, chat.created_at, |s| st.mx.is_puppet(s)) {
        let (Some(event_id), Some(sender), Some(text)) = (
            ev["event_id"].as_str(),
            ev["sender"].as_str(),
            body_text(&ev["content"]),
        ) else {
            continue;
        };
        // posted by an earlier, interrupted attempt
        if st.db.event_seen(event_id).await? {
            continue;
        }
        let text = match edits.get(event_id) {
            Some((editor, latest)) if *editor == sender => latest.clone(),
            _ => text,
        };
        let name = sender_name(st, sender, names).await;
        let prefix = if history {
            let date = short_date(ev["origin_server_ts"].as_i64().unwrap_or(0));
            format!("({date}) {name}: ")
        } else {
            format!("{name}: ")
        };
        let id = st
            .bc
            .send(
                Some(chat.chat_id),
                json!({"text": format!("{prefix}{text}")}),
            )
            .await?;
        st.db
            .record_incoming(id, chat.chat_id, event_id, sender, &prefix)
            .await?;
        posted += 1;
    }
    Ok(posted)
}

/// Run every initial copy that is due.
pub async fn run_due_copies(st: &State, names: &mut HashMap<String, String>) {
    let due = match st.db.due_copies(now_ms()).await {
        Ok(d) => d,
        Err(e) => return tracing::error!("loading due initial copies: {e}"),
    };
    for (chat, attempts) in due {
        let retry_at = match initial_copy(st, &chat, names).await {
            Ok(n) => {
                tracing::info!(chat = %chat.chat_id, messages = n, "initial copy done");
                None
            }
            Err(e) if attempts + 1 < COPY_MAX_ATTEMPTS => {
                tracing::warn!(chat = %chat.chat_id, "initial copy failed, retrying: {e}");
                Some(now_ms() + COPY_RETRY_MS)
            }
            Err(e) => {
                tracing::error!(chat = %chat.chat_id, "initial copy failed, giving up: {e}");
                None
            }
        };
        if let Err(e) = st.db.finish_copy(chat.chat_id, retry_at).await {
            tracing::error!(chat = %chat.chat_id, "recording initial copy: {e}");
        }
    }
}

/// `Nov 12` for a ms timestamp (UTC).
pub fn short_date(ms: i64) -> String {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    // days since 1970-01-01 → civil date (Howard Hinnant's algorithm)
    let z = ms.div_euclid(86_400_000) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    format!("{} {day}", MONTHS[(month - 1) as usize])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates() {
        assert_eq!(short_date(0), "Jan 1");
        // 2026-11-12T15:00:00Z
        assert_eq!(short_date(1_794_495_600_000), "Nov 12");
        // 2024-02-29T23:59:59Z
        assert_eq!(short_date(1_709_251_199_000), "Feb 29");
        assert_eq!(short_date(1_709_251_200_000), "Mar 1");
    }

    fn state(extra: Vec<Value>) -> Vec<Value> {
        let mut s = vec![
            json!({"type": "m.room.create", "state_key": "", "content": {}}),
            json!({"type": "m.room.member", "state_key": "@bc_bob:s",
                   "content": {"membership": "join", "displayname": "bob"}}),
            json!({"type": "m.room.member", "state_key": "@whatsappbot:s",
                   "content": {"membership": "join", "displayname": "WhatsApp bridge bot"}}),
            json!({"type": "m.room.member", "state_key": "@whatsapp_123:s",
                   "content": {"membership": "join", "displayname": "Mom"}}),
        ];
        s.extend(extra);
        s
    }

    fn bridge(protocol: &str) -> Value {
        json!({"type": "m.bridge", "state_key": "x", "content": {
            "bridgebot": "@whatsappbot:s", "protocol": {"id": protocol}}})
    }

    #[test]
    fn classifies_rooms() {
        // management room: no m.bridge
        assert!(classify(&state(vec![]), "@bc_bob:s").is_err());
        // space
        let mut s = state(vec![bridge("whatsapp")]);
        s[0] = json!({"type": "m.room.create", "content": {"type": "m.space"}});
        assert_eq!(classify(&s, "@bc_bob:s").err(), Some("space"));
        // named portal
        let p = classify(
            &state(vec![
                bridge("whatsapp"),
                json!({"type": "m.room.name", "state_key": "", "content": {"name": "Family"}}),
            ]),
            "@bc_bob:s",
        )
        .unwrap();
        assert_eq!((p.network, p.name.as_deref()), ("whatsapp", Some("Family")));
        // unnamed DM → other member's name
        let p = classify(&state(vec![bridge("whatsapp")]), "@bc_bob:s").unwrap();
        assert_eq!(p.name.as_deref(), Some("Mom"));
        let p = classify(&state(vec![bridge("gmessages")]), "@bc_bob:s").unwrap();
        assert_eq!(p.network, "gmessages");
    }

    fn msg(id: &str, sender: &str, ts: i64) -> Value {
        json!({"type": "m.room.message", "event_id": id, "sender": sender,
               "origin_server_ts": ts, "content": {"msgtype": "m.text", "body": id}})
    }

    fn edit(id: &str, sender: &str, target: &str, body: &str) -> Value {
        json!({"type": "m.room.message", "event_id": id, "sender": sender,
               "content": {"msgtype": "m.text", "body": format!("* {body}"),
                 "m.new_content": {"msgtype": "m.text", "body": body},
                 "m.relates_to": {"rel_type": "m.replace", "event_id": target}}})
    }

    #[test]
    fn memberships() {
        let st = state(vec![
            json!({"type": "m.room.member", "state_key": "@bc_old:s", "content": {"membership": "leave"}}),
        ]);
        assert_eq!(membership(&st, "@bc_old:s"), Some("leave"));
        assert_eq!(membership(&st, "@bc_new:s"), None);
    }

    #[test]
    fn latest_edit_wins() {
        // newest first
        let events = vec![
            edit("e3", "@ai:s", "$a", "To break into tech in 2026, start"),
            msg("other", "@mom:s", 900),
            edit("e2", "@ai:s", "$a", "To break into tech in 2026"),
            edit("e1", "@ai:s", "$a", "To break into"),
            edit("x", "@mom:s", "$b", "hi again"),
        ];
        let e = latest_edits(&events);
        assert_eq!(e.len(), 2);
        assert_eq!(
            e["$a"],
            ("@ai:s", "To break into tech in 2026, start".to_owned())
        );
        assert_eq!(e["$b"], ("@mom:s", "hi again".to_owned()));
    }

    #[test]
    fn copy_plan() {
        // newest first, as /messages?dir=b returns them
        let events = vec![
            msg("live2", "@mom:s", 1100),
            msg("mine", "@bc_bob:s", 1050),
            msg("live1", "@mom:s", 1000),
            msg("h5", "@mom:s", 500),
            json!({"type": "m.room.message", "event_id": "edit", "sender": "@mom:s",
                   "origin_server_ts": 450, "content": {"msgtype": "m.text", "body": "* x",
                   "m.relates_to": {"rel_type": "m.replace"}}}),
            msg("h4", "@mom:s", 400),
            msg("h3", "@mom:s", 300),
            msg("h2", "@mom:s", 200),
        ];
        let plan = plan_copy(&events, 1000, |s| s.starts_with("@bc_"));
        let got: Vec<(&str, bool)> = plan
            .iter()
            .map(|(e, h)| (e["event_id"].as_str().unwrap(), *h))
            .collect();
        assert_eq!(
            got,
            vec![
                ("h3", true),
                ("h4", true),
                ("h5", true),
                ("live1", false),
                ("live2", false)
            ]
        );
    }
}
