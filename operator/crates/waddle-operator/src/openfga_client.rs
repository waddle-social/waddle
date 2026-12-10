use http::header::{AUTHORIZATION, CONTENT_TYPE};
use http::{Method, Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper_rustls::HttpsConnectorBuilder;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::client::legacy::Client as HyperClient;
use hyper_util::rt::TokioExecutor;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::error::OperatorError;
use crate::openfga_model::same_authorization_model;

const MAX_STORE_LIST_PAGES: usize = 20;

/// HTTP client for idempotent OpenFGA tenant store and authorization-model provisioning.
#[derive(Clone)]
pub struct OpenFgaClient {
    base_url: String,
    bearer_token: Option<String>,
    http: HyperClient<hyper_rustls::HttpsConnector<HttpConnector>, Full<Bytes>>,
}

#[derive(Debug, Deserialize)]
struct ListStoresResponse {
    #[serde(default)]
    stores: Vec<StoreSummary>,
    #[serde(default)]
    continuation_token: String,
}

#[derive(Debug, Deserialize)]
struct StoreSummary {
    id: String,
    name: String,
}

#[derive(Debug, Deserialize)]
struct CreateStoreResponse {
    id: String,
}

#[derive(Debug, Deserialize)]
struct ListModelsResponse {
    #[serde(default)]
    authorization_models: Vec<Value>,
}

#[derive(Debug, Deserialize)]
struct WriteModelResponse {
    authorization_model_id: String,
}

impl OpenFgaClient {
    /// Creates a new OpenFGA HTTP/HTTPS client targeting `base_url`.
    ///
    /// # Errors
    /// Returns [`OperatorError::OpenFga`] if `base_url` is empty or TLS roots cannot be loaded.
    pub fn new(
        base_url: impl Into<String>,
        bearer_token: Option<String>,
    ) -> Result<Self, OperatorError> {
        let trimmed = base_url.into().trim_end_matches('/').to_owned();
        if trimmed.is_empty() {
            return Err(OperatorError::OpenFga {
                context: "initialize OpenFGA client",
                detail: "OpenFGA base URL must not be empty".to_owned(),
            });
        }

        let https = HttpsConnectorBuilder::new()
            .with_native_roots()
            .map_err(|err| OperatorError::OpenFga {
                context: "load native TLS roots",
                detail: err.to_string(),
            })?
            .https_or_http()
            .enable_http1()
            .build();

        let http = HyperClient::builder(TokioExecutor::new()).build(https);
        Ok(Self {
            base_url: trimmed,
            bearer_token,
            http,
        })
    }

    /// Idempotently ensures an OpenFGA store named `store_name` exists, returning its `store_id`.
    ///
    /// Lists existing stores via `GET /stores` first; if a store with exact name `store_name`
    /// already exists, returns its ID without creating a duplicate. Otherwise creates it via
    /// `POST /stores`.
    ///
    /// # Errors
    /// Returns [`OperatorError::OpenFga`] on network, HTTP, or response decoding failures.
    pub async fn ensure_store(&self, store_name: &str) -> Result<String, OperatorError> {
        if let Some(existing_id) = self.find_store_by_name(store_name).await? {
            return Ok(existing_id);
        }

        let url = format!("{}/stores", self.base_url);
        let body = serde_json::to_vec(&json!({ "name": store_name }))
            .map_err(|err| OperatorError::Serialization(err.to_string()))?;
        let resp_bytes = self
            .send_json(Method::POST, &url, Some(body), "create OpenFGA store")
            .await?;
        let created: CreateStoreResponse =
            serde_json::from_slice(&resp_bytes).map_err(|err| OperatorError::OpenFga {
                context: "decode create store response",
                detail: err.to_string(),
            })?;
        if created.id.trim().is_empty() {
            return Err(OperatorError::OpenFga {
                context: "create OpenFGA store",
                detail: "OpenFGA returned empty store id".to_owned(),
            });
        }
        Ok(created.id)
    }

    /// Ensures the latest authorization model in `store_id` is `desired`, returning its ID.
    ///
    /// Reuses the store's latest model when it defines the same types and relations as
    /// `desired` (so the operator and the server converge on one model ID), and writes
    /// `desired` as a new model otherwise. OpenFGA models are immutable: writing a new
    /// one is how the model of an existing store is upgraded.
    ///
    /// # Errors
    /// Returns [`OperatorError::OpenFga`] on network, HTTP, or response decoding failures.
    pub async fn ensure_authorization_model(
        &self,
        store_id: &str,
        desired: &Value,
    ) -> Result<String, OperatorError> {
        if let Some((id, model)) = self.latest_authorization_model(store_id).await? {
            if same_authorization_model(&model, desired) {
                return Ok(id);
            }
        }
        self.write_authorization_model(store_id, desired).await
    }

    /// Writes `model` into `store_id` via `POST /stores/{store_id}/authorization-models`
    /// and returns the new immutable `authorization_model_id`.
    ///
    /// # Errors
    /// Returns [`OperatorError::OpenFga`] on network, HTTP, or response decoding failures.
    pub async fn write_authorization_model(
        &self,
        store_id: &str,
        model: &Value,
    ) -> Result<String, OperatorError> {
        let url = format!("{}/stores/{store_id}/authorization-models", self.base_url);
        let body = serde_json::to_vec(model)
            .map_err(|err| OperatorError::Serialization(err.to_string()))?;
        let resp_bytes = self
            .send_json(
                Method::POST,
                &url,
                Some(body),
                "write OpenFGA authorization model",
            )
            .await?;
        let written: WriteModelResponse =
            serde_json::from_slice(&resp_bytes).map_err(|err| OperatorError::OpenFga {
                context: "decode write authorization model response",
                detail: err.to_string(),
            })?;
        if written.authorization_model_id.trim().is_empty() {
            return Err(OperatorError::OpenFga {
                context: "write OpenFGA authorization model",
                detail: "OpenFGA returned empty authorization_model_id".to_owned(),
            });
        }
        Ok(written.authorization_model_id)
    }

    /// Deletes the store `store_id` (`DELETE /stores/{store_id}`). A store that no longer
    /// exists counts as deleted.
    ///
    /// # Errors
    /// Returns [`OperatorError::OpenFga`] on network or unexpected HTTP failures.
    pub async fn delete_store(&self, store_id: &str) -> Result<(), OperatorError> {
        let url = format!("{}/stores/{store_id}", self.base_url);
        let (status, body) = self
            .send(Method::DELETE, &url, None, "delete OpenFGA store")
            .await?;
        if status.is_success() || status == StatusCode::NOT_FOUND {
            return Ok(());
        }
        Err(http_error("delete OpenFGA store", status, &body))
    }

    /// The newest authorization model in `store_id` as `(id, model)`, if any.
    async fn latest_authorization_model(
        &self,
        store_id: &str,
    ) -> Result<Option<(String, Value)>, OperatorError> {
        let url = format!(
            "{}/stores/{store_id}/authorization-models?page_size=1",
            self.base_url
        );
        let resp_bytes = self
            .send_json(Method::GET, &url, None, "list OpenFGA authorization models")
            .await?;
        let listed: ListModelsResponse =
            serde_json::from_slice(&resp_bytes).map_err(|err| OperatorError::OpenFga {
                context: "decode list authorization models response",
                detail: err.to_string(),
            })?;
        Ok(listed.authorization_models.into_iter().find_map(|model| {
            let id = model.get("id").and_then(Value::as_str)?.trim().to_owned();
            (!id.is_empty()).then_some((id, model))
        }))
    }

    async fn find_store_by_name(&self, store_name: &str) -> Result<Option<String>, OperatorError> {
        let mut token: Option<String> = None;
        for _ in 0..MAX_STORE_LIST_PAGES {
            let url = match &token {
                Some(tok) => format!("{}/stores?continuation_token={tok}", self.base_url),
                None => format!("{}/stores", self.base_url),
            };
            let resp_bytes = self
                .send_json(Method::GET, &url, None, "list OpenFGA stores")
                .await?;
            let page: ListStoresResponse =
                serde_json::from_slice(&resp_bytes).map_err(|err| OperatorError::OpenFga {
                    context: "decode list stores response",
                    detail: err.to_string(),
                })?;
            if let Some(found) = page.stores.into_iter().find(|s| s.name == store_name) {
                return Ok(Some(found.id));
            }
            if page.continuation_token.trim().is_empty() {
                break;
            }
            token = Some(page.continuation_token);
        }
        Ok(None)
    }

    async fn send_json(
        &self,
        method: Method,
        url: &str,
        body: Option<Vec<u8>>,
        context: &'static str,
    ) -> Result<Bytes, OperatorError> {
        let (status, collected) = self.send(method, url, body, context).await?;
        if !matches!(status, StatusCode::OK | StatusCode::CREATED) {
            return Err(http_error(context, status, &collected));
        }
        Ok(collected)
    }

    async fn send(
        &self,
        method: Method,
        url: &str,
        body: Option<Vec<u8>>,
        context: &'static str,
    ) -> Result<(StatusCode, Bytes), OperatorError> {
        let mut req_builder = Request::builder().method(method).uri(url);
        if body.is_some() {
            req_builder = req_builder.header(CONTENT_TYPE, "application/json");
        }
        if let Some(token) = &self.bearer_token {
            req_builder = req_builder.header(AUTHORIZATION, format!("Bearer {token}"));
        }
        let payload = body.map_or_else(Bytes::new, Bytes::from);
        let req = req_builder
            .body(Full::new(payload))
            .map_err(|err| OperatorError::OpenFga {
                context,
                detail: err.to_string(),
            })?;

        let resp = self
            .http
            .request(req)
            .await
            .map_err(|err| OperatorError::OpenFga {
                context,
                detail: err.to_string(),
            })?;
        let status = resp.status();
        let collected = resp
            .into_body()
            .collect()
            .await
            .map_err(|err| OperatorError::OpenFga {
                context,
                detail: err.to_string(),
            })?
            .to_bytes();
        Ok((status, collected))
    }
}

fn http_error(context: &'static str, status: StatusCode, body: &[u8]) -> OperatorError {
    let preview = String::from_utf8_lossy(body);
    let truncated: String = preview.chars().take(256).collect();
    OperatorError::OpenFga {
        context,
        detail: format!("HTTP {}: {truncated}", status.as_u16()),
    }
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;
    use std::sync::{Arc, Mutex};

    use axum::extract::{Path, State};
    use axum::http::HeaderMap;
    use axum::routing::{delete, get};
    use axum::{Json, Router};
    use tokio::net::TcpListener;

    use super::*;
    use crate::openfga_model::waddle_authorization_model;

    #[derive(Default)]
    struct MockOpenFgaState {
        expected_token: Option<String>,
        stores: Vec<(String, String)>,
        created_count: usize,
        models_written: Vec<(String, String, Value)>,
    }

    async fn handle_list_stores(
        State(state): State<Arc<Mutex<MockOpenFgaState>>>,
        headers: HeaderMap,
    ) -> (StatusCode, Json<Value>) {
        let g = state.lock().expect("lock");
        if let Some(expected) = &g.expected_token {
            let actual = headers
                .get(AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            if actual != format!("Bearer {expected}") {
                return (
                    StatusCode::UNAUTHORIZED,
                    Json(json!({ "code": "unauthenticated" })),
                );
            }
        }
        let stores: Vec<Value> = g
            .stores
            .iter()
            .map(|(id, name)| json!({ "id": id, "name": name }))
            .collect();
        (
            StatusCode::OK,
            Json(json!({ "stores": stores, "continuation_token": "" })),
        )
    }

    async fn handle_create_store(
        State(state): State<Arc<Mutex<MockOpenFgaState>>>,
        headers: HeaderMap,
        Json(body): Json<Value>,
    ) -> (StatusCode, Json<Value>) {
        let mut g = state.lock().expect("lock");
        if let Some(expected) = &g.expected_token {
            let actual = headers
                .get(AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            if actual != format!("Bearer {expected}") {
                return (
                    StatusCode::UNAUTHORIZED,
                    Json(json!({ "code": "unauthenticated" })),
                );
            }
        }
        g.created_count += 1;
        let id = format!("01STORE{:04}", g.created_count);
        let name = body["name"].as_str().unwrap_or("").to_owned();
        g.stores.push((id.clone(), name.clone()));
        (StatusCode::CREATED, Json(json!({ "id": id, "name": name })))
    }

    async fn handle_list_models(
        State(state): State<Arc<Mutex<MockOpenFgaState>>>,
        Path(store_id): Path<String>,
    ) -> (StatusCode, Json<Value>) {
        let g = state.lock().expect("lock");
        let models: Vec<Value> = g
            .models_written
            .iter()
            .filter(|(sid, _, _)| sid == &store_id)
            .rev()
            .map(|(_, mid, body)| {
                let mut stored = body.clone();
                stored["id"] = json!(mid);
                stored["conditions"] = json!({});
                stored
            })
            .collect();
        (
            StatusCode::OK,
            Json(json!({ "authorization_models": models })),
        )
    }

    async fn handle_write_model(
        State(state): State<Arc<Mutex<MockOpenFgaState>>>,
        Path(store_id): Path<String>,
        Json(body): Json<Value>,
    ) -> (StatusCode, Json<Value>) {
        let mut g = state.lock().expect("lock");
        let model_id = format!("01MODEL{:04}", g.models_written.len() + 1);
        g.models_written.push((store_id, model_id.clone(), body));
        (
            StatusCode::CREATED,
            Json(json!({ "authorization_model_id": model_id })),
        )
    }

    async fn handle_delete_store(
        State(state): State<Arc<Mutex<MockOpenFgaState>>>,
        Path(store_id): Path<String>,
    ) -> StatusCode {
        let mut g = state.lock().expect("lock");
        let before = g.stores.len();
        g.stores.retain(|(id, _)| id != &store_id);
        if g.stores.len() == before {
            StatusCode::NOT_FOUND
        } else {
            StatusCode::NO_CONTENT
        }
    }

    #[tokio::test]
    async fn ensures_store_and_model_idempotently_with_full_schema_1_2() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let state = Arc::new(Mutex::new(MockOpenFgaState {
            expected_token: Some("test-preshared-key".to_owned()),
            ..MockOpenFgaState::default()
        }));

        let app = Router::new()
            .route("/stores", get(handle_list_stores).post(handle_create_store))
            .route(
                "/stores/{store_id}/authorization-models",
                get(handle_list_models).post(handle_write_model),
            )
            .route("/stores/{store_id}", delete(handle_delete_store))
            .with_state(Arc::clone(&state));
        let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = OpenFgaClient::new(
            format!("http://{addr}"),
            Some("test-preshared-key".to_owned()),
        )
        .expect("client");

        let first_id = client
            .ensure_store("waddle-tenant-waddle.social")
            .await
            .expect("create store");
        assert_eq!(first_id, "01STORE0001");

        let second_id = client
            .ensure_store("waddle-tenant-waddle.social")
            .await
            .expect("reuse store");
        assert_eq!(second_id, first_id);
        assert_eq!(state.lock().expect("lock").created_count, 1);

        let desired = waddle_authorization_model().expect("embedded model");
        let model_id = client
            .ensure_authorization_model(&first_id, &desired)
            .await
            .expect("write model");
        assert_eq!(model_id, "01MODEL0001");

        // Second call must reuse the existing model via GET without posting a duplicate.
        let reused_model_id = client
            .ensure_authorization_model(&first_id, &desired)
            .await
            .expect("reuse model");
        assert_eq!(reused_model_id, model_id);

        {
            let guard = state.lock().expect("lock");
            assert_eq!(guard.models_written.len(), 1);
            assert_eq!(guard.models_written[0].0, first_id);
            let model = &guard.models_written[0].2;
            assert_eq!(model["schema_version"].as_str(), Some("1.2"));
            let types = model["type_definitions"]
                .as_array()
                .expect("type_definitions");
            let find_type = |name: &str| {
                types
                    .iter()
                    .find(|t| t["type"].as_str() == Some(name))
                    .unwrap_or_else(|| panic!("missing OpenFGA type {name}"))
            };
            assert_eq!(
                find_type("server")["metadata"]["module"].as_str(),
                Some("chat")
            );
            assert!(find_type("server")["relations"]
                .get("create_space")
                .is_some());
            assert!(find_type("server")["relations"].get("create_muc").is_some());
            assert!(find_type("space")["relations"].get("view").is_some());
            assert!(find_type("space")["relations"]
                .get("manage_settings")
                .is_some());
            assert!(find_type("channel")["relations"].get("parent").is_some());
            assert!(find_type("channel")["relations"].get("view").is_some());
            assert!(find_type("channel")["relations"].get("moderate").is_some());
            assert!(find_type("message")["relations"].get("edit").is_some());
            assert!(find_type("message")["relations"].get("react").is_some());
            assert!(find_type("direct_message")["relations"]
                .get("send")
                .is_some());
            assert!(find_type("role")["relations"].get("assign").is_some());
            assert_eq!(
                find_type("tenant_credential")["metadata"]["module"].as_str(),
                Some("inference")
            );
        }

        // A changed canonical model is written as a new model and becomes the latest.
        let mut upgraded = desired.clone();
        upgraded["type_definitions"]
            .as_array_mut()
            .expect("type_definitions")
            .push(json!({ "type": "audit_log", "metadata": { "module": "chat" } }));
        let upgraded_id = client
            .ensure_authorization_model(&first_id, &upgraded)
            .await
            .expect("upgrade model");
        assert_eq!(upgraded_id, "01MODEL0002");
        assert_eq!(
            client
                .ensure_authorization_model(&first_id, &upgraded)
                .await
                .expect("reuse upgraded model"),
            upgraded_id
        );
        assert_eq!(state.lock().expect("lock").models_written.len(), 2);

        // Deleting a store is idempotent.
        client.delete_store(&first_id).await.expect("delete store");
        client
            .delete_store(&first_id)
            .await
            .expect("deleting a missing store succeeds");
        assert!(state.lock().expect("lock").stores.is_empty());

        let bad_client = OpenFgaClient::new(format!("http://{addr}"), Some("wrong-key".to_owned()))
            .expect("client");
        assert!(bad_client.ensure_store("waddle-tenant-x").await.is_err());
    }
}
