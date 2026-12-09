//! Path B: (WhatsApp / Google Messages →) Matrix → Bens Chat.
//!
//! The homeserver pushes transactions to the axum endpoint; the handler only
//! dedupes the transaction id and queues the events, then returns 200. A
//! single worker processes the queue in order.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Json;
use axum::Router;
use axum::extract::{Path, Query, State as AxState};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post, put};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};

use crate::State;
use crate::db::now_ms;
use crate::edits::{self, Pending};
use crate::portal;

#[derive(Clone)]
struct Http {
    st: Arc<State>,
    tx: UnboundedSender<Value>,
}

pub fn router(st: Arc<State>, tx: UnboundedSender<Value>) -> Router {
    Router::new()
        .route("/_matrix/app/v1/transactions/{txn}", put(transaction))
        .route("/transactions/{txn}", put(transaction)) // legacy path
        .route("/_matrix/app/v1/users/{user_id}", get(query_user))
        .route("/_matrix/app/v1/rooms/{alias}", get(query_room))
        .route("/_matrix/app/v1/ping", post(ping))
        .route("/health", get(|| async { "ok" }))
        .with_state(Http { st, tx })
}

#[derive(Deserialize)]
struct AuthQuery {
    access_token: Option<String>,
}

fn authorized(st: &State, headers: &HeaderMap, q: &AuthQuery) -> bool {
    let bearer = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));
    bearer.or(q.access_token.as_deref()) == Some(st.cfg.hs_token.as_str())
}

fn forbidden() -> (StatusCode, Json<Value>) {
    (
        StatusCode::FORBIDDEN,
        Json(json!({"errcode": "M_FORBIDDEN", "error": "bad hs_token"})),
    )
}

async fn transaction(
    AxState(h): AxState<Http>,
    Path(txn): Path<String>,
    Query(q): Query<AuthQuery>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    if !authorized(&h.st, &headers, &q) {
        return forbidden();
    }
    match h.st.db.claim_txn(&txn).await {
        Ok(true) => {
            if let Some(events) = body["events"].as_array() {
                for ev in events {
                    let _ = h.tx.send(ev.clone());
                }
            }
        }
        Ok(false) => tracing::debug!(txn, "duplicate transaction"),
        Err(e) => {
            // let the homeserver retry later
            tracing::error!(txn, "recording transaction: {e}");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"errcode": "M_UNKNOWN"})),
            );
        }
    }
    (StatusCode::OK, Json(json!({})))
}

async fn query_user(
    AxState(h): AxState<Http>,
    Path(user_id): Path<String>,
    Query(q): Query<AuthQuery>,
    headers: HeaderMap,
) -> (StatusCode, Json<Value>) {
    if !authorized(&h.st, &headers, &q) {
        return forbidden();
    }
    // We only create puppets for Bens Chat users we know about.
    let known =
        h.st.db
            .users()
            .await
            .map(|u| u.iter().any(|(_, m)| *m == user_id))
            .unwrap_or(false);
    if known
        && let Some(lp) = user_id.strip_prefix('@').and_then(|s| s.split(':').next())
        && h.st.mx.ensure_registered(lp).await.is_ok()
    {
        return (StatusCode::OK, Json(json!({})));
    }
    (
        StatusCode::NOT_FOUND,
        Json(json!({"errcode": "M_NOT_FOUND"})),
    )
}

async fn query_room(
    AxState(h): AxState<Http>,
    Query(q): Query<AuthQuery>,
    headers: HeaderMap,
) -> (StatusCode, Json<Value>) {
    if !authorized(&h.st, &headers, &q) {
        return forbidden();
    }
    (
        StatusCode::NOT_FOUND,
        Json(json!({"errcode": "M_NOT_FOUND"})),
    )
}

async fn ping(
    AxState(h): AxState<Http>,
    Query(q): Query<AuthQuery>,
    headers: HeaderMap,
) -> (StatusCode, Json<Value>) {
    if !authorized(&h.st, &headers, &q) {
        return forbidden();
    }
    (StatusCode::OK, Json(json!({})))
}

// ------------------------------------------------------------------ worker

pub async fn run(mut rx: UnboundedReceiver<Value>, st: Arc<State>) {
    let mut names: HashMap<String, String> = HashMap::new();
    let mut pending = Pending::default();
    portal::startup(&st).await;
    loop {
        // sleep until the next initial copy is due (or an hour, then re-check)
        let copy_wait = match st.db.next_copy_due().await {
            Ok(Some(t)) => Duration::from_millis((t - now_ms()).max(0) as u64),
            Ok(None) => Duration::from_secs(3600),
            Err(e) => {
                tracing::error!("loading initial copies: {e}");
                Duration::from_secs(60)
            }
        };
        // ...or until the next coalesced edit is due
        let edit_wait = pending
            .next_due()
            .map(|t| t.saturating_duration_since(Instant::now()));
        let wait = edit_wait.map_or(copy_wait, |w| w.min(copy_wait));
        tokio::select! {
            ev = rx.recv() => {
                let Some(ev) = ev else { break };
                let id = ev["event_id"].as_str().unwrap_or("?").to_owned();
                if let Err(e) = handle(&st, &ev, &mut names, &mut pending).await {
                    tracing::error!(event_id = id, "matrix → bens chat failed: {e}");
                }
            }
            _ = tokio::time::sleep(wait) => {
                flush_edits(&st, &mut pending).await;
                if copy_wait <= wait {
                    portal::run_due_copies(&st, &mut names).await;
                }
            }
        }
    }
}

async fn handle(
    st: &State,
    ev: &Value,
    names: &mut HashMap<String, String>,
    pending: &mut Pending,
) -> Result<(), crate::Error> {
    match ev["type"].as_str() {
        Some("m.room.member") => on_member(st, ev).await,
        Some("m.room.message") => on_message(st, ev, names, pending).await,
        _ => Ok(()),
    }
}

/// Send the coalesced edits that are due.
async fn flush_edits(st: &State, pending: &mut Pending) {
    for (id, text) in pending.take_due(Instant::now()) {
        match st.bc.edit(id, json!({"text": text})).await {
            Ok(true) => tracing::info!(message = %id, "edit → bens chat"),
            Ok(false) => tracing::warn!(message = %id, "edit rejected: no such message of ours"),
            Err(e) => tracing::error!(message = %id, "edit → bens chat failed: {e}"),
        }
    }
}

/// Auto-accept invites to our puppets (portal rooms created by mautrix), then
/// create the Bens Chat chat for the room (Phase 4, see `portal`).
async fn on_member(st: &State, ev: &Value) -> Result<(), crate::Error> {
    let (Some(target), Some(room)) = (ev["state_key"].as_str(), ev["room_id"].as_str()) else {
        return Ok(());
    };
    if ev["content"]["membership"] != "invite" || !st.mx.is_puppet(target) {
        return Ok(());
    }
    if let Some(lp) = target.strip_prefix('@').and_then(|s| s.split(':').next()) {
        st.mx.ensure_registered(lp).await?;
    }
    st.mx.join(room, target).await?;
    tracing::info!(
        room,
        puppet = target,
        inviter = ev["sender"].as_str().unwrap_or("?"),
        "joined room"
    );
    // the invite's timestamp separates pre-existing history (mautrix backfill
    // comes after the invite, with the original timestamps) from live messages
    let pivot = ev["origin_server_ts"].as_i64().unwrap_or_else(now_ms);
    portal::auto_create(st, room, target, pivot).await
}

/// Text to post into Bens Chat for a Matrix message, or None to skip it.
pub(crate) fn body_text(content: &Value) -> Option<String> {
    // edits are applied to the original message (see `edits`), never posted
    if content["m.relates_to"]["rel_type"] == "m.replace" {
        return None;
    }
    let body = content["body"].as_str()?.trim();
    if body.is_empty() {
        return None;
    }
    let text = match content["msgtype"].as_str()? {
        "m.text" | "m.notice" => body.to_owned(),
        "m.emote" => format!("* {body}"),
        // media (phase 5): placeholder until MinIO <-> Matrix media is bridged
        "m.image" => format!("[image] {body}"),
        "m.video" => format!("[video] {body}"),
        "m.audio" => format!("[audio] {body}"),
        "m.file" => format!("[file] {body}"),
        "m.location" => format!("[location] {body}"),
        _ => body.to_owned(),
    };
    Some(text)
}

pub(crate) async fn sender_name(
    st: &State,
    user_id: &str,
    names: &mut HashMap<String, String>,
) -> String {
    if let Some(n) = names.get(user_id) {
        return n.clone();
    }
    let n = st.mx.displayname(user_id).await.unwrap_or_else(|| {
        user_id
            .trim_start_matches('@')
            .split(':')
            .next()
            .unwrap_or(user_id)
            .to_owned()
    });
    if names.len() > 10_000 {
        names.clear();
    }
    names.insert(user_id.to_owned(), n.clone());
    n
}

async fn on_message(
    st: &State,
    ev: &Value,
    names: &mut HashMap<String, String>,
    pending: &mut Pending,
) -> Result<(), crate::Error> {
    let (Some(sender), Some(room), Some(event_id)) = (
        ev["sender"].as_str(),
        ev["room_id"].as_str(),
        ev["event_id"].as_str(),
    ) else {
        return Ok(());
    };
    // Loop B: what our puppets send came from Bens Chat in the first place.
    if st.mx.is_puppet(sender) {
        return Ok(());
    }
    let Some(chat) = st.db.chat_by_room(room).await? else {
        return Ok(());
    };
    // the initial copy (still pending) posts this room's messages itself
    if chat.copy_pending {
        return Ok(());
    }
    // older than the chat: backfilled history, only the initial copy posts that
    if ev["origin_server_ts"]
        .as_i64()
        .is_some_and(|ts| ts < chat.created_at)
    {
        return Ok(());
    }
    if let Some((target, text)) = edits::edit_of(&ev["content"]) {
        return on_edit(st, &chat, sender, target, text, names, pending).await;
    }
    if st.db.event_seen(event_id).await? {
        return Ok(());
    }
    let Some(text) = body_text(&ev["content"]) else {
        return Ok(());
    };
    let prefix = format!("{}: ", sender_name(st, sender, names).await);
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
    tracing::info!(chat = %chat.chat_id, event_id, "{} → bens chat", chat.network);
    Ok(())
}

/// Queue an edit of `target` (an event of this room) for its Bens Chat message.
async fn on_edit(
    st: &State,
    chat: &crate::db::Chat,
    sender: &str,
    target: &str,
    text: String,
    names: &mut HashMap<String, String>,
    pending: &mut Pending,
) -> Result<(), crate::Error> {
    let Some(t) = st.db.edit_target(target).await? else {
        // e.g. an edit of a message from before the chat existed
        tracing::debug!(target, "edit of a message we never bridged; skipping");
        return Ok(());
    };
    // only the original sender may edit (rows from before edits have no sender)
    if t.chat_id != chat.chat_id || t.sender.as_deref().is_some_and(|s| s != sender) {
        tracing::warn!(target, sender, "edit from another sender or room; skipping");
        return Ok(());
    }
    let prefix = match t.prefix {
        Some(p) => p,
        None => format!("{}: ", sender_name(st, sender, names).await),
    };
    pending.push(t.message_id, format!("{prefix}{text}"), Instant::now());
    tracing::debug!(target, message = %t.message_id, "edit queued");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::body_text;
    use serde_json::json;

    #[test]
    fn bodies() {
        assert_eq!(
            body_text(&json!({"msgtype": "m.text", "body": "hi"})).as_deref(),
            Some("hi")
        );
        assert_eq!(
            body_text(&json!({"msgtype": "m.image", "body": "cat.jpg"})).as_deref(),
            Some("[image] cat.jpg")
        );
        assert!(
            body_text(&json!({"msgtype": "m.text", "body": "* x",
                "m.relates_to": {"rel_type": "m.replace"}}))
            .is_none()
        );
        assert!(body_text(&json!({})).is_none());
        assert!(body_text(&json!({"msgtype": "m.text", "body": "  "})).is_none());
    }
}
