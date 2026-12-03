//! The `Firebase` service: your projects.

use std::collections::BTreeMap;
use std::ops::Deref;
use std::path::Path;

use crate::config::FirebaseConfig;
use crate::error::{FirebaseError, Result};
use crate::project::Project;

/// Your Firebase projects. It dereferences to the default one.
///
/// ```no_run
/// use firebase::Firebase;
/// use laravel::prelude::*;
///
/// pub async fn show(firebase: Inject<Firebase>) -> laravel::Result<String> {
///     let user = firebase.auth().get_user("some-uid").await?.or_abort(404)?;
///     let admin = firebase.project("admin")?.auth().get_user("some-uid").await?;
///
///     Ok(format!("{:?} {}", user.email, admin.is_some()))
/// }
/// ```
pub struct Firebase {
    default: Project,
    projects: BTreeMap<String, Project>,
}

impl Firebase {
    pub(crate) fn new(
        config: &FirebaseConfig,
        base_path: &Path,
        cloud_project: Option<&String>,
    ) -> Result<Self> {
        let projects: BTreeMap<_, _> = config
            .projects
            .iter()
            .map(|(name, config)| {
                let project =
                    Project::new(config.clone(), base_path.to_owned(), cloud_project.cloned());

                (name.clone(), project)
            })
            .collect();

        let default = find(&projects, &config.default)?.clone();

        Ok(Self { default, projects })
    }

    /// The project with this name in your configuration.
    pub fn project(&self, name: &str) -> Result<&Project> {
        find(&self.projects, name)
    }
}

impl Deref for Firebase {
    type Target = Project;

    fn deref(&self) -> &Project {
        &self.default
    }
}

fn find<'a>(projects: &'a BTreeMap<String, Project>, name: &str) -> Result<&'a Project> {
    projects.get(name).ok_or_else(|| {
        FirebaseError::NotConfigured(format!("there's no Firebase project named `{name}`"))
    })
}
