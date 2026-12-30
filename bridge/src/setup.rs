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
//!
//! The login engine (`drive_link`) doesn't post anything itself: it emits
//! `LinkEvent`s to the job's `Sink`. The chat sink posts them to Bens Chat
//! (the flow above); the web sink (`web`, the setup website) only keeps the
//! latest state, which every login records in `Links` either way, so the
//! site can also pick up a login started in the chat.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bens_chat_shared::Message;
use serde::Serialize;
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
    /// Latest step, for the setup website.
    state: LinkState,
}

/// Where a login is, as the setup website shows it (`GET /api/link/state`).
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum LinkState {
    /// Started; no code yet (or waiting on something the site doesn't show).
    Waiting,
    /// Pairing code to type on the phone. `phone` is `+digits`,
    /// `phone_label` as `describe_phone` (`+1 4107397474 (US/Canada)`).
    Code {
        code: String,
        phone: String,
        phone_label: String,
    },
    /// Google Messages: run `script` in the signed-in browser and send back
    /// what it copies (`Links::answer_check`).
    Check {
        script: String,
    },
    /// Google Messages: tap this emoji on the phone.
    Emoji {
        emoji: String,
    },
    Done {
        message: String,
    },
    Failed {
        message: String,
    },
}

/// What the login engine has to tell the user. `text` is the chat wording.
#[derive(Debug)]
pub(crate) enum LinkEvent {
    /// A question, hint or instructions (only the chat can answer questions).
    Prompt(String),
    Code {
        code: String,
        phone: Option<String>,
        text: String,
    },
    Qr {
        data: String,
        text: String,
    },
    /// Google's browser check (website only).
    Check {
        script: String,
    },
    /// The emoji to pick on the phone.
    Emoji {
        emoji: String,
        text: String,
    },
    Done(String),
    /// `message` is the short form for the website (no chat commands).
    Failed {
        text: String,
        message: String,
    },
}

impl LinkEvent {
    fn is_terminal(&self) -> bool {
        matches!(self, Self::Done(_) | Self::Failed { .. })
    }
}

/// The state after `ev`. Prompts and QR codes don't change what the site
/// shows (neither login the site offers has them).
fn next_state(cur: &LinkState, ev: &LinkEvent) -> LinkState {
    match ev {
        LinkEvent::Prompt(_) | LinkEvent::Qr { .. } => cur.clone(),
        LinkEvent::Code { code, phone, .. } => {
            let phone = phone.clone().unwrap_or_default();
            LinkState::Code {
                code: code.clone(),
                phone_label: describe_phone(&phone),
                phone,
            }
        }
        LinkEvent::Check { script } => LinkState::Check {
            script: script.clone(),
        },
        LinkEvent::Emoji { emoji, .. } => LinkState::Emoji {
            emoji: emoji.clone(),
        },
        LinkEvent::Done(text) => LinkState::Done {
            message: text.clone(),
        },
        LinkEvent::Failed { message, .. } => LinkState::Failed {
            message: message.clone(),
        },
    }
}

/// Where a login's events go.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Sink {
    /// Post them in this Bens Chat chat (the `msg_bot` setup chat).
    Chat(Uuid),
    /// Only record them; the setup website polls `Links::view`.
    Web,
}

/// How long the site can still read how a finished login ended.
const FINISHED_TTL: Duration = Duration::from_secs(30 * 60);

struct Finished {
    at: Instant,
    network: &'static str,
    state: LinkState,
}

/// Logins in progress per Bens Chat user, plus how recent ones ended (the
/// task and its `ActiveLink` are gone by the time the page polls again).
#[derive(Default)]
pub struct Links {
    active: HashMap<String, ActiveLink>,
    finished: HashMap<String, Finished>,
}

impl Links {
    pub fn active_network(&self, user: &str) -> Option<&'static str> {
        self.active.get(user).map(|s| s.network)
    }

    /// Err: the network of the login already running for `user`.
    fn install(
        &mut self,
        user: &str,
        network: &'static str,
        tx: UnboundedSender<String>,
    ) -> Result<Uuid, &'static str> {
        if let Some(session) = self.active.get(user) {
            return Err(session.network);
        }
        self.finished.remove(user);
        let id = Uuid::new_v4();
        self.active.insert(
            user.to_owned(),
            ActiveLink {
                network,
                id,
                tx,
                abort: None,
                state: LinkState::Waiting,
            },
        );
        Ok(id)
    }

    /// Apply `ev` from login `id`; a terminal event ends the login. Events
    /// from a login that was cancelled or replaced are ignored.
    fn record(&mut self, user: &str, id: Uuid, ev: &LinkEvent, now: Instant) {
        let Some(session) = self.active.get_mut(user).filter(|s| s.id == id) else {
            return;
        };
        let next = next_state(&session.state, ev);
        if !ev.is_terminal() {
            session.state = next;
            return;
        }
        let network = session.network;
        self.active.remove(user);
        self.finished
            .retain(|_, f| now.duration_since(f.at) < FINISHED_TTL);
        self.finished.insert(
            user.to_owned(),
            Finished {
                at: now,
                network,
                state: next,
            },
        );
    }

    /// Remove `user`'s login if it matches `network` (None = any).
    fn take(&mut self, user: &str, network: Option<&'static str>) -> Option<ActiveLink> {
        match self.active.get(user) {
            Some(s) if network.is_none_or(|want| want == s.network) => self.active.remove(user),
            _ => None,
        }
    }

    /// The running login's state, else how the last one ended (if recent).
    pub fn view(&self, user: &str, now: Instant) -> Option<(&'static str, LinkState)> {
        if let Some(s) = self.active.get(user) {
            return Some((s.network, s.state.clone()));
        }
        self.finished
            .get(user)
            .filter(|f| now.duration_since(f.at) < FINISHED_TTL)
            .map(|f| (f.network, f.state.clone()))
    }

    /// Hand a (valid, see `parse_check`) check result to `user`'s login.
    /// False if it isn't waiting for one.
    pub(crate) fn answer_check(&mut self, user: &str, token: String) -> bool {
        let Some(session) = self
            .active
            .get_mut(user)
            .filter(|s| matches!(s.state, LinkState::Check { .. }))
        else {
            return false;
        };
        if session.tx.send(token).is_err() {
            return false;
        }
        session.state = LinkState::Waiting;
        true
    }

    fn forget(&mut self, user: &str) {
        self.finished.remove(user);
    }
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
        .active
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

/// The user's puppet is created and mapped here (`ensure_puppet`), before
/// any login, so `portal.rs` recognises the invites that follow a link.
pub(crate) async fn prov_for(
    st: &State,
    user: &str,
    network: &str,
) -> Result<Provision, crate::Error> {
    let puppet = ensure_puppet(st, user).await?;
    Provision::new(st, network, &puppet)
}

fn busy_notice(network: &str) -> String {
    format!(
        "You're already connecting {} — follow the instructions I sent, or send “cancel” first.",
        network_label(network)
    )
}

/// Whether `user` already has a login in progress; if so describes it.
fn active_notice(st: &State, user: &str) -> Option<String> {
    st.linking
        .lock()
        .unwrap()
        .active_network(user)
        .map(busy_notice)
}

fn attach_task(st: &State, user: &str, id: Uuid, handle: &tokio::task::JoinHandle<()>) {
    let mut linking = st.linking.lock().unwrap();
    if let Some(session) = linking.active.get_mut(user)
        && session.id == id
    {
        session.abort = Some(handle.abort_handle());
    } else {
        // Cancelled between spawning and recording the handle.
        handle.abort();
    }
}

/// Answers known before the login starts, so they aren't asked for. No
/// `Debug`: cookies must not end up in a log line.
#[derive(Default)]
pub(crate) struct Seed {
    pub phone: Option<String>,
    /// What the user pasted on the setup website (cURL command or Cookie
    /// header); passed to mautrix and dropped with the job.
    pub cookies: Option<String>,
}

/// Start a login task for `user`. Err: the network of a login that is
/// already running for them (nothing was started).
pub(crate) fn start_link(
    st: &Arc<State>,
    user: &str,
    network: &'static str,
    flow: Option<String>,
    seed: Seed,
    sink: Sink,
) -> Result<(), &'static str> {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let id = st.linking.lock().unwrap().install(user, network, tx)?;
    let job = Job {
        user: user.to_owned(),
        network,
        flow,
        seed,
        sink,
        id,
    };
    tracing::info!(user, network, ?sink, "link started");
    let task_st = st.clone();
    let handle = tokio::spawn(async move {
        run_link(task_st, job, rx).await;
    });
    attach_task(st, user, id, &handle);
    Ok(())
}

/// Record `ev` for the job's login and deliver it to the job's sink.
async fn emit(st: &State, job: &Job, ev: LinkEvent) -> Result<(), crate::Error> {
    st.linking
        .lock()
        .unwrap()
        .record(&job.user, job.id, &ev, Instant::now());
    match job.sink {
        Sink::Web => Ok(()),
        Sink::Chat(parent) => post_event(st, parent, ev).await,
    }
}

/// The chat sink: what the setup chat has always shown.
async fn post_event(st: &State, parent: Uuid, ev: LinkEvent) -> Result<(), crate::Error> {
    match ev {
        // never sent to a chat, see `collect_cookies`
        LinkEvent::Check { .. } => Ok(()),
        LinkEvent::Prompt(text)
        | LinkEvent::Code { text, .. }
        | LinkEvent::Emoji { text, .. }
        | LinkEvent::Done(text)
        | LinkEvent::Failed { text, .. } => reply(st, parent, &text).await,
        LinkEvent::Qr { data, mut text } => {
            if data.is_empty() {
                return reply(st, parent, &text).await;
            }
            match send_qr(st, parent, &data).await {
                Ok(()) => reply(st, parent, &text).await,
                Err(e) => {
                    tracing::warn!("couldn't upload QR image: {e}");
                    text.push_str(
                        "\n\n(As an image it couldn't be posted, so here it is as text:)",
                    );
                    text.push('\n');
                    text.push_str(&qr_unicode(&data));
                    reply(st, parent, &text).await
                }
            }
        }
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

    let seed = Seed {
        phone: seed_phone,
        cookies: None,
    };
    match start_link(st, user, network, flow, seed, Sink::Chat(parent)) {
        Ok(()) => Ok(String::new()),
        Err(running) => Ok(busy_notice(running)),
    }
}

async fn run_link(st: Arc<State>, job: Job, rx: UnboundedReceiver<String>) {
    let result = tokio::time::timeout(LINK_TIMEOUT, drive_link(&st, &job, rx)).await;
    let label = network_label(job.network);
    let ev = match result {
        Ok(Ok(text)) => LinkEvent::Done(text),
        Ok(Err(LinkError::Message(text))) => LinkEvent::Failed {
            message: text.clone(),
            text,
        },
        Ok(Err(LinkError::Internal(e))) => {
            tracing::warn!(user = %job.user, network = job.network, "link failed: {e}");
            LinkEvent::Failed {
                text: format!(
                    "Couldn't connect {label}: {e}\nSend “connect {}” to try again.",
                    job.network
                ),
                message: format!("Couldn't connect {label}: {e}"),
            }
        }
        Err(_) => {
            tracing::warn!(user = %job.user, network = job.network, "link timed out");
            LinkEvent::Failed {
                text: format!(
                    "The {label} connection timed out. Send “connect {}” to get a new code.",
                    job.network
                ),
                message: format!("The {label} connection timed out."),
            }
        }
    };
    // Recording the terminal event ends the session before the reply is
    // posted, as before the sink split.
    if let Err(e) = emit(&st, &job, ev).await {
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
    seed: Seed,
    sink: Sink,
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
        phone: job.seed.phone.clone(),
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
        if matches!(driving.job.sink, Sink::Web) {
            // Nobody can answer on the site; fail now rather than at the timeout.
            return Err(msg(format!(
                "{} asked for “{}”, which the setup site can't ask for yet. Use the chat with the bridge account instead.",
                network_label(driving.job.network),
                field.label
            )));
        }
        let prompt = prompt_for_field(driving.job.network, &field);
        emit(driving.st, driving.job, LinkEvent::Prompt(prompt)).await?;
        loop {
            let raw = next_answer(driving).await?;
            let value = raw.trim();
            if value.is_empty() && field.required {
                emit(
                    driving.st,
                    driving.job,
                    LinkEvent::Prompt(
                        "That can't be empty — please send it again, or “cancel”.".to_owned(),
                    ),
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
                        emit(
                            driving.st,
                            driving.job,
                            LinkEvent::Prompt(format!("{e}\nTry again, or send “cancel”.")),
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

/// mautrix-gmessages' second `cookies` step, when Google demands attestation.
const BOTGUARD_FIELD: &str = "botguard_token";

/// Google wants proof of a real browser: a token made by its own script, run
/// where the user is signed in. mautrix supplies the script; a webview would
/// run it, on the website the user does.
async fn browser_check(driving: &mut Driving<'_>, step: &Value) -> Result<Value, LinkError> {
    let js = step["cookies"]["extract_js"].as_str().unwrap_or_default();
    if js.trim().is_empty() || !matches!(driving.job.sink, Sink::Web) {
        return Err(msg(
            "Google asked for an extra security check for this account that can't be done in this chat. Connect Google Messages on the setup website instead.",
        ));
    }
    drain_pending(&mut driving.rx);
    let script = check_script(js);
    emit(driving.st, driving.job, LinkEvent::Check { script }).await?;
    loop {
        // the user's messages in unbridged chats also end up here: skip them
        let answer = next_answer(driving).await?;
        if let Ok(token) = parse_check(&answer) {
            return Ok(json!({ BOTGUARD_FIELD: token }));
        }
    }
}

/// mautrix's script (an expression giving a promise of
/// `{"botguard_token": "<json>"}`) made fit for the browser console: it copies
/// the result, and says so. `copy` only exists at the console's top level.
fn check_script(js: &str) -> String {
    let js = js.trim().trim_end_matches(';');
    format!(
        r#"(async (copy) => {{
if (location.hostname !== "messages.google.com") {{
  console.error("Wrong tab: run this in the private window, on messages.google.com/web/config");
  return;
}}
const result = (await ({js}
)).{BOTGUARD_FIELD};
copy(result);
console.log(result);
console.log("Done, the result is copied (it's also the line above). Go back to Bens Chat and paste it.");
}})(copy)"#
    )
}

/// The token to give mautrix from what the script copied. Err: for the user.
pub(crate) fn parse_check(pasted: &str) -> Result<String, String> {
    const WRONG: &str = "That isn't the result of the script. Run it in the private window, wait for “Done”, then paste here.";
    let pasted = pasted.trim();
    let v: Value = serde_json::from_str(pasted).map_err(|_| WRONG.to_owned())?;
    if let Some(e) = v["error"].as_str().filter(|e| !e.is_empty()) {
        let e: String = e.chars().take(200).collect();
        return Err(format!(
            "The check didn't work in your browser ({e}). Reload the page in the private window and run the script again."
        ));
    }
    let has = |key: &str| v[key].as_str().is_some_and(|s| !s.is_empty());
    if has("token") && has("salt") {
        Ok(pasted.to_owned())
    } else {
        Err(WRONG.to_owned())
    }
}

/// Answer a `cookies` step from one paste. The setup website can't be asked
/// for the rest, so anything missing ends the login with what to do.
fn pasted_cookies(paste: &str, fs: &[Field]) -> Result<Value, LinkError> {
    let values = parse_cookie_header(paste, fs);
    let missing: Vec<&str> = fs
        .iter()
        .filter(|f| f.required && !values.contains_key(&f.id.to_ascii_lowercase()))
        .map(|f| f.id.as_str())
        .collect();
    if values.is_empty() {
        return Err(msg(
            "There were no Google cookies in what you pasted. Copy the “config” request as cURL (bash) and paste all of it.",
        ));
    }
    if !missing.is_empty() {
        return Err(msg(format!(
            "What you pasted is missing some Google cookies ({}). Make sure you're signed in and copied the “config” request from messages.google.com, then paste all of it.",
            missing.join(", ")
        )));
    }
    Ok(cookie_answer(&values, fs))
}

/// Only the fields mautrix declared, under their exact names.
fn cookie_answer(values: &HashMap<String, String>, fs: &[Field]) -> Value {
    let mut out = serde_json::Map::new();
    for field in fs {
        if let Some(value) = values.get(&field.id.to_ascii_lowercase())
            && !value.is_empty()
        {
            out.insert(field.id.clone(), Value::String(value.clone()));
        }
    }
    Value::Object(out)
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
    if fs.iter().any(|f| f.id == BOTGUARD_FIELD) {
        return browser_check(driving, step).await;
    }
    if matches!(driving.job.sink, Sink::Web) {
        return pasted_cookies(driving.job.seed.cookies.as_deref().unwrap_or_default(), &fs);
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
        emit(driving.st, driving.job, LinkEvent::Prompt(prompt)).await?;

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
                emit(
                    driving.st,
                    driving.job,
                    LinkEvent::Prompt(format!(
                        "I couldn't find any of those cookies in that message. Send them as NAME=VALUE, separated by semicolons or new lines. Still needed: {names}."
                    )),
                )
                .await?;
            }
        }
    }

    Ok(cookie_answer(&values, &fs))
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
            // bash's $'...' and cmd's ^"..." quoting
            if start + 1 < bytes.len()
                && matches!(bytes[start], b'$' | b'^')
                && matches!(bytes[start + 1], b'\'' | b'"')
            {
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
        // `get`: byte 7 may be inside a character of whatever was pasted
        if part
            .get(..7)
            .is_some_and(|p| p.eq_ignore_ascii_case("cookie:"))
        {
            part = part[7..].trim_start();
        }
        let Some((name, value)) = part.split_once('=') else {
            continue;
        };
        let name = name.trim().trim_matches(['\'', '"']).to_ascii_lowercase();
        if known.contains_key(&name) {
            let value = value
                .trim()
                .trim_end_matches(['\\', '^'])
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
            let data = data.to_owned();
            emit(driving.st, driving.job, LinkEvent::Qr { data, text }).await?;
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
            let emoji = data.to_owned();
            emit(driving.st, driving.job, LinkEvent::Emoji { emoji, text }).await?;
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
            let ev = LinkEvent::Code {
                code: data.to_owned(),
                phone: driving.phone.clone(),
                text,
            };
            emit(driving.st, driving.job, ev).await?;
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
            emit(driving.st, driving.job, LinkEvent::Prompt(text)).await?;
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
    if st.linking.lock().unwrap().active_network(user) == Some(network) {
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
    Ok(match disconnect_network(st, user, network).await? {
        Disconnected::Busy(running) => format!(
            "{}\nOr wait for it to finish before disconnecting.",
            busy_notice(running)
        ),
        Disconnected::NotConnected => format!("{} isn't connected.", network_label(network)),
        Disconnected::Done(names) => format!(
            "Disconnected {} ({}). Your existing chats stay, but no new messages will arrive.",
            network_label(network),
            names.join(", ")
        ),
    })
}

pub(crate) enum Disconnected {
    /// A login (for this network) is running; nothing was done.
    Busy(&'static str),
    NotConnected,
    /// Names of the logins that were logged out.
    Done(Vec<String>),
}

pub(crate) async fn disconnect_network(
    st: &State,
    user: &str,
    network: &'static str,
) -> Result<Disconnected, crate::Error> {
    if let Some(running) = st.linking.lock().unwrap().active_network(user) {
        return Ok(Disconnected::Busy(running));
    }
    let p = prov_for(st, user, network).await?;
    let logins = p.logins().await?;
    if logins.is_empty() {
        return Ok(Disconnected::NotConnected);
    }
    for l in &logins {
        p.logout(&l.id).await?;
        tracing::info!(user, network, login = l.id, "logged out");
    }
    // An old "connected" result shouldn't show on the site any more.
    st.linking.lock().unwrap().forget(user);
    Ok(Disconnected::Done(
        logins.into_iter().map(|l| l.name).collect(),
    ))
}

/// Stop a pending login. Aborting the task also drops its open request to
/// mautrix, which cancels the pairing/QR session.
async fn cancel(st: &State, user: &str, network: Option<&'static str>) -> String {
    match cancel_link(st, user, network) {
        Some(cancelled) => {
            format!(
                "Cancelled the {} connection. Any code or QR code I sent won't work any more; send “connect {}” to start again.",
                network_label(cancelled),
                cancelled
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

/// Stop `user`'s login (matching `network`, None = any); returns the
/// network of the login that was stopped.
pub(crate) fn cancel_link(
    st: &State,
    user: &str,
    network: Option<&'static str>,
) -> Option<&'static str> {
    let session = st.linking.lock().unwrap().take(user, network)?;
    if let Some(handle) = session.abort {
        handle.abort();
    }
    tracing::info!(user, network = session.network, "link cancelled");
    Some(session.network)
}

/// A login the network has ended (device removed, credentials revoked).
/// mautrix keeps listing it, but it can't come back.
pub(crate) fn is_dead(state: &str) -> bool {
    matches!(state, "BAD_CREDENTIALS" | "LOGGED_OUT")
}

/// Log out dead logins so relinking isn't refused as "already connected";
/// returns the logins still alive.
pub(crate) async fn clear_dead_logins(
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

/// A login for `user` already showing `code`, without a task (for tests
/// of the website).
#[cfg(test)]
pub(crate) fn test_install(st: &State, user: &str, network: &'static str, code: &str, phone: &str) {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut links = st.linking.lock().unwrap();
    let id = links.install(user, network, tx).unwrap();
    let ev = LinkEvent::Code {
        code: code.to_owned(),
        phone: Some(phone.to_owned()),
        text: String::new(),
    };
    links.record(user, id, &ev, Instant::now());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn web_sink_states() {
        let mut links = Links::default();
        let t0 = Instant::now();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let id = links.install("alice", "whatsapp", tx.clone()).unwrap();
        assert_eq!(
            links.view("alice", t0),
            Some(("whatsapp", LinkState::Waiting))
        );
        assert_eq!(
            links.install("alice", "gmessages", tx.clone()),
            Err("whatsapp")
        );

        // prompts don't change what the site shows; a code does
        links.record("alice", id, &LinkEvent::Prompt("hi".into()), t0);
        assert_eq!(links.view("alice", t0).unwrap().1, LinkState::Waiting);
        let code = LinkEvent::Code {
            code: "ABCD-EFGH".into(),
            phone: Some("+14107397474".into()),
            text: "chat text".into(),
        };
        links.record("alice", id, &code, t0);
        let shown = LinkState::Code {
            code: "ABCD-EFGH".into(),
            phone: "+14107397474".into(),
            phone_label: "+1 4107397474 (US/Canada)".into(),
        };
        assert_eq!(links.view("alice", t0).unwrap().1, shown);
        assert_eq!(
            serde_json::to_value(&shown).unwrap(),
            json!({"state": "code", "code": "ABCD-EFGH", "phone": "+14107397474",
                   "phone_label": "+1 4107397474 (US/Canada)"})
        );

        // a stale task's events are ignored
        links.record("alice", Uuid::new_v4(), &LinkEvent::Done("x".into()), t0);
        assert_eq!(links.active_network("alice"), Some("whatsapp"));

        // done ends the login but stays readable for a while
        links.record("alice", id, &LinkEvent::Done("✅".into()), t0);
        assert_eq!(links.active_network("alice"), None);
        let done = Some((
            "whatsapp",
            LinkState::Done {
                message: "✅".into(),
            },
        ));
        assert_eq!(links.view("alice", t0 + Duration::from_secs(60)), done);
        assert_eq!(links.view("alice", t0 + FINISHED_TTL), None);

        // a new login clears the old result; failure keeps the web message
        let id = links.install("alice", "whatsapp", tx.clone()).unwrap();
        assert_eq!(links.view("alice", t0).unwrap().1, LinkState::Waiting);
        let failed = LinkEvent::Failed {
            text: "chat: send connect".into(),
            message: "timed out".into(),
        };
        links.record("alice", id, &failed, t0);
        assert_eq!(
            links.view("alice", t0).unwrap().1,
            LinkState::Failed {
                message: "timed out".into()
            }
        );

        // Google Messages' emoji
        links.forget("alice");
        let id = links.install("alice", "gmessages", tx.clone()).unwrap();
        let emoji = LinkEvent::Emoji {
            emoji: "🦊".into(),
            text: "chat text".into(),
        };
        links.record("alice", id, &emoji, t0);
        let (network, state) = links.view("alice", t0).unwrap();
        assert_eq!(network, "gmessages");
        assert_eq!(
            serde_json::to_value(&state).unwrap(),
            json!({"state": "emoji", "emoji": "🦊"})
        );
        assert!(links.take("alice", None).is_some());

        // cancelling (take) leaves nothing to show
        links.forget("alice");
        let _ = links.install("alice", "whatsapp", tx).unwrap();
        assert!(links.take("alice", Some("gmessages")).is_none());
        assert!(links.take("alice", Some("whatsapp")).is_some());
        assert_eq!(links.view("alice", t0), None);
        assert_eq!(links.view("bob", t0), None);
    }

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
    fn cookie_quoting_and_junk() {
        let fs = fields(&json!({"fields": [
            {"id": "SID", "required": true},
            {"id": "HSID", "required": true}
        ]}));
        for curl in [
            "curl 'https://x' \\\n  -b $'NID=a\\u0021; SID=s1; HSID=h1' \\\n  -H 'a: b'",
            "curl ^\"https://x^\" ^\n  -b ^\"NID=a; SID=s1; HSID=h1^\" ^\n  -H ^\"a: b^\"",
        ] {
            let parsed = parse_cookie_header(curl, &fs);
            assert_eq!(parsed.get("sid").map(String::as_str), Some("s1"), "{curl}");
            assert_eq!(parsed.get("hsid").map(String::as_str), Some("h1"), "{curl}");
        }
        // must not panic (a panic aborts the whole bridge in release)
        for junk in [
            "cookie€ SID",
            "ééééééé",
            "curl -b $",
            "curl -b ^",
            "curl -b '€",
        ] {
            assert!(parse_cookie_header(junk, &fs).is_empty(), "{junk}");
        }
    }

    #[test]
    fn browser_check_results() {
        let good = r#"{"token":"t","salt":"S","user_agent":"UA"}"#;
        assert_eq!(parse_check(&format!(" {good}\n")).as_deref(), Ok(good));
        assert!(
            parse_check(r#"{"error":"timed out"}"#)
                .unwrap_err()
                .contains("timed out")
        );
        for bad in ["", "hello", "null", "[]", "3", r#"{"token":"t"}"#] {
            assert!(parse_check(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn pasted_cookies_all_or_nothing() {
        let fs = fields(&json!({"fields": [
            {"id": "SID", "required": true},
            {"id": "HSID", "required": true},
            {"id": "__Secure-1PSIDTS", "required": false}
        ]}));
        let Ok(v) = pasted_cookies("NID=x; SID=a; HSID=b", &fs) else {
            panic!("optional cookies aren't needed")
        };
        assert_eq!(v, json!({"SID": "a", "HSID": "b"}));
        let failure = |paste: &str| match pasted_cookies(paste, &fs) {
            Err(LinkError::Message(m)) => m,
            _ => panic!("should fail: {paste}"),
        };
        let m = failure("SID=secret-value");
        assert!(m.contains("(HSID)") && !m.contains("secret-value"), "{m}");
        assert!(failure("hello").contains("no Google cookies"));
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
