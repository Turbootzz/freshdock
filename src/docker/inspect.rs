use bollard::models::ImageConfig;
use chrono::{DateTime, Utc};
use tracing::warn;

use super::DockerError;
use super::check::LocalImage;
use super::spec::{ContainerSpec, SpecError};

impl super::Docker {
    /// Inspect a running container by name or ID and return a [`ContainerSpec`]
    /// suitable for the recreate cycle.
    pub async fn inspect_container_spec(&self, name: &str) -> Result<ContainerSpec, DockerError> {
        let resp = self.client.inspect_container(name, None).await?;
        Ok(ContainerSpec::from_inspect(resp)?)
    }

    /// The config of the image `spec`'s container runs, so a re-create leaves
    /// that image's settings to the new one (#129). `None` when it can't be
    /// read: then everything is carried over.
    pub(crate) async fn config_of_running_image(
        &self,
        spec: &ContainerSpec,
    ) -> Option<ImageConfig> {
        let read = match spec.image_id.as_deref() {
            Some(id) => self
                .client
                .inspect_image(id)
                .await
                .map(|image| image.config),
            None => Ok(None),
        };
        match read {
            Ok(Some(config)) => Some(config),
            other => {
                let error = other.err().map(|e| e.to_string());
                warn!(
                    container = %spec.name, image = ?spec.image_id, error = ?error,
                    "could not read the config of the image the container runs; the re-create carries its settings over as the container's own"
                );
                None
            }
        }
    }

    /// One local image: its id and the `repo@sha256:...` digests it carries.
    /// Empty for a locally built image, and under containerd once its tag moved.
    pub async fn inspect_local_image(&self, image: &str) -> Result<LocalImage, DockerError> {
        let resp = self.client.inspect_image(image).await?;
        Ok(LocalImage {
            source_unknown: false,
            id: resp.id,
            repo_digests: resp.repo_digests.unwrap_or_default(),
        })
    }

    /// The build timestamp of a local image, `None` when the image has none.
    pub async fn image_created(&self, image: &str) -> Result<Option<DateTime<Utc>>, DockerError> {
        let resp = self.client.inspect_image(image).await?;
        Ok(parse_created(resp.created.as_deref()))
    }
}

/// Parse the daemon's RFC 3339 `Created` field; missing or malformed is `None`.
pub(crate) fn parse_created(raw: Option<&str>) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(raw?.trim())
        .ok()
        .map(|t| t.with_timezone(&Utc))
}

impl From<SpecError> for DockerError {
    fn from(value: SpecError) -> Self {
        DockerError::Spec(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn parse_created_reads_a_nanosecond_rfc3339_timestamp() {
        assert_eq!(
            parse_created(Some("2026-03-01T10:20:30.123456789Z")),
            Some(
                Utc.with_ymd_and_hms(2026, 3, 1, 10, 20, 30).unwrap()
                    + chrono::TimeDelta::nanoseconds(123_456_789)
            )
        );
        assert_eq!(
            parse_created(Some("2026-03-01T12:20:30+02:00")),
            Some(Utc.with_ymd_and_hms(2026, 3, 1, 10, 20, 30).unwrap()),
            "an offset is folded into UTC"
        );
    }

    #[test]
    fn parse_created_rejects_missing_and_junk() {
        assert_eq!(parse_created(None), None);
        assert_eq!(parse_created(Some("")), None);
        assert_eq!(parse_created(Some("last tuesday")), None);
        assert_eq!(parse_created(Some("2026-03-01")), None);
    }
}
