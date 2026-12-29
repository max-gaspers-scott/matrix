//! Bens Chat REST client for the bridge account. Sending goes through the
//! shared crate's `SendMessage::send`; the rest are endpoints the shared
//! crate doesn't wrap.

use bens_chat_shared::{Message, SendMessage};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Mutex;
use uuid::Uuid;

use crate::config::Config;

pub type Error = Box<dyn std::error::Error + Send + Sync>;

pub struct BensChat {
    http: reqwest::Client,
    base: String,
    user: String,
    password: String,
    token: Mutex<Option<String>>,
}

#[derive(Deserialize)]
struct Envelope {
    status: String,
    payload: Option<Value>,
    error: Option<String>,
}

impl BensChat {
    pub fn new(cfg: &Config, http: reqwest::Client) -> Self {
        Self {
            http,
            base: cfg.bc_url.trim_end_matches('/').to_owned(),
            user: cfg.bc_user.clone(),
            password: cfg.bc_password.clone(),
            token: Mutex::new(None),
        }
    }

    pub fn user(&self) -> &str {
        &self.user
    }

    async fn login(&self) -> Result<String, Error> {
        let env: Envelope = self
            .http
            .post(format!("{}/auth/login", self.base))
            .json(&json!({"username": self.user, "password": self.password}))
            .send()
            .await?
            .json()
            .await?;
        match (env.status.as_str(), env.payload) {
            ("success", Some(p)) => p["token"]
                .as_str()
                .map(str::to_owned)
                .ok_or_else(|| "login: no token".into()),
            _ => Err(format!("login failed: {}", env.error.unwrap_or_default()).into()),
        }
    }

    /// Check another user's Bens Chat login (for the setup website). Ok(None):
    /// wrong username or password. Ok(Some(name)): the account's name as Bens
    /// Chat spells it. The password is only forwarded, never kept or logged.
    pub async fn check_login(
        &self,
        username: &str,
        password: &str,
    ) -> Result<Option<String>, Error> {
        let env: Envelope = self
            .http
            .post(format!("{}/auth/login", self.base))
            .json(&json!({"username": username, "password": password}))
            .send()
            .await?
            .json()
            .await?;
        match (env.status.as_str(), env.payload) {
            ("success", Some(p)) => Ok(Some(p["username"].as_str().unwrap_or(username).to_owned())),
            // Bens Chat answers "Invalid username or password" (or a DB
            // error) with status "error"; treat any refusal as a wrong login.
            _ => {
                if let Some(e) = env.error.filter(|e| e != "Invalid username or password") {
                    tracing::warn!("bens chat login check: {e}");
                }
                Ok(None)
            }
        }
    }

    async fn token(&self, refresh: bool) -> Result<String, Error> {
        let mut t = self.token.lock().await;
        if refresh || t.is_none() {
            *t = Some(self.login().await?);
        }
        Ok(t.clone().unwrap_or_default())
    }

    /// Run `f` with a JWT; on failure, log in again once and retry
    /// (covers expired tokens without having to know the expiry).
    async fn with_token<T, F, Fut>(&self, f: F) -> Result<T, Error>
    where
        F: Fn(String) -> Fut,
        Fut: std::future::Future<Output = Result<T, Error>>,
    {
        match f(self.token(false).await?).await {
            Ok(v) => Ok(v),
            Err(e) => {
                tracing::debug!("bens chat call failed ({e}), re-logging in and retrying");
                f(self.token(true).await?).await
            }
        }
    }

    /// Post a message; returns the new message id.
    pub async fn send(&self, parent_id: Option<Uuid>, content: Value) -> Result<Uuid, Error> {
        let url = format!("{}/messages", self.base);
        self.with_token(|token| {
            let msg = SendMessage {
                sender_name: self.user.clone(), // ignored by the server (uses the JWT user)
                parent_id,
                content: content.clone(),
            };
            let url = url.clone();
            async move { msg.send(token, url).await }
        })
        .await
    }

    /// Replace a message's content (`PATCH /messages?id=`); only the
    /// message's sender (the bridge account) may do that. Ok(false): the
    /// server found no such message of ours.
    pub async fn edit(&self, message_id: Uuid, content: Value) -> Result<bool, Error> {
        let url = format!("{}/messages", self.base);
        let v: Value = self
            .with_token(|token| {
                let req = self
                    .http
                    .patch(&url)
                    .query(&[("id", message_id.to_string())])
                    .json(&json!({"content": content}))
                    .bearer_auth(token);
                async move { Ok(req.send().await?.error_for_status()?.json().await?) }
            })
            .await?;
        match v["status"].as_str() {
            Some("success") => Ok(true),
            Some("failed") => Ok(false),
            other => Err(format!("PATCH /messages: status {other:?}").into()),
        }
    }

    /// The chat root plus its whole subtree.
    pub async fn chat_tree(&self, chat_id: Uuid) -> Result<Vec<Message>, Error> {
        let url = format!("{}/messages", self.base);
        let env: Envelope = self
            .with_token(|token| {
                let req = self
                    .http
                    .get(&url)
                    .query(&[("parent", chat_id.to_string())])
                    .bearer_auth(token);
                async move { Ok(req.send().await?.error_for_status()?.json().await?) }
            })
            .await?;
        match (env.status.as_str(), env.payload) {
            ("success", Some(p)) => Ok(serde_json::from_value(p)?),
            _ => Err(format!("GET /messages: {}", env.error.unwrap_or_default()).into()),
        }
    }

    /// Upload a small image (e.g. a QR SVG) and return its object key. The
    /// message content then uses {"url": key}, which the apps render as an
    /// image. Uses the backend's presigned-upload endpoints like the web client.
    pub async fn upload_image(
        &self,
        chat_id: Uuid,
        file_extension: &str,
        content_type: &str,
        bytes: Vec<u8>,
    ) -> Result<String, Error> {
        let url = format!("{}/minio-post", self.base);
        let ext = file_extension.to_owned();
        let v: Value = self
            .with_token(|token| {
                let req = self
                    .http
                    .get(&url)
                    .query(&[
                        ("chat_id", chat_id.to_string()),
                        ("file_extension", ext.clone()),
                    ])
                    .bearer_auth(token);
                async move { Ok(req.send().await?.error_for_status()?.json().await?) }
            })
            .await?;
        if v["status"].as_str() != Some("success") {
            return Err(format!(
                "minio-post: {}",
                v["error"].as_str().unwrap_or("unexpected response")
            )
            .into());
        }
        let upload_url = v["upload_url"]
            .as_str()
            .ok_or("minio-post: missing upload_url")?;
        let object_key = v["object_key"]
            .as_str()
            .ok_or("minio-post: missing object_key")?
            .to_owned();
        let res = self
            .http
            .put(upload_url)
            .header(reqwest::header::CONTENT_TYPE, content_type)
            .body(bytes)
            .send()
            .await?;
        if !res.status().is_success() {
            return Err(format!("image upload failed: {}", res.status()).into());
        }
        Ok(object_key)
    }

    /// Add `user_name` to the chat (the bridge account must be a participant).
    /// Already being a participant counts as success.
    pub async fn add_participant(&self, chat_id: Uuid, user_name: &str) -> Result<(), Error> {
        let url = format!("{}/user-chats", self.base);
        self.with_token(|token| {
            let req = self
                .http
                .post(&url)
                .json(&json!({"chat_id": chat_id, "user_name": user_name}))
                .bearer_auth(token);
            async move {
                let res = req.send().await?;
                let status = res.status();
                let v: Value = res.json().await.unwrap_or(Value::Null);
                let msg = v["res"].as_str().unwrap_or_default();
                if (status.is_success() && msg == "success") || msg.contains("duplicate key") {
                    Ok(())
                } else {
                    Err(format!("POST /user-chats: {status} {msg}").into())
                }
            }
        })
        .await
    }
}
