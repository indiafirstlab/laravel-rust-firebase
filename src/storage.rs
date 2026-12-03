//! Cloud Storage for Firebase.

use std::path::Path;

use laravel::http::Method;
use laravel::http::client::PendingRequest;
use laravel::time::{ExactDuration, Timestamp};
use ring::digest::{SHA256, digest};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::error::{FirebaseError, Result};
use crate::project::{Project, percent_encode, segment};

/// Cloud Storage for Firebase, from `Inject<Storage>` or [`Project::storage`].
#[derive(Clone)]
pub struct Storage {
    project: Project,
}

/// A bucket of files.
#[derive(Clone)]
pub struct Bucket {
    project: Project,
    name: String,
}

/// A stored file's details.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Object {
    /// The file's name, such as `avatars/1.jpg`.
    pub name: String,
    /// The bucket.
    pub bucket: String,
    /// The size in bytes, as text.
    pub size: Option<String>,
    /// The content type.
    pub content_type: Option<String>,
    /// When the file was last changed.
    pub updated: Option<Timestamp>,
    /// The file's own metadata.
    #[serde(default)]
    pub metadata: Map<String, Value>,
}

/// A page of files.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ObjectPage {
    /// The files.
    #[serde(default)]
    pub items: Vec<Object>,
    /// Pass it to [`Bucket::list`] for the next page. `None` on the last page.
    pub next_page_token: Option<String>,
}

impl Storage {
    pub(crate) fn new(project: Project) -> Self {
        Self { project }
    }

    /// The default bucket, from `FIREBASE_STORAGE_DEFAULT_BUCKET`.
    pub fn default_bucket(&self) -> Result<Bucket> {
        let name = self
            .project
            .config()
            .storage_bucket
            .as_deref()
            .ok_or_else(|| {
                FirebaseError::NotConfigured(
                    "set FIREBASE_STORAGE_DEFAULT_BUCKET to the bucket in the Firebase console"
                        .to_owned(),
                )
            })?;

        Ok(self.bucket(name))
    }

    /// The bucket with this name.
    pub fn bucket(&self, name: &str) -> Bucket {
        Bucket {
            project: self.project.clone(),
            name: name.trim_start_matches("gs://").to_owned(),
        }
    }
}

impl Bucket {
    /// The bucket's name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Store a file, replacing any other with this name.
    pub async fn upload(
        &self,
        name: &str,
        contents: impl Into<Vec<u8>>,
        content_type: &str,
    ) -> Result<Object> {
        self.store(
            self.upload_request(name)?
                .body(contents.into(), content_type),
        )
        .await
    }

    /// Store a file from disk without reading it into memory. A relative path starts at the
    /// application's base path.
    pub async fn upload_file(
        &self,
        name: &str,
        path: impl AsRef<Path>,
        content_type: &str,
    ) -> Result<Object> {
        self.store(self.upload_request(name)?.body_file(path, content_type))
            .await
    }

    fn upload_request(&self, name: &str) -> Result<PendingRequest> {
        segment(name)?;

        let url = format!(
            "{}/upload/storage/v1/b/{}/o",
            self.host(),
            segment(&self.name)?
        );

        Ok(self
            .project
            .http()
            .post(url)
            .query([("uploadType", "media"), ("name", name)]))
    }

    async fn store(&self, request: PendingRequest) -> Result<Object> {
        self.project.json(request, self.emulator()).await
    }

    /// Read a file into memory.
    pub async fn download(&self, name: &str) -> Result<Vec<u8>> {
        let request = self.request(Method::GET, name)?.query([("alt", "media")]);

        Ok(self
            .project
            .send(request, self.emulator())
            .await?
            .bytes()
            .to_vec())
    }

    /// A file's details. `None` when it doesn't exist.
    pub async fn get(&self, name: &str) -> Result<Option<Object>> {
        match self.store(self.request(Method::GET, name)?).await {
            Ok(object) => Ok(Some(object)),
            Err(error) if error.is_not_found() => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Delete a file.
    pub async fn delete(&self, name: &str) -> Result<()> {
        self.project
            .send(self.request(Method::DELETE, name)?, self.emulator())
            .await?;

        Ok(())
    }

    /// List the files whose names start with `prefix`, up to 1,000 at a time. Pass the last page's
    /// token for the next page.
    pub async fn list(&self, prefix: &str, page_token: Option<&str>) -> Result<ObjectPage> {
        let request = self
            .project
            .http()
            .get(format!(
                "{}/storage/v1/b/{}/o",
                self.host(),
                segment(&self.name)?
            ))
            .query(json!({ "prefix": prefix, "pageToken": page_token }));

        self.project.json(request, self.emulator()).await
    }

    /// A URL that lets anyone read the file for up to 7 days, such as `15.minutes()`.
    pub async fn signed_url(
        &self,
        name: &str,
        lifetime: impl Into<ExactDuration>,
    ) -> Result<String> {
        self.signed_url_for(Method::GET, name, lifetime).await
    }

    /// A URL that lets anyone use `method` on the file for up to 7 days, such as [`Method::PUT`]
    /// to let a browser upload it.
    pub async fn signed_url_for(
        &self,
        method: Method,
        name: &str,
        lifetime: impl Into<ExactDuration>,
    ) -> Result<String> {
        // An empty name would sign a link to the bucket, which lists its files...
        segment(name)?;

        let seconds = lifetime.into().as_secs();

        if !(1..=604_800).contains(&seconds) {
            return Err(FirebaseError::InvalidArgument(
                "a signed URL lasts up to 7 days".to_owned(),
            ));
        }

        let host = "storage.googleapis.com";
        let now = laravel::now();
        let time = now.strftime("%Y%m%dT%H%M%SZ").to_string();
        let scope = format!("{}/auto/storage/goog4_request", now.strftime("%Y%m%d"));
        let email = self.project.signer().await?;

        // Google's signature covers the path with its slashes intact...
        let object: Vec<_> = name.split('/').map(percent_encode).collect();
        let path = format!("/{}/{}", segment(&self.name)?, object.join("/"));

        let query = format!(
            "X-Goog-Algorithm=GOOG4-RSA-SHA256&X-Goog-Credential={}&X-Goog-Date={time}\
             &X-Goog-Expires={seconds}&X-Goog-SignedHeaders=host",
            percent_encode(&format!("{email}/{scope}")),
        );
        let request = format!("{method}\n{path}\n{query}\nhost:{host}\n\nhost\nUNSIGNED-PAYLOAD");
        let request_hash = hex(digest(&SHA256, request.as_bytes()).as_ref());
        let message = format!("GOOG4-RSA-SHA256\n{time}\n{scope}\n{request_hash}");
        let (_, signature) = self.project.sign(message.as_bytes()).await?;

        Ok(format!(
            "https://{host}{path}?{query}&X-Goog-Signature={}",
            hex(&signature)
        ))
    }

    fn emulator(&self) -> Option<&String> {
        self.project.config().emulators.storage.as_ref()
    }

    fn host(&self) -> String {
        match self.emulator() {
            Some(host) => format!("http://{host}"),
            None => "https://storage.googleapis.com".to_owned(),
        }
    }

    fn request(&self, method: Method, name: &str) -> Result<PendingRequest> {
        let url = format!(
            "{}/storage/v1/b/{}/o/{}",
            self.host(),
            segment(&self.name)?,
            segment(name)?
        );

        Ok(self.project.http().request(method, url))
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}
