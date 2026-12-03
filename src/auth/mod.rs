//! Firebase Authentication: users, tokens, email links and sign-in.

mod sign_in;
mod tokens;
mod users;

use laravel::http::client::PendingRequest;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};

use crate::error::{FirebaseError, Result};
use crate::project::{Project, now, segment};

pub use sign_in::{IdpCredential, SignIn};
pub use tokens::DecodedToken;
pub use users::{
    CreateUser, DeleteUsersResult, ProviderInfo, UpdateUser, UserPage, UserQuery, UserRecord,
};

/// Firebase Authentication, from `Inject<Auth>` or [`Project::auth`].
#[derive(Clone)]
pub struct Auth {
    project: Project,
    tenant_id: Option<String>,
}

/// Where an email link leads once it's been used, and which app may open it.
///
/// Its fields are Firebase's `ActionCodeSettings`.
#[derive(Debug, Clone, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ActionCodeSettings {
    /// Where the link's page continues to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub continue_url: Option<String>,
    /// Whether your app handles the link, rather than Firebase's page. Sign-in links need it.
    pub can_handle_code_in_app: bool,
    /// The Android app that opens the link.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub android_package_name: Option<String>,
    /// The oldest version of the Android app that handles the link.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub android_minimum_version: Option<String>,
    /// Whether to offer to install the Android app.
    pub android_install_app: bool,
    /// The iOS app that opens the link.
    #[serde(rename = "iOSBundleId", skip_serializing_if = "Option::is_none")]
    pub ios_bundle_id: Option<String>,
}

/// What an email link does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmailLink {
    /// Verify the email address.
    Verification,
    /// Reset the password.
    PasswordReset,
    /// Sign in without a password.
    SignIn,
}

impl Auth {
    pub(crate) fn new(project: Project) -> Self {
        let tenant_id = project.config().auth_tenant_id.clone();

        Self { project, tenant_id }
    }

    /// The same service for an Identity Platform tenant.
    #[must_use]
    pub fn tenant(&self, id: impl Into<String>) -> Self {
        Self {
            project: self.project.clone(),
            tenant_id: Some(id.into()),
        }
    }

    fn emulator(&self) -> Option<&String> {
        self.project.config().emulators.auth.as_ref()
    }

    fn base(&self) -> String {
        let api = "identitytoolkit.googleapis.com/v1";

        match self.emulator() {
            Some(host) => format!("http://{host}/{api}"),
            None => format!("https://{api}"),
        }
    }

    /// The URL of a method on the project, or on the tenant, such as `/accounts:lookup`.
    async fn url(&self, method: &str) -> Result<String> {
        let mut url = format!(
            "{}/projects/{}",
            self.base(),
            segment(self.project.id().await?)?
        );

        if let Some(tenant) = &self.tenant_id {
            url.push_str("/tenants/");
            url.push_str(&segment(tenant)?);
        }

        Ok(url + method)
    }

    async fn send<T: DeserializeOwned>(&self, request: PendingRequest) -> Result<T> {
        self.project.json(request, self.emulator()).await
    }

    async fn call<T: DeserializeOwned>(&self, method: &str, body: Value) -> Result<T> {
        let url = self.url(method).await?;

        self.send(self.project.http().post(url).json(body)).await
    }

    /// Call one of the methods apps use too, which take the project in their body.
    async fn call_public<T: DeserializeOwned>(&self, method: &str, mut body: Value) -> Result<T> {
        body["targetProjectId"] = json!(self.project.id().await?);

        if let Some(tenant) = &self.tenant_id {
            body["tenantId"] = json!(tenant);
        }

        let url = format!("{}{method}", self.base());

        self.send(self.project.http().post(url).json(body)).await
    }

    /// Create an email link to send yourself, such as in a mailable of your own.
    pub async fn email_link(
        &self,
        link: EmailLink,
        email: &str,
        settings: Option<&ActionCodeSettings>,
    ) -> Result<String> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Link {
            oob_link: String,
        }

        let mut body = link_body(link, email, settings);
        body["returnOobLink"] = json!(true);

        let link: Link = self.call("/accounts:sendOobCode", body).await?;

        Ok(link.oob_link)
    }

    /// Have Firebase email the link, using the template from the Firebase console. `locale` is
    /// the template's language, such as `en`.
    pub async fn send_email_link(
        &self,
        link: EmailLink,
        email: &str,
        settings: Option<&ActionCodeSettings>,
        locale: Option<&str>,
    ) -> Result<()> {
        let url = self.url("/accounts:sendOobCode").await?;
        let mut request = self
            .project
            .http()
            .post(url)
            .json(link_body(link, email, settings));

        if let Some(locale) = locale {
            request = request.header("x-firebase-locale", locale);
        }

        self.send::<Value>(request).await?;

        Ok(())
    }

    /// Check a password reset code, returning the email address it belongs to.
    pub async fn verify_password_reset_code(&self, code: &str) -> Result<String> {
        self.reset_password(json!({ "oobCode": code })).await
    }

    /// Set a new password with a reset code, returning the user's email address.
    ///
    /// The user's other sessions stay signed in. End them with
    /// [`revoke_refresh_tokens`](Self::revoke_refresh_tokens).
    pub async fn confirm_password_reset(&self, code: &str, password: &str) -> Result<String> {
        self.reset_password(json!({ "oobCode": code, "newPassword": password }))
            .await
    }

    async fn reset_password(&self, body: Value) -> Result<String> {
        #[derive(Deserialize)]
        struct Reset {
            email: String,
        }

        let reset: Reset = self.call_public("/accounts:resetPassword", body).await?;

        Ok(reset.email)
    }

    /// Set the claims that a user's ID tokens carry, such as `{"admin": true}`, replacing any
    /// earlier ones. They reach the user with their next ID token.
    pub async fn set_custom_claims(&self, uid: &str, claims: Map<String, Value>) -> Result<()> {
        self.call::<Value>(
            "/accounts:update",
            json!({ "localId": uid, "customAttributes": Value::Object(claims).to_string() }),
        )
        .await?;

        Ok(())
    }

    /// End every session of a user. ID tokens they already have last up to an hour, unless you
    /// check them with [`verify_id_token_strict`](Self::verify_id_token_strict).
    pub async fn revoke_refresh_tokens(&self, uid: &str) -> Result<()> {
        self.call::<Value>(
            "/accounts:update",
            json!({ "localId": uid, "validSince": now().to_string() }),
        )
        .await?;

        Ok(())
    }
}

fn link_body(link: EmailLink, email: &str, settings: Option<&ActionCodeSettings>) -> Value {
    let mut body = json!(settings.cloned().unwrap_or_default());

    body["email"] = json!(email);
    body["requestType"] = json!(match link {
        EmailLink::Verification => "VERIFY_EMAIL",
        EmailLink::PasswordReset => "PASSWORD_RESET",
        EmailLink::SignIn => "EMAIL_SIGNIN",
    });

    body
}

fn check_uid(uid: &str) -> Result<()> {
    if uid.is_empty() || uid.chars().count() > 128 {
        return Err(FirebaseError::InvalidArgument(
            "a Firebase user ID holds 1 to 128 characters".to_owned(),
        ));
    }

    Ok(())
}
