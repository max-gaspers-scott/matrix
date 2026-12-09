//! Client for a mautrix bridge's provisioning API (v3), acting for one
//! Matrix user (a Bens Chat user's puppet). Used by `bc-bridge link` and the
//! in-app setup chat (`setup`).

use serde_json::Value;

use crate::State;

pub type Error = crate::Error;

pub struct Provision {
    /// No timeout: `display_and_wait` steps block until the phone confirms.
    http: reqwest::Client,
    base: String,
    secret: String,
    user_id: String,
}

/// A logged-in account on the network.
#[derive(Debug, Clone)]
pub struct Login {
    pub id: String,
    pub name: String,
    /// e.g. CONNECTED, BAD_CREDENTIALS, TRANSIENT_DISCONNECT
    pub state: String,
}

impl Provision {
    pub fn new(st: &State, network: &str, puppet: &str) -> Result<Self, Error> {
        let base = st
            .cfg
            .provision_url(network)
            .ok_or_else(|| format!("unknown network {network:?}"))?
            .trim_end_matches('/')
            .to_owned();
        if st.cfg.provision_secret.is_empty() {
            return Err("PROVISION_SECRET is not set (run scripts/setup.sh)".into());
        }
        Ok(Self {
            http: reqwest::Client::new(),
            base,
            secret: st.cfg.provision_secret.clone(),
            user_id: puppet.to_owned(),
        })
    }

    async fn call(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<Value, Error> {
        let mut req = self
            .http
            .request(method, format!("{}/_matrix/provision/v3{path}", self.base))
            .bearer_auth(&self.secret)
            .query(&[("user_id", self.user_id.as_str())]);
        if let Some(b) = body {
            req = req.json(&b);
        }
        let res = req.send().await?;
        let status = res.status();
        let v: Value = res.json().await.unwrap_or(Value::Null);
        if status.is_success() {
            Ok(v)
        } else {
            Err(v["error"]
                .as_str()
                .unwrap_or(status.as_str())
                .to_owned()
                .into())
        }
    }

    /// Ids of the login flows the bridge offers (e.g. `qr`, `phone`).
    pub async fn flows(&self) -> Result<Vec<String>, Error> {
        let v = self
            .call(reqwest::Method::GET, "/login/flows", None)
            .await?;
        Ok(v["flows"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|f| f["id"].as_str().map(str::to_owned))
            .collect())
    }

    /// Start a login; returns the first step.
    pub async fn start(&self, flow: &str) -> Result<Value, Error> {
        self.call(reqwest::Method::POST, &format!("/login/start/{flow}"), None)
            .await
    }

    /// Answer `step` (as returned by `start` or a previous `submit`); returns
    /// the next step. Blocks for `display_and_wait` steps.
    pub async fn submit(&self, step: &Value, body: Value) -> Result<Value, Error> {
        let (Some(login), Some(id), Some(kind)) = (
            step["login_id"].as_str(),
            step["step_id"].as_str(),
            step["type"].as_str(),
        ) else {
            return Err(format!("malformed login step: {step}").into());
        };
        self.call(
            reqwest::Method::POST,
            &format!("/login/step/{login}/{id}/{kind}"),
            Some(body),
        )
        .await
    }

    pub async fn logins(&self) -> Result<Vec<Login>, Error> {
        let v = self.call(reqwest::Method::GET, "/whoami", None).await?;
        Ok(v["logins"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|l| {
                Some(Login {
                    id: l["id"].as_str()?.to_owned(),
                    name: l["name"].as_str().unwrap_or_default().to_owned(),
                    state: l["state"]["state_event"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                })
            })
            .collect())
    }

    pub async fn logout(&self, login_id: &str) -> Result<(), Error> {
        self.call(reqwest::Method::POST, &format!("/logout/{login_id}"), None)
            .await
            .map(|_| ())
    }
}
