use std::collections::HashMap;

use bollard::models::{
    ContainerConfig, ContainerCreateBody, ContainerInspectResponse, EndpointSettings, HealthConfig,
    HostConfig, ImageConfig, NetworkingConfig,
};
use bollard::query_parameters::{CreateContainerOptions, CreateContainerOptionsBuilder};

use crate::nerdctl::spec::NerdctlSpec;

#[derive(Debug, thiserror::Error)]
pub enum SpecError {
    #[error("inspect response is missing the {0} field")]
    Missing(&'static str),
    /// A spec reached a backend other than the one that built it.
    #[error("a {0} container spec was handed to the {1} backend")]
    WrongRuntime(&'static str, &'static str),
}

/// Everything needed to re-create a container, captured by one inspect.
///
/// The fields every backend shares sit on the struct; the runtime's own
/// settings sit in [`body`](Self::body). Shared code (the recreate cycle,
/// rollouts, the `recreate` command) reads the body only through the accessor
/// methods below, so it never depends on one daemon's types.
#[derive(Debug, Clone)]
pub struct ContainerSpec {
    pub name: String,
    pub image_ref: String,
    /// Resolved local image **ID** (`ContainerInspectResponse.image`) the
    /// container was created from — the handle image cleanup removes. Captured
    /// at the pre-pull inspect so it is the *superseded* image even if the pull
    /// retags an unchanged `:latest`. `None` for a container with no resolved
    /// image (cleanup then no-ops).
    pub image_id: Option<String>,
    pub body: SpecBody,
}

/// The runtime-specific part of a [`ContainerSpec`].
///
/// The Docker variant is much larger, but a spec lives only for one
/// container's update, so boxing it would buy nothing.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone)]
pub enum SpecBody {
    Docker(DockerSpec),
    Nerdctl(NerdctlSpec),
}

/// A container's settings as the Docker API reports them, replayed into the
/// create call.
#[derive(Debug, Clone, Default)]
pub struct DockerSpec {
    pub config: ContainerConfig,
    pub host_config: Option<HostConfig>,
    pub network_endpoints: Option<HashMap<String, EndpointSettings>>,
}

impl ContainerSpec {
    /// The Docker-API settings. An error on a spec another backend produced;
    /// a process drives one runtime, so in practice a spec only ever reaches
    /// the backend whose `inspect` built it.
    pub fn docker(&self) -> Result<&DockerSpec, SpecError> {
        match &self.body {
            SpecBody::Docker(d) => Ok(d),
            SpecBody::Nerdctl(_) => Err(SpecError::WrongRuntime("nerdctl", "Docker")),
        }
    }

    /// The nerdctl settings. An error on a Docker spec, as
    /// [`docker`](Self::docker) is the other way round.
    pub fn nerdctl(&self) -> Result<&NerdctlSpec, SpecError> {
        match &self.body {
            SpecBody::Nerdctl(n) => Ok(n),
            SpecBody::Docker(_) => Err(SpecError::WrongRuntime("Docker", "nerdctl")),
        }
    }

    pub fn labels(&self) -> Option<&HashMap<String, String>> {
        match &self.body {
            SpecBody::Docker(d) => d.config.labels.as_ref(),
            SpecBody::Nerdctl(n) => Some(&n.labels),
        }
    }

    /// The signal a stop sends first; `None` means the runtime's default.
    pub fn stop_signal(&self) -> Option<&str> {
        match &self.body {
            SpecBody::Docker(d) => d.config.stop_signal.as_deref(),
            SpecBody::Nerdctl(n) => n.stop_signal(),
        }
    }

    /// Seconds a stop waits before killing; `None` means the runtime's default.
    pub fn stop_timeout(&self) -> Option<i64> {
        match &self.body {
            SpecBody::Docker(d) => d.config.stop_timeout,
            SpecBody::Nerdctl(n) => n.stop_timeout(),
        }
    }

    /// `HostConfig.NetworkMode`: `bridge`, a network name, `container:<ref>`, …
    pub fn network_mode(&self) -> Option<&str> {
        match &self.body {
            SpecBody::Docker(d) => d
                .host_config
                .as_ref()
                .and_then(|hc| hc.network_mode.as_deref()),
            SpecBody::Nerdctl(n) => n.network_mode(),
        }
    }

    pub fn set_network_mode(&mut self, mode: String) {
        match &mut self.body {
            SpecBody::Docker(d) => {
                d.host_config
                    .get_or_insert_with(HostConfig::default)
                    .network_mode = Some(mode)
            }
            SpecBody::Nerdctl(n) => n.set_network_mode(mode),
        }
    }

    /// Forget the settings that belong to a container's *own* network stack:
    /// hostname, domain name, exposed ports and network endpoints. For a
    /// container that borrows another's network namespace, which has none.
    pub fn drop_own_network_identity(&mut self) {
        match &mut self.body {
            SpecBody::Docker(docker) => {
                docker.config.hostname = None;
                docker.config.domainname = None;
                docker.config.exposed_ports = None;
                docker.network_endpoints = None;
            }
            SpecBody::Nerdctl(n) => n.drop_own_network_identity(),
        }
    }

    pub fn from_inspect(resp: ContainerInspectResponse) -> Result<Self, SpecError> {
        let name = resp
            .name
            .as_deref()
            .ok_or(SpecError::Missing("Name"))?
            .trim_start_matches('/')
            .to_owned();

        let mut config = resp.config.ok_or(SpecError::Missing("Config"))?;
        let image_ref = config
            .image
            .clone()
            .ok_or(SpecError::Missing("Config.Image"))?;

        if let (Some(id), Some(host)) = (resp.id.as_deref(), config.hostname.as_deref())
            && is_daemon_assigned_hostname(id, host)
        {
            config.hostname = None;
        }

        let network_endpoints = resp.network_settings.and_then(|ns| ns.networks);

        Ok(Self {
            name,
            image_ref,
            image_id: resp.image,
            body: SpecBody::Docker(DockerSpec {
                config,
                host_config: resp.host_config,
                network_endpoints,
            }),
        })
    }

    /// [`to_create_body_over`](Self::to_create_body_over) with the old image
    /// unknown: every setting is carried over.
    pub fn to_create_body(&self, new_image: &str) -> Result<ContainerCreateBody, SpecError> {
        self.to_create_body_over(new_image, None)
    }

    /// The create call for `new_image`. Inspect reports `ENV`, `LABEL`,
    /// `ENTRYPOINT`, `CMD`, `WORKDIR`, `USER`, `STOPSIGNAL` and `HEALTHCHECK`
    /// with the values of `old_image`, the image the container runs, merged
    /// in; each value that is that image's own is left out, so the new image
    /// supplies its own (#129).
    pub fn to_create_body_over(
        &self,
        new_image: &str,
        old_image: Option<&ImageConfig>,
    ) -> Result<ContainerCreateBody, SpecError> {
        let docker = self.docker()?;
        let cfg = &without_image_defaults(&docker.config, old_image);
        Ok(ContainerCreateBody {
            hostname: cfg.hostname.clone(),
            domainname: cfg.domainname.clone(),
            user: cfg.user.clone(),
            attach_stdin: cfg.attach_stdin,
            attach_stdout: cfg.attach_stdout,
            attach_stderr: cfg.attach_stderr,
            exposed_ports: cfg.exposed_ports.clone(),
            tty: cfg.tty,
            open_stdin: cfg.open_stdin,
            stdin_once: cfg.stdin_once,
            env: cfg.env.clone(),
            cmd: cfg.cmd.clone(),
            healthcheck: cfg.healthcheck.clone(),
            args_escaped: cfg.args_escaped,
            image: Some(new_image.to_owned()),
            volumes: cfg.volumes.clone(),
            working_dir: cfg.working_dir.clone(),
            entrypoint: cfg.entrypoint.clone(),
            network_disabled: cfg.network_disabled,
            on_build: cfg.on_build.clone(),
            labels: cfg.labels.clone(),
            stop_signal: cfg.stop_signal.clone(),
            stop_timeout: cfg.stop_timeout,
            shell: cfg.shell.clone(),
            host_config: docker.host_config.clone(),
            networking_config: docker.network_endpoints.clone().map(|e| NetworkingConfig {
                endpoints_config: Some(e),
            }),
        })
    }

    pub fn to_create_options(&self) -> CreateContainerOptions {
        CreateContainerOptionsBuilder::new()
            .name(&self.name)
            .build()
    }
}

/// The container's config less what `image` set itself. The create then
/// merges the new image's values into every field left unset, as it merged
/// the old image's when the container was first made.
fn without_image_defaults(cfg: &ContainerConfig, image: Option<&ImageConfig>) -> ContainerConfig {
    let mut cfg = cfg.clone();
    let Some(image) = image else {
        return cfg;
    };
    // `None` and empty mean the same to the daemon: nothing set.
    fn same<T: PartialEq>(a: Option<&[T]>, b: Option<&[T]>) -> bool {
        a.unwrap_or_default() == b.unwrap_or_default()
    }
    fn same_str(a: Option<&str>, b: Option<&str>) -> bool {
        a.unwrap_or_default() == b.unwrap_or_default()
    }
    fn key(var: &str) -> &str {
        var.split_once('=').map_or(var, |(k, _)| k)
    }

    if let Some(env) = &mut cfg.env {
        let image_env = image.env.as_deref().unwrap_or_default();
        // A variable set twice is kept whole: the daemon passes both entries
        // on, and which one wins is up to the program in the container.
        let all = env.clone();
        let set_twice = |var: &str| all.iter().filter(|v| key(v) == key(var)).count() > 1;
        env.retain(|var| !image_env.contains(var) || set_twice(var));
    }
    if let (Some(labels), Some(image_labels)) = (&mut cfg.labels, &image.labels) {
        labels.retain(|k, v| image_labels.get(k) != Some(v));
    }
    // Compared exactly: an empty entrypoint is one of the container's own, it
    // clears the image's. A non-empty own entrypoint also clears the image's
    // CMD, so with no command left it must stay, or the new image's CMD comes
    // back. An empty one does not: the daemon still merges the image's CMD.
    if cfg.entrypoint == image.entrypoint {
        if same(cfg.cmd.as_deref(), image.cmd.as_deref()) {
            cfg.entrypoint = None;
            cfg.cmd = None;
        } else if !cfg.cmd.as_deref().unwrap_or_default().is_empty() {
            cfg.entrypoint = None;
        }
    } else if cfg.entrypoint.as_deref().is_some_and(<[String]>::is_empty)
        && same(cfg.cmd.as_deref(), image.cmd.as_deref())
    {
        cfg.cmd = None;
    }
    if same_str(cfg.working_dir.as_deref(), image.working_dir.as_deref()) {
        cfg.working_dir = None;
    }
    if same_str(cfg.user.as_deref(), image.user.as_deref()) {
        cfg.user = None;
    }
    if same_str(cfg.stop_signal.as_deref(), image.stop_signal.as_deref()) {
        cfg.stop_signal = None;
    }
    // The daemon fills each unset healthcheck field from the image's, so an
    // override of only the interval keeps the new image's test.
    if let (Some(check), Some(image_check)) = (&mut cfg.healthcheck, &image.healthcheck) {
        if same(check.test.as_deref(), image_check.test.as_deref()) {
            check.test = None;
        }
        for (own, image) in [
            (&mut check.interval, image_check.interval),
            (&mut check.timeout, image_check.timeout),
            (&mut check.start_period, image_check.start_period),
            (&mut check.start_interval, image_check.start_interval),
            (&mut check.retries, image_check.retries),
        ] {
            if own.unwrap_or(0) == image.unwrap_or(0) {
                *own = None;
            }
        }
    }
    if cfg.healthcheck == Some(HealthConfig::default()) {
        cfg.healthcheck = None;
    }
    cfg
}

/// Docker names a container after its own first 12 id characters when no
/// hostname is given; such a name belongs to the container, not to the spec.
pub(crate) fn is_daemon_assigned_hostname(container_id: &str, hostname: &str) -> bool {
    hostname.len() == 12 && container_id.len() >= 12 && container_id.starts_with(hostname)
}

/// Splits a label map into the freshdock-managed subset (keys with the
/// `freshdock.` prefix) and the user-owned subset (everything else).
///
/// Phase 3 rollback uses this to strip lifecycle labels added by us before
/// re-attaching user labels to the recreated container.
pub fn split_labels(
    labels: &HashMap<String, String>,
) -> (HashMap<String, String>, HashMap<String, String>) {
    let mut managed = HashMap::new();
    let mut user = HashMap::new();
    for (k, v) in labels {
        if k.starts_with("freshdock.") {
            managed.insert(k.clone(), v.clone());
        } else {
            user.insert(k.clone(), v.clone());
        }
    }
    (managed, user)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_labels_partitions_freshdock_prefix_from_user_labels() {
        let labels: HashMap<String, String> = [
            ("freshdock.enable", "true"),
            ("freshdock.mode", "watch"),
            ("app", "demo"),
            ("team", "infra"),
        ]
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect();

        let (managed, user) = split_labels(&labels);

        assert_eq!(managed.len(), 2);
        assert_eq!(
            managed.get("freshdock.enable").map(String::as_str),
            Some("true")
        );
        assert_eq!(
            managed.get("freshdock.mode").map(String::as_str),
            Some("watch")
        );
        assert_eq!(user.len(), 2);
        assert_eq!(user.get("app").map(String::as_str), Some("demo"));
        assert_eq!(user.get("team").map(String::as_str), Some("infra"));
        assert!(
            !user.contains_key("freshdock.enable"),
            "managed labels must not leak into the user partition"
        );
    }

    #[test]
    fn split_labels_handles_empty_input() {
        let (managed, user) = split_labels(&HashMap::new());
        assert!(managed.is_empty());
        assert!(user.is_empty());
    }

    fn inspect_with(id: &str, hostname: Option<&str>) -> ContainerInspectResponse {
        ContainerInspectResponse {
            id: Some(id.to_owned()),
            name: Some("/web".to_owned()),
            config: Some(ContainerConfig {
                image: Some("nginx:alpine".to_owned()),
                hostname: hostname.map(str::to_owned),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    const ID: &str = "41b589f2924cf5b22571430db5ab422ebd200b0f4f4113511eac9fbac0e41d69";

    #[test]
    fn daemon_assigned_hostname_is_dropped() {
        let spec = ContainerSpec::from_inspect(inspect_with(ID, Some("41b589f2924c"))).unwrap();
        assert_eq!(spec.docker().unwrap().config.hostname, None);
        assert_eq!(spec.to_create_body("nginx:alpine").unwrap().hostname, None);
    }

    #[test]
    fn explicit_hostname_round_trips() {
        let spec = ContainerSpec::from_inspect(inspect_with(ID, Some("web"))).unwrap();
        assert_eq!(
            spec.docker().unwrap().config.hostname.as_deref(),
            Some("web")
        );
    }

    #[test]
    fn id_shaped_hostname_of_another_container_is_kept() {
        let spec = ContainerSpec::from_inspect(inspect_with(ID, Some("deadbeef1234"))).unwrap();
        assert_eq!(
            spec.docker().unwrap().config.hostname.as_deref(),
            Some("deadbeef1234")
        );
    }

    fn strings(v: &[&str]) -> Option<Vec<String>> {
        Some(v.iter().map(|s| (*s).to_owned()).collect())
    }

    fn labels(v: &[(&str, &str)]) -> Option<HashMap<String, String>> {
        Some(
            v.iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect(),
        )
    }

    fn health(cmd: &str) -> Option<HealthConfig> {
        Some(HealthConfig {
            test: strings(&["CMD-SHELL", cmd]),
            ..Default::default()
        })
    }

    /// The old image of #129: every field it can set, set.
    fn old_image() -> ImageConfig {
        ImageConfig {
            env: strings(&["PATH=/usr/bin", "APP_VERSION=1.0.0"]),
            labels: labels(&[
                ("org.opencontainers.image.version", "1.0.0"),
                ("team", "image"),
            ]),
            entrypoint: strings(&["/entrypoint.sh"]),
            cmd: strings(&["serve"]),
            working_dir: Some("/app".to_owned()),
            user: Some("app".to_owned()),
            stop_signal: Some("SIGQUIT".to_owned()),
            healthcheck: health("true"),
            ..Default::default()
        }
    }

    /// A container on [`old_image`] that set nothing of its own but `DB_HOST`
    /// and a `team` label, as inspect reports it: the image's values merged in.
    fn container_on_old_image() -> ContainerConfig {
        ContainerConfig {
            image: Some("app:latest".to_owned()),
            env: strings(&["DB_HOST=db", "PATH=/usr/bin", "APP_VERSION=1.0.0"]),
            labels: labels(&[
                ("org.opencontainers.image.version", "1.0.0"),
                ("team", "infra"),
                ("freshdock.enable", "true"),
            ]),
            entrypoint: strings(&["/entrypoint.sh"]),
            cmd: strings(&["serve"]),
            working_dir: Some("/app".to_owned()),
            user: Some("app".to_owned()),
            stop_signal: Some("SIGQUIT".to_owned()),
            healthcheck: health("true"),
            ..Default::default()
        }
    }

    fn spec_on(config: ContainerConfig) -> ContainerSpec {
        ContainerSpec {
            name: "app".to_owned(),
            image_ref: "app:latest".to_owned(),
            image_id: Some("sha256:old".to_owned()),
            body: SpecBody::Docker(DockerSpec {
                config,
                ..Default::default()
            }),
        }
    }

    #[test]
    fn create_body_leaves_the_images_own_settings_to_the_new_image() {
        let spec = spec_on(container_on_old_image());
        let body = spec
            .to_create_body_over("app:latest", Some(&old_image()))
            .unwrap();

        assert_eq!(
            body.env,
            strings(&["DB_HOST=db"]),
            "the old image's variables must not outlive the update (#129)"
        );
        assert_eq!(
            body.labels,
            labels(&[("team", "infra"), ("freshdock.enable", "true")]),
            "the image's label goes, an overridden one stays"
        );
        assert_eq!(body.entrypoint, None);
        assert_eq!(body.cmd, None);
        assert_eq!(body.working_dir, None);
        assert_eq!(body.user, None);
        assert_eq!(body.stop_signal, None);
        assert_eq!(body.healthcheck, None);
        assert!(
            spec.labels()
                .unwrap()
                .contains_key("org.opencontainers.image.version"),
            "only the create leaves them out; the spec itself still has every label"
        );
    }

    #[test]
    fn create_body_keeps_a_variable_set_twice_as_it_is() {
        // `--env-file` with `PATH=/custom` and `-e PATH=/usr/bin`: both reach
        // the container, so dropping only the image's would change PATH.
        let container = ContainerConfig {
            env: strings(&[
                "PATH=/custom",
                "DB_HOST=db",
                "PATH=/usr/bin",
                "APP_VERSION=1.0.0",
            ]),
            ..container_on_old_image()
        };
        let body = spec_on(container)
            .to_create_body_over("app:latest", Some(&old_image()))
            .unwrap();

        assert_eq!(
            body.env,
            strings(&["PATH=/custom", "DB_HOST=db", "PATH=/usr/bin"])
        );
    }

    #[test]
    fn create_body_keeps_what_the_container_set_itself() {
        let container = ContainerConfig {
            env: strings(&["APP_VERSION=0.9.0", "PATH=/usr/bin"]),
            cmd: strings(&["serve", "--debug"]),
            working_dir: Some("/srv".to_owned()),
            user: Some("root".to_owned()),
            stop_signal: Some("SIGTERM".to_owned()),
            healthcheck: health("curl -f localhost"),
            ..container_on_old_image()
        };
        let body = spec_on(container)
            .to_create_body_over("app:latest", Some(&old_image()))
            .unwrap();

        assert_eq!(body.env, strings(&["APP_VERSION=0.9.0"]));
        assert_eq!(
            body.entrypoint, None,
            "the image's entrypoint is left to the image"
        );
        assert_eq!(body.cmd, strings(&["serve", "--debug"]));
        assert_eq!(body.working_dir.as_deref(), Some("/srv"));
        assert_eq!(body.user.as_deref(), Some("root"));
        assert_eq!(body.stop_signal.as_deref(), Some("SIGTERM"));
        assert_eq!(body.healthcheck, health("curl -f localhost"));
    }

    #[test]
    fn an_entrypoint_of_its_own_keeps_its_command() {
        let container = ContainerConfig {
            entrypoint: strings(&["/bin/sh", "-c"]),
            ..container_on_old_image()
        };
        let body = spec_on(container)
            .to_create_body_over("app:latest", Some(&old_image()))
            .unwrap();

        assert_eq!(body.entrypoint, strings(&["/bin/sh", "-c"]));
        assert_eq!(
            body.cmd,
            strings(&["serve"]),
            "an own entrypoint clears the image's CMD, so the command must go with it"
        );
    }

    #[test]
    fn the_images_entrypoint_set_without_a_command_stays() {
        // Set explicitly, it cleared the image's CMD; left to the image, the
        // new image's CMD would come back.
        let container = ContainerConfig {
            cmd: None,
            ..container_on_old_image()
        };
        let body = spec_on(container)
            .to_create_body_over("app:latest", Some(&old_image()))
            .unwrap();

        assert_eq!(body.entrypoint, strings(&["/entrypoint.sh"]));
        assert_eq!(body.cmd, None);
    }

    #[test]
    fn an_empty_entrypoint_of_its_own_stays() {
        let image = ImageConfig {
            entrypoint: None,
            ..old_image()
        };
        let container = ContainerConfig {
            entrypoint: Some(Vec::new()),
            cmd: strings(&["serve"]),
            ..container_on_old_image()
        };
        let body = spec_on(container)
            .to_create_body_over("app:latest", Some(&image))
            .unwrap();

        assert_eq!(
            body.entrypoint,
            Some(Vec::new()),
            "an empty entrypoint clears the image's, so it is the container's own"
        );
        assert_eq!(
            body.cmd, None,
            "an empty entrypoint still takes the image's CMD, so the new image's must apply"
        );
    }

    #[test]
    fn a_healthcheck_override_keeps_only_its_own_fields() {
        let container = ContainerConfig {
            healthcheck: Some(HealthConfig {
                interval: Some(5_000_000_000),
                ..health("true").unwrap()
            }),
            ..container_on_old_image()
        };
        let body = spec_on(container)
            .to_create_body_over("app:latest", Some(&old_image()))
            .unwrap();

        assert_eq!(
            body.healthcheck,
            Some(HealthConfig {
                interval: Some(5_000_000_000),
                ..Default::default()
            }),
            "the test is the image's, so the new image's test applies"
        );
    }

    #[test]
    fn without_the_image_config_everything_is_carried_over() {
        let container = container_on_old_image();
        let body = spec_on(container.clone())
            .to_create_body_over("app:latest", None)
            .unwrap();

        assert_eq!(body.env, container.env);
        assert_eq!(body.labels, container.labels);
        assert_eq!(body.entrypoint, container.entrypoint);
        assert_eq!(body.cmd, container.cmd);
        assert_eq!(body.working_dir, container.working_dir);
        assert_eq!(body.user, container.user);
        assert_eq!(body.stop_signal, container.stop_signal);
        assert_eq!(body.healthcheck, container.healthcheck);
    }

    #[test]
    fn is_daemon_assigned_hostname_needs_the_twelve_char_prefix() {
        assert!(is_daemon_assigned_hostname(ID, "41b589f2924c"));
        assert!(!is_daemon_assigned_hostname(ID, "41b589f2924"));
        assert!(!is_daemon_assigned_hostname(ID, "41b589f2924cf5"));
        assert!(!is_daemon_assigned_hostname("", "41b589f2924c"));
    }
}
