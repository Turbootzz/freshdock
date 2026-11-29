//! Opt-in Portainer Business Edition redeploy backend (issue #114): updates are
//! applied by Portainer webhooks, so Docker access stays read-only.

pub mod client;
pub mod redeploy;

use std::fmt;
use std::sync::Arc;

use async_trait::async_trait;

use crate::config::Secret;
pub use client::PortainerClient;
pub use redeploy::RedeployTiming;

/// A Portainer webhook token. `Debug` is redacted and there is no `Display`.
#[derive(Clone)]
pub struct WebhookToken(Secret);

impl WebhookToken {
    /// Accept 1 to 64 characters of `[A-Za-z0-9-]`, so a token cannot escape its path segment.
    pub fn parse(raw: &str) -> Option<Self> {
        let ok = (1..=64).contains(&raw.len())
            && raw.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
        ok.then(|| Self(Secret::new(raw)))
    }

    /// The raw token, only for building the trigger URL.
    pub(crate) fn expose(&self) -> &str {
        self.0.expose()
    }
}

impl fmt::Debug for WebhookToken {
    /// Never prints the token.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("WebhookToken([REDACTED])")
    }
}

/// A Docker Compose stack on the configured Portainer environment.
#[derive(Debug, Clone, Default)]
pub struct Stack {
    pub id: u64,
    pub name: String,
    pub endpoint_id: u64,
    /// Portainer reports the stack as mid-deployment (`Status == 3`).
    pub deploying: bool,
    /// Portainer reports the last deploy as failed (`Status == 4`).
    pub failure: Option<StackFailure>,
    pub webhook: Option<WebhookToken>,
    /// A git stack's `AutoUpdate.ForceUpdate` (Force redeployment).
    pub force_update: Option<bool>,
    /// A git stack's `AutoUpdate.ForcePullImage` (Re-pull image).
    pub force_pull: Option<bool>,
    /// The newest entry of the stack's deploy history, when Portainer keeps one.
    pub last_deploy: Option<DeployMark>,
}

/// The newest deploy history entry and the history length, enough to see that a deploy ran.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeployMark {
    pub entries: usize,
    /// Unix seconds on Portainer's clock; only compared with other Portainer marks.
    pub time: i64,
    /// The entry says the stack is active again (`Status == 1`).
    pub active: bool,
}

/// The latest failed deploy entry of a stack, its message already sanitised.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StackFailure {
    /// Unix seconds of the entry, `0` when Portainer kept no history.
    pub time: i64,
    pub message: String,
}

/// Which webhook to fire.
#[derive(Debug, Clone)]
pub enum Webhook {
    Stack(WebhookToken),
    Container(WebhookToken),
}

impl Webhook {
    /// A fixed label for logs and errors.
    pub fn kind(&self) -> &'static str {
        match self {
            Webhook::Stack(_) => "stack webhook",
            Webhook::Container(_) => "container webhook",
        }
    }
}

/// How Portainer answered a webhook POST.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerResult {
    /// 2xx.
    Accepted,
    /// 409: a deployment is already running, or auto-update is unavailable.
    Busy,
    /// No answer in time; the redeploy may still be running.
    TimedOut,
    /// A 5xx after the request was sent; the redeploy may have started anyway.
    ServerError(reqwest::StatusCode),
}

/// The Portainer API surface the redeploy needs; a trait so it can be faked.
#[async_trait]
pub trait PortainerApi: Send + Sync {
    /// Compose stacks on the configured environment.
    async fn stacks(&self) -> Result<Vec<Stack>, PortainerError>;
    /// One stack, for its deployment status.
    async fn stack(&self, id: u64) -> Result<Stack, PortainerError>;
    /// Whether the configured environment exists and this key can see it.
    async fn endpoint_visible(&self) -> Result<bool, PortainerError> {
        Ok(true)
    }
    /// The container webhook for a container id, if one is enabled.
    async fn container_webhook(
        &self,
        container_id: &str,
    ) -> Result<Option<WebhookToken>, PortainerError>;
    /// POST the webhook. Sends no API key and no body.
    async fn trigger(&self, hook: &Webhook) -> Result<TriggerResult, PortainerError>;
}

/// The configured backend as the scheduler carries it.
#[derive(Clone)]
pub struct PortainerBackend {
    pub api: Arc<dyn PortainerApi>,
    pub timing: RedeployTiming,
    pub endpoint_id: u32,
}

impl fmt::Debug for PortainerBackend {
    /// Endpoint id only; the client holds the API key.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PortainerBackend")
            .field("endpoint_id", &self.endpoint_id)
            .finish_non_exhaustive()
    }
}

/// A Portainer request failed. No variant can hold a URL, a token or a body.
#[derive(Debug, thiserror::Error)]
pub enum PortainerError {
    #[error("portainer {op} request failed: {source}")]
    Http {
        op: &'static str,
        #[source]
        source: reqwest::Error,
    },
    #[error("portainer {op}: API key rejected or lacks access (HTTP {status})")]
    Unauthorized {
        op: &'static str,
        status: reqwest::StatusCode,
    },
    #[error("portainer {op} returned HTTP {status}")]
    Status {
        op: &'static str,
        status: reqwest::StatusCode,
    },
    #[error(
        "portainer {op}: unexpected response body (JSON error at line {line}, column {column})"
    )]
    Decode {
        op: &'static str,
        line: usize,
        column: usize,
    },
    #[error("portainer {op}: still busy (HTTP 409) after {attempts} attempts")]
    Busy { op: &'static str, attempts: u32 },
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The trigger URL is built from the token, so only the UUID alphabet passes.
    #[test]
    fn webhook_token_accepts_a_uuid_and_rejects_path_tricks() {
        assert!(WebhookToken::parse("05de31a2-79fa-4644-9c12-faa67e5c49f0").is_some());
        for bad in ["", "../x", "a/b", "a b", "tok?x=1", &"a".repeat(65)] {
            assert!(WebhookToken::parse(bad).is_none(), "{bad:?}");
        }
    }

    /// A token is a bearer secret, so `Debug` must never print it.
    #[test]
    fn webhook_token_debug_is_redacted() {
        let token = WebhookToken::parse("05de31a2-79fa-4644-9c12-faa67e5c49f0").unwrap();
        let debug = format!("{token:?} {:?}", Webhook::Stack(token.clone()));
        assert!(!debug.contains("05de31a2"), "{debug}");
    }
}
