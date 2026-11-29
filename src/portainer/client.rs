//! The reqwest [`PortainerApi`]. Errors drop the URL and the body, so no token
//! can reach a message.

use std::time::Duration;

use async_trait::async_trait;
use reqwest::StatusCode;
use reqwest::header::HeaderValue;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use url::Url;

use super::{
    DeployMark, PortainerApi, PortainerError, Stack, StackFailure, TriggerResult, Webhook,
    WebhookToken,
};
use crate::config::PortainerConfig;

/// Upper bound on one webhook POST; the deploy itself is observed afterwards.
pub const TRIGGER_TIMEOUT: Duration = Duration::from_secs(120);

const STACK_STATUS_ACTIVE: i64 = 1;
const STACK_STATUS_DEPLOYING: i64 = 3;
const STACK_STATUS_ERROR: i64 = 4;
/// Longest Portainer error message freshdock repeats in a log or notification.
const MESSAGE_LIMIT: usize = 200;
const STACK_TYPE_COMPOSE: i64 = 2;
const WEBHOOK_TYPE_SERVICE: i64 = 1;

/// Talks to one Portainer instance about one environment (endpoint).
pub struct PortainerClient {
    http: reqwest::Client,
    base: Url,
    api_key: HeaderValue,
    endpoint_id: u32,
    trigger_timeout: Duration,
}

impl PortainerClient {
    /// `http` should be [`crate::http::client_without_redirects`].
    pub fn new(http: reqwest::Client, cfg: &PortainerConfig) -> Self {
        // Validated at config load; an empty fallback just yields a 401.
        let mut api_key = HeaderValue::from_str(cfg.api_key.expose())
            .unwrap_or_else(|_| HeaderValue::from_static(""));
        api_key.set_sensitive(true);
        Self {
            http,
            base: cfg.url.clone(),
            api_key,
            endpoint_id: cfg.endpoint_id,
            trigger_timeout: cfg.deploy_timeout.min(TRIGGER_TIMEOUT),
        }
    }

    /// The base URL with `segments` appended, each percent-encoded.
    fn url(&self, segments: &[&str]) -> Url {
        let mut url = self.base.clone();
        if let Ok(mut path) = url.path_segments_mut() {
            path.pop_if_empty().extend(segments);
        }
        url
    }

    /// GET an authenticated JSON resource, with an optional `filters` query.
    async fn get_json<T: DeserializeOwned>(
        &self,
        op: &'static str,
        url: Url,
        filters: Option<serde_json::Value>,
    ) -> Result<T, PortainerError> {
        let mut req = self.http.get(url).header("X-API-Key", self.api_key.clone());
        if let Some(filters) = filters {
            req = req.query(&[("filters", filters.to_string())]);
        }
        let resp = req.send().await.map_err(|e| PortainerError::Http {
            op,
            source: e.without_url(),
        })?;
        let status = resp.status();
        if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
            return Err(PortainerError::Unauthorized { op, status });
        }
        if !status.is_success() {
            return Err(PortainerError::Status { op, status });
        }
        let body = resp.bytes().await.map_err(|e| PortainerError::Http {
            op,
            source: e.without_url(),
        })?;
        // A 204 or an empty 200 reads as `null`, which an `Option` accepts.
        let body: &[u8] = if body.trim_ascii().is_empty() {
            b"null"
        } else {
            &body
        };
        serde_json::from_slice(body).map_err(|e| PortainerError::Decode {
            op,
            line: e.line(),
            column: e.column(),
        })
    }
}

#[async_trait]
impl PortainerApi for PortainerClient {
    /// `GET /api/stacks`, filtered to compose stacks on our endpoint on both sides.
    async fn stacks(&self) -> Result<Vec<Stack>, PortainerError> {
        let filters = serde_json::json!({ "EndpointID": self.endpoint_id });
        let dtos: Option<Vec<StackDto>> = self
            .get_json("list stacks", self.url(&["api", "stacks"]), Some(filters))
            .await?;
        Ok(dtos
            .unwrap_or_default()
            .into_iter()
            .filter(|s| {
                s.endpoint_id == u64::from(self.endpoint_id)
                    && matches!(s.kind, 0 | STACK_TYPE_COMPOSE)
            })
            .map(StackDto::into_stack)
            .collect())
    }

    /// `GET /api/stacks/<id>`.
    async fn stack(&self, id: u64) -> Result<Stack, PortainerError> {
        let id = id.to_string();
        let dto: StackDto = self
            .get_json("get stack", self.url(&["api", "stacks", &id]), None)
            .await?;
        Ok(dto.into_stack())
    }

    /// `GET /api/endpoints/<id>`: 404 or 403 means missing or not visible to this key.
    async fn endpoint_visible(&self) -> Result<bool, PortainerError> {
        let op = "get endpoint";
        let id = self.endpoint_id.to_string();
        let resp = self
            .http
            .get(self.url(&["api", "endpoints", &id]))
            .header("X-API-Key", self.api_key.clone())
            .send()
            .await
            .map_err(|e| PortainerError::Http {
                op,
                source: e.without_url(),
            })?;
        match resp.status() {
            status if status.is_success() => Ok(true),
            StatusCode::NOT_FOUND | StatusCode::FORBIDDEN => Ok(false),
            StatusCode::UNAUTHORIZED => Err(PortainerError::Unauthorized {
                op,
                status: StatusCode::UNAUTHORIZED,
            }),
            status => Err(PortainerError::Status { op, status }),
        }
    }

    /// `GET /api/webhooks` filtered by endpoint and the full container id.
    async fn container_webhook(
        &self,
        container_id: &str,
    ) -> Result<Option<WebhookToken>, PortainerError> {
        let filters = serde_json::json!({
            "EndpointID": self.endpoint_id,
            "ResourceID": container_id,
        });
        let dtos: Option<Vec<WebhookDto>> = self
            .get_json(
                "list webhooks",
                self.url(&["api", "webhooks"]),
                Some(filters),
            )
            .await?;
        Ok(dtos
            .unwrap_or_default()
            .into_iter()
            .filter(|w| {
                w.resource_id == container_id
                    && w.endpoint_id == u64::from(self.endpoint_id)
                    && w.kind != Some(WEBHOOK_TYPE_SERVICE)
            })
            .find_map(|w| w.token.as_deref().and_then(WebhookToken::parse)))
    }

    /// POST the bare webhook URL: no API key, no body, deploy-timeout bounded.
    async fn trigger(&self, hook: &Webhook) -> Result<TriggerResult, PortainerError> {
        let op = hook.kind();
        let url = match hook {
            Webhook::Stack(token) => self.url(&["api", "stacks", "webhooks", token.expose()]),
            Webhook::Container(token) => self.url(&["api", "webhooks", token.expose()]),
        };
        match self
            .http
            .post(url)
            .timeout(self.trigger_timeout)
            .send()
            .await
        {
            Ok(resp) if resp.status().is_success() => Ok(TriggerResult::Accepted),
            Ok(resp) if resp.status() == StatusCode::CONFLICT => Ok(TriggerResult::Busy),
            Ok(resp) if resp.status().is_server_error() => {
                Ok(TriggerResult::ServerError(resp.status()))
            }
            Ok(resp) => Err(PortainerError::Status {
                op,
                status: resp.status(),
            }),
            Err(e) if e.is_connect() => Err(PortainerError::Http {
                op,
                source: e.without_url(),
            }),
            Err(e) if e.is_timeout() => Ok(TriggerResult::TimedOut),
            Err(e) => Err(PortainerError::Http {
                op,
                source: e.without_url(),
            }),
        }
    }
}

/// A stack as Portainer serialises it; unknown fields are ignored.
#[derive(Deserialize)]
struct StackDto {
    #[serde(rename = "Id")]
    id: u64,
    #[serde(rename = "Name")]
    name: String,
    #[serde(rename = "Type", default)]
    kind: i64,
    #[serde(rename = "EndpointId", default)]
    endpoint_id: u64,
    #[serde(rename = "Status", default)]
    status: i64,
    #[serde(rename = "Webhook", default)]
    webhook: Option<serde_json::Value>,
    #[serde(rename = "AutoUpdate", default)]
    auto_update: Option<AutoUpdateDto>,
    #[serde(rename = "DeploymentStatus", default)]
    deployment_status: Option<Vec<DeploymentStatusDto>>,
}

/// The GitOps settings of a git stack.
#[derive(Deserialize)]
struct AutoUpdateDto {
    #[serde(rename = "Webhook", default)]
    webhook: Option<serde_json::Value>,
    #[serde(rename = "ForceUpdate", default)]
    force_update: Option<bool>,
    #[serde(rename = "ForcePullImage", default)]
    force_pull: Option<bool>,
}

/// One entry of a stack's deployment history.
#[derive(Deserialize)]
struct DeploymentStatusDto {
    #[serde(rename = "Status", default)]
    status: i64,
    #[serde(rename = "Time", default)]
    time: i64,
    #[serde(rename = "Message", default)]
    message: Option<String>,
}

/// One webhook from `GET /api/webhooks`.
#[derive(Deserialize)]
struct WebhookDto {
    #[serde(rename = "Token", default)]
    token: Option<String>,
    #[serde(rename = "ResourceId", alias = "ResourceID", default)]
    resource_id: String,
    #[serde(rename = "EndpointId", alias = "EndpointID", default)]
    endpoint_id: u64,
    #[serde(rename = "Type", alias = "WebhookType", default)]
    kind: Option<i64>,
}

impl StackDto {
    /// The top-level `Webhook` (editor stacks) wins over `AutoUpdate.Webhook` (git stacks).
    fn into_stack(self) -> Stack {
        let webhook = [
            self.webhook.as_ref(),
            self.auto_update.as_ref().and_then(|a| a.webhook.as_ref()),
        ]
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
        .find_map(WebhookToken::parse);
        let failure = (self.status == STACK_STATUS_ERROR).then(|| {
            let entry = self
                .deployment_status
                .iter()
                .flatten()
                .rfind(|d| d.status == STACK_STATUS_ERROR);
            StackFailure {
                time: entry.map_or(0, |d| d.time),
                message: entry
                    .and_then(|d| d.message.as_deref())
                    .map(sanitize_message)
                    .unwrap_or_default(),
            }
        });
        let history = self.deployment_status.as_deref().unwrap_or_default();
        let last_deploy = history.last().map(|d| DeployMark {
            entries: history.len(),
            time: d.time,
            active: d.status == STACK_STATUS_ACTIVE,
        });
        Stack {
            id: self.id,
            name: self.name,
            endpoint_id: self.endpoint_id,
            deploying: self.status == STACK_STATUS_DEPLOYING,
            failure,
            webhook,
            force_update: self.auto_update.as_ref().and_then(|a| a.force_update),
            force_pull: self.auto_update.as_ref().and_then(|a| a.force_pull),
            last_deploy,
        }
    }
}

/// One line, no control characters, no URL credentials, at most [`MESSAGE_LIMIT`] characters.
fn sanitize_message(raw: &str) -> String {
    let flat: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let mut out = String::new();
    let mut rest = flat.trim();
    while let Some(scheme) = rest.find("://") {
        let (head, tail) = rest.split_at(scheme + 3);
        out.push_str(head);
        let authority_end = tail.find(['/', ' ']).unwrap_or(tail.len());
        match tail[..authority_end].rfind('@') {
            Some(at) => {
                out.push_str("<redacted>@");
                rest = &tail[at + 1..];
            }
            None => rest = tail,
        }
    }
    out.push_str(rest);
    let mut out: String = out.split_whitespace().collect::<Vec<_>>().join(" ");
    if out.chars().count() > MESSAGE_LIMIT {
        out = out.chars().take(MESSAGE_LIMIT).collect::<String>() + "...";
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Secret;

    /// A client whose deploy timeout is `secs`.
    fn client(secs: u64) -> PortainerClient {
        let cfg = PortainerConfig {
            url: Url::parse("http://portainer:9000").unwrap(),
            api_key: Secret::new("k"),
            endpoint_id: 1,
            deploy_timeout: Duration::from_secs(secs),
        };
        PortainerClient::new(reqwest::Client::new(), &cfg)
    }

    /// A Portainer error message is flattened, stripped of URL credentials and capped.
    #[test]
    fn a_portainer_message_is_sanitised() {
        assert_eq!(
            sanitize_message("clone of https://bob:s3cret@git.example/r.git\nfailed\u{7}"),
            "clone of https://<redacted>@git.example/r.git failed"
        );
        assert_eq!(
            sanitize_message("Deployment interrupted by server restart"),
            "Deployment interrupted by server restart"
        );
        let long = sanitize_message(&"x".repeat(500));
        assert_eq!(long.chars().count(), MESSAGE_LIMIT + 3);
    }

    /// The POST is bounded on its own, so a slow answer leaves time to observe the deploy.
    #[test]
    fn the_trigger_timeout_is_capped_below_the_deploy_timeout() {
        assert_eq!(client(600).trigger_timeout, TRIGGER_TIMEOUT);
        assert_eq!(client(30).trigger_timeout, Duration::from_secs(30));
    }
}
