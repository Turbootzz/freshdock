use std::collections::HashMap;

use async_trait::async_trait;
use bollard::query_parameters::ListContainersOptions;
use chrono::{DateTime, Utc};

use crate::docker::container::ContainerInfo;

use super::{Docker, DockerError};
use crate::health::ContainerRuntimeState;

/// What the daemon knows about one local image.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LocalImage {
    /// The image id (`sha256:<64 hex>`), when the daemon reported one.
    pub id: Option<String>,
    /// `RepoDigests` as reported, `repo@sha256:<hex>` entries.
    pub repo_digests: Vec<String>,
    /// The runtime could not tell whether the image came from a registry,
    /// so `repo_digests` says nothing about it (nerdctl without a working
    /// `ctr`). Never set by Docker, whose `RepoDigests` answer that itself.
    pub source_unknown: bool,
}

/// The identity of a running container: its reference and the image it runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerImage {
    /// `Config.Image`, the reference the container was created from.
    pub reference: String,
    /// The id of the image the container runs.
    pub image_id: Option<String>,
}

/// A container's id and state, with "created, never started" kept apart from "exited".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerStatus {
    pub id: String,
    pub state: ContainerRuntimeState,
    /// Created and not started yet; `state` then reads as exited.
    pub created: bool,
}

/// Daemon **read** operations the `check` command depends on. Abstracted as a
/// trait — analogous to [`DockerOps`](super::recreate::DockerOps) for the
/// recreate cycle — so `commands::check::run_with` can be unit-tested with a
/// recording fake instead of a live Docker socket. The mutating recreate
/// cycle lives on `DockerOps`; `check` is read-only, so it gets its own
/// narrow trait rather than overloading `DockerOps` with methods it never
/// uses.
#[async_trait]
pub trait DockerCheck {
    async fn list_running(&self) -> Result<Vec<ContainerInfo>, DockerError>;
    /// Inspect a local image by reference or id. An unknown image is an error.
    async fn inspect_image(&self, image: &str) -> Result<LocalImage, DockerError>;
    /// Inspect a container for its `Config.Image` and the id of the image it runs.
    async fn container_image(&self, id: &str) -> Result<ContainerImage, DockerError>;
    /// A local image's build timestamp; defaulted to `None` (undated) for fakes.
    async fn image_created(&self, _image: &str) -> Result<Option<DateTime<Utc>>, DockerError> {
        Ok(None)
    }
    /// Every container of a compose project, stopped ones included; `Ok(None)` when unsupported.
    async fn project_containers(
        &self,
        _project: &str,
    ) -> Result<Option<Vec<ContainerInfo>>, DockerError> {
        Ok(None)
    }
    /// Inspect a container, running or not; `Ok(None)` when the implementation cannot tell.
    async fn container_status(
        &self,
        _name_or_id: &str,
    ) -> Result<Option<ContainerStatus>, DockerError> {
        Ok(None)
    }
}

#[async_trait]
impl DockerCheck for Docker {
    async fn list_running(&self) -> Result<Vec<ContainerInfo>, DockerError> {
        // Explicit `Docker::` path forwards to the inherent method of the same
        // name (inherent impls win path resolution), so this is not recursive.
        Docker::list_running(self).await
    }

    async fn inspect_image(&self, image: &str) -> Result<LocalImage, DockerError> {
        Docker::inspect_local_image(self, image).await
    }

    async fn container_image(&self, id: &str) -> Result<ContainerImage, DockerError> {
        let spec = self.inspect_container_spec(id).await?;
        Ok(ContainerImage {
            reference: spec.image_ref,
            image_id: spec.image_id,
        })
    }

    async fn image_created(&self, image: &str) -> Result<Option<DateTime<Utc>>, DockerError> {
        Docker::image_created(self, image).await
    }

    /// `GET /containers/json?all=1`, filtered to the project label.
    async fn project_containers(
        &self,
        project: &str,
    ) -> Result<Option<Vec<ContainerInfo>>, DockerError> {
        let opts = ListContainersOptions {
            all: true,
            filters: Some(HashMap::from([(
                "label".to_owned(),
                vec![format!("{}={project}", crate::compose::LABEL_PROJECT)],
            )])),
            ..Default::default()
        };
        let summaries = self.client.list_containers(Some(opts)).await?;
        Ok(Some(
            summaries.into_iter().map(ContainerInfo::from).collect(),
        ))
    }

    /// One inspect, keeping "created" apart from "exited".
    async fn container_status(
        &self,
        name_or_id: &str,
    ) -> Result<Option<ContainerStatus>, DockerError> {
        let resp = self.client.inspect_container(name_or_id, None).await?;
        let created = resp.state.as_ref().and_then(|s| s.status)
            == Some(bollard::models::ContainerStateStatusEnum::CREATED);
        Ok(Some(ContainerStatus {
            id: resp.id.unwrap_or_default(),
            state: super::classify_runtime_state(resp.state),
            created,
        }))
    }
}
