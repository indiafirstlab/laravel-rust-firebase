//! Signing users in from the server.

use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::Auth;
use crate::error::Result;
use crate::project::percent_encode;

/// A signed-in user's tokens.
#[derive(Clone, Deserialize)]
pub struct SignIn {
    /// The ID token, which lasts an hour.
    #[serde(alias = "idToken")]
    pub id_token: String,
    /// Exchange it for a new ID token with [`Auth::sign_in_with_refresh_token`].
    #[serde(alias = "refreshToken")]
    pub refresh_token: String,
    /// Firebase's whole answer.
    #[serde(flatten)]
    pub data: Map<String, Value>,
}

/// A token from a provider such as Google.
#[derive(Clone, Copy)]
pub enum IdpCredential<'a> {
    /// An OAuth access token.
    AccessToken(&'a str),
    /// An OpenID Connect ID token.
    IdToken(&'a str),
    /// An ID token, and the nonce it was requested with, as Apple needs.
    IdTokenWithNonce(&'a str, &'a str),
    /// An OAuth 1.0 access token and its secret, as Twitter uses.
    AccessTokenWithSecret(&'a str, &'a str),
}

impl Auth {
    /// Sign in with an email address and password.
    pub async fn sign_in_with_password(&self, email: &str, password: &str) -> Result<SignIn> {
        self.sign_in(
            "/accounts:signInWithPassword",
            json!({ "email": email, "password": password }),
        )
        .await
    }

    /// Sign in with the code from a [sign-in link](super::EmailLink::SignIn).
    pub async fn sign_in_with_email_link(&self, email: &str, code: &str) -> Result<SignIn> {
        self.sign_in(
            "/accounts:signInWithEmailLink",
            json!({ "email": email, "oobCode": code }),
        )
        .await
    }

    /// Sign in with a [custom token](Auth::create_custom_token).
    pub async fn sign_in_with_custom_token(&self, token: &str) -> Result<SignIn> {
        self.sign_in("/accounts:signInWithCustomToken", json!({ "token": token }))
            .await
    }

    /// Create an anonymous user and sign them in.
    pub async fn sign_in_anonymously(&self) -> Result<SignIn> {
        self.sign_in("/accounts:signUp", json!({})).await
    }

    /// Sign in with a token from a provider, such as `google.com`. To add the provider to a user
    /// who's already signed in, pass their ID token as `link_to`.
    pub async fn sign_in_with_provider(
        &self,
        provider: &str,
        credential: IdpCredential<'_>,
        link_to: Option<&str>,
    ) -> Result<SignIn> {
        let mut fields = vec![("providerId", provider)];

        match credential {
            IdpCredential::AccessToken(token) => fields.push(("access_token", token)),
            IdpCredential::IdToken(token) => fields.push(("id_token", token)),
            IdpCredential::IdTokenWithNonce(token, nonce) => {
                fields.extend([("id_token", token), ("nonce", nonce)]);
            }
            IdpCredential::AccessTokenWithSecret(token, secret) => {
                fields.extend([("access_token", token), ("oauth_token_secret", secret)]);
            }
        }

        let post_body: Vec<_> = fields
            .into_iter()
            .map(|(name, value)| format!("{name}={}", percent_encode(value)))
            .collect();

        let mut body = json!({
            "postBody": post_body.join("&"),
            "requestUri": "http://localhost",
            "returnIdpCredential": true,
        });

        if let Some(id_token) = link_to {
            body["idToken"] = json!(id_token);
        }

        self.sign_in("/accounts:signInWithIdp", body).await
    }

    /// Exchange a refresh token for a new ID token.
    pub async fn sign_in_with_refresh_token(&self, refresh_token: &str) -> Result<SignIn> {
        let url = match self.emulator() {
            Some(host) => format!("http://{host}/securetoken.googleapis.com/v1/token?key=any"),
            None => "https://securetoken.googleapis.com/v1/token".to_owned(),
        };
        let form = [
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
        ];

        self.send(self.project.http().post(url).form(form)).await
    }

    async fn sign_in(&self, method: &str, mut body: Value) -> Result<SignIn> {
        body["returnSecureToken"] = json!(true);

        self.call_public(method, body).await
    }
}
