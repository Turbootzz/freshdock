//! `freshdock run` — the scheduler daemon entry point (Phase 4).
//!
//! Wires the configured runtime (the Docker daemon, or containerd through
//! nerdctl) + OCI registry into [`scheduler::run_with`], installs
//! SIGINT/SIGTERM handlers that flip a shutdown flag, and bounds the
//! post-signal drain by `--stop-timeout`.

use std::sync::Arc;
use std::time::Duration;

use chrono::Local;
use tokio::sync::watch;
use tracing::{info, warn};

use crate::config::{
    CredentialStore, NotificationConfig, PortainerConfig, ResolvedSettings, Runtime,
    RuntimeSettings,
};
use crate::docker::Docker;
use crate::docker::check::DockerCheck;
use crate::docker::recreate::DockerOps;
use crate::errors::AppError;
use crate::health::{HealthConfig, HealthProbe, TokioClock};
use crate::nerdctl::Nerdctl;
use crate::notify::Dispatcher;
use crate::portainer::{PortainerApi, PortainerBackend, PortainerClient, RedeployTiming};
use crate::registry::digest::OciRegistry;
use crate::scheduler::{self, SchedulerConfig};

#[allow(clippy::too_many_arguments)]
pub async fn run(
    interval: u64,
    tick: u64,
    stop_timeout: u64,
    credentials: Arc<CredentialStore>,
    notifications: NotificationConfig,
    settings: ResolvedSettings,
    runtime: RuntimeSettings,
    portainer: Option<PortainerConfig>,
) -> Result<(), AppError> {
    info!(
        version = env!("CARGO_PKG_VERSION"),
        "freshdock daemon starting"
    );
    // Built before the runtime connect so a missing CA store fails the start.
    let client = crate::http::client()?;
    let portainer = match portainer {
        Some(p) => Some(portainer_backend(&p, settings).await?),
        None => None,
    };
    let timing = Timing {
        interval,
        tick,
        stop_timeout,
    };
    match runtime.runtime {
        Runtime::Docker => {
            let docker = Docker::connect(credentials.clone()).await?;
            serve(
                &docker,
                client,
                credentials,
                notifications,
                settings,
                timing,
                portainer,
            )
            .await
        }
        Runtime::Nerdctl => {
            let nerdctl = Nerdctl::connect(&runtime, credentials.clone()).await?;
            nerdctl.sweep_or_warn().await;
            serve(
                &nerdctl,
                client,
                credentials,
                notifications,
                settings,
                timing,
                portainer,
            )
            .await
        }
    }
}

/// The `run` flags, in seconds.
struct Timing {
    interval: u64,
    tick: u64,
    stop_timeout: u64,
}

/// Everything after the runtime connect: the same daemon loop for every runtime.
async fn serve<D>(
    docker: &D,
    client: reqwest::Client,
    credentials: Arc<CredentialStore>,
    notifications: NotificationConfig,
    settings: ResolvedSettings,
    timing: Timing,
    portainer: Option<PortainerBackend>,
) -> Result<(), AppError>
where
    D: DockerCheck + DockerOps + HealthProbe + Sync,
{
    let registry = OciRegistry::with_client(client.clone(), credentials);
    // Build the dispatcher once from config, sharing one HTTP client with the
    // backends. A target that fails to build is skipped with a WARN.
    let dispatcher = Dispatcher::from_config(notifications, client);
    dispatcher.log_configured();
    if settings.notify_all && dispatcher.is_empty() {
        warn!("notify_all is on but no notification target is configured");
    }

    // `tokio::time::interval` panics on a zero period, and a poll interval below
    // the tick can never be honoured (due is evaluated once per tick), so clamp:
    // tick ≥ 1s and interval ≥ max(tick, 1s).
    let tick_secs = timing.tick.max(1);
    let interval_secs = timing.interval.max(1).max(tick_secs);
    let cfg = SchedulerConfig {
        poll_interval: Duration::from_secs(interval_secs),
        tick: Duration::from_secs(tick_secs),
        health: HealthConfig::default(),
        own_id_prefix: crate::selfid::own_container_id_prefix(),
        portainer,
    };
    if settings.watch_all {
        match cfg.own_id_prefix.as_deref() {
            Some(prefix) => info!(%prefix, "watch_all: self-guard active"),
            None => info!(
                "watch_all: could not identify our own container (custom hostname, or not \
                 running in one); if freshdock runs in a container, label it freshdock.mode=off"
            ),
        }
    }

    if let Some(days) = settings.stale_days {
        info!(
            days,
            reminder_days = settings.stale_reminder_days,
            "stale image alerts enabled"
        );
    }

    let (tx, rx) = watch::channel(false);
    let mut deadline_rx = rx.clone();
    tokio::spawn(async move {
        wait_for_signal().await;
        info!("shutdown signal received; finishing in-flight work then exiting");
        let _ = tx.send(true);
    });

    // The loop finishes the in-flight container before returning; cap that
    // drain so a hung recreate can't block shutdown indefinitely.
    let stop_timeout = Duration::from_secs(timing.stop_timeout);
    tokio::select! {
        res = scheduler::run_with(docker, &registry, &cfg, &TokioClock, Local::now, rx, &dispatcher, settings) => res,
        _ = async {
            let _ = deadline_rx.wait_for(|v| *v).await;
            tokio::time::sleep(stop_timeout).await;
        } => {
            warn!(timeout_s = stop_timeout.as_secs(), "shutdown drain exceeded stop-timeout; forcing exit");
            Ok(())
        }
    }
}

/// Build and report the Portainer backend; an unreachable Portainer only warns.
async fn portainer_backend(
    p: &PortainerConfig,
    settings: ResolvedSettings,
) -> Result<PortainerBackend, AppError> {
    let api = PortainerClient::new(crate::http::client_without_redirects()?, p);
    info!(
        endpoint_id = p.endpoint_id,
        host = p.url.host_str().unwrap_or_default(),
        "redeploy backend: portainer (Docker access is read-only)"
    );
    if settings.cleanup || settings.prune_dangling {
        warn!(
            "cleanup and prune_dangling need Docker write access and are ignored in Portainer mode"
        );
    }
    check_portainer(&api, p.endpoint_id).await;
    Ok(PortainerBackend {
        api: Arc::new(api),
        timing: RedeployTiming::new(p.deploy_timeout),
        endpoint_id: p.endpoint_id,
    })
}

/// Report at startup whether Portainer answers and the endpoint and its stacks are visible.
async fn check_portainer(api: &dyn PortainerApi, endpoint_id: u32) {
    match api.endpoint_visible().await {
        Ok(true) => {}
        Ok(false) => warn!(
            endpoint_id,
            "portainer: endpoint {endpoint_id} does not exist or is not visible to this API key"
        ),
        Err(e) => {
            warn!(error = %e, "portainer: API check failed; will retry when an update is due");
            return;
        }
    }
    match api.stacks().await {
        Ok(stacks) if stacks.is_empty() => info!(
            stacks = 0,
            "portainer: API reachable, but no stacks are visible on this endpoint; if some exist, the API key's user may lack access to them"
        ),
        Ok(stacks) => info!(stacks = stacks.len(), "portainer: API reachable"),
        Err(e) => {
            warn!(error = %e, "portainer: API check failed; will retry when an update is due")
        }
    }
}

/// Resolve on the first SIGINT (Ctrl-C) or, on Unix, SIGTERM.
async fn wait_for_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = term.recv() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Secret;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// A client for endpoint 3 of the Portainer at `uri`.
    fn client(uri: &str) -> PortainerClient {
        let cfg = PortainerConfig {
            url: url::Url::parse(uri).unwrap(),
            api_key: Secret::new("ptr_key"),
            endpoint_id: 3,
            deploy_timeout: Duration::from_secs(5),
        };
        PortainerClient::new(crate::http::client_without_redirects().unwrap(), &cfg)
    }

    /// A missing endpoint and an empty stack list are both called out at startup.
    #[tokio::test]
    async fn startup_check_names_a_missing_endpoint_and_invisible_stacks() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/endpoints/3"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/stacks"))
            .respond_with(ResponseTemplate::new(200).set_body_string("[]"))
            .mount(&server)
            .await;
        let (logs, _guard) = crate::testlog::capture();
        check_portainer(&client(&server.uri()), 3).await;
        let text = logs.text();
        assert!(
            text.contains("endpoint 3 does not exist or is not visible to this API key"),
            "{text}"
        );
        assert!(
            text.contains("no stacks are visible on this endpoint"),
            "{text}"
        );
    }
}
