//! HTTP-mocked tests for the notification backends and the dispatcher.
//!
//! Each HTTP backend is driven against a wiremock server so its on-the-wire
//! shape (path, headers, JSON body) is locked in, plus the dispatcher's
//! trigger routing ("one failed update → exactly one POST per subscribed
//! target, none for others"). SMTP is not HTTP, so it's covered by the
//! `build_message` unit tests + `docs/manual-tests/smtp.md`.

use std::collections::HashMap;

use freshdock::config::{NotificationConfig, NotificationTarget, Secret};
use freshdock::notify::discord::DiscordNotifier;
use freshdock::notify::gotify::GotifyNotifier;
use freshdock::notify::slack::SlackNotifier;
use freshdock::notify::telegram::TelegramNotifier;
use freshdock::notify::webhook::WebhookNotifier;
use freshdock::notify::{Dispatcher, Notifier, NotifyError, NotifyEvent};
use freshdock::rollback::RollbackReason;
use serde_json::json;
use wiremock::matchers::{body_json, body_partial_json, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn succeeded() -> NotifyEvent {
    NotifyEvent::UpdateSucceeded {
        container: "web".into(),
        image: "nginx:latest".into(),
        new_id: "sha256:abc".into(),
    }
}

fn failed() -> NotifyEvent {
    NotifyEvent::UpdateFailed {
        container: "web".into(),
        reason: RollbackReason::HealthTimeout,
        old_image_ref: "nginx:1.0".into(),
        new_image_ref: "nginx:1.1".into(),
        restored_from: "web-old-1".into(),
    }
}

#[tokio::test]
async fn webhook_posts_the_event_as_json() {
    let server = MockServer::start().await;
    let msg = succeeded().render();
    Mock::given(method("POST"))
        .and(path("/"))
        .and(header("content-type", "application/json"))
        .and(body_partial_json(json!({
            "event": "succeeded",
            "container": "web",
            "title": msg.title,
            "body": msg.body,
        })))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&server)
        .await;

    WebhookNotifier::new(
        "hook",
        server.uri(),
        freshdock::http::client().expect("http client"),
    )
    .send(&msg)
    .await
    .expect("webhook send should succeed");
}

#[tokio::test]
async fn discord_posts_a_single_embed() {
    let server = MockServer::start().await;
    let msg = failed().render();
    Mock::given(method("POST"))
        .and(body_partial_json(json!({
            "embeds": [{ "title": msg.title, "description": msg.body }],
        })))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&server)
        .await;

    DiscordNotifier::new(
        "chat",
        server.uri(),
        freshdock::http::client().expect("http client"),
    )
    .send(&msg)
    .await
    .expect("discord send should succeed");
}

#[tokio::test]
async fn telegram_calls_send_message_with_chat_id_and_text() {
    let server = MockServer::start().await;
    let msg = succeeded().render();
    Mock::given(method("POST"))
        // The bot token lives in the path; the mock confirms it's placed there.
        .and(path("/bot123:ABC/sendMessage"))
        .and(body_partial_json(json!({ "chat_id": "42" })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "ok": true })))
        .expect(1)
        .mount(&server)
        .await;

    TelegramNotifier::new(
        "tg",
        Secret::new("123:ABC"),
        "42",
        freshdock::http::client().expect("http client"),
    )
    .with_base_url(server.uri())
    .send(&msg)
    .await
    .expect("telegram send should succeed");
}

#[tokio::test]
async fn a_non_2xx_response_is_a_typed_status_error() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;

    let err = WebhookNotifier::new(
        "hook",
        server.uri(),
        freshdock::http::client().expect("http client"),
    )
    .send(&succeeded().render())
    .await
    .expect_err("a 500 must be an error");
    assert!(
        matches!(err, NotifyError::Status(s) if s.as_u16() == 500),
        "expected NotifyError::Status(500), got {err:?}"
    );
}

#[tokio::test]
async fn a_transport_error_never_leaks_the_telegram_token() {
    // Point at a closed local port so the connect fails fast and deterministically
    // (no external network). The bot token is in the URL path; the error must not
    // expose it — post_json strips the URL via reqwest::Error::without_url.
    const TOKEN: &str = "123456:SUPERSECRETBOTTOKEN";
    let err = TelegramNotifier::new(
        "tg",
        Secret::new(TOKEN),
        "42",
        freshdock::http::client().expect("http client"),
    )
    .with_base_url("http://127.0.0.1:1")
    .send(&succeeded().render())
    .await
    .expect_err("connect to a closed port must fail");
    let shown = format!("{err}");
    assert!(
        !shown.contains("SUPERSECRETBOTTOKEN"),
        "token leaked into the error: {shown}"
    );
}

#[tokio::test]
async fn dispatch_hits_each_subscribed_target_once_and_skips_others() {
    let fail_a = MockServer::start().await;
    let fail_b = MockServer::start().await;
    let succ_only = MockServer::start().await;

    // Both failure subscribers must receive exactly one POST for one UpdateFailed.
    for s in [&fail_a, &fail_b] {
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(s)
            .await;
    }
    // The success-only subscriber must receive nothing.
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(204))
        .expect(0)
        .mount(&succ_only)
        .await;

    let mut targets = HashMap::new();
    targets.insert(
        "a".to_string(),
        NotificationTarget::Webhook {
            url: Secret::new(fail_a.uri()),
            triggers: Some(vec!["failed".into()]),
        },
    );
    targets.insert(
        "b".to_string(),
        NotificationTarget::Webhook {
            url: Secret::new(fail_b.uri()),
            triggers: Some(vec!["failed".into()]),
        },
    );
    targets.insert(
        "s".to_string(),
        NotificationTarget::Webhook {
            url: Secret::new(succ_only.uri()),
            triggers: Some(vec!["succeeded".into()]),
        },
    );

    let dispatcher = Dispatcher::from_config(
        NotificationConfig { targets },
        freshdock::http::client().expect("http client"),
    );
    dispatcher.dispatch(&failed()).await;
    // Per-server .expect(n) is verified when each MockServer drops here.
}

#[tokio::test]
async fn a_bad_target_is_skipped_and_a_good_one_still_fires() {
    // One target has an invalid trigger token (must be dropped); the other is
    // valid and must still receive the event — a notification typo can't take
    // the whole dispatcher down.
    let good = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&good)
        .await;

    let mut targets = HashMap::new();
    targets.insert(
        "broken".to_string(),
        NotificationTarget::Webhook {
            url: Secret::new("https://example.invalid"),
            triggers: Some(vec!["bogus".into()]), // invalid → skipped
        },
    );
    targets.insert(
        "good".to_string(),
        NotificationTarget::Webhook {
            url: Secret::new(good.uri()),
            triggers: None,
        },
    );

    let dispatcher = Dispatcher::from_config(
        NotificationConfig { targets },
        freshdock::http::client().expect("http client"),
    );
    dispatcher.dispatch(&succeeded()).await;
    // `good` is asserted via .expect(1) on drop; `broken` never sent (no server).
}

/// A Gotify notifier aimed at `base` with a fixed test token.
fn gotify(base: &str, priority: Option<u8>) -> GotifyNotifier {
    GotifyNotifier::new("push", base, &Secret::new("AppToken.123"), priority)
        .expect("a valid gotify target")
}

#[tokio::test]
async fn gotify_posts_to_message_with_the_key_header() {
    let server = MockServer::start().await;
    let msg = failed().render();
    Mock::given(method("POST"))
        .and(path("/message"))
        .and(header("x-gotify-key", "AppToken.123"))
        .and(header("content-type", "application/json"))
        .and(body_json(
            json!({ "title": msg.title, "message": msg.body, "priority": 8 }),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "id": 1 })))
        .expect(1)
        .mount(&server)
        .await;

    gotify(&server.uri(), Some(8))
        .send(&msg)
        .await
        .expect("gotify send should succeed");
}

#[tokio::test]
async fn gotify_omits_priority_when_unset() {
    let server = MockServer::start().await;
    let msg = succeeded().render();
    Mock::given(method("POST"))
        .and(path("/message"))
        .and(body_json(
            json!({ "title": msg.title, "message": msg.body }),
        ))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;

    gotify(&server.uri(), None)
        .send(&msg)
        .await
        .expect("gotify send should succeed");
}

#[tokio::test]
async fn gotify_honours_a_base_path() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/gotify/message"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;

    gotify(&format!("{}/gotify/", server.uri()), None)
        .send(&succeeded().render())
        .await
        .expect("gotify send should succeed");
}

#[tokio::test]
async fn gotify_unauthorized_is_a_typed_status_error() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&server)
        .await;

    let err = gotify(&server.uri(), None)
        .send(&succeeded().render())
        .await
        .expect_err("a 401 must be an error");
    assert!(
        matches!(err, NotifyError::Status(s) if s.as_u16() == 401),
        "expected NotifyError::Status(401), got {err:?}"
    );
}

#[tokio::test]
async fn gotify_does_not_follow_a_redirect() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/message"))
        .respond_with(ResponseTemplate::new(307).insert_header("location", "/elsewhere/message"))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/elsewhere/message"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;

    let err = gotify(&server.uri(), None)
        .send(&succeeded().render())
        .await
        .expect_err("a redirect must not be followed");
    assert!(
        matches!(err, NotifyError::Status(s) if s.as_u16() == 307),
        "expected NotifyError::Status(307), got {err:?}"
    );
}

#[tokio::test]
async fn slack_posts_mrkdwn_text() {
    let server = MockServer::start().await;
    let msg = succeeded().render();
    Mock::given(method("POST"))
        .and(path("/services/T0/B0/X0"))
        .and(header("content-type", "application/json"))
        .and(body_json(
            json!({ "text": format!("*{}*\n{}", msg.title, msg.body) }),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_string("ok"))
        .expect(1)
        .mount(&server)
        .await;

    SlackNotifier::new(
        "team",
        format!("{}/services/T0/B0/X0", server.uri()),
        freshdock::http::client().expect("http client"),
    )
    .send(&msg)
    .await
    .expect("slack send should succeed");
}

#[tokio::test]
async fn a_transport_error_never_leaks_the_slack_webhook_url() {
    let err = SlackNotifier::new(
        "team",
        "http://127.0.0.1:1/services/T0/B0/SUPERSECRETHOOK",
        freshdock::http::client().expect("http client"),
    )
    .send(&succeeded().render())
    .await
    .expect_err("connect to a closed port must fail");
    let shown = format!("{err} {err:?}");
    assert!(
        !shown.contains("SUPERSECRETHOOK"),
        "webhook leaked into the error: {shown}"
    );
}

#[tokio::test]
async fn a_transport_error_never_leaks_the_gotify_token() {
    let err = GotifyNotifier::new(
        "push",
        "http://proxyuser:PROXYSECRET@127.0.0.1:1",
        &Secret::new("SUPERSECRETAPPTOKEN"),
        None,
    )
    .expect("a valid gotify target")
    .send(&succeeded().render())
    .await
    .expect_err("connect to a closed port must fail");
    let shown = format!("{err} {err:?}");
    for secret in ["SUPERSECRETAPPTOKEN", "PROXYSECRET"] {
        assert!(
            !shown.contains(secret),
            "secret leaked into the error: {shown}"
        );
    }
}
