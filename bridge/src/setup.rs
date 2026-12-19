//! In-app WhatsApp linking through a chat with the bridge account (Option A).
//!
//! A Bens Chat user makes a chat with the bridge account and sends
//! `connect whatsapp +<number>`. The bridge starts mautrix's pairing-code
//! login for the user's puppet, replies with the 8-character code, and waits
//! (in the background) until the code is entered in WhatsApp → Linked
//! devices → "Link with phone number instead". From then on Phase 4 takes
//! over: portal rooms appear and become Bens Chat chats.
//!
//! Only messages in chats that are *not* bridged are looked at, and only the
//! commands below are answered; everything else is ignored.

use std::sync::Arc;
use std::time::Duration;

use bens_chat_shared::Message;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::State;
use crate::cli::ensure_puppet;
use crate::provision::Provision;

/// Give up on a login nobody finishes.
const LINK_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const NETWORK: &str = "whatsapp";

const HELP: &str = "I can connect your WhatsApp to Bens Chat.\n\
\n\
• connect whatsapp +<your number> — e.g. connect whatsapp +1 555 123 4567 (with country code)\n\
• cancel — stop a connection that's waiting for the pairing code\n\
• whatsapp status — is it connected?\n\
• disconnect whatsapp — stop bridging\n\
\n\
Use a chat with just you and me: the pairing code is shown here.";

#[derive(Debug, PartialEq)]
pub enum Command {
    /// The phone number as typed, without spaces (None: not given).
    Connect(Option<String>),
    Cancel,
    Disconnect,
    Status,
    Help,
}

pub fn parse(text: &str) -> Option<Command> {
    let lower = text.trim().trim_start_matches('/').to_ascii_lowercase();
    let words: Vec<&str> = lower.split_whitespace().collect();
    Some(match words.as_slice() {
        ["help"] => Command::Help,
        ["connect" | "link", "whatsapp" | "wa", rest @ ..] => {
            Command::Connect((!rest.is_empty()).then(|| rest.concat()))
        }
        ["cancel"] | ["cancel", "whatsapp" | "wa"] => Command::Cancel,
        ["disconnect" | "unlink", "whatsapp" | "wa"] => Command::Disconnect,
        ["whatsapp" | "wa", "status"] | ["status"] => Command::Status,
        _ => return None,
    })
}

/// `+1 (555) 123-4567` → `+15551234567`. WhatsApp needs the country code.
pub fn normalize_phone(raw: &str) -> Result<String, String> {
    if let Some(c) = raw
        .chars()
        .find(|c| !(c.is_ascii_digit() || "+-(). ".contains(*c)))
    {
        return Err(format!("“{raw}” doesn't look like a phone number ({c:?})"));
    }
    let digits: String = raw.chars().filter(char::is_ascii_digit).collect();
    if !(8..=15).contains(&digits.len()) {
        return Err(format!(
            "“{raw}” doesn't look like a full phone number — include the country code, e.g. +1 555 123 4567"
        ));
    }
    let Some((code, country, national)) = crate::phone::split(&digits) else {
        return Err(format!(
            "I don't recognise the country code in “{raw}”. Start with + and your country code, e.g. +1 555 123 4567"
        ));
    };
    if crate::phone::suspicious(code, national) {
        return Err(format!(
            "“{raw}” reads as +{code} {national} ({country}), but numbers there don't start with 0 after the country code. \
             Did you leave out your country code? e.g. +1 555 123 4567"
        ));
    }
    Ok(format!("+{digits}"))
}

/// `+14107397474` → `+1 4107397474 (US/Canada)`, for messages.
pub fn describe_phone(phone: &str) -> String {
    let digits = phone.trim_start_matches('+');
    match crate::phone::split(digits) {
        Some((code, country, national)) => format!("+{code} {national} ({country})"),
        None => phone.to_owned(),
    }
}

/// Handle `msg` if it is a setup command in a non-bridged chat. Returns
/// whether it was one.
pub async fn handle(st: &Arc<State>, msg: &Message) -> Result<bool, crate::Error> {
    let (Some(parent), Some(text)) = (
        msg.parent_id,
        msg.content.get("text").and_then(Value::as_str),
    ) else {
        return Ok(false);
    };
    if msg.sender_name == st.bc.user() {
        return Ok(false);
    }
    let Some(cmd) = parse(text) else {
        return Ok(false);
    };
    let user = msg.sender_name.clone();
    tracing::info!(user, ?cmd, "setup command");
    let reply_text = match cmd {
        Command::Help => HELP.to_owned(),
        Command::Connect(None) => {
            "Send your WhatsApp number with the country code, e.g.\nconnect whatsapp +1 555 123 4567"
                .to_owned()
        }
        Command::Connect(Some(raw)) => match normalize_phone(&raw) {
            Err(e) => e,
            Ok(phone) => return start_link(st, user, phone, parent).await.map(|()| true),
        },
        Command::Cancel => cancel(st, &user),
        Command::Status => status(st, &user).await?,
        Command::Disconnect => disconnect(st, &user).await?,
    };
    reply(st, parent, &reply_text).await?;
    Ok(true)
}

async fn reply(st: &State, parent: Uuid, text: &str) -> Result<(), crate::Error> {
    st.bc.send(Some(parent), json!({"text": text})).await?;
    Ok(())
}

async fn prov(st: &State, user: &str) -> Result<Provision, crate::Error> {
    let puppet = ensure_puppet(st, user).await?;
    Provision::new(st, NETWORK, &puppet)
}

async fn status(st: &State, user: &str) -> Result<String, crate::Error> {
    if st.linking.lock().unwrap().contains_key(user) {
        return Ok(
            "Connecting… enter the pairing code on your phone (or send “cancel”).".to_owned(),
        );
    }
    let logins = prov(st, user).await?.logins().await?;
    Ok(if logins.is_empty() {
        "WhatsApp isn't connected. Send: connect whatsapp +<your number>".to_owned()
    } else {
        let list: Vec<String> = logins
            .iter()
            .map(|l| format!("{} ({})", l.name, l.state.to_lowercase().replace('_', " ")))
            .collect();
        format!("WhatsApp connected: {}", list.join(", "))
    })
}

async fn disconnect(st: &State, user: &str) -> Result<String, crate::Error> {
    let p = prov(st, user).await?;
    let logins = p.logins().await?;
    if logins.is_empty() {
        return Ok("WhatsApp isn't connected.".to_owned());
    }
    for l in &logins {
        p.logout(&l.id).await?;
        tracing::info!(user, login = l.id, "whatsapp logged out");
    }
    let names: Vec<&str> = logins.iter().map(|l| l.name.as_str()).collect();
    Ok(format!(
        "Disconnected WhatsApp ({}). Your existing chats stay, but no new messages will arrive.",
        names.join(", ")
    ))
}

/// Stop a pending login: the background task is aborted, which also drops
/// its open request to mautrix, so the pairing code stops working.
fn cancel(st: &State, user: &str) -> String {
    match st.linking.lock().unwrap().remove(user) {
        Some(handle) => {
            if let Some(h) = handle {
                h.abort();
            }
            tracing::info!(user, "whatsapp link cancelled");
            "Cancelled. The pairing code I sent won't work any more; send “connect whatsapp +<number>” to start again."
                .to_owned()
        }
        None => "There's no WhatsApp connection waiting to be cancelled.".to_owned(),
    }
}

/// Check, then run the login in the background (it waits for the phone).
async fn start_link(
    st: &Arc<State>,
    user: String,
    phone: String,
    parent: Uuid,
) -> Result<(), crate::Error> {
    let busy = {
        let mut linking = st.linking.lock().unwrap();
        let busy = linking.contains_key(&user);
        if !busy {
            linking.insert(user.clone(), None);
        }
        busy
    };
    if busy {
        return reply(
            st,
            parent,
            "Already connecting — enter the code I sent on your phone, or send “cancel” to start over.",
        )
        .await;
    }
    let logins = match prov(st, &user).await {
        Ok(p) => clear_dead_logins(&p, &user).await,
        Err(e) => Err(e),
    };
    match logins {
        Ok(l) if l.is_empty() => {}
        other => {
            st.linking.lock().unwrap().remove(&user);
            let text = match other {
                Ok(l) => format!(
                    "WhatsApp is already connected ({}). Send “disconnect whatsapp” first to switch accounts.",
                    l[0].name
                ),
                Err(e) => return Err(e),
            };
            return reply(st, parent, &text).await;
        }
    }
    if !st.linking.lock().unwrap().contains_key(&user) {
        return Ok(()); // cancelled while we were checking
    }
    let task_st = st.clone();
    let task_user = user.clone();
    let task = tokio::spawn(async move {
        let (st, user) = (task_st, task_user);
        let res = tokio::time::timeout(LINK_TIMEOUT, link(&st, &user, &phone, parent)).await;
        st.linking.lock().unwrap().remove(&user);
        let text = match res {
            Ok(Ok(())) => {
                tracing::info!(user, "whatsapp linked");
                format!(
                    "✅ WhatsApp connected ({phone}). Your chats will show up in Bens Chat over the next minute or two, each with its last few messages."
                )
            }
            Ok(Err(e)) => {
                tracing::warn!(user, "whatsapp link failed: {e}");
                format!(
                    "Couldn't connect WhatsApp: {e}\nSend “connect whatsapp {phone}” to try again."
                )
            }
            Err(_) => {
                tracing::warn!(user, "whatsapp link timed out");
                format!(
                    "The pairing code expired. Send “connect whatsapp {phone}” to get a new one."
                )
            }
        };
        if let Err(e) = reply(&st, parent, &text).await {
            tracing::error!(user, "setup reply failed: {e}");
        }
    });
    // still reserved unless it already finished (or was cancelled meanwhile)
    if let Some(slot) = st.linking.lock().unwrap().get_mut(&user) {
        *slot = Some(task.abort_handle());
    }
    Ok(())
}

/// A login WhatsApp has ended (device removed from the phone, or the phone
/// was offline too long). mautrix keeps listing it, but it can't come back.
fn is_dead(state: &str) -> bool {
    matches!(state, "BAD_CREDENTIALS" | "LOGGED_OUT")
}

/// Log out dead logins so relinking isn't refused as "already connected";
/// returns the logins still alive.
async fn clear_dead_logins(
    p: &Provision,
    user: &str,
) -> Result<Vec<crate::provision::Login>, crate::Error> {
    let (dead, live): (Vec<_>, Vec<_>) =
        p.logins().await?.into_iter().partition(|l| is_dead(&l.state));
    for l in &dead {
        p.logout(&l.id).await?;
        tracing::info!(user, login = l.id, state = l.state, "cleared dead whatsapp login");
    }
    Ok(live)
}

/// Drive mautrix's `phone` login: number → pairing code → wait for the phone.
async fn link(st: &State, user: &str, phone: &str, parent: Uuid) -> Result<(), crate::Error> {
    let p = prov(st, user).await?;
    let mut step = p.start("phone").await?;
    let mut shown: Option<String> = None;
    loop {
        let body = match step["type"].as_str().unwrap_or_default() {
            "complete" => return Ok(()),
            "user_input" => {
                let mut out = serde_json::Map::new();
                for f in step["user_input"]["fields"]
                    .as_array()
                    .into_iter()
                    .flatten()
                {
                    let id = f["id"].as_str().unwrap_or_default();
                    if id != "phone_number" {
                        return Err(
                            format!("WhatsApp asked for {id:?}, which I can't answer").into()
                        );
                    }
                    out.insert(id.to_owned(), phone.into());
                }
                Value::Object(out)
            }
            "display_and_wait" => {
                let d = &step["display_and_wait"];
                if d["type"] != "code" {
                    return Err(format!("unexpected login step {:?}", d["type"]).into());
                }
                let code = d["data"].as_str().unwrap_or_default().to_owned();
                if shown.as_ref() != Some(&code) {
                    reply(st, parent, &code_message(&code, phone)).await?;
                    shown = Some(code);
                }
                json!({})
            }
            other => return Err(format!("unexpected login step {other:?}").into()),
        };
        step = p.submit(&step, body).await?;
    }
}

fn code_message(code: &str, phone: &str) -> String {
    format!(
        "Your WhatsApp pairing code for {}: {code}\n\
         \n\
         On your phone: WhatsApp → Settings → Linked devices → Link a device → \
         “Link with phone number instead”, then enter the code. It expires in a few minutes.\n\
         Wrong number? Send “cancel”.",
        describe_phone(phone)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_commands() {
        assert_eq!(parse("help"), Some(Command::Help));
        assert_eq!(parse(" /HELP "), Some(Command::Help));
        assert_eq!(
            parse("connect whatsapp +1 555 123 4567"),
            Some(Command::Connect(Some("+15551234567".into())))
        );
        assert_eq!(parse("Connect WhatsApp"), Some(Command::Connect(None)));
        assert_eq!(
            parse("link wa 4915112345678"),
            Some(Command::Connect(Some("4915112345678".into())))
        );
        assert_eq!(parse("disconnect whatsapp"), Some(Command::Disconnect));
        assert_eq!(parse("Cancel"), Some(Command::Cancel));
        assert_eq!(parse("cancel whatsapp"), Some(Command::Cancel));
        assert_eq!(parse("whatsapp status"), Some(Command::Status));
        assert_eq!(parse("status"), Some(Command::Status));
        assert_eq!(parse("hey, can you help me?"), None);
        assert_eq!(parse("connect"), None);
        assert_eq!(parse(""), None);
    }

    #[test]
    fn phones() {
        assert_eq!(
            normalize_phone("+1(555)123-4567").as_deref(),
            Ok("+15551234567")
        );
        assert_eq!(
            normalize_phone("4915112345678").as_deref(),
            Ok("+4915112345678")
        );
        assert!(normalize_phone("+1555").is_err());
        assert!(normalize_phone("+1 555 abc 4567").is_err());
        assert!(normalize_phone("+1234567890123456").is_err());
        // US number without the 1: reads as Switzerland with a leading 0
        let e = normalize_phone("4107397474").unwrap_err();
        assert!(
            e.contains("Switzerland") && e.contains("country code"),
            "{e}"
        );
        assert!(normalize_phone("+800 1234 5678").is_err()); // unknown code
        assert_eq!(
            normalize_phone("+39 06 1234 5678").as_deref(),
            Ok("+390612345678")
        );
        assert_eq!(describe_phone("+14107397474"), "+1 4107397474 (US/Canada)");
    }
}
