use std::collections::HashMap;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use tracing::{info, warn};

use crate::config::{CredentialStore, PortainerConfig, ResolvedSettings, Runtime, RuntimeSettings};
use crate::docker::check::DockerCheck;
use crate::docker::recreate::{Cleanup, DockerOps, recreate_with_health};
use crate::docker::{Docker, container_name};
use crate::errors::AppError;
use crate::health::{Clock, HealthConfig, HealthProbe, TokioClock};
use crate::labels::{self, Mode, Policy};
use crate::nerdctl::Nerdctl;
use crate::portainer::redeploy::{
    RedeployOutcome, RedeployRequest, RedeployTiming, Target, find_target, health_text, redeploy,
};
use crate::portainer::{PortainerApi, PortainerClient};
use crate::rollout::{self, RolloutConfig, RolloutReport, RolloutStep};
use crate::updater::RecreateOutcome;

/// `freshdock recreate` refused to touch the container.
#[derive(Debug, thiserror::Error)]
pub enum RecreateError {
    /// The container is not opted into freshdock.
    #[error(
        "refusing to recreate {container}: not opted into freshdock (enable={enabled}, \
         mode={mode}; set freshdock.enable=true and a mode other than off)"
    )]
    NotOptedIn {
        container: String,
        enabled: bool,
        mode: Mode,
    },
    /// Portainer mode only redeploys a running container.
    #[error("refusing to recreate {container}: no running container has that name or id")]
    NotRunning { container: String },
    /// The daemon listed the container without an id, so the webhook cannot be bound to it.
    #[error("refusing to recreate {container}: the daemon reported no container id for it")]
    NoId { container: String },
}

/// Recreate a single container by name, health-gated: inspect → pull → stop →
/// rename → create → start → wait-for-healthy → (remove old | rollback).
///
/// ## Policy gate
///
/// This is a *manual* admin tool, not the automatic update loop, so the
/// `freshdock.mode` knob (live / nightly / weekly / monthly / watch) is
/// **deliberately not** enforced here — those modes describe how the
/// scheduler treats the container, not whether the operator can ever
/// touch it. A `mode=watch` container is a perfectly valid target for
/// `freshdock recreate`: the operator has explicitly typed the command.
///
/// What we *do* refuse is the two opt-out signals from PLAN §4 ("honest
/// defaults"): containers without `freshdock.enable=true`, and containers
/// with `freshdock.mode=off`. Those are the user saying "this container
/// is not a freshdock target at all" and we respect that even on a
/// manual invocation.
///
/// Under `watch_all` (issue #79) an unlabelled container counts as opted in,
/// so the gate passes; the explicit opt-outs above are still refused.
///
/// Thin entry: wires the live daemon + default health timing, delegates to the
/// testable [`run_with`].
pub async fn run(
    name: String,
    credentials: Arc<CredentialStore>,
    settings: ResolvedSettings,
    runtime: RuntimeSettings,
    portainer: Option<PortainerConfig>,
) -> Result<(), AppError> {
    let health = HealthConfig::default();
    match runtime.runtime {
        Runtime::Docker => {
            let docker = Docker::connect(credentials).await?;
            if let Some(p) = portainer {
                let api = PortainerClient::new(crate::http::client_without_redirects()?, &p);
                return run_portainer(
                    &docker,
                    &api,
                    &RedeployTiming::new(p.deploy_timeout),
                    &health,
                    &TokioClock,
                    &name,
                    settings,
                )
                .await;
            }
            run_with(
                &docker,
                &name,
                &health,
                &TokioClock,
                settings,
                current_unix_timestamp,
            )
            .await
        }
        Runtime::Nerdctl => {
            let nerdctl = Nerdctl::connect(&runtime, credentials).await?;
            nerdctl.sweep_or_warn().await;
            nerdctl.note_running().await;
            let result = run_with(
                &nerdctl,
                &name,
                &health,
                &TokioClock,
                settings,
                current_unix_timestamp,
            )
            .await;
            // The daemon does this on every pass; a one-off run has only now.
            nerdctl.release_unneeded_images().await;
            result
        }
    }
}

/// Testable core of `recreate`: parameterised over the daemon ops, health
/// timing, clock, and timestamp source so unit tests can exercise the policy
/// gate without a live socket. `settings` carries the `[settings]` defaults;
/// the per-container `freshdock.cleanup` label still wins.
pub async fn run_with(
    docker: &(impl DockerOps + HealthProbe),
    name: &str,
    health: &HealthConfig,
    clock: &impl Clock,
    settings: ResolvedSettings,
    ts_provider: impl Fn() -> i64,
) -> Result<(), AppError> {
    let spec = docker.inspect(name).await?;

    let empty: HashMap<String, String> = HashMap::new();
    let policy = opted_in(spec.labels().unwrap_or(&empty), name, settings)?;

    // A compose member is rolled out with the rest of its project (#78); the
    // operator named one container, but the stack is the unit of work.
    if settings.compose_aware
        && let Some(report) = rollout::for_container(
            docker,
            &spec.name,
            spec.labels().unwrap_or(&empty),
            &RolloutConfig {
                health: health.clone(),
                prune_dangling: settings.prune_dangling,
                one_shot_timeout: settings.one_shot_timeout,
                // Asked for by hand: take everything on the tag.
                tag_image_id: None,
            },
            clock,
            settings.policy_defaults(),
            crate::selfid::own_container_id_prefix().as_deref(),
            &ts_provider,
        )
        .await
    {
        print_rollout(&report);
        return Ok(());
    }

    let cleanup = Cleanup {
        remove_replaced: policy.cleanup,
        prune_dangling: settings.prune_dangling,
    };
    let outcome = recreate_with_health(
        docker,
        name,
        health,
        clock,
        cleanup,
        &policy.hooks,
        ts_provider,
    )
    .await?;
    // Exhaustive match (no wildcard) on purpose: a new `RecreateOutcome`
    // variant forces this site to decide what to print.
    match outcome {
        RecreateOutcome::Recreated { old_name, new_id } => {
            info!(
                container = %name,
                archived_as = %old_name,
                new_id = %new_id,
                "recreate complete — new container healthy, old container removed"
            );
            println!(
                "recreated {name}: healthy — removed old container {old_name}, new id {new_id}"
            );
        }
        RecreateOutcome::RolledBack(event) => {
            warn!(
                container = %name,
                reason = ?event.reason,
                restored_from = %event.restored_from,
                "recreate rolled back — previous container restored"
            );
            println!(
                "recreate failed for {name}: new image was unhealthy ({:?}); rolled back to the previous container (restored from {})",
                event.reason, event.restored_from
            );
        }
        RecreateOutcome::SkippedByHook(reason) => {
            info!(
                container = %name,
                %reason,
                "recreate skipped by the pre-update hook — container left unchanged"
            );
            println!("recreate skipped for {name}: {reason} — container left unchanged");
        }
    }
    Ok(())
}

/// The opt-in gate shared by both backends, plus the watchtower label notes.
fn opted_in(
    container_labels: &HashMap<String, String>,
    name: &str,
    settings: ResolvedSettings,
) -> Result<Policy, AppError> {
    let policy = labels::parse_policy(container_labels, settings.policy_defaults())?;
    if !policy.enabled || policy.mode == Mode::Off {
        return Err(RecreateError::NotOptedIn {
            container: name.to_owned(),
            enabled: policy.enabled,
            mode: policy.mode,
        }
        .into());
    }

    for note in labels::watchtower_diagnostics(container_labels) {
        warn!(container = %name, %note, "watchtower label");
    }
    Ok(policy)
}

/// `recreate` in Portainer mode (#114): the same gate, then a webhook redeploy; no rollback.
pub async fn run_portainer<D>(
    docker: &D,
    api: &dyn PortainerApi,
    timing: &RedeployTiming,
    health: &HealthConfig,
    clock: &impl Clock,
    name: &str,
    settings: ResolvedSettings,
) -> Result<(), AppError>
where
    D: DockerCheck + HealthProbe + Sync,
{
    let running = docker.list_running().await?;
    let Some(container) = find_target(&running, Target::Lookup(name)) else {
        return Err(RecreateError::NotRunning {
            container: name.to_owned(),
        }
        .into());
    };
    let empty = HashMap::new();
    let policy = opted_in(
        container.labels.as_ref().unwrap_or(&empty),
        &container_name(container),
        settings,
    )?;
    if policy.hooks.post_update.is_some() {
        warn!(container = %name, "the post-update hook is not run in Portainer mode");
    }
    if policy.cleanup || settings.prune_dangling {
        warn!(container = %name, "cleanup and prune_dangling are ignored in Portainer mode");
    }
    let own_id_prefix = crate::selfid::own_container_id_prefix();
    // The full id of the container that passed the gate, so a same-named swap cannot be fired.
    let Some(checked_id) = container.id.clone().filter(|id| !id.is_empty()) else {
        return Err(RecreateError::NoId {
            container: name.to_owned(),
        }
        .into());
    };
    let req = RedeployRequest {
        target: Target::Id(&checked_id),
        compose_aware: settings.compose_aware,
        expect_new_image: false,
        own_id_prefix: own_id_prefix.as_deref(),
    };
    match redeploy(docker, api, timing, health, clock, req).await? {
        RedeployOutcome::Updated { replaced, .. } => {
            info!(container = %name, replaced = replaced.len(), "recreate through Portainer complete");
            println!("redeployed {name} through Portainer; replaced and healthy:");
            for r in &replaced {
                println!("  {}: new id {}", r.name, r.new_id);
            }
        }
        RedeployOutcome::Skipped { reason, .. } => {
            info!(container = %name, %reason, "recreate through Portainer skipped");
            println!("recreate skipped for {name}: {reason}; nothing was changed");
        }
        RedeployOutcome::Unhealthy {
            container, health, ..
        } => {
            warn!(container = %name, unhealthy = %container, "recreate through Portainer unhealthy; not rolled back");
            println!(
                "recreate failed for {name}: Portainer redeployed it but {container} is unhealthy \
                 ({}); freshdock has read-only Docker access and did not roll back",
                health_text(health)
            );
        }
        RedeployOutcome::NotLanded { cause, .. } => {
            warn!(container = %name, %cause, "recreate through Portainer did not land");
            println!("recreate failed for {name}: {cause}");
        }
    }
    Ok(())
}

fn current_unix_timestamp() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Report a rollout on stdout, one line per step plus the verdict, in the
/// order it happened.
fn print_rollout(report: &RolloutReport) {
    println!("rollout of compose project {}:", report.project);
    for step in &report.steps {
        match step {
            RolloutStep::OneShotCompleted { container } => {
                println!("  {container}: re-ran to a successful exit")
            }
            RolloutStep::Updated {
                container, new_id, ..
            } => {
                println!("  {container}: updated and healthy (new id {new_id})")
            }
            RolloutStep::Restarted { container } => {
                println!("  {container}: restarted (depends_on restart: true)")
            }
        }
    }
    match &report.aborted {
        None if report.steps.is_empty() => {
            println!("rollout did nothing:");
            for skipped in &report.skipped {
                println!("  {}: {}", skipped.container, skipped.reason);
            }
        }
        None => println!("rollout complete: {} step(s)", report.steps.len()),
        Some(reason) => println!(
            "rollout ABORTED: {reason}. The services after this point were not touched \
             and are still running their previous image."
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::docker::DockerError;
    use crate::docker::spec::ContainerSpec;
    use crate::health::{ContainerRuntimeState, TokioClock};
    use crate::registry::ImageRef;
    use async_trait::async_trait;
    use bollard::models::ContainerConfig;

    /// Fake whose only real method is `inspect` (returns a configurable label
    /// set). `pull` records into `calls` and errors; every op past it panics.
    struct GateOps {
        labels: Option<HashMap<String, String>>,
        calls: std::sync::Mutex<Vec<&'static str>>,
    }

    impl GateOps {
        fn with_labels(pairs: &[(&str, &str)]) -> Self {
            Self {
                labels: Some(
                    pairs
                        .iter()
                        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                        .collect(),
                ),
                calls: std::sync::Mutex::new(Vec::new()),
            }
        }
        fn without_labels() -> Self {
            Self {
                labels: None,
                calls: std::sync::Mutex::new(Vec::new()),
            }
        }
        fn calls(&self) -> Vec<&'static str> {
            self.calls.lock().expect("calls mutex poisoned").clone()
        }
    }

    #[async_trait]
    impl DockerOps for GateOps {
        async fn inspect(&self, name: &str) -> Result<ContainerSpec, DockerError> {
            Ok(ContainerSpec {
                name: name.to_owned(),
                image_ref: "nginx:alpine".to_owned(),
                image_id: None,
                body: crate::docker::spec::SpecBody::Docker(crate::docker::spec::DockerSpec {
                    config: ContainerConfig {
                        labels: self.labels.clone(),
                        ..Default::default()
                    },
                    host_config: None,
                    network_endpoints: None,
                }),
            })
        }
        async fn pull(&self, _image_ref: &ImageRef) -> Result<(), DockerError> {
            // An error, never a panic: reaching pull is what a gate-pass asserts.
            self.calls
                .lock()
                .expect("calls mutex poisoned")
                .push("pull");
            Err(DockerError::Spec(crate::docker::spec::SpecError::Missing(
                "pull refused by the test fake",
            )))
        }
        async fn stop(
            &self,
            _name: &str,
            _signal: Option<&str>,
            _timeout_s: Option<i64>,
        ) -> Result<(), DockerError> {
            panic!("policy gate must refuse before stop");
        }
        async fn rename(&self, _name: &str, _ts_unix: i64) -> Result<String, DockerError> {
            panic!("policy gate must refuse before rename");
        }
        async fn create_from_spec(
            &self,
            _name: &str,
            _spec: &ContainerSpec,
            _image: &str,
        ) -> Result<String, DockerError> {
            panic!("policy gate must refuse before create");
        }
        async fn start(&self, _name_or_id: &str) -> Result<(), DockerError> {
            panic!("policy gate must refuse before start");
        }
        async fn remove(&self, _name_or_id: &str, _force: bool) -> Result<(), DockerError> {
            panic!("policy gate must refuse before remove");
        }
        async fn rename_to(&self, _from: &str, _to: &str) -> Result<(), DockerError> {
            panic!("policy gate must refuse before rename_to");
        }
        async fn remove_image(&self, _id: &str, _force: bool) -> Result<(), DockerError> {
            panic!("policy gate must refuse before remove_image");
        }
        async fn prune_dangling_images(&self) -> Result<(), DockerError> {
            panic!("policy gate must refuse before prune_dangling_images");
        }
        async fn exec_hook(
            &self,
            _name_or_id: &str,
            _command: &str,
            _timeout: Option<std::time::Duration>,
        ) -> Result<crate::docker::recreate::HookStatus, DockerError> {
            panic!("policy gate must refuse before exec_hook");
        }
        async fn list_network_dependents(&self, _name: &str) -> Result<Vec<String>, DockerError> {
            panic!("policy gate must refuse before list_network_dependents");
        }
    }

    #[async_trait]
    impl HealthProbe for GateOps {
        async fn probe_state(&self, _id: &str) -> Result<ContainerRuntimeState, DockerError> {
            panic!("policy gate must refuse before any health probe");
        }
    }

    async fn assert_refused_with(ops: GateOps, settings: ResolvedSettings) {
        let err = run_with(
            &ops,
            "c",
            &HealthConfig::default(),
            &TokioClock,
            settings,
            || 0,
        )
        .await
        .expect_err("a refused recreate must fail so a script can see it");
        assert!(
            matches!(err, AppError::Recreate(RecreateError::NotOptedIn { .. })),
            "{err}"
        );
        assert!(ops.calls().is_empty(), "a refusal must touch nothing");
    }

    async fn assert_refused(ops: GateOps) {
        assert_refused_with(ops, ResolvedSettings::default()).await;
    }

    /// Settings with the opt-out mode switched on.
    fn watch_all() -> ResolvedSettings {
        ResolvedSettings {
            watch_all: true,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn no_freshdock_labels_is_refused() {
        assert_refused(GateOps::without_labels()).await;
    }

    #[tokio::test]
    async fn enable_false_is_refused() {
        assert_refused(GateOps::with_labels(&[("freshdock.enable", "false")])).await;
    }

    #[tokio::test]
    async fn mode_off_is_refused() {
        assert_refused(GateOps::with_labels(&[
            ("freshdock.enable", "true"),
            ("freshdock.mode", "off"),
        ]))
        .await;
    }

    #[tokio::test]
    async fn a_refusal_names_the_observed_enable_and_mode() {
        let ops = GateOps::with_labels(&[("freshdock.enable", "true"), ("freshdock.mode", "off")]);
        let err = run_with(
            &ops,
            "c",
            &HealthConfig::default(),
            &TokioClock,
            ResolvedSettings::default(),
            || 0,
        )
        .await
        .expect_err("a refused recreate must fail so a script can see it");
        let rendered = err.to_string();
        assert!(rendered.contains("enable=true"), "{rendered}");
        assert!(rendered.contains("mode=off"), "{rendered}");
    }

    // --- watch_all opt-out mode (issue #79) ---

    #[tokio::test]
    async fn unlabelled_with_watch_all_passes_the_gate() {
        // A refusal and a gate-pass both return `Err`; the pull separates them.
        let ops = GateOps::without_labels();
        let err = run_with(
            &ops,
            "c",
            &HealthConfig::default(),
            &TokioClock,
            watch_all(),
            || 0,
        )
        .await
        .expect_err("the test fake fails the pull");
        assert!(
            !matches!(err, AppError::Recreate(RecreateError::NotOptedIn { .. })),
            "watch_all must let an unlabelled container through the gate: {err}"
        );
        assert_eq!(ops.calls(), ["pull"]);
    }

    #[tokio::test]
    async fn enable_false_with_watch_all_is_refused() {
        assert_refused_with(
            GateOps::with_labels(&[("freshdock.enable", "false")]),
            watch_all(),
        )
        .await;
    }

    #[tokio::test]
    async fn mode_off_with_watch_all_is_refused() {
        assert_refused_with(
            GateOps::with_labels(&[("freshdock.mode", "off")]),
            watch_all(),
        )
        .await;
    }

    // --- Portainer mode (issue #114) ---

    use crate::docker::container::ContainerInfo;
    use crate::portainer::{PortainerError, Stack, TriggerResult, Webhook, WebhookToken};

    /// The read-only daemon: one container, whose id the fake Portainer swaps.
    struct ReadOnlyNode(Arc<std::sync::Mutex<Vec<ContainerInfo>>>);

    #[async_trait]
    impl DockerCheck for ReadOnlyNode {
        /// The shared container list.
        async fn list_running(&self) -> Result<Vec<ContainerInfo>, DockerError> {
            Ok(self.0.lock().unwrap().clone())
        }
        /// Never needed by a Portainer recreate.
        async fn inspect_image(
            &self,
            _image: &str,
        ) -> Result<crate::docker::check::LocalImage, DockerError> {
            unreachable!("a Portainer recreate inspects no image")
        }
        /// Never needed by a Portainer recreate.
        async fn container_image(
            &self,
            _id: &str,
        ) -> Result<crate::docker::check::ContainerImage, DockerError> {
            unreachable!("a Portainer recreate inspects no container image")
        }
    }

    #[async_trait]
    impl HealthProbe for ReadOnlyNode {
        /// Every replacement is healthy.
        async fn probe_state(&self, _id: &str) -> Result<ContainerRuntimeState, DockerError> {
            Ok(ContainerRuntimeState::HealthHealthy)
        }
    }

    /// A Portainer with one container webhook that replaces the container when fired.
    struct OneHook {
        running: Arc<std::sync::Mutex<Vec<ContainerInfo>>>,
        fired: std::sync::atomic::AtomicUsize,
    }

    #[async_trait]
    impl PortainerApi for OneHook {
        /// No stacks.
        async fn stacks(&self) -> Result<Vec<Stack>, PortainerError> {
            Ok(Vec::new())
        }
        /// Never asked for: there is no stack.
        async fn stack(&self, _id: u64) -> Result<Stack, PortainerError> {
            unreachable!("no stack exists")
        }
        /// The one webhook, for any container.
        async fn container_webhook(
            &self,
            _container_id: &str,
        ) -> Result<Option<WebhookToken>, PortainerError> {
            Ok(WebhookToken::parse("6d5c8f0e-1111-4222-8333-944455556666"))
        }
        /// Count the POST and give the container a new id.
        async fn trigger(&self, _hook: &Webhook) -> Result<TriggerResult, PortainerError> {
            self.fired.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            for c in self.running.lock().unwrap().iter_mut() {
                c.id = Some("new-id".into());
            }
            Ok(TriggerResult::Accepted)
        }
    }

    /// Recreate `c` (labelled `labels`) through the fakes; returns the result and POST count.
    async fn portainer_recreate(labels: &[(&str, &str)]) -> (Result<(), AppError>, usize) {
        let running = Arc::new(std::sync::Mutex::new(vec![ContainerInfo {
            names: Some(vec!["/c".into()]),
            id: Some("old-id".into()),
            image_id: Some("img".into()),
            labels: Some(
                labels
                    .iter()
                    .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                    .collect(),
            ),
            ..Default::default()
        }]));
        let api = OneHook {
            running: running.clone(),
            fired: std::sync::atomic::AtomicUsize::new(0),
        };
        let result = run_portainer(
            &ReadOnlyNode(running),
            &api,
            &RedeployTiming::new(std::time::Duration::from_secs(60)),
            &HealthConfig::default(),
            &TokioClock,
            "c",
            ResolvedSettings::default(),
        )
        .await;
        (result, api.fired.load(std::sync::atomic::Ordering::SeqCst))
    }

    /// A daemon whose first listing differs from every later one.
    struct ShiftingNode {
        first: std::sync::Mutex<Option<Vec<ContainerInfo>>>,
        later: Vec<ContainerInfo>,
    }

    #[async_trait]
    impl DockerCheck for ShiftingNode {
        /// The first listing once, then the later one.
        async fn list_running(&self) -> Result<Vec<ContainerInfo>, DockerError> {
            Ok(self
                .first
                .lock()
                .unwrap()
                .take()
                .unwrap_or_else(|| self.later.clone()))
        }
        /// Never needed by a Portainer recreate.
        async fn inspect_image(
            &self,
            _image: &str,
        ) -> Result<crate::docker::check::LocalImage, DockerError> {
            unreachable!("a Portainer recreate inspects no image")
        }
        /// Never needed by a Portainer recreate.
        async fn container_image(
            &self,
            _id: &str,
        ) -> Result<crate::docker::check::ContainerImage, DockerError> {
            unreachable!("a Portainer recreate inspects no container image")
        }
    }

    #[async_trait]
    impl HealthProbe for ShiftingNode {
        /// Never reached: nothing is fired.
        async fn probe_state(&self, _id: &str) -> Result<ContainerRuntimeState, DockerError> {
            unreachable!("nothing is fired")
        }
    }

    /// A container named `c` with this id and labels.
    fn named_c(id: &str, labels: &[(&str, &str)]) -> ContainerInfo {
        ContainerInfo {
            names: Some(vec!["/c".into()]),
            id: Some(id.into()),
            image_id: Some("img".into()),
            labels: Some(
                labels
                    .iter()
                    .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                    .collect(),
            ),
            ..Default::default()
        }
    }

    /// The webhook is bound to the container that passed the gate, not to its name.
    #[tokio::test(start_paused = true)]
    async fn portainer_recreate_never_fires_for_a_same_named_replacement() {
        let node = ShiftingNode {
            first: std::sync::Mutex::new(Some(vec![named_c(
                "checked-id",
                &[("freshdock.enable", "true")],
            )])),
            later: vec![named_c("other-id", &[("freshdock.enable", "false")])],
        };
        let api = OneHook {
            running: Arc::new(std::sync::Mutex::new(Vec::new())),
            fired: std::sync::atomic::AtomicUsize::new(0),
        };
        let result = run_portainer(
            &node,
            &api,
            &RedeployTiming::new(std::time::Duration::from_secs(60)),
            &HealthConfig::default(),
            &TokioClock,
            "c",
            ResolvedSettings::default(),
        )
        .await;
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(api.fired.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    /// A container listed without an id is refused rather than looked up by name.
    #[tokio::test(start_paused = true)]
    async fn portainer_recreate_refuses_a_container_without_an_id() {
        let mut c = named_c("", &[("freshdock.enable", "true")]);
        c.id = None;
        let node = ShiftingNode {
            first: std::sync::Mutex::new(None),
            later: vec![c],
        };
        let api = OneHook {
            running: Arc::new(std::sync::Mutex::new(Vec::new())),
            fired: std::sync::atomic::AtomicUsize::new(0),
        };
        let result = run_portainer(
            &node,
            &api,
            &RedeployTiming::new(std::time::Duration::from_secs(60)),
            &HealthConfig::default(),
            &TokioClock,
            "c",
            ResolvedSettings::default(),
        )
        .await;
        assert!(
            matches!(result, Err(AppError::Recreate(RecreateError::NoId { .. }))),
            "{result:?}"
        );
        assert_eq!(api.fired.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    /// The opt-in gate applies in Portainer mode too, before any webhook.
    #[tokio::test(start_paused = true)]
    async fn portainer_recreate_refuses_a_container_that_is_not_opted_in() {
        let (result, fired) = portainer_recreate(&[("freshdock.mode", "live")]).await;
        assert!(
            matches!(
                result,
                Err(AppError::Recreate(RecreateError::NotOptedIn { .. }))
            ),
            "{result:?}"
        );
        assert_eq!(fired, 0);
    }

    /// What Portainer mode cannot do for a manual recreate is said, not dropped.
    #[tokio::test(start_paused = true)]
    async fn portainer_recreate_warns_about_post_update_hooks_and_cleanup() {
        let (logs, _guard) = crate::testlog::capture();
        let (result, _) = portainer_recreate(&[
            ("freshdock.enable", "true"),
            ("freshdock.lifecycle.post-update", "/warm-cache.sh"),
            ("freshdock.cleanup", "true"),
        ])
        .await;
        assert!(result.is_ok(), "{result:?}");
        let text = logs.text();
        assert!(text.contains("post-update hook is not run"), "{text}");
        assert!(
            text.contains("cleanup and prune_dangling are ignored"),
            "{text}"
        );
    }

    /// An opted-in container is redeployed through its webhook, even on the same image.
    #[tokio::test(start_paused = true)]
    async fn portainer_recreate_fires_the_webhook_for_an_opted_in_container() {
        let (result, fired) = portainer_recreate(&[("freshdock.enable", "true")]).await;
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(fired, 1);
    }
}
