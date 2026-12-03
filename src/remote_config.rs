//! Firebase Remote Config.

use std::collections::BTreeMap;
use std::io::Read;

use flate2::read::GzDecoder;
use laravel::http::client::{PendingRequest, Response};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::error::{FirebaseError, Result};
use crate::project::{Project, segment};

/// Firebase Remote Config, from `Inject<RemoteConfig>` or [`Project::remote_config`].
#[derive(Clone)]
pub struct RemoteConfig {
    project: Project,
}

/// Your app's parameters, and the conditions that change them.
///
/// Settings this package doesn't name are kept in `other`, so publishing a template you fetched
/// never drops them.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Template {
    /// The conditions, most important first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conditions: Vec<Condition>,
    /// The parameters, by name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub parameters: BTreeMap<String, Parameter>,
    /// The parameter groups, by name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub parameter_groups: BTreeMap<String, ParameterGroup>,
    /// The published version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<Version>,
    /// Everything else.
    #[serde(flatten)]
    pub other: Map<String, Value>,
    /// Identifies what was fetched, so publishing fails if someone else published since.
    #[serde(skip)]
    pub etag: Option<String>,
}

/// When a conditional value applies.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Condition {
    /// The name that parameters use.
    pub name: String,
    /// The expression, such as `device.os == 'ios'`.
    pub expression: String,
    /// Everything else, such as `tagColor`.
    #[serde(flatten)]
    pub other: Map<String, Value>,
}

/// A parameter.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Parameter {
    /// The value when no condition applies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_value: Option<ParameterValue>,
    /// The value for each condition's name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub conditional_values: BTreeMap<String, ParameterValue>,
    /// Everything else, such as `description` and `valueType`.
    #[serde(flatten)]
    pub other: Map<String, Value>,
}

/// A parameter's value.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ParameterValue {
    /// The value, which is always text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    /// Everything else, such as `useInAppDefault` and `rolloutValue`.
    #[serde(flatten)]
    pub other: Map<String, Value>,
}

/// Parameters shown together in the console.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ParameterGroup {
    /// The parameters, by name.
    #[serde(default)]
    pub parameters: BTreeMap<String, Parameter>,
    /// Everything else, such as `description`.
    #[serde(flatten)]
    pub other: Map<String, Value>,
}

/// A published version.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Version {
    /// The version's number, as text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version_number: Option<String>,
    /// Everything else, such as `updateTime` and `updateUser`.
    #[serde(flatten)]
    pub other: Map<String, Value>,
}

/// A page of versions.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VersionPage {
    /// The versions, newest first.
    #[serde(default)]
    pub versions: Vec<Version>,
    /// Pass it to [`RemoteConfig::versions`] for the next page. `None` on the last page.
    pub next_page_token: Option<String>,
}

impl Template {
    /// Set a parameter's default value, adding the parameter if it's new.
    pub fn set(&mut self, name: &str, value: impl Into<String>) -> &mut Self {
        self.parameters
            .entry(name.to_owned())
            .or_default()
            .default_value = Some(ParameterValue {
            value: Some(value.into()),
            other: Map::new(),
        });
        self
    }
}

impl RemoteConfig {
    pub(crate) fn new(project: Project) -> Self {
        Self { project }
    }

    async fn url(&self, method: &str) -> Result<String> {
        Ok(format!(
            "https://firebaseremoteconfig.googleapis.com/v1/projects/{}/remoteConfig{method}",
            segment(self.project.id().await?)?,
        ))
    }

    /// The published template.
    pub async fn get(&self) -> Result<Template> {
        self.template(self.project.http().get(self.url("").await?))
            .await
    }

    /// An earlier template.
    pub async fn get_version(&self, number: u64) -> Result<Template> {
        let request = self.project.http().get(self.url("").await?);

        self.template(request.query([("versionNumber", number)]))
            .await
    }

    /// Have Firebase check a template without publishing it.
    pub async fn validate(&self, template: &Template) -> Result<()> {
        let request = self.put(template).await?.query([("validateOnly", "true")]);
        self.template(request).await?;

        Ok(())
    }

    /// Publish a template. Fails if someone else published since you fetched it.
    pub async fn publish(&self, template: &Template) -> Result<Template> {
        self.template(self.put(template).await?).await
    }

    async fn put(&self, template: &Template) -> Result<PendingRequest> {
        let etag = template.etag.as_deref().ok_or_else(|| {
            FirebaseError::InvalidArgument(
                "fetch the Remote Config template before you publish it".to_owned(),
            )
        })?;

        Ok(self
            .project
            .http()
            .put(self.url("").await?)
            .header("if-match", etag)
            .json(template))
    }

    /// Publish an earlier template again.
    pub async fn rollback(&self, number: u64) -> Result<Template> {
        let request = self.project.http().post(self.url(":rollback").await?);

        self.template(request.json(json!({ "versionNumber": number.to_string() })))
            .await
    }

    /// List the published versions. Pass the last page's token for the next page.
    pub async fn versions(&self, page_token: Option<&str>) -> Result<VersionPage> {
        let request = self.project.http().get(self.url(":listVersions").await?);

        self.project
            .json(request.query(json!({ "pageToken": page_token })), None)
            .await
    }

    async fn template(&self, request: PendingRequest) -> Result<Template> {
        // Firebase only sends an ETag with compressed responses...
        let request = request.header("accept-encoding", "gzip");
        let response = self.project.send(request, None).await?;

        let mut template: Template = serde_json::from_slice(&decompress(&response)?)
            .map_err(|error| FirebaseError::Decode(error.to_string()))?;
        template.etag = response.header("etag").map(str::to_owned);

        Ok(template)
    }
}

fn decompress(response: &Response) -> Result<Vec<u8>> {
    if response.header("content-encoding") != Some("gzip") {
        return Ok(response.bytes().to_vec());
    }

    let mut body = Vec::new();

    GzDecoder::new(response.bytes().as_ref())
        .read_to_end(&mut body)
        .map_err(|error| FirebaseError::Decode(error.to_string()))?;

    Ok(body)
}
