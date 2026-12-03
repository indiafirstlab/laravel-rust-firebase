//! The package's console commands.

use laravel::console::{Console, command};
use laravel::container::Inject;

use crate::manager::Firebase;

/// Check that the default project's Firebase credentials work.
#[command("firebase:check")]
pub async fn check(console: &mut Console, firebase: Inject<Firebase>) -> laravel::Result<u8> {
    match firebase.id().await {
        Ok(id) => console.info(format!("Project: {id}")),
        Err(error) => {
            console.error(error.to_string());

            return Ok(1);
        }
    }

    match firebase.access_token().await {
        Ok(_) => console.info("Google accepted the credentials."),
        Err(error) => {
            console.error(format!("Google refused the credentials: {error}"));

            return Ok(1);
        }
    }

    Ok(0)
}
