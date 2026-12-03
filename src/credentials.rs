//! Google credentials: a service account, your own `gcloud` login, or the machine's identity.

use std::path::{Path, PathBuf};

use ring::signature::RsaKeyPair;
use serde::Deserialize;

use crate::error::{FirebaseError, Result};
use crate::jwt;

pub(crate) const METADATA: &str = "http://metadata.google.internal/computeMetadata/v1";
pub(crate) const TOKEN_URI: &str = "https://oauth2.googleapis.com/token";

pub(crate) enum Credentials {
    /// A service account's JSON file.
    ServiceAccount {
        email: String,
        key: Box<RsaKeyPair>,
        project_id: Option<String>,
        token_uri: String,
    },
    /// A developer's login, from `gcloud auth application-default login`.
    User {
        client_id: String,
        client_secret: String,
        refresh_token: String,
        quota_project_id: Option<String>,
    },
    /// The service account of the Google Cloud machine this runs on.
    Machine { email: String, project_id: String },
}

impl Credentials {
    /// Read credentials from a JSON string, or from the file it names.
    pub async fn read(source: &str, base_path: &Path) -> Result<Self> {
        if source.trim_start().starts_with('{') {
            return Self::parse(source);
        }

        let path = base_path.join(source);
        let json = tokio::fs::read_to_string(&path).await.map_err(|error| {
            FirebaseError::NotConfigured(format!("{} can't be read: {error}", path.display()))
        })?;

        Self::parse(&json)
    }

    /// Where `gcloud` keeps application default credentials, if the file exists.
    pub fn well_known_file() -> Option<PathBuf> {
        let directory = if cfg!(windows) {
            PathBuf::from(std::env::var_os("APPDATA")?)
        } else {
            PathBuf::from(std::env::var_os("HOME")?).join(".config")
        };

        Some(directory.join("gcloud/application_default_credentials.json"))
            .filter(|path| path.is_file())
    }

    fn parse(json: &str) -> Result<Self> {
        #[derive(Deserialize)]
        #[serde(tag = "type", rename_all = "snake_case")]
        enum File {
            ServiceAccount {
                client_email: String,
                private_key: String,
                project_id: Option<String>,
                token_uri: Option<String>,
            },
            AuthorizedUser {
                client_id: String,
                client_secret: String,
                refresh_token: String,
                quota_project_id: Option<String>,
            },
        }

        // Double quotes in `.env` turn the key's `\n` into line breaks, which JSON doesn't allow...
        let file = serde_json::from_str(json)
            .or_else(|_| serde_json::from_str(&json.replace('\n', "\\n")))
            // The error could quote the private key, so it's left out...
            .map_err(|_| {
                FirebaseError::NotConfigured(
                    "the credentials aren't a service account's JSON. In `.env`, put it in single quotes"
                        .to_owned(),
                )
            })?;

        Ok(match file {
            File::ServiceAccount {
                client_email,
                private_key,
                project_id,
                token_uri,
            } => Self::ServiceAccount {
                email: client_email,
                key: Box::new(jwt::private_key(&private_key)?),
                project_id,
                token_uri: token_uri.unwrap_or_else(|| TOKEN_URI.to_owned()),
            },
            File::AuthorizedUser {
                client_id,
                client_secret,
                refresh_token,
                quota_project_id,
            } => Self::User {
                client_id,
                client_secret,
                refresh_token,
                quota_project_id,
            },
        })
    }

    pub fn project_id(&self) -> Option<&str> {
        match self {
            Self::ServiceAccount { project_id, .. } => project_id.as_deref(),
            Self::User {
                quota_project_id, ..
            } => quota_project_id.as_deref(),
            Self::Machine { project_id, .. } => Some(project_id),
        }
    }

    /// The service account's email. A developer's login has none.
    pub fn email(&self) -> Option<&str> {
        match self {
            Self::ServiceAccount { email, .. } | Self::Machine { email, .. } => Some(email),
            Self::User { .. } => None,
        }
    }
}
