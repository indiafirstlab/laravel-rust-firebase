//! Verifying and creating tokens.

use laravel::time::ExactDuration;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::{Auth, check_uid};
use crate::error::{FirebaseError, Result};
use crate::jwt::{self, Unverified};
use crate::project::now;

const ID_TOKEN_KEYS: &str =
    "https://www.googleapis.com/service_accounts/v1/jwk/securetoken@system.gserviceaccount.com";
const SESSION_COOKIE_KEYS: &str =
    "https://identitytoolkit.googleapis.com/v1/sessionCookiePublicKeys";
const CUSTOM_TOKEN_AUDIENCE: &str =
    "https://identitytoolkit.googleapis.com/google.identity.identitytoolkit.v1.IdentityToolkit";

/// How far ahead Google's clock may run.
const CLOCK_SKEW: i64 = 60;

/// Claims a custom token can't set, because Firebase sets them.
const RESERVED_CLAIMS: [&str; 15] = [
    "acr",
    "amr",
    "at_hash",
    "aud",
    "auth_time",
    "azp",
    "cnf",
    "c_hash",
    "exp",
    "firebase",
    "iat",
    "iss",
    "jti",
    "nbf",
    "nonce",
];

/// A verified ID token or session cookie.
#[derive(Debug, Clone)]
pub struct DecodedToken {
    /// The user's ID.
    pub uid: String,
    /// Every claim, including your [custom ones](Auth::set_custom_claims).
    pub claims: Map<String, Value>,
}

impl DecodedToken {
    /// A claim, such as `admin`.
    pub fn claim(&self, name: &str) -> Option<&Value> {
        self.claims.get(name)
    }

    /// The email address. Check [`email_verified`](Self::email_verified) before trusting it.
    pub fn email(&self) -> Option<&str> {
        self.claim("email")?.as_str()
    }

    /// Whether the email address is verified.
    pub fn email_verified(&self) -> bool {
        self.claim("email_verified") == Some(&Value::Bool(true))
    }

    /// How the user signed in, such as `google.com` or `password`.
    pub fn sign_in_provider(&self) -> Option<&str> {
        self.claim("firebase")?["sign_in_provider"].as_str()
    }

    /// The user's tenant.
    pub fn tenant_id(&self) -> Option<&str> {
        self.claim("firebase")?["tenant"].as_str()
    }

    /// When the user signed in, in seconds since 1970.
    pub fn auth_time(&self) -> i64 {
        self.claim("auth_time")
            .and_then(Value::as_i64)
            .unwrap_or_default()
    }
}

impl Auth {
    /// Verify the ID token an app sends with its requests.
    pub async fn verify_id_token(&self, token: &str) -> Result<DecodedToken> {
        self.verify(token, "https://securetoken.google.com", ID_TOKEN_KEYS)
            .await
    }

    /// Verify an ID token, and ask Firebase whether it was revoked or its user was disabled.
    pub async fn verify_id_token_strict(&self, token: &str) -> Result<DecodedToken> {
        let token = self.verify_id_token(token).await?;

        self.check_revoked(token).await
    }

    /// Verify a session cookie from [`create_session_cookie`](Self::create_session_cookie).
    pub async fn verify_session_cookie(&self, cookie: &str) -> Result<DecodedToken> {
        self.verify(
            cookie,
            "https://session.firebase.google.com",
            SESSION_COOKIE_KEYS,
        )
        .await
    }

    /// Verify a session cookie, and ask Firebase whether it was revoked or its user was disabled.
    pub async fn verify_session_cookie_strict(&self, cookie: &str) -> Result<DecodedToken> {
        let token = self.verify_session_cookie(cookie).await?;

        self.check_revoked(token).await
    }

    async fn verify(&self, token: &str, issuer: &str, keys: &'static str) -> Result<DecodedToken> {
        let token = Unverified::read(token)?;

        // The emulator doesn't sign its tokens...
        if self.emulator().is_none() {
            self.project.verify_signature(&token, keys).await?;
        }

        let claims = token.claims;
        let project = self.project.id().await?;
        let time = |name: &str| claims.get(name).and_then(Value::as_i64);
        let invalid = |reason: &str| Err(FirebaseError::InvalidToken(reason.to_owned()));

        if claims.get("iss") != Some(&json!(format!("{issuer}/{project}")))
            || claims.get("aud") != Some(&json!(project))
        {
            return invalid("it's for another project or purpose");
        }

        if time("exp").is_none_or(|expires| expires <= now()) {
            return invalid("it has expired");
        }

        if ["iat", "auth_time"]
            .iter()
            .any(|name| time(name).is_none_or(|time| time > now() + CLOCK_SKEW))
        {
            return invalid("it's from the future");
        }

        let Some(uid) = claims
            .get("sub")
            .and_then(Value::as_str)
            .filter(|uid| !uid.is_empty())
        else {
            return invalid("it has no user");
        };

        let token = DecodedToken {
            uid: uid.to_owned(),
            claims: claims.clone(),
        };

        if self.tenant_id.is_some() && token.tenant_id() != self.tenant_id.as_deref() {
            return invalid("it's for another tenant");
        }

        Ok(token)
    }

    async fn check_revoked(&self, token: DecodedToken) -> Result<DecodedToken> {
        let user = self.get_user(&token.uid).await?;

        let reason = match user {
            None => "its user was deleted",
            Some(user) if user.disabled => "its user is disabled",
            Some(user)
                if user
                    .tokens_valid_after
                    .is_some_and(|time| token.auth_time() < time.as_second()) =>
            {
                "it was revoked"
            }
            Some(_) => return Ok(token),
        };

        Err(FirebaseError::InvalidToken(reason.to_owned()))
    }

    /// Create a token that an app signs in with as this user, carrying extra claims if any.
    pub async fn create_custom_token(
        &self,
        uid: &str,
        claims: Map<String, Value>,
    ) -> Result<String> {
        check_uid(uid)?;

        if let Some(name) = RESERVED_CLAIMS
            .iter()
            .find(|name| claims.contains_key(**name))
        {
            return Err(FirebaseError::InvalidArgument(format!(
                "`{name}` is a claim Firebase sets itself"
            )));
        }

        // The emulator takes unsigned tokens, so it needs no service account...
        let email = match self.emulator() {
            Some(_) => "firebase-auth-emulator@example.com",
            None => self.project.signer().await?,
        };

        let mut payload = json!({
            "iss": email,
            "sub": email,
            "aud": CUSTOM_TOKEN_AUDIENCE,
            "iat": now(),
            "exp": now() + 3600,
            "uid": uid,
        });

        if let Some(tenant) = &self.tenant_id {
            payload["tenant_id"] = json!(tenant);
        }

        if !claims.is_empty() {
            payload["claims"] = Value::Object(claims);
        }

        match self.emulator() {
            Some(_) => Ok(jwt::signing_input("none", &payload) + "."),
            None => self.project.sign_token(&payload).await,
        }
    }

    /// Exchange an ID token for a session cookie that lasts from 5 minutes to 2 weeks, such as
    /// `5.days()`.
    pub async fn create_session_cookie(
        &self,
        id_token: &str,
        lifetime: impl Into<ExactDuration>,
    ) -> Result<String> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Cookie {
            session_cookie: String,
        }

        let lifetime = lifetime.into();
        let seconds = lifetime.as_secs();

        if !(300..=1_209_600).contains(&seconds) {
            return Err(FirebaseError::InvalidArgument(
                "a Firebase session cookie lasts from 5 minutes to 2 weeks".to_owned(),
            ));
        }

        let cookie: Cookie = self
            .call(
                ":createSessionCookie",
                json!({ "idToken": id_token, "validDuration": seconds.to_string() }),
            )
            .await?;

        Ok(cookie.session_cookie)
    }
}
