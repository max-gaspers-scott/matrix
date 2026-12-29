//! Configuration from environment variables (a `.env` in the working
//! directory or any parent is loaded first, so running from the repo picks up
//! the secrets written by `scripts/setup.sh`).

use std::net::SocketAddr;

#[derive(Clone, Debug)]
pub struct Config {
    /// Homeserver client-server API base, e.g. `http://localhost:8008`.
    pub homeserver: String,
    /// Matrix server_name, e.g. `bridge.local`.
    pub server_name: String,
    /// We authenticate to the homeserver with this.
    pub as_token: String,
    /// The homeserver authenticates to us with this.
    pub hs_token: String,
    /// Where the appservice HTTP endpoint listens.
    pub listen: SocketAddr,
    /// SQLite URL for our own state.
    pub database_url: String,
    /// Bens Chat backend base URL.
    pub bc_url: String,
    /// Bens Chat account the bridge posts as (must be a participant of every bridged chat).
    pub bc_user: String,
    pub bc_password: String,
    /// Localpart prefix of our puppets (`@bc_alice:server`). Must match the registration regex.
    pub puppet_prefix: String,
    /// mautrix provisioning API bases.
    pub whatsapp_provision: String,
    pub gmessages_provision: String,
    pub provision_secret: String,
    /// How long after a portal room appears to run the initial copy, so the
    /// mautrix backfill has landed in the room first.
    pub initial_copy_delay_secs: u64,
    /// Where the setup website (`web`) listens; None when
    /// `SETUP_LISTEN_ADDR=off`.
    pub setup_listen: Option<SocketAddr>,
    /// The bundled Dioxus site (`index.html` + assets).
    pub setup_ui_dir: String,
    /// Mark the session cookie `Secure`. Browsers accept Secure cookies on
    /// http://localhost (Chrome, Firefox), so this only needs turning off for
    /// plain-http tests on another host name or in Safari.
    pub setup_cookie_secure: bool,
}

fn var(name: &str, default: Option<&str>) -> Result<String, String> {
    match std::env::var(name) {
        Ok(v) if !v.is_empty() => Ok(v),
        _ => default
            .map(str::to_owned)
            .ok_or_else(|| format!("missing required env var {name}")),
    }
}

impl Config {
    pub fn from_env() -> Result<Self, String> {
        let _ = dotenvy::dotenv();
        let listen = var("LISTEN_ADDR", Some("0.0.0.0:29400"))?;
        let setup_listen = var("SETUP_LISTEN_ADDR", Some("0.0.0.0:29401"))?;
        let setup_listen = match setup_listen.as_str() {
            "off" | "none" | "disabled" => None,
            addr => Some(
                addr.parse()
                    .map_err(|e| format!("bad SETUP_LISTEN_ADDR {addr}: {e}"))?,
            ),
        };
        let bc_url = var("BENS_CHAT_URL", Some("http://localhost:9821"))?;
        // The shared crate's Bot socket reads BENS_CHAT_URL itself and falls
        // back to production; make sure it talks to the same server we do.
        // SAFETY: runs once at startup, before any other thread exists.
        unsafe { std::env::set_var("BENS_CHAT_URL", &bc_url) };
        // The bridge's own Bens Chat account. No defaults: it must be a real,
        // dedicated account (set in .env, which is not tracked by git).
        let bc_user = var("BENS_CHAT_USER", None)?;
        let bc_password = var("BENS_CHAT_PASSWORD", None)?;
        // The shared crate's Bot socket logs in with BOT_PASSWORD.
        // SAFETY: as above.
        unsafe { std::env::set_var("BOT_PASSWORD", &bc_password) };
        Ok(Self {
            homeserver: var("HOMESERVER_URL", Some("http://localhost:8008"))?,
            server_name: var("SERVER_NAME", Some("bridge.local"))?,
            as_token: var("BC_AS_TOKEN", None)?,
            hs_token: var("BC_HS_TOKEN", None)?,
            listen: listen
                .parse()
                .map_err(|e| format!("bad LISTEN_ADDR {listen}: {e}"))?,
            database_url: var("DATABASE_URL", Some("sqlite://data/bridge/bridge.db"))?,
            bc_url,
            // the shared crate's Bot socket joins chats as this user
            bc_user,
            bc_password,
            puppet_prefix: var("PUPPET_PREFIX", Some("bc_"))?,
            whatsapp_provision: var("WHATSAPP_PROVISION_URL", Some("http://localhost:29318"))?,
            gmessages_provision: var("GMESSAGES_PROVISION_URL", Some("http://localhost:29336"))?,
            provision_secret: var("PROVISION_SECRET", Some(""))?,
            initial_copy_delay_secs: var("INITIAL_COPY_DELAY_SECS", Some("30"))?
                .parse()
                .map_err(|e| format!("bad INITIAL_COPY_DELAY_SECS: {e}"))?,
            setup_listen,
            setup_ui_dir: var("SETUP_UI_DIR", Some("/public"))?,
            setup_cookie_secure: match var("SETUP_COOKIE_SECURE", Some("true"))?.as_str() {
                "true" | "1" | "yes" => true,
                "false" | "0" | "no" => false,
                other => return Err(format!("bad SETUP_COOKIE_SECURE {other:?} (true/false)")),
            },
        })
    }

    pub fn provision_url(&self, network: &str) -> Option<&str> {
        match network {
            "whatsapp" => Some(&self.whatsapp_provision),
            "gmessages" => Some(&self.gmessages_provision),
            _ => None,
        }
    }
}

/// Networks we bridge, and how they're labelled in Bens Chat.
pub fn network_label(network: &str) -> &str {
    match network {
        "whatsapp" => "WhatsApp",
        "gmessages" => "Google Messages",
        other => other,
    }
}
