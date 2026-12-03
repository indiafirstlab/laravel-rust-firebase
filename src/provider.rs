//! `FirebaseServiceProvider`: wires the package into an application.

use laravel::config::{Config, Env};
use laravel::container::{Container, Registrar};
use laravel::foundation::ServiceProvider;

use crate::config::FirebaseConfig;
use crate::manager::Firebase;

/// Google Cloud's own project variable, the last resort for a project ID.
#[derive(Clone)]
struct CloudProject(Option<String>);

/// Registers the package: its config, the [`Firebase`] service, each of the default project's
/// services, and the `firebase:check` command.
///
/// ```no_run
/// use laravel::prelude::*;
///
/// Application::configure()
///     .with_providers(|providers| {
///         providers.add(firebase::FirebaseServiceProvider);
///     });
/// ```
pub struct FirebaseServiceProvider;

impl ServiceProvider for FirebaseServiceProvider {
    fn config(&self, config: &mut Config, env: &Env) {
        config.set(FirebaseConfig::from_env(env));
        config.set(CloudProject(env.get("GOOGLE_CLOUD_PROJECT")));
    }

    fn register(&self, app: &mut Registrar) {
        app.singleton(async |app| {
            let config = app.config();
            let CloudProject(cloud_project) = config.section::<CloudProject>();

            Ok(Firebase::new(
                config.section::<FirebaseConfig>(),
                &config.app.base_path,
                cloud_project.as_ref(),
            )?)
        });

        app.singleton(async |app| Ok(app.resolve::<Firebase>().await?.auth()));
        app.singleton(async |app| Ok(app.resolve::<Firebase>().await?.messaging()));
        app.singleton(async |app| Ok(app.resolve::<Firebase>().await?.firestore()));
        app.singleton(async |app| Ok(app.resolve::<Firebase>().await?.database()));
        app.singleton(async |app| Ok(app.resolve::<Firebase>().await?.storage()));
        app.singleton(async |app| Ok(app.resolve::<Firebase>().await?.remote_config()));
        app.singleton(async |app| Ok(app.resolve::<Firebase>().await?.app_check()));

        app.discover(env!("CARGO_CRATE_NAME"));
    }

    async fn boot(&self, app: &Container) -> laravel::Result<()> {
        // Catches a default project that isn't configured...
        app.resolve::<Firebase>().await?;

        let config = app.config().section::<FirebaseConfig>();

        // The emulator's tokens aren't signed, so anyone could log in as anyone...
        if app.config().app.env.is_production()
            && config
                .projects
                .values()
                .any(|project| project.emulators.auth.is_some())
        {
            return Err(laravel::abort_with(
                500,
                "FIREBASE_AUTH_EMULATOR_HOST turns off token verification, so it can't be set in production.",
            ));
        }

        Ok(())
    }
}
