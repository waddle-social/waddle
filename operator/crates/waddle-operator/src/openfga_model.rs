//! The canonical Waddle OpenFGA authorization model and its content hash.
//!
//! `openfga/authorization-model.json` is the single source of the model the
//! operator writes into every tenant store. It is the JSON form of
//! `waddle-broker`'s `openfga_authorization_model_json()`; the server keeps
//! writing its own copy until it loads this file too (see the file's
//! contract in `operator/README.md`). The operator records the hash of the
//! model each tenant store holds and writes a new model whenever the hash of
//! this file differs, so a model change reaches existing tenants.

use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::error::OperatorError;

/// OpenFGA Modular Models require schema version `1.2` (matches `waddle-broker`).
pub const OPENFGA_SCHEMA_VERSION: &str = "1.2";

const AUTHORIZATION_MODEL_JSON: &str = include_str!("../openfga/authorization-model.json");

/// The canonical OpenFGA `schema 1.2` authorization model submitted during
/// `POST /stores/{store_id}/authorization-models`.
///
/// # Errors
/// Returns [`OperatorError::Serialization`] if the embedded model is not valid JSON.
pub fn waddle_authorization_model() -> Result<Value, OperatorError> {
    serde_json::from_str(AUTHORIZATION_MODEL_JSON)
        .map_err(|err| OperatorError::Serialization(format!("embedded OpenFGA model: {err}")))
}

/// Hex SHA-256 of the model's normalized JSON (see [`normalize_model`]).
#[must_use]
pub fn authorization_model_hash(model: &Value) -> String {
    let normalized = normalize_model(model);
    let bytes = serde_json::to_vec(&normalized).unwrap_or_default();
    hex::encode(Sha256::digest(bytes))
}

/// Whether two authorization models define the same types and relations,
/// ignoring the model `id` and the empty or null fields OpenFGA adds when it
/// returns a stored model (`conditions: {}`, `source_info: null`,
/// `module: ""`, metadata for computed relations, ...).
#[must_use]
pub fn same_authorization_model(a: &Value, b: &Value) -> bool {
    normalize_model(a) == normalize_model(b)
}

/// Strips the model `id` and every null, empty string, empty array or empty
/// object, except the `this: {}` direct-assignment userset, which carries
/// meaning while empty. Object keys stay sorted (`serde_json::Map` is a
/// `BTreeMap`), so equal models normalize to equal values.
fn normalize_model(model: &Value) -> Value {
    let mut normalized = normalize_value(model).unwrap_or(Value::Null);
    if let Some(obj) = normalized.as_object_mut() {
        obj.remove("id");
    }
    normalized
}

fn normalize_value(value: &Value) -> Option<Value> {
    match value {
        Value::Null => None,
        Value::String(s) if s.is_empty() => None,
        Value::Array(items) => {
            let kept: Vec<Value> = items.iter().filter_map(normalize_value).collect();
            (!kept.is_empty()).then_some(Value::Array(kept))
        }
        Value::Object(entries) => {
            let mut kept = Map::new();
            for (key, entry) in entries {
                if key == "this" && entry.as_object().is_some_and(Map::is_empty) {
                    kept.insert(key.clone(), Value::Object(Map::new()));
                } else if let Some(entry) = normalize_value(entry) {
                    kept.insert(key.clone(), entry);
                }
            }
            (!kept.is_empty()).then_some(Value::Object(kept))
        }
        other => Some(other.clone()),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn embedded_model_parses_and_has_the_expected_shape() {
        let model = waddle_authorization_model().expect("embedded model parses");
        assert_eq!(model["schema_version"], OPENFGA_SCHEMA_VERSION);
        let types: Vec<&str> = model["type_definitions"]
            .as_array()
            .expect("type_definitions")
            .iter()
            .filter_map(|t| t["type"].as_str())
            .collect();
        for expected in [
            "user",
            "server",
            "space",
            "channel",
            "message",
            "direct_message",
            "role",
            "extension",
            "tenant_credential",
            "user_credential",
            "installed_extension",
            "room_inference_policy",
        ] {
            assert!(types.contains(&expected), "missing OpenFGA type {expected}");
        }
        assert_eq!(authorization_model_hash(&model).len(), 64);
    }

    #[test]
    fn stored_models_compare_equal_despite_openfga_defaults() {
        let desired = json!({
            "schema_version": "1.2",
            "type_definitions": [
                { "type": "user", "metadata": { "module": "chat" } },
                {
                    "type": "space",
                    "relations": { "owner": { "this": {} }, "read": { "computedUserset": { "relation": "owner" } } },
                    "metadata": { "module": "chat", "relations": { "owner": { "directly_related_user_types": [{ "type": "user" }] } } }
                }
            ]
        });
        let stored = json!({
            "id": "01MODEL",
            "schema_version": "1.2",
            "conditions": {},
            "type_definitions": [
                { "type": "user", "relations": {}, "metadata": { "module": "chat", "relations": {}, "source_info": null } },
                {
                    "type": "space",
                    "relations": { "owner": { "this": {} }, "read": { "computedUserset": { "object": "", "relation": "owner" } } },
                    "metadata": {
                        "module": "chat",
                        "source_info": null,
                        "relations": {
                            "owner": { "directly_related_user_types": [{ "type": "user", "condition": "" }], "module": "", "source_info": null },
                            "read": { "directly_related_user_types": [], "module": "", "source_info": null }
                        }
                    }
                }
            ]
        });
        assert!(same_authorization_model(&desired, &stored));
        assert_eq!(
            authorization_model_hash(&desired),
            authorization_model_hash(&stored)
        );

        let mut changed = desired.clone();
        changed["type_definitions"][1]["relations"]["read"] = json!({ "this": {} });
        assert!(!same_authorization_model(&changed, &stored));

        let mut dropped = desired;
        if let Some(relations) = dropped["type_definitions"][1]["relations"].as_object_mut() {
            relations.remove("owner");
        }
        assert!(
            !same_authorization_model(&dropped, &stored),
            "a removed direct relation must not normalize away"
        );
    }
}
