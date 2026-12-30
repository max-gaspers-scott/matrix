//! Bens Chat setup website: sign in with a Bens Chat login and link WhatsApp
//! or Google Messages.
//!
//! Talks to the bridge's JSON API on the same origin (`/api/...`, see
//! `bridge/src/web.rs` for the contract). The session is an HttpOnly cookie
//! set by `/api/login`, so the page never sees a token.

use std::time::Duration;

use dioxus::prelude::*;
use gloo_net::http::{Request, Response};
use serde::Deserialize;
use serde_json::{json, Value};

const FAVICON: Asset = asset!("/assets/favicon.ico");
const MAIN_CSS: Asset = asset!("/assets/main.css");

/// How often the page asks for the link state while a login is running.
const POLL: Duration = Duration::from_secs(2);

fn main() {
    dioxus::launch(App);
}

// ---------------------------------------------------------------- API --------

#[derive(Debug, Clone, PartialEq)]
struct ApiError {
    status: u16,
    message: String,
}

impl ApiError {
    fn unauthorized(&self) -> bool {
        self.status == 401
    }
}

type ApiResult<T> = Result<T, ApiError>;

async fn read(res: Result<Response, gloo_net::Error>) -> ApiResult<Value> {
    let res = res.map_err(|e| ApiError {
        status: 0,
        message: format!("Couldn't reach the server ({e}). Check your connection and try again."),
    })?;
    let status = res.status();
    let body: Value = res.json().await.unwrap_or(Value::Null);
    if body["ok"] == Value::Bool(true) {
        Ok(body)
    } else {
        let message = body["error"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| format!("Something went wrong (HTTP {status})."));
        Err(ApiError { status, message })
    }
}

async fn get(path: &str) -> ApiResult<Value> {
    read(Request::get(path).send().await).await
}

async fn post(path: &str, body: Option<Value>) -> ApiResult<Value> {
    let req = Request::post(path).header("Content-Type", "application/json");
    let res = match body {
        Some(b) => match req.json(&b) {
            Ok(r) => r.send().await,
            Err(e) => Err(e),
        },
        None => req.send().await,
    };
    read(res).await
}

fn parse<T: for<'de> Deserialize<'de>>(v: Value) -> ApiResult<T> {
    serde_json::from_value(v).map_err(|e| ApiError {
        status: 0,
        message: format!("Unexpected answer from the server ({e})."),
    })
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
struct Status {
    user: String,
    whatsapp: NetworkStatus,
    gmessages: NetworkStatus,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
struct NetworkStatus {
    /// `connected` | `not_connected` | `linking` | `unavailable`
    status: String,
    #[serde(default)]
    accounts: Vec<Account>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
struct Account {
    name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Network {
    WhatsApp,
    GMessages,
}

impl Network {
    fn id(self) -> &'static str {
        match self {
            Self::WhatsApp => "whatsapp",
            Self::GMessages => "gmessages",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::WhatsApp => "WhatsApp",
            Self::GMessages => "Google Messages",
        }
    }
}

/// The user's one login: running, or how the last one ended.
#[derive(Debug, Clone, PartialEq, Deserialize)]
struct Link {
    /// None when idle.
    network: Option<Network>,
    #[serde(flatten)]
    state: LinkState,
}

impl Link {
    const IDLE: Self = Self {
        network: None,
        state: LinkState::Idle,
    };
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "state", rename_all = "lowercase")]
enum LinkState {
    Idle,
    Waiting,
    Code {
        code: String,
        #[allow(dead_code)]
        phone: String,
        phone_label: String,
    },
    Check {
        script: String,
    },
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

impl LinkState {
    fn running(&self) -> bool {
        matches!(
            self,
            LinkState::Waiting
                | LinkState::Code { .. }
                | LinkState::Check { .. }
                | LinkState::Emoji { .. }
        )
    }
}

// ---------------------------------------------------------------- app --------

/// What the whole page shows.
#[derive(Debug, Clone, PartialEq)]
enum Page {
    Loading,
    SignIn,
    Home(Status),
    /// The status call failed for a reason other than "not signed in".
    Broken(String),
}

#[component]
fn App() -> Element {
    let mut page = use_signal(|| Page::Loading);
    let link = use_signal(|| Link::IDLE);

    // First load: are we already signed in?
    use_future(move || async move {
        refresh(page, link).await;
    });

    rsx! {
        document::Title { "Bens Chat · Connect your messages" }
        document::Link { rel: "icon", href: FAVICON }
        document::Link { rel: "stylesheet", href: MAIN_CSS }
        main { class: "wrap",
            header { class: "top",
                h1 { "Bens Chat" }
                p { class: "sub", "Get your WhatsApp and Google Messages chats in Bens Chat" }
            }
            match page() {
                Page::Loading => rsx! { div { class: "card muted", "Loading…" } },
                Page::SignIn => rsx! { SignIn { page, link } },
                Page::Home(status) => rsx! { Home { status, page, link } },
                Page::Broken(msg) => rsx! {
                    div { class: "card",
                        p { class: "error", "{msg}" }
                        button { onclick: move |_| async move {
                            page.set(Page::Loading);
                            refresh(page, link).await;
                        }, "Try again" }
                    }
                },
            }
        }
    }
}

/// Reloads `/api/status` (and the link state) into the page.
async fn refresh(mut page: Signal<Page>, mut link: Signal<Link>) {
    match get("/api/status").await.and_then(parse::<Status>) {
        Ok(status) => {
            if let Ok(state) = get("/api/link/state").await.and_then(parse::<Link>) {
                link.set(state);
            }
            page.set(Page::Home(status));
        }
        Err(e) if e.unauthorized() => page.set(Page::SignIn),
        Err(e) => page.set(Page::Broken(e.message)),
    }
}

#[component]
fn SignIn(page: Signal<Page>, link: Signal<Link>) -> Element {
    let mut username = use_signal(String::new);
    let mut password = use_signal(String::new);
    let mut error = use_signal(|| None::<String>);
    let mut busy = use_signal(|| false);

    let submit = move |evt: FormEvent| async move {
        evt.prevent_default();
        if busy() {
            return;
        }
        let (u, p) = (username().trim().to_owned(), password());
        if u.is_empty() || p.is_empty() {
            error.set(Some("Enter your username and password.".into()));
            return;
        }
        busy.set(true);
        error.set(None);
        let res = post("/api/login", Some(json!({"username": u, "password": p}))).await;
        busy.set(false);
        match res {
            Ok(_) => {
                password.set(String::new());
                refresh(page, link).await;
            }
            Err(e) => error.set(Some(e.message)),
        }
    };

    rsx! {
        form { class: "card", onsubmit: submit,
            h2 { "Sign in" }
            p { class: "muted", "Use the same username and password as in Bens Chat." }
            label { r#for: "username", "Username" }
            input {
                id: "username",
                r#type: "text",
                autocomplete: "username",
                autocapitalize: "none",
                spellcheck: "false",
                value: "{username}",
                oninput: move |e| username.set(e.value()),
            }
            label { r#for: "password", "Password" }
            input {
                id: "password",
                r#type: "password",
                autocomplete: "current-password",
                value: "{password}",
                oninput: move |e| password.set(e.value()),
            }
            if let Some(msg) = error() {
                p { class: "error", "{msg}" }
            }
            button { r#type: "submit", disabled: busy(),
                if busy() { "Signing in…" } else { "Sign in" }
            }
        }
    }
}

#[component]
fn Home(status: Status, page: Signal<Page>, link: Signal<Link>) -> Element {
    // Poll the link state while a login is running; when it finishes, reload
    // the status so "connected" shows up.
    use_future(move || async move {
        loop {
            gloo_timers::future::sleep(POLL).await;
            if !link.peek().state.running() {
                continue;
            }
            match get("/api/link/state").await.and_then(parse::<Link>) {
                Ok(state) => {
                    let finished = !state.state.running();
                    link.set(state);
                    if finished {
                        if let Ok(s) = get("/api/status").await.and_then(parse::<Status>) {
                            page.set(Page::Home(s));
                        }
                    }
                }
                Err(e) if e.unauthorized() => {
                    page.set(Page::SignIn);
                    return;
                }
                // network blip: keep polling
                Err(_) => {}
            }
        }
    });

    let logout = move |_| async move {
        let _ = post("/api/logout", None).await;
        page.set(Page::SignIn);
    };

    rsx! {
        div { class: "card",
            div { class: "row",
                span { class: "muted", "Signed in as " strong { "{status.user}" } }
                button { class: "link", onclick: logout, "Sign out" }
            }
        }
        NetworkCard { network: Network::WhatsApp, status: status.whatsapp, page, link }
        NetworkCard { network: Network::GMessages, status: status.gmessages, page, link }
    }
}

#[component]
fn NetworkCard(
    network: Network,
    status: NetworkStatus,
    page: Signal<Page>,
    link: Signal<Link>,
) -> Element {
    let error = use_signal(|| None::<String>);
    let current = link();
    // The login on the server may be for the other network.
    let (state, other) = match current.network {
        Some(n) if n != network => (LinkState::Idle, current.state.running().then(|| n.label())),
        _ => (current.state, None),
    };

    rsx! {
        div { class: "card",
            h2 { "{network.label()}" }
            if let Some(msg) = error() {
                p { class: "error", "{msg}" }
            }
            match (status.status.as_str(), state) {
                (_, LinkState::Waiting) => rsx! { Waiting { network, link, error } },
                (_, LinkState::Code { code, phone_label, .. }) => rsx! {
                    CodeView { code, phone_label, link, error }
                },
                (_, LinkState::Check { script }) => rsx! { CheckView { script, page, link, error } },
                (_, LinkState::Emoji { emoji }) => rsx! { EmojiView { emoji, link, error } },
                ("connected", _) => rsx! {
                    Connected { network, accounts: status.accounts.clone(), page, link, error }
                },
                // linked, but the status hasn't caught up yet
                (_, LinkState::Done { message }) => rsx! { p { class: "ok", "{message}" } },
                (_, LinkState::Failed { message }) => rsx! {
                    p { class: "error", "{message}" }
                    LinkForm { network, page, link, error, again: true }
                },
                ("unavailable", _) => rsx! {
                    p { class: "error", "{network.label()} can't be reached right now." }
                    button { class: "secondary", onclick: move |_| refresh(page, link), "Try again" }
                },
                _ => rsx! {
                    p { class: "muted", "Not connected." }
                    if let Some(other) = other {
                        p { class: "muted", "Finish or cancel connecting {other} first." }
                    } else {
                        LinkForm { network, page, link, error, again: false }
                    }
                },
            }
        }
    }
}

#[component]
fn LinkForm(
    network: Network,
    page: Signal<Page>,
    link: Signal<Link>,
    error: Signal<Option<String>>,
    again: bool,
) -> Element {
    match network {
        Network::WhatsApp => rsx! { NumberForm { page, link, error, again } },
        Network::GMessages => rsx! { CookieForm { page, link, error, again } },
    }
}

/// Start a login and show its first state, or why it couldn't start.
async fn start_link(
    network: Network,
    body: Value,
    mut page: Signal<Page>,
    mut link: Signal<Link>,
    mut error: Signal<Option<String>>,
) {
    error.set(None);
    let res = post(&format!("/api/link/{}", network.id()), Some(body)).await;
    match res.and_then(parse::<Link>) {
        Ok(state) => link.set(state),
        Err(e) if e.unauthorized() => page.set(Page::SignIn),
        Err(e) => {
            error.set(Some(e.message));
            // e.g. "already connected": show what the server knows
            if e.status == 409 {
                refresh(page, link).await;
            }
        }
    }
}

/// Where Google hands out the cookies mautrix needs.
const GOOGLE_SIGN_IN: &str =
    "https://accounts.google.com/AccountChooser?continue=https://messages.google.com/web/config";

#[component]
fn CookieForm(
    page: Signal<Page>,
    link: Signal<Link>,
    error: Signal<Option<String>>,
    again: bool,
) -> Element {
    let mut cookies = use_signal(String::new);
    let mut busy = use_signal(|| false);

    let submit = move |evt: FormEvent| async move {
        evt.prevent_default();
        if busy() {
            return;
        }
        let pasted = cookies();
        if pasted.trim().is_empty() {
            error.set(Some("Paste the copied cURL command first.".into()));
            return;
        }
        busy.set(true);
        start_link(
            Network::GMessages,
            json!({"cookies": pasted}),
            page,
            link,
            error,
        )
        .await;
        busy.set(false);
    };

    rsx! {
        form { class: "stack", onsubmit: submit,
            p { "You need a computer with Chrome or Edge, and your Android phone nearby." }
            ol { class: "steps",
                li { "On your phone, check that Google Messages is signed in to your Google account." }
                li {
                    "On the computer, open a private (incognito) window, paste in this address and sign in with the same account:"
                    span { class: "copy", "{GOOGLE_SIGN_IN}" }
                }
                li { "In that window press F12, open the " strong { "Network" } " tab and reload the page." }
                li {
                    "Right-click the request named " strong { "config" } " → Copy → "
                    strong { "Copy as cURL (bash)" } "."
                }
                li { "Paste it below. Keep the private window open until you're connected, then close it without signing out (signing out ends the connection)." }
            }
            p { class: "warn small",
                "What you paste gives access to your Google account, like a signed-in browser. It's sent only to the Bens Chat message bridge, which keeps it to stay connected. Never paste it anywhere else."
            }
            label { r#for: "cookies", "Copied cURL command" }
            textarea {
                id: "cookies",
                rows: "4",
                autocomplete: "off",
                autocapitalize: "none",
                spellcheck: "false",
                placeholder: "curl 'https://messages.google.com/web/config' …",
                value: "{cookies}",
                oninput: move |e| cookies.set(e.value()),
            }
            button { r#type: "submit", disabled: busy(),
                if busy() { "Starting…" } else if again { "Try again" } else { "Connect Google Messages" }
            }
        }
    }
}

/// Google sometimes wants a script run in the signed-in browser.
#[component]
fn CheckView(
    script: String,
    page: Signal<Page>,
    link: Signal<Link>,
    error: Signal<Option<String>>,
) -> Element {
    let mut result = use_signal(String::new);
    let mut busy = use_signal(|| false);
    let mut copied = use_signal(|| false);

    let to_copy = script.clone();
    let copy = move |_| {
        // a JSON string is a valid JS string
        let text = Value::String(to_copy.clone());
        document::eval(&format!("navigator.clipboard.writeText({text})"));
        copied.set(true);
    };
    let submit = move |evt: FormEvent| async move {
        evt.prevent_default();
        if busy() {
            return;
        }
        busy.set(true);
        error.set(None);
        let body = json!({"result": result()});
        let res = post("/api/link/gmessages/check", Some(body)).await;
        busy.set(false);
        match res.and_then(parse::<Link>) {
            Ok(state) => link.set(state),
            Err(e) if e.unauthorized() => page.set(Page::SignIn),
            Err(e) => {
                error.set(Some(e.message));
                if e.status == 409 {
                    refresh(page, link).await;
                }
            }
        }
    };

    rsx! {
        form { class: "stack", onsubmit: submit,
            p { strong { "One more step: " } "Google wants to check that you're using a real browser." }
            ol { class: "steps",
                li {
                    "Copy this script:"
                    textarea { class: "script", rows: "3", readonly: true, "aria-label": "Script", value: "{script}" }
                    button { r#type: "button", class: "secondary", onclick: copy,
                        if copied() { "Copied" } else { "Copy script" }
                    }
                }
                li {
                    "Go back to the private window, still on messages.google.com/web/config, and open the "
                    strong { "Console" } " tab next to Network."
                }
                li {
                    "Paste the script and press Enter. If the browser refuses, type " strong { "allow pasting" }
                    ", press Enter and paste again."
                }
                li { "Wait up to 30 seconds for “Done”. The result is then copied: paste it below." }
            }
            p { class: "warn small",
                "Scripts pasted in the Console can act as you on that site. This one comes from the open-source mautrix bridge and only makes the check's result. Never do this with a script someone sends you."
            }
            label { r#for: "check", "Result of the script" }
            textarea {
                id: "check",
                rows: "3",
                autocomplete: "off",
                spellcheck: "false",
                value: "{result}",
                oninput: move |e| result.set(e.value()),
            }
            button { r#type: "submit", disabled: busy(),
                if busy() { "Sending…" } else { "Continue" }
            }
        }
        CancelButton { link, error }
    }
}

#[component]
fn EmojiView(emoji: String, link: Signal<Link>, error: Signal<Option<String>>) -> Element {
    rsx! {
        p { "Open Google Messages on your phone and tap this emoji:" }
        p { class: "emoji", "{emoji}" }
        p { class: "muted small", "This page updates by itself once you've tapped it." }
        CancelButton { link, error }
    }
}

#[component]
fn NumberForm(
    page: Signal<Page>,
    link: Signal<Link>,
    error: Signal<Option<String>>,
    again: bool,
) -> Element {
    let mut phone = use_signal(String::new);
    let mut busy = use_signal(|| false);

    let submit = move |evt: FormEvent| async move {
        evt.prevent_default();
        if busy() {
            return;
        }
        let number = phone().trim().to_owned();
        if number.is_empty() {
            error.set(Some(
                "Enter your WhatsApp number with its country code, e.g. +1 415 555 0100.".into(),
            ));
            return;
        }
        busy.set(true);
        start_link(
            Network::WhatsApp,
            json!({"phone": number}),
            page,
            link,
            error,
        )
        .await;
        busy.set(false);
    };

    rsx! {
        form { class: "stack", onsubmit: submit,
            label { r#for: "phone", "Your WhatsApp number, with country code" }
            input {
                id: "phone",
                r#type: "tel",
                autocomplete: "tel",
                placeholder: "+1 415 555 0100",
                value: "{phone}",
                oninput: move |e| phone.set(e.value()),
            }
            button { r#type: "submit", disabled: busy(),
                if busy() { "Starting…" } else if again { "Get a new code" } else { "Connect WhatsApp" }
            }
        }
    }
}

#[component]
fn Waiting(network: Network, link: Signal<Link>, error: Signal<Option<String>>) -> Element {
    let text = match network {
        Network::WhatsApp => "Getting your code from WhatsApp… this takes a few seconds.",
        Network::GMessages => {
            "Contacting your phone… keep Google Messages open on it. If you started this in the chat with the bridge account, finish it there."
        }
    };
    rsx! {
        p { class: "muted", "{text}" }
        CancelButton { link, error }
    }
}

#[component]
fn CodeView(
    code: String,
    phone_label: String,
    link: Signal<Link>,
    error: Signal<Option<String>>,
) -> Element {
    rsx! {
        p { "Your code for " strong { "{phone_label}" } ":" }
        p { class: "code", "{code}" }
        div { class: "steps",
            h3 { "Android" }
            p { "WhatsApp → ⋮ → Linked devices → Link a device → " em { "Link with phone number instead" } ", then enter the code." }
            h3 { "iPhone" }
            p { "WhatsApp → Settings → Linked devices → Link a device → " em { "Link with phone number instead" } ", then enter the code." }
        }
        p { class: "muted small", "The code expires in a few minutes. This page updates by itself once it's entered." }
        CancelButton { link, error }
    }
}

#[component]
fn CancelButton(link: Signal<Link>, error: Signal<Option<String>>) -> Element {
    let mut busy = use_signal(|| false);
    let cancel = move |_| async move {
        busy.set(true);
        let res = post("/api/link/cancel", None).await;
        busy.set(false);
        match res {
            Ok(_) => {
                error.set(None);
                link.set(Link::IDLE);
            }
            Err(e) => error.set(Some(e.message)),
        }
    };
    rsx! {
        button { class: "secondary", disabled: busy(), onclick: cancel, "Cancel" }
    }
}

#[component]
fn Connected(
    network: Network,
    accounts: Vec<Account>,
    page: Signal<Page>,
    link: Signal<Link>,
    error: Signal<Option<String>>,
) -> Element {
    let mut busy = use_signal(|| false);
    let names = accounts
        .iter()
        .map(|a| a.name.as_str())
        .collect::<Vec<_>>()
        .join(", ");

    let disconnect = move |_| async move {
        let sure = web_sys::window()
            .and_then(|w| {
                w.confirm_with_message(&format!(
                    "Disconnect {0}? New messages from it will stop arriving in Bens Chat.",
                    network.label()
                ))
                .ok()
            })
            .unwrap_or(false);
        if !sure {
            return;
        }
        busy.set(true);
        let res = post(&format!("/api/disconnect/{}", network.id()), None).await;
        busy.set(false);
        match res {
            Ok(_) => {
                error.set(None);
                link.set(Link::IDLE);
                refresh(page, link).await;
            }
            Err(e) if e.unauthorized() => page.set(Page::SignIn),
            Err(e) => error.set(Some(e.message)),
        }
    };

    rsx! {
        p { class: "ok", "✅ Connected as " strong { "{names}" } }
        p { class: "muted small",
            "Open Bens Chat: your {network.label()} chats appear there (new ones within a minute or two of linking)."
        }
        button { class: "danger", disabled: busy(), onclick: disconnect,
            if busy() { "Disconnecting…" } else { "Disconnect" }
        }
    }
}
