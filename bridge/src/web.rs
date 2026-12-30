//! The setup website (PLAN.md Phase 4, "Option B"): a second listener
//! (`SETUP_LISTEN_ADDR`, default `0.0.0.0:29401`) that serves the bundled
//! Dioxus site from `SETUP_UI_DIR` at `/` and a small JSON API under `/api`.
//! Users sign in with their Bens Chat login and link WhatsApp (phone
//! number → pairing code) or Google Messages (pasted Google cookies → emoji
//! to tap); the linking itself is the same engine as the `msg_bot` chat
//! (`setup`), with the web sink.
//!
//! The Bens Chat user is always the one of the session cookie, never a field
//! of the request body. Same origin as the page, so there is no CORS layer;
//! `SameSite=Strict` plus JSON-only bodies keep other sites from posting.
//!
//! # API
//!
//! All bodies are JSON (`Content-Type: application/json`). Every response is
//! a JSON object with `"ok": true` or `"ok": false` and an `"error"` string
//! meant for the user, e.g. `{"ok": false, "error": "not signed in"}`:
//!
//! | status | when |
//! |---|---|
//! | 400 | malformed body, bad phone number, empty paste (the error has the hint) |
//! | 401 | no or expired session; wrong username or password on login |
//! | 404 | unknown `/api/...` path |
//! | 409 | already connected / not connected / another login running |
//! | 429 | too many sign-in attempts |
//! | 502 | Bens Chat or a mautrix bridge couldn't be reached / failed |
//!
//! Endpoints (all but `login` need the session cookie):
//!
//! - `POST /api/login` `{"username": "...", "password": "..."}` →
//!   `{"ok": true, "user": "alice"}` and `Set-Cookie: bc_setup=...;
//!   HttpOnly; SameSite=Strict; Path=/; Max-Age=3600[; Secure]`. The session
//!   lasts one hour from sign-in (not extended by use).
//! - `POST /api/logout` (no body) → `{"ok": true}`, clears the cookie.
//!   Works without a session too.
//! - `GET /api/status` →
//!   `{"ok": true, "user": "alice", "linking": null | "whatsapp" | "gmessages",
//!     "whatsapp": {"status": "connected" | "not_connected" | "linking" | "unavailable",
//!                  "accounts": [{"name": "+14155550100", "state": "CONNECTED"}]},
//!     "gmessages": {...same shape}}`.
//!   `linking` is the login running for this user (from the site or the
//!   chat); `accounts` is empty while `status` is `linking`, or `unavailable`
//!   (that bridge didn't answer).
//! - `POST /api/link/whatsapp` `{"phone": "+1 415 555 0100"}` → the same
//!   shape as `GET /api/link/state` plus `"resumed": bool`. `resumed: true`:
//!   a WhatsApp login was already running for this user (e.g. started in the
//!   chat) and is returned instead of starting a second; the phone is then
//!   ignored. Errors: 400 bad number, 409 already connected, 409 a Google
//!   Messages login is running.
//! - `POST /api/link/gmessages` `{"cookies": "curl 'https://..."}` → as
//!   above. `cookies` is whatever was copied from the browser: a cURL command,
//!   a Cookie header or JSON. It goes to mautrix only; it is never logged,
//!   stored or posted in a chat. Missing cookies show up as `failed`.
//! - `POST /api/link/gmessages/check` `{"result": "{\"token\": ...}"}` →
//!   the link state. Answers the `check` state with what the script copied.
//!   Errors: 400 not a usable result (the login keeps waiting), 409 no login
//!   is waiting for one.
//! - `GET /api/link/state` → `{"ok": true, "state": ..., "network":
//!   "whatsapp" | "gmessages"}` (no `network` when `idle`) with
//!   - `"idle"`: no login running and none finished recently,
//!   - `"waiting"`: started, nothing to show yet,
//!   - `"check"`, plus `"script": "..."`: Google wants a browser check; the
//!     user runs the script in the console of the signed-in window and posts
//!     the result to `/api/link/gmessages/check`,
//!   - `"emoji"`, plus `"emoji": "🦊"`: tap it on the phone,
//!   - `"code"`, plus `"code": "ABCD-EFGH"`, `"phone": "+14155550100"`,
//!     `"phone_label": "+1 4155550100 (US/Canada)"`,
//!   - `"done"`, plus `"message"` (e.g. "✅ WhatsApp connected (…)…"),
//!   - `"failed"`, plus `"message"` (timeout, mautrix error, …).
//!
//!   `done`/`failed` stay readable for 30 minutes or until a new login
//!   starts. Poll every ~2 s while `waiting`/`code`/`check`/`emoji`.
//! - `POST /api/link/cancel` (no body) → `{"ok": true, "cancelled": bool}`;
//!   cancels whichever login is running, also one started in the chat;
//!   afterwards the state is `idle`.
//! - `POST /api/disconnect/whatsapp`, `POST /api/disconnect/gmessages` (no body) →
//!   `{"ok": true, "disconnected": ["+14155550100"]}`; 409 when not
//!   connected or while a login is running.

use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::rejection::JsonRejection;
use axum::extract::{ConnectInfo, State as AxState};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};
use tower_http::services::{ServeDir, ServeFile};
use uuid::Uuid;

use crate::State;
use crate::config::network_label;
use crate::setup::{self, Disconnected, Seed, Sink};

const COOKIE: &str = "bc_setup";
const SESSION_TTL: Duration = Duration::from_secs(60 * 60);
/// Sign-in attempts per client IP and per username.
const LOGIN_LIMIT: usize = 10;
const LOGIN_WINDOW: Duration = Duration::from_secs(15 * 60);
/// Keys the limiter tracks at most; beyond that new keys are refused rather
/// than letting someone grow the map without bound.
const LIMITER_MAX_KEYS: usize = 10_000;
/// Longest cookie (or browser check) paste; one cURL command is a few kB.
const MAX_COOKIES: usize = 64 * 1024;

/// Signed-in browsers: token → (Bens Chat user, expiry). In memory only, so
/// a restart signs everyone out (fine for a one-off setup page).
#[derive(Default)]
struct Sessions(HashMap<String, (String, Instant)>);

impl Sessions {
    fn create(&mut self, user: &str, now: Instant) -> String {
        self.0.retain(|_, (_, expires)| *expires > now);
        // 2 × 122 random bits from the OS RNG (uuid v4).
        let token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        self.0
            .insert(token.clone(), (user.to_owned(), now + SESSION_TTL));
        token
    }

    fn user(&self, token: &str, now: Instant) -> Option<String> {
        self.0
            .get(token)
            .filter(|(_, expires)| *expires > now)
            .map(|(user, _)| user.clone())
    }

    fn remove(&mut self, token: &str) {
        self.0.remove(token);
    }
}

/// Sliding-window counter: at most `max` attempts per key per `window`.
struct RateLimiter {
    max: usize,
    window: Duration,
    hits: HashMap<String, VecDeque<Instant>>,
}

impl RateLimiter {
    fn new(max: usize, window: Duration) -> Self {
        Self {
            max,
            window,
            hits: HashMap::new(),
        }
    }

    /// Count an attempt for `key`; false (and not counted) when over the limit.
    fn allow(&mut self, key: &str, now: Instant) -> bool {
        let window = self.window;
        let expire = |q: &mut VecDeque<Instant>| {
            while q.front().is_some_and(|t| now.duration_since(*t) >= window) {
                q.pop_front();
            }
        };
        if self.hits.len() >= LIMITER_MAX_KEYS {
            self.hits.retain(|_, q| {
                expire(q);
                !q.is_empty()
            });
            if self.hits.len() >= LIMITER_MAX_KEYS && !self.hits.contains_key(key) {
                return false;
            }
        }
        let q = self.hits.entry(key.to_owned()).or_default();
        expire(q);
        if q.len() >= self.max {
            return false;
        }
        q.push_back(now);
        true
    }
}

/// The address to rate-limit. Behind the Cloudflare tunnel every request
/// comes from cloudflared (a private/loopback address), so the client is in
/// `CF-Connecting-IP`, which Cloudflare's edge sets itself. That header is
/// only believed when the TCP peer is private or loopback, i.e. the tunnel;
/// a client reaching the port directly from outside can't pick its own IP.
/// `X-Forwarded-For` is ignored: Cloudflare appends to whatever the client
/// sent, so its first entry is client-controlled.
fn client_ip(peer: IpAddr, headers: &HeaderMap) -> IpAddr {
    let peer = match peer {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(peer),
        v4 => v4,
    };
    let behind_proxy = match peer {
        IpAddr::V4(a) => a.is_loopback() || a.is_private(),
        IpAddr::V6(a) => a.is_loopback() || (a.segments()[0] & 0xfe00) == 0xfc00,
    };
    if behind_proxy
        && let Some(ip) = headers
            .get("cf-connecting-ip")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse().ok())
    {
        return ip;
    }
    peer
}

fn cookie_token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .find_map(|c| c.trim().strip_prefix(COOKIE)?.strip_prefix('='))
        .filter(|t| !t.is_empty())
}

fn session_cookie(token: &str, max_age: u64, secure: bool) -> String {
    format!(
        "{COOKIE}={token}; Path=/; Max-Age={max_age}; HttpOnly; SameSite=Strict{}",
        if secure { "; Secure" } else { "" }
    )
}

#[derive(Clone)]
struct Web {
    st: Arc<State>,
    sessions: Arc<Mutex<Sessions>>,
    limiter: Arc<Mutex<RateLimiter>>,
}

impl Web {
    fn new(st: Arc<State>) -> Self {
        Self {
            st,
            sessions: Arc::default(),
            limiter: Arc::new(Mutex::new(RateLimiter::new(LOGIN_LIMIT, LOGIN_WINDOW))),
        }
    }

    /// The signed-in Bens Chat user: the only source of "who" for the API.
    fn user(&self, headers: &HeaderMap) -> Result<String, ApiError> {
        cookie_token(headers)
            .and_then(|t| self.sessions.lock().unwrap().user(t, Instant::now()))
            .ok_or_else(|| err(StatusCode::UNAUTHORIZED, "not signed in"))
    }
}

struct ApiError(StatusCode, String);

fn err(status: StatusCode, message: impl Into<String>) -> ApiError {
    ApiError(status, message.into())
}

/// For failures of Bens Chat / mautrix: logged, and passed on as 502.
fn upstream(what: &str, e: impl std::fmt::Display) -> ApiError {
    tracing::warn!("setup site: {what}: {e}");
    err(StatusCode::BAD_GATEWAY, format!("{what}: {e}"))
}

fn unreachable_bridge(network: &str, e: impl std::fmt::Display) -> ApiError {
    let what = format!("couldn't reach the {} bridge", network_label(network));
    upstream(&what, e)
}

fn no_store(mut res: Response) -> Response {
    res.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        no_store((self.0, Json(json!({"ok": false, "error": self.1}))).into_response())
    }
}

/// `{"ok": true, ...fields}`.
fn ok(mut v: Value) -> Response {
    v["ok"] = Value::Bool(true);
    no_store(Json(v).into_response())
}

type ApiResult = Result<Response, ApiError>;

/// Our own rejection text: axum's echoes parts of the body back.
fn body<T>(b: Result<Json<T>, JsonRejection>) -> Result<T, ApiError> {
    b.map(|Json(v)| v)
        .map_err(|_| err(StatusCode::BAD_REQUEST, "bad request"))
}

pub fn router(st: Arc<State>) -> Router {
    let dir = st.cfg.setup_ui_dir.clone();
    with_static(api(Web::new(st)), Path::new(&dir))
}

fn api(w: Web) -> Router {
    Router::new()
        .route("/api/login", post(login))
        .route("/api/logout", post(logout))
        .route("/api/status", get(status))
        .route("/api/link/whatsapp", post(link_whatsapp))
        .route("/api/link/gmessages", post(link_gmessages))
        .route("/api/link/gmessages/check", post(link_gmessages_check))
        .route("/api/link/state", get(link_state))
        .route("/api/link/cancel", post(link_cancel))
        .route("/api/disconnect/whatsapp", post(disconnect_whatsapp))
        .route("/api/disconnect/gmessages", post(disconnect_gmessages))
        // never fall through to index.html for API typos
        .route("/api", any(not_found))
        .route("/api/{*rest}", any(not_found))
        .with_state(w)
}

/// The site at `/`, with `index.html` for any other path so the app's own
/// routes work on reload. Without the files only the API is served.
fn with_static(api: Router, dir: &Path) -> Router {
    let index = dir.join("index.html");
    let app = if index.is_file() {
        api.fallback_service(
            ServeDir::new(dir)
                .precompressed_br()
                .precompressed_gzip()
                .fallback(ServeFile::new(index)),
        )
    } else {
        tracing::warn!(
            dir = %dir.display(),
            "setup site files not found (no index.html); serving only /api"
        );
        api.fallback(|| async { (StatusCode::NOT_FOUND, "setup site not installed") })
    };
    app.layer(axum::middleware::map_response(security_headers))
}

async fn security_headers(mut res: Response) -> Response {
    let h = res.headers_mut();
    h.insert("x-frame-options", HeaderValue::from_static("DENY"));
    h.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    h.insert("referrer-policy", HeaderValue::from_static("no-referrer"));
    res
}

async fn not_found() -> ApiError {
    err(StatusCode::NOT_FOUND, "no such endpoint")
}

#[derive(Deserialize)]
struct LoginRequest {
    username: String,
    password: String,
}

async fn login(
    AxState(w): AxState<Web>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    b: Result<Json<LoginRequest>, JsonRejection>,
) -> ApiResult {
    let req = body(b)?;
    if req.username.is_empty() || req.password.is_empty() {
        return Err(err(
            StatusCode::BAD_REQUEST,
            "enter your username and password",
        ));
    }
    if req.username.len() > 200 || req.password.len() > 1000 {
        return Err(err(StatusCode::BAD_REQUEST, "bad request"));
    }
    let ip = client_ip(peer.ip(), &headers);
    let allowed = {
        let mut lim = w.limiter.lock().unwrap();
        let now = Instant::now();
        lim.allow(&format!("ip:{ip}"), now) && lim.allow(&format!("user:{}", req.username), now)
    };
    if !allowed {
        tracing::warn!(%ip, user = req.username, "setup site: sign-in rate limited");
        return Err(err(
            StatusCode::TOO_MANY_REQUESTS,
            "too many sign-in attempts, try again in 15 minutes",
        ));
    }
    let user = match w.st.bc.check_login(&req.username, &req.password).await {
        Ok(Some(user)) => user,
        Ok(None) => {
            tracing::info!(%ip, user = req.username, "setup site: wrong login");
            return Err(err(
                StatusCode::UNAUTHORIZED,
                "username or password is wrong",
            ));
        }
        Err(e) => return Err(upstream("couldn't reach Bens Chat", e)),
    };
    let token = w.sessions.lock().unwrap().create(&user, Instant::now());
    tracing::info!(%ip, user, "setup site: signed in");
    let mut res = ok(json!({"user": user}));
    let cookie = session_cookie(&token, SESSION_TTL.as_secs(), w.st.cfg.setup_cookie_secure);
    res.headers_mut().insert(
        header::SET_COOKIE,
        HeaderValue::from_str(&cookie).expect("cookie is ascii"),
    );
    Ok(res)
}

async fn logout(AxState(w): AxState<Web>, headers: HeaderMap) -> ApiResult {
    if let Some(t) = cookie_token(&headers) {
        w.sessions.lock().unwrap().remove(t);
    }
    let mut res = ok(json!({}));
    let cookie = session_cookie("", 0, w.st.cfg.setup_cookie_secure);
    res.headers_mut().insert(
        header::SET_COOKIE,
        HeaderValue::from_str(&cookie).expect("cookie is ascii"),
    );
    Ok(res)
}

async fn status(AxState(w): AxState<Web>, headers: HeaderMap) -> ApiResult {
    let user = w.user(&headers)?;
    let linking = w.st.linking.lock().unwrap().active_network(&user);
    // one after the other: both may have to create the user's puppet
    let whatsapp = network_status(&w, &user, "whatsapp", linking).await;
    let gmessages = network_status(&w, &user, "gmessages", linking).await;
    Ok(ok(json!({
        "user": user,
        "linking": linking,
        "whatsapp": whatsapp,
        "gmessages": gmessages,
    })))
}

/// A bridge that doesn't answer is `unavailable`, so it doesn't hide the
/// other network.
async fn network_status(w: &Web, user: &str, network: &str, linking: Option<&str>) -> Value {
    if linking == Some(network) {
        return json!({"status": "linking", "accounts": []});
    }
    let logins = async { setup::prov_for(&w.st, user, network).await?.logins().await }.await;
    let logins = match logins {
        Ok(logins) => logins,
        Err(e) => {
            tracing::warn!(network, "setup site: status: {e}");
            return json!({"status": "unavailable", "accounts": []});
        }
    };
    let connected = logins.iter().any(|l| !setup::is_dead(&l.state));
    let accounts: Vec<Value> = logins
        .iter()
        .map(|l| json!({"name": l.name, "state": l.state}))
        .collect();
    json!({
        "status": if connected { "connected" } else { "not_connected" },
        "accounts": accounts,
    })
}

/// `{"state": ..., "network": ...}` for the user's login (`idle` if none).
fn state_json(w: &Web, user: &str) -> Value {
    match w.st.linking.lock().unwrap().view(user, Instant::now()) {
        Some((network, state)) => {
            let mut v = serde_json::to_value(state).unwrap_or(Value::Null);
            v["network"] = network.into();
            v
        }
        None => json!({"state": "idle"}),
    }
}

/// The answer when `running` is already being linked: its state if that is
/// what was asked for, else 409.
fn resume(w: &Web, user: &str, network: &str, running: &str) -> ApiResult {
    if running != network {
        return Err(err(
            StatusCode::CONFLICT,
            format!(
                "You're already connecting {}; finish or cancel that first.",
                network_label(running)
            ),
        ));
    }
    let mut v = state_json(w, user);
    v["resumed"] = Value::Bool(true);
    Ok(ok(v))
}

/// Start `flow` unless a login is running or the network is connected.
async fn begin_link(
    w: &Web,
    user: &str,
    network: &'static str,
    flow: &str,
    seed: Seed,
) -> ApiResult {
    // Checked here too (drive_link checks again) so the page can say so
    // instead of showing a login that fails right away.
    let live = async {
        let p = setup::prov_for(&w.st, user, network).await?;
        setup::clear_dead_logins(&p, user, network).await
    }
    .await
    .map_err(|e| unreachable_bridge(network, e))?;
    if let Some(l) = live.first() {
        return Err(err(
            StatusCode::CONFLICT,
            format!(
                "{} is already connected ({}). Disconnect it first to switch accounts.",
                network_label(network),
                l.name
            ),
        ));
    }

    match setup::start_link(&w.st, user, network, Some(flow.to_owned()), seed, Sink::Web) {
        Ok(()) => {
            let mut v = state_json(w, user);
            v["resumed"] = Value::Bool(false);
            Ok(ok(v))
        }
        // another login got in between the caller's check and now
        Err(running) => resume(w, user, network, running),
    }
}

#[derive(Deserialize)]
struct WhatsAppRequest {
    phone: String,
}

async fn link_whatsapp(
    AxState(w): AxState<Web>,
    headers: HeaderMap,
    b: Result<Json<WhatsAppRequest>, JsonRejection>,
) -> ApiResult {
    let user = w.user(&headers)?;
    let req = body(b)?;
    // bound first: an `if let` would hold the lock while `resume` takes it
    let running = w.st.linking.lock().unwrap().active_network(&user);
    if let Some(running) = running {
        return resume(&w, &user, "whatsapp", running);
    }
    let phone =
        setup::normalize_phone(req.phone.trim()).map_err(|e| err(StatusCode::BAD_REQUEST, e))?;
    let seed = Seed {
        phone: Some(phone),
        cookies: None,
    };
    begin_link(&w, &user, "whatsapp", "phone", seed).await
}

/// No `Debug`: the cookies are as good as the user's Google session.
#[derive(Deserialize)]
struct GMessagesRequest {
    cookies: String,
}

async fn link_gmessages(
    AxState(w): AxState<Web>,
    headers: HeaderMap,
    b: Result<Json<GMessagesRequest>, JsonRejection>,
) -> ApiResult {
    let user = w.user(&headers)?;
    let req = body(b)?;
    let running = w.st.linking.lock().unwrap().active_network(&user);
    if let Some(running) = running {
        return resume(&w, &user, "gmessages", running);
    }
    if req.cookies.trim().is_empty() {
        return Err(err(
            StatusCode::BAD_REQUEST,
            "Paste the copied cURL command first.",
        ));
    }
    if req.cookies.len() > MAX_COOKIES {
        return Err(err(
            StatusCode::BAD_REQUEST,
            "That's too long. Copy only the “config” request, not all of them.",
        ));
    }
    let seed = Seed {
        phone: None,
        cookies: Some(req.cookies),
    };
    begin_link(&w, &user, "gmessages", "google", seed).await
}

#[derive(Deserialize)]
struct CheckRequest {
    result: String,
}

async fn link_gmessages_check(
    AxState(w): AxState<Web>,
    headers: HeaderMap,
    b: Result<Json<CheckRequest>, JsonRejection>,
) -> ApiResult {
    let user = w.user(&headers)?;
    let req = body(b)?;
    if req.result.len() > MAX_COOKIES {
        return Err(err(StatusCode::BAD_REQUEST, "That's too long."));
    }
    // a bad paste leaves the login waiting, so the user can try again
    let token = setup::parse_check(&req.result).map_err(|e| err(StatusCode::BAD_REQUEST, e))?;
    if !w.st.linking.lock().unwrap().answer_check(&user, token) {
        return Err(err(
            StatusCode::CONFLICT,
            "That connection isn't waiting for a security check any more.",
        ));
    }
    Ok(ok(state_json(&w, &user)))
}

async fn link_state(AxState(w): AxState<Web>, headers: HeaderMap) -> ApiResult {
    let user = w.user(&headers)?;
    Ok(ok(state_json(&w, &user)))
}

async fn link_cancel(AxState(w): AxState<Web>, headers: HeaderMap) -> ApiResult {
    let user = w.user(&headers)?;
    let cancelled = setup::cancel_link(&w.st, &user, None).is_some();
    Ok(ok(json!({"cancelled": cancelled})))
}

async fn disconnect_whatsapp(w: AxState<Web>, headers: HeaderMap) -> ApiResult {
    disconnect(w, headers, "whatsapp").await
}

async fn disconnect_gmessages(w: AxState<Web>, headers: HeaderMap) -> ApiResult {
    disconnect(w, headers, "gmessages").await
}

async fn disconnect(
    AxState(w): AxState<Web>,
    headers: HeaderMap,
    network: &'static str,
) -> ApiResult {
    let user = w.user(&headers)?;
    match setup::disconnect_network(&w.st, &user, network).await {
        Ok(Disconnected::Done(names)) => Ok(ok(json!({"disconnected": names}))),
        Ok(Disconnected::NotConnected) => Err(err(
            StatusCode::CONFLICT,
            format!("{} isn't connected.", network_label(network)),
        )),
        Ok(Disconnected::Busy(running)) => Err(err(
            StatusCode::CONFLICT,
            format!(
                "A {} login is in progress; cancel it first.",
                network_label(running)
            ),
        )),
        Err(e) => Err(unreachable_bridge(network, e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    #[test]
    fn sessions_expire() {
        let mut s = Sessions::default();
        let t0 = Instant::now();
        let token = s.create("alice", t0);
        assert_eq!(token.len(), 64);
        assert_eq!(s.user(&token, t0).as_deref(), Some("alice"));
        assert_eq!(
            s.user(&token, t0 + SESSION_TTL - Duration::from_secs(1))
                .as_deref(),
            Some("alice")
        );
        assert_eq!(s.user(&token, t0 + SESSION_TTL), None);
        assert_eq!(s.user("guess", t0), None);
        // expired sessions are dropped when the next one is created
        let other = s.create("bob", t0 + SESSION_TTL);
        assert_eq!(s.0.len(), 1);
        s.remove(&other);
        assert_eq!(s.user(&other, t0), None);
    }

    #[test]
    fn rate_limits() {
        let mut lim = RateLimiter::new(10, LOGIN_WINDOW);
        let t0 = Instant::now();
        for _ in 0..10 {
            assert!(lim.allow("ip:1.2.3.4", t0));
        }
        assert!(!lim.allow("ip:1.2.3.4", t0 + Duration::from_secs(60)));
        assert!(lim.allow("user:alice", t0), "keys are independent");
        assert!(lim.allow("ip:1.2.3.4", t0 + LOGIN_WINDOW));
    }

    #[test]
    fn client_ips() {
        let mut h = HeaderMap::new();
        h.insert("cf-connecting-ip", "203.0.113.7".parse().unwrap());
        h.insert("x-forwarded-for", "198.51.100.1".parse().unwrap());
        let tunnel: IpAddr = "172.18.0.5".parse().unwrap();
        let outside: IpAddr = "198.51.100.9".parse().unwrap();
        assert_eq!(
            client_ip(tunnel, &h),
            "203.0.113.7".parse::<IpAddr>().unwrap()
        );
        assert_eq!(client_ip(outside, &h), outside);
        assert_eq!(client_ip(tunnel, &HeaderMap::new()), tunnel);
    }

    #[test]
    fn cookies() {
        let mut h = HeaderMap::new();
        h.insert(
            header::COOKIE,
            "other=1; bc_setup=abc123; bc_setupx=no".parse().unwrap(),
        );
        assert_eq!(cookie_token(&h), Some("abc123"));
        assert_eq!(cookie_token(&HeaderMap::new()), None);
        let c = session_cookie("t", 3600, true);
        assert!(c.contains("HttpOnly") && c.contains("SameSite=Strict") && c.ends_with("Secure"));
        assert!(!session_cookie("t", 3600, false).contains("Secure"));
    }

    async fn test_state(ui_dir: &str) -> Arc<State> {
        test_state_at(ui_dir, "http://127.0.0.1:9").await
    }

    /// `url` stands in for the homeserver, Bens Chat and both bridges.
    async fn test_state_at(ui_dir: &str, url: &str) -> Arc<State> {
        let cfg = crate::config::Config {
            homeserver: url.into(),
            server_name: "bridge.test".into(),
            as_token: "as".into(),
            hs_token: "hs".into(),
            listen: "127.0.0.1:0".parse().unwrap(),
            database_url: "sqlite::memory:".into(),
            bc_url: url.into(),
            bc_user: "msg_bot".into(),
            bc_password: "x".into(),
            puppet_prefix: "bc_".into(),
            whatsapp_provision: url.into(),
            gmessages_provision: url.into(),
            provision_secret: "s".into(),
            initial_copy_delay_secs: 0,
            setup_listen: None,
            setup_ui_dir: ui_dir.into(),
            setup_cookie_secure: true,
        };
        let http = reqwest::Client::new();
        Arc::new(State {
            db: crate::db::Db::open(&cfg.database_url).await.unwrap(),
            mx: crate::matrix::Matrix::new(&cfg, http.clone()),
            bc: crate::benschat::BensChat::new(&cfg, http),
            cfg,
            linking: Mutex::new(setup::Links::default()),
        })
    }

    async fn call(app: &Router, req: Request<Body>) -> (StatusCode, Value) {
        let res = app.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    #[tokio::test]
    async fn user_comes_from_session_only() {
        let st = test_state("/nonexistent").await;
        // alice has a WhatsApp login waiting for its code
        setup::test_install(&st, "alice", "whatsapp", "ALIC-CODE", "+14155550100");
        let w = Web::new(st.clone());
        let alice = w.sessions.lock().unwrap().create("alice", Instant::now());
        let app = with_static(api(w), Path::new("/nonexistent"));

        // naming another user in the body changes nothing: alice's login is used
        let req = Request::post("/api/link/whatsapp")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::COOKIE, format!("{COOKIE}={alice}"))
            .body(Body::from(
                r#"{"phone": "+1 555 010 0100", "user": "mallory", "username": "mallory"}"#,
            ))
            .unwrap();
        let (status, v) = call(&app, req).await;
        assert_eq!(status, StatusCode::OK, "{v}");
        assert_eq!(v["resumed"], true);
        assert_eq!(v["state"], "code");
        assert_eq!(v["code"], "ALIC-CODE");
        assert!(
            st.linking
                .lock()
                .unwrap()
                .active_network("mallory")
                .is_none()
        );

        // no session, or a made-up one: 401, even with a user in the body
        for cookie in [None, Some("bc_setup=forged")] {
            let mut req =
                Request::post("/api/link/cancel").header(header::CONTENT_TYPE, "application/json");
            if let Some(c) = cookie {
                req = req.header(header::COOKIE, c);
            }
            let (status, v) =
                call(&app, req.body(Body::from(r#"{"user":"alice"}"#)).unwrap()).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED);
            assert_eq!(v, json!({"ok": false, "error": "not signed in"}));
        }
        assert_eq!(
            st.linking.lock().unwrap().active_network("alice"),
            Some("whatsapp")
        );

        // with the session: state, then cancel acts on alice
        let get = |path: &str| {
            Request::get(path)
                .header(header::COOKIE, format!("{COOKIE}={alice}"))
                .body(Body::empty())
                .unwrap()
        };
        let (_, v) = call(&app, get("/api/link/state")).await;
        assert_eq!(v["network"], "whatsapp");
        assert_eq!(v["phone_label"], "+1 4155550100 (US/Canada)");
        let req = Request::post("/api/link/cancel")
            .header(header::COOKIE, format!("{COOKIE}={alice}"))
            .body(Body::empty())
            .unwrap();
        let (_, v) = call(&app, req).await;
        assert_eq!(v, json!({"ok": true, "cancelled": true}));
        let (_, v) = call(&app, get("/api/link/state")).await;
        assert_eq!(v, json!({"ok": true, "state": "idle"}));

        // unknown API paths are JSON 404s, not the SPA
        let (status, v) = call(&app, get("/api/nope")).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(v["ok"], false);
    }

    #[tokio::test]
    async fn bad_phone_is_refused_with_hint() {
        let st = test_state("/nonexistent").await;
        let w = Web::new(st);
        let alice = w.sessions.lock().unwrap().create("alice", Instant::now());
        let app = api(w);
        let req = Request::post("/api/link/whatsapp")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::COOKIE, format!("{COOKIE}={alice}"))
            .body(Body::from(r#"{"phone": "+800 1234 5678"}"#))
            .unwrap();
        let (status, v) = call(&app, req).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(v["error"].as_str().unwrap().contains("country code"), "{v}");
    }

    fn post_json(path: &str, token: &str, v: Value) -> Request<Body> {
        Request::post(path)
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::COOKIE, format!("{COOKIE}={token}"))
            .body(Body::from(v.to_string()))
            .unwrap()
    }

    #[tokio::test]
    async fn gmessages_requests_are_checked() {
        let st = test_state("/nonexistent").await;
        let w = Web::new(st.clone());
        let alice = w.sessions.lock().unwrap().create("alice", Instant::now());
        let app = api(w);
        let path = "/api/link/gmessages";

        let (status, _) = call(&app, post_json(path, "forged", json!({"cookies": "SID=a"}))).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        for bad in [" ".to_owned(), "x".repeat(MAX_COOKIES + 1)] {
            let (status, _) = call(&app, post_json(path, &alice, json!({"cookies": bad}))).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
        }

        // one login at a time, whichever network
        setup::test_install(&st, "alice", "whatsapp", "ALIC-CODE", "+14155550100");
        let (status, v) = call(&app, post_json(path, &alice, json!({"cookies": "SID=a"}))).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert!(v["error"].as_str().unwrap().contains("WhatsApp"), "{v}");
    }

    /// The whole website flow against a fake homeserver + mautrix-gmessages.
    #[tokio::test]
    async fn gmessages_links_from_pasted_cookies() {
        let got = Arc::new(Mutex::new(Value::Null));
        let tapped = Arc::new(tokio::sync::Notify::new());
        let checked = Arc::new(Mutex::new(Value::Null));
        let (g, c, t) = (got.clone(), checked.clone(), tapped.clone());
        let fake = Router::new()
            .route(
                "/_matrix/provision/v3/whoami",
                get(|| async { Json(json!({"logins": []})) }),
            )
            .route(
                "/_matrix/provision/v3/login/flows",
                get(|| async { Json(json!({"flows": [{"id": "google"}]})) }),
            )
            .route(
                "/_matrix/provision/v3/login/start/google",
                post(|| async {
                    Json(json!({"login_id": "l", "step_id": "c", "type": "cookies",
                        "cookies": {"fields": [
                            {"id": "SID", "required": true},
                            {"id": "OSID", "required": true}]}}))
                }),
            )
            .route(
                "/_matrix/provision/v3/login/step/l/c/cookies",
                post(move |Json(v): Json<Value>| async move {
                    *g.lock().unwrap() = v;
                    Json(json!({"login_id": "l", "step_id": "b", "type": "cookies",
                        "cookies": {"extract_js": "(async () => 1)()\n", "fields": [
                            {"id": "botguard_token", "required": true}]}}))
                }),
            )
            .route(
                "/_matrix/provision/v3/login/step/l/b/cookies",
                post(move |Json(v): Json<Value>| async move {
                    *c.lock().unwrap() = v;
                    Json(
                        json!({"login_id": "l", "step_id": "e", "type": "display_and_wait",
                        "display_and_wait": {"type": "emoji", "data": "🦊"}}),
                    )
                }),
            )
            .route(
                "/_matrix/provision/v3/login/step/l/e/display_and_wait",
                post(move || async move {
                    t.notified().await;
                    Json(json!({"login_id": "l", "step_id": "d", "type": "complete"}))
                }),
            )
            // the homeserver's puppet registration
            .fallback(|| async { Json(json!({})) });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, fake).await });

        let st = test_state_at("/nonexistent", &url).await;
        let w = Web::new(st);
        let alice = w.sessions.lock().unwrap().create("alice", Instant::now());
        let app = api(w);
        let wait_for = async |want: &str| {
            for _ in 0..200 {
                let req = Request::get("/api/link/state")
                    .header(header::COOKIE, format!("{COOKIE}={alice}"))
                    .body(Body::empty())
                    .unwrap();
                let (_, v) = call(&app, req).await;
                if v["state"] == want {
                    return v;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            panic!("never got to {want}");
        };
        let path = "/api/link/gmessages";

        // an incomplete paste fails with what's missing, and can be retried
        let (status, v) = call(&app, post_json(path, &alice, json!({"cookies": "SID=a"}))).await;
        assert_eq!(status, StatusCode::OK, "{v}");
        let v = wait_for("failed").await;
        assert!(v["message"].as_str().unwrap().contains("OSID"), "{v}");

        let curl = "curl 'https://messages.google.com/web/config' -b 'NID=n; SID=a; OSID=b'";
        let (status, v) = call(&app, post_json(path, &alice, json!({"cookies": curl}))).await;
        assert_eq!(status, StatusCode::OK, "{v}");

        // Google's browser check: a bad result can be corrected
        let v = wait_for("check").await;
        assert!(v["script"].as_str().unwrap().contains("(async () => 1)()"));
        let check = "/api/link/gmessages/check";
        let (status, _) = call(&app, post_json(check, &alice, json!({"result": "x"}))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let result = r#"{"token":"t","salt":"s"}"#;
        let (status, v) = call(&app, post_json(check, &alice, json!({"result": result}))).await;
        assert_eq!(status, StatusCode::OK, "{v}");
        assert_eq!(v["state"], "waiting");

        let v = wait_for("emoji").await;
        assert_eq!(*checked.lock().unwrap(), json!({"botguard_token": result}));
        let (status, _) = call(&app, post_json(check, &alice, json!({"result": result}))).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(v["emoji"], "🦊");
        assert_eq!(v["network"], "gmessages");
        assert_eq!(*got.lock().unwrap(), json!({"SID": "a", "OSID": "b"}));

        tapped.notify_one();
        assert_eq!(wait_for("done").await["network"], "gmessages");
    }

    #[tokio::test]
    async fn serves_site_with_spa_fallback() {
        let dir = std::env::temp_dir().join(format!("bc-setup-ui-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("index.html"), "<html>app</html>").unwrap();
        std::fs::write(dir.join("app.js"), "js").unwrap();
        let st = test_state(dir.to_str().unwrap()).await;
        let app = router(st);
        for (path, body) in [
            ("/", "<html>app</html>"),
            ("/app.js", "js"),
            ("/some/route", "<html>app</html>"),
        ] {
            let res = app
                .clone()
                .oneshot(Request::get(path).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::OK, "{path}");
            assert_eq!(res.headers()["x-frame-options"], "DENY");
            let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
                .await
                .unwrap();
            assert_eq!(bytes, body.as_bytes(), "{path}");
        }
        std::fs::remove_dir_all(&dir).ok();
    }
}
