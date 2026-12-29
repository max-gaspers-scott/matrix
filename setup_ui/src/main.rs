//! Bens Chat setup website: sign in with a Bens Chat login and link WhatsApp.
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
    linking: Option<String>,
    whatsapp: WhatsApp,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
struct WhatsApp {
    /// `connected` | `not_connected` | `linking`
    status: String,
    #[serde(default)]
    accounts: Vec<Account>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
struct Account {
    name: String,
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
    Done {
        message: String,
    },
    Failed {
        message: String,
    },
}

impl LinkState {
    fn running(&self) -> bool {
        matches!(self, LinkState::Waiting | LinkState::Code { .. })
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
    let link = use_signal(|| LinkState::Idle);

    // First load: are we already signed in?
    use_future(move || async move {
        refresh(page, link).await;
    });

    rsx! {
        document::Title { "Bens Chat · Connect WhatsApp" }
        document::Link { rel: "icon", href: FAVICON }
        document::Link { rel: "stylesheet", href: MAIN_CSS }
        main { class: "wrap",
            header { class: "top",
                h1 { "Bens Chat" }
                p { class: "sub", "Get your WhatsApp chats in Bens Chat" }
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
async fn refresh(mut page: Signal<Page>, mut link: Signal<LinkState>) {
    match get("/api/status").await.and_then(parse::<Status>) {
        Ok(status) => {
            if let Ok(state) = get("/api/link/state").await.and_then(parse::<LinkState>) {
                link.set(state);
            }
            page.set(Page::Home(status));
        }
        Err(e) if e.unauthorized() => page.set(Page::SignIn),
        Err(e) => page.set(Page::Broken(e.message)),
    }
}

#[component]
fn SignIn(page: Signal<Page>, link: Signal<LinkState>) -> Element {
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
fn Home(status: Status, page: Signal<Page>, link: Signal<LinkState>) -> Element {
    let error = use_signal(|| None::<String>);

    // Poll the link state while a login is running; when it finishes, reload
    // the status so "connected" shows up.
    use_future(move || async move {
        loop {
            gloo_timers::future::sleep(POLL).await;
            if !link.peek().running() {
                continue;
            }
            match get("/api/link/state").await.and_then(parse::<LinkState>) {
                Ok(state) => {
                    let finished = !state.running();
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

    let wa = &status.whatsapp;
    let other_running = status
        .linking
        .as_deref()
        .filter(|n| *n != "whatsapp")
        .is_some();

    rsx! {
        div { class: "card",
            div { class: "row",
                span { class: "muted", "Signed in as " strong { "{status.user}" } }
                button { class: "link", onclick: logout, "Sign out" }
            }
        }
        div { class: "card",
            h2 { "WhatsApp" }
            if let Some(msg) = error() {
                p { class: "error", "{msg}" }
            }
            match (wa.status.as_str(), link()) {
                (_, LinkState::Waiting) => rsx! { Waiting { link, error } },
                (_, LinkState::Code { code, phone_label, .. }) => rsx! {
                    CodeView { code, phone_label, link, error }
                },
                ("connected", _) => rsx! {
                    Connected { accounts: wa.accounts.clone(), page, link, error }
                },
                // linked, but the status hasn't caught up yet
                (_, LinkState::Done { message }) => rsx! { p { class: "ok", "{message}" } },
                (_, LinkState::Failed { message }) => rsx! {
                    p { class: "error", "{message}" }
                    NumberForm { page, link, error, again: true }
                },
                _ if other_running => rsx! {
                    p { class: "muted",
                        "You're connecting Google Messages in the chat with the bridge account. Finish or cancel that first, then reload this page."
                    }
                },
                _ => rsx! {
                    p { class: "muted", "Not connected." }
                    NumberForm { page, link, error, again: false }
                },
            }
        }
    }
}

#[component]
fn NumberForm(
    page: Signal<Page>,
    link: Signal<LinkState>,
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
        error.set(None);
        let res = post("/api/link/whatsapp", Some(json!({"phone": number}))).await;
        busy.set(false);
        match res.and_then(parse::<LinkState>) {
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
fn Waiting(link: Signal<LinkState>, error: Signal<Option<String>>) -> Element {
    rsx! {
        p { class: "muted", "Getting your code from WhatsApp… this takes a few seconds." }
        CancelButton { link, error }
    }
}

#[component]
fn CodeView(
    code: String,
    phone_label: String,
    link: Signal<LinkState>,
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
fn CancelButton(link: Signal<LinkState>, error: Signal<Option<String>>) -> Element {
    let mut busy = use_signal(|| false);
    let cancel = move |_| async move {
        busy.set(true);
        let res = post("/api/link/cancel", None).await;
        busy.set(false);
        match res {
            Ok(_) => {
                error.set(None);
                link.set(LinkState::Idle);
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
    accounts: Vec<Account>,
    page: Signal<Page>,
    link: Signal<LinkState>,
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
                w.confirm_with_message(
                    "Disconnect WhatsApp? New WhatsApp messages will stop arriving in Bens Chat.",
                )
                .ok()
            })
            .unwrap_or(false);
        if !sure {
            return;
        }
        busy.set(true);
        let res = post("/api/disconnect/whatsapp", None).await;
        busy.set(false);
        match res {
            Ok(_) => {
                error.set(None);
                link.set(LinkState::Idle);
                refresh(page, link).await;
            }
            Err(e) if e.unauthorized() => page.set(Page::SignIn),
            Err(e) => error.set(Some(e.message)),
        }
    };

    rsx! {
        p { class: "ok", "✅ Connected as " strong { "{names}" } }
        p { class: "muted small",
            "Open Bens Chat: your WhatsApp chats appear there (new ones within a minute or two of linking)."
        }
        button { class: "danger", disabled: busy(), onclick: disconnect,
            if busy() { "Disconnecting…" } else { "Disconnect" }
        }
    }
}
