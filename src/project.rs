//! A Firebase project: its services, and the authenticated client they share.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use laravel::http::client::{Client, PendingRequest, Response, reqwest};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::sync::{Mutex, OnceCell};

use crate::app_check::AppCheck;
use crate::auth::Auth;
use crate::config::ProjectConfig;
use crate::credentials::{Credentials, METADATA, TOKEN_URI};
use crate::database::Database;
use crate::error::{FirebaseError, Result};
use crate::firestore::Firestore;
use crate::jwt::{self, PublicKey, Unverified};
use crate::messaging::Messaging;
use crate::remote_config::RemoteConfig;
use crate::storage::Storage;

const SCOPES: &str = "https://www.googleapis.com/auth/cloud-platform \
    https://www.googleapis.com/auth/firebase \
    https://www.googleapis.com/auth/firebase.database \
    https://www.googleapis.com/auth/firebase.messaging \
    https://www.googleapis.com/auth/firebase.remoteconfig \
    https://www.googleapis.com/auth/identitytoolkit \
    https://www.googleapis.com/auth/userinfo.email";

/// One of your Firebase projects. It's cheap to clone: clones share their connections and tokens.
#[derive(Clone)]
pub struct Project(Arc<Inner>);

struct Inner {
    config: ProjectConfig,
    base_path: PathBuf,
    cloud_project: Option<String>,
    http: Client,
    credentials: OnceCell<Credentials>,
    access_token: Mutex<Option<Expiring<String>>>,
    public_keys: Mutex<HashMap<&'static str, KeySet>>,
}

struct Expiring<T> {
    value: T,
    expires_at: i64,
}

struct KeySet {
    keys: HashMap<String, PublicKey>,
    fetched_at: i64,
    expires_at: i64,
}

impl Project {
    /// Connect to a project with settings from somewhere other than the environment, such as your
    /// database. A credentials path is relative to the working directory.
    ///
    /// Keep the project to use it again: each one fetches its own access token. Without
    /// credentials, it uses the [ones the package finds](Self::is_configured).
    pub fn connect(config: ProjectConfig) -> Self {
        Self::new(config, PathBuf::new(), None)
    }

    pub(crate) fn new(
        config: ProjectConfig,
        base_path: PathBuf,
        cloud_project: Option<String>,
    ) -> Self {
        let mut http =
            Client::new().user_agent(concat!("laravel-rust-firebase/", env!("CARGO_PKG_VERSION")));

        if let Some(timeout) = config.timeout {
            http = http.timeout(timeout);
        }

        if let Some(proxy) = config.proxy.clone() {
            http = http.configure_transport(move |transport| match reqwest::Proxy::all(&proxy) {
                Ok(proxy) => transport.proxy(proxy),
                Err(error) => {
                    tracing::error!(%error, "The Firebase proxy is invalid, so it isn't used");
                    transport
                }
            });
        }

        Self(Arc::new(Inner {
            config,
            base_path,
            cloud_project,
            http,
            credentials: OnceCell::new(),
            access_token: Mutex::new(None),
            public_keys: Mutex::new(HashMap::new()),
        }))
    }

    /// Users, ID tokens, custom tokens and session cookies.
    pub fn auth(&self) -> Auth {
        Auth::new(self.clone())
    }

    /// Push notifications.
    pub fn messaging(&self) -> Messaging {
        Messaging::new(self.clone())
    }

    /// The Firestore database.
    pub fn firestore(&self) -> Firestore {
        Firestore::new(self.clone())
    }

    /// The Realtime Database.
    pub fn database(&self) -> Database {
        Database::new(self.clone())
    }

    /// Cloud Storage buckets.
    pub fn storage(&self) -> Storage {
        Storage::new(self.clone())
    }

    /// Remote Config templates.
    pub fn remote_config(&self) -> RemoteConfig {
        RemoteConfig::new(self.clone())
    }

    /// App Check tokens.
    pub fn app_check(&self) -> AppCheck {
        AppCheck::new(self.clone())
    }

    /// The project's settings.
    pub fn config(&self) -> &ProjectConfig {
        &self.0.config
    }

    /// Whether the project has credentials in its settings, such as `FIREBASE_CREDENTIALS`, for
    /// applications where Firebase is optional.
    ///
    /// It's `false` for credentials that the package finds by itself: a `gcloud` login, or a Google
    /// Cloud machine's account. It doesn't check that the credentials work.
    pub fn is_configured(&self) -> bool {
        self.0
            .config
            .credentials
            .as_ref()
            .is_some_and(|credentials| !credentials.trim().is_empty())
    }

    /// The Firebase project ID.
    pub async fn id(&self) -> Result<&str> {
        if let Some(id) = &self.0.config.project_id {
            return Ok(id);
        }

        // Emulators need no credentials, so don't go looking for a machine's...
        let has_credentials = self.0.config.credentials.is_some();

        if !has_credentials && let Some(id) = &self.0.cloud_project {
            return Ok(id);
        }

        self.credentials()
            .await?
            .project_id()
            .or(self.0.cloud_project.as_deref())
            .ok_or_else(|| FirebaseError::NotConfigured("set FIREBASE_PROJECT_ID".to_owned()))
    }

    pub(crate) fn http(&self) -> &Client {
        &self.0.http
    }

    pub(crate) async fn credentials(&self) -> Result<&Credentials> {
        self.0
            .credentials
            .get_or_try_init(async || {
                if let Some(source) = &self.0.config.credentials {
                    return Credentials::read(source, &self.0.base_path).await;
                }

                match Credentials::well_known_file() {
                    Some(path) => {
                        Credentials::read(&path.to_string_lossy(), &self.0.base_path).await
                    }
                    None => self.machine_credentials().await,
                }
            })
            .await
    }

    async fn machine_credentials(&self) -> Result<Credentials> {
        let project_id = self.metadata("project/project-id").await?;
        let email = self
            .metadata("instance/service-accounts/default/email")
            .await?;

        Ok(Credentials::Machine { email, project_id })
    }

    async fn metadata(&self, path: &str) -> Result<String> {
        let missing = || {
            FirebaseError::NotConfigured(
                "set FIREBASE_CREDENTIALS to your service account's JSON file".to_owned(),
            )
        };

        let response = self
            .http()
            .get(format!("{METADATA}/{path}"))
            .header("metadata-flavor", "Google")
            .timeout(Duration::from_secs(3))
            .send()
            .await
            .map_err(|_| missing())?;

        // Other networks may answer for this host, but only Google sends the header back...
        if !response.successful() || response.header("metadata-flavor") != Some("Google") {
            return Err(missing());
        }

        Ok(response.text().into_owned())
    }

    /// An OAuth access token for Google's APIs, such as ones this package doesn't cover.
    pub async fn access_token(&self) -> Result<String> {
        // Holding the lock while fetching makes concurrent requests share one new token...
        let mut cached = self.0.access_token.lock().await;

        if let Some(token) = cached.as_ref().filter(|token| token.expires_at > now()) {
            return Ok(token.value.clone());
        }

        #[derive(Deserialize)]
        struct Token {
            access_token: String,
            expires_in: i64,
        }

        let request = match self.credentials().await? {
            Credentials::ServiceAccount {
                email,
                key,
                token_uri,
                ..
            } => {
                let input = jwt::signing_input(
                    "RS256",
                    &json!({
                        "iss": email,
                        "scope": SCOPES,
                        "aud": token_uri,
                        "iat": now(),
                        "exp": now() + 3600,
                    }),
                );
                let signature = jwt::encode(jwt::sign(key, input.as_bytes())?);

                self.http().post(token_uri).form([
                    ("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer"),
                    ("assertion", &format!("{input}.{signature}")),
                ])
            }
            Credentials::User {
                client_id,
                client_secret,
                refresh_token,
                ..
            } => self.http().post(TOKEN_URI).form([
                ("grant_type", "refresh_token"),
                ("client_id", client_id),
                ("client_secret", client_secret),
                ("refresh_token", refresh_token),
            ]),
            Credentials::Machine { .. } => self
                .http()
                .get(format!(
                    "{METADATA}/instance/service-accounts/default/token"
                ))
                .header("metadata-flavor", "Google"),
        };

        let token: Token = read(&send(request).await?)?;

        *cached = Some(Expiring {
            value: token.access_token.clone(),
            expires_at: now() + token.expires_in - 60,
        });

        Ok(token.access_token)
    }

    /// Sign as the service account, returning its email and the signature.
    pub(crate) async fn sign(&self, message: &[u8]) -> Result<(&str, Vec<u8>)> {
        match self.credentials().await? {
            Credentials::ServiceAccount { email, key, .. } => Ok((email, jwt::sign(key, message)?)),
            Credentials::Machine { email, .. } => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct Signed {
                    signed_blob: String,
                }

                let url = format!(
                    "https://iamcredentials.googleapis.com/v1/projects/-/serviceAccounts/{}:signBlob",
                    segment(email)?,
                );
                let request = self
                    .http()
                    .post(url)
                    .json(json!({ "payload": STANDARD.encode(message) }));
                let signed: Signed = self.json(request, None).await?;
                let signature = STANDARD
                    .decode(signed.signed_blob)
                    .map_err(|error| FirebaseError::Decode(error.to_string()))?;

                Ok((email, signature))
            }
            Credentials::User { .. } => Err(no_service_account()),
        }
    }

    /// The service account's email, for tokens and URLs it signs.
    pub(crate) async fn signer(&self) -> Result<&str> {
        self.credentials()
            .await?
            .email()
            .ok_or_else(no_service_account)
    }

    /// Create a token signed by the service account.
    pub(crate) async fn sign_token(&self, claims: &Value) -> Result<String> {
        let input = jwt::signing_input("RS256", claims);
        let (_, signature) = self.sign(input.as_bytes()).await?;

        Ok(format!("{input}.{}", jwt::encode(signature)))
    }

    /// Check a token's signature against the public keys at `url`.
    pub(crate) async fn verify_signature(
        &self,
        token: &Unverified<'_>,
        url: &'static str,
    ) -> Result<()> {
        let key = match &token.key_id {
            Some(id) => self.public_key(url, id).await?,
            None => None,
        };

        if key.is_some_and(|key| token.is_signed_by(&key)) {
            Ok(())
        } else {
            Err(FirebaseError::InvalidToken(
                "its signature doesn't match".to_owned(),
            ))
        }
    }

    async fn public_key(&self, url: &'static str, id: &str) -> Result<Option<PublicKey>> {
        let mut sets = self.0.public_keys.lock().await;

        if let Some(set) = sets.get(url).filter(|set| set.expires_at > now()) {
            let key = set.keys.get(id);

            // An unknown key may be a new one, but forged tokens mustn't cause a request each...
            if key.is_some() || set.fetched_at + 60 > now() {
                return Ok(key.cloned());
            }
        }

        let response = send(self.http().get(url)).await?;
        let keys = jwt::key_set(&read(&response)?);
        let key = keys.get(id).cloned();

        let max_age = response
            .header("cache-control")
            .and_then(|value| value.split("max-age=").nth(1))
            .and_then(|value| value.split(',').next()?.trim().parse().ok())
            .filter(|seconds| *seconds > 0)
            .unwrap_or(3600);

        sets.insert(
            url,
            KeySet {
                keys,
                fetched_at: now(),
                expires_at: now() + max_age,
            },
        );

        Ok(key)
    }

    /// Send an authenticated request to Firebase, or to the service's emulator if it has one.
    pub(crate) async fn send(
        &self,
        request: PendingRequest,
        emulator: Option<&String>,
    ) -> Result<Response> {
        if emulator.is_some() {
            return send(request.token("owner")).await;
        }

        let mut request = request.token(self.access_token().await?);

        if let Credentials::User { .. } = self.credentials().await? {
            request = request.header("x-goog-user-project", self.id().await?);
        }

        send(request).await
    }

    pub(crate) async fn json<T: DeserializeOwned>(
        &self,
        request: PendingRequest,
        emulator: Option<&String>,
    ) -> Result<T> {
        read(&self.send(request, emulator).await?)
    }
}

async fn send(request: PendingRequest) -> Result<Response> {
    let response = request
        .send()
        .await
        .map_err(|error| FirebaseError::Connection(Box::new(error)))?;

    if response.successful() {
        Ok(response)
    } else {
        Err(FirebaseError::from_response(response))
    }
}

pub(crate) fn read<T: DeserializeOwned>(response: &Response) -> Result<T> {
    response
        .json()
        .map_err(|error| FirebaseError::Decode(error.to_string()))
}

fn no_service_account() -> FirebaseError {
    FirebaseError::NotConfigured(
        "signing needs a service account: set FIREBASE_CREDENTIALS".to_owned(),
    )
}

pub(crate) fn now() -> i64 {
    laravel::now().timestamp().as_second()
}

/// Every character a URL's path may hold unencoded, per RFC 3986.
const UNRESERVED: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

pub(crate) fn percent_encode(value: &str) -> String {
    utf8_percent_encode(value, UNRESERVED).to_string()
}

/// Encode a value as one segment of a URL's path, so it can't reach another path.
pub(crate) fn segment(value: &str) -> Result<String> {
    if matches!(value, "" | "." | "..") {
        return Err(FirebaseError::InvalidArgument(format!(
            "`{value}` can't be used in a Firebase path"
        )));
    }

    Ok(percent_encode(value))
}

/// Encode each segment of a path such as `users/42`. An empty one is refused rather than dropped, so
/// `users/` with a missing ID never means all users.
pub(crate) fn segments(path: &str) -> Result<String> {
    let segments: Result<Vec<_>> = path.split('/').map(segment).collect();

    Ok(segments?.join("/"))
}
