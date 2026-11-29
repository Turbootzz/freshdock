//! Gotify backend: `POST <base>/message` with the application token in the
//! `X-Gotify-Key` header, so the token never sits in a URL. Redirects are not
//! followed, since reqwest would carry that header to the new location.

use reqwest::header::HeaderValue;
use serde::Serialize;
use tracing::warn;
use url::Url;

use super::{Notifier, NotifyError, RenderedMessage};
use crate::config::Secret;

pub struct GotifyNotifier {
    name: String,
    endpoint: String,
    app_token: HeaderValue,
    priority: Option<u8>,
    client: reqwest::Client,
}

#[derive(Serialize)]
struct Payload<'a> {
    title: &'a str,
    message: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    priority: Option<u8>,
}

/// The `/message` endpoint under a server base URL, keeping any subpath.
fn endpoint(base_url: &str) -> Result<String, String> {
    let mut url = Url::parse(base_url).map_err(|e| format!("url is not valid: {e}"))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(format!(
            "url scheme `{}` is not http or https",
            url.scheme()
        ));
    }
    url.set_query(None);
    url.set_fragment(None);
    url.path_segments_mut()
        .map_err(|()| "url cannot carry a path".to_string())?
        .pop_if_empty()
        .push("message");
    Ok(url.into())
}

impl GotifyNotifier {
    /// Build a notifier with its own non-redirecting client; a bad base URL or
    /// app token is a config error that names the target but never echoes the token.
    pub fn new(
        name: impl Into<String>,
        base_url: &str,
        app_token: &Secret,
        priority: Option<u8>,
    ) -> Result<Self, NotifyError> {
        let name = name.into();
        let config_error = |reason: String| NotifyError::Config {
            name: name.clone(),
            reason,
        };
        let endpoint = endpoint(base_url).map_err(config_error)?;
        if app_token.expose().is_empty() {
            return Err(config_error(
                "app_token is empty (set it in the file or FRESHDOCK_NOTIFY_<NAME>_APP_TOKEN)"
                    .to_string(),
            ));
        }
        let mut app_token = HeaderValue::from_str(app_token.expose())
            .map_err(|_| config_error("app_token is not a valid HTTP header value".to_string()))?;
        app_token.set_sensitive(true);
        let client =
            crate::http::client_without_redirects().map_err(|e| config_error(e.to_string()))?;
        if endpoint.starts_with("http://") {
            warn!(
                target_name = %name,
                "gotify target uses plain http; the app token and messages travel unencrypted"
            );
        }
        Ok(Self {
            name,
            endpoint,
            app_token,
            priority,
            client,
        })
    }
}

#[async_trait::async_trait]
impl Notifier for GotifyNotifier {
    /// The target's config name.
    fn name(&self) -> &str {
        &self.name
    }
    /// Always `gotify`.
    fn kind(&self) -> &'static str {
        "gotify"
    }

    /// Post the title, body and optional priority as JSON.
    async fn send(&self, msg: &RenderedMessage) -> Result<(), NotifyError> {
        let body = Payload {
            title: &msg.title,
            message: &msg.body,
            priority: self.priority,
        };
        super::send_checked(
            self.client
                .post(&self.endpoint)
                .header("X-Gotify-Key", self.app_token.clone())
                .json(&body),
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notify::NotifyEvent;
    use serde_json::json;

    /// A rendered message for the payload tests.
    fn msg() -> RenderedMessage {
        NotifyEvent::UpdateSucceeded {
            container: "web".into(),
            image: "nginx:latest".into(),
            new_id: "sha256:abc".into(),
        }
        .render()
    }

    #[test]
    fn payload_carries_title_message_and_priority() {
        let m = msg();
        let value = serde_json::to_value(Payload {
            title: &m.title,
            message: &m.body,
            priority: Some(8),
        })
        .unwrap();
        assert_eq!(
            value,
            json!({ "title": m.title, "message": m.body, "priority": 8 })
        );
    }

    #[test]
    fn payload_omits_priority_when_unset() {
        let m = msg();
        let value = serde_json::to_value(Payload {
            title: &m.title,
            message: &m.body,
            priority: None,
        })
        .unwrap();
        assert!(value.get("priority").is_none(), "{value}");
    }

    #[test]
    fn endpoint_appends_message_to_the_base() {
        for (base, expected) in [
            (
                "https://push.example.com",
                "https://push.example.com/message",
            ),
            (
                "https://push.example.com/",
                "https://push.example.com/message",
            ),
            ("https://h/gotify", "https://h/gotify/message"),
            ("https://h/gotify/", "https://h/gotify/message"),
            ("http://h:8080/a/b?x=1#f", "http://h:8080/a/b/message"),
        ] {
            assert_eq!(endpoint(base).unwrap(), expected, "{base}");
        }
    }

    #[test]
    fn endpoint_rejects_a_non_http_scheme() {
        for base in ["ftp://h", "gotify://h/TOKEN", "not a url"] {
            assert!(endpoint(base).is_err(), "{base}");
        }
    }

    /// Build a notifier with `token` and return the error it must produce.
    fn new_err(token: &str) -> NotifyError {
        match GotifyNotifier::new("push", "https://h", &Secret::new(token), None) {
            Err(e) => e,
            Ok(_) => panic!("the token must be rejected"),
        }
    }

    #[test]
    fn new_rejects_a_token_that_is_not_a_header_value() {
        let err = new_err("TOPSECRET\nINJECTED");
        assert!(matches!(err, NotifyError::Config { .. }), "{err}");
        let shown = format!("{err} {err:?}");
        assert!(!shown.contains("TOPSECRET"), "{shown}");
    }

    #[test]
    fn new_rejects_an_empty_token() {
        let err = new_err("");
        assert!(err.to_string().contains("app_token is empty"), "{err}");
    }
}
