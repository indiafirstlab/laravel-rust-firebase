//! The `FirebaseConfig` section: your Firebase projects, read from `FIREBASE_*` variables.

use std::collections::BTreeMap;

use laravel::config::Env;
use laravel::time::ExactDuration;
use serde_json::Value;

/// Your Firebase projects, and which one is the default.
///
/// The environment configures the default project. Add others in `with_config`:
///
/// ```no_run
/// use firebase::{FirebaseConfig, ProjectConfig};
/// use laravel::prelude::*;
///
/// Application::configure().with_config(|config, env| {
///     config.section_mut::<FirebaseConfig>().add_project(
///         "admin",
///         ProjectConfig {
///             credentials: env.get("FIREBASE_ADMIN_CREDENTIALS"),
///             ..ProjectConfig::default()
///         },
///     );
/// });
/// ```
#[derive(Clone)]
pub struct FirebaseConfig {
    /// The default project's name, from `FIREBASE_PROJECT`. Defaults to `app`.
    pub default: String,
    /// Each project's settings, by name.
    pub projects: BTreeMap<String, ProjectConfig>,
}

/// One Firebase project's settings.
///
/// It may hold a private key, so it doesn't implement `Debug`.
#[derive(Clone, Default)]
pub struct ProjectConfig {
    /// The service account: a path to its JSON file, relative to the application's base path, or
    /// the JSON itself. Without it, the package looks for Google's application default credentials.
    pub credentials: Option<String>,
    /// The Firebase project ID. Defaults to the one in the credentials.
    pub project_id: Option<String>,
    /// The Identity Platform tenant that Auth works with.
    pub auth_tenant_id: Option<String>,
    /// The Firestore database. Defaults to `(default)`.
    pub firestore_database: Option<String>,
    /// The Realtime Database's URL, such as `https://my-app-default-rtdb.firebaseio.com`.
    pub database_url: Option<String>,
    /// The `auth` variable your Realtime Database rules see, such as `{"uid": "my-worker"}`, to
    /// give up the service account's full access.
    pub database_auth_override: Option<Value>,
    /// The default Storage bucket, such as `my-app.firebasestorage.app`.
    pub storage_bucket: Option<String>,
    /// A proxy for every request, such as `http://localhost:3128`.
    pub proxy: Option<String>,
    /// How long to wait for each response. Defaults to 30 seconds.
    pub timeout: Option<ExactDuration>,
    /// The local emulators to use instead of Firebase.
    pub emulators: Emulators,
}

/// The `host:port` of each local emulator. A service without one uses Firebase itself.
#[derive(Debug, Clone, Default)]
pub struct Emulators {
    /// The Auth emulator. While it's set, **token signatures aren't checked**.
    pub auth: Option<String>,
    /// The Firestore emulator.
    pub firestore: Option<String>,
    /// The Realtime Database emulator.
    pub database: Option<String>,
    /// The Storage emulator.
    pub storage: Option<String>,
}

impl FirebaseConfig {
    /// Read the default project from the environment.
    pub fn from_env(env: &Env) -> Self {
        let default = text(env, "FIREBASE_PROJECT").unwrap_or_else(|| "app".to_owned());

        let project = ProjectConfig {
            credentials: text(env, "FIREBASE_CREDENTIALS")
                .or_else(|| text(env, "GOOGLE_APPLICATION_CREDENTIALS")),
            project_id: text(env, "FIREBASE_PROJECT_ID"),
            auth_tenant_id: text(env, "FIREBASE_AUTH_TENANT_ID"),
            firestore_database: text(env, "FIREBASE_FIRESTORE_DATABASE"),
            database_url: text(env, "FIREBASE_DATABASE_URL"),
            database_auth_override: None,
            storage_bucket: text(env, "FIREBASE_STORAGE_DEFAULT_BUCKET"),
            proxy: text(env, "FIREBASE_HTTP_CLIENT_PROXY"),
            timeout: text(env, "FIREBASE_HTTP_CLIENT_TIMEOUT")
                .and_then(|_| env.get::<u64>("FIREBASE_HTTP_CLIENT_TIMEOUT"))
                .map(|seconds| std::time::Duration::from_secs(seconds).into()),
            emulators: Emulators {
                auth: text(env, "FIREBASE_AUTH_EMULATOR_HOST"),
                firestore: text(env, "FIRESTORE_EMULATOR_HOST"),
                database: text(env, "FIREBASE_DATABASE_EMULATOR_HOST"),
                storage: text(env, "FIREBASE_STORAGE_EMULATOR_HOST"),
            },
        };

        Self {
            projects: BTreeMap::from([(default.clone(), project)]),
            default,
        }
    }

    /// Add a project, or replace the one with this name.
    pub fn add_project(&mut self, name: impl Into<String>, project: ProjectConfig) -> &mut Self {
        self.projects.insert(name.into(), project);
        self
    }
}

/// A variable's value, unless it's unset or blank.
fn text(env: &Env, key: &str) -> Option<String> {
    env.get::<String>(key)
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}
