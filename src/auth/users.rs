//! Managing users.

use laravel::time::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::{Auth, check_uid};
use crate::error::{FirebaseError, Result};

/// A Firebase user.
#[derive(Debug, Clone, Serialize)]
pub struct UserRecord {
    /// The user's ID.
    pub uid: String,
    /// The email address.
    pub email: Option<String>,
    /// Whether the email address is verified.
    pub email_verified: bool,
    /// The name to show.
    pub display_name: Option<String>,
    /// The phone number, such as `+919000090000`.
    pub phone_number: Option<String>,
    /// The photo's URL.
    pub photo_url: Option<String>,
    /// Whether the user is kept from signing in.
    pub disabled: bool,
    /// The tenant the user belongs to.
    pub tenant_id: Option<String>,
    /// The claims from [`Auth::set_custom_claims`].
    pub custom_claims: Map<String, Value>,
    /// The ways the user signs in.
    pub providers: Vec<ProviderInfo>,
    /// The second factors the user enrolled, as Firebase returns them.
    pub mfa: Vec<Value>,
    /// When the user was created.
    pub created_at: Option<Timestamp>,
    /// When the user last signed in.
    pub last_login_at: Option<Timestamp>,
    /// Tokens from before this time are revoked.
    pub tokens_valid_after: Option<Timestamp>,
}

/// A user's account with a sign-in provider.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all(deserialize = "camelCase"))]
pub struct ProviderInfo {
    /// The provider, such as `google.com` or `password`.
    pub provider_id: String,
    /// The user's ID with the provider.
    #[serde(rename(deserialize = "rawId"), default)]
    pub uid: String,
    /// The email address the provider knows.
    pub email: Option<String>,
    /// The name the provider knows.
    pub display_name: Option<String>,
    /// The phone number the provider knows.
    pub phone_number: Option<String>,
    /// The photo the provider knows.
    pub photo_url: Option<String>,
}

impl<'de> Deserialize<'de> for UserRecord {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Account {
            local_id: String,
            email: Option<String>,
            #[serde(default)]
            email_verified: bool,
            display_name: Option<String>,
            phone_number: Option<String>,
            photo_url: Option<String>,
            #[serde(default)]
            disabled: bool,
            tenant_id: Option<String>,
            custom_attributes: Option<String>,
            #[serde(default)]
            provider_user_info: Vec<ProviderInfo>,
            #[serde(default)]
            mfa_info: Vec<Value>,
            created_at: Option<String>,
            last_login_at: Option<String>,
            valid_since: Option<String>,
        }

        let account = Account::deserialize(deserializer)?;
        let millis = |text: Option<String>| Timestamp::from_millisecond(text?.parse().ok()?).ok();

        Ok(Self {
            uid: account.local_id,
            email: account.email,
            email_verified: account.email_verified,
            display_name: account.display_name,
            phone_number: account.phone_number,
            photo_url: account.photo_url,
            disabled: account.disabled,
            tenant_id: account.tenant_id,
            custom_claims: account
                .custom_attributes
                .and_then(|json| serde_json::from_str(&json).ok())
                .unwrap_or_default(),
            providers: account.provider_user_info,
            mfa: account.mfa_info,
            created_at: millis(account.created_at),
            last_login_at: millis(account.last_login_at),
            tokens_valid_after: account
                .valid_since
                .and_then(|text| Timestamp::from_second(text.parse().ok()?).ok()),
        })
    }
}

/// A page of users.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserPage {
    /// The users.
    #[serde(default)]
    pub users: Vec<UserRecord>,
    /// Pass it to [`Auth::list_users`] for the next page. `None` on the last page.
    #[serde(default)]
    pub next_page_token: Option<String>,
}

/// The users [`Auth::delete_users`] couldn't delete.
#[derive(Debug, Clone)]
pub struct DeleteUsersResult {
    /// Each user's ID, and why they couldn't be deleted.
    pub errors: Vec<(String, String)>,
}

/// A search for users.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UserQuery {
    #[serde(skip_serializing_if = "Option::is_none")]
    limit: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    offset: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sort_by: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    order: Option<&'static str>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    expression: Vec<Value>,
}

impl UserQuery {
    /// Every user.
    pub fn new() -> Self {
        Self::default()
    }

    /// Return at most this many users, up to 500.
    pub fn limit(mut self, limit: u32) -> Self {
        self.limit = Some(limit);
        self
    }

    /// Skip this many users.
    pub fn offset(mut self, offset: u32) -> Self {
        self.offset = Some(offset);
        self
    }

    /// Sort by `USER_ID`, `NAME`, `CREATED_AT`, `LAST_LOGIN_AT` or `USER_EMAIL`.
    pub fn sort_by(mut self, field: impl Into<String>) -> Self {
        self.sort_by = Some(field.into());
        self
    }

    /// Sort in descending order.
    pub fn descending(mut self) -> Self {
        self.order = Some("DESC");
        self
    }

    /// Only the user whose `email`, `phoneNumber` or `userId` is this value.
    pub fn filter(mut self, field: &str, value: &str) -> Self {
        self.expression = vec![json!({ field: value })];
        self
    }
}

macro_rules! user_fields {
    ($type:ident, $disabled:literal) => {
        impl $type {
            /// No settings yet.
            pub fn new() -> Self {
                Self::default()
            }

            fn with(mut self, key: &str, value: impl Into<Value>) -> Self {
                self.0.insert(key.to_owned(), value.into());
                self
            }

            /// Set the email address.
            pub fn email(self, email: impl Into<String>) -> Self {
                self.with("email", email.into())
            }

            /// Mark the email address as verified, or not.
            pub fn email_verified(self, verified: bool) -> Self {
                self.with("emailVerified", verified)
            }

            /// Set the password, of at least 6 characters.
            pub fn password(self, password: impl Into<String>) -> Self {
                self.with("password", password.into())
            }

            /// Set the name to show.
            pub fn display_name(self, name: impl Into<String>) -> Self {
                self.with("displayName", name.into())
            }

            /// Set the phone number, such as `+919000090000`.
            pub fn phone_number(self, number: impl Into<String>) -> Self {
                self.with("phoneNumber", number.into())
            }

            /// Set the photo's URL.
            pub fn photo_url(self, url: impl Into<String>) -> Self {
                self.with("photoUrl", url.into())
            }

            /// Keep the user from signing in, or let them again.
            pub fn disabled(self, disabled: bool) -> Self {
                self.with($disabled, disabled)
            }
        }
    };
}

/// A user to create.
#[derive(Clone, Default)]
pub struct CreateUser(Map<String, Value>);

user_fields!(CreateUser, "disabled");

impl CreateUser {
    /// Choose the user's ID. Firebase generates one otherwise.
    pub fn uid(self, uid: impl Into<String>) -> Self {
        self.with("localId", uid.into())
    }
}

/// Changes to a user. Anything you don't set stays as it is.
#[derive(Clone, Default)]
pub struct UpdateUser(Map<String, Value>);

user_fields!(UpdateUser, "disableUser");

impl UpdateUser {
    /// Remove the email address.
    pub fn remove_email(self) -> Self {
        self.push("deleteAttribute", "EMAIL")
    }

    /// Remove the name.
    pub fn remove_display_name(self) -> Self {
        self.push("deleteAttribute", "DISPLAY_NAME")
    }

    /// Remove the photo.
    pub fn remove_photo_url(self) -> Self {
        self.push("deleteAttribute", "PHOTO_URL")
    }

    /// Remove the phone number.
    pub fn remove_phone_number(self) -> Self {
        self.remove_provider("phone")
    }

    /// Stop the user from signing in with a provider, such as `google.com`.
    pub fn remove_provider(self, provider: &str) -> Self {
        self.push("deleteProvider", provider)
    }

    /// Remove every second factor.
    pub fn remove_mfa(self) -> Self {
        self.with("mfa", json!({ "enrollments": [] }))
    }

    fn push(mut self, key: &str, value: &str) -> Self {
        let list = self.0.entry(key).or_insert_with(|| json!([]));

        if let Value::Array(list) = list {
            list.push(json!(value));
        }

        self
    }
}

impl Auth {
    /// Find a user by ID.
    pub async fn get_user(&self, uid: &str) -> Result<Option<UserRecord>> {
        check_uid(uid)?;

        self.find(json!({ "localId": [uid] })).await
    }

    /// Find a user by email address.
    pub async fn get_user_by_email(&self, email: &str) -> Result<Option<UserRecord>> {
        self.find(json!({ "email": [email] })).await
    }

    /// Find a user by phone number, such as `+919000090000`.
    pub async fn get_user_by_phone_number(&self, number: &str) -> Result<Option<UserRecord>> {
        self.find(json!({ "phoneNumber": [number] })).await
    }

    /// Find a user by their ID with a provider, such as `google.com`.
    pub async fn get_user_by_provider(
        &self,
        provider: &str,
        uid: &str,
    ) -> Result<Option<UserRecord>> {
        self.find(json!({ "federatedUserId": [{ "providerId": provider, "rawId": uid }] }))
            .await
    }

    /// Find up to 100 users by ID. Users that don't exist are left out.
    pub async fn get_users<S: AsRef<str>>(&self, uids: &[S]) -> Result<Vec<UserRecord>> {
        let uids: Vec<_> = uids.iter().map(AsRef::as_ref).collect();

        self.lookup(json!({ "localId": uids })).await
    }

    async fn find(&self, body: Value) -> Result<Option<UserRecord>> {
        Ok(self.lookup(body).await?.into_iter().next())
    }

    async fn lookup(&self, body: Value) -> Result<Vec<UserRecord>> {
        let page: UserPage = self.call("/accounts:lookup", body).await?;

        Ok(page.users)
    }

    /// List up to 1,000 users at a time. Pass the last page's token for the next page.
    pub async fn list_users(&self, limit: u32, page_token: Option<&str>) -> Result<UserPage> {
        let url = self.url("/accounts:batchGet").await?;
        let query = json!({ "maxResults": limit, "nextPageToken": page_token });
        let page: UserPage = self.send(self.project.http().get(url).query(query)).await?;

        Ok(UserPage {
            next_page_token: page.next_page_token.filter(|token| !token.is_empty()),
            ..page
        })
    }

    /// Search for users.
    pub async fn query_users(&self, query: &UserQuery) -> Result<Vec<UserRecord>> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Found {
            #[serde(default)]
            user_info: Vec<UserRecord>,
        }

        let mut body = json!(query);
        body["returnUserInfo"] = json!(true);

        let found: Found = self.call("/accounts:query", body).await?;

        Ok(found.user_info)
    }

    /// Create a user.
    pub async fn create_user(&self, user: CreateUser) -> Result<UserRecord> {
        self.save("/accounts", Value::Object(user.0)).await
    }

    /// Change a user.
    pub async fn update_user(&self, uid: &str, changes: UpdateUser) -> Result<UserRecord> {
        check_uid(uid)?;

        let mut body = Value::Object(changes.0);
        body["localId"] = json!(uid);

        self.save("/accounts:update", body).await
    }

    async fn save(&self, method: &str, body: Value) -> Result<UserRecord> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Saved {
            local_id: String,
        }

        let Saved { local_id } = self.call(method, body).await?;

        self.get_user(&local_id).await?.ok_or_else(|| {
            FirebaseError::Decode(format!("the saved user `{local_id}` can't be found"))
        })
    }

    /// Delete a user.
    pub async fn delete_user(&self, uid: &str) -> Result<()> {
        check_uid(uid)?;
        self.call::<Value>("/accounts:delete", json!({ "localId": uid }))
            .await?;

        Ok(())
    }

    /// Delete up to 1,000 users. Unless `force` is set, Firebase only deletes disabled ones.
    pub async fn delete_users<S: AsRef<str>>(
        &self,
        uids: &[S],
        force: bool,
    ) -> Result<DeleteUsersResult> {
        #[derive(Deserialize)]
        struct Deleted {
            #[serde(default)]
            errors: Vec<Failure>,
        }

        #[derive(Deserialize)]
        struct Failure {
            #[serde(default)]
            index: usize,
            #[serde(default)]
            message: String,
        }

        let uids: Vec<_> = uids.iter().map(AsRef::as_ref).collect();
        let deleted: Deleted = self
            .call(
                "/accounts:batchDelete",
                json!({ "localIds": uids, "force": force }),
            )
            .await?;

        Ok(DeleteUsersResult {
            errors: deleted
                .errors
                .into_iter()
                .filter_map(|error| Some(((*uids.get(error.index)?).to_owned(), error.message)))
                .collect(),
        })
    }
}
