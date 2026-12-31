//! End-to-end reconciler integration tests against an in-process mock Kubernetes API server.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{OriginalUri, State};
use axum::http::{Method, StatusCode};
use axum::response::Response;
use axum::routing::get;
use axum::{Json, Router};
use base64::Engine;
use http::Request;
use kube::runtime::events::{Recorder, Reporter};
use kube::{Client, Config};
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tower::ServiceExt;
use waddle_operator::external_crds::{discover_capabilities, DiscoveredCapabilities};
use waddle_operator::health::{probe_router, HealthState};
use waddle_operator::leader_election::{LeaderConfig, LeaderGuard, LeadershipFence};
use waddle_operator::metrics::OperatorMetrics;
use waddle_operator::resources::ANNOTATION_SESSION_KEY_FINGERPRINT;
use waddle_operator::{
    reconcile_single, reconcile_tenant, ControllerContext, OperatorError, OperatorPolicy,
    TenantControllerContext, TENANT_FINALIZER,
};
use waddle_operator_crd::{
    TenantDnsRecordManagement, WaddleServer, WaddleServerPhase, WaddleTenant, WaddleTenantPhase,
};

#[derive(Default)]
struct MockClusterInner {
    cnpg_installed: bool,
    eso_installed: bool,
    stall_lease_puts: bool,
    resources: BTreeMap<String, Value>,
    gets: Vec<String>,
    mutations: Vec<(String, String)>,
    events: Vec<Value>,
    rv_counter: u64,
    conflict_secret_once: Option<(String, Value)>,
}

#[derive(Clone)]
struct MockCluster {
    inner: Arc<Mutex<MockClusterInner>>,
    base_uri: http::Uri,
}

impl MockCluster {
    async fn start() -> Self {
        let inner = Arc::new(Mutex::new(MockClusterInner {
            cnpg_installed: true,
            eso_installed: true,
            rv_counter: 1,
            ..MockClusterInner::default()
        }));

        let app = Router::new()
            .fallback(handle_k8s_request)
            .with_state(Arc::clone(&inner));
        let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
            .await
            .expect("bind loopback port");
        let addr = listener.local_addr().expect("local addr");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let base_uri = format!("http://{addr}")
            .parse::<http::Uri>()
            .expect("valid loopback uri");
        Self { inner, base_uri }
    }

    fn client(&self) -> Client {
        Client::try_from(Config::new(self.base_uri.clone())).expect("mock kube client")
    }

    fn set_crds_installed(&self, cnpg: bool, eso: bool) {
        let mut g = self.inner.lock().expect("lock");
        g.cnpg_installed = cnpg;
        g.eso_installed = eso;
    }

    fn put(&self, path: &str, value: Value) {
        self.inner
            .lock()
            .expect("lock")
            .resources
            .insert(path.to_owned(), value);
    }

    fn get(&self, path: &str) -> Option<Value> {
        self.inner
            .lock()
            .expect("lock")
            .resources
            .get(path)
            .cloned()
    }

    fn mutations(&self) -> Vec<(String, String)> {
        self.inner.lock().expect("lock").mutations.clone()
    }

    fn clear_mutations(&self) {
        self.inner.lock().expect("lock").mutations.clear();
    }

    fn gets(&self) -> Vec<String> {
        self.inner.lock().expect("lock").gets.clone()
    }

    fn clear_gets(&self) {
        self.inner.lock().expect("lock").gets.clear();
    }

    fn set_stall_lease_puts(&self, stall: bool) {
        self.inner.lock().expect("lock").stall_lease_puts = stall;
    }

    fn delete(&self, path: &str) {
        self.inner.lock().expect("lock").resources.remove(path);
    }

    fn events(&self) -> Vec<Value> {
        self.inner.lock().expect("lock").events.clone()
    }

    fn inject_secret_409_conflict(&self, secret_path: &str, existing_secret: Value) {
        let mut g = self.inner.lock().expect("lock");
        g.conflict_secret_once = Some((secret_path.to_owned(), existing_secret));
    }

    fn get_waddle(&self, ns: &str, name: &str) -> WaddleServer {
        let path = format!("/apis/waddle.social/v1alpha1/namespaces/{ns}/waddleservers/{name}");
        let val = self.get(&path).expect("WaddleServer must exist");
        serde_json::from_value(val).expect("valid WaddleServer JSON")
    }

    fn get_tenant(&self, ns: &str, name: &str) -> WaddleTenant {
        let path = format!("/apis/waddle.social/v1alpha1/namespaces/{ns}/waddletenants/{name}");
        let val = self.get(&path).expect("WaddleTenant must exist");
        serde_json::from_value(val).expect("valid WaddleTenant JSON")
    }
}

async fn handle_k8s_request(
    State(state): State<Arc<Mutex<MockClusterInner>>>,
    method: Method,
    uri: OriginalUri,
    body: Bytes,
) -> Response {
    let path = uri.path().to_owned();
    let query = uri.query().unwrap_or("");
    let should_stall_lease = {
        let g = state.lock().expect("lock");
        g.stall_lease_puts && method == Method::PUT && path.contains("/leases/")
    };
    if should_stall_lease {
        tokio::time::sleep(Duration::from_secs(4)).await;
    }

    let mut g = state.lock().expect("lock");

    if method == Method::GET {
        if let Some(resp) = handle_discovery_get(&g, &path) {
            return resp;
        }
        if path.ends_with("/endpointslices") {
            return handle_endpointslice_list(&g, &path, query);
        }
        if path.ends_with("/waddletenants") {
            return handle_waddletenant_list(&g, &path);
        }
        if path.ends_with("/configmaps") {
            return handle_configmap_list(&g, &path, query);
        }
        return handle_resource_get(&mut g, &path);
    }

    g.mutations.push((method.as_str().to_owned(), path.clone()));
    let payload: Value = if body.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&body).unwrap_or(Value::Null)
    };

    match method {
        Method::POST => handle_resource_post(&mut g, &path, payload),
        Method::PUT => handle_resource_put(&mut g, path, payload),
        Method::PATCH => handle_resource_patch(&mut g, path, query, payload),
        Method::DELETE => handle_resource_delete(&mut g, &path),
        _ => json_response(StatusCode::METHOD_NOT_ALLOWED, json!({})),
    }
}

fn handle_discovery_get(g: &MockClusterInner, path: &str) -> Option<Response> {
    match path {
        "/apis/postgresql.cnpg.io/v1" => Some(if g.cnpg_installed {
            json_response(
                StatusCode::OK,
                json!({
                    "kind": "APIResourceList",
                    "apiVersion": "v1",
                    "groupVersion": "postgresql.cnpg.io/v1",
                    "resources": [{ "name": "clusters", "singularName": "cluster", "namespaced": true, "kind": "Cluster", "verbs": ["get", "list", "watch"] }]
                }),
            )
        } else {
            missing_crd_response()
        }),
        "/apis/external-secrets.io/v1" => Some(if g.eso_installed {
            json_response(
                StatusCode::OK,
                json!({
                    "kind": "APIResourceList",
                    "apiVersion": "v1",
                    "groupVersion": "external-secrets.io/v1",
                    "resources": [{ "name": "externalsecrets", "singularName": "externalsecret", "namespaced": true, "kind": "ExternalSecret", "verbs": ["get", "list", "watch", "patch", "create"] }]
                }),
            )
        } else {
            missing_crd_response()
        }),
        "/apis/external-secrets.io/v1beta1" => Some(missing_crd_response()),
        _ => None,
    }
}

fn handle_endpointslice_list(g: &MockClusterInner, path: &str, query: &str) -> Response {
    let expected_svc = query.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        if k == "labelSelector" {
            v.strip_prefix("kubernetes.io/service-name%3D")
                .or_else(|| v.strip_prefix("kubernetes.io/service-name="))
        } else {
            None
        }
    });
    let prefix = format!("{path}/");
    let items: Vec<Value> = g
        .resources
        .iter()
        .filter(|(k, _)| k.starts_with(&prefix))
        .map(|(_, v)| v.clone())
        .filter(|item| match expected_svc {
            Some(svc) => {
                item["metadata"]["labels"]["kubernetes.io/service-name"].as_str() == Some(svc)
            }
            None => true,
        })
        .collect();
    json_response(
        StatusCode::OK,
        json!({
            "apiVersion": "discovery.k8s.io/v1",
            "kind": "EndpointSliceList",
            "metadata": { "resourceVersion": "1" },
            "items": items
        }),
    )
}

fn handle_waddletenant_list(g: &MockClusterInner, path: &str) -> Response {
    let prefix = format!("{path}/");
    let items: Vec<Value> = g
        .resources
        .iter()
        .filter(|(k, _)| k.starts_with(&prefix))
        .map(|(_, v)| v.clone())
        .collect();
    json_response(
        StatusCode::OK,
        json!({
            "apiVersion": "waddle.social/v1alpha1",
            "kind": "WaddleTenantList",
            "metadata": { "resourceVersion": "1" },
            "items": items
        }),
    )
}

fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(byte) = u8::from_str_radix(&raw[i + 1..i + 3], 16) {
                out.push(byte);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn handle_configmap_list(g: &MockClusterInner, path: &str, query: &str) -> Response {
    let selector: Vec<(String, String)> = query
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .filter(|(k, _)| *k == "labelSelector")
        .flat_map(|(_, v)| {
            percent_decode(v)
                .split(',')
                .filter_map(|term| {
                    term.split_once('=')
                        .map(|(k, v)| (k.to_owned(), v.to_owned()))
                })
                .collect::<Vec<_>>()
        })
        .collect();
    let prefix = format!("{path}/");
    let items: Vec<Value> = g
        .resources
        .iter()
        .filter(|(k, _)| k.starts_with(&prefix))
        .map(|(_, v)| v.clone())
        .filter(|item| {
            selector
                .iter()
                .all(|(k, v)| item["metadata"]["labels"][k.as_str()].as_str() == Some(v.as_str()))
        })
        .collect();
    json_response(
        StatusCode::OK,
        json!({
            "apiVersion": "v1",
            "kind": "ConfigMapList",
            "metadata": { "resourceVersion": "1" },
            "items": items
        }),
    )
}

fn handle_resource_get(g: &mut MockClusterInner, path: &str) -> Response {
    g.gets.push(path.to_owned());
    if (path.starts_with("/apis/postgresql.cnpg.io/v1/") && !g.cnpg_installed)
        || (path.starts_with("/apis/external-secrets.io/v1/") && !g.eso_installed)
    {
        return missing_crd_response();
    }
    match g.resources.get(path) {
        Some(obj) => json_response(StatusCode::OK, obj.clone()),
        None => not_found_response(path),
    }
}

fn next_rv(g: &mut MockClusterInner) -> String {
    g.rv_counter += 1;
    g.rv_counter.to_string()
}

fn handle_resource_post(g: &mut MockClusterInner, path: &str, payload: Value) -> Response {
    if path.ends_with("/events") {
        g.events.push(payload.clone());
        return json_response(StatusCode::CREATED, payload);
    }
    let name = payload["metadata"]["name"]
        .as_str()
        .unwrap_or("unnamed")
        .to_owned();
    let item_path = format!("{path}/{name}");

    if let Some((conflict_path, concurrent_obj)) = g.conflict_secret_once.take() {
        if item_path == conflict_path {
            g.resources.insert(item_path, concurrent_obj);
            return json_response(
                StatusCode::CONFLICT,
                json!({
                    "kind": "Status",
                    "apiVersion": "v1",
                    "status": "Failure",
                    "reason": "AlreadyExists",
                    "message": "secrets already exists",
                    "code": 409
                }),
            );
        }
        g.conflict_secret_once = Some((conflict_path, concurrent_obj));
    }

    if g.resources.contains_key(&item_path) {
        return json_response(
            StatusCode::CONFLICT,
            json!({
                "kind": "Status",
                "apiVersion": "v1",
                "status": "Failure",
                "reason": "AlreadyExists",
                "code": 409
            }),
        );
    }

    let mut stored = payload;
    let rv = next_rv(g);
    if let Some(meta) = stored.get_mut("metadata").and_then(Value::as_object_mut) {
        meta.insert("resourceVersion".to_owned(), Value::String(rv));
    }
    g.resources.insert(item_path, stored.clone());
    json_response(StatusCode::CREATED, stored)
}

fn handle_resource_put(g: &mut MockClusterInner, path: String, payload: Value) -> Response {
    let mut stored = payload;
    let rv = next_rv(g);
    if let Some(meta) = stored.get_mut("metadata").and_then(Value::as_object_mut) {
        meta.insert("resourceVersion".to_owned(), Value::String(rv));
    }
    g.resources.insert(path, stored.clone());
    json_response(StatusCode::OK, stored)
}

fn handle_resource_patch(
    g: &mut MockClusterInner,
    path: String,
    query: &str,
    payload: Value,
) -> Response {
    if let Some(parent_path) = path.strip_suffix("/status") {
        return handle_status_patch(g, parent_path, &payload);
    }

    if path.contains("/gateways/") {
        if let Some(prev) = g.resources.get(&path).cloned() {
            let field_manager = query
                .split('&')
                .find_map(|pair| pair.split_once('=').filter(|(k, _)| *k == "fieldManager"))
                .map(|(_, v)| v.to_owned())
                .unwrap_or_else(|| "unknown".to_owned());
            let mut merged = merge_gateway_ssa(&prev, &payload, &field_manager);
            let rv = next_rv(g);
            if let Some(meta) = merged.get_mut("metadata").and_then(Value::as_object_mut) {
                meta.insert("resourceVersion".to_owned(), Value::String(rv));
            }
            g.resources.insert(path, merged.clone());
            return json_response(StatusCode::OK, merged);
        }
    }

    let url_name = path.rsplit('/').next().unwrap_or("");
    if let Some(body_name) = payload["metadata"]["name"].as_str() {
        if body_name != url_name {
            return json_response(
                StatusCode::UNPROCESSABLE_ENTITY,
                json!({
                    "kind": "Status",
                    "apiVersion": "v1",
                    "status": "Failure",
                    "reason": "Invalid",
                    "message": format!("the name of the object ({body_name}) must match the name on the URL ({url_name})"),
                    "code": 422
                }),
            );
        }
    }

    let existing = g.resources.get(&path).cloned();
    // Handle JSON merge patch updating only metadata.finalizers (used by WaddleTenant finalizer lifecycle).
    if payload.get("spec").is_none()
        && payload
            .get("metadata")
            .and_then(|m| m.get("finalizers"))
            .is_some()
    {
        if let Some(mut prev) = existing {
            if let Some(meta) = prev.get_mut("metadata").and_then(Value::as_object_mut) {
                meta.insert(
                    "finalizers".to_owned(),
                    payload["metadata"]["finalizers"].clone(),
                );
                let rv = next_rv(g);
                meta.insert("resourceVersion".to_owned(), Value::String(rv));
            }
            g.resources.insert(path, prev.clone());
            return json_response(StatusCode::OK, prev);
        }
    }

    let mut stored = payload;
    if path.contains("/configmaps/") {
        if let Some(prev) = &existing {
            merge_configmap_entries(&mut stored, prev);
        }
    }
    if path.contains("/externalsecrets/") {
        apply_externalsecret_defaults(&mut stored);
    }

    let next_gen = compute_patched_generation(existing.as_ref(), &stored);
    if stored.get("status").is_none() {
        if let Some(prev_status) = existing.as_ref().and_then(|e| e.get("status")).cloned() {
            if let Some(obj) = stored.as_object_mut() {
                obj.insert("status".to_owned(), prev_status);
            }
        }
    }

    let rv = next_rv(g);
    if let Some(meta) = stored.get_mut("metadata").and_then(Value::as_object_mut) {
        meta.insert("resourceVersion".to_owned(), Value::String(rv));
        meta.insert("generation".to_owned(), json!(next_gen));
    }
    g.resources.insert(path, stored.clone());
    json_response(StatusCode::OK, stored)
}

fn merge_gateway_ssa(prev: &Value, payload: &Value, field_manager: &str) -> Value {
    use std::collections::BTreeSet;

    let mut merged = prev.clone();
    let new_listeners = payload["spec"]["listeners"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let new_names: BTreeSet<String> = new_listeners
        .iter()
        .filter_map(|l| l.get("name").and_then(Value::as_str).map(str::to_owned))
        .collect();

    // Find listener names previously owned by this fieldManager.
    let mut prev_owned = BTreeSet::new();
    if let Some(entries) = prev["metadata"]["managedFields"].as_array() {
        for entry in entries {
            if entry["manager"].as_str() == Some(field_manager) {
                if let Some(lmap) = entry["fieldsV1"]["f:spec"]["f:listeners"].as_object() {
                    for key in lmap.keys() {
                        if let Some(raw) = key.strip_prefix("k:") {
                            if let Ok(parsed) = serde_json::from_str::<Value>(raw) {
                                if let Some(n) = parsed["name"].as_str() {
                                    prev_owned.insert(n.to_owned());
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    let mut listeners: Vec<Value> = prev["spec"]["listeners"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|l| {
            let name = l["name"].as_str().unwrap_or("");
            // Drop listeners previously owned by this manager if omitted from new patch, or being replaced.
            !(prev_owned.contains(name) || new_names.contains(name))
        })
        .collect();
    listeners.extend(new_listeners);
    merged["spec"]["listeners"] = Value::Array(listeners);

    // Update managedFields entry for this field_manager.
    let mut managed_fields = prev["metadata"]["managedFields"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    managed_fields.retain(|e| e["manager"].as_str() != Some(field_manager));
    if !new_names.is_empty() {
        let mut lmap = serde_json::Map::new();
        for name in &new_names {
            lmap.insert(format!("k:{{\"name\":\"{name}\"}}"), json!({}));
        }
        managed_fields.push(json!({
            "manager": field_manager,
            "operation": "Apply",
            "fieldsV1": {
                "f:spec": {
                    "f:listeners": Value::Object(lmap)
                }
            }
        }));
    }
    merged["metadata"]["managedFields"] = Value::Array(managed_fields);
    merged
}

fn handle_status_patch(g: &mut MockClusterInner, parent_path: &str, payload: &Value) -> Response {
    let Some(mut parent) = g.resources.get(parent_path).cloned() else {
        return not_found_response(parent_path);
    };
    if let Some(obj) = parent.as_object_mut() {
        obj.insert("status".to_owned(), payload["status"].clone());
    }
    let rv = next_rv(g);
    if let Some(meta) = parent.get_mut("metadata").and_then(Value::as_object_mut) {
        meta.insert("resourceVersion".to_owned(), Value::String(rv));
    }
    g.resources.insert(parent_path.to_owned(), parent.clone());
    json_response(StatusCode::OK, parent)
}

fn merge_configmap_entries(stored: &mut Value, prev: &Value) {
    for field in ["data", "binaryData"] {
        let Some(prev_entries) = prev.get(field).and_then(Value::as_object) else {
            continue;
        };
        let Some(dst) = stored.as_object_mut().and_then(|root| {
            root.entry(field.to_owned())
                .or_insert_with(|| json!({}))
                .as_object_mut()
        }) else {
            continue;
        };
        for (k, v) in prev_entries {
            dst.entry(k.clone()).or_insert_with(|| v.clone());
        }
    }
}

fn apply_externalsecret_defaults(stored: &mut Value) {
    if let Some(target) = stored
        .get_mut("spec")
        .and_then(|s| s.get_mut("target"))
        .and_then(Value::as_object_mut)
    {
        target
            .entry("deletionPolicy".to_owned())
            .or_insert_with(|| json!("Retain"));
    }
    let Some(entries) = stored
        .get_mut("spec")
        .and_then(|s| s.get_mut("data"))
        .and_then(Value::as_array_mut)
    else {
        return;
    };
    for item in entries {
        if let Some(rr) = item.get_mut("remoteRef").and_then(Value::as_object_mut) {
            rr.entry("conversionStrategy".to_owned())
                .or_insert_with(|| json!("Default"));
            rr.entry("decodingStrategy".to_owned())
                .or_insert_with(|| json!("None"));
            rr.entry("metadataPolicy".to_owned())
                .or_insert_with(|| json!("None"));
        }
    }
}

fn compute_patched_generation(existing: Option<&Value>, stored: &Value) -> i64 {
    let prev_gen = existing
        .and_then(|e| e["metadata"]["generation"].as_i64())
        .unwrap_or(0);
    let spec_changed = existing.is_none_or(|e| e.get("spec") != stored.get("spec"));
    if spec_changed {
        prev_gen + 1
    } else {
        prev_gen.max(1)
    }
}

fn handle_resource_delete(g: &mut MockClusterInner, path: &str) -> Response {
    if g.resources.remove(path).is_none() {
        return not_found_response(path);
    }
    json_response(
        StatusCode::OK,
        json!({ "kind": "Status", "apiVersion": "v1", "status": "Success" }),
    )
}

fn json_response(status: StatusCode, body: Value) -> Response {
    let bytes = serde_json::to_vec(&body).expect("serialize mock body");
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(axum::body::Body::from(bytes))
        .expect("build response")
}

fn missing_crd_response() -> Response {
    json_response(
        StatusCode::NOT_FOUND,
        json!({
            "kind": "Status",
            "apiVersion": "v1",
            "status": "Failure",
            "reason": "NotFound",
            "message": "the server could not find the requested resource",
            "code": 404
        }),
    )
}

fn not_found_response(path: &str) -> Response {
    json_response(
        StatusCode::NOT_FOUND,
        json!({
            "kind": "Status",
            "apiVersion": "v1",
            "status": "Failure",
            "reason": "NotFound",
            "message": format!("{path} not found"),
            "code": 404
        }),
    )
}

fn make_ctx(
    cluster: &MockCluster,
    yolo: bool,
    caps: DiscoveredCapabilities,
) -> Arc<ControllerContext> {
    let client = cluster.client();
    let recorder = Recorder::new(
        client.clone(),
        Reporter {
            controller: "waddle-operator".to_owned(),
            instance: Some("test-pod".to_owned()),
        },
    );
    Arc::new(ControllerContext {
        client,
        policy: OperatorPolicy {
            enable_yolo_mode: yolo,
            allowed_cluster_secret_stores: vec!["vault-backend".to_owned()],
            capabilities: caps,
        },
        metrics: Arc::new(OperatorMetrics::new()),
        recorder: Some(recorder),
        leadership: LeadershipFence::always_active(),
    })
}

fn yolo_waddle_json(ns: &str, name: &str) -> Value {
    json!({
        "apiVersion": "waddle.social/v1alpha1",
        "kind": "WaddleServer",
        "metadata": {
            "name": name,
            "namespace": ns,
            "uid": "aaaaaaaa-bbbb-4ccc-8ddd-111111111111",
            "generation": 1
        },
        "spec": {
            "baseUrl": "https://waddle.local",
            "xmpp": { "domain": "waddle.local" },
            "storage": {
                "backend": "Postgres",
                "postgres": { "mode": "CloudNativePg", "cnpg": { "clusterName": "pg" } }
            },
            "authz": {
                "backend": "OpenFga",
                "openfga": { "serviceName": "openfga" }
            },
            "secrets": { "mode": "Yolo" }
        }
    })
}

fn seed_healthy_cnpg_and_openfga(cluster: &MockCluster, ns: &str) {
    cluster.put(
        &format!("/apis/postgresql.cnpg.io/v1/namespaces/{ns}/clusters/pg"),
        json!({
            "apiVersion": "postgresql.cnpg.io/v1",
            "kind": "Cluster",
            "metadata": { "name": "pg", "namespace": ns },
            "spec": { "bootstrap": { "initdb": { "database": "waddle" } } },
            "status": {
                "readyInstances": 1,
                "currentPrimary": "pg-1",
                "conditions": [{ "type": "Ready", "status": "True", "reason": "ClusterIsReady" }]
            }
        }),
    );
    cluster.put(
        &format!("/api/v1/namespaces/{ns}/secrets/pg-app"),
        json!({
            "apiVersion": "v1",
            "kind": "Secret",
            "metadata": { "name": "pg-app", "namespace": ns },
            "data": { "uri": base64::engine::general_purpose::STANDARD.encode("postgres://u:p@pg-rw:5432/waddle") }
        }),
    );
    cluster.put(
        &format!("/api/v1/namespaces/{ns}/services/openfga"),
        json!({
            "apiVersion": "v1",
            "kind": "Service",
            "metadata": { "name": "openfga", "namespace": ns }
        }),
    );
    set_openfga_endpoints(cluster, ns, "openfga", true);
}

fn set_openfga_endpoints(cluster: &MockCluster, ns: &str, svc: &str, ready: bool) {
    cluster.put(
        &format!("/apis/discovery.k8s.io/v1/namespaces/{ns}/endpointslices/{svc}-slice"),
        json!({
            "apiVersion": "discovery.k8s.io/v1",
            "kind": "EndpointSlice",
            "metadata": {
                "name": format!("{svc}-slice"),
                "namespace": ns,
                "labels": { "kubernetes.io/service-name": svc }
            },
            "addressType": "IPv4",
            "endpoints": [{ "addresses": ["10.0.0.10"], "conditions": { "ready": ready } }]
        }),
    );
}

fn mark_deployment_available(cluster: &MockCluster, ns: &str, name: &str) {
    let path = format!("/apis/apps/v1/namespaces/{ns}/deployments/{name}");
    let mut dep = cluster.get(&path).expect("deployment created");
    let gen = dep["metadata"]["generation"].as_i64().unwrap_or(1);
    dep["status"] = json!({
        "observedGeneration": gen,
        "replicas": 1,
        "updatedReplicas": 1,
        "readyReplicas": 1,
        "availableReplicas": 1,
        "conditions": [
            { "type": "Available", "status": "True", "reason": "MinimumReplicasAvailable" },
            { "type": "Progressing", "status": "True", "reason": "NewReplicaSetAvailable" }
        ]
    });
    cluster.put(&path, dep);
}

#[tokio::test]
async fn pending_when_crds_missing_and_full_yolo_lifecycle_to_ready_with_idempotency() {
    let cluster = MockCluster::start().await;
    cluster.set_crds_installed(false, false);
    let ns = "dev";
    let name = "waddle-yolo";
    cluster.put(
        &format!("/apis/waddle.social/v1alpha1/namespaces/{ns}/waddleservers/{name}"),
        yolo_waddle_json(ns, name),
    );

    let caps = discover_capabilities(&cluster.client()).await;
    assert!(!caps.has_cnpg);
    let ctx = make_ctx(&cluster, true, caps);

    // Pass 1: Missing external CRDs -> stays Pending, creates zero workload resources.
    reconcile_single(Arc::new(cluster.get_waddle(ns, name)), Arc::clone(&ctx))
        .await
        .expect("reconcile with missing CRDs succeeds");
    let ws1 = cluster.get_waddle(ns, name);
    let st1 = ws1.status.as_ref().expect("status set");
    assert_eq!(st1.phase, WaddleServerPhase::Pending);
    assert_eq!(st1.dependencies.storage.reason, "CrdNotInstalled");
    assert_eq!(st1.dependencies.authz.reason, "OpenFGAServiceMissing");
    assert!(
        cluster
            .get(&format!("/apis/apps/v1/namespaces/{ns}/deployments/{name}"))
            .is_none(),
        "must not create Deployment while Pending"
    );

    // Install CRDs + healthy Postgres + OpenFGA
    cluster.set_crds_installed(true, true);
    seed_healthy_cnpg_and_openfga(&cluster, ns);
    let ctx = make_ctx(
        &cluster,
        true,
        discover_capabilities(&cluster.client()).await,
    );

    // Pass 2: Converges through Provisioning (creates YOLO secret) and stays in Provisioning
    // on this snapshot until next reconcile reads back the newly created secret, OR wait:
    // pure FSM checks snapshot before commands -> Pending -> Provisioning (EnsureYoloSecret).
    reconcile_single(Arc::new(cluster.get_waddle(ns, name)), Arc::clone(&ctx))
        .await
        .expect("reconcile provisioning");
    assert_eq!(
        cluster.get_waddle(ns, name).status.expect("st").phase,
        WaddleServerPhase::Provisioning
    );
    assert!(cluster
        .get(&format!(
            "/api/v1/namespaces/{ns}/secrets/{name}-yolo-secrets"
        ))
        .is_some());

    // Pass 3: Observes ready YOLO secret -> transitions Provisioning -> Reconciling & creates workload.
    reconcile_single(Arc::new(cluster.get_waddle(ns, name)), Arc::clone(&ctx))
        .await
        .expect("reconcile workload");
    let ws3 = cluster.get_waddle(ns, name);
    let st3 = ws3.status.as_ref().expect("status");
    assert_eq!(st3.phase, WaddleServerPhase::Reconciling);
    assert!(st3.deployment_uuid.is_some());
    assert!(cluster
        .get(&format!("/apis/apps/v1/namespaces/{ns}/deployments/{name}"))
        .is_some());

    // Pass 4: Deployment reports Available -> transitions Reconciling -> Ready.
    mark_deployment_available(&cluster, ns, name);
    reconcile_single(Arc::new(cluster.get_waddle(ns, name)), Arc::clone(&ctx))
        .await
        .expect("reconcile ready");
    let ws4 = cluster.get_waddle(ns, name);
    let st4 = ws4.status.as_ref().expect("status");
    assert_eq!(st4.phase, WaddleServerPhase::Ready);
    assert_eq!(st4.ready_summary, "1/1");

    // Pass 5: Idempotency — zero mutations (0 status PATCH, 0 workload apply)!
    cluster.clear_mutations();
    reconcile_single(Arc::new(ws4), Arc::clone(&ctx))
        .await
        .expect("idempotent reconcile");
    assert!(
        cluster.mutations().is_empty(),
        "converged Ready WaddleServer MUST emit zero status PATCHes or resource writes, got: {:?}",
        cluster.mutations()
    );
}

#[tokio::test]
async fn yolo_409_conflict_preserves_existing_keys_and_never_overwrites() {
    let cluster = MockCluster::start().await;
    let ns = "race";
    let name = "app";
    cluster.put(
        &format!("/apis/waddle.social/v1alpha1/namespaces/{ns}/waddleservers/{name}"),
        yolo_waddle_json(ns, name),
    );
    seed_healthy_cnpg_and_openfga(&cluster, ns);

    let preset_session = "A".repeat(48);
    let preset_occupant = "B".repeat(48);
    let preset_uuid = "99999999-8888-4777-8666-555555555555";
    let b64 = base64::engine::general_purpose::STANDARD;
    cluster.inject_secret_409_conflict(
        &format!("/api/v1/namespaces/{ns}/secrets/{name}-yolo-secrets"),
        json!({
            "apiVersion": "v1",
            "kind": "Secret",
            "metadata": { "name": format!("{name}-yolo-secrets"), "namespace": ns, "resourceVersion": "42" },
            "type": "Opaque",
            "data": {
                "WADDLE_SESSION_KEY": b64.encode(&preset_session),
                "WADDLE_OCCUPANT_ID_SECRET": b64.encode(&preset_occupant),
                "WADDLE_DEPLOYMENT_UUID": b64.encode(preset_uuid),
            }
        }),
    );

    let ctx = make_ctx(
        &cluster,
        true,
        discover_capabilities(&cluster.client()).await,
    );
    reconcile_single(Arc::new(cluster.get_waddle(ns, name)), Arc::clone(&ctx))
        .await
        .expect("409 conflict handled cleanly");

    let stored = cluster
        .get(&format!(
            "/api/v1/namespaces/{ns}/secrets/{name}-yolo-secrets"
        ))
        .expect("secret exists after 409");
    let data = stored["data"].as_object().expect("secret data");
    assert_eq!(
        data["WADDLE_SESSION_KEY"].as_str(),
        Some(b64.encode(&preset_session).as_str())
    );
    assert_eq!(
        data["WADDLE_OCCUPANT_ID_SECRET"].as_str(),
        Some(b64.encode(&preset_occupant).as_str())
    );
    assert_eq!(
        data["WADDLE_DEPLOYMENT_UUID"].as_str(),
        Some(b64.encode(preset_uuid).as_str())
    );
}

#[tokio::test]
async fn degraded_never_regresses_on_openfga_outage_or_invalid_edit_and_eso_rotation_emits_event() {
    let cluster = MockCluster::start().await;
    let ns = "prod";
    let name = "waddle";
    let es_name = "waddle-runtime-secrets";
    let b64 = base64::engine::general_purpose::STANDARD;

    cluster.put(
        &format!("/apis/waddle.social/v1alpha1/namespaces/{ns}/waddleservers/{name}"),
        json!({
            "apiVersion": "waddle.social/v1alpha1",
            "kind": "WaddleServer",
            "metadata": {
                "name": name,
                "namespace": ns,
                "uid": "bbbbbbbb-cccc-4ddd-8eee-222222222222",
                "generation": 1
            },
            "spec": {
                "baseUrl": "https://chat.waddle.social",
                "xmpp": { "domain": "chat.waddle.social" },
                "storage": {
                    "backend": "Postgres",
                    "postgres": { "mode": "CloudNativePg", "cnpg": { "clusterName": "pg" } }
                },
                "authz": {
                    "backend": "OpenFga",
                    "openfga": { "serviceName": "openfga" }
                },
                "deployment": { "uuid": "cccccccc-dddd-4eee-8fff-333333333333" },
                "secrets": {
                    "mode": "ExternalSecrets",
                    "externalSecrets": {
                        "apiVersion": "V1",
                        "managed": {
                            "secretStoreRef": { "kind": "ClusterSecretStore", "name": "vault-backend" },
                            "remoteRefs": {
                                "sessionKey": { "key": "kv/waddle", "property": "session" },
                                "occupantIdSecret": { "key": "kv/waddle", "property": "occupant" }
                            }
                        }
                    }
                }
            }
        }),
    );
    seed_healthy_cnpg_and_openfga(&cluster, ns);

    let ctx = make_ctx(
        &cluster,
        false,
        discover_capabilities(&cluster.client()).await,
    );

    // Step 1: Creates managed ExternalSecret -> Provisioning
    reconcile_single(Arc::new(cluster.get_waddle(ns, name)), Arc::clone(&ctx))
        .await
        .expect("managed ES applied");
    assert_eq!(
        cluster.get_waddle(ns, name).status.expect("st").phase,
        WaddleServerPhase::Provisioning
    );

    // Mark ExternalSecret Ready=True + populate target Secret
    let mut es = cluster
        .get(&format!(
            "/apis/external-secrets.io/v1/namespaces/{ns}/externalsecrets/{es_name}"
        ))
        .expect("managed ExternalSecret created");
    es["status"] = json!({
        "conditions": [{ "type": "Ready", "status": "True", "reason": "SecretSynced" }]
    });
    cluster.put(
        &format!("/apis/external-secrets.io/v1/namespaces/{ns}/externalsecrets/{es_name}"),
        es,
    );
    cluster.put(
        &format!("/api/v1/namespaces/{ns}/secrets/{es_name}"),
        json!({
            "apiVersion": "v1",
            "kind": "Secret",
            "metadata": { "name": es_name, "namespace": ns },
            "data": {
                "WADDLE_SESSION_KEY": b64.encode("session-secret-key-at-least-32-bytes-long"),
                "WADDLE_OCCUPANT_ID_SECRET": b64.encode("occupant-secret-key-at-least-32-bytes-long"),
            }
        }),
    );

    // Step 2: Reconciling -> Ready
    reconcile_single(Arc::new(cluster.get_waddle(ns, name)), Arc::clone(&ctx))
        .await
        .expect("apply workload");
    mark_deployment_available(&cluster, ns, name);
    reconcile_single(Arc::new(cluster.get_waddle(ns, name)), Arc::clone(&ctx))
        .await
        .expect("reach Ready");
    assert_eq!(
        cluster.get_waddle(ns, name).status.expect("st").phase,
        WaddleServerPhase::Ready
    );

    // Step 3: OpenFGA loses all ready endpoints -> Ready -> Degraded (never Pending!)
    set_openfga_endpoints(&cluster, ns, "openfga", false);
    reconcile_single(Arc::new(cluster.get_waddle(ns, name)), Arc::clone(&ctx))
        .await
        .expect("degrade on openfga outage");
    let degraded_ws = cluster.get_waddle(ns, name);
    assert_eq!(
        degraded_ws.status.as_ref().expect("st").phase,
        WaddleServerPhase::Degraded
    );
    assert!(cluster
        .get(&format!("/apis/apps/v1/namespaces/{ns}/deployments/{name}"))
        .is_some());

    // Recover OpenFGA -> Degraded -> Ready
    set_openfga_endpoints(&cluster, ns, "openfga", true);
    reconcile_single(Arc::new(cluster.get_waddle(ns, name)), Arc::clone(&ctx))
        .await
        .expect("recover to Ready");
    assert_eq!(
        cluster.get_waddle(ns, name).status.expect("st").phase,
        WaddleServerPhase::Ready
    );

    // Step 4: Rotate WADDLE_SESSION_KEY in ESO Secret -> updates pod fingerprint + emits Warning event
    let prev_fp = cluster
        .get(&format!("/apis/apps/v1/namespaces/{ns}/deployments/{name}"))
        .expect("dep")["spec"]["template"]["metadata"]["annotations"]
        [ANNOTATION_SESSION_KEY_FINGERPRINT]
        .as_str()
        .expect("fp present")
        .to_owned();
    cluster.put(
        &format!("/api/v1/namespaces/{ns}/secrets/{es_name}"),
        json!({
            "apiVersion": "v1",
            "kind": "Secret",
            "metadata": { "name": es_name, "namespace": ns },
            "data": {
                "WADDLE_SESSION_KEY": b64.encode("ROTATED-session-secret-key-at-least-32-bytes"),
                "WADDLE_OCCUPANT_ID_SECRET": b64.encode("occupant-secret-key-at-least-32-bytes-long"),
            }
        }),
    );
    reconcile_single(Arc::new(cluster.get_waddle(ns, name)), Arc::clone(&ctx))
        .await
        .expect("rotation detected");
    let new_fp = cluster
        .get(&format!("/apis/apps/v1/namespaces/{ns}/deployments/{name}"))
        .expect("dep")["spec"]["template"]["metadata"]["annotations"]
        [ANNOTATION_SESSION_KEY_FINGERPRINT]
        .as_str()
        .expect("new fp")
        .to_owned();
    assert_ne!(
        prev_fp, new_fp,
        "fingerprint annotation must update on rotation"
    );
    assert!(
        cluster
            .events()
            .iter()
            .any(|ev| ev["reason"].as_str() == Some("SensitiveSecretRotated")),
        "expected SensitiveSecretRotated warning event, events={:?}",
        cluster.events()
    );

    // Step 5: Post-Ready invalid spec edit -> Degraded (never Failed, Deployment preserved)
    mark_deployment_available(&cluster, ns, name);
    reconcile_single(Arc::new(cluster.get_waddle(ns, name)), Arc::clone(&ctx))
        .await
        .expect("re-converge Ready");
    let ws_path = format!("/apis/waddle.social/v1alpha1/namespaces/{ns}/waddleservers/{name}");
    let mut bad_ws = cluster.get(&ws_path).expect("ws");
    bad_ws["spec"]["baseUrl"] = json!("not-a-valid-url");
    bad_ws["metadata"]["generation"] = json!(2);
    cluster.put(&ws_path, bad_ws);
    reconcile_single(Arc::new(cluster.get_waddle(ns, name)), Arc::clone(&ctx))
        .await
        .expect("invalid post-Ready edit keeps running Deployment");
    assert_eq!(
        cluster.get_waddle(ns, name).status.expect("st").phase,
        WaddleServerPhase::Degraded
    );
    assert!(cluster
        .get(&format!("/apis/apps/v1/namespaces/{ns}/deployments/{name}"))
        .is_some());
}

#[tokio::test]
async fn health_and_metrics_endpoints_report_readiness_and_prometheus_counters() {
    let metrics = Arc::new(OperatorMetrics::new());
    metrics.record_reconcile();
    metrics.record_phase(
        "default",
        "demo",
        waddle_operator_fsm::Phase::Initializing,
        waddle_operator_fsm::Phase::Ready,
    );
    let state = Arc::new(HealthState::new(metrics));
    let router = probe_router(Arc::clone(&state));

    let res_unready = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/readyz")
                .body(axum::body::Body::empty())
                .expect("req"),
        )
        .await
        .expect("readyz");
    assert_eq!(res_unready.status(), StatusCode::SERVICE_UNAVAILABLE);

    state.set_ready(true);
    let res_ready = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/readyz")
                .body(axum::body::Body::empty())
                .expect("req"),
        )
        .await
        .expect("readyz");
    assert_eq!(res_ready.status(), StatusCode::OK);

    let res_metrics = router
        .oneshot(
            Request::builder()
                .uri("/metrics")
                .body(axum::body::Body::empty())
                .expect("req"),
        )
        .await
        .expect("metrics");
    let body = axum::body::to_bytes(res_metrics.into_body(), 1024 * 64)
        .await
        .expect("metrics body");
    let text = String::from_utf8(body.to_vec()).expect("utf8");
    assert!(text.contains("waddle_operator_reconciliations_total 1"));
    assert!(text.contains("waddle_operator_resources_by_phase{phase=\"Ready\"} 1"));
}

#[tokio::test]
async fn clustered_s2s_eso_lineage_and_defaults_tolerant_reconciliation() {
    let cluster = MockCluster::start().await;
    let ns = "cluster-ns";
    let name = "waddle";
    let es_name = "waddle-runtime-secrets";
    let b64 = base64::engine::general_purpose::STANDARD;

    let mut key_entries = Vec::new();
    for i in 0..4u8 {
        let seed = [i + 1; 32];
        key_entries.push(b64.encode(seed));
    }
    let keypool_csv = key_entries.join(",");

    let ws_path = format!("/apis/waddle.social/v1alpha1/namespaces/{ns}/waddleservers/{name}");
    cluster.put(
        &ws_path,
        json!({
            "apiVersion": "waddle.social/v1alpha1",
            "kind": "WaddleServer",
            "metadata": {
                "name": name,
                "namespace": ns,
                "uid": "cccccccc-1111-4222-8333-444444444444",
                "generation": 1
            },
            "spec": {
                "replicas": 2,
                "baseUrl": "https://chat.example.com",
                "xmpp": { "domain": "chat.example.com" },
                "storage": {
                    "backend": "Postgres",
                    "postgres": { "mode": "CloudNativePg", "cnpg": { "clusterName": "pg" } }
                },
                "authz": {
                    "backend": "OpenFga",
                    "openfga": { "serviceName": "openfga" }
                },
                "deployment": {
                    "uuid": "dddddddd-1111-4222-8333-444444444444",
                    "lineageAction": "enroll"
                },
                "s3": {
                    "endpoint": "https://s3.example.com",
                    "bucket": "waddle-media"
                },
                "s2s": {
                    "enabled": true,
                    "port": 5269,
                    "configMapName": "waddle-s2s"
                },
                "clustering": {
                    "enabled": true,
                    "swarmPort": 7900,
                    "enrolledKeyCount": 4,
                    "keypairHeadroom": 2
                },
                "persistence": {
                    "enabled": true,
                    "accessModes": ["ReadWriteMany"],
                    "size": "20Gi"
                },
                "networkPolicy": { "enabled": true },
                "secrets": {
                    "mode": "ExternalSecrets",
                    "externalSecrets": {
                        "apiVersion": "V1",
                        "managed": {
                            "secretStoreRef": { "kind": "ClusterSecretStore", "name": "vault-backend" },
                            "remoteRefs": {
                                "sessionKey": { "key": "kv/waddle", "property": "session" },
                                "occupantIdSecret": { "key": "kv/waddle", "property": "occupant" },
                                "s3AccessKeyId": { "key": "kv/waddle", "property": "s3_id" },
                                "s3SecretAccessKey": { "key": "kv/waddle", "property": "s3_secret" },
                                "clusteringKeypairPool": { "key": "kv/waddle", "property": "pool" }
                            }
                        }
                    }
                }
            }
        }),
    );
    seed_healthy_cnpg_and_openfga(&cluster, ns);

    let ctx = make_ctx(
        &cluster,
        false,
        discover_capabilities(&cluster.client()).await,
    );

    reconcile_single(Arc::new(cluster.get_waddle(ns, name)), Arc::clone(&ctx))
        .await
        .expect("managed ExternalSecret created with ESO defaults");
    let st1 = cluster.get_waddle(ns, name).status.expect("st");
    assert_eq!(
        st1.phase,
        WaddleServerPhase::Provisioning,
        "expected Provisioning, got status={st1:?}"
    );

    let es_path = format!("/apis/external-secrets.io/v1/namespaces/{ns}/externalsecrets/{es_name}");
    let mut es = cluster
        .get(&es_path)
        .expect("managed ExternalSecret present");
    assert_eq!(
        es["spec"]["target"]["deletionPolicy"].as_str(),
        Some("Retain"),
        "mock should simulate ESO CRD defaults on stored ExternalSecret"
    );
    es["status"] = json!({
        "conditions": [{ "type": "Ready", "status": "True", "reason": "SecretSynced" }]
    });
    cluster.put(&es_path, es);
    cluster.put(
        &format!("/api/v1/namespaces/{ns}/secrets/{es_name}"),
        json!({
            "apiVersion": "v1",
            "kind": "Secret",
            "metadata": { "name": es_name, "namespace": ns },
            "data": {
                "WADDLE_SESSION_KEY": b64.encode("session-secret-key-at-least-32-bytes-long"),
                "WADDLE_OCCUPANT_ID_SECRET": b64.encode("occupant-secret-key-at-least-32-bytes-long"),
                "WADDLE_S3_ACCESS_KEY_ID": b64.encode("minioadmin"),
                "WADDLE_S3_SECRET_ACCESS_KEY": b64.encode("miniosecret"),
                "WADDLE_CLUSTERING_KEYPAIR_POOL": b64.encode(keypool_csv),
            }
        }),
    );

    reconcile_single(Arc::new(cluster.get_waddle(ns, name)), Arc::clone(&ctx))
        .await
        .expect("ESO CRD defaults must not trap Provisioning; workload must apply");
    assert_eq!(
        cluster.get_waddle(ns, name).status.expect("st").phase,
        WaddleServerPhase::Reconciling
    );

    let np_path =
        format!("/apis/networking.k8s.io/v1/namespaces/{ns}/networkpolicies/{name}-swarm");
    let np = cluster
        .get(&np_path)
        .expect("<name>-swarm NetworkPolicy applied");
    assert_eq!(np["metadata"]["name"].as_str(), Some("waddle-swarm"));

    let cm = cluster
        .get(&format!("/api/v1/namespaces/{ns}/configmaps/{name}-config"))
        .expect("ConfigMap created");
    assert_eq!(
        cm["data"]["WADDLE_DB_LINEAGE_ACTION"].as_str(),
        Some("enroll"),
        "spec.deployment.lineageAction must propagate in ExternalSecrets mode"
    );

    let mut dep = cluster
        .get(&format!("/apis/apps/v1/namespaces/{ns}/deployments/{name}"))
        .expect("deployment created");
    let gen = dep["metadata"]["generation"].as_i64().unwrap_or(1);
    dep["status"] = json!({
        "observedGeneration": gen,
        "replicas": 2,
        "updatedReplicas": 2,
        "readyReplicas": 2,
        "availableReplicas": 2,
        "conditions": [
            { "type": "Available", "status": "True", "reason": "MinimumReplicasAvailable" },
            { "type": "Progressing", "status": "True", "reason": "NewReplicaSetAvailable" }
        ]
    });
    cluster.put(
        &format!("/apis/apps/v1/namespaces/{ns}/deployments/{name}"),
        dep,
    );
    reconcile_single(Arc::new(cluster.get_waddle(ns, name)), Arc::clone(&ctx))
        .await
        .expect("converge Ready");
    assert_eq!(
        cluster.get_waddle(ns, name).status.expect("st").phase,
        WaddleServerPhase::Ready
    );

    // Disable NetworkPolicy -> must delete `<name>-swarm` cleanly (not `<name>`).
    let mut updated_ws = cluster.get(&ws_path).expect("ws");
    updated_ws["spec"]["networkPolicy"]["enabled"] = json!(false);
    updated_ws["metadata"]["generation"] = json!(2);
    cluster.put(&ws_path, updated_ws);
    reconcile_single(Arc::new(cluster.get_waddle(ns, name)), Arc::clone(&ctx))
        .await
        .expect("disable netpol deletes <name>-swarm");
    assert!(
        cluster.get(&np_path).is_none(),
        "<name>-swarm NetworkPolicy must be deleted when networkPolicy.enabled=false"
    );
}

#[tokio::test]
async fn invalid_spec_skips_dependency_gets_and_stale_deadline_stays_reconciling() {
    let cluster = MockCluster::start().await;
    let ns = "sec";
    let name = "bad";
    let ws_path = format!("/apis/waddle.social/v1alpha1/namespaces/{ns}/waddleservers/{name}");

    cluster.put(
        &ws_path,
        json!({
            "apiVersion": "waddle.social/v1alpha1",
            "kind": "WaddleServer",
            "metadata": {
                "name": name,
                "namespace": ns,
                "uid": "eeeeeeee-1111-4222-8333-555555555555",
                "generation": 1
            },
            "spec": {
                "baseUrl": "https://sec.local",
                "xmpp": { "domain": "sec.local" },
                "storage": {
                    "backend": "Postgres",
                    "postgres": {
                        "mode": "External",
                        "external": { "secretName": "../../other-ns/secrets/stolen" }
                    }
                },
                "authz": {
                    "backend": "OpenFga",
                    "openfga": { "serviceName": "openfga" }
                },
                "secrets": { "mode": "Yolo" }
            }
        }),
    );

    let ctx = make_ctx(
        &cluster,
        true,
        discover_capabilities(&cluster.client()).await,
    );
    cluster.clear_gets();
    reconcile_single(Arc::new(cluster.get_waddle(ns, name)), Arc::clone(&ctx))
        .await
        .expect("invalid spec transitions cleanly to Failed without Kube path error");

    assert_eq!(
        cluster.get_waddle(ns, name).status.expect("st").phase,
        WaddleServerPhase::Failed
    );
    let gets = cluster.gets();
    assert!(
        gets.iter()
            .all(|p| !p.contains("/secrets/") && !p.contains("other-ns")),
        "invalid spec MUST NOT query Secrets or traversed namespaces, got gets={gets:?}"
    );

    // Part 2: Stale gen-1 ProgressDeadlineExceeded while gen-2 is waiting on observedGeneration=1.
    let name_stale = "rollout";
    let ws_stale_path =
        format!("/apis/waddle.social/v1alpha1/namespaces/{ns}/waddleservers/{name_stale}");
    let mut ws_stale = yolo_waddle_json(ns, name_stale);
    ws_stale["status"] = json!({
        "phase": "Reconciling",
        "replicas": 1,
        "readyReplicas": 0,
        "updatedReplicas": 0,
        "readySummary": "0/1",
        "dependencies": {
            "storage": { "phase": "Ready", "reason": "Ready" },
            "authz": { "phase": "Ready", "reason": "Ready" },
            "secrets": { "phase": "Ready", "reason": "Ready" }
        }
    });
    cluster.put(&ws_stale_path, ws_stale);
    seed_healthy_cnpg_and_openfga(&cluster, ns);

    reconcile_single(
        Arc::new(cluster.get_waddle(ns, name_stale)),
        Arc::clone(&ctx),
    )
    .await
    .expect("create YOLO secret");
    reconcile_single(
        Arc::new(cluster.get_waddle(ns, name_stale)),
        Arc::clone(&ctx),
    )
    .await
    .expect("create workload");

    let dep_path = format!("/apis/apps/v1/namespaces/{ns}/deployments/{name_stale}");
    let mut dep = cluster.get(&dep_path).expect("dep exists");
    dep["metadata"]["generation"] = json!(2);
    dep["status"] = json!({
        "observedGeneration": 1,
        "replicas": 1,
        "updatedReplicas": 1,
        "readyReplicas": 0,
        "availableReplicas": 0,
        "conditions": [
            {
                "type": "Progressing",
                "status": "False",
                "reason": "ProgressDeadlineExceeded",
                "message": "ReplicaSet timed out on gen 1"
            }
        ]
    });
    cluster.put(&dep_path, dep);

    reconcile_single(
        Arc::new(cluster.get_waddle(ns, name_stale)),
        Arc::clone(&ctx),
    )
    .await
    .expect("stale ProgressDeadlineExceeded handled cleanly");
    assert_eq!(
        cluster.get_waddle(ns, name_stale).status.expect("st").phase,
        WaddleServerPhase::Reconciling,
        "stale gen-1 ProgressDeadlineExceeded while observedGeneration=1 < generation=2 must stay Reconciling"
    );
}

#[tokio::test]
async fn service_pg_secret_rotation_ownership_and_lease_deadline() {
    let cluster = MockCluster::start().await;
    let ns = "hardening";
    let name = "chat";
    let b64 = base64::engine::general_purpose::STANDARD;

    // 1. Bring a YOLO server to Ready.
    cluster.put(
        &format!("/apis/waddle.social/v1alpha1/namespaces/{ns}/waddleservers/{name}"),
        yolo_waddle_json(ns, name),
    );
    seed_healthy_cnpg_and_openfga(&cluster, ns);
    let ctx = make_ctx(
        &cluster,
        true,
        discover_capabilities(&cluster.client()).await,
    );
    reconcile_single(Arc::new(cluster.get_waddle(ns, name)), Arc::clone(&ctx))
        .await
        .expect("provision yolo secret");
    reconcile_single(Arc::new(cluster.get_waddle(ns, name)), Arc::clone(&ctx))
        .await
        .expect("create workload");
    mark_deployment_available(&cluster, ns, name);
    reconcile_single(Arc::new(cluster.get_waddle(ns, name)), Arc::clone(&ctx))
        .await
        .expect("converge Ready");
    assert_eq!(
        cluster.get_waddle(ns, name).status.expect("st").phase,
        WaddleServerPhase::Ready
    );

    // 2. Pre-existing Service/chat-headless owned by ANOTHER WaddleServer MUST NOT be deleted.
    let unrelated_svc_path = format!("/api/v1/namespaces/{ns}/services/{name}-headless");
    cluster.put(
        &unrelated_svc_path,
        json!({
            "apiVersion": "v1",
            "kind": "Service",
            "metadata": {
                "name": format!("{name}-headless"),
                "namespace": ns,
                "uid": "99999999-aaaa-4bbb-8ccc-dddddddddddd",
                "ownerReferences": [{
                    "apiVersion": "waddle.social/v1alpha1",
                    "kind": "WaddleServer",
                    "name": "chat-headless",
                    "uid": "other-owner-uid",
                    "controller": true
                }]
            }
        }),
    );

    // 3. Extra ConfigMap keys from other field managers must NOT trigger drift repairs,
    // while deleted HTTP Service, tampered operator ConfigMap keys, and out-of-band
    // Deployment field edits MUST self-heal.
    let http_svc_path = format!("/api/v1/namespaces/{ns}/services/{name}");
    let cm_path = format!("/api/v1/namespaces/{ns}/configmaps/{name}-config");
    let mut cm_extra = cluster.get(&cm_path).expect("cm");
    let orig_http_addr = cm_extra["data"]["WADDLE_HTTP_ADDR"]
        .as_str()
        .expect("WADDLE_HTTP_ADDR in ConfigMap")
        .to_owned();
    cm_extra["data"]["ADMIN_EXTRA_KEY"] = json!("kubectl-managed");
    cluster.put(&cm_path, cm_extra);

    cluster.clear_mutations();
    reconcile_single(Arc::new(cluster.get_waddle(ns, name)), Arc::clone(&ctx))
        .await
        .expect("extra ConfigMap key should stay Ready without rewrite");
    assert_eq!(
        cluster.get_waddle(ns, name).status.expect("st").phase,
        WaddleServerPhase::Ready,
        "extra non-operator ConfigMap keys must not trigger Reconciling loops"
    );
    assert!(
        cluster.mutations().is_empty(),
        "extra non-operator ConfigMap keys must cause zero mutations, got: {:?}",
        cluster.mutations()
    );

    cluster.delete(&http_svc_path);
    let mut cm_tampered = cluster.get(&cm_path).expect("cm");
    cm_tampered["data"]["WADDLE_HTTP_ADDR"] = json!("127.0.0.1:9999");
    cluster.put(&cm_path, cm_tampered);

    reconcile_single(Arc::new(cluster.get_waddle(ns, name)), Arc::clone(&ctx))
        .await
        .expect("detect Service deletion and ConfigMap tamper -> Reconciling");
    assert_eq!(
        cluster.get_waddle(ns, name).status.expect("st").phase,
        WaddleServerPhase::Reconciling
    );
    reconcile_single(Arc::new(cluster.get_waddle(ns, name)), Arc::clone(&ctx))
        .await
        .expect("self-heal workload and restore Service & ConfigMap");
    assert!(
        cluster.get(&http_svc_path).is_some(),
        "deleted HTTP Service must be recreated on repair"
    );
    let repaired_cm = cluster.get(&cm_path).expect("repaired cm");
    assert_eq!(
        repaired_cm["data"]["WADDLE_HTTP_ADDR"].as_str(),
        Some(orig_http_addr.as_str()),
        "tampered operator ConfigMap key must be reconciled back to desired value"
    );
    assert_eq!(
        repaired_cm["data"]["ADMIN_EXTRA_KEY"].as_str(),
        Some("kubectl-managed"),
        "SSA repair must preserve extra non-operator ConfigMap keys"
    );
    assert!(
        cluster.get(&unrelated_svc_path).is_some(),
        "non-owned Service/chat-headless MUST NOT be deleted"
    );

    mark_deployment_available(&cluster, ns, name);
    reconcile_single(Arc::new(cluster.get_waddle(ns, name)), Arc::clone(&ctx))
        .await
        .expect("return Ready");

    // 3b. Out-of-band Deployment field edits (e.g. terminationGracePeriodSeconds) must self-heal.
    let dep_path = format!("/apis/apps/v1/namespaces/{ns}/deployments/{name}");
    let mut tampered_dep = cluster.get(&dep_path).expect("dep");
    let expected_grace = tampered_dep["spec"]["template"]["spec"]["terminationGracePeriodSeconds"]
        .as_i64()
        .expect("expected terminationGracePeriodSeconds");
    tampered_dep["spec"]["template"]["spec"]["terminationGracePeriodSeconds"] = json!(999);
    cluster.put(&dep_path, tampered_dep);

    reconcile_single(Arc::new(cluster.get_waddle(ns, name)), Arc::clone(&ctx))
        .await
        .expect("detect out-of-band Deployment edit -> Reconciling");
    assert_eq!(
        cluster.get_waddle(ns, name).status.expect("st").phase,
        WaddleServerPhase::Reconciling
    );
    reconcile_single(Arc::new(cluster.get_waddle(ns, name)), Arc::clone(&ctx))
        .await
        .expect("repair Deployment terminationGracePeriodSeconds");
    let repaired_dep = cluster.get(&dep_path).expect("repaired dep");
    assert_eq!(
        repaired_dep["spec"]["template"]["spec"]["terminationGracePeriodSeconds"].as_i64(),
        Some(expected_grace),
        "tampered Deployment terminationGracePeriodSeconds must be reconciled back to desired value"
    );

    mark_deployment_available(&cluster, ns, name);
    reconcile_single(Arc::new(cluster.get_waddle(ns, name)), Arc::clone(&ctx))
        .await
        .expect("return Ready after Deployment repair");

    // 4. Rotate Postgres Secret pg-app -> pod template secrets-checksum MUST change.
    let prev_checksum = cluster.get(&dep_path).expect("dep")["spec"]["template"]["metadata"]
        ["annotations"]["waddle.social/secrets-checksum"]
        .as_str()
        .expect("prev checksum")
        .to_owned();
    cluster.put(
        &format!("/api/v1/namespaces/{ns}/secrets/pg-app"),
        json!({
            "apiVersion": "v1",
            "kind": "Secret",
            "metadata": { "name": "pg-app", "namespace": ns },
            "data": { "uri": b64.encode("postgres://u:NEW_PASS@pg-rw:5432/waddle") }
        }),
    );
    reconcile_single(Arc::new(cluster.get_waddle(ns, name)), Arc::clone(&ctx))
        .await
        .expect("detect PG secret rotation -> Reconciling");
    reconcile_single(Arc::new(cluster.get_waddle(ns, name)), Arc::clone(&ctx))
        .await
        .expect("apply new secrets-checksum");
    let new_checksum = cluster.get(&dep_path).expect("dep")["spec"]["template"]["metadata"]
        ["annotations"]["waddle.social/secrets-checksum"]
        .as_str()
        .expect("new checksum")
        .to_owned();
    assert_ne!(
        prev_checksum, new_checksum,
        "Postgres secret rotation MUST update waddle.social/secrets-checksum on Deployment"
    );

    // 5. Stalled Lease renewal server must trigger LeaderGuard leadership loss before TTL expiry.
    let (_shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let mut cfg = LeaderConfig::new(ns.to_owned(), "op-leader".to_owned(), "pod-a".to_owned());
    cfg.lease_duration_secs = 2;
    cfg.renew_interval = Duration::from_millis(100);
    cfg.retry_interval = Duration::from_millis(50);

    let mut guard = LeaderGuard::acquire(&cluster.client(), cfg, shutdown_rx, || {})
        .await
        .expect("acquire lease")
        .expect("lease guard returned");
    let fenced_handle = guard.fence();
    assert!(
        fenced_handle.is_valid(),
        "LeadershipFence must be valid immediately after lease acquisition"
    );
    let lost_rx = guard.take_lost_rx().expect("lost rx");
    cluster.set_stall_lease_puts(true);

    tokio::time::timeout(Duration::from_secs(3), lost_rx)
        .await
        .expect(
            "LeaderGuard must report lost leadership within deadline bound before 4s stall returns",
        )
        .expect("lost notification delivered");

    assert!(
        !fenced_handle.is_valid(),
        "LeadershipFence must be revoked when LeaderGuard loses leadership"
    );

    let fenced_ctx = Arc::new(ControllerContext {
        client: ctx.client.clone(),
        policy: ctx.policy.clone(),
        metrics: Arc::clone(&ctx.metrics),
        recorder: ctx.recorder.clone(),
        leadership: fenced_handle,
    });
    cluster.clear_mutations();
    let lost_err = reconcile_single(Arc::new(cluster.get_waddle(ns, name)), fenced_ctx)
        .await
        .expect_err("reconcile_single with revoked LeadershipFence must abort");
    assert!(
        matches!(lost_err, OperatorError::LeadershipLost),
        "expected LeadershipLost error, got: {lost_err:?}"
    );
    assert!(
        cluster.mutations().is_empty(),
        "revoked leader fence must perform zero Kubernetes writes, got: {:?}",
        cluster.mutations()
    );
}

#[derive(Default)]
struct MockOpenFgaServerState {
    stores: Vec<(String, String)>,
    store_creates: usize,
    store_deletes: Vec<String>,
    model_writes: usize,
    models: Vec<(String, String, Value)>,
    last_bearer: Option<String>,
}

async fn start_mock_openfga_server() -> (String, Arc<Mutex<MockOpenFgaServerState>>) {
    let state = Arc::new(Mutex::new(MockOpenFgaServerState::default()));
    let app = Router::new()
        .route(
            "/stores",
            get({
                let st = Arc::clone(&state);
                move |headers: axum::http::HeaderMap| {
                    let st = Arc::clone(&st);
                    async move {
                        let mut g = st.lock().expect("lock");
                        g.last_bearer = headers
                            .get(axum::http::header::AUTHORIZATION)
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_owned);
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
                }
            })
            .post({
                let st = Arc::clone(&state);
                move |Json(body): Json<Value>| {
                    let st = Arc::clone(&st);
                    async move {
                        let mut g = st.lock().expect("lock");
                        g.store_creates += 1;
                        let id = format!("01FGASTORE{:03}", g.store_creates);
                        let name = body["name"].as_str().unwrap_or("").to_owned();
                        g.stores.push((id.clone(), name.clone()));
                        (StatusCode::CREATED, Json(json!({ "id": id, "name": name })))
                    }
                }
            }),
        )
        .route(
            "/stores/{store_id}/authorization-models",
            get({
                let st = Arc::clone(&state);
                move |axum::extract::Path(store_id): axum::extract::Path<String>| {
                    let st = Arc::clone(&st);
                    async move {
                        let g = st.lock().expect("lock");
                        let models: Vec<Value> = g
                            .models
                            .iter()
                            .rev()
                            .filter(|(sid, _, _)| sid == &store_id)
                            .map(|(_, id, body)| {
                                let mut stored = body.clone();
                                stored["id"] = json!(id);
                                stored
                            })
                            .collect();
                        (
                            StatusCode::OK,
                            Json(json!({ "authorization_models": models })),
                        )
                    }
                }
            })
            .post({
                let st = Arc::clone(&state);
                move |axum::extract::Path(store_id): axum::extract::Path<String>,
                      Json(body): Json<Value>| {
                    let st = Arc::clone(&st);
                    async move {
                        let mut g = st.lock().expect("lock");
                        g.model_writes += 1;
                        let model_id = format!("01FGAMODEL{:03}", g.model_writes);
                        g.models.push((store_id, model_id.clone(), body));
                        (
                            StatusCode::CREATED,
                            Json(json!({ "authorization_model_id": model_id })),
                        )
                    }
                }
            }),
        )
        .route(
            "/stores/{store_id}",
            axum::routing::delete({
                let st = Arc::clone(&state);
                move |axum::extract::Path(store_id): axum::extract::Path<String>| {
                    let st = Arc::clone(&st);
                    async move {
                        let mut g = st.lock().expect("lock");
                        g.stores.retain(|(id, _)| id != &store_id);
                        g.store_deletes.push(store_id);
                        StatusCode::NO_CONTENT
                    }
                }
            }),
        );

    let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .expect("bind mock openfga");
    let addr = listener.local_addr().expect("local addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}"), state)
}

#[tokio::test]
async fn turso_openfga_broker_server_and_waddle_tenant_full_lifecycle() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let cluster = MockCluster::start().await;
    // Neither CNPG CRDs are installed — Turso + OpenFGA must work cleanly!
    cluster.set_crds_installed(false, true);

    let ns = "waddle-next";
    let server_name = "waddle";
    let tenant_cr_name = "waddle-social";
    let b64 = base64::engine::general_purpose::STANDARD;

    let ws_path =
        format!("/apis/waddle.social/v1alpha1/namespaces/{ns}/waddleservers/{server_name}");
    cluster.put(
        &ws_path,
        json!({
            "apiVersion": "waddle.social/v1alpha1",
            "kind": "WaddleServer",
            "metadata": {
                "name": server_name,
                "namespace": ns,
                "uid": "11111111-aaaa-4bbb-8ccc-000000000001",
                "generation": 1
            },
            "spec": {
                "replicas": 1,
                "updateStrategy": "Recreate",
                "baseUrl": "https://next.apps.waddle.chat",
                "xmpp": { "domain": "waddle.social" },
                "storage": {
                    "backend": "Turso",
                    "turso": { "dataDir": "/var/lib/waddle/tenants" }
                },
                "authz": {
                    "backend": "OpenFga",
                    "openfga": {
                        "serviceName": "openfga",
                        "port": 8080,
                        "scheme": "http",
                        "authSecretRef": { "name": "openfga-auth", "key": "preshared-key" },
                        "consistency": "higher_consistency"
                    }
                },
                "broker": {
                    "enabled": true,
                    "dataDir": "/var/lib/waddle/broker",
                    "kms": {
                        "provider": "Scaleway",
                        "scaleway": {
                            "baseUrl": "https://api.scaleway.com",
                            "region": "fr-par",
                            "projectId": "proj-waddle",
                            "authSecretRef": { "name": "scaleway-kms-secret", "key": "auth-token" }
                        }
                    }
                },
                "extensions": { "enabled": true },
                "secrets": {
                    "mode": "ExternalSecrets",
                    "externalSecrets": {
                        "externalSecretName": "waddle-runtime-secrets",
                        "apiVersion": "V1"
                    }
                }
            }
        }),
    );

    let wt_path =
        format!("/apis/waddle.social/v1alpha1/namespaces/{ns}/waddletenants/{tenant_cr_name}");
    cluster.put(
        &wt_path,
        json!({
            "apiVersion": "waddle.social/v1alpha1",
            "kind": "WaddleTenant",
            "metadata": {
                "name": tenant_cr_name,
                "namespace": ns,
                "uid": "22222222-aaaa-4bbb-8ccc-000000000002",
                "generation": 1
            },
            "spec": {
                "serverRef": { "name": server_name },
                "tenantId": "waddle.social",
                "placementMode": "SharedPool",
                "admins": ["rawkode@waddle.social", "icepuma@waddle.social", "randax@waddle.social"],
                "quotas": { "maxConcurrentConnections": 1000, "maxRooms": 200 },
                "extensions": {
                    "enabledPlugins": ["ai"],
                    "approvedProviders": ["openrouter"],
                    "zdrRequired": true
                }
            }
        }),
    );

    let caps = discover_capabilities(&cluster.client()).await;
    assert!(!caps.has_cnpg);
    let server_ctx = make_ctx(&cluster, false, caps);

    // 1. OpenFGA Service missing -> WaddleServer stays Pending.
    reconcile_single(
        Arc::new(cluster.get_waddle(ns, server_name)),
        Arc::clone(&server_ctx),
    )
    .await
    .expect("reconcile pending openfga");
    let st_pending = cluster.get_waddle(ns, server_name).status.expect("st");
    assert_eq!(st_pending.phase, WaddleServerPhase::Pending);
    assert_eq!(st_pending.dependencies.storage.reason, "Ready");
    assert_eq!(
        st_pending.dependencies.authz.reason,
        "OpenFGAServiceMissing"
    );

    // Seed OpenFGA Service, ready EndpointSlice, auth Secret, ESO ExternalSecret + Secret, and Scaleway KMS Secret.
    cluster.put(
        &format!("/api/v1/namespaces/{ns}/services/openfga"),
        json!({
            "apiVersion": "v1",
            "kind": "Service",
            "metadata": { "name": "openfga", "namespace": ns }
        }),
    );
    set_openfga_endpoints(&cluster, ns, "openfga", true);
    cluster.put(
        &format!("/api/v1/namespaces/{ns}/secrets/openfga-auth"),
        json!({
            "apiVersion": "v1",
            "kind": "Secret",
            "metadata": { "name": "openfga-auth", "namespace": ns },
            "data": { "preshared-key": b64.encode("openfga-secret-token") }
        }),
    );
    cluster.put(
        &format!("/api/v1/namespaces/{ns}/secrets/scaleway-kms-secret"),
        json!({
            "apiVersion": "v1",
            "kind": "Secret",
            "metadata": { "name": "scaleway-kms-secret", "namespace": ns },
            "data": { "auth-token": b64.encode("scw-kms-secret-token") }
        }),
    );
    cluster.put(
        &format!("/apis/external-secrets.io/v1/namespaces/{ns}/externalsecrets/waddle-runtime-secrets"),
        json!({
            "apiVersion": "external-secrets.io/v1",
            "kind": "ExternalSecret",
            "metadata": { "name": "waddle-runtime-secrets", "namespace": ns },
            "spec": { "target": { "name": "waddle-runtime-secrets" } },
            "status": { "conditions": [{ "type": "Ready", "status": "True", "reason": "SecretSynced" }] }
        }),
    );
    cluster.put(
        &format!("/api/v1/namespaces/{ns}/secrets/waddle-runtime-secrets"),
        json!({
            "apiVersion": "v1",
            "kind": "Secret",
            "metadata": { "name": "waddle-runtime-secrets", "namespace": ns },
            "data": {
                "WADDLE_SESSION_KEY": b64.encode("session-secret-key-at-least-32-bytes-long"),
                "WADDLE_OCCUPANT_ID_SECRET": b64.encode("occupant-secret-key-at-least-32-bytes-long")
            }
        }),
    );

    // 2. WaddleServer advances to Reconciling and creates ConfigMap + <name>-tenants + Deployment.
    reconcile_single(
        Arc::new(cluster.get_waddle(ns, server_name)),
        Arc::clone(&server_ctx),
    )
    .await
    .expect("reconcile turso+openfga workload");
    assert_eq!(
        cluster
            .get_waddle(ns, server_name)
            .status
            .expect("st")
            .phase,
        WaddleServerPhase::Reconciling
    );
    assert!(cluster
        .get(&format!(
            "/api/v1/namespaces/{ns}/configmaps/{server_name}-tenants"
        ))
        .is_some());

    // 3. WaddleTenant reconciles while server is still Reconciling -> stays Pending.
    let (mock_openfga_url, fga_state) = start_mock_openfga_server().await;
    let tenant_ctx = Arc::new(TenantControllerContext {
        client: cluster.client(),
        metrics: Arc::new(OperatorMetrics::new()),
        recorder: None,
        leadership: LeadershipFence::always_active(),
        openfga_endpoint_override: Some(mock_openfga_url),
    });

    reconcile_tenant(
        Arc::new(cluster.get_tenant(ns, tenant_cr_name)),
        Arc::clone(&tenant_ctx),
    )
    .await
    .expect("tenant pending while server reconciling");
    let wt_pending = cluster.get_tenant(ns, tenant_cr_name);
    assert_eq!(
        wt_pending.status.as_ref().expect("wt status").phase,
        WaddleTenantPhase::Pending
    );
    assert!(
        wt_pending
            .metadata
            .finalizers
            .as_deref()
            .unwrap_or(&[])
            .contains(&TENANT_FINALIZER.to_owned()),
        "tenant cleanup finalizer must be attached"
    );

    // 4. Mark WaddleServer Ready -> WaddleTenant provisions OpenFGA store/model + ConfigMaps + Ready.
    mark_deployment_available(&cluster, ns, server_name);
    reconcile_single(
        Arc::new(cluster.get_waddle(ns, server_name)),
        Arc::clone(&server_ctx),
    )
    .await
    .expect("server ready");
    assert_eq!(
        cluster
            .get_waddle(ns, server_name)
            .status
            .expect("st")
            .phase,
        WaddleServerPhase::Ready
    );

    reconcile_tenant(
        Arc::new(cluster.get_tenant(ns, tenant_cr_name)),
        Arc::clone(&tenant_ctx),
    )
    .await
    .expect("tenant ready");
    let wt_ready = cluster.get_tenant(ns, tenant_cr_name);
    let wt_status = wt_ready.status.as_ref().expect("wt status");
    assert_eq!(wt_status.phase, WaddleTenantPhase::Ready);
    assert_eq!(wt_status.openfga_store_id.as_deref(), Some("01FGASTORE001"));
    assert_eq!(wt_status.openfga_model_id.as_deref(), Some("01FGAMODEL001"));
    assert_eq!(wt_status.lease_epoch, Some(1));

    {
        let fg = fga_state.lock().expect("lock");
        assert_eq!(fg.store_creates, 1);
        assert_eq!(fg.model_writes, 1);
        assert_eq!(
            fg.last_bearer.as_deref(),
            Some("Bearer openfga-secret-token")
        );
    }

    // Verify per-tenant projection ConfigMap + server aggregated tenants ConfigMap.
    let proj_cm_path = format!("/api/v1/namespaces/{ns}/configmaps/waddle-tenant-{tenant_cr_name}");
    let proj_cm = cluster.get(&proj_cm_path).expect("projection ConfigMap");
    assert_eq!(
        proj_cm["metadata"]["labels"]["waddle.social/server"].as_str(),
        Some(server_name)
    );
    assert_eq!(
        proj_cm["metadata"]["labels"]["waddle.social/tenant"].as_str(),
        Some("waddle.social")
    );
    let proj_json: Value = serde_json::from_str(
        proj_cm["data"]["waddle.social.json"]
            .as_str()
            .expect("tenant json key"),
    )
    .expect("valid tenant projection json");
    assert_eq!(proj_json["tenantId"].as_str(), Some("waddle.social"));
    assert_eq!(proj_json["openfgaStoreId"].as_str(), Some("01FGASTORE001"));
    assert_eq!(proj_json["openfgaModelId"].as_str(), Some("01FGAMODEL001"));
    assert_eq!(
        proj_json["admins"],
        json!([
            "rawkode@waddle.social",
            "icepuma@waddle.social",
            "randax@waddle.social"
        ])
    );

    let agg_cm = cluster
        .get(&format!(
            "/api/v1/namespaces/{ns}/configmaps/{server_name}-tenants"
        ))
        .expect("server tenants ConfigMap");
    assert!(
        agg_cm["data"]["waddle.social.json"].as_str().is_some(),
        "server aggregated tenants ConfigMap must contain waddle.social.json"
    );

    // 5. Re-reconcile is idempotent (no duplicate OpenFGA calls, no status churn).
    reconcile_tenant(
        Arc::new(cluster.get_tenant(ns, tenant_cr_name)),
        Arc::clone(&tenant_ctx),
    )
    .await
    .expect("idempotent tenant reconcile");
    {
        let fg = fga_state.lock().expect("lock");
        assert_eq!(fg.store_creates, 1);
        assert_eq!(fg.model_writes, 1);
    }

    let agg_path = format!("/api/v1/namespaces/{ns}/configmaps/{server_name}-tenants");
    let desired_hash = {
        let model = waddle_operator::openfga_model::waddle_authorization_model().expect("model");
        waddle_operator::openfga_model::authorization_model_hash(&model)
    };
    assert_eq!(
        wt_status.openfga_model_hash.as_deref(),
        Some(desired_hash.as_str())
    );
    assert!(
        !wt_status
            .conditions
            .iter()
            .any(|c| c.type_ == "QuotasEnforced"),
        "the server enforces spec.quotas, so no QuotasEnforced condition is reported: {:?}",
        wt_status.conditions
    );
    assert!(wt_status
        .conditions
        .iter()
        .any(|c| c.type_ == "ExtensionPolicyEnforced" && c.status == "False"));
    assert!(tenant_ctx.metrics.render_prometheus().contains(
        "waddle_operator_tenant_phase{namespace=\"waddle-next\",name=\"waddle-social\",tenant=\"waddle.social\",phase=\"Ready\"} 1"
    ));

    // 5a. <server>-tenants is rebuilt from live tenants: a key without a live owner is dropped.
    let mut agg = cluster.get(&agg_path).expect("agg");
    agg["data"]["ghost.example.json"] = json!("{\"tenantId\":\"ghost.example\"}");
    cluster.put(&agg_path, agg);
    reconcile_tenant(
        Arc::new(cluster.get_tenant(ns, tenant_cr_name)),
        Arc::clone(&tenant_ctx),
    )
    .await
    .expect("rebuild aggregated tenants");
    let agg = cluster.get(&agg_path).expect("agg");
    assert!(agg["data"].get("ghost.example.json").is_none());
    assert!(agg["data"].get("waddle.social.json").is_some());

    // 5b. A status without the current model hash re-checks the store's latest model: the
    // same model is reused, a different one is replaced by the canonical model.
    let mut stale = cluster.get(&wt_path).expect("wt");
    stale["status"]["openfgaModelHash"] = json!("stale");
    cluster.put(&wt_path, stale);
    reconcile_tenant(
        Arc::new(cluster.get_tenant(ns, tenant_cr_name)),
        Arc::clone(&tenant_ctx),
    )
    .await
    .expect("model hash refresh");
    let refreshed = cluster.get_tenant(ns, tenant_cr_name).status.expect("st");
    assert_eq!(refreshed.openfga_model_id.as_deref(), Some("01FGAMODEL001"));
    assert_eq!(
        refreshed.openfga_model_hash.as_deref(),
        Some(desired_hash.as_str())
    );
    assert_eq!(fga_state.lock().expect("lock").model_writes, 1);

    fga_state.lock().expect("lock").models[0].2 =
        json!({ "schema_version": "1.2", "type_definitions": [{ "type": "user" }] });
    let mut stale = cluster.get(&wt_path).expect("wt");
    stale["status"]["openfgaModelHash"] = json!("from-an-older-operator");
    cluster.put(&wt_path, stale);
    reconcile_tenant(
        Arc::new(cluster.get_tenant(ns, tenant_cr_name)),
        Arc::clone(&tenant_ctx),
    )
    .await
    .expect("model upgrade");
    let upgraded = cluster.get_tenant(ns, tenant_cr_name).status.expect("st");
    assert_eq!(upgraded.openfga_model_id.as_deref(), Some("01FGAMODEL002"));
    assert_eq!(fga_state.lock().expect("lock").model_writes, 2);
    let upgraded_projection: Value = serde_json::from_str(
        cluster.get(&agg_path).expect("agg")["data"]["waddle.social.json"]
            .as_str()
            .expect("manifest"),
    )
    .expect("json");
    assert_eq!(upgraded_projection["openfgaModelId"], "01FGAMODEL002");

    // 5c. A tenant whose tenantId is another tenant's component domain is refused and
    // never projected.
    let squatter_path =
        format!("/apis/waddle.social/v1alpha1/namespaces/{ns}/waddletenants/muc-squatter");
    cluster.put(
        &squatter_path,
        json!({
            "apiVersion": "waddle.social/v1alpha1",
            "kind": "WaddleTenant",
            "metadata": { "name": "muc-squatter", "namespace": ns, "uid": "uid-squatter", "generation": 1 },
            "spec": {
                "serverRef": { "name": server_name },
                "tenantId": "muc.waddle.social",
                "admins": ["rawkode@muc.waddle.social"]
            }
        }),
    );
    // The serving tenant's projection ConfigMap is momentarily missing (first rollout of
    // this operator, or deleted out of band): another tenant's rebuild keeps its key.
    cluster.delete(&proj_cm_path);
    reconcile_tenant(
        Arc::new(cluster.get_tenant(ns, "muc-squatter")),
        Arc::clone(&tenant_ctx),
    )
    .await
    .expect("squatter degraded");
    assert!(
        cluster.get(&agg_path).expect("agg")["data"]
            .get("waddle.social.json")
            .is_some(),
        "a live tenant without a projection ConfigMap keeps its key"
    );
    reconcile_tenant(
        Arc::new(cluster.get_tenant(ns, tenant_cr_name)),
        Arc::clone(&tenant_ctx),
    )
    .await
    .expect("serving tenant restores its projection");
    assert!(cluster.get(&proj_cm_path).is_some());
    let squatter = cluster.get_tenant(ns, "muc-squatter").status.expect("st");
    assert_eq!(squatter.phase, WaddleTenantPhase::Degraded);
    assert!(squatter
        .conditions
        .iter()
        .any(|c| c.type_ == "Ready" && c.reason == "TenantIdConflict"));
    assert!(cluster
        .get(&format!(
            "/api/v1/namespaces/{ns}/configmaps/waddle-tenant-muc-squatter"
        ))
        .is_none_or(|cm| cm["data"].get("muc.waddle.social.json").is_none()));
    assert!(cluster.get(&agg_path).expect("agg")["data"]
        .get("muc.waddle.social.json")
        .is_none());
    cluster.delete(&squatter_path);

    // 6. Deletion cleans up projection ConfigMap, removes entry from <server>-tenants, and removes finalizer.
    let mut deleting_wt = cluster.get(&wt_path).expect("wt exists");
    deleting_wt["metadata"]["deletionTimestamp"] = json!("2026-11-26T21:00:00Z");
    cluster.put(&wt_path, deleting_wt);

    reconcile_tenant(
        Arc::new(cluster.get_tenant(ns, tenant_cr_name)),
        Arc::clone(&tenant_ctx),
    )
    .await
    .expect("tenant deletion cleanup");
    let wt_term = cluster.get_tenant(ns, tenant_cr_name);
    assert_eq!(
        wt_term.status.as_ref().expect("term status").phase,
        WaddleTenantPhase::Terminating
    );
    assert!(
        wt_term
            .metadata
            .finalizers
            .as_deref()
            .unwrap_or(&[])
            .is_empty(),
        "cleanup finalizer must be removed after deletion"
    );
    assert!(
        cluster.get(&proj_cm_path).is_none(),
        "projection ConfigMap must be deleted on tenant removal"
    );
    let agg_after = cluster
        .get(&format!(
            "/api/v1/namespaces/{ns}/configmaps/{server_name}-tenants"
        ))
        .expect("server tenants ConfigMap remains");
    assert!(
        agg_after["data"].get("waddle.social.json").is_none(),
        "deleted tenant entry must be removed from server aggregated tenants ConfigMap"
    );

    // Retain (the default) keeps the store and records a tombstone.
    let tombstones_path = format!("/api/v1/namespaces/{ns}/configmaps/waddle-tenant-tombstones");
    let tombstone: Value = serde_json::from_str(
        cluster.get(&tombstones_path).expect("tombstones")["data"]["waddle.social"]
            .as_str()
            .expect("tombstone"),
    )
    .expect("tombstone json");
    assert_eq!(tombstone["deletionPolicy"], "Retain");
    assert_eq!(tombstone["openfgaStoreId"], "01FGASTORE001");
    assert!(fga_state.lock().expect("lock").store_deletes.is_empty());
    assert!(!tenant_ctx
        .metrics
        .render_prometheus()
        .contains("name=\"waddle-social\""));

    // 7. Re-creating the tenantId is refused until the retained data is adopted explicitly.
    cluster.delete(&wt_path);
    let recreated_path =
        format!("/apis/waddle.social/v1alpha1/namespaces/{ns}/waddletenants/waddle-social-again");
    let recreated = json!({
        "apiVersion": "waddle.social/v1alpha1",
        "kind": "WaddleTenant",
        "metadata": { "name": "waddle-social-again", "namespace": ns, "uid": "uid-again", "generation": 1 },
        "spec": {
            "serverRef": { "name": server_name },
            "tenantId": "waddle.social",
            "admins": ["rawkode@waddle.social"]
        }
    });
    cluster.put(&recreated_path, recreated.clone());
    reconcile_tenant(
        Arc::new(cluster.get_tenant(ns, "waddle-social-again")),
        Arc::clone(&tenant_ctx),
    )
    .await
    .expect("recreated tenant refused");
    let refused = cluster
        .get_tenant(ns, "waddle-social-again")
        .status
        .expect("st");
    assert_eq!(refused.phase, WaddleTenantPhase::Degraded);
    assert!(refused
        .conditions
        .iter()
        .any(|c| c.type_ == "Ready" && c.reason == "RetainedDataExists"));
    assert!(cluster.get(&agg_path).expect("agg")["data"]
        .get("waddle.social.json")
        .is_none());

    let mut adopting = cluster.get(&recreated_path).expect("recreated");
    adopting["metadata"]["annotations"] = json!({ "waddle.social/adopt-retained-data": "true" });
    cluster.put(&recreated_path, adopting);
    reconcile_tenant(
        Arc::new(cluster.get_tenant(ns, "waddle-social-again")),
        Arc::clone(&tenant_ctx),
    )
    .await
    .expect("adopting tenant ready");
    let adopted = cluster
        .get_tenant(ns, "waddle-social-again")
        .status
        .expect("st");
    assert_eq!(adopted.phase, WaddleTenantPhase::Ready);
    assert_eq!(adopted.openfga_store_id.as_deref(), Some("01FGASTORE001"));
    assert_eq!(fga_state.lock().expect("lock").store_creates, 1);
    assert!(cluster.get(&tombstones_path).expect("tombstones")["data"]
        .get("waddle.social")
        .is_none());
    assert!(cluster.get(&agg_path).expect("agg")["data"]
        .get("waddle.social.json")
        .is_some());

    // 8. Purge deletes the store and hands the server a purge request.
    let mut purging = cluster.get(&recreated_path).expect("recreated");
    purging["spec"]["deletionPolicy"] = json!("Purge");
    purging["metadata"]["deletionTimestamp"] = json!("2026-11-28T09:00:00Z");
    cluster.put(&recreated_path, purging);
    reconcile_tenant(
        Arc::new(cluster.get_tenant(ns, "waddle-social-again")),
        Arc::clone(&tenant_ctx),
    )
    .await
    .expect("purge deletion");
    assert_eq!(
        fga_state.lock().expect("lock").store_deletes,
        vec!["01FGASTORE001".to_owned()]
    );
    let agg = cluster.get(&agg_path).expect("agg");
    assert!(agg["data"].get("waddle.social.json").is_none());
    let purge: Value = serde_json::from_str(
        agg["data"]["waddle.social.purge"]
            .as_str()
            .expect("purge request"),
    )
    .expect("purge json");
    assert_eq!(purge["tenantUid"], "uid-again");
    assert_eq!(purge["openfgaStoreDeleted"], true);
    let tombstone: Value = serde_json::from_str(
        cluster.get(&tombstones_path).expect("tombstones")["data"]["waddle.social"]
            .as_str()
            .expect("tombstone"),
    )
    .expect("tombstone json");
    assert_eq!(tombstone["deletionPolicy"], "Purge");

    // 9. After Purge, a sticky adopt annotation is not enough: reuse needs the purged
    // tenant's UID in waddle.social/confirm-purged, and then starts with a fresh store.
    cluster.delete(&recreated_path);
    let third_path =
        format!("/apis/waddle.social/v1alpha1/namespaces/{ns}/waddletenants/waddle-social-third");
    cluster.put(
        &third_path,
        json!({
            "apiVersion": "waddle.social/v1alpha1",
            "kind": "WaddleTenant",
            "metadata": {
                "name": "waddle-social-third", "namespace": ns, "uid": "uid-third", "generation": 1,
                "annotations": { "waddle.social/adopt-retained-data": "true" }
            },
            "spec": { "serverRef": { "name": server_name }, "tenantId": "waddle.social", "admins": ["rawkode@waddle.social"] }
        }),
    );
    reconcile_tenant(
        Arc::new(cluster.get_tenant(ns, "waddle-social-third")),
        Arc::clone(&tenant_ctx),
    )
    .await
    .expect("purge pending");
    assert!(cluster
        .get_tenant(ns, "waddle-social-third")
        .status
        .expect("st")
        .conditions
        .iter()
        .any(|c| c.type_ == "Ready" && c.reason == "PurgePending"));

    let mut confirming = cluster.get(&third_path).expect("third");
    confirming["metadata"]["annotations"] = json!({ "waddle.social/confirm-purged": "uid-again" });
    cluster.put(&third_path, confirming);
    reconcile_tenant(
        Arc::new(cluster.get_tenant(ns, "waddle-social-third")),
        Arc::clone(&tenant_ctx),
    )
    .await
    .expect("purge confirmed");
    let fresh = cluster
        .get_tenant(ns, "waddle-social-third")
        .status
        .expect("st");
    assert_eq!(fresh.phase, WaddleTenantPhase::Ready);
    assert_eq!(fresh.openfga_store_id.as_deref(), Some("01FGASTORE002"));
    let agg = cluster.get(&agg_path).expect("agg");
    assert!(agg["data"].get("waddle.social.purge").is_none());
    assert!(agg["data"].get("waddle.social.json").is_some());
}

fn seed_ready_ingress_server_and_gateway(cluster: &MockCluster, ns: &str, server_name: &str) {
    let b64 = base64::engine::general_purpose::STANDARD;
    cluster.put(
        &format!("/apis/waddle.social/v1alpha1/namespaces/{ns}/waddleservers/{server_name}"),
        json!({
            "apiVersion": "waddle.social/v1alpha1",
            "kind": "WaddleServer",
            "metadata": {
                "name": server_name,
                "namespace": ns,
                "uid": "11111111-aaaa-4bbb-8ccc-000000000010",
                "generation": 1
            },
            "spec": {
                "replicas": 1,
                "updateStrategy": "Recreate",
                "baseUrl": "https://next.apps.waddle.chat",
                "xmpp": { "domain": "waddle.social" },
                "storage": {
                    "backend": "Turso",
                    "turso": { "dataDir": "/var/lib/waddle/tenants" }
                },
                "authz": {
                    "backend": "OpenFga",
                    "openfga": {
                        "serviceName": "openfga",
                        "port": 8080,
                        "scheme": "http",
                        "authSecretRef": { "name": "openfga-auth", "key": "api-token" }
                    }
                },
                "secrets": {
                    "mode": "ExternalSecrets",
                    "externalSecrets": {
                        "externalSecretName": "waddle-runtime-secrets",
                        "apiVersion": "V1"
                    }
                },
                "ingress": {
                    "enabled": true,
                    "gatewayRef": { "name": "waddle-gateway", "namespace": "default" },
                    "managedBaseDomain": "waddle.social",
                    "managedWildcardHttpsSection": "https-waddle-tenants",
                    "managedWildcardHttpSection": "http-waddle-tenants",
                    "byoHttpSection": "http-byo-tenants",
                    "targetIps": ["51.159.109.202"],
                    "tlsClusterIssuer": "letsencrypt-production"
                }
            },
            "status": {
                "phase": "Ready",
                "observedGeneration": 1,
                "replicas": 1,
                "readyReplicas": 1,
                "updatedReplicas": 1,
                "readySummary": "1/1"
            }
        }),
    );
    cluster.put(
        &format!("/api/v1/namespaces/{ns}/secrets/openfga-auth"),
        json!({
            "apiVersion": "v1",
            "kind": "Secret",
            "metadata": { "name": "openfga-auth", "namespace": ns },
            "data": { "api-token": b64.encode("openfga-secret-token") }
        }),
    );
    cluster.put(
        "/apis/gateway.networking.k8s.io/v1/namespaces/default/gateways/waddle-gateway",
        json!({
            "apiVersion": "gateway.networking.k8s.io/v1",
            "kind": "Gateway",
            "metadata": {
                "name": "waddle-gateway",
                "namespace": "default",
                "managedFields": [{
                    "manager": "kustomize-controller",
                    "operation": "Apply",
                    "fieldsV1": {
                        "f:spec": {
                            "f:listeners": {
                                "k:{\"name\":\"https-xmpp\"}": {},
                                "k:{\"name\":\"https-waddle-tenants\"}": {},
                                "k:{\"name\":\"http-waddle-tenants\"}": {},
                                "k:{\"name\":\"http-byo-tenants\"}": {}
                            }
                        }
                    }
                }]
            },
            "spec": {
                "gatewayClassName": "cilium",
                "listeners": [
                    { "name": "https-xmpp", "protocol": "HTTPS", "port": 443, "hostname": "xmpp.waddle.social" },
                    { "name": "https-waddle-tenants", "protocol": "HTTPS", "port": 443, "hostname": "*.waddle.social" },
                    { "name": "http-waddle-tenants", "protocol": "HTTP", "port": 80, "hostname": "*.waddle.social" },
                    { "name": "http-byo-tenants", "protocol": "HTTP", "port": 80 }
                ]
            }
        }),
    );
}

#[tokio::test]
async fn tenant_calls_outside_server_bounds_are_degraded_without_writing_the_edit() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let cluster = MockCluster::start().await;
    let ns = "waddle-next";
    let server_name = "waddle";
    let tenant_name = "calls-policy";

    seed_ready_ingress_server_and_gateway(&cluster, ns, server_name);
    let server_path =
        format!("/apis/waddle.social/v1alpha1/namespaces/{ns}/waddleservers/{server_name}");
    let mut server = cluster.get(&server_path).expect("server");
    server["spec"]["calls"] = json!({ "maxRecordingRetentionDays": 120 });
    cluster.put(&server_path, server.clone());

    let (mock_openfga_url, _) = start_mock_openfga_server().await;
    let ctx = Arc::new(TenantControllerContext {
        client: cluster.client(),
        metrics: Arc::new(OperatorMetrics::new()),
        recorder: None,
        leadership: LeadershipFence::always_active(),
        openfga_endpoint_override: Some(mock_openfga_url),
    });
    let tenant_path =
        format!("/apis/waddle.social/v1alpha1/namespaces/{ns}/waddletenants/{tenant_name}");
    cluster.put(
        &tenant_path,
        json!({
            "apiVersion": "waddle.social/v1alpha1",
            "kind": "WaddleTenant",
            "metadata": { "name": tenant_name, "namespace": ns, "uid": "uid-calls", "generation": 1 },
            "spec": {
                "serverRef": { "name": server_name },
                "tenantId": "calls.example",
                "admins": ["admin@calls.example"],
                "ingress": { "mode": "Disabled" },
                "calls": { "recordingRetentionDays": 121 }
            }
        }),
    );
    let projection_path = format!("/api/v1/namespaces/{ns}/configmaps/waddle-tenant-{tenant_name}");
    let aggregate_path = format!("/api/v1/namespaces/{ns}/configmaps/{server_name}-tenants");
    let reconcile = || async {
        reconcile_tenant(
            Arc::new(cluster.get_tenant(ns, tenant_name)),
            Arc::clone(&ctx),
        )
        .await
        .expect("reconcile calls policy");
    };
    let assert_degraded = || {
        let status = cluster.get_tenant(ns, tenant_name).status.expect("status");
        assert_eq!(status.phase, WaddleTenantPhase::Degraded);
        assert!(status.conditions.iter().any(|c| c.type_ == "CallsValid"
            && c.status == "False"
            && c.reason == "InvalidCalls"
            && c.message.contains("recordingRetentionDays")));
    };

    reconcile().await;
    assert_degraded();
    assert!(cluster.get(&projection_path).is_none());
    assert!(cluster
        .get(&aggregate_path)
        .is_none_or(|cm| cm["data"].get("calls.example.json").is_none()));

    // Fix the spec, then try to edit the already-admitted settings outside the bounds.
    let mut fixed = cluster.get(&tenant_path).expect("tenant");
    fixed["spec"]["calls"]["recordingRetentionDays"] = json!(120);
    cluster.put(&tenant_path, fixed);
    reconcile().await;
    let projection = cluster.get(&projection_path).expect("admitted projection");
    let aggregate = cluster.get(&aggregate_path).expect("admitted aggregate");
    assert_eq!(
        cluster
            .get_tenant(ns, tenant_name)
            .status
            .expect("status")
            .phase,
        WaddleTenantPhase::Ready
    );
    let mut edited = cluster.get(&tenant_path).expect("tenant");
    edited["spec"]["calls"]["recordingRetentionDays"] = json!(121);
    cluster.put(&tenant_path, edited);
    reconcile().await;
    assert_degraded();
    assert_eq!(
        cluster.get(&projection_path).expect("projection"),
        projection
    );
    assert_eq!(cluster.get(&aggregate_path).expect("aggregate"), aggregate);

    // Restore the admitted spec, then tighten the server bound so the tenant
    // becomes invalid solely because the server's policy changed.
    let mut restored = cluster.get(&tenant_path).expect("tenant");
    restored["spec"]["calls"]["recordingRetentionDays"] = json!(120);
    cluster.put(&tenant_path, restored);
    reconcile().await;
    assert_eq!(
        cluster
            .get_tenant(ns, tenant_name)
            .status
            .expect("status")
            .phase,
        WaddleTenantPhase::Ready
    );
    let projection = cluster.get(&projection_path).expect("restored projection");
    assert_eq!(cluster.get(&aggregate_path).expect("aggregate"), aggregate);
    server["spec"]["calls"]["maxRecordingRetentionDays"] = json!(119);
    cluster.put(&server_path, server.clone());
    reconcile().await;
    assert_degraded();
    assert_eq!(
        cluster.get(&projection_path).expect("projection"),
        projection
    );
    assert_eq!(cluster.get(&aggregate_path).expect("aggregate"), aggregate);

    // Another reconciliation can rebuild the aggregate under the tightened
    // bounds. It must continue serving the admitted manifest unchanged.
    let tightened: WaddleServer = serde_json::from_value(server).expect("server");
    waddle_operator::tenant_projection::sync_server_tenants_config_map(
        &ctx.client,
        ns,
        server_name,
        Some(&tightened),
        &ctx.leadership,
    )
    .await
    .expect("rebuild aggregate under tightened bounds");
    assert_eq!(cluster.get(&aggregate_path).expect("aggregate"), aggregate);
}

#[tokio::test]
async fn tenant_managed_subdomain_and_byo_custom_domain_ingress_lifecycle_and_safety() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let cluster = MockCluster::start().await;
    let ns = "waddle-next";
    let server_name = "waddle";
    let b64 = base64::engine::general_purpose::STANDARD;

    seed_ready_ingress_server_and_gateway(&cluster, ns, server_name);
    let (mock_openfga_url, _) = start_mock_openfga_server().await;
    let tenant_ctx = Arc::new(TenantControllerContext {
        client: cluster.client(),
        metrics: Arc::new(OperatorMetrics::new()),
        recorder: None,
        leadership: LeadershipFence::always_active(),
        openfga_endpoint_override: Some(mock_openfga_url),
    });

    // 1. ManagedSubdomain tenant (example.waddle.social): HTTPRoutes + DNSEndpoint, ZERO Gateway mutation.
    let managed_cr = "example-waddle-social";
    let managed_path =
        format!("/apis/waddle.social/v1alpha1/namespaces/{ns}/waddletenants/{managed_cr}");
    cluster.put(
        &managed_path,
        json!({
            "apiVersion": "waddle.social/v1alpha1",
            "kind": "WaddleTenant",
            "metadata": {
                "name": managed_cr,
                "namespace": ns,
                "uid": "uid-managed-1",
                "generation": 1
            },
            "spec": {
                "serverRef": { "name": server_name },
                "tenantId": "example.waddle.social",
                "admins": ["rawkode@example.waddle.social"],
                "ingress": { "mode": "ManagedSubdomain" }
            }
        }),
    );

    cluster.clear_mutations();
    reconcile_tenant(
        Arc::new(cluster.get_tenant(ns, managed_cr)),
        Arc::clone(&tenant_ctx),
    )
    .await
    .expect("managed tenant reconcile");
    let wt_managed = cluster.get_tenant(ns, managed_cr);
    let st_managed = wt_managed.status.as_ref().expect("status");
    assert_eq!(st_managed.phase, WaddleTenantPhase::Ready);
    assert_eq!(st_managed.hostnames, vec!["example.waddle.social"]);
    assert!(
        !cluster
            .mutations()
            .iter()
            .any(|(_, p)| p.contains("/gateways/")),
        "ManagedSubdomain MUST NOT mutate Gateway"
    );
    let managed_https = cluster
        .get(&format!(
            "/apis/gateway.networking.k8s.io/v1/namespaces/{ns}/httproutes/waddle-tenant-{managed_cr}-https"
        ))
        .expect("managed https route");
    assert_eq!(
        managed_https["spec"]["parentRefs"][0]["sectionName"],
        "https-waddle-tenants"
    );
    let managed_dns = cluster
        .get(&format!(
            "/apis/externaldns.k8s.io/v1alpha1/namespaces/{ns}/dnsendpoints/waddle-tenant-{managed_cr}"
        ))
        .expect("managed dnsendpoint");
    assert_eq!(
        managed_dns["spec"]["endpoints"][0]["dnsName"],
        "example.waddle.social"
    );
    assert_eq!(
        managed_dns["spec"]["endpoints"][0]["targets"],
        json!(["51.159.109.202"])
    );

    // 2. CustomDomain (BYO) tenant (waddle.rawkode.chat): gated on Certificate Ready + exact-Secret ReferenceGrant.
    let byo_cr = "waddle-rawkode-chat";
    let byo_path = format!("/apis/waddle.social/v1alpha1/namespaces/{ns}/waddletenants/{byo_cr}");
    cluster.put(
        &byo_path,
        json!({
            "apiVersion": "waddle.social/v1alpha1",
            "kind": "WaddleTenant",
            "metadata": {
                "name": byo_cr,
                "namespace": ns,
                "uid": "uid-byo-1",
                "generation": 1
            },
            "spec": {
                "serverRef": { "name": server_name },
                "tenantId": "waddle.rawkode.chat",
                "admins": ["rawkode@waddle.rawkode.chat"],
                "auth": { "providers": [{
                    "id": "rawkode-academy",
                    "displayName": "Rawkode Academy",
                    "kind": "oidc",
                    "clientId": "waddle-rawkode-chat",
                    "scopes": ["openid", "profile", "email"],
                    "issuer": "https://id.rawkode.academy"
                }] },
                "ingress": { "mode": "CustomDomain" }
            }
        }),
    );

    cluster.clear_mutations();
    reconcile_tenant(
        Arc::new(cluster.get_tenant(ns, byo_cr)),
        Arc::clone(&tenant_ctx),
    )
    .await
    .expect("byo pass 1 waiting for cert");
    let wt_byo_p1 = cluster.get_tenant(ns, byo_cr);
    assert_eq!(
        wt_byo_p1.status.as_ref().expect("st").phase,
        WaddleTenantPhase::Provisioning
    );
    assert!(
        !cluster
            .mutations()
            .iter()
            .any(|(_, p)| p.contains("/gateways/")),
        "BYO tenant MUST NOT patch Gateway before Certificate is Ready"
    );
    assert!(
        cluster
            .get(&format!(
                "/apis/gateway.networking.k8s.io/v1/namespaces/{ns}/httproutes/waddle-tenant-{byo_cr}-https"
            ))
            .is_none(),
        "BYO HTTPS route must wait for Certificate Ready"
    );
    let cert_path =
        format!("/apis/cert-manager.io/v1/namespaces/{ns}/certificates/waddle-tenant-{byo_cr}-tls");
    let grant_path = format!(
        "/apis/gateway.networking.k8s.io/v1beta1/namespaces/{ns}/referencegrants/waddle-tenant-{byo_cr}-tls-grant"
    );
    assert!(cluster.get(&cert_path).is_some(), "Certificate created");
    let grant = cluster.get(&grant_path).expect("ReferenceGrant created");
    assert_eq!(
        grant["spec"]["to"][0]["name"],
        format!("waddle-tenant-{byo_cr}-tls"),
        "ReferenceGrant MUST pin exact Secret name"
    );

    // Mark Certificate Ready=True and populate TLS Secret.
    let mut cert = cluster.get(&cert_path).expect("cert");
    cert["status"] = json!({
        "conditions": [{ "type": "Ready", "status": "True", "reason": "Ready" }]
    });
    cluster.put(&cert_path, cert);
    cluster.put(
        &format!("/api/v1/namespaces/{ns}/secrets/waddle-tenant-{byo_cr}-tls"),
        json!({
            "apiVersion": "v1",
            "kind": "Secret",
            "metadata": { "name": format!("waddle-tenant-{byo_cr}-tls"), "namespace": ns },
            "data": {
                "tls.crt": b64.encode("CERT-PEM"),
                "tls.key": b64.encode("KEY-PEM")
            }
        }),
    );

    reconcile_tenant(
        Arc::new(cluster.get_tenant(ns, byo_cr)),
        Arc::clone(&tenant_ctx),
    )
    .await
    .expect("byo pass 2 ready");
    let wt_byo_ready = cluster.get_tenant(ns, byo_cr);
    assert_eq!(
        wt_byo_ready.status.as_ref().expect("st").phase,
        WaddleTenantPhase::Ready
    );
    let gw_after = cluster
        .get("/apis/gateway.networking.k8s.io/v1/namespaces/default/gateways/waddle-gateway")
        .expect("gateway");
    let listener_names: Vec<&str> = gw_after["spec"]["listeners"]
        .as_array()
        .expect("listeners")
        .iter()
        .filter_map(|l| l["name"].as_str())
        .collect();
    let expected_byo_listener =
        waddle_operator::tenant_ingress::byo_listener_name("waddle.rawkode.chat");
    assert!(listener_names.contains(&"https-xmpp"));
    assert!(listener_names.contains(&"https-waddle-tenants"));
    assert!(listener_names.contains(&expected_byo_listener.as_str()));
    assert!(
        cluster
            .get(&format!(
                "/apis/externaldns.k8s.io/v1alpha1/namespaces/{ns}/dnsendpoints/waddle-tenant-{byo_cr}"
            ))
            .is_none(),
        "BYO tenant MUST NOT create DNSEndpoint"
    );
    let byo_https = cluster
        .get(&format!(
            "/apis/gateway.networking.k8s.io/v1/namespaces/{ns}/httproutes/waddle-tenant-{byo_cr}-https"
        ))
        .expect("byo https route");
    assert_eq!(
        byo_https["spec"]["parentRefs"][0]["sectionName"],
        expected_byo_listener
    );
    let byo_redirect = cluster
        .get(&format!(
            "/apis/gateway.networking.k8s.io/v1/namespaces/{ns}/httproutes/waddle-tenant-{byo_cr}-http-redirect"
        ))
        .expect("byo redirect route");
    assert_eq!(
        byo_redirect["spec"]["parentRefs"][0]["sectionName"],
        "http-byo-tenants"
    );
    let byo_status = cluster.get_tenant(ns, byo_cr).status.expect("st");
    assert_eq!(
        byo_status.auth_redirect_uris,
        vec!["https://waddle.rawkode.chat/api/auth/callback"]
    );
    assert!(byo_status
        .dns_records
        .iter()
        .any(|r| r.name == "waddle.rawkode.chat"
            && r.record_type == "A"
            && r.targets == vec!["51.159.109.202"]
            && r.managed_by == TenantDnsRecordManagement::Manual));
    assert!(byo_status
        .conditions
        .iter()
        .any(|c| c.type_ == "DnsReady" && c.reason == "ManualDnsRequired"));
    let managed_status = cluster.get_tenant(ns, managed_cr).status.expect("st");
    assert!(managed_status
        .dns_records
        .iter()
        .all(|r| r.managed_by == TenantDnsRecordManagement::ExternalDns));

    // 3. Duplicate hostname conflict across sibling WaddleTenants -> Degraded/HostnameConflict.
    let dup_cr = "dup-example";
    let dup_path = format!("/apis/waddle.social/v1alpha1/namespaces/{ns}/waddletenants/{dup_cr}");
    cluster.put(
        &dup_path,
        json!({
            "apiVersion": "waddle.social/v1alpha1",
            "kind": "WaddleTenant",
            "metadata": {
                "name": dup_cr,
                "namespace": ns,
                "uid": "uid-dup-1",
                "generation": 1
            },
            "spec": {
                "serverRef": { "name": server_name },
                "tenantId": "other.example.org",
                "admins": ["rawkode@other.example.org"],
                "ingress": {
                    "mode": "ManagedSubdomain",
                    "hostnames": ["example.waddle.social"]
                }
            }
        }),
    );
    reconcile_tenant(
        Arc::new(cluster.get_tenant(ns, dup_cr)),
        Arc::clone(&tenant_ctx),
    )
    .await
    .expect("duplicate tenant degraded");
    let st_dup = cluster.get_tenant(ns, dup_cr).status.expect("dup status");
    assert_eq!(st_dup.phase, WaddleTenantPhase::Degraded);
    assert!(st_dup
        .conditions
        .iter()
        .any(|c| c.type_ == "IngressReady" && c.reason == "HostnameConflict"));

    // 4. Deleting BYO tenant removes ONLY its Gateway listener + ingress resources while keeping static listeners intact.
    let mut deleting_byo = cluster.get(&byo_path).expect("byo");
    deleting_byo["metadata"]["deletionTimestamp"] = json!("2026-11-27T22:20:00Z");
    cluster.put(&byo_path, deleting_byo);

    reconcile_tenant(
        Arc::new(cluster.get_tenant(ns, byo_cr)),
        Arc::clone(&tenant_ctx),
    )
    .await
    .expect("byo deletion cleanup");
    let gw_cleaned = cluster
        .get("/apis/gateway.networking.k8s.io/v1/namespaces/default/gateways/waddle-gateway")
        .expect("gateway");
    let cleaned_names: Vec<&str> = gw_cleaned["spec"]["listeners"]
        .as_array()
        .expect("listeners")
        .iter()
        .filter_map(|l| l["name"].as_str())
        .collect();
    assert!(
        !cleaned_names.contains(&expected_byo_listener.as_str()),
        "deleted BYO listener must be removed from Gateway"
    );
    assert!(
        cleaned_names.contains(&"https-xmpp") && cleaned_names.contains(&"https-waddle-tenants"),
        "Flux static listeners MUST survive BYO tenant deletion"
    );
    assert!(cluster.get(&cert_path).is_none(), "Certificate deleted");
    assert!(cluster.get(&grant_path).is_none(), "ReferenceGrant deleted");
    assert!(
        cluster
            .get(&format!(
                "/apis/gateway.networking.k8s.io/v1/namespaces/{ns}/httproutes/waddle-tenant-{byo_cr}-https"
            ))
            .is_none(),
        "BYO HTTPS route deleted"
    );

    // 5. Switching ingress mode removes the previous mode's resources without deleting the tenant.
    let switch_cr = "example-org";
    let switch_path =
        format!("/apis/waddle.social/v1alpha1/namespaces/{ns}/waddletenants/{switch_cr}");
    cluster.put(
        &switch_path,
        json!({
            "apiVersion": "waddle.social/v1alpha1",
            "kind": "WaddleTenant",
            "metadata": { "name": switch_cr, "namespace": ns, "uid": "uid-switch-1", "generation": 1 },
            "spec": {
                "serverRef": { "name": server_name },
                "tenantId": "example.org",
                "admins": ["rawkode@example.org"],
                "ingress": { "mode": "CustomDomain", "hostnames": ["chat.example.org"] }
            }
        }),
    );
    reconcile_tenant(
        Arc::new(cluster.get_tenant(ns, switch_cr)),
        Arc::clone(&tenant_ctx),
    )
    .await
    .expect("switch tenant pass 1");
    let switch_cert_path = format!(
        "/apis/cert-manager.io/v1/namespaces/{ns}/certificates/waddle-tenant-{switch_cr}-tls"
    );
    let mut switch_cert = cluster.get(&switch_cert_path).expect("cert");
    switch_cert["status"] = json!({ "conditions": [{ "type": "Ready", "status": "True" }] });
    cluster.put(&switch_cert_path, switch_cert);
    cluster.put(
        &format!("/api/v1/namespaces/{ns}/secrets/waddle-tenant-{switch_cr}-tls"),
        json!({
            "apiVersion": "v1",
            "kind": "Secret",
            "metadata": { "name": format!("waddle-tenant-{switch_cr}-tls"), "namespace": ns },
            "data": { "tls.crt": b64.encode("CERT"), "tls.key": b64.encode("KEY") }
        }),
    );
    reconcile_tenant(
        Arc::new(cluster.get_tenant(ns, switch_cr)),
        Arc::clone(&tenant_ctx),
    )
    .await
    .expect("switch tenant ready");
    let switch_listener = waddle_operator::tenant_ingress::byo_listener_name("chat.example.org");
    let listeners_of = |cluster: &MockCluster| -> Vec<String> {
        cluster
            .get("/apis/gateway.networking.k8s.io/v1/namespaces/default/gateways/waddle-gateway")
            .expect("gateway")["spec"]["listeners"]
            .as_array()
            .expect("listeners")
            .iter()
            .filter_map(|l| l["name"].as_str().map(str::to_owned))
            .collect()
    };
    assert!(listeners_of(&cluster).contains(&switch_listener));

    let mut disabled = cluster.get(&switch_path).expect("switch tenant");
    disabled["spec"]["ingress"]["mode"] = json!("Disabled");
    cluster.put(&switch_path, disabled);
    reconcile_tenant(
        Arc::new(cluster.get_tenant(ns, switch_cr)),
        Arc::clone(&tenant_ctx),
    )
    .await
    .expect("switch tenant disabled");
    let switched = cluster.get_tenant(ns, switch_cr).status.expect("st");
    assert_eq!(switched.phase, WaddleTenantPhase::Ready);
    assert!(!listeners_of(&cluster).contains(&switch_listener));
    assert!(listeners_of(&cluster).contains(&"https-xmpp".to_owned()));
    assert!(
        cluster.get(&switch_cert_path).is_none(),
        "stale Certificate deleted"
    );
    assert!(cluster
        .get(&format!(
            "/apis/gateway.networking.k8s.io/v1beta1/namespaces/{ns}/referencegrants/waddle-tenant-{switch_cr}-tls-grant"
        ))
        .is_none());
    assert!(cluster
        .get(&format!(
            "/apis/gateway.networking.k8s.io/v1/namespaces/{ns}/httproutes/waddle-tenant-{switch_cr}-https"
        ))
        .is_none());
    assert!(
        cluster
            .get(&format!(
                "/api/v1/namespaces/{ns}/configmaps/{server_name}-tenants"
            ))
            .expect("agg")["data"]
            .get("example.org.json")
            .is_some(),
        "a Disabled tenant is still projected"
    );

    // ManagedSubdomain -> Disabled drops the HTTPRoutes and the DNSEndpoint.
    let mut managed_disabled = cluster.get(&managed_path).expect("managed");
    managed_disabled["spec"]["ingress"]["mode"] = json!("Disabled");
    cluster.put(&managed_path, managed_disabled);
    reconcile_tenant(
        Arc::new(cluster.get_tenant(ns, managed_cr)),
        Arc::clone(&tenant_ctx),
    )
    .await
    .expect("managed tenant disabled");
    assert!(cluster
        .get(&format!(
            "/apis/externaldns.k8s.io/v1alpha1/namespaces/{ns}/dnsendpoints/waddle-tenant-{managed_cr}"
        ))
        .is_none());
    assert!(cluster
        .get(&format!(
            "/apis/gateway.networking.k8s.io/v1/namespaces/{ns}/httproutes/waddle-tenant-{managed_cr}-https"
        ))
        .is_none());
}

/// Regression: a replica waiting on another replica's Lease must report ready as a
/// standby. If readiness waited for leadership, a `RollingUpdate` Deployment would
/// deadlock: the new pod never becomes ready, so the old leader is never terminated
/// and never releases the Lease.
#[tokio::test]
async fn standby_replica_reports_ready_and_takes_over_when_leader_releases() {
    let cluster = MockCluster::start().await;
    let ns = "standby-ns";

    let leader_cfg = |holder: &str| {
        let mut cfg = LeaderConfig::new(ns.to_owned(), "op-leader".to_owned(), holder.to_owned());
        cfg.lease_duration_secs = 30;
        cfg.renew_interval = Duration::from_millis(200);
        cfg.retry_interval = Duration::from_millis(50);
        cfg
    };

    let (_leader_shutdown_tx, leader_shutdown_rx) = tokio::sync::watch::channel(false);
    let leader = LeaderGuard::acquire(
        &cluster.client(),
        leader_cfg("pod-old"),
        leader_shutdown_rx,
        || panic!("first replica must acquire the free Lease without standing by"),
    )
    .await
    .expect("acquire lease")
    .expect("lease guard returned");

    let health = Arc::new(HealthState::new(Arc::new(OperatorMetrics::new())));
    assert!(!health.is_ready(), "health starts not ready");

    let (standby_tx, mut standby_rx) = tokio::sync::mpsc::unbounded_channel();
    let standby_health = Arc::clone(&health);
    let (_standby_shutdown_tx, standby_shutdown_rx) = tokio::sync::watch::channel(false);
    let client = cluster.client();
    let standby = tokio::spawn(async move {
        LeaderGuard::acquire(
            &client,
            leader_cfg("pod-new"),
            standby_shutdown_rx,
            move || {
                standby_health.set_ready(true);
                let _ = standby_tx.send(());
            },
        )
        .await
    });

    tokio::time::timeout(Duration::from_secs(3), standby_rx.recv())
        .await
        .expect("standby hook must run while another replica holds the Lease")
        .expect("standby notification delivered");
    assert!(
        health.is_ready(),
        "standby replica must report ready so the rollout can progress"
    );
    let ready = probe_router(Arc::clone(&health))
        .oneshot(
            Request::builder()
                .uri("/readyz")
                .body(axum::body::Body::empty())
                .expect("readyz request"),
        )
        .await
        .expect("readyz response");
    assert_eq!(
        ready.status(),
        StatusCode::OK,
        "/readyz is 200 for a standby"
    );
    assert!(
        !standby.is_finished(),
        "standby must not acquire a held Lease"
    );

    leader.release().await;

    let promoted = tokio::time::timeout(Duration::from_secs(3), standby)
        .await
        .expect("standby must acquire the Lease after the leader releases it")
        .expect("standby task joined")
        .expect("standby acquire succeeded")
        .expect("standby acquired leadership");
    assert!(
        promoted.fence().is_valid(),
        "promoted standby holds a valid leadership fence"
    );
}
