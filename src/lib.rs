//! Firebase for [Laravel for Rust](https://laravel.com/rust).
//!
//! [`Firebase`] holds your projects. Each has these services, which you may also inject on their
//! own for the default project, such as `Inject<Messaging>`:
//!
//! - [`Auth`]: users, ID tokens, custom tokens, session cookies and email links.
//! - [`Messaging`]: push notifications, and [`Fcm`], a notification channel.
//! - [`Firestore`]: documents, queries, batches and transactions.
//! - [`Database`]: the Realtime Database.
//! - [`Storage`]: files and signed URLs.
//! - [`RemoteConfig`]: templates and their versions.
//! - [`AppCheck`]: tokens that prove requests come from your apps.
//!
//! Register the provider in `src/app.rs`:
//!
//! ```no_run
//! use laravel::prelude::*;
//!
//! Application::configure()
//!     .with_providers(|providers| {
//!         providers.add(firebase::FirebaseServiceProvider);
//!     });
//! ```

pub mod app_check;
pub mod auth;
mod config;
mod console;
mod credentials;
pub mod database;
mod error;
pub mod firestore;
mod jwt;
mod manager;
pub mod messaging;
mod project;
mod provider;
pub mod remote_config;
pub mod storage;

pub use app_check::AppCheck;
pub use auth::Auth;
pub use config::{Emulators, FirebaseConfig, ProjectConfig};
pub use console::check;
pub use database::Database;
pub use error::{ApiError, FirebaseError, Result};
pub use firestore::Firestore;
pub use manager::Firebase;
pub use messaging::{Fcm, Message, Messaging};
pub use project::Project;
pub use provider::FirebaseServiceProvider;
pub use remote_config::RemoteConfig;
pub use storage::Storage;
