//! The setup website (PLAN.md Phase 4, "Option B"): a second listener
//! (`SETUP_LISTEN_ADDR`, default `0.0.0.0:29401`) that serves the bundled
//! Dioxus site from `SETUP_UI_DIR` at `/` and a small JSON API under `/api`.
//! Users sign in with their Bens Chat login and link WhatsApp; the linking
//! itself is the same engine as the `msg_bot` chat (`setup`), with the web
//! sink. Google Messages stays chat-only.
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
//! | 400 | malformed body, bad phone number (the error has the hint) |
//! | 401 | no or expired session; wrong username or password on login |
//! | 404 | unknown `/api/...` path |
//! | 409 | already connected / not connected / another login running |
//! | 429 | too many sign-in attempts |
//! | 502 | Bens Chat or the WhatsApp bridge couldn't be reached / failed |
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
//!     "whatsapp": {"status": "connected" | "not_connected" | "linking",
//!                  "accounts": [{"name": "+14155550100", "state": "CONNECTED"}]}}`.
//!   `linking` is the login running for this user (from the site or the
//!   chat); `accounts` is empty while `status` is `linking`.
//! - `POST /api/link/whatsapp` `{"phone": "+1 415 555 0100"}` → the same
//!   shape as `GET /api/link/state` plus `"resumed": bool`. `resumed: true`:
//!   a WhatsApp login was already running for this user (e.g. started in the
//!   chat) and is returned instead of starting a second; the phone is then
//!   ignored. Errors: 400 bad number, 409 already connected, 409 a Google
//!   Messages login is running.
//! - `GET /api/link/state` → `{"ok": true, "state": ...}` with
//!   - `"idle"`: no WhatsApp login running and none finished recently,
//!   - `"waiting"`: started, no code yet,
//!   - `"code"`, plus `"code": "ABCD-EFGH"`, `"phone": "+14155550100"`,
//!     `"phone_label": "+1 4155550100 (US/Canada)"`,
//!   - `"done"`, plus `"message"` (e.g. "✅ WhatsApp connected (…)…"),
//!   - `"failed"`, plus `"message"` (timeout, mautrix error, …).
//!
//!   `done`/`failed` stay readable for 30 minutes or until a new login
//!   starts. Poll every ~2 s while `waiting`/`code`.
//! - `POST /api/link/cancel` (no body) → `{"ok": true, "cancelled": bool}`;
//!   afterwards the state is `idle`.
//! - `POST /api/disconnect/whatsapp` (no body) →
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
use crate::setup::{self, Disconnected, Sink};

const COOKIE: &str = "bc_setup";
const SESSION_TTL: Duration = Duration::from_secs(60 * 60);
/// Sign-in attempts per client IP and per username.
const LOGIN_LIMIT: usize = 10;
const LOGIN_WINDOW: Duration = Duration::from_secs(15 * 60);
/// Keys the limiter tracks at most; beyond that new keys are refused rather
/// than letting someone grow the map without bound.
const LIMITER_MAX_KEYS: usize = 10_000;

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
        .route("/api/link/state", get(link_state))
        .route("/api/link/cancel", post(link_cancel))
        .route("/api/disconnect/whatsapp", post(disconnect_whatsapp))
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
    let whatsapp = if linking == Some("whatsapp") {
        json!({"status": "linking", "accounts": []})
    } else {
        let logins = async {
            setup::prov_for(&w.st, &user, "whatsapp")
                .await?
                .logins()
                .await
        }
        .await
        .map_err(|e| upstream("couldn't reach the WhatsApp bridge", e))?;
        let connected = logins.iter().any(|l| !setup::is_dead(&l.state));
        let accounts: Vec<Value> = logins
            .iter()
            .map(|l| json!({"name": l.name, "state": l.state}))
            .collect();
        json!({
            "status": if connected { "connected" } else { "not_connected" },
            "accounts": accounts,
        })
    };
    Ok(ok(
        json!({"user": user, "linking": linking, "whatsapp": whatsapp}),
    ))
}

/// `{"state": ...}` for the user's WhatsApp login (`idle` if none).
fn state_json(w: &Web, user: &str) -> Value {
    match w.st.linking.lock().unwrap().view(user, Instant::now()) {
        Some(("whatsapp", state)) => serde_json::to_value(state).unwrap_or(Value::Null),
        _ => json!({"state": "idle"}),
    }
}

#[derive(Deserialize)]
struct LinkRequest {
    phone: String,
}

async fn link_whatsapp(
    AxState(w): AxState<Web>,
    headers: HeaderMap,
    b: Result<Json<LinkRequest>, JsonRejection>,
) -> ApiResult {
    let user = w.user(&headers)?;
    let req = body(b)?;
    let resume = |w: &Web, running: &str| -> ApiResult {
        if running != "whatsapp" {
            return Err(err(
                StatusCode::CONFLICT,
                format!(
                    "You're connecting {} in the chat with the bridge account; finish or cancel that first.",
                    crate::config::network_label(running)
                ),
            ));
        }
        let mut v = state_json(w, &user);
        v["resumed"] = Value::Bool(true);
        Ok(ok(v))
    };
    // bound first: an `if let` would hold the lock while `resume` takes it
    let running = w.st.linking.lock().unwrap().active_network(&user);
    if let Some(running) = running {
        return resume(&w, running);
    }
    let phone =
        setup::normalize_phone(req.phone.trim()).map_err(|e| err(StatusCode::BAD_REQUEST, e))?;

    // Checked here too (drive_link checks again) so the page can say so
    // instead of showing a login that fails right away.
    let live = async {
        let p = setup::prov_for(&w.st, &user, "whatsapp").await?;
        setup::clear_dead_logins(&p, &user, "whatsapp").await
    }
    .await
    .map_err(|e| upstream("couldn't reach the WhatsApp bridge", e))?;
    if let Some(l) = live.first() {
        return Err(err(
            StatusCode::CONFLICT,
            format!(
                "WhatsApp is already connected ({}). Disconnect it first to switch numbers.",
                l.name
            ),
        ));
    }

    match setup::start_link(
        &w.st,
        &user,
        "whatsapp",
        Some("phone".to_owned()),
        Some(phone),
        Sink::Web,
    ) {
        Ok(()) => {
            let mut v = state_json(&w, &user);
            v["resumed"] = Value::Bool(false);
            Ok(ok(v))
        }
        // another login got in between the check above and now
        Err(running) => resume(&w, running),
    }
}

async fn link_state(AxState(w): AxState<Web>, headers: HeaderMap) -> ApiResult {
    let user = w.user(&headers)?;
    Ok(ok(state_json(&w, &user)))
}

async fn link_cancel(AxState(w): AxState<Web>, headers: HeaderMap) -> ApiResult {
    let user = w.user(&headers)?;
    let cancelled = setup::cancel_link(&w.st, &user, Some("whatsapp")).is_some();
    Ok(ok(json!({"cancelled": cancelled})))
}

async fn disconnect_whatsapp(AxState(w): AxState<Web>, headers: HeaderMap) -> ApiResult {
    let user = w.user(&headers)?;
    match setup::disconnect_network(&w.st, &user, "whatsapp").await {
        Ok(Disconnected::Done(names)) => Ok(ok(json!({"disconnected": names}))),
        Ok(Disconnected::NotConnected) => {
            Err(err(StatusCode::CONFLICT, "WhatsApp isn't connected."))
        }
        Ok(Disconnected::Busy(running)) => Err(err(
            StatusCode::CONFLICT,
            format!(
                "A {} login is in progress; cancel it first.",
                crate::config::network_label(running)
            ),
        )),
        Err(e) => Err(upstream("couldn't reach the WhatsApp bridge", e)),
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
        let cfg = crate::config::Config {
            homeserver: "http://127.0.0.1:9".into(),
            server_name: "bridge.test".into(),
            as_token: "as".into(),
            hs_token: "hs".into(),
            listen: "127.0.0.1:0".parse().unwrap(),
            database_url: "sqlite::memory:".into(),
            bc_url: "http://127.0.0.1:9".into(),
            bc_user: "msg_bot".into(),
            bc_password: "x".into(),
            puppet_prefix: "bc_".into(),
            whatsapp_provision: "http://127.0.0.1:9".into(),
            gmessages_provision: "http://127.0.0.1:9".into(),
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
