//! Firebase App Check: requests that come from your own apps.

use laravel::time::ExactDuration;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::error::{FirebaseError, Result};
use crate::jwt::Unverified;
use crate::project::{Project, now, segment};

const KEYS: &str = "https://firebaseappcheck.googleapis.com/v1/jwks";
const ISSUER: &str = "https://firebaseappcheck.googleapis.com/";
const AUDIENCE: &str =
    "https://firebaseappcheck.googleapis.com/google.firebase.appcheck.v1.TokenExchangeService";

/// Firebase App Check, from `Inject<AppCheck>` or [`Project::app_check`].
#[derive(Clone)]
pub struct AppCheck {
    project: Project,
}

/// A token for an app to send with its requests.
#[derive(Clone, Serialize, Deserialize)]
pub struct AppCheckToken {
    /// The token.
    pub token: String,
    /// How long it lasts, such as `3600s`.
    pub ttl: String,
}

/// A verified App Check token.
#[derive(Debug, Clone)]
pub struct DecodedAppCheckToken {
    /// The app that sent it, such as `1:1234:android:abcd`.
    pub app_id: String,
    /// Every claim.
    pub claims: Map<String, Value>,
}

impl AppCheck {
    pub(crate) fn new(project: Project) -> Self {
        Self { project }
    }

    /// Create a token for an app that you've checked yourself. It lasts from 30 minutes to 7 days,
    /// or an hour by default.
    pub async fn create_token(
        &self,
        app_id: &str,
        lifetime: Option<ExactDuration>,
    ) -> Result<AppCheckToken> {
        let email = self.project.signer().await?;

        let mut claims = json!({
            "iss": email,
            "sub": email,
            "app_id": app_id,
            "aud": AUDIENCE,
            "iat": now(),
            "exp": now() + 300,
        });

        if let Some(lifetime) = lifetime {
            let seconds = lifetime.as_secs();

            if !(1_800..=604_800).contains(&seconds) {
                return Err(FirebaseError::InvalidArgument(
                    "an App Check token lasts from 30 minutes to 7 days".to_owned(),
                ));
            }

            claims["ttl"] = json!(format!("{seconds}s"));
        }

        let url = format!(
            "{ISSUER}v1/projects/{}/apps/{}:exchangeCustomToken",
            segment(self.project.id().await?)?,
            segment(app_id)?,
        );
        let body = json!({ "customToken": self.project.sign_token(&claims).await? });

        self.project
            .json(self.project.http().post(url).json(body), None)
            .await
    }

    /// Verify the token from a request's `X-Firebase-AppCheck` header.
    pub async fn verify_token(&self, token: &str) -> Result<DecodedAppCheckToken> {
        let token = Unverified::read(token)?;
        self.project.verify_signature(&token, KEYS).await?;

        let claims = token.claims;
        let text = |name: &str| claims.get(name).and_then(Value::as_str);
        let invalid = |reason: &str| Err(FirebaseError::InvalidToken(reason.to_owned()));
        let audience = json!(format!("projects/{}", self.project.id().await?));

        if !text("iss").is_some_and(|issuer| issuer.starts_with(ISSUER))
            || !claims
                .get("aud")
                .and_then(Value::as_array)
                .is_some_and(|audiences| audiences.contains(&audience))
        {
            return invalid("it's for another project or purpose");
        }

        if claims
            .get("exp")
            .and_then(Value::as_i64)
            .is_none_or(|expires| expires <= now())
        {
            return invalid("it has expired");
        }

        match text("sub") {
            Some(app_id) if !app_id.is_empty() => Ok(DecodedAppCheckToken {
                app_id: app_id.to_owned(),
                claims,
            }),
            _ => invalid("it has no app"),
        }
    }

    /// Verify a token that may only be used once, so a stolen one can't be replayed. It asks
    /// Firebase each time, so keep it for sensitive routes.
    pub async fn consume_token(&self, token: &str) -> Result<DecodedAppCheckToken> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Consumed {
            #[serde(default)]
            already_consumed: bool,
        }

        let decoded = self.verify_token(token).await?;
        let url = format!(
            "{ISSUER}v1beta/projects/{}:verifyAppCheckToken",
            segment(self.project.id().await?)?,
        );
        let body = json!({ "app_check_token": token });
        let consumed: Consumed = self
            .project
            .json(self.project.http().post(url).json(body), None)
            .await?;

        if consumed.already_consumed {
            return Err(FirebaseError::InvalidToken(
                "it was already used".to_owned(),
            ));
        }

        Ok(decoded)
    }
}
