//! Sender names for WhatsApp / Google Messages messages.
//!
//! mautrix fills in contact names asynchronously: a ghost starts out named
//! after its phone number (`+1 555… (WA)`) and is renamed once WhatsApp sends
//! the address-book contacts (app state sync, after the history sync) or the
//! sender's push name (with their first message). So a name is never final:
//! - the cache follows the ghost's `m.room.member` displayname changes;
//! - a cached name that is still a phone number is looked up again;
//! - when a ghost goes from a phone number to a real name, the Bens Chat
//!   messages already posted under the number are edited to show the name.

use std::collections::HashMap;

use serde_json::{Value, json};
use uuid::Uuid;

use crate::State;
use crate::edits::Pending;

/// Most recent messages of one sender that a rename rewrites.
const RENAME_LIMIT: i64 = 500;
const CACHE_MAX: usize = 10_000;

/// Display name of a Matrix sender, as put before its messages in Bens Chat.
pub async fn sender_name(st: &State, user_id: &str, names: &mut HashMap<String, String>) -> String {
    if let Some(n) = names.get(user_id)
        && !is_phone(n)
    {
        return n.clone();
    }
    let fetched = st.mx.displayname(user_id).await;
    let n = match (fetched, names.get(user_id)) {
        (Some(n), _) => n,
        (None, Some(cached)) => cached.clone(),
        (None, None) => user_id
            .trim_start_matches('@')
            .split(':')
            .next()
            .unwrap_or(user_id)
            .to_owned(),
    };
    remember(names, user_id, &n);
    n
}

fn remember(names: &mut HashMap<String, String>, user_id: &str, name: &str) {
    if names.len() > CACHE_MAX {
        names.clear();
    }
    names.insert(user_id.to_owned(), name.to_owned());
}

/// A ghost's `m.room.member` event: track its displayname, and if it just
/// got a real name, rewrite what was posted under its phone number.
pub async fn on_member(
    st: &State,
    ev: &Value,
    names: &mut HashMap<String, String>,
    pending: &mut Pending,
) -> Result<(), crate::Error> {
    let (Some(user), Some(name)) = (
        ev["state_key"].as_str(),
        ev["content"]["displayname"].as_str(),
    ) else {
        return Ok(());
    };
    if ev["content"]["membership"] != "join" || st.mx.is_puppet(user) || name.trim().is_empty() {
        return Ok(());
    }
    if names.get(user).is_some_and(|n| n == name) {
        return Ok(());
    }
    remember(names, user, name);
    if is_phone(name) {
        return Ok(());
    }
    rename_posted(st, user, name, pending).await
}

/// Edit the Bens Chat messages from `user` whose prefix still shows a phone
/// number so they show `name`.
async fn rename_posted(
    st: &State,
    user: &str,
    name: &str,
    pending: &mut Pending,
) -> Result<(), crate::Error> {
    let mut by_chat: HashMap<Uuid, Vec<(Uuid, String, String)>> = HashMap::new();
    for (message_id, chat_id, prefix) in st.db.prefixes_of_sender(user, RENAME_LIMIT).await? {
        if let Some(new_prefix) = renamed_prefix(&prefix, name) {
            by_chat
                .entry(chat_id)
                .or_default()
                .push((message_id, prefix, new_prefix));
        }
    }
    if by_chat.is_empty() {
        return Ok(());
    }
    let mut renamed = 0;
    for (chat_id, rows) in by_chat {
        let texts: HashMap<Uuid, String> = match st.bc.chat_tree(chat_id).await {
            Ok(tree) => tree
                .into_iter()
                .filter_map(|m| Some((m.message_id, m.content["text"].as_str()?.to_owned())))
                .collect(),
            Err(e) => {
                tracing::warn!(chat = %chat_id, "rename: loading chat failed: {e}");
                continue;
            }
        };
        for (message_id, old, new) in rows {
            // an edit still waiting to be sent: fix its text instead
            if let Some(text) = pending.text_mut(message_id) {
                if let Some(rest) = text.strip_prefix(&old) {
                    *text = format!("{new}{rest}");
                }
            } else {
                let Some(rest) = texts.get(&message_id).and_then(|t| t.strip_prefix(&old)) else {
                    // deleted, or no longer starts with what we posted
                    continue;
                };
                match st
                    .bc
                    .edit(message_id, json!({"text": format!("{new}{rest}")}))
                    .await
                {
                    Ok(true) => {}
                    Ok(false) => continue,
                    Err(e) => {
                        tracing::warn!(message = %message_id, "rename: edit failed: {e}");
                        continue;
                    }
                }
            }
            st.db.set_prefix(message_id, &new).await?;
            renamed += 1;
        }
    }
    tracing::info!(
        sender = user,
        renamed,
        "phone number → contact name in bens chat"
    );
    Ok(())
}

/// For a stored prefix (`Name: ` or `(Nov 12) Name: `) whose name is a phone
/// number other than `name`: the same prefix with `name` in its place.
fn renamed_prefix(prefix: &str, name: &str) -> Option<String> {
    let body = prefix.strip_suffix(": ")?;
    let (date, old) = match body.strip_prefix('(').and_then(|b| b.split_once(") ")) {
        // a date is `Mon D` (see `portal::short_date`), never part of a number
        Some((d, n)) if d.len() <= 6 && d.starts_with(|c: char| c.is_ascii_alphabetic()) => {
            (format!("({d}) "), n)
        }
        _ => (String::new(), body),
    };
    (old != name && is_phone(old)).then(|| format!("{date}{name}: "))
}

/// Whether a display name is just a phone number (as mautrix names a ghost
/// it knows no name for), e.g. `+14155550123 (WA)`, `+1 (954) 440-9632`.
pub fn is_phone(name: &str) -> bool {
    let mut s = name.trim();
    // the bridge's displayname suffix, e.g. " (WA)"
    if let Some(open) = s.rfind(" (")
        && let Some(inner) = s[open + 2..].strip_suffix(')')
        && !inner.is_empty()
        && inner.chars().all(char::is_alphabetic)
    {
        s = s[..open].trim_end();
    }
    let digits = s.chars().filter(char::is_ascii_digit).count();
    digits >= 5
        && s.chars()
            .all(|c| c.is_ascii_digit() || " +-().".contains(c))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phones() {
        assert!(is_phone("+14155550123 (WA)"));
        assert!(is_phone("+1 (954) 440-9632 (WA)"));
        assert!(is_phone("+44 20 7946 0958"));
        assert!(is_phone("4155550123"));
        assert!(!is_phone("Doug (WA)"));
        assert!(!is_phone("Mom"));
        assert!(!is_phone("Room 101"));
        assert!(!is_phone("+1 (954) 440-9632 Joe"));
        assert!(!is_phone("(WA)"));
    }

    #[test]
    fn prefixes() {
        assert_eq!(
            renamed_prefix("+14155550123 (WA): ", "Doug (WA)").as_deref(),
            Some("Doug (WA): ")
        );
        assert_eq!(
            renamed_prefix("(Nov 12) +1 (954) 440-9632 (WA): ", "Ann (WA)").as_deref(),
            Some("(Nov 12) Ann (WA): ")
        );
        // already a name: left alone
        assert_eq!(renamed_prefix("Bob (WA): ", "Robert (WA)"), None);
        assert_eq!(renamed_prefix("(Nov 12) Bob (WA): ", "Robert (WA)"), None);
        // not a prefix we wrote
        assert_eq!(renamed_prefix("+14155550123", "Doug"), None);
    }
}
