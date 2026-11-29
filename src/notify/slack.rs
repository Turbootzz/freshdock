//! Slack backend: post `mrkdwn` text to an incoming webhook URL.

use serde::Serialize;

use super::{Notifier, NotifyError, RenderedMessage};

pub struct SlackNotifier {
    name: String,
    webhook_url: String,
    client: reqwest::Client,
}

#[derive(Serialize)]
struct Payload {
    text: String,
}

/// Escape the three characters Slack reads as control sequences.
fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// The title in bold above the body, both escaped.
fn text(msg: &RenderedMessage) -> String {
    format!("*{}*\n{}", escape(&msg.title), escape(&msg.body))
}

impl SlackNotifier {
    /// Build a notifier for one incoming webhook URL.
    pub fn new(
        name: impl Into<String>,
        webhook_url: impl Into<String>,
        client: reqwest::Client,
    ) -> Self {
        Self {
            name: name.into(),
            webhook_url: webhook_url.into(),
            client,
        }
    }
}

#[async_trait::async_trait]
impl Notifier for SlackNotifier {
    /// The target's config name.
    fn name(&self) -> &str {
        &self.name
    }
    /// Always `slack`.
    fn kind(&self) -> &'static str {
        "slack"
    }

    /// Post the rendered message as one `text` field.
    async fn send(&self, msg: &RenderedMessage) -> Result<(), NotifyError> {
        super::post_json(
            &self.client,
            &self.webhook_url,
            &Payload { text: text(msg) },
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notify::Trigger;

    /// A message with the given title and body.
    fn msg(title: &str, body: &str) -> RenderedMessage {
        RenderedMessage {
            title: title.into(),
            body: body.into(),
            trigger: Trigger::Failed,
            container: "web".into(),
        }
    }

    #[test]
    fn text_bolds_the_title_above_the_body() {
        assert_eq!(
            text(&msg("Updated: web", "all good")),
            "*Updated: web*\nall good"
        );
    }

    #[test]
    fn text_escapes_slack_control_characters() {
        assert_eq!(
            text(&msg("a<b>", "x & <!channel> &amp;")),
            "*a&lt;b&gt;*\nx &amp; &lt;!channel&gt; &amp;amp;"
        );
    }

    #[test]
    fn payload_serializes_only_text() {
        let value = serde_json::to_value(Payload {
            text: "hello".into(),
        })
        .unwrap();
        assert_eq!(value, serde_json::json!({ "text": "hello" }));
    }
}
