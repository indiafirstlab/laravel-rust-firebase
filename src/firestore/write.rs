//! Writes, alone, together or in a transaction.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use ring::rand::{SecureRandom, SystemRandom};
use serde::Serialize;
use serde_json::{Value, json};

use super::value::{Fields, Mode};
use super::{Document, DocumentReference, Firestore, Query, document_path};
use crate::error::{FirebaseError, Result};

/// How often a transaction runs when its documents keep changing.
const TRANSACTION_ATTEMPTS: u32 = 8;

/// Writes that happen together or not at all, from [`Firestore::batch`].
#[must_use = "a batch does nothing until you commit it"]
pub struct WriteBatch {
    firestore: Firestore,
    writes: Vec<Write>,
}

/// A write whose document doesn't have its full name yet.
#[derive(Clone)]
struct Write {
    path: String,
    /// `None` deletes the document.
    write: Option<Value>,
}

impl Write {
    fn save(document: &DocumentReference, fields: Fields, mode: Mode) -> Self {
        let mut write = json!({ "update": { "fields": fields.fields } });

        if mode != Mode::Replace {
            write["updateMask"] = json!({ "fieldPaths": fields.mask });
        }

        if !fields.transforms.is_empty() {
            write["updateTransforms"] = json!(fields.transforms);
        }

        if mode == Mode::Update {
            write["currentDocument"] = json!({ "exists": true });
        }

        Self {
            path: document.path.clone(),
            write: Some(write),
        }
    }

    fn new(document: &DocumentReference, data: impl Serialize, mode: Mode) -> Result<Self> {
        document_path(&document.path)?;

        Ok(Self::save(document, Fields::read(data, mode)?, mode))
    }

    fn delete(document: &DocumentReference) -> Result<Self> {
        document_path(&document.path)?;

        Ok(Self {
            path: document.path.clone(),
            write: None,
        })
    }
}

impl WriteBatch {
    /// Create a document, or replace all of it.
    pub fn set(self, document: &DocumentReference, data: impl Serialize) -> Result<Self> {
        Ok(self.push(Write::new(document, data, Mode::Replace)?))
    }

    /// Create a document, or change only the fields in `data`.
    pub fn merge(self, document: &DocumentReference, data: impl Serialize) -> Result<Self> {
        Ok(self.push(Write::new(document, data, Mode::Merge)?))
    }

    /// Change fields of a document that exists. Keys may be paths, such as `address.city`.
    pub fn update(self, document: &DocumentReference, data: impl Serialize) -> Result<Self> {
        Ok(self.push(Write::new(document, data, Mode::Update)?))
    }

    /// Delete a document.
    pub fn delete(self, document: &DocumentReference) -> Result<Self> {
        Ok(self.push(Write::delete(document)?))
    }

    pub(super) fn push_create(self, document: &DocumentReference, fields: Fields) -> Self {
        let mut write = Write::save(document, fields, Mode::Replace);

        if let Some(write) = &mut write.write {
            write["currentDocument"] = json!({ "exists": false });
        }

        self.push(write)
    }

    fn push(mut self, write: Write) -> Self {
        self.writes.push(write);
        self
    }

    /// Write everything.
    pub async fn commit(self) -> Result<()> {
        self.firestore.commit(self.writes, None).await
    }
}

/// Reads and writes that see the same data, from [`Firestore::transaction`].
#[derive(Clone)]
pub struct Transaction {
    firestore: Firestore,
    id: String,
    writes: Arc<Mutex<Vec<Write>>>,
}

impl Transaction {
    /// Read a document. Read everything before you write.
    pub async fn get(&self, document: &DocumentReference) -> Result<Option<Document>> {
        document_path(&document.path)?;

        // A plain read with a transaction hangs in the emulator, so read as Google's SDKs do...
        let name = format!("{}/{}", self.firestore.root().await?, document.path);
        let body = json!({ "documents": [name], "transaction": self.id });
        let results = self.firestore.call(":batchGet", body).await?;

        results
            .as_array()
            .into_iter()
            .flatten()
            .find_map(|result| result.get("found"))
            .map(Document::read)
            .transpose()
    }

    /// Read a query's documents.
    pub async fn query(&self, query: &Query) -> Result<Vec<Document>> {
        query.run(Some(&self.id)).await
    }

    /// Create a document, or replace all of it.
    pub fn set(&self, document: &DocumentReference, data: impl Serialize) -> Result<()> {
        self.push(Write::new(document, data, Mode::Replace)?);

        Ok(())
    }

    /// Create a document, or change only the fields in `data`.
    pub fn merge(&self, document: &DocumentReference, data: impl Serialize) -> Result<()> {
        self.push(Write::new(document, data, Mode::Merge)?);

        Ok(())
    }

    /// Change fields of a document that exists. Keys may be paths, such as `address.city`.
    pub fn update(&self, document: &DocumentReference, data: impl Serialize) -> Result<()> {
        self.push(Write::new(document, data, Mode::Update)?);

        Ok(())
    }

    /// Delete a document.
    pub fn delete(&self, document: &DocumentReference) -> Result<()> {
        self.push(Write::delete(document)?);

        Ok(())
    }

    fn push(&self, write: Write) {
        self.writes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(write);
    }

    fn take_writes(&self) -> Vec<Write> {
        std::mem::take(&mut *self.writes.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

impl Firestore {
    /// Start a batch of up to 500 writes that happen together.
    pub fn batch(&self) -> WriteBatch {
        WriteBatch {
            firestore: self.clone(),
            writes: Vec::new(),
        }
    }

    /// Read documents and write based on them. The writes happen once the callback succeeds, and
    /// not at all if it fails. It runs again when a document changed in the meantime, so it mustn't
    /// have other side effects.
    ///
    /// ```no_run
    /// # async fn example(firestore: firebase::Firestore) -> laravel::Result<()> {
    /// let account = firestore.document("accounts/42");
    ///
    /// firestore
    ///     .transaction(async |transaction| {
    ///         let found = transaction.get(&account).await?;
    ///         let balance = found.map_or(0, |account| {
    ///             account.fields()["balance"].as_i64().unwrap_or(0)
    ///         });
    ///
    ///         transaction.merge(&account, serde_json::json!({ "balance": balance - 100 }))?;
    ///
    ///         Ok(())
    ///     })
    ///     .await?;
    /// # Ok(()) }
    /// ```
    pub async fn transaction<T, F, Fut>(&self, mut callback: F) -> laravel::Result<T>
    where
        F: FnMut(Transaction) -> Fut,
        Fut: Future<Output = laravel::Result<T>>,
    {
        let mut attempt = 1;
        let mut options = json!({ "readWrite": {} });

        loop {
            let begun = self
                .call(":beginTransaction", json!({ "options": options }))
                .await?;
            let id = begun["transaction"].as_str().unwrap_or_default().to_owned();

            let transaction = Transaction {
                firestore: self.clone(),
                id: id.clone(),
                writes: Arc::default(),
            };

            let result = match callback(transaction.clone()).await {
                Ok(value) => self
                    .commit(transaction.take_writes(), Some(&id))
                    .await
                    .map(|()| value)
                    .map_err(laravel::Error::from),
                Err(error) => Err(error),
            };

            let error = match result {
                Ok(value) => return Ok(value),
                Err(error) => error,
            };

            // Let go of the documents now, rather than when the transaction times out...
            let _ = self.call(":rollback", json!({ "transaction": id })).await;

            let is_contended = error
                .downcast_ref::<FirebaseError>()
                .is_some_and(|error| error.code() == Some("ABORTED"));

            if !is_contended || attempt == TRANSACTION_ATTEMPTS {
                return Err(error);
            }

            tokio::time::sleep(backoff(attempt)).await;

            attempt += 1;
            options = json!({ "readWrite": { "retryTransaction": id } });
        }
    }

    async fn commit(&self, writes: Vec<Write>, transaction: Option<&str>) -> Result<()> {
        let root = self.root().await?;

        let writes: Vec<_> = writes
            .into_iter()
            .map(|Write { path, write }| {
                let name = format!("{root}/{path}");

                match write {
                    Some(mut write) => {
                        write["update"]["name"] = json!(name);
                        write
                    }
                    None => json!({ "delete": name }),
                }
            })
            .collect();

        let mut body = json!({ "writes": writes });

        if let Some(transaction) = transaction {
            body["transaction"] = json!(transaction);
        }

        self.call(":commit", body).await?;

        Ok(())
    }
}

/// A longer wait each time, and a random one, so that competing transactions don't meet again.
fn backoff(attempt: u32) -> Duration {
    Duration::from_millis(100 * 2u64.pow(attempt) * u64::from(random::<1>()[0]) / 255)
}

/// A document ID like the ones Firebase's own libraries generate.
pub(super) fn generate_id() -> String {
    const LETTERS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789AB";

    random::<20>()
        .iter()
        .map(|byte| char::from(LETTERS[usize::from(byte % 64)]))
        .collect()
}

fn random<const N: usize>() -> [u8; N] {
    let mut bytes = [0; N];
    SystemRandom::new()
        .fill(&mut bytes)
        .expect("the system has randomness");

    bytes
}
