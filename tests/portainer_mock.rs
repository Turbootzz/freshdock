//! Wire-level tests for the Portainer client (issue #114) against wiremock:
//! the request shape, the tolerant decoding, and that no error ever carries a
//! webhook token or a request path.

use std::time::Duration;

use freshdock::config::{PortainerConfig, Secret};
use freshdock::portainer::{
    PortainerApi, PortainerClient, PortainerError, TriggerResult, Webhook, WebhookToken,
};
use serde_json::json;
use url::Url;
use wiremock::matchers::{header, method, path, query_param};
use wiremock::{Match, Mock, MockServer, Request, ResponseTemplate};

const TOKEN: &str = "05de31a2-79fa-4644-9c12-faa67e5c49f0";
const API_KEY: &str = "ptr_test_key";

/// A client for endpoint 1 at `base`.
fn client_at(base: &str) -> PortainerClient {
    let cfg = PortainerConfig {
        url: Url::parse(base).unwrap(),
        api_key: Secret::new(API_KEY),
        endpoint_id: 1,
        deploy_timeout: Duration::from_secs(1),
    };
    PortainerClient::new(freshdock::http::client_without_redirects().unwrap(), &cfg)
}

/// Mount a 200 JSON answer for `GET <route>`.
async fn serve(server: &MockServer, route: &str, body: serde_json::Value) {
    Mock::given(method("GET"))
        .and(path(route))
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .mount(server)
        .await;
}

/// The stack token the client resolved, exposed through a trigger path.
async fn token_path(server: &MockServer, hook: &Webhook) -> String {
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(204))
        .mount(server)
        .await;
    client_at(&server.uri()).trigger(hook).await.unwrap();
    let requests = server.received_requests().await.unwrap();
    requests.last().unwrap().url.path().to_owned()
}

/// A webhook token for trigger tests.
fn token() -> WebhookToken {
    WebhookToken::parse(TOKEN).unwrap()
}

/// The stack list sends the API key and the JSON endpoint filter, percent-encoded.
#[tokio::test]
async fn stacks_sends_api_key_and_encoded_endpoint_filter() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/stacks"))
        .and(header("x-api-key", API_KEY))
        .and(query_param("filters", r#"{"EndpointID":1}"#))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .expect(1)
        .mount(&server)
        .await;
    let stacks = client_at(&server.uri()).stacks().await.unwrap();
    assert!(stacks.is_empty());
}

/// An editor stack's top-level `Webhook` is read.
#[tokio::test]
async fn stacks_reads_top_level_webhook_for_editor_stacks() {
    let server = MockServer::start().await;
    serve(
        &server,
        "/api/stacks",
        json!([{ "Id": 4, "Name": "shop", "Type": 2, "EndpointId": 1, "Status": 1, "Webhook": TOKEN }]),
    )
    .await;
    let stacks = client_at(&server.uri()).stacks().await.unwrap();
    assert_eq!(stacks.len(), 1);
    assert_eq!(stacks[0].id, 4);
    assert!(!stacks[0].deploying);
    let hook = Webhook::Stack(stacks[0].webhook.clone().expect("webhook"));
    assert_eq!(
        token_path(&server, &hook).await,
        format!("/api/stacks/webhooks/{TOKEN}")
    );
}

/// A git stack's webhook lives under `AutoUpdate.Webhook`.
#[tokio::test]
async fn stacks_reads_auto_update_webhook_for_git_stacks() {
    let server = MockServer::start().await;
    serve(
        &server,
        "/api/stacks",
        json!([{
            "Id": 5, "Name": "git", "Type": 2, "EndpointId": 1,
            "AutoUpdate": { "Interval": "", "Webhook": TOKEN, "ForceUpdate": true, "ForcePullImage": true }
        }]),
    )
    .await;
    let stacks = client_at(&server.uri()).stacks().await.unwrap();
    assert!(stacks[0].webhook.is_some());
    assert_eq!(stacks[0].force_update, Some(true));
    assert_eq!(stacks[0].force_pull, Some(true));
}

/// Status 4 reads as a failed deploy carrying the latest error entry's message.
#[tokio::test]
async fn stack_status_four_reads_as_a_failed_deploy_with_its_message() {
    let server = MockServer::start().await;
    serve(
        &server,
        "/api/stacks/9",
        json!({
            "Id": 9, "Name": "shop", "Type": 2, "EndpointId": 1, "Status": 4,
            "DeploymentStatus": [
                { "Status": 3, "Time": 100 },
                { "Status": 4, "Time": 101, "Message": "Deployment interrupted\nby server restart" }
            ]
        }),
    )
    .await;
    let stack = client_at(&server.uri()).stack(9).await.unwrap();
    let last = stack.last_deploy.clone().expect("a history");
    assert_eq!((last.entries, last.time, last.active), (2, 101, false));
    let failure = stack.failure.expect("status 4 is a failure");
    assert_eq!(failure.time, 101);
    assert_eq!(failure.message, "Deployment interrupted by server restart");
    assert!(!stack.deploying);
}

/// The endpoint check tells "missing or hidden" (404, 403) from a rejected key (401).
#[tokio::test]
async fn endpoint_visibility_distinguishes_missing_from_rejected() {
    for (status, visible) in [
        (200, Some(true)),
        (404, Some(false)),
        (403, Some(false)),
        (401, None),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/endpoints/1"))
            .and(header("x-api-key", API_KEY))
            .respond_with(ResponseTemplate::new(status))
            .expect(1)
            .mount(&server)
            .await;
        let result = client_at(&server.uri()).endpoint_visible().await;
        match visible {
            Some(v) => assert_eq!(result.unwrap(), v, "{status}"),
            None => assert!(
                matches!(result, Err(PortainerError::Unauthorized { .. })),
                "{status}: {result:?}"
            ),
        }
    }
}

/// Empty, null or missing webhook fields mean "no webhook".
#[tokio::test]
async fn stacks_treats_empty_or_null_webhook_as_none() {
    let server = MockServer::start().await;
    serve(
        &server,
        "/api/stacks",
        json!([
            { "Id": 1, "Name": "a", "Type": 2, "EndpointId": 1, "Webhook": "" },
            { "Id": 2, "Name": "b", "Type": 2, "EndpointId": 1, "Webhook": null, "AutoUpdate": null },
            { "Id": 3, "Name": "c", "Type": 2, "EndpointId": 1, "AutoUpdate": { "Webhook": "" } },
            { "Id": 4, "Name": "d", "Type": 2, "EndpointId": 1 }
        ]),
    )
    .await;
    let stacks = client_at(&server.uri()).stacks().await.unwrap();
    assert_eq!(stacks.len(), 4);
    assert!(stacks.iter().all(|s| s.webhook.is_none()));
}

/// Unknown fields are ignored; stacks on another endpoint or of another type are dropped.
#[tokio::test]
async fn stacks_ignores_unknown_fields_and_other_endpoints() {
    let server = MockServer::start().await;
    serve(
        &server,
        "/api/stacks",
        json!([
            { "Id": 1, "Name": "here", "Type": 2, "EndpointId": 1, "Brand": { "New": [1, 2] } },
            { "Id": 2, "Name": "there", "Type": 2, "EndpointId": 2 },
            { "Id": 3, "Name": "swarm", "Type": 1, "EndpointId": 1 }
        ]),
    )
    .await;
    let names: Vec<String> = client_at(&server.uri())
        .stacks()
        .await
        .unwrap()
        .into_iter()
        .map(|s| s.name)
        .collect();
    assert_eq!(names, ["here"]);
}

/// A `null` body (Portainer's empty list) decodes as no stacks.
#[tokio::test]
async fn stacks_tolerates_a_null_or_empty_body() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/stacks"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&server)
        .await;
    assert!(client_at(&server.uri()).stacks().await.unwrap().is_empty());
}

/// The newest history entry, Status 1, marks a deploy that finished.
#[tokio::test]
async fn stack_history_reads_its_newest_entry() {
    let server = MockServer::start().await;
    serve(
        &server,
        "/api/stacks/9",
        json!({
            "Id": 9, "Name": "shop", "Type": 2, "EndpointId": 1, "Status": 1,
            "DeploymentStatus": [{ "Status": 3, "Time": 500 }, { "Status": 1, "Time": 501 }]
        }),
    )
    .await;
    let last = client_at(&server.uri()).stack(9).await.unwrap().last_deploy;
    assert_eq!(
        last,
        Some(freshdock::portainer::DeployMark {
            entries: 2,
            time: 501,
            active: true
        })
    );
}

/// Status 3 is Portainer's "deployment in progress".
#[tokio::test]
async fn stack_status_three_reads_as_deploying() {
    let server = MockServer::start().await;
    serve(
        &server,
        "/api/stacks/9",
        json!({ "Id": 9, "Name": "shop", "Type": 2, "EndpointId": 1, "Status": 3 }),
    )
    .await;
    assert!(client_at(&server.uri()).stack(9).await.unwrap().deploying);
}

/// The container webhook lookup filters by endpoint and the full container id.
#[tokio::test]
async fn container_webhook_filters_by_endpoint_and_resource_id() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/webhooks"))
        .and(header("x-api-key", API_KEY))
        .and(query_param(
            "filters",
            r#"{"EndpointID":1,"ResourceID":"abc"}"#,
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            { "Id": 1, "Token": TOKEN, "ResourceId": "abc", "EndpointId": 1, "Type": 2 }
        ])))
        .expect(1)
        .mount(&server)
        .await;
    let hook = client_at(&server.uri())
        .container_webhook("abc")
        .await
        .unwrap();
    assert!(hook.is_some());
}

/// Both the documented `Type` and a `WebhookType` spelling are accepted.
#[tokio::test]
async fn container_webhook_accepts_type_and_webhooktype_spellings() {
    for body in [
        json!([{ "Token": TOKEN, "ResourceId": "abc", "EndpointId": 1, "Type": 2 }]),
        json!([{ "Token": TOKEN, "ResourceID": "abc", "EndpointID": 1, "WebhookType": 2 }]),
        json!([{ "Token": TOKEN, "ResourceId": "abc", "EndpointId": 1 }]),
    ] {
        let server = MockServer::start().await;
        serve(&server, "/api/webhooks", body.clone()).await;
        let hook = client_at(&server.uri())
            .container_webhook("abc")
            .await
            .unwrap();
        assert!(hook.is_some(), "{body}");
    }
}

/// Service webhooks (type 1) and rows for another resource or endpoint are ignored.
#[tokio::test]
async fn container_webhook_ignores_service_webhooks_and_foreign_resources() {
    let server = MockServer::start().await;
    serve(
        &server,
        "/api/webhooks",
        json!([
            { "Token": TOKEN, "ResourceId": "abc", "EndpointId": 1, "Type": 1 },
            { "Token": TOKEN, "ResourceId": "other", "EndpointId": 1, "Type": 2 },
            { "Token": TOKEN, "ResourceId": "abc", "EndpointId": 2, "Type": 2 }
        ]),
    )
    .await;
    let hook = client_at(&server.uri())
        .container_webhook("abc")
        .await
        .unwrap();
    assert!(hook.is_none());
}

/// No webhook for the container is `None`, not an error.
#[tokio::test]
async fn container_webhook_none_when_list_is_empty() {
    let server = MockServer::start().await;
    serve(&server, "/api/webhooks", json!([])).await;
    let hook = client_at(&server.uri())
        .container_webhook("abc")
        .await
        .unwrap();
    assert!(hook.is_none());
}

/// Matches a request that carries no API key and no body.
struct Anonymous;

impl Match for Anonymous {
    /// True when neither the key header nor a body is present.
    fn matches(&self, request: &Request) -> bool {
        !request.headers.contains_key("x-api-key") && request.body.is_empty()
    }
}

/// The stack trigger is a bare POST: no API key, no body.
#[tokio::test]
async fn trigger_stack_posts_bare_url_without_api_key() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(format!("/api/stacks/webhooks/{TOKEN}")))
        .and(Anonymous)
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&server)
        .await;
    let result = client_at(&server.uri())
        .trigger(&Webhook::Stack(token()))
        .await
        .unwrap();
    assert_eq!(result, TriggerResult::Accepted);
}

/// The container trigger goes to `/api/webhooks/<token>`.
#[tokio::test]
async fn trigger_container_posts_to_api_webhooks_token() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(format!("/api/webhooks/{TOKEN}")))
        .and(Anonymous)
        .respond_with(ResponseTemplate::new(202))
        .expect(1)
        .mount(&server)
        .await;
    let result = client_at(&server.uri())
        .trigger(&Webhook::Container(token()))
        .await
        .unwrap();
    assert_eq!(result, TriggerResult::Accepted);
}

/// A 5xx after the POST was sent is a result to observe, not "nothing fired".
#[tokio::test]
async fn trigger_maps_5xx_to_a_server_error_to_observe() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(502))
        .mount(&server)
        .await;
    let result = client_at(&server.uri())
        .trigger(&Webhook::Stack(token()))
        .await
        .unwrap();
    assert_eq!(
        result,
        TriggerResult::ServerError(reqwest::StatusCode::BAD_GATEWAY)
    );
}

/// A listener whose accept queue is full, so a new connect never completes.
async fn unanswered_listener() -> (tokio::net::TcpListener, Vec<std::net::TcpStream>) {
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let listener = socket.listen(1).unwrap();
    let addr = listener.local_addr().unwrap();
    let fill = (0..4)
        .filter_map(|_| {
            std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(200)).ok()
        })
        .collect();
    (listener, fill)
}

/// A connect timeout never reached Portainer, so it is an error, not a timed-out POST.
#[tokio::test]
async fn a_connect_timeout_is_an_error_not_a_timed_out_trigger() {
    let (listener, _fill) = unanswered_listener().await;
    let addr = listener.local_addr().unwrap();
    let http = reqwest::Client::builder()
        .connect_timeout(Duration::from_millis(300))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let cfg = PortainerConfig {
        url: Url::parse(&format!("http://{addr}")).unwrap(),
        api_key: Secret::new(API_KEY),
        endpoint_id: 1,
        deploy_timeout: Duration::from_secs(5),
    };
    let err = PortainerClient::new(http, &cfg)
        .trigger(&Webhook::Stack(token()))
        .await
        .unwrap_err();
    assert!(matches!(err, PortainerError::Http { .. }), "{err:?}");
}

/// 409 is a typed busy answer, not an error.
#[tokio::test]
async fn trigger_maps_409_to_busy() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(409))
        .mount(&server)
        .await;
    let result = client_at(&server.uri())
        .trigger(&Webhook::Stack(token()))
        .await
        .unwrap();
    assert_eq!(result, TriggerResult::Busy);
}

/// Any 2xx is accepted.
#[tokio::test]
async fn trigger_maps_204_and_200_to_accepted() {
    for status in [200, 204] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(status))
            .mount(&server)
            .await;
        let result = client_at(&server.uri())
            .trigger(&Webhook::Stack(token()))
            .await
            .unwrap();
        assert_eq!(result, TriggerResult::Accepted, "{status}");
    }
}

/// A POST that outlives the deploy timeout is reported as timed out.
#[tokio::test]
async fn trigger_that_outlives_the_deploy_timeout_is_timed_out() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(204).set_delay(Duration::from_secs(3)))
        .mount(&server)
        .await;
    let result = client_at(&server.uri())
        .trigger(&Webhook::Stack(token()))
        .await
        .unwrap();
    assert_eq!(result, TriggerResult::TimedOut);
}

/// 401 and 403 are typed as a rejected key.
#[tokio::test]
async fn unauthorized_is_typed_for_401_and_403() {
    for status in [401, 403] {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(status))
            .mount(&server)
            .await;
        let err = client_at(&server.uri()).stacks().await.unwrap_err();
        assert!(
            matches!(err, PortainerError::Unauthorized { .. }),
            "{status}: {err:?}"
        );
    }
}

/// A base URL with a path prefix keeps it, with or without a trailing slash.
#[tokio::test]
async fn base_url_path_prefix_is_preserved() {
    for suffix in ["/portainer", "/portainer/"] {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/portainer/api/stacks"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
            .expect(1)
            .mount(&server)
            .await;
        let base = format!("{}{suffix}", server.uri());
        client_at(&base).stacks().await.unwrap();
    }
}

/// A token that could escape its path segment is never used.
#[tokio::test]
async fn malformed_token_is_never_used() {
    let server = MockServer::start().await;
    serve(
        &server,
        "/api/stacks",
        json!([{ "Id": 1, "Name": "shop", "Type": 2, "EndpointId": 1, "Webhook": "../x" }]),
    )
    .await;
    serve(
        &server,
        "/api/webhooks",
        json!([{ "Token": "a/b", "ResourceId": "abc", "EndpointId": 1 }]),
    )
    .await;
    let client = client_at(&server.uri());
    assert!(client.stacks().await.unwrap()[0].webhook.is_none());
    assert!(client.container_webhook("abc").await.unwrap().is_none());
}

/// A redirect is not followed, so the API key never reaches another host.
#[tokio::test]
async fn redirects_are_not_followed() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(302).insert_header("location", "http://127.0.0.1:9/x"))
        .mount(&server)
        .await;
    let err = client_at(&server.uri()).stacks().await.unwrap_err();
    assert!(matches!(err, PortainerError::Status { .. }), "{err:?}");
}

/// Display, Debug and the whole source chain of an error, joined.
fn rendered(err: &PortainerError) -> String {
    let mut out = format!("{err} {err:?}");
    let mut source = std::error::Error::source(err);
    while let Some(e) = source {
        out.push_str(&format!(" {e} {e:?}"));
        source = e.source();
    }
    out
}

/// Neither a webhook token nor a request path can surface through an error.
#[tokio::test]
async fn errors_never_contain_the_webhook_token_or_url() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(404).set_body_string(TOKEN))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_string(format!("{{\"Id\": \"{TOKEN}\"")))
        .mount(&server)
        .await;
    let client = client_at(&server.uri());
    let mut errors = vec![
        client.trigger(&Webhook::Stack(token())).await.unwrap_err(),
        client
            .trigger(&Webhook::Container(token()))
            .await
            .unwrap_err(),
        client.stack(1).await.unwrap_err(),
    ];

    // Nothing listens on port 9 (discard), so this is a connection error.
    let refused = client_at("http://127.0.0.1:9");
    errors.push(refused.trigger(&Webhook::Stack(token())).await.unwrap_err());
    errors.push(refused.stacks().await.unwrap_err());

    for err in &errors {
        let text = rendered(err);
        assert!(!text.contains(TOKEN), "{text}");
        assert!(!text.contains("/api/"), "{text}");
        assert!(!text.contains(API_KEY), "{text}");
    }
    assert!(
        matches!(errors[2], PortainerError::Decode { .. }),
        "{:?}",
        errors[2]
    );
    assert!(
        matches!(errors[3], PortainerError::Http { .. }),
        "{:?}",
        errors[3]
    );
}
