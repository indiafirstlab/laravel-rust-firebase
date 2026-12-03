//! Cloud Firestore.
//!
//! Documents are read into, and written from, any Serde type. For values that JSON lacks, such as
//! timestamps, use [`as_timestamp`] in structs, and functions such as [`timestamp`] and
//! [`server_timestamp`] in `json!` data.
//!
//! The package uses Firestore's REST API, which has no realtime listeners.

mod query;
mod value;
mod write;

use laravel::http::client::PendingRequest;
use laravel::time::Timestamp;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::error::{FirebaseError, Result};
use crate::project::{Project, segments};

pub use query::{Direction, Operator, Query};
pub use value::{
    array_remove, array_union, as_timestamp, bytes, delete_field, geo_point, increment,
    server_timestamp, timestamp,
};
pub use write::{Transaction, WriteBatch};

/// Cloud Firestore, from `Inject<Firestore>` or [`Project::firestore`].
///
/// ```no_run
/// use firebase::Firestore;
/// use firebase::firestore::Operator;
/// use laravel::prelude::*;
/// use serde::{Deserialize, Serialize};
///
/// #[derive(Serialize, Deserialize)]
/// struct City {
///     name: String,
///     population: u64,
/// }
///
/// pub async fn index(firestore: Inject<Firestore>) -> laravel::Result<Json<Vec<City>>> {
///     let cities = firestore.collection("cities");
///     cities.document("pune").set(City { name: "Pune".into(), population: 7_000_000 }).await?;
///
///     let large = cities.filter("population", Operator::GreaterThan, 1_000_000).get().await?;
///     let large: firebase::Result<Vec<City>> = large.iter().map(|city| city.data()).collect();
///
///     Ok(Json(large?))
/// }
/// ```
#[derive(Clone)]
pub struct Firestore {
    project: Project,
}

/// A collection, such as `users`.
#[derive(Clone)]
pub struct Collection {
    firestore: Firestore,
    path: String,
}

/// A place for a document, such as `users/42`, whether or not it exists.
#[derive(Clone)]
pub struct DocumentReference {
    firestore: Firestore,
    path: String,
}

/// A document that was read.
#[derive(Debug, Clone)]
pub struct Document {
    /// Where it is, such as `users/42`.
    pub path: String,
    /// When it was created.
    pub created_at: Option<Timestamp>,
    /// When it was last changed.
    pub updated_at: Option<Timestamp>,
    fields: Map<String, Value>,
}

impl Document {
    /// The document's ID, such as `42`.
    pub fn id(&self) -> &str {
        self.path.rsplit('/').next().unwrap_or_default()
    }

    /// Read the document into a type of yours.
    pub fn data<T: DeserializeOwned>(&self) -> Result<T> {
        serde_json::from_value(Value::Object(self.fields.clone()))
            .map_err(|error| FirebaseError::Decode(format!("{}: {error}", self.path)))
    }

    /// The fields, as plain JSON.
    pub fn fields(&self) -> &Map<String, Value> {
        &self.fields
    }

    fn read(document: &Value) -> Result<Self> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Raw {
            name: String,
            #[serde(default)]
            fields: Value,
            create_time: Option<Timestamp>,
            update_time: Option<Timestamp>,
        }

        let raw =
            Raw::deserialize(document).map_err(|error| FirebaseError::Decode(error.to_string()))?;

        Ok(Self {
            path: raw
                .name
                .split_once("/documents/")
                .map_or(raw.name.as_str(), |(_, path)| path)
                .to_owned(),
            created_at: raw.create_time,
            updated_at: raw.update_time,
            fields: value::decode_fields(&raw.fields),
        })
    }
}

impl Firestore {
    pub(crate) fn new(project: Project) -> Self {
        Self { project }
    }

    /// A collection, such as `users` or `users/42/posts`.
    pub fn collection(&self, path: &str) -> Collection {
        Collection {
            firestore: self.clone(),
            path: path.trim_matches('/').to_owned(),
        }
    }

    /// A document, such as `users/42`.
    pub fn document(&self, path: &str) -> DocumentReference {
        DocumentReference {
            firestore: self.clone(),
            path: path.trim_matches('/').to_owned(),
        }
    }

    /// Query every collection with this ID, wherever it is.
    pub fn collection_group(&self, id: &str) -> Query {
        Query::new(self.clone(), "", id, true)
    }

    fn emulator(&self) -> Option<&String> {
        self.project.config().emulators.firestore.as_ref()
    }

    /// The name that every document's name starts with.
    async fn root(&self) -> Result<String> {
        let database = self
            .project
            .config()
            .firestore_database
            .as_deref()
            .unwrap_or("(default)");

        Ok(format!(
            "projects/{}/databases/{database}/documents",
            self.project.id().await?
        ))
    }

    /// The URL of the documents, or of a path or method after them.
    async fn url(&self, suffix: &str) -> Result<String> {
        let host = match self.emulator() {
            Some(host) => format!("http://{host}"),
            None => "https://firestore.googleapis.com".to_owned(),
        };

        Ok(format!("{host}/v1/{}{suffix}", self.root().await?))
    }

    async fn send(&self, request: PendingRequest) -> Result<Value> {
        self.project.json(request, self.emulator()).await
    }

    async fn call(&self, method: &str, body: Value) -> Result<Value> {
        let url = self.url(method).await?;

        self.send(self.project.http().post(url).json(body)).await
    }

    async fn find(&self, path: &str) -> Result<Option<Document>> {
        let url = self.url(&format!("/{}", document_path(path)?)).await?;

        match self.send(self.project.http().get(url)).await {
            Ok(document) => Document::read(&document).map(Some),
            Err(error) if error.is_not_found() => Ok(None),
            Err(error) => Err(error),
        }
    }
}

/// Encode a document's path, which has an even number of parts.
fn document_path(path: &str) -> Result<String> {
    if !path.split('/').count().is_multiple_of(2) {
        return Err(FirebaseError::InvalidArgument(format!(
            "`{path}` is a Firestore collection, not a document"
        )));
    }

    segments(path)
}

impl Collection {
    /// A document in the collection.
    pub fn document(&self, id: &str) -> DocumentReference {
        self.firestore.document(&format!("{}/{id}", self.path))
    }

    /// Add a document with a generated ID, and return where it is.
    pub async fn add(&self, data: impl Serialize) -> Result<DocumentReference> {
        let fields = value::Fields::read(data, value::Mode::Replace)?;

        // Creating a document can't transform fields, so a write does it instead...
        let document = self.document(&write::generate_id());
        document
            .firestore
            .batch()
            .push_create(&document, fields)
            .commit()
            .await?;

        Ok(document)
    }

    /// Query the collection.
    pub fn query(&self) -> Query {
        let (parent, id) = self.path.rsplit_once('/').unwrap_or(("", &self.path));

        Query::new(self.firestore.clone(), parent, id, false)
    }

    /// Query the documents whose field passes the test.
    pub fn filter(&self, field: &str, operator: Operator, value: impl Serialize) -> Query {
        self.query().filter(field, operator, value)
    }

    /// Read every document.
    pub async fn get(&self) -> Result<Vec<Document>> {
        self.query().get().await
    }
}

impl DocumentReference {
    /// Where the document is, such as `users/42`.
    pub fn path(&self) -> &str {
        &self.path
    }

    /// The document's ID, such as `42`.
    pub fn id(&self) -> &str {
        self.path.rsplit('/').next().unwrap_or_default()
    }

    /// A collection below the document.
    pub fn collection(&self, id: &str) -> Collection {
        self.firestore.collection(&format!("{}/{id}", self.path))
    }

    /// This document as a value, to store in another or to compare in a filter.
    pub async fn to_value(&self) -> Result<Value> {
        document_path(&self.path)?;

        Ok(value::reference(&format!(
            "{}/{}",
            self.firestore.root().await?,
            self.path
        )))
    }

    /// Read the document. `None` when it doesn't exist.
    pub async fn get(&self) -> Result<Option<Document>> {
        self.firestore.find(&self.path).await
    }

    /// Create the document, or replace all of it.
    pub async fn set(&self, data: impl Serialize) -> Result<()> {
        self.firestore.batch().set(self, data)?.commit().await
    }

    /// Create the document, or change only the fields in `data`.
    pub async fn merge(&self, data: impl Serialize) -> Result<()> {
        self.firestore.batch().merge(self, data)?.commit().await
    }

    /// Change fields of a document that exists. Keys may be paths, such as `address.city`.
    pub async fn update(&self, data: impl Serialize) -> Result<()> {
        self.firestore.batch().update(self, data)?.commit().await
    }

    /// Delete the document. Collections below it stay.
    pub async fn delete(&self) -> Result<()> {
        self.firestore.batch().delete(self)?.commit().await
    }
}

/// Encode the path of the document a collection is in, which is empty for a top-level one.
fn parent_path(path: &str) -> Result<String> {
    if path.is_empty() {
        Ok(String::new())
    } else {
        Ok(format!("/{}", document_path(path)?))
    }
}
