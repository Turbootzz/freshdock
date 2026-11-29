//! Redeploy through a Portainer webhook and judge it over the read-only socket.
//! Bounded by [`DockerCheck`] and [`HealthProbe`] only, so no Docker write compiles.

use std::fmt;
use std::time::Duration;

use async_trait::async_trait;
use bollard::models::ContainerSummary;
use futures::future::join_all;
use tokio::time::Instant;
use tracing::{debug, info, warn};

use super::{DeployMark, PortainerApi, PortainerError, StackFailure, TriggerResult, Webhook};
use crate::compose;
use crate::docker::check::DockerCheck;
use crate::docker::{DockerError, container_name, network_mode_references};
use crate::health::{
    Clock, ContainerRuntimeState, HealthConfig, HealthOutcome, HealthProbe, wait_for_health,
};
use crate::labels;

/// How long and how often a redeploy is waited on.
#[derive(Debug, Clone, Copy)]
pub struct RedeployTiming {
    /// Upper bound on the wait for the replacement, counted once the POST returned.
    pub deploy_timeout: Duration,
    pub poll_interval: Duration,
    /// Idle time after which a stack webhook did nothing, or its siblings are done.
    pub settle: Duration,
    /// Delay between attempts while Portainer answers 409.
    pub busy_delay: Duration,
    pub busy_attempts: u32,
}

impl RedeployTiming {
    /// Production timing around the configured deploy timeout.
    pub fn new(deploy_timeout: Duration) -> Self {
        Self {
            deploy_timeout,
            poll_interval: Duration::from_secs(3),
            settle: Duration::from_secs(60),
            busy_delay: Duration::from_secs(10),
            busy_attempts: 6,
        }
    }
}

/// Which container a redeploy is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target<'a> {
    /// A name, full id or unique id prefix, as a person typed it.
    Lookup(&'a str),
    /// The exact full id of a container already checked; never re-resolved by name.
    Id(&'a str),
}

/// One redeploy request.
#[derive(Debug, Clone, Copy)]
pub struct RedeployRequest<'a> {
    pub target: Target<'a>,
    /// Look the container's compose project up as a Portainer stack.
    pub compose_aware: bool,
    /// Require a new image id (the scheduler); a manual recreate does not.
    pub expect_new_image: bool,
    /// freshdock's own container id prefix, so its own stack is never redeployed.
    pub own_id_prefix: Option<&'a str>,
}

/// What a webhook redeploys.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unit {
    /// The whole stack; `members` are its containers running beforehand.
    Stack {
        name: String,
        members: Vec<String>,
    },
    Container {
        name: String,
    },
}

impl Unit {
    /// Every container the redeploy covers.
    pub fn members(&self) -> Vec<String> {
        match self {
            Unit::Stack { members, .. } => members.clone(),
            Unit::Container { name } => vec![name.clone()],
        }
    }
}

impl fmt::Display for Unit {
    /// `stack <name>` or `container <name>`, for logs.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Unit::Stack { name, .. } => write!(f, "stack {name}"),
            Unit::Container { name } => write!(f, "container {name}"),
        }
    }
}

/// A container that came back with a new id and passed its health gate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Replaced {
    pub name: String,
    pub new_id: String,
}

/// Why no webhook was fired.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkipReason {
    NoWebhook {
        project: Option<String>,
    },
    AmbiguousStack {
        project: String,
    },
    PreUpdateHook {
        container: String,
    },
    NetworkDependents {
        owner: String,
        dependents: Vec<String>,
    },
    /// A stack member opts out, and there is no container webhook to use instead.
    OptedOutMember {
        container: String,
    },
    /// The stack runs freshdock itself, and there is no container webhook to use instead.
    OwnStack {
        container: String,
    },
    NotRunning,
}

impl SkipReason {
    /// Why a stack webhook was not usable, without the "no container webhook" clause.
    fn stack_cause(&self) -> String {
        match self {
            SkipReason::OptedOutMember { container } => {
                format!("{container} opts out of freshdock")
            }
            SkipReason::OwnStack { container } => {
                format!("the stack also runs freshdock itself ({container})")
            }
            other => other.to_string(),
        }
    }
}

impl fmt::Display for SkipReason {
    /// The one wording for logs, stdout and notifications.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SkipReason::NoWebhook {
                project: Some(project),
            } => write!(
                f,
                "no Portainer webhook found (no stack webhook for stack {project} and no container webhook)"
            ),
            SkipReason::NoWebhook { project: None } => {
                f.write_str("no Portainer container webhook is enabled for this container")
            }
            SkipReason::AmbiguousStack { project } => write!(
                f,
                "more than one Portainer stack on this environment is named {project}"
            ),
            SkipReason::PreUpdateHook { container } => write!(
                f,
                "{container} has a pre-update hook, which cannot run in Portainer mode"
            ),
            SkipReason::NetworkDependents { owner, dependents } => write!(
                f,
                "{} {} the network namespace of {owner} and would lose networking on a redeploy",
                dependents.join(", "),
                if dependents.len() == 1 {
                    "shares"
                } else {
                    "share"
                }
            ),
            SkipReason::OptedOutMember { .. } | SkipReason::OwnStack { .. } => write!(
                f,
                "{}, so the stack webhook is not used, and this container has no container webhook",
                self.stack_cause()
            ),
            SkipReason::NotRunning => f.write_str("no running container has that name or id"),
        }
    }
}

/// The webhook fired but the update was not observed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotLanded {
    TimedOut,
    /// Accepted, but the container was not replaced.
    NotReplaced {
        /// Portainer reported a deploy that ran to completion.
        deployed: bool,
        force_update: Option<bool>,
    },
    SameImage {
        force_pull: Option<bool>,
    },
    /// Portainer reported the deploy as failed (`Status == 4`).
    DeployFailed {
        message: String,
    },
    /// The stack status could not be read at any point of the wait.
    Unreachable,
}

impl fmt::Display for NotLanded {
    /// Each wording names the Portainer setting that fixes it, when one does.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            NotLanded::TimedOut => {
                f.write_str("the container was not replaced within the deploy timeout")
            }
            NotLanded::NotReplaced {
                force_update: Some(false),
                ..
            } => f.write_str(
                "the webhook was accepted but the container was not replaced \
                 (enable Force redeployment on the git stack; without it the webhook only acts on a new commit)",
            ),
            NotLanded::NotReplaced { deployed: true, .. } => f.write_str(
                "Portainer ran the deploy, but compose did not recreate the container \
                 because nothing in it changed",
            ),
            NotLanded::NotReplaced { .. } => f.write_str(
                "the webhook was accepted but the container was not replaced \
                 (compose only recreates a service whose image or configuration changed)",
            ),
            NotLanded::SameImage {
                force_pull: Some(false),
            } => f.write_str(
                "the container was replaced but still runs the same image \
                 (enable Re-pull image on the git stack)",
            ),
            NotLanded::SameImage { .. } => f.write_str(
                "the container was replaced but still runs the same image \
                 (the image Portainer pulled is the one it already ran)",
            ),
            NotLanded::DeployFailed { message } if message.is_empty() => {
                f.write_str("Portainer reported the deploy as failed")
            }
            NotLanded::DeployFailed { message } => {
                write!(f, "Portainer reported the deploy as failed: {message}")
            }
            NotLanded::Unreachable => f.write_str(
                "Portainer could not be reached during the redeploy, so its outcome is unknown",
            ),
        }
    }
}

/// How a redeploy ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RedeployOutcome {
    Updated {
        unit: Unit,
        replaced: Vec<Replaced>,
    },
    /// Nothing was fired.
    Skipped {
        unit: Option<Unit>,
        reason: SkipReason,
    },
    /// Replaced, but a replacement failed its health gate. Not rolled back.
    Unhealthy {
        unit: Unit,
        container: String,
        health: HealthOutcome,
    },
    NotLanded {
        unit: Unit,
        cause: NotLanded,
    },
}

/// Nothing was fired, or Portainer answered 409 on every attempt.
#[derive(Debug, thiserror::Error)]
pub enum RedeployError {
    #[error(transparent)]
    Portainer(#[from] PortainerError),
    #[error("listing containers before the redeploy failed: {0}")]
    Docker(#[from] DockerError),
}

/// Human phrasing of a failed health verdict.
pub fn health_text(health: HealthOutcome) -> &'static str {
    match health {
        HealthOutcome::Healthy => "healthy",
        HealthOutcome::Timeout => "health check timed out",
        HealthOutcome::Crashed => "the new container exited",
    }
}

/// Fire the webhook for `req.target` once, wait for the replacement and health-gate it.
pub async fn redeploy<D>(
    docker: &D,
    api: &dyn PortainerApi,
    timing: &RedeployTiming,
    health: &HealthConfig,
    clock: &impl Clock,
    req: RedeployRequest<'_>,
) -> Result<RedeployOutcome, RedeployError>
where
    D: DockerCheck + HealthProbe + Sync,
{
    let before = docker.list_running().await?;
    let Some(trigger) = find_target(&before, req.target) else {
        return Ok(RedeployOutcome::Skipped {
            unit: None,
            reason: SkipReason::NotRunning,
        });
    };
    let name = container_name(trigger);
    let old_id = trigger.id.clone().unwrap_or_default();
    let old_image = trigger.image_id.clone();
    let project = req
        .compose_aware
        .then(|| compose::parse(trigger.labels.as_ref()?))
        .flatten()
        .map(|c| c.project);

    let mut stack = None;
    let mut blocker = None;
    if let Some(project) = project.as_deref() {
        let mut matches: Vec<_> = api
            .stacks()
            .await?
            .into_iter()
            .filter(|s| s.name.eq_ignore_ascii_case(project))
            .collect();
        if matches.len() > 1 {
            return Ok(RedeployOutcome::Skipped {
                unit: None,
                reason: SkipReason::AmbiguousStack {
                    project: project.to_owned(),
                },
            });
        }
        if let Some((found, token)) = matches
            .pop()
            .and_then(|s| s.webhook.clone().map(|token| (s, token)))
        {
            let members: Vec<&ContainerSummary> = before
                .iter()
                .filter(|c| label(c, compose::LABEL_PROJECT) == Some(project))
                .collect();
            let everyone = docker.project_containers(project).await?;
            let everyone: Vec<&ContainerSummary> = match &everyone {
                Some(all) => all.iter().collect(),
                None => members.clone(),
            };
            match stack_blocker(&before, &members, &everyone, req.own_id_prefix) {
                Some(reason) => blocker = Some((found.name, reason)),
                None => {
                    let members = members.into_iter().map(container_name).collect();
                    stack = Some((found, token, members));
                }
            }
        }
    }
    let mut facts = StackFacts::default();
    let (unit, hook, stack_id) = match stack {
        Some((found, token, members)) => {
            // Read from the endpoint the wait polls, so the before and after marks compare.
            let baseline = api.stack(found.id).await.ok();
            facts = StackFacts {
                force_update: found.force_update,
                force_pull: found.force_pull,
                failure_before: baseline
                    .as_ref()
                    .map_or(found.failure.clone(), |b| b.failure.clone()),
                history_before: baseline.map(|b| b.last_deploy),
            };
            (
                Unit::Stack {
                    name: found.name,
                    members,
                },
                Webhook::Stack(token),
                Some(found.id),
            )
        }
        None => match api.container_webhook(&old_id).await? {
            Some(token) => {
                if let Some((stack, reason)) = &blocker {
                    info!(container = %name, %stack, cause = %reason.stack_cause(), "portainer: the stack webhook is not usable; using the container webhook");
                }
                let unit = Unit::Container { name: name.clone() };
                if let Some(reason) = container_veto(&before, trigger, &name, &old_id) {
                    return Ok(RedeployOutcome::Skipped {
                        unit: Some(unit),
                        reason,
                    });
                }
                (unit, Webhook::Container(token), None)
            }
            None => {
                return Ok(RedeployOutcome::Skipped {
                    unit: None,
                    reason: blocker
                        .map(|(_, reason)| reason)
                        .unwrap_or(SkipReason::NoWebhook { project }),
                });
            }
        },
    };

    info!(container = %name, webhook = hook.kind(), %unit, "portainer: firing the redeploy webhook");
    fire(api, &hook, &name, timing, clock).await?;
    let fired_at = clock.now();

    let members: Vec<Member> = unit
        .members()
        .into_iter()
        .map(|m| Member {
            old_id: id_in(&before, &m).unwrap_or_default(),
            name: m,
        })
        .collect();
    let watch = Watch {
        stack_id,
        name: &name,
        old_id: &old_id,
        members: &members,
        fired_at,
        facts: &facts,
    };
    let (after, not_replaced) = match observe(docker, api, timing, clock, &watch).await {
        Observed::Replaced(list) => (list, None),
        Observed::NotReplaced { cause, list } => (list, Some(cause)),
        Observed::Crashed => {
            warn!(container = %name, "portainer: the replacement exited at once; not rolled back");
            return Ok(RedeployOutcome::Unhealthy {
                unit,
                container: name,
                health: HealthOutcome::Crashed,
            });
        }
        Observed::NotLanded(cause) => return Ok(RedeployOutcome::NotLanded { unit, cause }),
    };

    let gates = health_gates(docker, &members, &after, health, clock).await;
    let probe = Starting(docker);
    let verdicts = join_all(
        gates
            .iter()
            .map(|g| wait_for_health(&probe, &g.probe, health, clock)),
    )
    .await;
    for (gate, verdict) in gates.iter().zip(&verdicts) {
        if *verdict != HealthOutcome::Healthy {
            warn!(container = %gate.name, health = health_text(*verdict), "portainer: replacement failed its health gate; not rolled back");
            return Ok(RedeployOutcome::Unhealthy {
                unit,
                container: gate.name.clone(),
                health: *verdict,
            });
        }
    }
    if let Some(cause) = not_replaced {
        return Ok(RedeployOutcome::NotLanded { unit, cause });
    }
    let new_image = after
        .iter()
        .find(|c| container_name(c) == name)
        .and_then(|c| c.image_id.clone());
    if req.expect_new_image && old_image.is_some() && new_image == old_image {
        return Ok(RedeployOutcome::NotLanded {
            unit,
            cause: NotLanded::SameImage {
                force_pull: facts.force_pull,
            },
        });
    }
    let replaced = gates
        .into_iter()
        .filter_map(|g| {
            g.new_id.map(|new_id| Replaced {
                name: g.name,
                new_id,
            })
        })
        .collect();
    Ok(RedeployOutcome::Updated { unit, replaced })
}

/// The running container a [`Target`] refers to; an id only ever matches exactly.
pub(crate) fn find_target<'a>(
    running: &'a [ContainerSummary],
    target: Target<'_>,
) -> Option<&'a ContainerSummary> {
    let target = match target {
        Target::Id(id) => {
            return running
                .iter()
                .find(|c| !id.is_empty() && c.id.as_deref() == Some(id));
        }
        Target::Lookup(target) => target,
    };
    if let Some(c) = running.iter().find(|c| container_name(c) == target) {
        return Some(c);
    }
    let mut by_id = running
        .iter()
        .filter(|c| !target.is_empty() && c.id.as_deref().is_some_and(|id| id.starts_with(target)));
    match (by_id.next(), by_id.next()) {
        (Some(c), None) => Some(c),
        _ => None,
    }
}

/// One label of a listing row.
fn label<'a>(c: &'a ContainerSummary, key: &str) -> Option<&'a str> {
    c.labels.as_ref()?.get(key).map(String::as_str)
}

/// The id `name` runs under in `list`, if it is listed.
fn id_in(list: &[ContainerSummary], name: &str) -> Option<String> {
    list.iter()
        .find(|c| container_name(c) == name)
        .map(|c| c.id.clone().unwrap_or_default())
}

/// Why the stack webhook must not fire, if any member makes it unsafe.
fn stack_blocker(
    before: &[ContainerSummary],
    members: &[&ContainerSummary],
    everyone: &[&ContainerSummary],
    own_id_prefix: Option<&str>,
) -> Option<SkipReason> {
    let has = |c: &ContainerSummary,
               check: fn(&std::collections::HashMap<String, String>) -> bool| {
        c.labels.as_ref().is_some_and(check)
    };
    // Stopped members count too: the stack's compose up may start them.
    for c in everyone {
        let name = container_name(c);
        if crate::selfid::is_own_container(own_id_prefix, c.id.as_deref()) {
            return Some(SkipReason::OwnStack { container: name });
        }
        if has(c, labels::explicitly_opts_out) {
            return Some(SkipReason::OptedOutMember { container: name });
        }
        if has(c, labels::has_pre_update_hook) {
            return Some(SkipReason::PreUpdateHook { container: name });
        }
    }
    let names: Vec<String> = members.iter().map(|c| container_name(c)).collect();
    for (c, name) in members.iter().zip(&names) {
        let outside: Vec<String> =
            namespace_dependents(before, name, c.id.as_deref().unwrap_or_default())
                .into_iter()
                .filter(|d| !names.contains(d))
                .collect();
        if !outside.is_empty() {
            return Some(SkipReason::NetworkDependents {
                owner: name.clone(),
                dependents: outside,
            });
        }
    }
    None
}

/// Why a container webhook for the trigger must not fire, if anything.
fn container_veto(
    before: &[ContainerSummary],
    trigger: &ContainerSummary,
    name: &str,
    id: &str,
) -> Option<SkipReason> {
    if trigger
        .labels
        .as_ref()
        .is_some_and(labels::has_pre_update_hook)
    {
        return Some(SkipReason::PreUpdateHook {
            container: name.to_owned(),
        });
    }
    let dependents = namespace_dependents(before, name, id);
    (!dependents.is_empty()).then(|| SkipReason::NetworkDependents {
        owner: name.to_owned(),
        dependents,
    })
}

/// Every running container in `name`'s network namespace, opted out or not.
fn namespace_dependents(running: &[ContainerSummary], name: &str, id: &str) -> Vec<String> {
    running
        .iter()
        .filter(|c| {
            c.host_config
                .as_ref()
                .and_then(|hc| hc.network_mode.as_deref())
                .is_some_and(|mode| network_mode_references(mode, name, id))
        })
        .map(container_name)
        .filter(|dependent| dependent != name)
        .collect()
}

/// POST the webhook, retrying a 409, until Portainer took it or might have.
async fn fire(
    api: &dyn PortainerApi,
    hook: &Webhook,
    name: &str,
    timing: &RedeployTiming,
    clock: &impl Clock,
) -> Result<(), PortainerError> {
    let attempts = timing.busy_attempts.max(1);
    for attempt in 1..=attempts {
        match api.trigger(hook).await? {
            TriggerResult::Accepted => return Ok(()),
            TriggerResult::TimedOut => {
                warn!(
                    container = %name,
                    webhook = hook.kind(),
                    "portainer: no answer to the webhook in time; watching for the replacement"
                );
                return Ok(());
            }
            TriggerResult::ServerError(status) => {
                warn!(container = %name, webhook = hook.kind(), %status, "portainer: the webhook answered with a server error; watching for the replacement");
                return Ok(());
            }
            TriggerResult::Busy if attempt < attempts => {
                debug!(
                    container = %name,
                    webhook = hook.kind(),
                    attempt,
                    "portainer: busy (HTTP 409); retrying"
                );
                clock.sleep(timing.busy_delay).await;
            }
            TriggerResult::Busy => {}
        }
    }
    Err(PortainerError::Busy {
        op: hook.kind(),
        attempts,
    })
}

/// A unit member and the id it ran under before the webhook fired.
struct Member {
    name: String,
    old_id: String,
}

/// What the wait after firing watches.
struct Watch<'a> {
    stack_id: Option<u64>,
    name: &'a str,
    old_id: &'a str,
    members: &'a [Member],
    fired_at: Instant,
    facts: &'a StackFacts,
}

/// What the stack listing said before the webhook fired.
#[derive(Default)]
struct StackFacts {
    force_update: Option<bool>,
    force_pull: Option<bool>,
    failure_before: Option<StackFailure>,
    /// The deploy history as `GET /api/stacks/<id>` showed it before firing; `None` if unread.
    history_before: Option<Option<DeployMark>>,
}

/// How the wait after firing ended.
enum Observed {
    /// The trigger runs under a new id; the listing to gate from.
    Replaced(Vec<ContainerSummary>),
    /// The trigger came back under a new id and exited at once.
    Crashed,
    /// A stack deploy left the trigger alone; siblings in the last listing may have changed.
    NotReplaced {
        cause: NotLanded,
        list: Vec<ContainerSummary>,
    },
    NotLanded(NotLanded),
}

/// Poll until the trigger is replaced and, for a stack, its siblings settled.
async fn observe<D>(
    docker: &D,
    api: &dyn PortainerApi,
    timing: &RedeployTiming,
    clock: &impl Clock,
    w: &Watch<'_>,
) -> Observed
where
    D: DockerCheck + Sync,
{
    let mut last_busy = w.fired_at;
    let mut saw_deploying = false;
    let mut status_seen = false;
    let mut replaced: Option<(Instant, Vec<ContainerSummary>)> = None;
    let mut last_list = Vec::new();
    let not_replaced = |deployed| NotLanded::NotReplaced {
        deployed,
        force_update: w.facts.force_update,
    };
    loop {
        let mut deploying = false;
        // Only a successful idle answer may end the wait early; a failed read is not idle.
        let mut confirmed_idle = false;
        if let Some(id) = w.stack_id {
            match api.stack(id).await {
                Ok(s) => {
                    status_seen = true;
                    deploying = s.deploying;
                    confirmed_idle = !s.deploying;
                    // A deploy too short to be caught deploying still leaves a history entry.
                    if let Some(before) = &w.facts.history_before
                        && s.last_deploy.as_ref().is_some_and(|m| m.active)
                        && s.last_deploy != *before
                    {
                        saw_deploying = true;
                    }
                    if let Some(failure) = s.failure
                        && (saw_deploying || w.facts.failure_before.as_ref() != Some(&failure))
                    {
                        return Observed::NotLanded(NotLanded::DeployFailed {
                            message: failure.message,
                        });
                    }
                }
                Err(e) => {
                    debug!(error = %e, "portainer: stack status unavailable; judging by the containers")
                }
            }
        }
        let now = clock.now();
        if deploying {
            saw_deploying = true;
            last_busy = now;
        } else if let Ok(list) = docker.list_running().await {
            let deploy_done = saw_deploying && confirmed_idle;
            match id_in(&list, w.name) {
                Some(id) if id != w.old_id => {
                    let since = replaced.as_ref().map_or(now, |(at, _)| *at);
                    if w.stack_id.is_none()
                        || deploy_done
                        || now.duration_since(since) >= timing.settle
                        || settled(docker, &list, w.members).await
                    {
                        return Observed::Replaced(list);
                    }
                    replaced = Some((since, list));
                }
                // The deploy ran to completion and left the container alone.
                Some(_) if deploy_done && replaced.is_none() => {
                    return Observed::NotReplaced {
                        cause: not_replaced(true),
                        list,
                    };
                }
                Some(_) => last_list = list,
                None if exited_replacement(docker, w.name, w.old_id).await => {
                    return Observed::Crashed;
                }
                None => {}
            }
        }
        let unreachable = w.stack_id.is_some() && !status_seen;
        if replaced.is_none()
            && w.stack_id.is_some()
            && now.duration_since(last_busy) >= timing.settle
        {
            if unreachable {
                return Observed::NotLanded(NotLanded::Unreachable);
            }
            return Observed::NotReplaced {
                cause: not_replaced(saw_deploying),
                list: last_list,
            };
        }
        if now.duration_since(w.fired_at) >= timing.deploy_timeout {
            return match replaced {
                Some((_, list)) => Observed::Replaced(list),
                None if unreachable => Observed::NotLanded(NotLanded::Unreachable),
                None => Observed::NotLanded(NotLanded::TimedOut),
            };
        }
        clock.sleep(timing.poll_interval).await;
    }
}

/// Has every member a new id, or come back under one and exited?
async fn settled<D: DockerCheck + Sync>(
    docker: &D,
    list: &[ContainerSummary],
    members: &[Member],
) -> bool {
    for m in members {
        let done = match id_in(list, &m.name) {
            Some(id) => id != m.old_id,
            None => exited_replacement(docker, &m.name, &m.old_id).await,
        };
        if !done {
            return false;
        }
    }
    true
}

/// Did `name` come back under a new id and stop already?
async fn exited_replacement<D: DockerCheck + Sync>(docker: &D, name: &str, old_id: &str) -> bool {
    matches!(
        docker.container_status(name).await,
        Ok(Some(s)) if s.id != old_id
            && !s.created
            && matches!(s.state, ContainerRuntimeState::Exited { .. })
    )
}

/// One container to health-gate after the redeploy.
struct Gate {
    name: String,
    /// What to inspect: an id, or the name when the daemon cannot say which.
    probe: String,
    new_id: Option<String>,
}

/// Members that came back with a new id, plus any gone from the running list.
async fn health_gates<D: DockerCheck + Sync>(
    docker: &D,
    members: &[Member],
    after: &[ContainerSummary],
    health: &HealthConfig,
    clock: &impl Clock,
) -> Vec<Gate> {
    let mut gates = Vec::new();
    for m in members {
        let gate = |probe: String, new_id: Option<String>| Gate {
            name: m.name.clone(),
            probe,
            new_id,
        };
        match id_in(after, &m.name) {
            // The listing may be a poll old; ask once more before calling it untouched.
            Some(id) if id == m.old_id => match docker.container_status(&m.name).await {
                Ok(Some(s)) if s.id != m.old_id => gates.push(gate(s.id.clone(), Some(s.id))),
                Ok(Some(_)) => {}
                // Unverified is not healthy: gate by name, bounded by the health timeout.
                Ok(None) | Err(_) => gates.push(gate(m.name.clone(), None)),
            },
            Some(id) => gates.push(gate(id.clone(), Some(id))),
            None => match status_after_404(docker, &m.name, health, clock).await {
                Ok(Some(s)) => gates.push(gate(s.id.clone(), (s.id != m.old_id).then_some(s.id))),
                Ok(None) => gates.push(gate(m.name.clone(), None)),
                Err(e) if e.is_not_found() => {
                    debug!(container = %m.name, "portainer: gone after the redeploy; not gated")
                }
                Err(_) => gates.push(gate(m.name.clone(), None)),
            },
        }
    }
    gates
}

/// Inspect `name`, retrying a 404 within the grace period: compose may be mid-replacement.
async fn status_after_404<D: DockerCheck + Sync>(
    docker: &D,
    name: &str,
    health: &HealthConfig,
    clock: &impl Clock,
) -> Result<Option<crate::docker::check::ContainerStatus>, DockerError> {
    let start = clock.now();
    loop {
        match docker.container_status(name).await {
            Err(e)
                if e.is_not_found() && clock.now().duration_since(start) < health.grace_period =>
            {
                clock.sleep(health.poll_interval).await;
            }
            other => return other,
        }
    }
}

/// The health probe of the Portainer path: created but not started reads as starting.
struct Starting<'a, D>(&'a D);

#[async_trait]
impl<D> HealthProbe for Starting<'_, D>
where
    D: DockerCheck + HealthProbe + Sync,
{
    /// The daemon's state, with "created" mapped to starting.
    async fn probe_state(&self, id: &str) -> Result<ContainerRuntimeState, DockerError> {
        match self.0.container_status(id).await? {
            Some(s) if s.created => Ok(ContainerRuntimeState::HealthStarting),
            Some(s) => Ok(s.state),
            None => self.0.probe_state(id).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::health::{ContainerRuntimeState, TokioClock};
    use crate::portainer::{Stack, StackFailure, WebhookToken};
    use async_trait::async_trait;
    use bollard::models::ContainerSummaryHostConfig;
    use std::collections::{HashMap, VecDeque};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    const STACK_TOKEN: &str = "05de31a2-79fa-4644-9c12-faa67e5c49f0";
    const CONTAINER_TOKEN: &str = "6d5c8f0e-1111-4222-8333-944455556666";

    /// A running container row with labels.
    fn row(name: &str, id: &str, image_id: &str, labels: &[(&str, &str)]) -> ContainerSummary {
        ContainerSummary {
            names: Some(vec![format!("/{name}")]),
            id: Some(id.to_owned()),
            image_id: Some(image_id.to_owned()),
            labels: Some(
                labels
                    .iter()
                    .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                    .collect(),
            ),
            ..Default::default()
        }
    }

    /// A compose service row in project `shop`.
    fn service(name: &str, id: &str, image_id: &str) -> ContainerSummary {
        row(
            name,
            id,
            image_id,
            &[
                ("com.docker.compose.project", "shop"),
                ("com.docker.compose.service", name),
            ],
        )
    }

    /// One scripted inspect answer.
    #[derive(Clone, Copy)]
    enum Probe {
        /// Created, not started yet.
        Created,
        State(ContainerRuntimeState),
    }

    /// Shared daemon state the two fakes act on.
    #[derive(Default)]
    struct World {
        running: Mutex<Vec<ContainerSummary>>,
        /// Swaps applied once the webhook fired, each after its own number of listings.
        pending: Mutex<Vec<(usize, Swap)>>,
        /// Name to id of replacements that exited at once.
        exited: Mutex<HashMap<String, String>>,
        /// Inspect answers by id or name; the last one repeats.
        health: Mutex<HashMap<String, VecDeque<Probe>>>,
        /// Project containers that are not running.
        stopped: Mutex<Vec<ContainerSummary>>,
        /// Names whose inspect fails with something other than a 404.
        broken: Mutex<Vec<String>>,
        /// Rows that answer 404 for this many inspects, then run again.
        returning: Mutex<HashMap<String, (usize, ContainerSummary)>>,
        /// Names whose status the fake cannot determine (`Ok(None)`).
        undetermined: Mutex<Vec<String>>,
    }

    /// One container replaced by the redeploy, or removed when `new_id` is `None`.
    #[derive(Clone)]
    struct Swap {
        name: String,
        new_id: Option<String>,
        image_id: String,
        /// The replacement exits at once, so it leaves the running list.
        exits: bool,
        /// Listings before it lands; `None` takes the delay given to `on_fire`.
        delay: Option<usize>,
    }

    /// Replace `name` with a new id running `image_id`.
    fn swap(name: &str, new_id: &str, image_id: &str) -> Swap {
        Swap {
            name: name.to_owned(),
            new_id: Some(new_id.to_owned()),
            image_id: image_id.to_owned(),
            exits: false,
            delay: None,
        }
    }

    impl Swap {
        /// The replacement exits as soon as it starts.
        fn exits(mut self) -> Self {
            self.exits = true;
            self
        }
        /// Land this swap `listings` listings after the webhook.
        fn after(mut self, listings: usize) -> Self {
            self.delay = Some(listings);
            self
        }
    }

    impl World {
        /// A world with these containers running.
        fn with(running: Vec<ContainerSummary>) -> Arc<Self> {
            Arc::new(Self {
                running: Mutex::new(running),
                ..Default::default()
            })
        }

        /// Report `state` for inspects of `key` (an id or a name).
        fn health(&self, key: &str, state: ContainerRuntimeState) {
            self.script(key, &[Probe::State(state)]);
        }

        /// Report these states for successive inspects of `key`.
        fn script(&self, key: &str, probes: &[Probe]) {
            self.health
                .lock()
                .unwrap()
                .insert(key.to_owned(), probes.iter().copied().collect());
        }

        /// The next scripted answer for `id` or `name`, healthy by default.
        fn next_probe(&self, id: &str, name: &str) -> Probe {
            let mut health = self.health.lock().unwrap();
            let key = if health.contains_key(id) { id } else { name };
            match health.get_mut(key) {
                Some(script) if script.len() > 1 => script.pop_front().unwrap(),
                Some(script) => script[0],
                None => Probe::State(ContainerRuntimeState::HealthHealthy),
            }
        }

        /// Apply the swaps whose delay ran out.
        fn tick(&self) {
            let mut due = Vec::new();
            self.pending.lock().unwrap().retain_mut(|(left, s)| {
                if *left == 0 {
                    due.push(s.clone());
                    false
                } else {
                    *left -= 1;
                    true
                }
            });
            let mut running = self.running.lock().unwrap();
            for s in due {
                let old = running.iter().position(|c| container_name(c) == s.name);
                let Some(mut c) = old.map(|i| running.remove(i)) else {
                    continue;
                };
                match s.new_id {
                    Some(id) if s.exits => {
                        self.exited.lock().unwrap().insert(s.name, id);
                    }
                    Some(id) => {
                        c.id = Some(id);
                        c.image_id = Some(s.image_id);
                        running.push(c);
                    }
                    None => {}
                }
            }
        }
    }

    /// Read-only daemon fake over a [`World`].
    struct FakeDocker(Arc<World>);

    #[async_trait]
    impl DockerCheck for FakeDocker {
        /// The current running list, after applying due swaps.
        async fn list_running(&self) -> Result<Vec<ContainerSummary>, DockerError> {
            self.0.tick();
            Ok(self.0.running.lock().unwrap().clone())
        }
        /// Never needed by the redeploy path.
        async fn inspect_image(
            &self,
            _image: &str,
        ) -> Result<crate::docker::check::LocalImage, DockerError> {
            unreachable!("redeploy never inspects an image")
        }
        /// Never needed by the redeploy path.
        async fn container_image(
            &self,
            _id: &str,
        ) -> Result<crate::docker::check::ContainerImage, DockerError> {
            unreachable!("redeploy never inspects a container image")
        }
        /// The running and stopped containers labelled into `project`.
        async fn project_containers(
            &self,
            project: &str,
        ) -> Result<Option<Vec<ContainerSummary>>, DockerError> {
            let running = self.0.running.lock().unwrap().clone();
            let stopped = self.0.stopped.lock().unwrap().clone();
            Ok(Some(
                running
                    .into_iter()
                    .chain(stopped)
                    .filter(|c| label(c, compose::LABEL_PROJECT) == Some(project))
                    .collect(),
            ))
        }
        /// A running container's scripted state, an exited replacement, or not found.
        async fn container_status(
            &self,
            key: &str,
        ) -> Result<Option<crate::docker::check::ContainerStatus>, DockerError> {
            if self.0.broken.lock().unwrap().iter().any(|b| b == key) {
                return Err(DockerError::Spec(crate::docker::spec::SpecError::Missing(
                    "daemon hiccup",
                )));
            }
            if self.0.undetermined.lock().unwrap().iter().any(|u| u == key) {
                return Ok(None);
            }
            let back = {
                let mut returning = self.0.returning.lock().unwrap();
                match returning.get_mut(key) {
                    Some((0, _)) => returning.remove(key).map(|(_, row)| row),
                    Some((left, _)) => {
                        *left -= 1;
                        None
                    }
                    None => None,
                }
            };
            if let Some(row) = back {
                self.0.running.lock().unwrap().push(row);
            }
            let running = self.0.running.lock().unwrap().clone();
            let found = running
                .iter()
                .find(|c| container_name(c) == key || c.id.as_deref() == Some(key))
                .map(|c| (container_name(c), c.id.clone().unwrap_or_default()));
            let exited = self
                .0
                .exited
                .lock()
                .unwrap()
                .iter()
                .find(|(name, id)| *name == key || *id == key)
                .map(|(name, id)| (name.clone(), id.clone()));
            let status = |id: String, probe| crate::docker::check::ContainerStatus {
                id,
                created: matches!(probe, Probe::Created),
                state: match probe {
                    Probe::Created => ContainerRuntimeState::Exited { exit_code: 0 },
                    Probe::State(state) => state,
                },
            };
            match (found, exited) {
                (Some((name, id)), _) => {
                    let probe = self.0.next_probe(&id, &name);
                    Ok(Some(status(id, probe)))
                }
                (None, Some((_, id))) => Ok(Some(status(
                    id,
                    Probe::State(ContainerRuntimeState::Exited { exit_code: 1 }),
                ))),
                (None, None) => Err(DockerError::Bollard(
                    bollard::errors::Error::DockerResponseServerError {
                        status_code: 404,
                        message: "no such container".into(),
                    },
                )),
            }
        }
    }

    #[async_trait]
    impl HealthProbe for FakeDocker {
        /// Only reached when `container_status` declines, i.e. for an undetermined name.
        async fn probe_state(&self, key: &str) -> Result<ContainerRuntimeState, DockerError> {
            assert!(
                self.0.undetermined.lock().unwrap().iter().any(|u| u == key),
                "the Portainer path probes through container_status"
            );
            Err(DockerError::Spec(crate::docker::spec::SpecError::Missing(
                "undetermined",
            )))
        }
    }

    /// Scripted Portainer that records every webhook it is sent.
    struct FakePortainer {
        world: Arc<World>,
        stacks: Vec<Stack>,
        hooks: HashMap<String, String>,
        results: Mutex<VecDeque<TriggerResult>>,
        swaps: Vec<Swap>,
        deploying_polls: AtomicUsize,
        failure_after: Mutex<Option<StackFailure>>,
        status_down: bool,
        /// Status reads fail once the deploying polls run out.
        status_down_after_deploying: bool,
        /// The deploy history the stack shows once the webhook fired.
        history_after: Option<DeployMark>,
        fired: Mutex<Vec<&'static str>>,
        stack_lists: AtomicUsize,
        fail_stacks: bool,
    }

    impl FakePortainer {
        /// A Portainer with nothing configured.
        fn new(world: &Arc<World>) -> Self {
            Self {
                world: world.clone(),
                stacks: Vec::new(),
                hooks: HashMap::new(),
                results: Mutex::new(VecDeque::new()),
                swaps: Vec::new(),
                deploying_polls: AtomicUsize::new(0),
                failure_after: Mutex::new(None),
                status_down: false,
                status_down_after_deploying: false,
                history_after: None,
                fired: Mutex::new(Vec::new()),
                stack_lists: AtomicUsize::new(0),
                fail_stacks: false,
            }
        }
        /// Add a stack, with a webhook when `webhook` is true.
        fn stack(mut self, id: u64, name: &str, webhook: bool) -> Self {
            self.stacks.push(Stack {
                id,
                name: name.to_owned(),
                endpoint_id: 1,
                webhook: webhook.then(|| WebhookToken::parse(STACK_TOKEN).unwrap()),
                ..Default::default()
            });
            self
        }
        /// Make the last stack a git stack with these GitOps switches.
        fn git(mut self, force_update: bool, force_pull: bool) -> Self {
            let stack = self.stacks.last_mut().unwrap();
            stack.force_update = Some(force_update);
            stack.force_pull = Some(force_pull);
            self
        }
        /// The last stack's deploy history before firing, and what it shows afterwards.
        fn history(mut self, before: DeployMark, after: DeployMark) -> Self {
            self.stacks.last_mut().unwrap().last_deploy = Some(before);
            self.history_after = Some(after);
            self
        }
        /// The last stack already shows this failed deploy before the webhook fires.
        fn failed_before(mut self, failure: StackFailure) -> Self {
            self.stacks.last_mut().unwrap().failure = Some(failure);
            self
        }
        /// Once the deploying polls run out, the stack reports this failure.
        fn then_fails(self, message: &str) -> Self {
            *self.failure_after.lock().unwrap() = Some(StackFailure {
                time: 99,
                message: message.to_owned(),
            });
            self
        }
        /// Enable a container webhook for this container id.
        fn container_hook(mut self, id: &str) -> Self {
            self.hooks.insert(id.to_owned(), CONTAINER_TOKEN.to_owned());
            self
        }
        /// What firing does to the daemon, `delay` listings later unless a swap says otherwise.
        fn on_fire(mut self, swaps: Vec<Swap>, delay: usize) -> Self {
            self.swaps = swaps
                .into_iter()
                .map(|s| Swap {
                    delay: Some(s.delay.unwrap_or(delay)),
                    ..s
                })
                .collect();
            self
        }
        /// Answers to successive webhook POSTs; then `Accepted`.
        fn answers(self, results: &[TriggerResult]) -> Self {
            self.results.lock().unwrap().extend(results.iter().copied());
            self
        }
        /// Report the stack as deploying for this many status polls.
        fn deploying_for(self, polls: usize) -> Self {
            self.deploying_polls.store(polls, Ordering::SeqCst);
            self
        }
        /// Every webhook kind fired, in order.
        fn fired(&self) -> Vec<&'static str> {
            self.fired.lock().unwrap().clone()
        }
    }

    /// A stand-in for an unreachable Portainer.
    fn unreachable_error() -> PortainerError {
        PortainerError::Status {
            op: "list stacks",
            status: reqwest::StatusCode::BAD_GATEWAY,
        }
    }

    #[async_trait]
    impl PortainerApi for FakePortainer {
        /// The scripted stacks.
        async fn stacks(&self) -> Result<Vec<Stack>, PortainerError> {
            self.stack_lists.fetch_add(1, Ordering::SeqCst);
            if self.fail_stacks {
                return Err(unreachable_error());
            }
            Ok(self.stacks.clone())
        }
        /// The listed stack until the webhook fires; then deploying while polls remain, then failed if scripted.
        async fn stack(&self, id: u64) -> Result<Stack, PortainerError> {
            if self.status_down {
                return Err(unreachable_error());
            }
            let mut stack = self
                .stacks
                .iter()
                .find(|s| s.id == id)
                .cloned()
                .ok_or_else(unreachable_error)?;
            if self.fired.lock().unwrap().is_empty() {
                return Ok(stack);
            }
            if let Some(mark) = &self.history_after {
                stack.last_deploy = Some(mark.clone());
            }
            let deploying = self
                .deploying_polls
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                .is_ok();
            stack.deploying = deploying;
            if !deploying && self.status_down_after_deploying {
                return Err(unreachable_error());
            }
            if !deploying && let Some(failure) = self.failure_after.lock().unwrap().clone() {
                stack.failure = Some(failure);
            }
            Ok(stack)
        }
        /// The container webhook enabled for this id, if any.
        async fn container_webhook(
            &self,
            container_id: &str,
        ) -> Result<Option<WebhookToken>, PortainerError> {
            Ok(self
                .hooks
                .get(container_id)
                .and_then(|t| WebhookToken::parse(t)))
        }
        /// Record the POST and schedule its effect unless it was refused; a timeout takes its full time.
        async fn trigger(&self, hook: &Webhook) -> Result<TriggerResult, PortainerError> {
            self.fired.lock().unwrap().push(hook.kind());
            let result = self
                .results
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(TriggerResult::Accepted);
            if result != TriggerResult::Busy {
                self.world
                    .pending
                    .lock()
                    .unwrap()
                    .extend(self.swaps.iter().map(|s| (s.delay.unwrap_or(0), s.clone())));
            }
            if result == TriggerResult::TimedOut {
                tokio::time::sleep(crate::portainer::client::TRIGGER_TIMEOUT).await;
            }
            Ok(result)
        }
    }

    /// Timing with a short deploy timeout, so a timeout test stays quick.
    fn timing() -> RedeployTiming {
        RedeployTiming::new(Duration::from_secs(300))
    }

    /// A scheduler-style request for `target`.
    fn scheduled(target: &str) -> RedeployRequest<'_> {
        RedeployRequest {
            target: Target::Lookup(target),
            compose_aware: true,
            expect_new_image: true,
            own_id_prefix: None,
        }
    }

    /// Run one redeploy against the fakes.
    async fn run(
        world: &Arc<World>,
        api: &FakePortainer,
        req: RedeployRequest<'_>,
    ) -> Result<RedeployOutcome, RedeployError> {
        redeploy(
            &FakeDocker(world.clone()),
            api,
            &timing(),
            &HealthConfig::default(),
            &TokioClock,
            req,
        )
        .await
    }

    /// The common stack: `shop-web-1` and `shop-api-1` running in project `shop`.
    fn shop() -> Arc<World> {
        World::with(vec![
            service("shop-web-1", "id-web", "img-old"),
            service("shop-api-1", "id-api", "img-api"),
        ])
    }

    /// The stack webhook fires once and both replaced members are reported.
    #[tokio::test(start_paused = true)]
    async fn stack_member_fires_the_stack_webhook_once_and_reports_updated() {
        let world = shop();
        let api = FakePortainer::new(&world).stack(7, "shop", true).on_fire(
            vec![
                swap("shop-web-1", "id-web-2", "img-new"),
                swap("shop-api-1", "id-api-2", "img-api-2"),
            ],
            0,
        );
        let out = run(&world, &api, scheduled("shop-web-1")).await.unwrap();
        assert_eq!(api.fired(), ["stack webhook"]);
        let RedeployOutcome::Updated { unit, replaced } = out else {
            panic!("expected Updated, got {out:?}");
        };
        assert!(matches!(unit, Unit::Stack { ref name, .. } if name == "shop"));
        assert_eq!(replaced.len(), 2, "{replaced:?}");
    }

    /// Status 3 holds the wait open past the settle window.
    #[tokio::test(start_paused = true)]
    async fn stack_waits_while_status_is_deploying() {
        let world = shop();
        let api = FakePortainer::new(&world)
            .stack(7, "shop", true)
            .deploying_for(40)
            .on_fire(vec![swap("shop-web-1", "id-web-2", "img-new")], 0);
        let started = tokio::time::Instant::now();
        let out = run(&world, &api, scheduled("shop-web-1")).await.unwrap();
        assert!(matches!(out, RedeployOutcome::Updated { .. }), "{out:?}");
        assert!(
            started.elapsed() > timing().settle,
            "settle must not cut a deploy short"
        );
    }

    /// A BE build that never reports status 3 is judged by the container ids.
    #[tokio::test(start_paused = true)]
    async fn stack_without_status_three_is_detected_by_container_replacement() {
        let world = shop();
        let api = FakePortainer::new(&world)
            .stack(7, "shop", true)
            .on_fire(vec![swap("shop-web-1", "id-web-2", "img-new")], 5);
        let out = run(&world, &api, scheduled("shop-web-1")).await.unwrap();
        let RedeployOutcome::Updated { replaced, .. } = out else {
            panic!("expected Updated, got {out:?}");
        };
        assert_eq!(
            replaced,
            [Replaced {
                name: "shop-web-1".into(),
                new_id: "id-web-2".into()
            }],
            "an untouched sibling is neither gated nor reported"
        );
    }

    /// An accepted webhook that changes nothing ends after the settle window.
    #[tokio::test(start_paused = true)]
    async fn stack_not_replaced_after_settle_is_not_landed() {
        let world = shop();
        let api = FakePortainer::new(&world).stack(7, "shop", true);
        let started = tokio::time::Instant::now();
        let out = run(&world, &api, scheduled("shop-web-1")).await.unwrap();
        assert!(
            matches!(
                out,
                RedeployOutcome::NotLanded {
                    cause: NotLanded::NotReplaced { .. },
                    ..
                }
            ),
            "{out:?}"
        );
        assert!(started.elapsed() < timing().deploy_timeout);
    }

    /// A stack that came back on the old image is a failed update for the scheduler.
    #[tokio::test(start_paused = true)]
    async fn stack_replaced_on_same_image_is_not_landed_when_a_new_image_is_expected() {
        let world = shop();
        let api = FakePortainer::new(&world)
            .stack(7, "shop", true)
            .on_fire(vec![swap("shop-web-1", "id-web-2", "img-old")], 0);
        let out = run(&world, &api, scheduled("shop-web-1")).await.unwrap();
        assert!(
            matches!(
                out,
                RedeployOutcome::NotLanded {
                    cause: NotLanded::SameImage { .. },
                    ..
                }
            ),
            "{out:?}"
        );
    }

    /// `freshdock recreate` asks for a redeploy, not for a new image.
    #[tokio::test(start_paused = true)]
    async fn same_image_is_accepted_for_a_manual_recreate() {
        let world = shop();
        let api = FakePortainer::new(&world)
            .stack(7, "shop", true)
            .on_fire(vec![swap("shop-web-1", "id-web-2", "img-old")], 0);
        let req = RedeployRequest {
            expect_new_image: false,
            ..scheduled("shop-web-1")
        };
        let out = run(&world, &api, req).await.unwrap();
        assert!(matches!(out, RedeployOutcome::Updated { .. }), "{out:?}");
    }

    /// A compose project Portainer does not manage can still use a container webhook.
    #[tokio::test(start_paused = true)]
    async fn compose_container_without_a_portainer_stack_falls_back_to_its_container_webhook() {
        let world = shop();
        let api = FakePortainer::new(&world)
            .container_hook("id-web")
            .on_fire(vec![swap("shop-web-1", "id-web-2", "img-new")], 0);
        let out = run(&world, &api, scheduled("shop-web-1")).await.unwrap();
        assert_eq!(api.fired(), ["container webhook"]);
        assert!(
            matches!(
                out,
                RedeployOutcome::Updated {
                    unit: Unit::Container { .. },
                    ..
                }
            ),
            "{out:?}"
        );
    }

    /// No stack webhook and no container webhook skips with the project named.
    #[tokio::test(start_paused = true)]
    async fn stack_without_webhook_and_no_container_webhook_is_skipped() {
        let world = shop();
        let api = FakePortainer::new(&world).stack(7, "shop", false);
        let out = run(&world, &api, scheduled("shop-web-1")).await.unwrap();
        assert_eq!(
            out,
            RedeployOutcome::Skipped {
                unit: None,
                reason: SkipReason::NoWebhook {
                    project: Some("shop".into())
                }
            }
        );
        assert!(api.fired().is_empty());
    }

    /// Two same-named stacks are never guessed between.
    #[tokio::test(start_paused = true)]
    async fn two_stacks_with_the_same_name_are_ambiguous_and_skipped() {
        let world = shop();
        let api = FakePortainer::new(&world)
            .stack(7, "shop", true)
            .stack(8, "Shop", true);
        let out = run(&world, &api, scheduled("shop-web-1")).await.unwrap();
        assert!(
            matches!(
                out,
                RedeployOutcome::Skipped {
                    reason: SkipReason::AmbiguousStack { .. },
                    ..
                }
            ),
            "{out:?}"
        );
        assert!(api.fired().is_empty());
    }

    /// `compose_aware = false` means "this container alone": no stack lookup.
    #[tokio::test(start_paused = true)]
    async fn compose_aware_false_uses_only_the_container_webhook() {
        let world = shop();
        let api = FakePortainer::new(&world)
            .stack(7, "shop", true)
            .container_hook("id-web")
            .on_fire(vec![swap("shop-web-1", "id-web-2", "img-new")], 0);
        let req = RedeployRequest {
            compose_aware: false,
            ..scheduled("shop-web-1")
        };
        run(&world, &api, req).await.unwrap();
        assert_eq!(api.stack_lists.load(Ordering::SeqCst), 0);
        assert_eq!(api.fired(), ["container webhook"]);
    }

    /// The webhook is looked up by the current id; a name or an id prefix finds the container.
    #[tokio::test(start_paused = true)]
    async fn standalone_container_is_looked_up_by_its_current_id() {
        for target in ["web", "abc123"] {
            let world = World::with(vec![row("web", "abc123def456", "img-old", &[])]);
            let api = FakePortainer::new(&world)
                .container_hook("abc123def456")
                .on_fire(vec![swap("web", "fff", "img-new")], 0);
            let out = run(&world, &api, scheduled(target)).await.unwrap();
            assert!(
                matches!(out, RedeployOutcome::Updated { .. }),
                "{target}: {out:?}"
            );
        }
    }

    /// A container redeploy is detected once the same name shows a new id.
    #[tokio::test(start_paused = true)]
    async fn standalone_waits_for_same_name_with_a_new_id() {
        let world = World::with(vec![row("web", "id-1", "img-old", &[])]);
        let api = FakePortainer::new(&world)
            .container_hook("id-1")
            .on_fire(vec![swap("web", "id-2", "img-new")], 30);
        let started = tokio::time::Instant::now();
        let out = run(&world, &api, scheduled("web")).await.unwrap();
        assert!(matches!(out, RedeployOutcome::Updated { .. }), "{out:?}");
        assert!(
            started.elapsed() > timing().settle,
            "a container has no settle exit"
        );
    }

    /// No replacement within the deploy timeout is reported, not retried.
    #[tokio::test(start_paused = true)]
    async fn standalone_times_out_when_no_replacement_appears() {
        let world = World::with(vec![row("web", "id-1", "img-old", &[])]);
        let api = FakePortainer::new(&world).container_hook("id-1");
        let started = tokio::time::Instant::now();
        let out = run(&world, &api, scheduled("web")).await.unwrap();
        assert!(
            matches!(
                out,
                RedeployOutcome::NotLanded {
                    cause: NotLanded::TimedOut,
                    ..
                }
            ),
            "{out:?}"
        );
        assert!(started.elapsed() >= timing().deploy_timeout);
        assert_eq!(api.fired().len(), 1);
    }

    /// A 409 is retried until Portainer accepts.
    #[tokio::test(start_paused = true)]
    async fn busy_409_is_retried_then_succeeds() {
        let world = shop();
        let api = FakePortainer::new(&world)
            .stack(7, "shop", true)
            .answers(&[TriggerResult::Busy, TriggerResult::Busy])
            .on_fire(vec![swap("shop-web-1", "id-web-2", "img-new")], 0);
        let out = run(&world, &api, scheduled("shop-web-1")).await.unwrap();
        assert_eq!(api.fired().len(), 3);
        assert!(matches!(out, RedeployOutcome::Updated { .. }), "{out:?}");
    }

    /// A 409 on every attempt is an error, after exactly `busy_attempts` POSTs.
    #[tokio::test(start_paused = true)]
    async fn busy_409_exhausted_is_an_error_and_nothing_else_is_fired() {
        let world = shop();
        let api = FakePortainer::new(&world)
            .stack(7, "shop", true)
            .answers(&[TriggerResult::Busy; 10]);
        let err = run(&world, &api, scheduled("shop-web-1"))
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                RedeployError::Portainer(PortainerError::Busy { attempts: 6, .. })
            ),
            "{err:?}"
        );
        assert_eq!(api.fired().len(), 6);
    }

    /// A POST that times out may still be deploying, so it is watched from when it returned, not resent.
    #[tokio::test(start_paused = true)]
    async fn trigger_timeout_proceeds_to_observation_without_a_second_post() {
        let world = shop();
        let api = FakePortainer::new(&world)
            .stack(7, "shop", true)
            .answers(&[TriggerResult::TimedOut])
            .on_fire(
                vec![
                    swap("shop-web-1", "id-web-2", "img-new"),
                    swap("shop-api-1", "id-api-2", "img-api-2"),
                ],
                2,
            );
        let (logs, _guard) = crate::testlog::capture();
        let out = run(&world, &api, scheduled("shop-web-1")).await.unwrap();
        assert_eq!(api.fired().len(), 1);
        assert!(matches!(out, RedeployOutcome::Updated { .. }), "{out:?}");
        assert!(
            logs.lines_with("no answer to the webhook in time")
                .contains("container=shop-web-1"),
            "{}",
            logs.text()
        );
    }

    /// A 5xx after the POST was sent may still have started a deploy, so it is watched.
    #[tokio::test(start_paused = true)]
    async fn a_server_error_on_the_post_is_observed_not_refired() {
        let world = World::with(vec![row("web", "id-1", "img-old", &[])]);
        let api = FakePortainer::new(&world)
            .container_hook("id-1")
            .answers(&[TriggerResult::ServerError(
                reqwest::StatusCode::INTERNAL_SERVER_ERROR,
            )])
            .on_fire(vec![swap("web", "id-2", "img-new")], 1);
        let (logs, _guard) = crate::testlog::capture();
        let out = run(&world, &api, scheduled("web")).await.unwrap();
        assert_eq!(api.fired().len(), 1);
        assert!(matches!(out, RedeployOutcome::Updated { .. }), "{out:?}");
        assert!(
            logs.lines_with("server error").contains("container=web"),
            "{}",
            logs.text()
        );
    }

    /// A crashing replacement is reported; nothing is rolled back.
    #[tokio::test(start_paused = true)]
    async fn unhealthy_replacement_is_reported_not_rolled_back() {
        let world = World::with(vec![row("web", "id-1", "img-old", &[])]);
        world.health("id-2", ContainerRuntimeState::Exited { exit_code: 1 });
        let api = FakePortainer::new(&world)
            .container_hook("id-1")
            .on_fire(vec![swap("web", "id-2", "img-new")], 0);
        let out = run(&world, &api, scheduled("web")).await.unwrap();
        assert_eq!(
            out,
            RedeployOutcome::Unhealthy {
                unit: Unit::Container { name: "web".into() },
                container: "web".into(),
                health: HealthOutcome::Crashed
            }
        );
        assert_eq!(api.fired().len(), 1);
    }

    /// Every member a stack redeploy replaced is health-gated, not only the trigger.
    #[tokio::test(start_paused = true)]
    async fn every_replaced_stack_member_is_health_gated() {
        let world = shop();
        world.health("id-api-2", ContainerRuntimeState::Exited { exit_code: 3 });
        let api = FakePortainer::new(&world).stack(7, "shop", true).on_fire(
            vec![
                swap("shop-web-1", "id-web-2", "img-new"),
                swap("shop-api-1", "id-api-2", "img-api-2"),
            ],
            0,
        );
        let out = run(&world, &api, scheduled("shop-web-1")).await.unwrap();
        assert!(
            matches!(out, RedeployOutcome::Unhealthy { ref container, .. } if container == "shop-api-1"),
            "{out:?}"
        );
    }

    /// A member that left the running list is probed by name, so a crash on start shows.
    #[tokio::test(start_paused = true)]
    async fn a_member_gone_after_the_redeploy_is_probed_by_name() {
        let world = shop();
        let api = FakePortainer::new(&world).stack(7, "shop", true).on_fire(
            vec![
                swap("shop-web-1", "id-web-2", "img-new"),
                swap("shop-api-1", "id-api-2", "img-api-2").exits(),
            ],
            0,
        );
        let out = run(&world, &api, scheduled("shop-web-1")).await.unwrap();
        assert!(
            matches!(out, RedeployOutcome::Unhealthy { ref container, .. } if container == "shop-api-1"),
            "{out:?}"
        );
    }

    /// A pre-update hook is a veto that cannot be consulted, so it blocks.
    #[tokio::test(start_paused = true)]
    async fn pre_update_hook_on_the_trigger_vetoes_the_redeploy() {
        let world = World::with(vec![row(
            "web",
            "id-1",
            "img-old",
            &[("freshdock.lifecycle.pre-update", "/backup.sh")],
        )]);
        let api = FakePortainer::new(&world).container_hook("id-1");
        let out = run(&world, &api, scheduled("web")).await.unwrap();
        assert!(
            matches!(
                out,
                RedeployOutcome::Skipped {
                    reason: SkipReason::PreUpdateHook { .. },
                    ..
                }
            ),
            "{out:?}"
        );
        assert!(api.fired().is_empty());
    }

    /// A sibling's hook blocks too, enabled or not: the stack webhook redeploys it.
    #[tokio::test(start_paused = true)]
    async fn pre_update_hook_on_a_stack_sibling_vetoes_the_redeploy() {
        let mut db = service("shop-db-1", "id-db", "img-db");
        db.labels.as_mut().unwrap().insert(
            "com.centurylinklabs.watchtower.lifecycle.pre-update".into(),
            "pg_dump".into(),
        );
        let world = World::with(vec![service("shop-web-1", "id-web", "img-old"), db]);
        let api = FakePortainer::new(&world).stack(7, "shop", true);
        let out = run(&world, &api, scheduled("shop-web-1")).await.unwrap();
        assert!(
            matches!(out, RedeployOutcome::Skipped { reason: SkipReason::PreUpdateHook { ref container }, .. } if container == "shop-db-1"),
            "{out:?}"
        );
        assert!(api.fired().is_empty());
    }

    /// A container redeploy would orphan a `network_mode: container:` sidecar.
    #[tokio::test(start_paused = true)]
    async fn standalone_with_network_dependents_is_skipped() {
        let mut sidecar = row(
            "vpn-client",
            "id-side",
            "img-side",
            &[("freshdock.enable", "false")],
        );
        sidecar.host_config = Some(ContainerSummaryHostConfig {
            network_mode: Some("container:vpn".into()),
            ..Default::default()
        });
        let world = World::with(vec![row("vpn", "id-vpn", "img-old", &[]), sidecar]);
        let api = FakePortainer::new(&world).container_hook("id-vpn");
        let out = run(&world, &api, scheduled("vpn")).await.unwrap();
        assert_eq!(
            out,
            RedeployOutcome::Skipped {
                unit: Some(Unit::Container { name: "vpn".into() }),
                reason: SkipReason::NetworkDependents {
                    owner: "vpn".into(),
                    dependents: vec!["vpn-client".into()]
                }
            }
        );
        assert!(api.fired().is_empty());
    }

    /// A Portainer error before the POST propagates and nothing is fired.
    #[tokio::test(start_paused = true)]
    async fn api_error_before_firing_propagates_and_fires_nothing() {
        let world = shop();
        let mut api = FakePortainer::new(&world).stack(7, "shop", true);
        api.fail_stacks = true;
        let err = run(&world, &api, scheduled("shop-web-1"))
            .await
            .unwrap_err();
        assert!(matches!(err, RedeployError::Portainer(_)), "{err:?}");
        assert!(api.fired().is_empty());
    }

    /// A target that is not running is skipped without asking Portainer.
    #[tokio::test(start_paused = true)]
    async fn a_target_that_is_not_running_is_skipped() {
        let world = shop();
        let api = FakePortainer::new(&world).stack(7, "shop", true);
        let out = run(&world, &api, scheduled("nope")).await.unwrap();
        assert_eq!(
            out,
            RedeployOutcome::Skipped {
                unit: None,
                reason: SkipReason::NotRunning
            }
        );
        assert_eq!(api.stack_lists.load(Ordering::SeqCst), 0);
    }

    /// The shop stack with one more member labelled `extra`.
    fn shop_with(name: &str, id: &str, extra: &[(&str, &str)]) -> Arc<World> {
        let mut member = service(name, id, "img-x");
        let labels = member.labels.as_mut().unwrap();
        for (k, v) in extra {
            labels.insert((*k).to_owned(), (*v).to_owned());
        }
        World::with(vec![service("shop-web-1", "id-web", "img-old"), member])
    }

    /// A stack webhook would redeploy an opted-out sibling, so the container webhook is used.
    #[tokio::test(start_paused = true)]
    async fn opted_out_stack_member_falls_back_to_the_container_webhook() {
        for opt_out in [
            ("freshdock.enable", "false"),
            ("com.centurylinklabs.watchtower.enable", "false"),
            ("freshdock.mode", "off"),
        ] {
            let world = shop_with("shop-db-1", "id-db", &[opt_out]);
            let api = FakePortainer::new(&world)
                .stack(7, "shop", true)
                .container_hook("id-web")
                .on_fire(vec![swap("shop-web-1", "id-web-2", "img-new")], 0);
            let (logs, _guard) = crate::testlog::capture();
            let out = run(&world, &api, scheduled("shop-web-1")).await.unwrap();
            assert_eq!(api.fired(), ["container webhook"], "{opt_out:?}");
            assert!(matches!(out, RedeployOutcome::Updated { .. }), "{out:?}");
            let text = logs.text();
            assert!(
                text.contains("the stack webhook is not usable; using the container webhook")
                    && text.contains("cause=shop-db-1 opts out of freshdock"),
                "{text}"
            );
            assert!(!text.contains("has no container webhook"), "{text}");
        }
    }

    /// With no container webhook to fall back to, an opted-out sibling skips the update.
    #[tokio::test(start_paused = true)]
    async fn opted_out_stack_member_without_a_container_webhook_is_skipped() {
        let world = shop_with("shop-db-1", "id-db", &[("freshdock.enable", "false")]);
        let api = FakePortainer::new(&world).stack(7, "shop", true);
        let out = run(&world, &api, scheduled("shop-web-1")).await.unwrap();
        assert_eq!(
            out,
            RedeployOutcome::Skipped {
                unit: None,
                reason: SkipReason::OptedOutMember {
                    container: "shop-db-1".into()
                }
            }
        );
        assert!(api.fired().is_empty());
    }

    /// The stack freshdock runs in is never redeployed under it.
    #[tokio::test(start_paused = true)]
    async fn a_stack_running_freshdock_itself_is_not_redeployed() {
        const OWN: &str = "abcdef012345abcdef012345abcdef012345abcdef012345abcdef012345abcd";
        let req = RedeployRequest {
            own_id_prefix: Some("abcdef012345"),
            ..scheduled("shop-web-1")
        };
        let world = shop_with("shop-freshdock-1", OWN, &[]);
        let api = FakePortainer::new(&world).stack(7, "shop", true);
        let out = run(&world, &api, req).await.unwrap();
        assert!(
            matches!(out, RedeployOutcome::Skipped { reason: SkipReason::OwnStack { ref container }, .. } if container == "shop-freshdock-1"),
            "{out:?}"
        );
        assert!(api.fired().is_empty());

        let world = shop_with("shop-freshdock-1", OWN, &[]);
        let api = FakePortainer::new(&world)
            .stack(7, "shop", true)
            .container_hook("id-web")
            .on_fire(vec![swap("shop-web-1", "id-web-2", "img-new")], 0);
        run(&world, &api, req).await.unwrap();
        assert_eq!(api.fired(), ["container webhook"]);
    }

    /// A sidecar outside the stack on a member's namespace blocks the stack webhook; one inside does not.
    #[tokio::test(start_paused = true)]
    async fn stack_member_namespace_dependents_outside_the_stack_block_it() {
        let sidecar = |name: &str, labels: &[(&str, &str)]| {
            let mut c = row(name, &format!("id-{name}"), "img-side", labels);
            c.host_config = Some(ContainerSummaryHostConfig {
                network_mode: Some("container:shop-api-1".into()),
                ..Default::default()
            });
            c
        };
        let mut running = vec![
            service("shop-web-1", "id-web", "img-old"),
            service("shop-api-1", "id-api", "img-api"),
        ];
        running.push(sidecar("vpn-client", &[]));
        let world = World::with(running);
        let api = FakePortainer::new(&world).stack(7, "shop", true);
        let out = run(&world, &api, scheduled("shop-web-1")).await.unwrap();
        assert_eq!(
            out,
            RedeployOutcome::Skipped {
                unit: None,
                reason: SkipReason::NetworkDependents {
                    owner: "shop-api-1".into(),
                    dependents: vec!["vpn-client".into()]
                }
            }
        );

        let inside = sidecar(
            "shop-sidecar-1",
            &[
                ("com.docker.compose.project", "shop"),
                ("com.docker.compose.service", "sidecar"),
            ],
        );
        let world = World::with(vec![
            service("shop-web-1", "id-web", "img-old"),
            service("shop-api-1", "id-api", "img-api"),
            inside,
        ]);
        let api = FakePortainer::new(&world)
            .stack(7, "shop", true)
            .on_fire(vec![swap("shop-web-1", "id-web-2", "img-new")], 0);
        run(&world, &api, scheduled("shop-web-1")).await.unwrap();
        assert_eq!(api.fired(), ["stack webhook"]);
    }

    /// A replacement that exits at once is reported as crashed, not as a timeout.
    #[tokio::test(start_paused = true)]
    async fn a_replacement_that_exits_at_once_is_unhealthy_not_timed_out() {
        let world = World::with(vec![row("web", "id-1", "img-old", &[])]);
        let api = FakePortainer::new(&world)
            .container_hook("id-1")
            .on_fire(vec![swap("web", "id-2", "img-new").exits()], 1);
        let started = tokio::time::Instant::now();
        let out = run(&world, &api, scheduled("web")).await.unwrap();
        assert_eq!(
            out,
            RedeployOutcome::Unhealthy {
                unit: Unit::Container { name: "web".into() },
                container: "web".into(),
                health: HealthOutcome::Crashed
            }
        );
        assert!(started.elapsed() < timing().deploy_timeout);
    }

    /// A sibling compose recreates after the trigger is still waited for and gated.
    #[tokio::test(start_paused = true)]
    async fn stack_siblings_replaced_after_the_trigger_are_still_gated() {
        let world = shop();
        world.health("id-api-2", ContainerRuntimeState::Exited { exit_code: 2 });
        let api = FakePortainer::new(&world).stack(7, "shop", true).on_fire(
            vec![
                swap("shop-web-1", "id-web-2", "img-new"),
                swap("shop-api-1", "id-api-2", "img-api-2").after(4),
            ],
            0,
        );
        let out = run(&world, &api, scheduled("shop-web-1")).await.unwrap();
        assert!(
            matches!(out, RedeployOutcome::Unhealthy { ref container, .. } if container == "shop-api-1"),
            "{out:?}"
        );
    }

    /// A replacement created but not started yet is starting, not crashed.
    #[tokio::test(start_paused = true)]
    async fn a_created_not_started_replacement_counts_as_starting() {
        let world = World::with(vec![row("web", "id-1", "img-old", &[])]);
        world.script(
            "id-2",
            &[
                Probe::Created,
                Probe::Created,
                Probe::State(ContainerRuntimeState::HealthHealthy),
            ],
        );
        let api = FakePortainer::new(&world)
            .container_hook("id-1")
            .on_fire(vec![swap("web", "id-2", "img-new")], 0);
        let out = run(&world, &api, scheduled("web")).await.unwrap();
        assert!(matches!(out, RedeployOutcome::Updated { .. }), "{out:?}");
    }

    /// A deploy Portainer finished without touching the container ends the wait at once and says why.
    #[tokio::test(start_paused = true)]
    async fn a_deploy_that_completes_without_replacing_ends_early_and_says_why() {
        let world = shop();
        let api = FakePortainer::new(&world)
            .stack(7, "shop", true)
            .git(true, false)
            .deploying_for(2);
        let started = tokio::time::Instant::now();
        let out = run(&world, &api, scheduled("shop-web-1")).await.unwrap();
        let RedeployOutcome::NotLanded { cause, .. } = out else {
            panic!("expected NotLanded, got {out:?}");
        };
        assert!(
            cause.to_string().contains("nothing in it changed"),
            "{cause}"
        );
        assert!(!cause.to_string().contains("Force redeployment"), "{cause}");
        assert!(
            started.elapsed() < timing().settle,
            "no settle wait after a finished deploy"
        );
    }

    /// Force redeployment is suggested only when the git stack has it off.
    #[tokio::test(start_paused = true)]
    async fn force_redeployment_is_only_suggested_when_it_is_off() {
        let world = shop();
        let api = FakePortainer::new(&world)
            .stack(7, "shop", true)
            .git(false, true);
        let out = run(&world, &api, scheduled("shop-web-1")).await.unwrap();
        let RedeployOutcome::NotLanded { cause, .. } = out else {
            panic!("expected NotLanded, got {out:?}");
        };
        assert!(
            cause.to_string().contains("enable Force redeployment"),
            "{cause}"
        );
        let on = NotLanded::NotReplaced {
            deployed: false,
            force_update: Some(true),
        };
        assert!(!on.to_string().contains("Force redeployment"), "{on}");
        let pull_on = NotLanded::SameImage {
            force_pull: Some(true),
        };
        assert!(!pull_on.to_string().contains("Re-pull image"), "{pull_on}");
    }

    /// A finished deploy's history entry, `entries` long, newest at `time`.
    fn mark(entries: usize, time: i64) -> DeployMark {
        DeployMark {
            entries,
            time,
            active: true,
        }
    }

    /// A no-op deploy too short to be seen deploying is found in the history and ends the wait.
    #[tokio::test(start_paused = true)]
    async fn a_no_op_deploy_seen_only_in_its_history_ends_quickly() {
        let world = shop();
        let api = FakePortainer::new(&world)
            .stack(7, "shop", true)
            .git(true, true)
            .history(mark(2, 1_000), mark(2, 2_001));
        let started = tokio::time::Instant::now();
        let out = run(&world, &api, scheduled("shop-web-1")).await.unwrap();
        let RedeployOutcome::NotLanded { cause, .. } = out else {
            panic!("expected NotLanded, got {out:?}");
        };
        assert!(
            cause.to_string().contains("nothing in it changed"),
            "{cause}"
        );
        assert!(
            started.elapsed() < timing().settle,
            "the history shows the deploy finished"
        );
    }

    /// An unchanged history is no evidence of a deploy, so the wait runs its course.
    #[tokio::test(start_paused = true)]
    async fn an_unchanged_deploy_history_keeps_waiting() {
        let world = shop();
        let api = FakePortainer::new(&world)
            .stack(7, "shop", true)
            .git(true, true)
            .history(mark(2, 1_000), mark(2, 1_000));
        let started = tokio::time::Instant::now();
        let out = run(&world, &api, scheduled("shop-web-1")).await.unwrap();
        assert!(
            matches!(
                out,
                RedeployOutcome::NotLanded {
                    cause: NotLanded::NotReplaced {
                        deployed: false,
                        ..
                    },
                    ..
                }
            ),
            "{out:?}"
        );
        assert!(started.elapsed() >= timing().settle);
    }

    /// A deploy found finished in the history still gates a sibling it replaced.
    #[tokio::test(start_paused = true)]
    async fn a_history_finished_deploy_still_gates_replaced_siblings() {
        let world = shop();
        world.health("id-api-2", ContainerRuntimeState::Exited { exit_code: 1 });
        let api = FakePortainer::new(&world)
            .stack(7, "shop", true)
            .history(mark(2, 1_000), mark(2, 2_001))
            .on_fire(vec![swap("shop-api-1", "id-api-2", "img-api-2")], 0);
        let out = run(&world, &api, scheduled("shop-web-1")).await.unwrap();
        assert!(
            matches!(out, RedeployOutcome::Unhealthy { ref container, .. } if container == "shop-api-1"),
            "{out:?}"
        );
    }

    /// A stack whose status never answers is reported as Portainer unreachable.
    #[tokio::test(start_paused = true)]
    async fn a_stack_whose_status_cannot_be_read_reports_portainer_unreachable() {
        let world = shop();
        let mut api = FakePortainer::new(&world).stack(7, "shop", true);
        api.status_down = true;
        let out = run(&world, &api, scheduled("shop-web-1")).await.unwrap();
        assert!(
            matches!(
                out,
                RedeployOutcome::NotLanded {
                    cause: NotLanded::Unreachable,
                    ..
                }
            ),
            "{out:?}"
        );
    }

    /// Status 4 ends the wait with Portainer's own message.
    #[tokio::test(start_paused = true)]
    async fn a_failed_deploy_ends_the_wait_with_portainers_message() {
        let world = shop();
        let api = FakePortainer::new(&world)
            .stack(7, "shop", true)
            .deploying_for(1)
            .then_fails("Deployment interrupted by server restart");
        let started = tokio::time::Instant::now();
        let out = run(&world, &api, scheduled("shop-web-1")).await.unwrap();
        let RedeployOutcome::NotLanded { cause, .. } = out else {
            panic!("expected NotLanded, got {out:?}");
        };
        assert_eq!(
            cause.to_string(),
            "Portainer reported the deploy as failed: Deployment interrupted by server restart"
        );
        assert!(started.elapsed() < timing().settle);
    }

    /// A failure already shown before the webhook fired is not taken for this deploy.
    #[tokio::test(start_paused = true)]
    async fn a_failure_from_before_the_webhook_is_not_this_deploy() {
        let world = shop();
        let old = StackFailure {
            time: 5,
            message: "an older failure".into(),
        };
        let mut api = FakePortainer::new(&world)
            .stack(7, "shop", true)
            .failed_before(old.clone())
            .on_fire(
                vec![
                    swap("shop-web-1", "id-web-2", "img-new"),
                    swap("shop-api-1", "id-api-2", "img-api-2"),
                ],
                2,
            );
        *api.failure_after.get_mut().unwrap() = Some(old);
        let out = run(&world, &api, scheduled("shop-web-1")).await.unwrap();
        assert!(matches!(out, RedeployOutcome::Updated { .. }), "{out:?}");
    }

    /// A stopped member that opts out still blocks the stack webhook: compose up may start it.
    #[tokio::test(start_paused = true)]
    async fn a_stopped_opted_out_member_still_blocks_the_stack_webhook() {
        let world = shop();
        let mut db = service("shop-db-1", "id-db", "img-db");
        db.labels
            .as_mut()
            .unwrap()
            .insert("freshdock.enable".into(), "false".into());
        world.stopped.lock().unwrap().push(db);
        let api = FakePortainer::new(&world).stack(7, "shop", true);
        let out = run(&world, &api, scheduled("shop-web-1")).await.unwrap();
        assert!(
            matches!(out, RedeployOutcome::Skipped { reason: SkipReason::OptedOutMember { ref container }, .. } if container == "shop-db-1"),
            "{out:?}"
        );
        assert!(api.fired().is_empty());
    }

    /// A crashed sibling is reported even when the trigger came back on its old image.
    #[tokio::test(start_paused = true)]
    async fn a_crashed_sibling_is_reported_before_a_same_image_trigger() {
        let world = shop();
        world.health("id-api-2", ContainerRuntimeState::Exited { exit_code: 1 });
        let api = FakePortainer::new(&world).stack(7, "shop", true).on_fire(
            vec![
                swap("shop-web-1", "id-web-2", "img-old"),
                swap("shop-api-1", "id-api-2", "img-api-2"),
            ],
            0,
        );
        let out = run(&world, &api, scheduled("shop-web-1")).await.unwrap();
        assert!(
            matches!(out, RedeployOutcome::Unhealthy { ref container, .. } if container == "shop-api-1"),
            "{out:?}"
        );
    }

    /// A crashed sibling is reported even when the deploy left the trigger alone.
    #[tokio::test(start_paused = true)]
    async fn a_crashed_sibling_is_reported_when_the_trigger_was_not_replaced() {
        let world = shop();
        world.health("id-api-2", ContainerRuntimeState::Exited { exit_code: 1 });
        let api = FakePortainer::new(&world)
            .stack(7, "shop", true)
            .deploying_for(1)
            .on_fire(vec![swap("shop-api-1", "id-api-2", "img-api-2")], 0);
        let out = run(&world, &api, scheduled("shop-web-1")).await.unwrap();
        assert!(
            matches!(out, RedeployOutcome::Unhealthy { ref container, .. } if container == "shop-api-1"),
            "{out:?}"
        );
    }

    /// A status read that fails after "deploying" is not taken for a finished deploy.
    #[tokio::test(start_paused = true)]
    async fn a_failed_status_read_after_deploying_is_not_a_finished_deploy() {
        let world = shop();
        let mut api = FakePortainer::new(&world)
            .stack(7, "shop", true)
            .deploying_for(2);
        api.status_down_after_deploying = true;
        let started = tokio::time::Instant::now();
        let out = run(&world, &api, scheduled("shop-web-1")).await.unwrap();
        assert!(
            matches!(
                out,
                RedeployOutcome::NotLanded {
                    cause: NotLanded::NotReplaced { .. },
                    ..
                }
            ),
            "{out:?}"
        );
        assert!(
            started.elapsed() >= timing().settle,
            "no early end without a confirmed idle status"
        );
    }

    /// A member the listing still shows on its old id is asked again before it is skipped.
    #[tokio::test(start_paused = true)]
    async fn a_member_replaced_after_the_last_listing_is_still_gated() {
        let world = World::with(vec![service("shop-api-1", "id-api-2", "img-api-2")]);
        let stale = vec![service("shop-api-1", "id-api", "img-api")];
        let members = [Member {
            name: "shop-api-1".into(),
            old_id: "id-api".into(),
        }];
        let gates = health_gates(
            &FakeDocker(world),
            &members,
            &stale,
            &HealthConfig::default(),
            &TokioClock,
        )
        .await;
        assert_eq!(gates.len(), 1);
        assert_eq!(gates[0].new_id.as_deref(), Some("id-api-2"));
    }

    /// A gone member whose inspect fails for another reason than 404 stays gated.
    #[tokio::test(start_paused = true)]
    async fn an_unreadable_gone_member_is_still_gated() {
        let world = World::with(Vec::new());
        world.broken.lock().unwrap().push("shop-api-1".into());
        let members = [
            Member {
                name: "shop-api-1".into(),
                old_id: "id-api".into(),
            },
            Member {
                name: "shop-gone-1".into(),
                old_id: "id-gone".into(),
            },
        ];
        let gates = health_gates(
            &FakeDocker(world),
            &members,
            &[],
            &HealthConfig::default(),
            &TokioClock,
        )
        .await;
        let names: Vec<&str> = gates.iter().map(|g| g.name.as_str()).collect();
        assert_eq!(
            names,
            ["shop-api-1"],
            "a 404 is gone; anything else is unverified"
        );
    }

    /// A member a stale listing shows on its old id, whose inspect then fails, is not counted healthy.
    #[tokio::test(start_paused = true)]
    async fn a_stale_member_with_a_failing_inspect_is_not_updated() {
        let world = shop();
        world.broken.lock().unwrap().push("shop-api-1".into());
        let api = FakePortainer::new(&world)
            .stack(7, "shop", true)
            .on_fire(vec![swap("shop-web-1", "id-web-2", "img-new")], 0);
        let out = run(&world, &api, scheduled("shop-web-1")).await.unwrap();
        assert!(
            matches!(out, RedeployOutcome::Unhealthy { ref container, health: HealthOutcome::Timeout, .. } if container == "shop-api-1"),
            "{out:?}"
        );
    }

    /// A stale member whose status cannot be determined is gated by name, not skipped.
    #[tokio::test(start_paused = true)]
    async fn a_stale_member_with_an_undetermined_status_is_gated() {
        let world = shop();
        world.undetermined.lock().unwrap().push("shop-api-1".into());
        let api = FakePortainer::new(&world)
            .stack(7, "shop", true)
            .on_fire(vec![swap("shop-web-1", "id-web-2", "img-new")], 0);
        let out = run(&world, &api, scheduled("shop-web-1")).await.unwrap();
        assert!(
            !matches!(out, RedeployOutcome::Updated { .. }),
            "an undetermined member must not pass as updated: {out:?}"
        );
    }

    /// A member that answers 404 for a moment, between removal and its replacement, is still gated.
    #[tokio::test(start_paused = true)]
    async fn a_member_briefly_missing_after_the_redeploy_is_gated_when_it_returns() {
        let world = World::with(Vec::new());
        world.returning.lock().unwrap().insert(
            "shop-api-1".into(),
            (3, service("shop-api-1", "id-api-2", "img-api-2")),
        );
        let members = [Member {
            name: "shop-api-1".into(),
            old_id: "id-api".into(),
        }];
        let gates = health_gates(
            &FakeDocker(world),
            &members,
            &[],
            &HealthConfig::default(),
            &TokioClock,
        )
        .await;
        assert_eq!(gates.len(), 1, "it came back within the grace period");
        assert_eq!(gates[0].new_id.as_deref(), Some("id-api-2"));
    }

    /// An id target matches only that exact id, never a container named like it.
    #[test]
    fn an_id_target_is_never_resolved_by_name() {
        let running = vec![
            row("abc123", "zzz999", "img", &[]),
            row("web", "abc123def456", "img", &[]),
        ];
        let found = |t| find_target(&running, t).map(container_name);
        assert_eq!(found(Target::Id("abc123def456")).as_deref(), Some("web"));
        assert_eq!(
            found(Target::Id("abc123")),
            None,
            "no prefix and no name match"
        );
        assert_eq!(found(Target::Id("")), None);
        assert_eq!(found(Target::Lookup("abc123")).as_deref(), Some("abc123"));
    }

    /// One dependent shares a namespace; several share it.
    #[test]
    fn the_network_dependents_reason_agrees_in_number() {
        let reason = |dependents: &[&str]| {
            SkipReason::NetworkDependents {
                owner: "vpn".into(),
                dependents: dependents.iter().map(|d| (*d).to_owned()).collect(),
            }
            .to_string()
        };
        assert!(reason(&["a"]).starts_with("a shares the network namespace of vpn"));
        assert!(reason(&["a", "b"]).starts_with("a, b share the network namespace of vpn"));
    }

    /// The reason texts carry the Portainer setting that fixes them.
    #[test]
    fn not_landed_wording_names_the_portainer_fix() {
        let same = NotLanded::SameImage {
            force_pull: Some(false),
        };
        assert!(same.to_string().contains("Re-pull image"));
        let not_replaced = NotLanded::NotReplaced {
            deployed: false,
            force_update: Some(false),
        };
        assert!(not_replaced.to_string().contains("Force redeployment"));
    }
}
