//! The only test in this file: it sets process-global `HTTP_PROXY` vars.

use std::sync::Arc;

use freshdock::config::CredentialStore;
use freshdock::registry::digest::OciRegistry;
use freshdock::registry::{ImageRef, Registry};
use serde_json::json;
use wiremock::matchers::{header, method, path};
use wiremock::{Match, Mock, MockServer, Request, ResponseTemplate};

const SAMPLE_DIGEST: &str =
    "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

struct NoAuthHeader;
impl Match for NoAuthHeader {
    fn matches(&self, req: &Request) -> bool {
        !req.headers.contains_key("authorization")
    }
}

#[tokio::test]
async fn http_client_honors_http_proxy_env_for_registry_requests() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let proxy = MockServer::start().await;
    drop(listener);
    let dead = format!("http://127.0.0.1:{port}");

    let challenge = format!(r#"Bearer realm="{dead}/token",service="registry.docker.io""#);
    Mock::given(method("HEAD"))
        .and(path("/v2/library/alpine/manifests/latest"))
        .and(NoAuthHeader)
        .respond_with(
            ResponseTemplate::new(401).insert_header("www-authenticate", challenge.as_str()),
        )
        .mount(&proxy)
        .await;
    Mock::given(method("GET"))
        .and(path("/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"token": "test-token"})))
        .mount(&proxy)
        .await;
    Mock::given(method("HEAD"))
        .and(path("/v2/library/alpine/manifests/latest"))
        .and(header("authorization", "Bearer test-token"))
        .respond_with(
            ResponseTemplate::new(200).insert_header("docker-content-digest", SAMPLE_DIGEST),
        )
        .mount(&proxy)
        .await;

    unsafe {
        std::env::set_var("HTTP_PROXY", proxy.uri());
        std::env::set_var("http_proxy", proxy.uri());
        std::env::remove_var("NO_PROXY");
        std::env::remove_var("no_proxy");
    }

    let client = freshdock::http::client().expect("http client");
    let registry = OciRegistry::with_base_url(client, Arc::new(CredentialStore::default()), &dead);
    let digest = registry
        .fetch_digest(&ImageRef::parse("alpine"))
        .await
        .expect("http::client() should honor HTTP_PROXY");
    assert_eq!(digest.0, SAMPLE_DIGEST);
}
