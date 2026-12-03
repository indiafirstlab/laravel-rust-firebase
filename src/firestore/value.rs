//! Converting between plain JSON and Firestore's typed values.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use laravel::time::Timestamp;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value, json};

use crate::error::{FirebaseError, Result};

/// Marks a value that plain JSON can't express. Firestore reserves names like it, so no document
/// has a field called this.
const TYPED: &str = "__typed__";
const TRANSFORM: &str = "__transform__";
const DELETE: &str = "__delete__";

/// A timestamp, for `json!` data and filters. In a struct, use [`as_timestamp`].
pub fn timestamp(time: Timestamp) -> Value {
    json!({ TYPED: { "timestampValue": time } })
}

/// Bytes. They're read back as Base64 text.
pub fn bytes(bytes: impl AsRef<[u8]>) -> Value {
    json!({ TYPED: { "bytesValue": STANDARD.encode(bytes) } })
}

/// A place on Earth. It's read back as `{"latitude": .., "longitude": ..}`.
pub fn geo_point(latitude: f64, longitude: f64) -> Value {
    json!({ TYPED: { "geoPointValue": { "latitude": latitude, "longitude": longitude } } })
}

pub(super) fn reference(name: &str) -> Value {
    json!({ TYPED: { "referenceValue": name } })
}

/// Set the field to the time Firestore writes it.
pub fn server_timestamp() -> Value {
    json!({ TRANSFORM: { "setToServerValue": "REQUEST_TIME" } })
}

/// Add to the field's number.
pub fn increment(amount: impl Into<serde_json::Number>) -> Value {
    json!({ TRANSFORM: { "increment": amount.into() } })
}

/// Add each value to the field's array, unless it's there already.
pub fn array_union(values: impl Serialize) -> Value {
    json!({ TRANSFORM: { "appendMissingElements": values } })
}

/// Remove each value from the field's array.
pub fn array_remove(values: impl Serialize) -> Value {
    json!({ TRANSFORM: { "removeAllFromArray": values } })
}

/// Delete the field, in an update or a merge.
pub fn delete_field() -> Value {
    json!({ DELETE: true })
}

/// Stores a struct's `Timestamp` or `Option<Timestamp>` field as a Firestore timestamp, rather than
/// text: `#[serde(with = "firebase::firestore::as_timestamp")]`.
///
/// Add `default` for an `Option` that some documents lack, as Serde needs with any `with`.
pub mod as_timestamp {
    use super::*;

    /// Serialize the field.
    pub fn serialize<T: Serialize, S: Serializer>(
        time: &T,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        match json!(time) {
            Value::Null => serializer.serialize_none(),
            time => json!({ TYPED: { "timestampValue": time } }).serialize(serializer),
        }
    }

    /// Deserialize the field.
    pub fn deserialize<'de, T: Deserialize<'de>, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<T, D::Error> {
        T::deserialize(deserializer)
    }
}

/// How to treat the data of a write.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Mode {
    /// Replace the whole document.
    Replace,
    /// Change only the fields in the data, however deep.
    Merge,
    /// Change the fields the data's keys name, which may be paths such as `address.city`.
    Update,
}

/// A document's fields, as a write sends them.
#[derive(Default)]
pub(super) struct Fields {
    pub fields: Map<String, Value>,
    /// The paths the write may change.
    pub mask: Vec<String>,
    pub transforms: Vec<Value>,
}

impl Fields {
    pub fn read(data: impl Serialize, mode: Mode) -> Result<Self> {
        let data = serde_json::to_value(data)
            .map_err(|error| FirebaseError::InvalidArgument(error.to_string()))?;

        let Value::Object(data) = data else {
            return Err(FirebaseError::InvalidArgument(
                "a Firestore document must be a struct or a map".to_owned(),
            ));
        };

        let mut this = Self::default();

        if mode != Mode::Update {
            this.fields = this.map(data, &[], mode == Mode::Merge)?;

            return Ok(this);
        }

        for (key, value) in data {
            let path: Vec<_> = key.split('.').map(str::to_owned).collect();

            if let Some(value) = this.field(value, &path, true, false)? {
                insert(&mut this.fields, &path, value);
            }
        }

        Ok(this)
    }

    fn map(
        &mut self,
        data: Map<String, Value>,
        parent: &[String],
        merge: bool,
    ) -> Result<Map<String, Value>> {
        let mut fields = Map::new();

        for (key, value) in data {
            let path = [parent, std::slice::from_ref(&key)].concat();

            if let Some(value) = self.field(value, &path, merge, merge)? {
                fields.insert(key, value);
            }
        }

        Ok(fields)
    }

    /// Convert a field, adding it to the mask if `masked`. When `merge` is set, a map's own fields
    /// go in the mask instead. `None` for a field that's deleted or transformed.
    fn field(
        &mut self,
        value: Value,
        path: &[String],
        masked: bool,
        merge: bool,
    ) -> Result<Option<Value>> {
        if let Some(transform) = value.get(TRANSFORM) {
            self.transforms.push(transform_field(transform, path)?);

            return Ok(None);
        }

        let is_nested_map =
            matches!(&value, Value::Object(map) if !map.is_empty() && !map.contains_key(TYPED));

        if masked && !(merge && is_nested_map && value.get(DELETE).is_none()) {
            self.mask.push(field_path(path));
        }

        if value.get(DELETE).is_some() {
            return Ok(None);
        }

        match value {
            Value::Object(map) if is_nested_map => {
                let fields = self.map(map, path, merge)?;

                Ok(Some(json!({ "mapValue": { "fields": fields } })))
            }
            value => encode(value).map(Some),
        }
    }
}

fn insert(fields: &mut Map<String, Value>, path: &[String], value: Value) {
    let [key, rest @ ..] = path else { return };

    if rest.is_empty() {
        fields.insert(key.clone(), value);

        return;
    }

    let parent = fields
        .entry(key.clone())
        .or_insert_with(|| json!({ "mapValue": { "fields": {} } }));

    if let Some(fields) = parent["mapValue"]["fields"].as_object_mut() {
        insert(fields, rest, value);
    }
}

fn transform_field(transform: &Value, path: &[String]) -> Result<Value> {
    let mut field = json!({ "fieldPath": field_path(path) });

    for (name, value) in transform.as_object().into_iter().flatten() {
        field[name] = match name.as_str() {
            "increment" => encode(value.clone())?,
            "appendMissingElements" | "removeAllFromArray" => {
                encode(value.clone())?["arrayValue"].take()
            }
            _ => value.clone(),
        };
    }

    Ok(field)
}

/// Write a field's path as Firestore expects, quoting names such as `first-name`.
pub(super) fn field_path<S: AsRef<str>>(path: &[S]) -> String {
    let quoted: Vec<_> = path
        .iter()
        .map(|name| {
            let name = name.as_ref();
            let is_simple = !name.starts_with(|c: char| c.is_ascii_digit())
                && !name.is_empty()
                && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');

            if is_simple {
                name.to_owned()
            } else {
                format!("`{}`", name.replace('\\', "\\\\").replace('`', "\\`"))
            }
        })
        .collect();

    quoted.join(".")
}

/// Convert plain JSON to a typed value.
pub(super) fn encode(value: Value) -> Result<Value> {
    Ok(match value {
        Value::Null => json!({ "nullValue": null }),
        Value::Bool(value) => json!({ "booleanValue": value }),
        Value::String(value) => json!({ "stringValue": value }),
        Value::Number(number) => match (number.as_i64(), number.is_u64()) {
            (Some(integer), _) => json!({ "integerValue": integer.to_string() }),
            (None, true) => {
                return Err(FirebaseError::InvalidArgument(format!(
                    "{number} is too large for Firestore"
                )));
            }
            (None, false) => json!({ "doubleValue": number }),
        },
        Value::Array(values) => {
            let values: Result<Vec<_>> = values.into_iter().map(encode).collect();

            json!({ "arrayValue": { "values": values? } })
        }
        Value::Object(mut map) => {
            if let Some(typed) = map.remove(TYPED) {
                return Ok(typed);
            }

            if map.contains_key(TRANSFORM) || map.contains_key(DELETE) {
                return Err(FirebaseError::InvalidArgument(
                    "Firestore can't change fields inside an array".to_owned(),
                ));
            }

            let fields: Result<Map<_, _>> = map
                .into_iter()
                .map(|(key, value)| Ok((key, encode(value)?)))
                .collect();

            json!({ "mapValue": { "fields": fields? } })
        }
    })
}

/// Convert a typed value to plain JSON.
pub(super) fn decode(value: &Value) -> Value {
    let Some((kind, value)) = value.as_object().and_then(|value| value.iter().next()) else {
        return Value::Null;
    };

    match kind.as_str() {
        "integerValue" => value
            .as_str()
            .and_then(|text| text.parse::<i64>().ok())
            .map_or_else(|| value.clone(), Value::from),
        "arrayValue" => value["values"]
            .as_array()
            .into_iter()
            .flatten()
            .map(decode)
            .collect(),
        "mapValue" => Value::Object(decode_fields(&value["fields"])),
        // Keep the path, such as `users/42`, which `Firestore::document` takes...
        "referenceValue" => value
            .as_str()
            .and_then(|name| name.split_once("/documents/"))
            .map_or_else(|| value.clone(), |(_, path)| json!(path)),
        _ => value.clone(),
    }
}

pub(super) fn decode_fields(fields: &Value) -> Map<String, Value> {
    fields
        .as_object()
        .into_iter()
        .flatten()
        .map(|(key, value)| (key.clone(), decode(value)))
        .collect()
}
