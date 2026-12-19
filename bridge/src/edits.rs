//! Phase 5: WhatsApp / Google Messages edits → the same Bens Chat message.
//!
//! Edits arrive in bursts (Meta AI streams its answer as ~15 edits), so they
//! are coalesced per Bens Chat message: only the latest text is kept, and it
//! is sent once no newer edit has arrived for `QUIET`, or `MAX_WAIT` after the
//! first pending one, whichever comes first. Pending edits live only in memory.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use serde_json::Value;
use uuid::Uuid;

use crate::incoming::body_text;

pub const QUIET: Duration = Duration::from_secs(2);
pub const MAX_WAIT: Duration = Duration::from_secs(10);

/// For an `m.replace` event's content: the edited event id and the new text.
/// None if it isn't an edit, or the new content has nothing to show.
pub fn edit_of(content: &Value) -> Option<(&str, String)> {
    let rel = &content["m.relates_to"];
    if rel["rel_type"] != "m.replace" {
        return None;
    }
    let target = rel["event_id"].as_str()?;
    Some((target, body_text(&content["m.new_content"])?))
}

struct Entry {
    text: String,
    first: Instant,
    last: Instant,
}

impl Entry {
    fn due(&self) -> Instant {
        (self.last + QUIET).min(self.first + MAX_WAIT)
    }
}

/// Edits waiting to be sent, keyed by Bens Chat message id.
#[derive(Default)]
pub struct Pending(HashMap<Uuid, Entry>);

impl Pending {
    /// Queue `text` as the new full text of `message_id` (replacing any
    /// pending text for it).
    pub fn push(&mut self, message_id: Uuid, text: String, now: Instant) {
        match self.0.get_mut(&message_id) {
            Some(e) => {
                e.text = text;
                e.last = now;
            }
            None => {
                self.0.insert(
                    message_id,
                    Entry {
                        text,
                        first: now,
                        last: now,
                    },
                );
            }
        }
    }

    /// The pending text of `message_id`, if an edit of it is waiting.
    pub fn text_mut(&mut self, message_id: Uuid) -> Option<&mut String> {
        self.0.get_mut(&message_id).map(|e| &mut e.text)
    }

    /// When the next edit is due, if any are pending.
    pub fn next_due(&self) -> Option<Instant> {
        self.0.values().map(Entry::due).min()
    }

    /// Remove and return the edits due at `now`, oldest first.
    pub fn take_due(&mut self, now: Instant) -> Vec<(Uuid, String)> {
        let mut due: Vec<(Uuid, Instant)> = self
            .0
            .iter()
            .filter(|(_, e)| e.due() <= now)
            .map(|(id, e)| (*id, e.first))
            .collect();
        due.sort_by_key(|(_, first)| *first);
        due.into_iter()
            .filter_map(|(id, _)| self.0.remove(&id).map(|e| (id, e.text)))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_edits() {
        let c = json!({"msgtype": "m.text", "body": "* hello world",
            "m.new_content": {"msgtype": "m.text", "body": "hello world"},
            "m.relates_to": {"rel_type": "m.replace", "event_id": "$orig"}});
        assert_eq!(edit_of(&c), Some(("$orig", "hello world".to_owned())));
        // not an edit
        assert!(edit_of(&json!({"msgtype": "m.text", "body": "hi"})).is_none());
        // edit without usable new content
        assert!(
            edit_of(&json!({"m.new_content": {"msgtype": "m.text", "body": " "},
                "m.relates_to": {"rel_type": "m.replace", "event_id": "$orig"}}))
            .is_none()
        );
        // a reply is not an edit
        assert!(
            edit_of(&json!({"msgtype": "m.text", "body": "x",
                "m.relates_to": {"m.in_reply_to": {"event_id": "$orig"}}}))
            .is_none()
        );
    }

    #[test]
    fn coalesces_bursts() {
        let t0 = Instant::now();
        let ms = |n| t0 + Duration::from_millis(n);
        let a = Uuid::from_u128(1);
        let b = Uuid::from_u128(2);
        let mut p = Pending::default();
        assert_eq!(p.next_due(), None);

        p.push(a, "To".into(), t0);
        p.push(a, "To break".into(), ms(500));
        assert_eq!(p.next_due(), Some(ms(2500)));
        assert!(p.take_due(ms(2499)).is_empty());
        assert_eq!(p.take_due(ms(2500)), vec![(a, "To break".to_owned())]);
        assert_eq!(p.next_due(), None);

        // a steady stream is flushed MAX_WAIT after its first edit
        for i in 0..20 {
            p.push(b, format!("v{i}"), ms(1000 * i));
        }
        assert_eq!(p.next_due(), Some(ms(10_000)));
        assert_eq!(p.take_due(ms(10_000)), vec![(b, "v19".to_owned())]);
    }
}
