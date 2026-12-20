//! In-app account linking through a chat with the bridge account.
//!
//! A Bens Chat user makes a chat with the bridge account and sends a command
//! (see HELP). The bridge drives mautrix's provisioning API for the user's
//! puppet on either network and turns every login step into a chat message:
//! questions become prompts whose replies are fed back to mautrix, QR codes
//! are posted as images, pairing codes and confirmation emoji are explained,
//! and the task keeps waiting in the background for the phone to confirm.
//!
//! Only messages in chats that are *not* bridged are looked at. A user has at
//! most one login in progress at a time; replies in between prompts are handed
//! to that login task, which discards stale chatter before asking anything.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use bens_chat_shared::Message;
use serde_json::{Value, json};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use uuid::Uuid;

use crate::State;
use crate::cli::ensure_puppet;
use crate::config::network_label;
use crate::provision::{Login, Provision};

/// Give up on a login nobody finishes.
const LINK_TIMEOUT: Duration = Duration::from_secs(15 * 60);

pub const NETWORKS: &[&str] = &["whatsapp", "gmessages"];

/// An in-progress link, installed before its task starts and removed by the
/// task (or by `cancel`) when it finishes. The id prevents a finishing task
/// from removing a newer session that happened to replace it.
pub struct ActiveLink {
    pub network: &'static str,
    id: Uuid,
    tx: UnboundedSender<String>,
    abort: Option<tokio::task::AbortHandle>,
}

const HELP: &str = "I can connect your WhatsApp and Google Messages to Bens Chat.\n\
\n\
• connect whatsapp +<your number> — link WhatsApp with a pairing code, e.g.\n\
  connect whatsapp +<your number> (include the country code)\n\
• connect gmessages — link Google Messages using the same Google account as\n  your Android Messages app (needs browser cookies; use a 1:1 chat)\n• cancel [whatsapp|gmessages] — stop a link that is in progress\n\
• whatsapp status / gmessages status / status — is it connected?\n\
• disconnect whatsapp / disconnect gmessages — stop bridging\n\
\n\
Use a chat with just you and me: codes and cookies are visible here.";

#[derive(Debug, PartialEq)]
pub enum Command {
    Connect {
        network: Option<&'static str>,
        arg: Option<String>,
    },
    Cancel(Option<&'static str>),
    Disconnect(Option<&'static str>),
    Status(Option<&'static str>),
    Help,
}

/// Canonical network name for a command-word alias.
pub fn network(word: &str) -> Option<&'static str> {
    match word {
        "whatsapp" | "wa" => Some("whatsapp"),
        "gmessages" | "gmessage" | "gm" | "google" => Some("gmessages"),
        _ => None,
    }
}

pub fn parse(text: &str) -> Option<Command> {
    let lower = text.trim().trim_start_matches('/').to_ascii_lowercase();
    let words: Vec<&str> = lower.split_whitespace().collect();
    Some(match words.as_slice() {
        ["help"] => Command::Help,
        ["connect" | "link"] => Command::Connect {
            network: None,
            arg: None,
        },
        ["connect" | "link", net] if network(net).is_some() => Command::Connect {
            network: network(net),
            arg: None,
        },
        ["connect" | "link", net, rest @ ..] if network(net).is_some() => Command::Connect {
            network: network(net),
            arg: Some(rest.concat()),
        },
        ["cancel"] | ["cancel", "all"] | ["abort"] => Command::Cancel(None),
        ["cancel" | "abort", net] if network(net).is_some() => Command::Cancel(network(net)),
        ["disconnect"] | ["unlink"] => Command::Disconnect(None),
        ["disconnect" | "unlink", net] if network(net).is_some() => {
            Command::Disconnect(network(net))
        }
        [net, "status"] if network(net).is_some() => Command::Status(network(net)),
        ["status"] => Command::Status(None),
        _ => return None,
    })
}

/// `+1 (555) 010-0100` → `+15550100100`. WhatsApp needs the country code.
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
            "“{raw}” doesn't look like a full phone number — include the country code, e.g. +1 555 010 0100"
        ));
    }
    let Some((code, country, national)) = crate::phone::split(&digits) else {
        return Err(format!(
            "I don't recognise the country code in “{raw}”. Start with + and your country code, e.g. +1 555 010 0100"
        ));
    };
    if crate::phone::suspicious(code, national) {
        return Err(format!(
            "“{raw}” reads as +{code} {national} ({country}), but numbers there don't start with 1 after the country code. \
             Did you leave out your country code? e.g. +1 555 010 0100"
        ));
    }
    Ok(format!("+{digits}"))
}

/// `+14155550100` → `+1 4155550100 (US/Canada)`, for messages.
pub fn describe_phone(phone: &str) -> String {
    let digits = phone.trim_start_matches('+');
    match crate::phone::split(digits) {
        Some((code, country, national)) => format!("+{code} {national} ({country})"),
        None => phone.to_owned(),
    }
}

/// Handle `msg` if it is a setup command or a reply to a prompt in a
/// non-bridged chat. Returns whether it belonged to setup.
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
    let user = msg.sender_name.clone();

    if let Some(cmd) = parse(text) {
        tracing::info!(user, ?cmd, "setup command");
        handle_command(st, &user, parent, cmd).await?;
        return Ok(true);
    }

    // Not a command: if the user has a login in progress, this is an answer
    // to whatever the login task last asked.
    let tx = st
        .linking
        .lock()
        .unwrap()
        .get(&user)
        .map(|session| session.tx.clone());
    if let Some(tx) = tx {
        if tx.send(text.to_owned()).is_err() {
            reply(
                st,
                parent,
                "That connection just ended. Send “help” to start again.",
            )
            .await?;
        }
        return Ok(true);
    }
    Ok(false)
}

async fn handle_command(
    st: &Arc<State>,
    user: &str,
    parent: Uuid,
    cmd: Command,
) -> Result<(), crate::Error> {
    let text = match cmd {
        Command::Help => HELP.to_owned(),
        Command::Connect { network, arg } => connect(st, user, parent, network, arg).await?,
        Command::Cancel(net) => cancel(st, user, net).await,
        Command::Disconnect(net) => disconnect(st, user, net).await?,
        Command::Status(net) => status(st, user, net).await?,
    };
    if !text.is_empty() {
        reply(st, parent, &text).await?;
    }
    Ok(())
}

async fn reply(st: &State, parent: Uuid, text: &str) -> Result<(), crate::Error> {
    st.bc.send(Some(parent), json!({"text": text})).await?;
    Ok(())
}

async fn prov_for(st: &State, user: &str, network: &str) -> Result<Provision, crate::Error> {
    let puppet = ensure_puppet(st, user).await?;
    Provision::new(st, network, &puppet)
}

/// Whether `user` already has a login in progress; if so describes it.
fn active_notice(st: &State, user: &str) -> Option<String> {
    let linking = st.linking.lock().unwrap();
    linking.get(user).map(|session| {
        format!(
            "You're already connecting {} — follow the instructions I sent, or send “cancel” first.",
            network_label(session.network)
        )
    })
}

fn install_session(
    st: &State,
    user: &str,
    network: &'static str,
    tx: UnboundedSender<String>,
) -> Result<Uuid, String> {
    let mut linking = st.linking.lock().unwrap();
    if linking.contains_key(user) {
        return Err(format!(
            "You're already connecting {} — follow the instructions I sent, or send “cancel” first.",
            network_label(linking[user].network)
        ));
    }
    let id = Uuid::new_v4();
    linking.insert(
        user.to_owned(),
        ActiveLink {
            network,
            id,
            tx,
            abort: None,
        },
    );
    Ok(id)
}

fn attach_task(st: &State, user: &str, id: Uuid, handle: &tokio::task::JoinHandle<()>) {
    let mut linking = st.linking.lock().unwrap();
    if let Some(session) = linking.get_mut(user)
        && session.id == id
    {
        session.abort = Some(handle.abort_handle());
    } else {
        // Cancelled between spawning and recording the handle.
        handle.abort();
    }
}

fn finish_session(st: &State, user: &str, id: Uuid) {
    let mut linking = st.linking.lock().unwrap();
    if linking.get(user).is_some_and(|session| session.id == id) {
        linking.remove(user);
    }
}

async fn connect(
    st: &Arc<State>,
    user: &str,
    parent: Uuid,
    network: Option<&'static str>,
    arg: Option<String>,
) -> Result<String, crate::Error> {
    let Some(network) = network else {
        return Ok("Which service would you like to connect? Send:\n\
             • connect whatsapp +<your number>\n\
             • connect gmessages"
            .to_owned());
    };

    let (flow, seed_phone) = match network {
        "whatsapp" => {
            let phone = match arg {
                None => None,
                Some(raw) => match normalize_phone(&raw) {
                    Ok(phone) => Some(phone),
                    Err(e) => return Ok(e),
                },
            };
            (Some("phone".to_owned()), phone)
        }
        "gmessages" => {
            let flow = match arg.as_deref() {
                None | Some("") | Some("google") | Some("cookie") | Some("cookies")
                | Some("account") => "google",
                Some("qr") => {
                    return Ok(
                        "Google has retired QR pairing for Google Messages. Send “connect gmessages” \
                         to link with your Google account instead."
                            .to_owned(),
                    );
                }
                Some(other)
                    if other
                        .chars()
                        .all(|c| c.is_ascii_digit() || "+-().".contains(c)) =>
                {
                    return Ok(
                        "Google Messages doesn't need a phone number: it pairs with the Google \
                         account signed in to the Google Messages app on your Android phone. \
                         Send “connect gmessages” to link with your Google account."
                            .to_owned(),
                    );
                }
                Some(other) => {
                    return Ok(format!(
                        "I don't know the Google Messages login {other:?}. Send “connect gmessages” \
                         to link with your Google account."
                    ));
                }
            };
            (Some(flow.to_owned()), None)
        }
        _ => unreachable!(),
    };

    if let Some(notice) = active_notice(st, user) {
        return Ok(notice);
    }

    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let id = match install_session(st, user, network, tx) {
        Ok(id) => id,
        Err(notice) => return Ok(notice),
    };
    let job = Job {
        user: user.to_owned(),
        network,
        flow,
        seed_phone,
        parent,
        id,
    };
    let task_st = st.clone();
    let handle = tokio::spawn(async move {
        run_link(task_st, job, rx).await;
    });
    attach_task(st, user, id, &handle);
    Ok(String::new())
}

async fn run_link(st: Arc<State>, job: Job, rx: UnboundedReceiver<String>) {
    let result = tokio::time::timeout(LINK_TIMEOUT, drive_link(&st, &job, rx)).await;
    let text = match result {
        Ok(Ok(text)) => text,
        Ok(Err(LinkError::Message(text))) => text,
        Ok(Err(LinkError::Internal(e))) => {
            tracing::warn!(user = %job.user, network = job.network, "link failed: {e}");
            format!(
                "Couldn't connect {}: {e}\nSend “connect {}” to try again.",
                network_label(job.network),
                job.network
            )
        }
        Err(_) => {
            tracing::warn!(user = %job.user, network = job.network, "link timed out");
            format!(
                "The {} connection timed out. Send “connect {}” to get a new code.",
                network_label(job.network),
                job.network
            )
        }
    };
    finish_session(&st, &job.user, job.id);
    if let Err(e) = reply(&st, job.parent, &text).await {
        tracing::error!(user = %job.user, "setup reply failed: {e}");
    }
}

enum LinkError {
    /// Already phrased for the user.
    Message(String),
    Internal(crate::Error),
}

impl From<crate::Error> for LinkError {
    fn from(value: crate::Error) -> Self {
        Self::Internal(value)
    }
}

fn msg(text: impl Into<String>) -> LinkError {
    LinkError::Message(text.into())
}

struct Job {
    user: String,
    network: &'static str,
    flow: Option<String>,
    seed_phone: Option<String>,
    parent: Uuid,
    id: Uuid,
}

/// Runtime state carried while stepping through one mautrix login.
struct Driving<'a> {
    st: &'a State,
    job: &'a Job,
    rx: UnboundedReceiver<String>,
    phone: Option<String>,
    shown: Option<String>,
}

async fn drive_link(
    st: &State,
    job: &Job,
    rx: UnboundedReceiver<String>,
) -> Result<String, LinkError> {
    let p = prov_for(st, &job.user, job.network).await?;
    let live = clear_dead_logins(&p, &job.user, job.network).await?;
    if !live.is_empty() {
        return Err(msg(format!(
            "{} is already connected ({}). Send “disconnect {}” first to switch accounts.",
            network_label(job.network),
            live[0].name,
            job.network
        )));
    }

    let flow = resolve_flow(&p, job).await?;
    let mut step = p.start(&flow).await?;

    let mut driving = Driving {
        st,
        job,
        rx,
        phone: job.seed_phone.clone(),
        shown: None,
    };

    loop {
        let kind = step["type"].as_str().unwrap_or_default();
        match kind {
            "complete" => {
                tracing::info!(user = %job.user, network = job.network, "account linked");
                return Ok(completed_message(job, driving.phone.as_deref()));
            }
            "user_input" => {
                let body = collect_user_input(&mut driving, &step).await?;
                step = p.submit(&step, body).await?;
            }
            "cookies" => {
                let body = collect_cookies(&mut driving, &step).await?;
                step = p.submit(&step, body).await?;
            }
            "display_and_wait" => {
                let fingerprint = serde_json::to_string(&step["display_and_wait"])
                    .unwrap_or_else(|_| step["display_and_wait"].to_string());
                if driving.shown.as_deref() != Some(fingerprint.as_str()) {
                    show_display(&mut driving, &step).await?;
                    driving.shown = Some(fingerprint);
                }
                step = p.submit(&step, json!({})).await?;
            }
            other => {
                return Err(msg(format!(
                    "{} asked for a login step I don't understand ({other:?}). \
                     Update the bridge or use “connect {} <flow>” from the CLI.",
                    network_label(job.network),
                    job.network
                )));
            }
        }
    }
}

fn completed_message(job: &Job, phone: Option<&str>) -> String {
    match job.network {
        "whatsapp" => match phone {
            Some(phone) => format!(
                "✅ WhatsApp connected ({}). Your chats will show up in Bens Chat over the next minute or two, each with its last few messages.",
                describe_phone(phone)
            ),
            None => "✅ WhatsApp connected. Your chats will show up in Bens Chat over the next minute or two, each with its last few messages.".to_owned(),
        },
        _ => "✅ Google Messages connected. Your chats will show up in Bens Chat over the next minute or two, each with its last few messages.".to_owned(),
    }
}

async fn resolve_flow(p: &Provision, job: &Job) -> Result<String, LinkError> {
    let offered = p.flows().await?;
    match job.flow.as_deref() {
        Some(requested) if offered.iter().any(|f| f == requested) => Ok(requested.to_owned()),
        Some(requested) => Err(msg(format!(
            "{} doesn't offer the {requested:?} login. Available: {}.",
            network_label(job.network),
            if offered.is_empty() {
                "(none)".to_owned()
            } else {
                offered.join(", ")
            }
        ))),
        None => offered.first().cloned().ok_or_else(|| {
            msg(format!(
                "{} offers no login flows.",
                network_label(job.network)
            ))
        }),
    }
}

/// Discard acknowledgements that arrived while a display step was waiting,
/// so they aren't mistaken for the answer to the next question.
fn drain_pending(rx: &mut UnboundedReceiver<String>) {
    while rx.try_recv().is_ok() {}
}

async fn next_answer(driving: &mut Driving<'_>) -> Result<String, LinkError> {
    match driving.rx.recv().await {
        Some(text) => Ok(text),
        None => Err(msg(
            "The connection was cancelled. Send “connect …” to start again.",
        )),
    }
}

#[derive(Debug, Clone)]
struct Field {
    id: String,
    label: String,
    required: bool,
}

fn fields(node: &Value) -> Vec<Field> {
    let mut fields: Vec<Field> = node["fields"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|f| {
            let id = f["id"].as_str()?.trim();
            if id.is_empty() {
                return None;
            }
            let description = f["description"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let name = f["name"].as_str().map(str::trim).filter(|s| !s.is_empty());
            let label = match (description, name) {
                (Some(d), Some(n)) if !d.eq_ignore_ascii_case(n) => format!("{d} ({n})"),
                (Some(d), _) => d.to_owned(),
                (None, Some(n)) => n.to_owned(),
                (None, None) => id.to_owned(),
            };
            Some(Field {
                id: id.to_owned(),
                label,
                required: f["required"].as_bool().unwrap_or(false),
            })
        })
        .collect();
    if !fields.iter().any(|f| f.required) {
        for field in &mut fields {
            field.required = true;
        }
    }
    fields
}

/// Ask for every field of a mautrix `user_input` step. Known seeded values
/// (the WhatsApp number given in the command) are reused silently.
async fn collect_user_input(driving: &mut Driving<'_>, step: &Value) -> Result<Value, LinkError> {
    let fs = fields(&step["user_input"]);
    if fs.is_empty() {
        return Err(msg(format!(
            "The login asked for information but didn't say which fields: {step}"
        )));
    }
    drain_pending(&mut driving.rx);
    let mut out = serde_json::Map::new();
    for field in fs {
        if field.id == "phone_number"
            && let Some(phone) = &driving.phone
        {
            out.insert(field.id.clone(), Value::String(phone.clone()));
            continue;
        }
        let prompt = prompt_for_field(driving.job.network, &field);
        reply(driving.st, driving.job.parent, &prompt).await?;
        loop {
            let raw = next_answer(driving).await?;
            let value = raw.trim();
            if value.is_empty() && field.required {
                reply(
                    driving.st,
                    driving.job.parent,
                    "That can't be empty — please send it again, or “cancel”.",
                )
                .await?;
                continue;
            }
            let value = if field.id == "phone_number" {
                match normalize_phone(value) {
                    Ok(phone) => {
                        driving.phone = Some(phone.clone());
                        phone
                    }
                    Err(e) => {
                        reply(
                            driving.st,
                            driving.job.parent,
                            &format!("{e}\nTry again, or send “cancel”."),
                        )
                        .await?;
                        continue;
                    }
                }
            } else {
                value.to_owned()
            };
            out.insert(field.id.clone(), Value::String(value));
            break;
        }
    }
    Ok(Value::Object(out))
}

fn prompt_for_field(network: &str, field: &Field) -> String {
    match (network, field.id.as_str()) {
        ("whatsapp", "phone_number") => {
            "Send your WhatsApp number with the country code, e.g. +1 555 010 0100.\n\
             (It must include + and your country code. Send “cancel” to stop.)"
                .to_owned()
        }
        _ => format!("Please send your {} (send “cancel” to stop).", field.label),
    }
}

/// Gather a mautrix `cookies` step. Whole browser Cookie-header strings are
/// parsed at once; a missing field can also be sent as `NAME=VALUE`, or on
/// its own when it is the only thing still needed.
async fn collect_cookies(driving: &mut Driving<'_>, step: &Value) -> Result<Value, LinkError> {
    let fs = fields(&step["cookies"]);
    if fs.is_empty() {
        return Err(msg(format!(
            "The login asked for cookies but didn't list any fields: {step}"
        )));
    }
    drain_pending(&mut driving.rx);
    let mut values: HashMap<String, String> = HashMap::new();
    let mut introduced = false;

    loop {
        let missing: Vec<&Field> = fs
            .iter()
            .filter(|f| f.required && !values.contains_key(&f.id.to_ascii_lowercase()))
            .collect();
        if missing.is_empty() {
            break;
        }
        let names = missing
            .iter()
            .map(|f| f.id.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let prompt = if !introduced {
            introduced = true;
            let instructions = step["instructions"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| format!("{s}\n\n"))
                .unwrap_or_default();
            format!(
                "{}⚠️ These Google cookies grant access like your signed-in browser session. Only paste them in a 1:1 chat with me.\n\n\
                 Get them from a computer:\n\
                 1. Open a private/incognito window and sign in to https://accounts.google.com/AccountChooser?continue=https://messages.google.com/web/config with the same Google account used in Messages on your phone. Don't navigate elsewhere in that window.\n\
                 2. Open Developer Tools → Network, reload if needed, select the “config” request, and right-click → Copy → Copy as cURL (bash).\n\
                 3. Paste the whole cURL command here, or paste just the Cookie header.\n\n\
                 Needed cookies: {names}. Send “cancel” to stop.",
                instructions
            )
        } else {
            format!(
                "Still needed: {names}.\nPaste the remaining cookie values as NAME=VALUE; NAME=VALUE, or send “cancel”."
            )
        };
        reply(driving.st, driving.job.parent, &prompt).await?;

        let raw = next_answer(driving).await?;
        let parsed = parse_cookie_header(&raw, &fs);
        let found_any = !parsed.is_empty();
        let mut progressed = false;
        for (key, value) in parsed {
            if values.get(&key).map(String::as_str) != Some(value.as_str()) {
                values.insert(key, value);
                progressed = true;
            }
        }
        if !progressed && !found_any {
            // Let a lone answer stand for the single field still needed.
            if missing.len() == 1 && !raw.trim().contains('=') && !raw.trim().is_empty() {
                let field = missing[0];
                values.insert(field.id.to_ascii_lowercase(), raw.trim().to_owned());
            } else {
                reply(
                    driving.st,
                    driving.job.parent,
                    &format!(
                        "I couldn't find any of those cookies in that message. Send them as NAME=VALUE, separated by semicolons or new lines. Still needed: {names}."
                    ),
                )
                .await?;
            }
        }
    }

    // Hand mautrix only fields it declared, under their exact names.
    let mut out = serde_json::Map::new();
    for field in &fs {
        if let Some(value) = values.get(&field.id.to_ascii_lowercase())
            && !value.is_empty()
        {
            out.insert(field.id.clone(), Value::String(value.clone()));
        }
    }
    Ok(Value::Object(out))
}

/// Recognised cookies in a pasted header/blob, keyed lowercase by field id.
fn parse_cookie_header(input: &str, fs: &[Field]) -> HashMap<String, String> {
    let known: HashMap<String, &Field> =
        fs.iter().map(|f| (f.id.to_ascii_lowercase(), f)).collect();
    let mut out = HashMap::new();

    fn collect(
        v: &serde_json::Value,
        known: &HashMap<String, &Field>,
        out: &mut HashMap<String, String>,
    ) {
        match v {
            serde_json::Value::Object(map) => {
                for (k, val) in map {
                    let k = k.trim_start_matches('.').to_ascii_lowercase();
                    if known.contains_key(&k) {
                        if let Some(val) = val.as_str().filter(|v| !v.is_empty()) {
                            out.insert(k, val.to_owned());
                        }
                    } else {
                        collect(val, known, out);
                    }
                }
            }
            serde_json::Value::Array(items) => {
                for item in items {
                    collect(item, known, out);
                }
            }
            _ => {}
        }
    }
    if let Ok(json) = serde_json::from_str::<serde_json::Value>(input.trim()) {
        collect(&json, &known, &mut out);
        if !out.is_empty() {
            return out;
        }
    }

    // A browser "Copy as cURL" export wraps the Cookie header in shell
    // quoting (-H 'cookie: ...' or -b '...'). Pull out those header bodies
    // first. Plain Cookie headers need no extraction and are parsed below.
    let mut headers = Vec::new();
    let needles: [&[u8]; 3] = [b"cookie:", b"--cookie ", b"-b "];
    let bytes = input.as_bytes();
    let is_curl = input.trim_start().starts_with("curl ");
    for needle in needles.iter().filter(|_| is_curl) {
        let mut pos = 0usize;
        while pos + needle.len() <= bytes.len() {
            if !bytes[pos..pos + needle.len()].eq_ignore_ascii_case(needle) {
                pos += 1;
                continue;
            }
            let mut start = pos + needle.len();
            while start < bytes.len() && bytes[start].is_ascii_whitespace() {
                start += 1;
            }
            if start < bytes.len() && matches!(bytes[start], b'\'' | b'"') {
                start += 1;
            }
            let mut end = start;
            while end < bytes.len() && !matches!(bytes[end], b'\'' | b'"' | b'\n' | b'\r') {
                end += 1;
            }
            if end > start {
                headers.push(&input[start..end]);
            }
            pos = end.max(pos + needle.len());
        }
    }
    let owned;
    let blob = if headers.is_empty() {
        input
    } else {
        owned = headers.join("; ");
        &owned
    };

    for part in blob.split([';', '\n']) {
        let mut part = part.trim();
        if part.len() >= 7 && part[..7].eq_ignore_ascii_case("cookie:") {
            part = part[7..].trim_start();
        }
        let Some((name, value)) = part.split_once('=') else {
            continue;
        };
        let name = name.trim().trim_matches(['\'', '"']).to_ascii_lowercase();
        if known.contains_key(&name) {
            let value = value
                .trim()
                .trim_end_matches('\\')
                .trim_matches(['\'', '"']);
            if !value.is_empty() {
                out.insert(name, value.to_owned());
            }
        }
    }
    out
}

/// Turn a mautrix `display_and_wait` step into a chat message (plus a QR
/// image where possible) and then block in `submit` until the phone confirms.
async fn show_display(driving: &mut Driving<'_>, step: &Value) -> Result<(), LinkError> {
    let d = &step["display_and_wait"];
    let kind = d["type"].as_str().unwrap_or_default();
    let data = d["data"].as_str().unwrap_or_default();
    let instructions = step["instructions"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    match kind {
        "qr" => {
            let mut text = String::new();
            if let Some(i) = instructions {
                text.push_str(i);
                text.push_str("\n\n");
            }
            text.push_str(
                "On your Android phone: open Google Messages → tap your profile picture → Device pairing → Pair a device, then scan the QR code I just sent.",
            );
            if !data.is_empty() {
                match send_qr(driving.st, driving.job.parent, data).await {
                    Ok(()) => {
                        reply(driving.st, driving.job.parent, &text).await?;
                    }
                    Err(e) => {
                        tracing::warn!("couldn't upload QR image: {e}");
                        text.push_str(
                            "\n\n(As an image it couldn't be posted, so here it is as text:)",
                        );
                        text.push('\n');
                        text.push_str(&qr_unicode(data));
                        reply(driving.st, driving.job.parent, &text).await?;
                    }
                }
            } else {
                reply(driving.st, driving.job.parent, &text).await?;
            }
        }
        "emoji" => {
            let mut text = format!(
                "Confirmation emoji: {data}\nOn your phone, choose the matching emoji in Google Messages to approve the link. I'll wait here — no need to send anything back (send “cancel” to stop)."
            );
            if let Some(img) = d["image_url"].as_str().filter(|s| !s.is_empty()) {
                text.push_str(&format!("\nReference: {img}"));
            }
            if let Some(i) = instructions {
                text.push_str(&format!("\n\n{i}"));
            }
            reply(driving.st, driving.job.parent, &text).await?;
        }
        "code" => {
            let text = match (driving.job.network, driving.phone.as_deref()) {
                ("whatsapp", Some(phone)) => code_message(data, phone),
                _ => {
                    let mut text = format!(
                        "{} pairing code: {data}\nEnter it on your phone.",
                        network_label(driving.job.network)
                    );
                    if let Some(i) = instructions {
                        text.push_str(&format!("\n\n{i}"));
                    }
                    text.push_str("\nWrong request? Send “cancel”.");
                    text
                }
            };
            reply(driving.st, driving.job.parent, &text).await?;
        }
        other => {
            let mut text = format!("{} login: {other}", network_label(driving.job.network));
            if let Some(i) = instructions {
                text.push_str(&format!("\n{i}"));
            }
            if !data.is_empty() {
                text.push_str(&format!("\n{data}"));
            }
            if let Some(img) = d["image_url"].as_str().filter(|s| !s.is_empty()) {
                text.push_str(&format!("\n{img}"));
            }
            text.push_str("\nI'll wait for your phone to confirm (send “cancel” to stop).");
            reply(driving.st, driving.job.parent, &text).await?;
        }
    }
    Ok(())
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

/// Render QR modules as compact SVG (safe for an <img> and sharp when scaled).
pub fn qr_svg(data: &str) -> Result<String, crate::Error> {
    let code = qrcode::QrCode::new(data.as_bytes())?;
    let width = code.width();
    let colors = code.to_colors();
    let quiet = 4;
    let size = width + quiet * 2;
    let mut path = String::new();
    for y in 0..width {
        let mut x = 0;
        while x < width {
            if colors[y * width + x] == qrcode::Color::Dark {
                let start = x;
                while x < width && colors[y * width + x] == qrcode::Color::Dark {
                    x += 1;
                }
                let w = x - start;
                let px = start + quiet;
                let py = y + quiet;
                path.push_str(&format!("M{px} {py}h{w}v1h-{w}z"));
            } else {
                x += 1;
            }
        }
    }
    Ok(format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {size} {size}" width="{size}" height="{size}" shape-rendering="crispEdges"><rect width="{size}" height="{size}" fill="#fff"/><path fill="#000" d="{path}"/></svg>"##
    ))
}

/// Generate, upload and post a QR image to the setup chat. Falls back to the
/// caller's textual QR if uploading isn't possible (e.g. MinIO unreachable).
async fn send_qr(st: &State, chat_id: Uuid, data: &str) -> Result<(), crate::Error> {
    let svg = qr_svg(data)?;
    let key = st
        .bc
        .upload_image(chat_id, "svg", "image/svg+xml", svg.into_bytes())
        .await?;
    st.bc.send(Some(chat_id), json!({"url": key})).await?;
    Ok(())
}

/// Large-block Unicode QR, for terminals or when image upload fails.
pub fn qr_unicode(data: &str) -> String {
    match qrcode::QrCode::new(data.as_bytes()) {
        Ok(code) => code
            .render::<qrcode::render::unicode::Dense1x2>()
            .dark_color(qrcode::render::unicode::Dense1x2::Light)
            .light_color(qrcode::render::unicode::Dense1x2::Dark)
            .quiet_zone(true)
            .build(),
        Err(e) => format!("(couldn't render QR: {e}) data: {data}"),
    }
}

/// Ask for the connected services (`network` None = both). One failing
/// provider doesn't hide the other provider's status.
async fn status(
    st: &State,
    user: &str,
    network: Option<&'static str>,
) -> Result<String, crate::Error> {
    if let Some(net) = network {
        return status_one(st, user, net).await;
    }
    let mut lines = Vec::new();
    for net in NETWORKS {
        match status_one(st, user, net).await {
            Ok(text) => lines.push(text),
            Err(e) => lines.push(format!("{} status unavailable: {e}", network_label(net))),
        }
    }
    Ok(lines.join("\n"))
}

async fn status_one(st: &State, user: &str, network: &'static str) -> Result<String, crate::Error> {
    if st
        .linking
        .lock()
        .unwrap()
        .get(user)
        .is_some_and(|s| s.network == network)
    {
        return Ok(format!(
            "Connecting {}… follow the instructions I sent (or send “cancel”).",
            network_label(network)
        ));
    }
    let logins = prov_for(st, user, network).await?.logins().await?;
    Ok(if logins.is_empty() {
        format!(
            "{} isn't connected. Send: {}",
            network_label(network),
            match network {
                "whatsapp" => "connect whatsapp +<your number>",
                _ => "connect gmessages",
            }
        )
    } else {
        let list: Vec<String> = logins
            .iter()
            .map(|l| format!("{} ({})", l.name, l.state.to_lowercase().replace('_', " ")))
            .collect();
        format!("{} connected: {}", network_label(network), list.join(", "))
    })
}

async fn disconnect(
    st: &State,
    user: &str,
    network: Option<&'static str>,
) -> Result<String, crate::Error> {
    let Some(network) = network else {
        return Ok(
            "Which service should I disconnect: “disconnect whatsapp” or “disconnect gmessages”? Please be sure — existing chats stay, but no new messages will arrive."
                .to_owned(),
        );
    };
    if let Some(notice) = active_notice(st, user) {
        return Ok(format!(
            "{notice}\nOr wait for it to finish before disconnecting."
        ));
    }
    let p = prov_for(st, user, network).await?;
    let logins = p.logins().await?;
    if logins.is_empty() {
        return Ok(format!("{} isn't connected.", network_label(network)));
    }
    for l in &logins {
        p.logout(&l.id).await?;
        tracing::info!(user, network, login = l.id, "logged out");
    }
    let names: Vec<&str> = logins.iter().map(|l| l.name.as_str()).collect();
    Ok(format!(
        "Disconnected {} ({}). Your existing chats stay, but no new messages will arrive.",
        network_label(network),
        names.join(", ")
    ))
}

/// Stop a pending login. Aborting the task also drops its open request to
/// mautrix, which cancels the pairing/QR session.
async fn cancel(st: &State, user: &str, network: Option<&'static str>) -> String {
    let removed = {
        let mut linking = st.linking.lock().unwrap();
        match linking.get(user) {
            Some(session) if network.is_none_or(|want| want == session.network) => {
                linking.remove(user)
            }
            _ => None,
        }
    };
    match removed {
        Some(session) => {
            if let Some(handle) = session.abort {
                handle.abort();
            }
            tracing::info!(user, network = session.network, "link cancelled");
            format!(
                "Cancelled the {} connection. Any code or QR code I sent won't work any more; send “connect {}” to start again.",
                network_label(session.network),
                session.network
            )
        }
        None => match network {
            Some(net) => format!(
                "There's no {} connection waiting to be cancelled.",
                network_label(net)
            ),
            None => "There's no connection waiting to be cancelled.".to_owned(),
        },
    }
}

/// A login the network has ended (device removed, credentials revoked).
/// mautrix keeps listing it, but it can't come back.
fn is_dead(state: &str) -> bool {
    matches!(state, "BAD_CREDENTIALS" | "LOGGED_OUT")
}

/// Log out dead logins so relinking isn't refused as "already connected";
/// returns the logins still alive.
async fn clear_dead_logins(
    p: &Provision,
    user: &str,
    network: &str,
) -> Result<Vec<Login>, crate::Error> {
    let (dead, live): (Vec<_>, Vec<_>) = p
        .logins()
        .await?
        .into_iter()
        .partition(|l| is_dead(&l.state));
    for l in &dead {
        p.logout(&l.id).await?;
        tracing::info!(
            user,
            network,
            login = l.id,
            state = l.state,
            "cleared dead login"
        );
    }
    Ok(live)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_commands() {
        assert_eq!(parse("help"), Some(Command::Help));
        assert_eq!(parse(" /HELP "), Some(Command::Help));
        assert_eq!(
            parse("connect whatsapp +1 613 873 0371"),
            Some(Command::Connect {
                network: Some("whatsapp"),
                arg: Some("+16138730371".into())
            })
        );
        assert_eq!(
            parse("Connect WhatsApp"),
            Some(Command::Connect {
                network: Some("whatsapp"),
                arg: None
            })
        );
        assert_eq!(
            parse("link wa 0025110245878"),
            Some(Command::Connect {
                network: Some("whatsapp"),
                arg: Some("0025110245878".into())
            })
        );
        assert_eq!(
            parse("connect gmessages"),
            Some(Command::Connect {
                network: Some("gmessages"),
                arg: None
            })
        );
        assert_eq!(
            parse("connect google qr"),
            Some(Command::Connect {
                network: Some("gmessages"),
                arg: Some("qr".into())
            })
        );
        assert_eq!(
            parse("connect"),
            Some(Command::Connect {
                network: None,
                arg: None
            })
        );
        assert_eq!(
            parse("disconnect whatsapp"),
            Some(Command::Disconnect(Some("whatsapp")))
        );
        assert_eq!(
            parse("disconnect gmessages"),
            Some(Command::Disconnect(Some("gmessages")))
        );
        assert_eq!(parse("Cancel"), Some(Command::Cancel(None)));
        assert_eq!(
            parse("cancel gmessages"),
            Some(Command::Cancel(Some("gmessages")))
        );
        assert_eq!(
            parse("whatsapp status"),
            Some(Command::Status(Some("whatsapp")))
        );
        assert_eq!(
            parse("gmessages status"),
            Some(Command::Status(Some("gmessages")))
        );
        assert_eq!(parse("status"), Some(Command::Status(None)));
        assert_eq!(parse("hey, can you help me?"), None);
        assert_eq!(parse(""), None);
    }

    #[test]
    fn phones() {
        for raw in ["+1 (555) 010-0100", "+1(555)123-4567", "4915112345678"] {
            let digits: String = raw.chars().filter(char::is_ascii_digit).collect();
            assert_eq!(
                normalize_phone(raw).as_deref(),
                Ok(format!("+{digits}").as_str())
            );
        }
        assert!(normalize_phone("+123").is_err());
        assert!(normalize_phone("+1 555 abc 4567").is_err());
        assert!(normalize_phone("+123456789012345678901234").is_err());
        assert!(normalize_phone("+800 1234 5678").is_err());
        assert_eq!(describe_phone("+14107397474"), "+1 4107397474 (US/Canada)");
    }

    #[test]
    fn cookie_blobs() {
        let fs = fields(&json!({"fields": [
            {"id": "SID", "required": true},
            {"id": "__Secure-1PSID", "required": false},
            {"id": "HSID", "required": true}
        ]}));
        let parsed = parse_cookie_header(
            "Cookie: SID=abc=def; __Secure-1PSID=xyz; HSID = \"012\"",
            &fs,
        );
        assert_eq!(parsed.get("sid").map(String::as_str), Some("abc=def"));
        assert_eq!(
            parsed.get("__secure-1psid").map(String::as_str),
            Some("xyz")
        );
        assert_eq!(parsed.get("hsid").map(String::as_str), Some("012"));

        let parsed = parse_cookie_header("SID=a\nUNRELATED=x\nHSID=b", &fs);
        assert_eq!(parsed.keys().count(), 2);
        assert!(!parsed.contains_key("unrelated"));

        let curl = r#"curl 'https://messages.google.com/web/config?hl=en' \
            -H 'accept: */*' \
            -H 'cookie: NID=skip; SID=curl=val; HSID=h2' --compressed"#;
        let parsed = parse_cookie_header(curl, &fs);
        assert_eq!(parsed.get("sid").map(String::as_str), Some("curl=val"));
        assert_eq!(parsed.get("hsid").map(String::as_str), Some("h2"));

        let parsed = parse_cookie_header(
            r#"{"SID": "json1", ".google.com": {"HSID": "json2"}, "NID": "skip"}"#,
            &fs,
        );
        assert_eq!(parsed.get("sid").map(String::as_str), Some("json1"));
        assert_eq!(parsed.get("hsid").map(String::as_str), Some("json2"));
    }

    #[test]
    fn field_defaults_and_labels() {
        let fs = fields(&json!({"fields": [
            {"id": "phone_number", "name": "Phone number"},
            {"id": "other", "description": "Something else", "required": false}
        ]}));
        assert_eq!(fs.len(), 2);
        // No required flags at all: conservative default is required.
        assert!(fs.iter().all(|f| f.required));
        assert_eq!(fs[0].label, "Phone number");

        let fs = fields(&json!({"fields": [
            {"id": "a", "required": true},
            {"id": "b", "required": false}
        ]}));
        assert!(fs[0].required);
        assert!(!fs[1].required);
    }

    #[test]
    fn qr_rendering() {
        let svg = qr_svg("hello").unwrap();
        assert!(svg.starts_with("<svg "));
        assert!(svg.contains("<path "));
        assert!(svg.contains("viewBox="));
        assert!(svg.contains("fill=\"#fff\""));
        assert!(svg.contains("shape-rendering=\"crispEdges\""));
        assert!(!qr_unicode("hello").is_empty());
    }
}
