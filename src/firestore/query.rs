//! Queries.

use serde::Serialize;
use serde_json::{Value, json};

use super::{Document, Firestore, parent_path, value};
use crate::error::{FirebaseError, Result};

/// How a filter compares a field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operator {
    /// The field equals the value.
    Equal,
    /// The field differs from the value.
    NotEqual,
    /// The field is less than the value.
    LessThan,
    /// The field is at most the value.
    LessThanOrEqual,
    /// The field is greater than the value.
    GreaterThan,
    /// The field is at least the value.
    GreaterThanOrEqual,
    /// The field is an array with the value in it.
    ArrayContains,
    /// The field is an array with one of the values in it.
    ArrayContainsAny,
    /// The field is one of the values.
    In,
    /// The field is none of the values.
    NotIn,
}

impl Operator {
    fn name(self) -> &'static str {
        match self {
            Self::Equal => "EQUAL",
            Self::NotEqual => "NOT_EQUAL",
            Self::LessThan => "LESS_THAN",
            Self::LessThanOrEqual => "LESS_THAN_OR_EQUAL",
            Self::GreaterThan => "GREATER_THAN",
            Self::GreaterThanOrEqual => "GREATER_THAN_OR_EQUAL",
            Self::ArrayContains => "ARRAY_CONTAINS",
            Self::ArrayContainsAny => "ARRAY_CONTAINS_ANY",
            Self::In => "IN",
            Self::NotIn => "NOT_IN",
        }
    }
}

/// The order of a query's documents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    /// Smallest first.
    Ascending,
    /// Largest first.
    Descending,
}

/// A query. Firestore runs it when you [`get`](Self::get) or [`count`](Self::count).
#[derive(Clone)]
pub struct Query {
    firestore: Firestore,
    parent: String,
    filters: Vec<Value>,
    query: Value,
    /// The first value that couldn't be encoded, which running the query returns.
    invalid: Option<String>,
}

impl Query {
    pub(super) fn new(firestore: Firestore, parent: &str, id: &str, everywhere: bool) -> Self {
        Self {
            firestore,
            parent: parent.to_owned(),
            filters: Vec::new(),
            query: json!({ "from": [{ "collectionId": id, "allDescendants": everywhere }] }),
            // Firestore takes an empty ID to mean every collection...
            invalid: id
                .is_empty()
                .then(|| "a Firestore collection needs an ID".to_owned()),
        }
    }

    /// Only documents whose field passes the test. The field may be a path, such as `address.city`.
    pub fn filter(mut self, field: &str, operator: Operator, value: impl Serialize) -> Self {
        let field = json!({ "fieldPath": path(field) });
        let value = self.encode(value);
        let is_null = value.get("nullValue").is_some();

        // Firestore matches nothing when a field is compared with null...
        self.filters.push(match operator {
            Operator::Equal if is_null => {
                json!({ "unaryFilter": { "field": field, "op": "IS_NULL" } })
            }
            Operator::NotEqual if is_null => {
                json!({ "unaryFilter": { "field": field, "op": "IS_NOT_NULL" } })
            }
            _ => json!({
                "fieldFilter": { "field": field, "op": operator.name(), "value": value },
            }),
        });
        self
    }

    /// Order the documents by a field. Documents without it are left out.
    pub fn order_by(mut self, field: &str, direction: Direction) -> Self {
        let order = json!({
            "field": { "fieldPath": path(field) },
            "direction": match direction {
                Direction::Ascending => "ASCENDING",
                Direction::Descending => "DESCENDING",
            },
        });

        match &mut self.query["orderBy"] {
            Value::Array(orders) => orders.push(order),
            orders => *orders = json!([order]),
        }

        self
    }

    /// Return at most this many documents.
    pub fn limit(mut self, limit: u32) -> Self {
        self.query["limit"] = json!(limit);
        self
    }

    /// Skip this many documents. Firestore bills them, so prefer
    /// [`start_after`](Self::start_after).
    pub fn offset(mut self, offset: u32) -> Self {
        self.query["offset"] = json!(offset);
        self
    }

    /// Start at these values of the [`order_by`](Self::order_by) fields, such as `[18]`.
    pub fn start_at(self, values: impl Serialize) -> Self {
        self.cursor("startAt", values, true)
    }

    /// Start after these values, such as the last page's last ones.
    pub fn start_after(self, values: impl Serialize) -> Self {
        self.cursor("startAt", values, false)
    }

    /// End at these values.
    pub fn end_at(self, values: impl Serialize) -> Self {
        self.cursor("endAt", values, false)
    }

    /// End before these values.
    pub fn end_before(self, values: impl Serialize) -> Self {
        self.cursor("endAt", values, true)
    }

    fn cursor(mut self, name: &str, values: impl Serialize, before: bool) -> Self {
        let values = self.encode(values)["arrayValue"]["values"].take();

        if !values.is_array() {
            self.invalid.get_or_insert(
                "a Firestore cursor takes a list of values, such as `[18]`".to_owned(),
            );
        }

        self.query[name] = json!({ "values": values, "before": before });
        self
    }

    fn encode(&mut self, value: impl Serialize) -> Value {
        let encoded = serde_json::to_value(value)
            .map_err(|error| FirebaseError::InvalidArgument(error.to_string()))
            .and_then(value::encode);

        encoded.unwrap_or_else(|error| {
            self.invalid.get_or_insert(error.to_string());
            Value::Null
        })
    }

    fn build(&self) -> Result<Value> {
        if let Some(reason) = &self.invalid {
            return Err(FirebaseError::InvalidArgument(reason.clone()));
        }

        let mut query = self.query.clone();

        match self.filters.as_slice() {
            [] => {}
            [filter] => query["where"] = filter.clone(),
            filters => {
                query["where"] = json!({ "compositeFilter": { "op": "AND", "filters": filters } });
            }
        }

        Ok(query)
    }

    /// Read the documents.
    pub async fn get(&self) -> Result<Vec<Document>> {
        self.run(None).await
    }

    /// Read the first document.
    pub async fn first(&self) -> Result<Option<Document>> {
        Ok(self.clone().limit(1).get().await?.into_iter().next())
    }

    pub(super) async fn run(&self, transaction: Option<&str>) -> Result<Vec<Document>> {
        let mut body = json!({ "structuredQuery": self.build()? });

        if let Some(transaction) = transaction {
            body["transaction"] = json!(transaction);
        }

        let method = format!("{}:runQuery", parent_path(&self.parent)?);
        let results = self.firestore.call(&method, body).await?;

        results
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|result| result.get("document"))
            .map(Document::read)
            .collect()
    }

    /// Count the documents without reading them.
    pub async fn count(&self) -> Result<u64> {
        let body = json!({
            "structuredAggregationQuery": {
                "structuredQuery": self.build()?,
                "aggregations": [{ "alias": "count", "count": {} }],
            },
        });
        let method = format!("{}:runAggregationQuery", parent_path(&self.parent)?);
        let results = self.firestore.call(&method, body).await?;

        value::decode(&results[0]["result"]["aggregateFields"]["count"])
            .as_u64()
            .ok_or_else(|| FirebaseError::Decode("the count is missing".to_owned()))
    }
}

fn path(field: &str) -> String {
    value::field_path(&field.split('.').collect::<Vec<_>>())
}
