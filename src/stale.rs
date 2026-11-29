//! Opt-in stale image alerts (issue #112): an hourly sweep that reports running
//! containers whose image is older than their threshold, as one digest.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Datelike, Local, NaiveDate, TimeDelta, Utc};
use tracing::{debug, warn};

use crate::config::ResolvedSettings;
use crate::docker::check::DockerCheck;
use crate::docker::container_name;
use crate::docker::rename::is_archive_name;
use crate::format::short_digest;
use crate::labels::{self, Mode, STALE_DAYS_LABEL};
use crate::notify::{NotifyEvent, StaleImage};
use crate::probe::is_image_id;
use crate::selfid;

const SWEEP_EVERY: TimeDelta = TimeDelta::hours(1);

/// Reproducible builds stamp 1970 or 1980; Docker itself dates from 2013.
const MIN_BUILD_YEAR: i32 = 2013;

/// Sweep memory, held in memory only: a restart sends the current digest once more.
#[derive(Debug, Default)]
pub struct StaleState {
    next_sweep: Option<DateTime<Local>>,
    /// Container name to the time it was last reported.
    alerted: HashMap<String, DateTime<Local>>,
    /// Containers already warned about an invalid `freshdock.stale-days`.
    warned: HashSet<String>,
}

impl StaleState {
    /// Record `containers` as reported at `now`, starting their reminder interval.
    pub fn mark_reported(&mut self, containers: &[String], now: DateTime<Local>) {
        for name in containers {
            self.alerted.insert(name.clone(), now);
        }
    }
}

/// A digest the sweep found; the caller marks it reported once it was delivered.
#[derive(Debug, Clone)]
pub struct StaleDigest {
    pub event: NotifyEvent,
    /// The containers in `event`, for [`StaleState::mark_reported`].
    pub containers: Vec<String>,
}

/// One in-scope container with a threshold and a known image id.
struct Candidate<'a> {
    name: String,
    image_id: &'a str,
    image: String,
    threshold: u32,
}

/// Whole days between a build and `now`, `None` for an implausible build date.
fn age_days(created: DateTime<Utc>, now: DateTime<Utc>) -> Option<i64> {
    (created.year() >= MIN_BUILD_YEAR).then(|| now.signed_duration_since(created).num_days().max(0))
}

/// Has the reminder interval passed since `last`, or was there no alert yet?
fn reminder_due(last: Option<DateTime<Local>>, now: DateTime<Local>, reminder_days: u32) -> bool {
    last.is_none_or(|t| now.signed_duration_since(t) >= TimeDelta::days(i64::from(reminder_days)))
}

/// The build date and age of one image, `None` when it cannot be told.
async fn image_age<D: DockerCheck + Sync>(
    docker: &D,
    image_id: &str,
    now: DateTime<Utc>,
) -> Option<(NaiveDate, i64)> {
    let created = match docker.image_created(image_id).await {
        Ok(Some(created)) => created,
        Ok(None) => {
            debug!(image = %image_id, "stale: image has no build date; skipped");
            return None;
        }
        Err(e) => {
            debug!(image = %image_id, error = %e, "stale: image inspect failed; skipped");
            return None;
        }
    };
    let Some(age) = age_days(created, now) else {
        debug!(image = %image_id, %created, "stale: implausible build date; skipped");
        return None;
    };
    Some((created.date_naive(), age))
}

/// Sweep at most hourly and return the digest of containers due a reminder; never fails.
pub async fn sweep<D: DockerCheck + Sync>(
    docker: &D,
    now: DateTime<Local>,
    settings: ResolvedSettings,
    own_id_prefix: Option<&str>,
    state: &mut StaleState,
) -> Option<StaleDigest> {
    if state.next_sweep.is_some_and(|next| now < next) {
        return None;
    }
    state.next_sweep = Some(now + SWEEP_EVERY);

    let containers = match docker.list_running().await {
        Ok(c) => c,
        // Label-only opt-in stays quiet: most daemons never configured this.
        Err(e) if settings.stale_days.is_some() => {
            warn!(error = %e, "stale: list_running failed; trying again next hour");
            return None;
        }
        Err(e) => {
            debug!(error = %e, "stale: list_running failed; trying again next hour");
            return None;
        }
    };

    let empty = HashMap::new();
    let mut seen = HashSet::new();
    let mut invalid = HashSet::new();
    let mut candidates = Vec::new();
    for c in &containers {
        let name = container_name(c);
        if is_archive_name(&name) {
            continue;
        }
        let Ok(policy) = labels::parse_policy(
            c.labels.as_ref().unwrap_or(&empty),
            settings.policy_defaults(),
        ) else {
            continue;
        };
        if !policy.enabled || policy.mode == Mode::Off {
            continue;
        }
        if policy.auto_enabled && selfid::is_own_container(own_id_prefix, c.id.as_deref()) {
            continue;
        }
        seen.insert(name.clone());
        if let Some(bad) = &policy.invalid_stale_days {
            if state.warned.insert(name.clone()) {
                warn!(
                    container = %name,
                    label = STALE_DAYS_LABEL,
                    value = %bad,
                    "stale: invalid label (expected a whole number of days, 0 to disable); stale check off for this container"
                );
            }
            invalid.insert(name.clone());
        }
        if policy.notify_opted_out {
            continue;
        }
        if let (Some(threshold), Some(image_id)) = (policy.stale_days, c.image_id.as_deref()) {
            let shown = c.image.as_deref().unwrap_or(image_id);
            let image = if is_image_id(shown) {
                short_digest(shown)
            } else {
                shown.to_owned()
            };
            candidates.push(Candidate {
                name,
                image_id,
                image,
                threshold,
            });
        }
    }
    state.warned.retain(|name| invalid.contains(name));

    let now_utc = now.to_utc();
    let mut ages: HashMap<&str, Option<(NaiveDate, i64)>> = HashMap::new();
    let mut unknown = HashSet::new();
    let mut stale = Vec::new();
    for cand in candidates {
        let age = match ages.get(cand.image_id) {
            Some(age) => *age,
            None => {
                let age = image_age(docker, cand.image_id, now_utc).await;
                ages.insert(cand.image_id, age);
                age
            }
        };
        match age {
            None => {
                unknown.insert(cand.name);
            }
            Some((built, age_days)) if age_days >= i64::from(cand.threshold) => {
                stale.push(StaleImage {
                    container: cand.name,
                    image: cand.image,
                    built,
                    age_days,
                    threshold_days: cand.threshold,
                });
            }
            Some(_) => {}
        }
    }
    stale.sort_by(|a, b| a.container.cmp(&b.container));

    let reminder_days = settings.stale_reminder_days;
    let stale_names: HashSet<&str> = stale.iter().map(|s| s.container.as_str()).collect();
    // Forget a container judged fresh (not merely undated), so going stale again alerts at once.
    state.alerted.retain(|name, last| {
        let fresh =
            seen.contains(name) && !stale_names.contains(name.as_str()) && !unknown.contains(name);
        !fresh && !reminder_due(Some(*last), now, reminder_days)
    });

    let due: Vec<StaleImage> = stale
        .into_iter()
        .filter(|s| reminder_due(state.alerted.get(&s.container).copied(), now, reminder_days))
        .collect();
    if due.is_empty() {
        return None;
    }
    for s in &due {
        warn!(
            container = %s.container,
            image = %s.image,
            age_days = s.age_days,
            threshold_days = s.threshold_days,
            "stale: running image is older than its threshold"
        );
    }
    Some(StaleDigest {
        containers: due.iter().map(|s| s.container.clone()).collect(),
        event: NotifyEvent::StaleImages { images: due },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::docker::DockerError;
    use crate::docker::check::{ContainerImage, LocalImage};
    use async_trait::async_trait;
    use bollard::models::ContainerSummary;
    use chrono::TimeZone;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const IMG_A: &str = "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const IMG_B: &str = "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const IMG_C: &str = "sha256:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";

    /// The fixed wall clock every sweep starts from.
    fn now() -> DateTime<Local> {
        Local.with_ymd_and_hms(2026, 11, 29, 12, 0, 0).unwrap()
    }

    /// A build timestamp `days` before [`now`].
    fn built_days_ago(days: i64) -> DateTime<Utc> {
        now().to_utc() - TimeDelta::days(days)
    }

    /// Settings with a fleet-wide threshold (or none) and the default reminder.
    fn settings(stale_days: Option<u32>) -> ResolvedSettings {
        ResolvedSettings {
            stale_days,
            ..Default::default()
        }
    }

    /// Labels for an enabled container on the default mode.
    const ENABLED: &[(&str, &str)] = &[("freshdock.enable", "true")];

    /// A running container on `image_id`, listed as `nginx:1.19`.
    fn running(name: &str, image_id: &str, labels: &[(&str, &str)]) -> ContainerSummary {
        ContainerSummary {
            names: Some(vec![format!("/{name}")]),
            id: Some(format!("id-{name}")),
            image: Some("nginx:1.19".to_owned()),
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

    /// Serves a container list and image build dates, counting both calls.
    #[derive(Default)]
    struct FakeDocker {
        containers: Mutex<Vec<ContainerSummary>>,
        created: HashMap<String, DateTime<Utc>>,
        failing_images: HashSet<String>,
        list_fails: bool,
        lists: AtomicUsize,
        inspects: AtomicUsize,
    }

    impl FakeDocker {
        /// A daemon running `containers`.
        fn new(containers: Vec<ContainerSummary>) -> Self {
            Self {
                containers: Mutex::new(containers),
                ..Default::default()
            }
        }
        /// Record `image_id` as built at `at`.
        fn with_created(mut self, image_id: &str, at: DateTime<Utc>) -> Self {
            self.created.insert(image_id.to_owned(), at);
            self
        }
        /// Make the inspect of `image_id` fail.
        fn failing_image(mut self, image_id: &str) -> Self {
            self.failing_images.insert(image_id.to_owned());
            self
        }
        /// Replace the running list between sweeps.
        fn set_containers(&self, containers: Vec<ContainerSummary>) {
            *self.containers.lock().unwrap() = containers;
        }
        /// How many times the container list was fetched.
        fn lists(&self) -> usize {
            self.lists.load(Ordering::SeqCst)
        }
        /// How many image build dates were asked for.
        fn inspects(&self) -> usize {
            self.inspects.load(Ordering::SeqCst)
        }
    }

    /// The error every failing fake call returns.
    fn err() -> DockerError {
        DockerError::Spec(crate::docker::spec::SpecError::Missing("test"))
    }

    #[async_trait]
    impl DockerCheck for FakeDocker {
        async fn list_running(&self) -> Result<Vec<ContainerSummary>, DockerError> {
            self.lists.fetch_add(1, Ordering::SeqCst);
            if self.list_fails {
                return Err(err());
            }
            Ok(self.containers.lock().unwrap().clone())
        }
        async fn inspect_image(&self, _image: &str) -> Result<LocalImage, DockerError> {
            Err(err())
        }
        async fn container_image(&self, _id: &str) -> Result<ContainerImage, DockerError> {
            Err(err())
        }
        async fn image_created(&self, image: &str) -> Result<Option<DateTime<Utc>>, DockerError> {
            self.inspects.fetch_add(1, Ordering::SeqCst);
            if self.failing_images.contains(image) {
                return Err(err());
            }
            Ok(self.created.get(image).copied())
        }
    }

    /// Sweep at `at`, mark any digest delivered, and return its container names.
    async fn reported(
        docker: &FakeDocker,
        at: DateTime<Local>,
        settings: ResolvedSettings,
        state: &mut StaleState,
    ) -> Option<Vec<String>> {
        let digest = sweep(docker, at, settings, None, state).await?;
        state.mark_reported(&digest.containers, at);
        Some(digest.containers)
    }

    /// Run one sweep on fresh state at [`now`].
    async fn first_sweep(docker: &FakeDocker, settings: ResolvedSettings) -> Option<Vec<String>> {
        reported(docker, now(), settings, &mut StaleState::default()).await
    }

    /// The images one sweep on fresh state reports; panics when it reports none.
    async fn first_images(docker: &FakeDocker, settings: ResolvedSettings) -> Vec<StaleImage> {
        let digest = sweep(docker, now(), settings, None, &mut StaleState::default())
            .await
            .expect("a stale digest");
        match digest.event {
            NotifyEvent::StaleImages { images } => {
                let names: Vec<&str> = images.iter().map(|i| i.container.as_str()).collect();
                assert_eq!(names, digest.containers, "names match the event");
                images
            }
            other => panic!("unexpected event {other:?}"),
        }
    }

    #[test]
    fn age_is_whole_days_since_the_build() {
        let created = built_days_ago(60) - TimeDelta::hours(5);
        assert_eq!(age_days(created, now().to_utc()), Some(60));
        assert_eq!(
            age_days(now().to_utc() - TimeDelta::hours(23), now().to_utc()),
            Some(0)
        );
    }

    #[test]
    fn an_implausibly_old_build_date_has_no_age() {
        for year in [1970, 1980, 2012] {
            let created = Utc.with_ymd_and_hms(year, 1, 1, 0, 0, 0).unwrap();
            assert_eq!(age_days(created, now().to_utc()), None, "{year}");
        }
        let created = Utc.with_ymd_and_hms(2013, 1, 1, 0, 0, 0).unwrap();
        assert!(age_days(created, now().to_utc()).is_some());
    }

    #[tokio::test]
    async fn a_build_date_in_the_future_is_not_stale() {
        assert_eq!(age_days(built_days_ago(-2), now().to_utc()), Some(0));
        let docker = FakeDocker::new(vec![running("web", IMG_A, ENABLED)])
            .with_created(IMG_A, built_days_ago(-2));
        assert_eq!(first_sweep(&docker, settings(Some(1))).await, None);
    }

    #[tokio::test]
    async fn sweep_reports_a_container_past_the_threshold() {
        let docker = FakeDocker::new(vec![running("web", IMG_A, ENABLED)])
            .with_created(IMG_A, built_days_ago(90));
        assert_eq!(
            first_images(&docker, settings(Some(60))).await,
            vec![StaleImage {
                container: "web".into(),
                image: "nginx:1.19".into(),
                built: built_days_ago(90).date_naive(),
                age_days: 90,
                threshold_days: 60,
            }]
        );
    }

    #[tokio::test]
    async fn sweep_ignores_a_container_younger_than_the_threshold() {
        let docker = FakeDocker::new(vec![running("web", IMG_A, ENABLED)])
            .with_created(IMG_A, built_days_ago(30));
        assert_eq!(first_sweep(&docker, settings(Some(60))).await, None);
        assert_eq!(docker.inspects(), 1);
    }

    #[tokio::test]
    async fn sweep_inspects_nothing_when_no_threshold_is_set() {
        let docker = FakeDocker::new(vec![running("web", IMG_A, ENABLED)])
            .with_created(IMG_A, built_days_ago(900));
        assert_eq!(first_sweep(&docker, settings(None)).await, None);
        assert_eq!(docker.lists(), 1);
        assert_eq!(docker.inspects(), 0);
    }

    #[tokio::test]
    async fn a_label_threshold_works_without_the_fleet_setting() {
        let labels = &[("freshdock.enable", "true"), ("freshdock.stale-days", "30")];
        let docker = FakeDocker::new(vec![
            running("web", IMG_A, labels),
            running("db", IMG_A, ENABLED),
        ])
        .with_created(IMG_A, built_days_ago(40));
        assert_eq!(
            first_sweep(&docker, settings(None)).await,
            Some(vec!["web".to_owned()])
        );
    }

    #[tokio::test]
    async fn a_zero_label_excludes_a_container_from_the_fleet_threshold() {
        let labels = &[("freshdock.enable", "true"), ("freshdock.stale-days", "0")];
        let docker = FakeDocker::new(vec![running("web", IMG_A, labels)])
            .with_created(IMG_A, built_days_ago(90));
        assert_eq!(first_sweep(&docker, settings(Some(60))).await, None);
        assert_eq!(docker.inspects(), 0);
    }

    #[tokio::test]
    async fn disabled_and_off_containers_are_never_reported() {
        let docker = FakeDocker::new(vec![
            running("unlabelled", IMG_A, &[]),
            running("disabled", IMG_A, &[("freshdock.enable", "false")]),
            running(
                "off",
                IMG_A,
                &[("freshdock.enable", "true"), ("freshdock.mode", "off")],
            ),
        ])
        .with_created(IMG_A, built_days_ago(900));
        assert_eq!(first_sweep(&docker, settings(Some(60))).await, None);
        assert_eq!(docker.inspects(), 0);
    }

    #[tokio::test]
    async fn watch_all_brings_unlabelled_containers_into_scope() {
        let docker = FakeDocker::new(vec![running("web", IMG_A, &[])])
            .with_created(IMG_A, built_days_ago(90));
        let watch_all = ResolvedSettings {
            watch_all: true,
            ..settings(Some(60))
        };
        assert_eq!(
            first_sweep(&docker, watch_all).await,
            Some(vec!["web".to_owned()])
        );
    }

    #[tokio::test]
    async fn containers_sharing_an_image_cost_one_inspect() {
        let docker = FakeDocker::new(vec![
            running("web-1", IMG_A, ENABLED),
            running("web-2", IMG_A, ENABLED),
        ])
        .with_created(IMG_A, built_days_ago(90));
        assert_eq!(
            first_sweep(&docker, settings(Some(60))).await,
            Some(vec!["web-1".to_owned(), "web-2".to_owned()])
        );
        assert_eq!(docker.inspects(), 1);
    }

    #[tokio::test]
    async fn one_sweep_batches_every_stale_container_sorted_by_name() {
        let docker = FakeDocker::new(vec![
            running("web", IMG_A, ENABLED),
            running("api", IMG_B, ENABLED),
            running("db", IMG_C, ENABLED),
        ])
        .with_created(IMG_A, built_days_ago(90))
        .with_created(IMG_B, built_days_ago(61))
        .with_created(IMG_C, built_days_ago(400));
        assert_eq!(
            first_sweep(&docker, settings(Some(60))).await,
            Some(vec!["api".to_owned(), "db".to_owned(), "web".to_owned()])
        );
    }

    #[tokio::test]
    async fn a_container_listed_by_image_id_shows_a_short_id() {
        let mut summary = running("web", IMG_A, ENABLED);
        summary.image = Some(IMG_A.to_owned());
        let docker = FakeDocker::new(vec![summary]).with_created(IMG_A, built_days_ago(90));
        let images = first_images(&docker, settings(Some(60))).await;
        assert_eq!(images[0].image, short_digest(IMG_A));
    }

    #[tokio::test]
    async fn an_undelivered_digest_is_offered_again_at_the_next_sweep() {
        let docker = FakeDocker::new(vec![running("web", IMG_A, ENABLED)])
            .with_created(IMG_A, built_days_ago(90));
        let mut state = StaleState::default();
        let first = sweep(&docker, now(), settings(Some(60)), None, &mut state).await;
        assert!(first.is_some());

        let at = now() + TimeDelta::hours(1);
        let retry = sweep(&docker, at, settings(Some(60)), None, &mut state)
            .await
            .expect("nothing was marked reported, so it is due again");
        assert_eq!(retry.containers, ["web"]);

        state.mark_reported(&retry.containers, at);
        let at = now() + TimeDelta::hours(2);
        assert!(
            sweep(&docker, at, settings(Some(60)), None, &mut state)
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn an_invalid_label_turns_the_check_off_and_is_warned_about_once() {
        let bad = &[("freshdock.enable", "true"), ("freshdock.stale-days", "6O")];
        let docker = FakeDocker::new(vec![running("web", IMG_A, bad)])
            .with_created(IMG_A, built_days_ago(900));
        let mut state = StaleState::default();
        for hours in [0, 1] {
            let at = now() + TimeDelta::hours(hours);
            assert_eq!(
                reported(&docker, at, settings(Some(60)), &mut state).await,
                None,
                "no fallback to the fleet threshold"
            );
            assert!(state.warned.contains("web"), "{hours}h");
        }
        assert_eq!(docker.inspects(), 0);

        docker.set_containers(vec![running("web", IMG_A, ENABLED)]);
        reported(
            &docker,
            now() + TimeDelta::hours(2),
            settings(Some(60)),
            &mut state,
        )
        .await;
        assert!(
            state.warned.is_empty(),
            "a fixed label may warn again later"
        );
    }

    #[tokio::test]
    async fn watch_all_never_reports_freshdocks_own_container() {
        const OWN_ID: &str = "abc123def4567890abc123def4567890abc123def4567890abc123def4567890";
        let own = |labels: &[(&str, &str)]| ContainerSummary {
            id: Some(OWN_ID.to_owned()),
            ..running("freshdock", IMG_A, labels)
        };
        let watch_all = ResolvedSettings {
            watch_all: true,
            ..settings(Some(60))
        };
        let docker = FakeDocker::new(vec![own(&[])]).with_created(IMG_A, built_days_ago(90));
        let digest = sweep(
            &docker,
            now(),
            watch_all,
            Some("abc123def456"),
            &mut StaleState::default(),
        )
        .await;
        assert!(digest.is_none(), "{digest:?}");

        docker.set_containers(vec![own(ENABLED)]);
        let digest = sweep(
            &docker,
            now(),
            watch_all,
            Some("abc123def456"),
            &mut StaleState::default(),
        )
        .await;
        assert_eq!(
            digest.map(|d| d.containers),
            Some(vec!["freshdock".to_owned()]),
            "an explicit label is still honoured"
        );
    }

    #[tokio::test]
    async fn an_explicit_notify_false_keeps_a_container_out_of_stale_digests() {
        let docker = FakeDocker::new(vec![
            running(
                "quiet",
                IMG_A,
                &[("freshdock.enable", "true"), ("freshdock.notify", "false")],
            ),
            running(
                "loud",
                IMG_A,
                &[("freshdock.enable", "true"), ("freshdock.notify", "true")],
            ),
            running("plain", IMG_A, ENABLED),
        ])
        .with_created(IMG_A, built_days_ago(90));
        assert_eq!(
            first_sweep(&docker, settings(Some(60))).await,
            Some(vec!["loud".to_owned(), "plain".to_owned()]),
            "an absent notify label is still included"
        );
    }

    #[tokio::test]
    async fn a_reported_container_is_not_repeated_before_the_reminder_interval() {
        let docker = FakeDocker::new(vec![running("web", IMG_A, ENABLED)])
            .with_created(IMG_A, built_days_ago(90));
        let mut state = StaleState::default();
        assert!(
            reported(&docker, now(), settings(Some(60)), &mut state)
                .await
                .is_some()
        );
        for hours in [1, 24, 6 * 24 + 23] {
            let at = now() + TimeDelta::hours(hours);
            assert_eq!(
                reported(&docker, at, settings(Some(60)), &mut state).await,
                None,
                "{hours}h later"
            );
        }
    }

    #[tokio::test]
    async fn a_reported_container_is_repeated_after_the_reminder_interval() {
        let docker = FakeDocker::new(vec![running("web", IMG_A, ENABLED)])
            .with_created(IMG_A, built_days_ago(90));
        let mut state = StaleState::default();
        reported(&docker, now(), settings(Some(60)), &mut state).await;
        assert_eq!(
            reported(
                &docker,
                now() + TimeDelta::days(7),
                settings(Some(60)),
                &mut state
            )
            .await,
            Some(vec!["web".to_owned()])
        );

        let every_two_days = ResolvedSettings {
            stale_reminder_days: 2,
            ..settings(Some(60))
        };
        assert_eq!(
            reported(
                &docker,
                now() + TimeDelta::days(9),
                every_two_days,
                &mut state
            )
            .await,
            Some(vec!["web".to_owned()])
        );
    }

    #[tokio::test]
    async fn a_newly_stale_container_is_reported_without_repeating_the_others() {
        let docker = FakeDocker::new(vec![running("web", IMG_A, ENABLED)])
            .with_created(IMG_A, built_days_ago(90))
            .with_created(IMG_B, built_days_ago(70));
        let mut state = StaleState::default();
        reported(&docker, now(), settings(Some(60)), &mut state).await;

        docker.set_containers(vec![
            running("web", IMG_A, ENABLED),
            running("api", IMG_B, ENABLED),
        ]);
        assert_eq!(
            reported(
                &docker,
                now() + TimeDelta::days(1),
                settings(Some(60)),
                &mut state
            )
            .await,
            Some(vec!["api".to_owned()])
        );
    }

    #[tokio::test]
    async fn an_updated_container_is_forgotten() {
        let docker = FakeDocker::new(vec![running("web", IMG_A, ENABLED)])
            .with_created(IMG_A, built_days_ago(90))
            .with_created(IMG_B, built_days_ago(1));
        let mut state = StaleState::default();
        reported(&docker, now(), settings(Some(60)), &mut state).await;

        docker.set_containers(vec![running("web", IMG_B, ENABLED)]);
        let at = now() + TimeDelta::hours(1);
        assert_eq!(
            reported(&docker, at, settings(Some(60)), &mut state).await,
            None
        );

        docker.set_containers(vec![running("web", IMG_A, ENABLED)]);
        let at = now() + TimeDelta::hours(2);
        assert_eq!(
            reported(&docker, at, settings(Some(60)), &mut state).await,
            Some(vec!["web".to_owned()]),
            "back on an old image, it is reported at once"
        );
    }

    #[tokio::test]
    async fn a_container_missing_from_one_sweep_is_not_reported_again_early() {
        let docker = FakeDocker::new(vec![running("web", IMG_A, ENABLED)])
            .with_created(IMG_A, built_days_ago(90));
        let mut state = StaleState::default();
        reported(&docker, now(), settings(Some(60)), &mut state).await;

        docker.set_containers(vec![]);
        reported(
            &docker,
            now() + TimeDelta::hours(1),
            settings(Some(60)),
            &mut state,
        )
        .await;

        docker.set_containers(vec![running("web", IMG_A, ENABLED)]);
        assert_eq!(
            reported(
                &docker,
                now() + TimeDelta::hours(2),
                settings(Some(60)),
                &mut state
            )
            .await,
            None
        );
    }

    #[tokio::test]
    async fn a_failed_inspect_does_not_reset_the_reminder() {
        let docker = FakeDocker::new(vec![running("web", IMG_A, ENABLED)])
            .with_created(IMG_A, built_days_ago(90));
        let mut state = StaleState::default();
        reported(&docker, now(), settings(Some(60)), &mut state).await;

        let flaky = FakeDocker::new(vec![running("web", IMG_A, ENABLED)]).failing_image(IMG_A);
        reported(
            &flaky,
            now() + TimeDelta::hours(1),
            settings(Some(60)),
            &mut state,
        )
        .await;

        assert_eq!(
            reported(
                &docker,
                now() + TimeDelta::hours(2),
                settings(Some(60)),
                &mut state
            )
            .await,
            None
        );
    }

    #[tokio::test]
    async fn sweeps_are_spaced_an_hour_apart() {
        let docker = FakeDocker::new(vec![running("web", IMG_A, ENABLED)])
            .with_created(IMG_A, built_days_ago(90));
        let mut state = StaleState::default();
        reported(&docker, now(), settings(Some(60)), &mut state).await;
        reported(
            &docker,
            now() + TimeDelta::minutes(59),
            settings(Some(60)),
            &mut state,
        )
        .await;
        assert_eq!(docker.lists(), 1);
        reported(
            &docker,
            now() + TimeDelta::hours(1),
            settings(Some(60)),
            &mut state,
        )
        .await;
        assert_eq!(docker.lists(), 2);
    }

    #[tokio::test]
    async fn a_failed_listing_is_swallowed() {
        let docker = FakeDocker {
            list_fails: true,
            ..FakeDocker::default()
        };
        let mut state = StaleState::default();
        assert_eq!(
            reported(&docker, now(), settings(Some(60)), &mut state).await,
            None
        );
        reported(
            &docker,
            now() + TimeDelta::minutes(1),
            settings(Some(60)),
            &mut state,
        )
        .await;
        assert_eq!(docker.lists(), 1, "a failure waits for the next hour");
    }

    #[tokio::test]
    async fn a_failed_image_inspect_skips_only_that_image() {
        let docker = FakeDocker::new(vec![
            running("web", IMG_A, ENABLED),
            running("db", IMG_B, ENABLED),
        ])
        .failing_image(IMG_A)
        .with_created(IMG_B, built_days_ago(90));
        assert_eq!(
            first_sweep(&docker, settings(Some(60))).await,
            Some(vec!["db".to_owned()])
        );
    }

    #[tokio::test]
    async fn an_image_without_a_build_date_is_skipped() {
        let docker = FakeDocker::new(vec![running("web", IMG_A, ENABLED)]);
        assert_eq!(first_sweep(&docker, settings(Some(60))).await, None);
        assert_eq!(docker.inspects(), 1);

        let epoch = FakeDocker::new(vec![running("web", IMG_A, ENABLED)])
            .with_created(IMG_A, Utc.with_ymd_and_hms(1970, 1, 1, 0, 0, 0).unwrap());
        assert_eq!(first_sweep(&epoch, settings(Some(60))).await, None);
    }

    #[tokio::test]
    async fn archive_containers_are_ignored() {
        let docker = FakeDocker::new(vec![running("web-old-1700000000-1", IMG_A, ENABLED)])
            .with_created(IMG_A, built_days_ago(90));
        assert_eq!(first_sweep(&docker, settings(Some(60))).await, None);
    }
}
