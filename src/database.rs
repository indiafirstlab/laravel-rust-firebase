//! The Realtime Database.

use laravel::http::Method;
use laravel::http::client::{PendingRequest, Response};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};

use crate::error::{FirebaseError, Result};
use crate::project::{Project, read, segments};

/// How often a transaction tries again when the value keeps changing.
const TRANSACTION_ATTEMPTS: usize = 25;

/// The Realtime Database, from `Inject<Database>` or [`Project::database`].
#[derive(Clone)]
pub struct Database {
    project: Project,
}

/// A place in the database, such as `posts/42`, and which of its children to read.
#[derive(Clone)]
pub struct Reference {
    database: Database,
    path: String,
    query: Vec<(&'static str, String)>,
}

impl Database {
    pub(crate) fn new(project: Project) -> Self {
        Self { project }
    }

    /// A place in the database, such as `posts/42`. An empty path is the whole database.
    ///
    /// Using a path with an empty part, such as `posts/`, returns an error.
    pub fn reference(&self, path: &str) -> Reference {
        Reference {
            database: self.clone(),
            path: path.to_owned(),
            query: Vec::new(),
        }
    }

    /// The security rules.
    pub async fn rules(&self) -> Result<Value> {
        read(
            &self
                .send(self.request(Method::GET, ".settings/rules")?)
                .await?,
        )
    }

    /// Replace the security rules, such as `json!({ "rules": { ".read": false } })`.
    pub async fn set_rules(&self, rules: &Value) -> Result<()> {
        self.send(self.request(Method::PUT, ".settings/rules")?.json(rules))
            .await?;

        Ok(())
    }

    fn emulator(&self) -> Option<&String> {
        self.project.config().emulators.database.as_ref()
    }

    fn request(&self, method: Method, path: &str) -> Result<PendingRequest> {
        let config = self.project.config();

        let url = config.database_url.as_deref().ok_or_else(|| {
            FirebaseError::NotConfigured(
                "set FIREBASE_DATABASE_URL to the URL in the Firebase console".to_owned(),
            )
        })?;

        let mut query = Map::new();

        let base = match self.emulator() {
            Some(host) => {
                let namespace = url
                    .trim_start_matches("https://")
                    .split('.')
                    .next()
                    .unwrap_or_default();
                query.insert("ns".to_owned(), json!(namespace));

                format!("http://{host}")
            }
            None => url.trim_end_matches('/').to_owned(),
        };

        if let Some(auth) = &config.database_auth_override {
            query.insert("auth_variable_override".to_owned(), json!(auth.to_string()));
        }

        let path = if path.is_empty() {
            String::new()
        } else {
            segments(path.strip_prefix('/').unwrap_or(path))?
        };

        Ok(self
            .project
            .http()
            .request(method, format!("{base}/{path}.json"))
            .query(query))
    }

    async fn send(&self, request: PendingRequest) -> Result<Response> {
        self.project.send(request, self.emulator()).await
    }
}

impl Reference {
    /// A place below this one, such as `comments/7`.
    pub fn child(&self, path: &str) -> Self {
        self.database.reference(&format!("{}/{path}", self.path))
    }

    /// The last part of the path, such as `42`.
    pub fn key(&self) -> &str {
        self.path.rsplit('/').next().unwrap_or_default()
    }

    /// Read the value. `None` when there's nothing here.
    pub async fn get<T: DeserializeOwned>(&self) -> Result<Option<T>> {
        let request = self.request(Method::GET)?.query(&self.query);

        read(&self.database.send(request).await?)
    }

    /// The keys of the children, without reading their values.
    pub async fn child_keys(&self) -> Result<Vec<String>> {
        let request = self.request(Method::GET)?.query([("shallow", "true")]);
        let children: Value = read(&self.database.send(request).await?)?;

        Ok(children
            .as_object()
            .map(|children| children.keys().cloned().collect())
            .unwrap_or_default())
    }

    /// Replace the value.
    pub async fn set(&self, value: impl Serialize) -> Result<()> {
        self.database
            .send(self.request(Method::PUT)?.json(value))
            .await?;

        Ok(())
    }

    /// Change some children, and keep the others. Keys may be paths, such as `author/name`.
    pub async fn update(&self, values: impl Serialize) -> Result<()> {
        self.database
            .send(self.request(Method::PATCH)?.json(values))
            .await?;

        Ok(())
    }

    /// Add a child with a generated key that sorts by time, and return where it is.
    pub async fn push(&self, value: impl Serialize) -> Result<Self> {
        let response = self
            .database
            .send(self.request(Method::POST)?.json(value))
            .await?;
        let pushed: Value = read(&response)?;

        match pushed["name"].as_str() {
            Some(key) => Ok(self.child(key)),
            None => Err(FirebaseError::Decode("the new child has no key".to_owned())),
        }
    }

    /// Delete the value, and everything below it.
    pub async fn remove(&self) -> Result<()> {
        self.database.send(self.request(Method::DELETE)?).await?;

        Ok(())
    }

    /// Change the value based on what it is now, and return the new one. `change` runs again when
    /// something else changed the value in the meantime, so it mustn't have side effects.
    ///
    /// ```no_run
    /// # async fn example(database: firebase::Database) -> firebase::Result<()> {
    /// let likes = database
    ///     .reference("posts/42/likes")
    ///     .transaction(|likes: Option<u64>| likes.unwrap_or(0) + 1)
    ///     .await?;
    /// # Ok(()) }
    /// ```
    pub async fn transaction<T: Serialize + DeserializeOwned>(
        &self,
        mut change: impl FnMut(Option<T>) -> T,
    ) -> Result<T> {
        let mut attempt = 1;

        loop {
            let request = self.request(Method::GET)?.header("x-firebase-etag", "true");
            let current = self.database.send(request).await?;
            let etag = current.header("etag").unwrap_or_default();

            let value = change(read(&current)?);
            let request = self
                .request(Method::PUT)?
                .header("if-match", etag)
                .json(&value);

            match self.database.send(request).await {
                Ok(_) => return Ok(value),
                Err(error)
                    if attempt < TRANSACTION_ATTEMPTS
                        && error.api().is_some_and(|error| error.status == 412) =>
                {
                    attempt += 1;
                }
                Err(error) => return Err(error),
            }
        }
    }

    /// Order the children by one of their fields, such as `age`, to limit or filter them. The
    /// field needs an `.indexOn` rule.
    ///
    /// Firebase picks the children in this order, but JSON objects have none, so sort the result.
    pub fn order_by_child(self, field: &str) -> Self {
        self.with("orderBy", field)
    }

    /// Order the children by key.
    pub fn order_by_key(self) -> Self {
        self.with("orderBy", "$key")
    }

    /// Order the children by value.
    pub fn order_by_value(self) -> Self {
        self.with("orderBy", "$value")
    }

    /// Only the first children.
    pub fn limit_to_first(self, count: u32) -> Self {
        self.with("limitToFirst", count)
    }

    /// Only the last children.
    pub fn limit_to_last(self, count: u32) -> Self {
        self.with("limitToLast", count)
    }

    /// Only children from this value on.
    pub fn start_at(self, value: impl Serialize) -> Self {
        self.with("startAt", value)
    }

    /// Only children up to this value.
    pub fn end_at(self, value: impl Serialize) -> Self {
        self.with("endAt", value)
    }

    /// Only children with this value.
    pub fn equal_to(self, value: impl Serialize) -> Self {
        self.with("equalTo", value)
    }

    fn with(mut self, name: &'static str, value: impl Serialize) -> Self {
        self.query.push((name, json!(value).to_string()));
        self
    }

    fn request(&self, method: Method) -> Result<PendingRequest> {
        self.database.request(method, &self.path)
    }
}
