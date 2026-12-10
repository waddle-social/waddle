//! Integration tests for Kubernetes resource builders and hash stability.

use std::collections::BTreeMap;

use k8s_openapi::ByteString;
use serde_json::json;
use waddle_operator::bindings::{
    AuthzBinding, OpenFgaBinding, PostgresBinding, ResolvedRuntimeBindings, StorageBinding,
};
use waddle_operator::external_crds::DiscoveredEsoVersion;
use waddle_operator::resources::{
    build_config_map, build_deployment, build_headless_service, build_http_service,
    build_managed_external_secret, build_network_policy, build_pdb, build_pvc, build_s2s_service,
    build_service_account, build_tenants_config_map, build_yolo_secret, compute_workload_hash,
    config_map_digest, fill_missing_yolo_keys, managed_external_secret_drifted,
    ANNOTATION_SPEC_HASH, KEY_DEPLOYMENT_UUID, KEY_OCCUPANT_ID_SECRET, KEY_SESSION_KEY,
    TENANTS_MOUNT_PATH,
};
use waddle_operator::tenant_secrets::{TenantSecretMount, ANNOTATION_TENANT_SECRETS_CHECKSUM};
use waddle_operator::yolo::{
    generate_base64_secret_48, generate_ed25519_seed_base64, validate_keypair_pool, RedactedSecret,
};
use waddle_operator_crd::{validate_spec, ContentDigest, ServerCallsSpec, WaddleServer};

const EXTENSION_DIGEST: &str =
    "sha256:1111111111111111111111111111111111111111111111111111111111111111";

fn sample_eso_clustered_server() -> WaddleServer {
    serde_json::from_value(json!({
        "apiVersion": "waddle.social/v1alpha1",
        "kind": "WaddleServer",
        "metadata": {
            "name": "waddle-prod",
            "namespace": "waddle",
            "uid": "11111111-2222-4333-8444-555555555555"
        },
        "spec": {
            "baseUrl": "https://waddle.example",
            "xmpp": {
                "domain": "waddle.example",
                "publicWebsocketUrl": "wss://waddle.example/xmpp-websocket",
                "tlsSecretName": "waddle-xmpp-tls"
            },
            "storage": {
                "backend": "Postgres",
                "postgres": {
                    "mode": "CloudNativePg",
                    "cnpg": { "clusterName": "waddle-pg" },
                    "restrictedRuntime": {
                        "enabled": true,
                        "releaseGitSha": "0123456789abcdef0123456789abcdef01234567",
                        "schema": "waddle",
                        "databaseHost": "waddle-pg-rw",
                        "databasePort": 5432,
                        "databaseName": "waddle",
                        "caSecretName": "waddle-pg-ca",
                        "caSecretKey": "ca.crt",
                        "runtimeCredentialSecret": "waddle-pg-runtime-creds",
                        "runtimeCredentialKey": "password",
                        "handoffConfigMapName": "waddle-pg-handoff",
                        "roles": {
                            "migratorLogin": "waddle_migrator",
                            "schemaOwner": "waddle_owner",
                            "runtimeLogin": "waddle_runtime",
                            "attestorInstallerLogin": "waddle_attestor_installer",
                            "attestorDefinerRole": "waddle_attestor_definer",
                            "attestorSchema": "waddle_attestor"
                        }
                    }
                }
            },
            "authz": {
                "backend": "OpenFga",
                "openfga": { "serviceName": "openfga" }
            },
            "secrets": {
                "mode": "ExternalSecrets",
                "externalSecrets": {
                    "apiVersion": "Auto",
                    "clusteringKeypoolSecretName": "waddle-keypool",
                    "extraSecretRefs": ["waddle-extra-env"],
                    "managed": {
                        "secretStoreRef": { "kind": "ClusterSecretStore", "name": "vault-backend" },
                        "refreshInterval": "30m",
                        "remoteRefs": {
                            "sessionKey": { "key": "waddle/prod", "property": "session_key" },
                            "occupantIdSecret": { "key": "waddle/prod", "property": "occupant_id" }
                        }
                    },
                    "apnsSecretRef": {
                        "secretName": "waddle-apns",
                        "secretKey": "AuthKey.p8",
                        "teamId": "TEAM123456",
                        "keyId": "KEY1234567",
                        "bundleId": "social.waddle.app"
                    }
                }
            },
            "deployment": {
                "uuid": "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee"
            },
            "s3": {
                "endpoint": "https://s3.example",
                "bucket": "waddle-uploads"
            },
            "s2s": {
                "enabled": true,
                "configMapName": "waddle-s2s-config"
            },
            "clustering": {
                "enabled": true,
                "enrolledKeyCount": 4,
                "keypairHeadroom": 1
            },
            "persistence": {
                "enabled": true,
                "accessModes": ["ReadWriteMany"],
                "size": "20Gi"
            }
        }
    }))
    .expect("valid WaddleServer JSON")
}

#[test]
fn deployment_and_companion_manifests_match_waddle_server_contracts() {
    let ws = sample_eso_clustered_server();
    let validated = validate_spec(&ws.spec).expect("spec must validate");
    let rr = ws
        .spec
        .storage
        .postgres
        .as_ref()
        .and_then(|pg| pg.restricted_runtime.clone())
        .expect("restricted runtime present");

    let bindings = ResolvedRuntimeBindings {
        storage: StorageBinding::Postgres(PostgresBinding::RestrictedRuntime {
            spec: Box::new(rr),
        }),
        authz: AuthzBinding::OpenFga(OpenFgaBinding {
            endpoint: "http://openfga:8080".to_owned(),
            consistency: "higher_consistency".to_owned(),
            auth_secret_ref: None,
        }),
        runtime_secret_name: "waddle-prod-runtime-secrets".to_owned(),
        extra_secret_refs: vec!["waddle-extra-env".to_owned()],
        clustering_keypool_secret_name: Some("waddle-keypool".to_owned()),
        deployment_uuid: ws.spec.deployment.uuid.clone(),
        lineage_action: None,
        secrets_checksum: Some(
            ContentDigest::try_new(&"a".repeat(64)).expect("64 hex chars valid"),
        ),
        session_key_fingerprint: Some(
            ContentDigest::try_new(&"b".repeat(64)).expect("64 hex chars valid"),
        ),
        occupant_id_fingerprint: Some(
            ContentDigest::try_new(&"c".repeat(64)).expect("64 hex chars valid"),
        ),
        eso_api_version: Some(DiscoveredEsoVersion::V1),
        tenant_secret_mounts: Vec::new(),
        s2s_tls_mounts: Vec::new(),
        s2s_config_checksum: None,
    };

    let sa = build_service_account(&ws).expect("sa");
    assert_eq!(sa.metadata.name.as_deref(), Some("waddle-prod"));
    assert_eq!(sa.automount_service_account_token, Some(false));

    let cm = build_config_map(&ws, &bindings).expect("configmap");
    let cm_data = cm.data.as_ref().expect("cm data");
    assert_eq!(
        cm_data.get("WADDLE_STORAGE").map(String::as_str),
        Some("tenant-turso")
    );
    assert_eq!(
        cm_data.get("WADDLE_TURSO_DATA_DIR").map(String::as_str),
        Some("/var/lib/waddle/tenants")
    );
    assert!(!cm_data.contains_key("WADDLE_DB_DRIVER"));
    assert_eq!(
        cm_data.get("WADDLE_AUTHZ_BACKEND").map(String::as_str),
        Some("openfga")
    );
    assert_eq!(
        cm_data.get("WADDLE_S2S_CONFIG_FILE").map(String::as_str),
        Some("/etc/waddle/s2s/s2s.toml")
    );
    assert_eq!(
        cm_data.get("WADDLE_S3_BUCKET").map(String::as_str),
        Some("waddle-uploads")
    );
    assert_eq!(
        cm_data.get("WADDLE_HTTP_ADDR").map(String::as_str),
        Some("0.0.0.0:3000")
    );
    let cm_digest = config_map_digest(&cm).expect("digest");

    let dep = build_deployment(&ws, &validated, &bindings, &cm_digest).expect("deployment");
    let dep_spec = dep.spec.as_ref().expect("dep spec");
    assert_eq!(
        dep_spec.replicas, None,
        "omitted spec.replicas must stay None for HPA compatibility"
    );

    let pod_spec = dep_spec.template.spec.as_ref().expect("pod spec");
    assert_eq!(
        pod_spec.termination_grace_period_seconds,
        Some(validated.termination_grace_period_seconds)
    );
    let container = &pod_spec.containers[0];
    let sec_ctx = container.security_context.as_ref().expect("sec ctx");
    assert_eq!(sec_ctx.run_as_non_root, Some(true));
    assert_eq!(sec_ctx.run_as_user, Some(1000));
    assert_eq!(sec_ctx.allow_privilege_escalation, Some(false));

    let env_from_secrets: Vec<&str> = container
        .env_from
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .filter_map(|ef| ef.secret_ref.as_ref().map(|sr| sr.name.as_str()))
        .collect();
    assert!(env_from_secrets.contains(&"waddle-prod-runtime-secrets"));
    assert!(env_from_secrets.contains(&"waddle-extra-env"));
    assert!(
        !env_from_secrets.contains(&"waddle-apns"),
        "APNs key MUST NOT be injected via envFrom"
    );

    let env_map: BTreeMap<&str, &k8s_openapi::api::core::v1::EnvVar> = container
        .env
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .map(|ev| (ev.name.as_str(), ev))
        .collect();
    let db_url = env_map["WADDLE_DATABASE_URL"]
        .value
        .as_deref()
        .expect("db url value");
    assert!(db_url.contains("sslmode=verify-full"));
    assert!(db_url.contains("sslrootcert=/etc/waddle/postgres-ca/ca.crt"));
    assert!(db_url.contains("search_path%3Dwaddle"));
    assert_eq!(
        env_map["WADDLE_APNS_KEY_PATH"].value.as_deref(),
        Some("/var/run/secrets/waddle-apns/AuthKey.p8")
    );
    assert_eq!(
        env_map["WADDLE_CLUSTERING_KEYPAIR_POOL"]
            .value_from
            .as_ref()
            .and_then(|vf| vf.secret_key_ref.as_ref())
            .map(|skr| skr.name.as_str()),
        Some("waddle-keypool")
    );

    let apns_vol = pod_spec
        .volumes
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .find(|v| v.name == "apns-auth-key")
        .expect("apns volume");
    assert_eq!(
        apns_vol.secret.as_ref().and_then(|s| s.default_mode),
        Some(0o440)
    );

    assert!(build_http_service(&ws).is_ok());
    assert!(build_headless_service(&ws).expect("headless").is_some());
    assert!(build_s2s_service(&ws).expect("s2s").is_some());
    assert!(build_pdb(&ws).expect("pdb").is_some());
    let np = build_network_policy(&ws)
        .expect("netpol")
        .expect("netpol present");
    assert_eq!(np.metadata.name.as_deref(), Some("waddle-prod-swarm"));
    let allowed_ports: Vec<i32> = np
        .spec
        .as_ref()
        .and_then(|s| s.ingress.as_ref())
        .into_iter()
        .flatten()
        .flat_map(|r| r.ports.as_deref().unwrap_or(&[]))
        .filter_map(|p| p.port.as_ref())
        .filter_map(|p| match p {
            k8s_openapi::apimachinery::pkg::util::intstr::IntOrString::Int(v) => Some(*v),
            k8s_openapi::apimachinery::pkg::util::intstr::IntOrString::String(_) => None,
        })
        .collect();
    assert!(allowed_ports.contains(&ws.spec.service.http_port));
    assert!(allowed_ports.contains(&7900));
    assert!(
        allowed_ports.contains(&5269),
        "clustered NetworkPolicy must allow S2S ingress port 5269, ports={allowed_ports:?}"
    );
    assert!(build_pvc(&ws).expect("pvc").is_some());

    let mut no_s2s_ws = ws.clone();
    no_s2s_ws.spec.s2s.enabled = false;
    let np_no_s2s = build_network_policy(&no_s2s_ws)
        .expect("netpol no s2s")
        .expect("netpol present");
    let ports_no_s2s: Vec<i32> = np_no_s2s
        .spec
        .as_ref()
        .and_then(|s| s.ingress.as_ref())
        .into_iter()
        .flatten()
        .flat_map(|r| r.ports.as_deref().unwrap_or(&[]))
        .filter_map(|p| p.port.as_ref())
        .filter_map(|p| match p {
            k8s_openapi::apimachinery::pkg::util::intstr::IntOrString::Int(v) => Some(*v),
            k8s_openapi::apimachinery::pkg::util::intstr::IntOrString::String(_) => None,
        })
        .collect();
    assert!(!ports_no_s2s.contains(&5269));

    let expected_hash = compute_workload_hash(&ws, dep_spec).expect("workload hash");
    assert_eq!(
        dep.metadata
            .annotations
            .as_ref()
            .and_then(|a| a.get(ANNOTATION_SPEC_HASH))
            .map(String::as_str),
        Some(expected_hash.as_str())
    );

    let mut service_edited_ws = ws.clone();
    service_edited_ws.spec.service.http_port = 8081;
    let custom_port_cm = build_config_map(&service_edited_ws, &bindings).expect("custom port cm");
    assert_eq!(
        custom_port_cm
            .data
            .as_ref()
            .and_then(|d| d.get("WADDLE_HTTP_ADDR"))
            .map(String::as_str),
        Some("0.0.0.0:8081")
    );

    let mut rolling_ws = ws.clone();
    rolling_ws.spec.update_strategy = waddle_operator_crd::UpdateStrategyKind::RollingUpdate;
    let rolling_val = validate_spec(&rolling_ws.spec).expect("rolling spec valid with RWX+S3");
    let rolling_dep = build_deployment(&rolling_ws, &rolling_val, &bindings, &cm_digest)
        .expect("rolling deployment");
    let rolling_cfg = rolling_dep
        .spec
        .as_ref()
        .and_then(|s| s.strategy.as_ref())
        .and_then(|s| s.rolling_update.as_ref())
        .expect("rollingUpdate strategy parameters must be populated");
    assert_eq!(
        rolling_cfg.max_surge,
        Some(k8s_openapi::apimachinery::pkg::util::intstr::IntOrString::Int(1))
    );
    assert_eq!(
        rolling_cfg.max_unavailable,
        Some(k8s_openapi::apimachinery::pkg::util::intstr::IntOrString::Int(0))
    );

    let service_changed_hash =
        build_deployment(&service_edited_ws, &validated, &bindings, &cm_digest)
            .expect("hash 2")
            .metadata
            .annotations
            .expect("ann 2")
            .get(ANNOTATION_SPEC_HASH)
            .cloned();
    assert_ne!(
        dep.metadata
            .annotations
            .as_ref()
            .and_then(|a| a.get(ANNOTATION_SPEC_HASH))
            .cloned(),
        service_changed_hash,
        "editing companion service port must change ANNOTATION_SPEC_HASH"
    );
}

#[test]
fn managed_external_secret_and_yolo_secret_preserve_keys_and_redact() {
    let ws = sample_eso_clustered_server();
    let es_v1 = build_managed_external_secret(&ws, DiscoveredEsoVersion::V1).expect("es v1");
    let es_v1beta1 =
        build_managed_external_secret(&ws, DiscoveredEsoVersion::V1Beta1).expect("es v1beta1");
    assert!(managed_external_secret_drifted(&es_v1, &es_v1beta1));
    assert!(!managed_external_secret_drifted(&es_v1, &es_v1));

    let mut live_with_eso_defaults = es_v1.clone();
    live_with_eso_defaults.data["spec"]["target"]["deletionPolicy"] = json!("Retain");
    if let Some(entries) = live_with_eso_defaults.data["spec"]["data"].as_array_mut() {
        for item in entries {
            item["remoteRef"]["conversionStrategy"] = json!("Default");
            item["remoteRef"]["decodingStrategy"] = json!("None");
            item["remoteRef"]["metadataPolicy"] = json!("None");
        }
    }
    assert!(
        !managed_external_secret_drifted(&live_with_eso_defaults, &es_v1),
        "ESO CRD schema defaults must not register as drift"
    );

    let mut real_drift = live_with_eso_defaults;
    real_drift.data["spec"]["refreshInterval"] = json!("5m");
    assert!(
        managed_external_secret_drifted(&real_drift, &es_v1),
        "changing refreshInterval must be detected as drift"
    );

    let yolo_ws: WaddleServer = serde_json::from_value(json!({
        "apiVersion": "waddle.social/v1alpha1",
        "kind": "WaddleServer",
        "metadata": {
            "name": "quick",
            "namespace": "dev",
            "uid": "22222222-3333-4444-8555-666666666666"
        },
        "spec": {
            "baseUrl": "https://quick.local",
            "xmpp": { "domain": "quick.local" },
            "storage": {
                "backend": "Postgres",
                "postgres": {
                    "mode": "CloudNativePg",
                    "cnpg": { "clusterName": "pg" }
                }
            },
            "authz": {
                "backend": "OpenFga",
                "openfga": { "serviceName": "openfga" }
            },
            "secrets": { "mode": "Yolo" }
        }
    }))
    .expect("yolo spec");

    let mut sec = build_yolo_secret(&yolo_ws).expect("yolo secret");
    let original_data = sec.data.clone().expect("data map");
    assert!(original_data[KEY_SESSION_KEY].0.len() >= 32);
    assert!(original_data[KEY_OCCUPANT_ID_SECRET].0.len() >= 32);
    assert!(!original_data[KEY_DEPLOYMENT_UUID].0.is_empty());

    assert!(
        !fill_missing_yolo_keys(&yolo_ws, &mut sec).expect("no-op backfill"),
        "existing valid keys must never be rotated"
    );
    assert_eq!(sec.data.as_ref().expect("data"), &original_data);

    sec.data
        .as_mut()
        .expect("data")
        .insert(KEY_DEPLOYMENT_UUID.to_owned(), ByteString(Vec::new()));
    assert!(fill_missing_yolo_keys(&yolo_ws, &mut sec).expect("uuid backfilled"));
    assert_eq!(
        sec.data.as_ref().expect("data")[KEY_SESSION_KEY],
        original_data[KEY_SESSION_KEY],
        "session key must stay unchanged while backfilling missing UUID"
    );

    let secret_wrapper = generate_base64_secret_48().expect("csprng secret");
    let raw = secret_wrapper.expose_secret().to_owned();
    let redacted = RedactedSecret::new(raw.clone());
    assert!(!format!("{redacted:?}").contains(&raw));

    let k1 = generate_ed25519_seed_base64().expect("seed 1");
    let k2 = generate_ed25519_seed_base64().expect("seed 2");
    assert_eq!(
        validate_keypair_pool(&format!("{},{}", k1.expose_secret(), k2.expose_secret()), 2)
            .expect("2 valid seeds"),
        2
    );
}

#[test]
fn turso_openfga_broker_extensions_builder_emits_exact_server_contract() {
    let ws: WaddleServer = serde_json::from_value(json!({
        "apiVersion": "waddle.social/v1alpha1",
        "kind": "WaddleServer",
        "metadata": {
            "name": "waddle",
            "namespace": "waddle-next",
            "uid": "33333333-4444-4555-8666-777777777777"
        },
        "spec": {
            "replicas": 1,
            "updateStrategy": "Recreate",
            "baseUrl": "https://next.apps.waddle.chat",
            "xmpp": {
                "domain": "waddle.social",
                "publicWebsocketUrl": "wss://next.apps.waddle.chat/xmpp-websocket"
            },
            "storage": {
                "backend": "Turso",
                "turso": {
                    "dataDir": "/var/lib/waddle/tenants"
                }
            },
            "authz": {
                "backend": "OpenFga",
                "openfga": {
                    "serviceName": "openfga",
                    "port": 8080,
                    "scheme": "http",
                    "authSecretRef": {
                        "name": "openfga-auth",
                        "key": "preshared-key"
                    },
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
                        "projectId": "proj-1234",
                        "authSecretRef": {
                            "name": "scaleway-kms-secret",
                            "key": "auth-token"
                        },
                        "rootKeyId": "key-5678"
                    }
                },
                "cellSpiffeId": "spiffe://waddle.social/cell/waddle-next"
            },
            "extensions": {
                "enabled": true,
                "cacheDir": "/var/lib/waddle/plugins",
                "modules": [{
                    "name": "link-board",
                    "registry": "ghcr.io/waddle-social/waddle/extensions/link-board",
                    "digest": EXTENSION_DIGEST,
                    "namespace": "urn:waddle:link-board:1",
                    "capabilityGrants": ["message.enrich", "launch"]
                }]
            },
            "secrets": {
                "mode": "ExternalSecrets",
                "externalSecrets": {
                    "externalSecretName": "waddle-runtime-secrets"
                }
            },
            "persistence": {
                "enabled": true,
                "storageClassName": "openebs-mayastor",
                "accessModes": ["ReadWriteOnce"],
                "size": "20Gi"
            }
        }
    }))
    .expect("valid Turso+OpenFGA+Broker spec");

    let validated = validate_spec(&ws.spec).expect("Turso+OpenFGA+Broker spec validates");
    let bindings = ResolvedRuntimeBindings {
        storage: StorageBinding::Turso {
            data_dir: "/var/lib/waddle/tenants".to_owned(),
        },
        authz: AuthzBinding::OpenFga(OpenFgaBinding {
            endpoint: "http://openfga:8080".to_owned(),
            consistency: "higher_consistency".to_owned(),
            auth_secret_ref: Some(("openfga-auth".to_owned(), "preshared-key".to_owned())),
        }),
        runtime_secret_name: "waddle-runtime-secrets".to_owned(),
        extra_secret_refs: Vec::new(),
        clustering_keypool_secret_name: None,
        deployment_uuid: None,
        lineage_action: None,
        secrets_checksum: Some(
            ContentDigest::try_new(&"d".repeat(64)).expect("64 hex chars valid"),
        ),
        session_key_fingerprint: None,
        occupant_id_fingerprint: None,
        eso_api_version: Some(DiscoveredEsoVersion::V1),
        tenant_secret_mounts: Vec::new(),
        s2s_tls_mounts: Vec::new(),
        s2s_config_checksum: None,
    };

    let cm = build_config_map(&ws, &bindings).expect("configmap");
    let data = cm.data.as_ref().expect("cm data");
    assert_eq!(
        data.get("WADDLE_STORAGE").map(String::as_str),
        Some("tenant-turso")
    );
    assert!(!data.contains_key("WADDLE_DB_DRIVER"));
    assert_eq!(
        data.get("WADDLE_TURSO_DATA_DIR").map(String::as_str),
        Some("/var/lib/waddle/tenants")
    );
    assert!(!data.contains_key("WADDLE_DATABASE_URL"));
    assert!(!data.contains_key("WADDLE_TURSO_RESERVED_FDS"));
    assert!(!data.contains_key("WADDLE_TURSO_RLIMIT_NOFILE"));
    assert_eq!(
        data.get("WADDLE_AUTHZ_BACKEND").map(String::as_str),
        Some("openfga")
    );
    assert_eq!(
        data.get("WADDLE_OPENFGA_ENDPOINT").map(String::as_str),
        Some("http://openfga:8080")
    );
    assert_eq!(
        data.get("WADDLE_OPENFGA_CONSISTENCY").map(String::as_str),
        Some("higher_consistency")
    );
    assert_eq!(
        data.get("WADDLE_BROKER_ENABLED").map(String::as_str),
        Some("true")
    );
    assert_eq!(
        data.get("WADDLE_BROKER_DATA_DIR").map(String::as_str),
        Some("/var/lib/waddle/broker")
    );
    assert_eq!(
        data.get("WADDLE_BROKER_ADMISSION_DB").map(String::as_str),
        Some("/var/lib/waddle/broker/admission.db")
    );
    assert_eq!(
        data.get("WADDLE_BROKER_KMS_PROVIDER").map(String::as_str),
        Some("scaleway")
    );
    assert_eq!(
        data.get("WADDLE_SCW_KMS_BASE_URL").map(String::as_str),
        Some("https://api.scaleway.com")
    );
    assert_eq!(
        data.get("WADDLE_SCW_KMS_REGION").map(String::as_str),
        Some("fr-par")
    );
    assert_eq!(
        data.get("WADDLE_SCW_KMS_PROJECT_ID").map(String::as_str),
        Some("proj-1234")
    );
    assert_eq!(
        data.get("WADDLE_SCW_KMS_ROOT_KEY_ID").map(String::as_str),
        Some("key-5678")
    );
    assert_eq!(
        data.get("WADDLE_CELL_SPIFFE_ID").map(String::as_str),
        Some("spiffe://waddle.social/cell/waddle-next")
    );
    assert!(!data.contains_key("WADDLE_EXTENSIONS_ENABLED"));
    assert!(!data.contains_key("WADDLE_EXTENSIONS_PLUGINS_DIR"));
    let catalog: serde_json::Value = serde_json::from_str(
        data.get("WADDLE_EXTENSIONS_JSON")
            .expect("WADDLE_EXTENSIONS_JSON"),
    )
    .expect("catalog is JSON");
    assert_eq!(
        catalog,
        json!({
            "enabled": true,
            "cacheDir": "/var/lib/waddle/plugins",
            "modules": [{
                "name": "link-board",
                "registry": "ghcr.io/waddle-social/waddle/extensions/link-board",
                "digest": EXTENSION_DIGEST,
                "namespace": "urn:waddle:link-board:1",
                "config": {},
                "capabilityGrants": ["message.enrich", "launch"],
                "allowedHttpOrigins": [],
                "providerRoomGrants": []
            }]
        })
    );
    assert_eq!(
        data.get("WADDLE_DEFAULT_TENANT_ID").map(String::as_str),
        Some("waddle.social")
    );
    assert_eq!(
        data.get("WADDLE_TENANTS_DIR").map(String::as_str),
        Some(TENANTS_MOUNT_PATH)
    );

    let tenants_cm = build_tenants_config_map(&ws).expect("tenants cm");
    assert_eq!(tenants_cm.metadata.name.as_deref(), Some("waddle-tenants"));

    let digest = config_map_digest(&cm).expect("digest");
    let dep = build_deployment(&ws, &validated, &bindings, &digest).expect("deployment");
    let pod_spec = dep.spec.expect("dep spec").template.spec.expect("pod spec");
    let container = &pod_spec.containers[0];
    let env_map: BTreeMap<&str, &k8s_openapi::api::core::v1::EnvVar> = container
        .env
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .map(|ev| (ev.name.as_str(), ev))
        .collect();

    assert!(
        !env_map.contains_key("WADDLE_DATABASE_URL"),
        "Turso mode emits no WADDLE_DATABASE_URL"
    );
    assert_eq!(
        env_map["WADDLE_OPENFGA_API_TOKEN"]
            .value_from
            .as_ref()
            .and_then(|vf| vf.secret_key_ref.as_ref())
            .map(|s| (s.name.as_str(), s.key.as_str())),
        Some(("openfga-auth", "preshared-key"))
    );
    assert_eq!(
        env_map["WADDLE_SCW_KMS_AUTH_TOKEN"]
            .value_from
            .as_ref()
            .and_then(|vf| vf.secret_key_ref.as_ref())
            .map(|s| (s.name.as_str(), s.key.as_str())),
        Some(("scaleway-kms-secret", "auth-token"))
    );

    let tenants_mount = container
        .volume_mounts
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .find(|m| m.mount_path == TENANTS_MOUNT_PATH)
        .expect("/etc/waddle/tenants mount present");
    assert_eq!(tenants_mount.read_only, Some(true));
    let tenants_vol = pod_spec
        .volumes
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .find(|v| v.name == tenants_mount.name)
        .expect("tenants volume present");
    assert_eq!(
        tenants_vol.config_map.as_ref().map(|cm| cm.name.as_str()),
        Some("waddle-tenants")
    );
}

fn extensions_server(extensions: serde_json::Value) -> WaddleServer {
    serde_json::from_value(extensions_server_json(extensions)).expect("valid extensions server")
}

fn extensions_server_json(extensions: serde_json::Value) -> serde_json::Value {
    json!({
        "apiVersion": "waddle.social/v1alpha1",
        "kind": "WaddleServer",
        "metadata": {
            "name": "waddle",
            "namespace": "waddle-next",
            "uid": "33333333-4444-4555-8666-777777777777"
        },
        "spec": {
            "replicas": 1,
            "updateStrategy": "Recreate",
            "baseUrl": "https://next.apps.waddle.chat",
            "xmpp": { "domain": "waddle.social" },
            "storage": { "backend": "Turso", "turso": { "dataDir": "/var/lib/waddle/tenants" } },
            "authz": {
                "backend": "OpenFga",
                "openfga": {
                    "serviceName": "openfga",
                    "port": 8080,
                    "scheme": "http",
                    "authSecretRef": { "name": "openfga-auth", "key": "api-token" }
                }
            },
            "extensions": extensions,
            "secrets": {
                "mode": "ExternalSecrets",
                "externalSecrets": { "externalSecretName": "waddle-runtime-secrets" }
            }
        }
    })
}

fn extensions_bindings() -> ResolvedRuntimeBindings {
    ResolvedRuntimeBindings {
        storage: StorageBinding::Turso {
            data_dir: "/var/lib/waddle/tenants".to_owned(),
        },
        authz: AuthzBinding::OpenFga(OpenFgaBinding {
            endpoint: "http://openfga:8080".to_owned(),
            consistency: "higher_consistency".to_owned(),
            auth_secret_ref: None,
        }),
        runtime_secret_name: "waddle-runtime-secrets".to_owned(),
        extra_secret_refs: Vec::new(),
        clustering_keypool_secret_name: None,
        deployment_uuid: None,
        lineage_action: None,
        secrets_checksum: None,
        session_key_fingerprint: None,
        occupant_id_fingerprint: None,
        eso_api_version: Some(DiscoveredEsoVersion::V1),
        tenant_secret_mounts: Vec::new(),
        s2s_tls_mounts: Vec::new(),
        s2s_config_checksum: None,
    }
}

fn extension_catalog(ws: &WaddleServer) -> Option<serde_json::Value> {
    let cm = build_config_map(ws, &extensions_bindings()).expect("configmap");
    cm.data
        .as_ref()
        .and_then(|data| data.get("WADDLE_EXTENSIONS_JSON"))
        .map(|raw| serde_json::from_str(raw).expect("catalog is JSON"))
}

/// A Secret in `extraSecretRefs` (or the runtime Secret) is an `envFrom`
/// source, and a later `envFrom` source overrides the ConfigMap. Only the
/// container's own `env` outranks every `envFrom` source, so the call bounds
/// the operator validates tenants against are pinned there, always.
#[test]
fn calls_bounds_are_pinned_in_the_container_env_over_any_secret() {
    let mut ws = sample_eso_clustered_server();
    let validated = validate_spec(&ws.spec).expect("spec must validate");
    let mut bindings = extensions_bindings();
    bindings.extra_secret_refs = vec!["operator-supplied-env".to_owned()];
    let keys = [
        "WADDLE_CALLS_MAX_RECORDING_RETENTION_DAYS",
        "WADDLE_AUDIT_RETENTION_MIN_DAYS",
        "WADDLE_CALLS_MAX_GUEST_INVITATION_LIFETIME_SECONDS",
    ];
    for (calls, expected) in [
        (ServerCallsSpec::default(), ["4294967295", "30", "604800"]),
        (
            ServerCallsSpec {
                max_recording_retention_days: Some(120),
                min_audit_retention_days: Some(45),
                max_guest_invitation_lifetime_seconds: Some(900),
            },
            ["120", "45", "900"],
        ),
    ] {
        ws.spec.calls = calls;
        let cm = build_config_map(&ws, &bindings).expect("configmap");
        let data = cm.data.as_ref().expect("configmap data");
        let digest = config_map_digest(&cm).expect("digest");
        let dep = build_deployment(&ws, &validated, &bindings, &digest).expect("deployment");
        let container = &dep
            .spec
            .expect("dep spec")
            .template
            .spec
            .expect("pod spec")
            .containers[0];
        let env = container.env.as_deref().unwrap_or(&[]);
        for (key, expected) in keys.into_iter().zip(expected) {
            assert!(
                !data.contains_key(key),
                "{key} has one source: the container env"
            );
            let pinned = env.iter().find(|ev| ev.name == key);
            assert_eq!(
                pinned.and_then(|ev| ev.value.as_deref()),
                Some(expected),
                "{key}"
            );
        }
    }
}

#[test]
fn extension_catalog_uses_server_wire_names_and_default_cache_dir() {
    let ws = extensions_server(json!({
        "modules": [{
            "name": "jev-judgments",
            "registry": "ghcr.io/waddle-social/waddle/extensions/jev-judgments",
            "digest": EXTENSION_DIGEST,
            "namespace": "urn:waddle:safety-scores:1",
            "config": { "provider": "openrouter", "model": "typesafe/jev-1.13" },
            "capabilityGrants": ["message.observe", "room.result.publish"],
            "roomObservation": {
                "generation": 3,
                "scope": { "kind": "rooms", "rooms": [] },
                "maxConcurrent": 8
            },
            "runtimeLimits": {
                "invocationTimeoutMs": 10000,
                "httpTimeoutMs": 4000,
                "httpMaxResponseBytes": 65536,
                "httpMaxRequests": 1
            }
        }, {
            "name": "github",
            "registry": "ghcr.io/waddle-social/waddle/extensions/github",
            "digest": EXTENSION_DIGEST,
            "namespace": "urn:waddle:web-integration:1",
            "providerRoomGrants": ["github-actions@muc.waddle.social"],
            "roomObservation": {
                "generation": 1,
                "scope": { "kind": "all-hosted-rooms" }
            },
            "capabilityGrants": ["message.observe"]
        }]
    }));
    let _validated = validate_spec(&ws.spec).expect("spec validates");
    ws.validate_cel().expect("CEL validates");
    let catalog = extension_catalog(&ws).expect("catalog rendered");
    assert_eq!(catalog["enabled"], json!(true));
    assert_eq!(catalog["cacheDir"], json!("/var/lib/waddle/extensions"));
    let jev = &catalog["modules"][0];
    // The server accepts camelCase aliases for the module's own keys only; observation and
    // limit members are snake_case and the scope tag is kebab-case on the wire.
    assert_eq!(
        jev["roomObservation"],
        json!({
            "generation": 3,
            "scope": { "kind": "rooms", "rooms": [] },
            "max_concurrent": 8
        })
    );
    assert_eq!(
        jev["runtimeLimits"],
        json!({
            "invocation_timeout_ms": 10000,
            "http_timeout_ms": 4000,
            "http_max_response_bytes": 65536,
            "http_max_requests": 1
        })
    );
    let github = &catalog["modules"][1];
    assert_eq!(
        github["roomObservation"]["scope"],
        json!({ "kind": "all-hosted-rooms" })
    );
    assert_eq!(
        github["providerRoomGrants"],
        json!(["github-actions@muc.waddle.social"])
    );
}

#[test]
fn extension_catalog_is_absent_without_spec_and_changes_the_config_digest() {
    let mut ws = extensions_server(json!({ "enabled": false }));
    let disabled = build_config_map(&ws, &extensions_bindings()).expect("configmap");
    assert_eq!(
        extension_catalog(&ws),
        Some(json!({
            "enabled": false,
            "cacheDir": "/var/lib/waddle/extensions",
            "modules": []
        }))
    );
    ws.spec.extensions = None;
    assert_eq!(extension_catalog(&ws), None);
    let none = build_config_map(&ws, &extensions_bindings()).expect("configmap");
    assert_ne!(
        config_map_digest(&disabled).expect("digest"),
        config_map_digest(&none).expect("digest"),
        "a catalog change must roll the pods"
    );
}

#[test]
fn extension_catalog_cannot_be_overridden_through_extra_env() {
    let mut ws = extensions_server(json!({}));
    ws.spec
        .extra_env
        .insert("WADDLE_EXTENSIONS_JSON".to_owned(), "{}".to_owned());
    let report = validate_spec(&ws.spec).expect_err("reserved key rejected");
    assert!(report.summary().contains("WADDLE_EXTENSIONS_JSON"));
}

#[test]
fn invalid_extension_modules_are_rejected_by_cel_and_operator_validation() {
    let module = |patch: serde_json::Value| {
        let mut base = json!({
            "name": "link-board",
            "registry": "ghcr.io/waddle-social/waddle/extensions/link-board",
            "digest": EXTENSION_DIGEST,
            "namespace": "urn:waddle:link-board:1"
        });
        base.as_object_mut()
            .expect("object")
            .extend(patch.as_object().expect("patch object").clone());
        base
    };
    let zero = format!("sha256:{}", "0".repeat(64));
    let cases: Vec<(&str, serde_json::Value)> = vec![
        (
            "mutable tag",
            json!({ "modules": [module(json!({ "registry": "ghcr.io/x/y:latest" }))] }),
        ),
        (
            "digest in registry",
            json!({ "modules": [module(json!({ "registry": format!("ghcr.io/x/y@{EXTENSION_DIGEST}") }))] }),
        ),
        (
            "short digest",
            json!({ "modules": [module(json!({ "digest": "sha256:abc" }))] }),
        ),
        (
            "uppercase digest",
            json!({ "modules": [module(json!({ "digest": format!("sha256:{}", "A".repeat(64)) }))] }),
        ),
        (
            "placeholder digest",
            json!({ "modules": [module(json!({ "digest": zero }))] }),
        ),
        (
            "official namespace",
            json!({ "modules": [module(json!({ "namespace": "urn:xmpp:mam:2" }))] }),
        ),
        (
            "bad plugin id",
            json!({ "modules": [module(json!({ "name": "Link_Board" }))] }),
        ),
        (
            "duplicate name",
            json!({ "modules": [module(json!({})), module(json!({ "namespace": "urn:waddle:other:1" }))] }),
        ),
        (
            "duplicate namespace",
            json!({ "modules": [module(json!({})), module(json!({ "name": "other" }))] }),
        ),
        (
            "unknown capability",
            json!({ "modules": [module(json!({ "capabilityGrants": ["admin.everything"] }))] }),
        ),
        (
            "http grant without origins",
            json!({ "modules": [module(json!({ "capabilityGrants": ["outbound.http.request"] }))] }),
        ),
        (
            "origins without http grant",
            json!({ "modules": [module(json!({ "allowedHttpOrigins": ["https://api.example.test"] }))] }),
        ),
        (
            "plain http origin",
            json!({ "modules": [module(json!({
                "capabilityGrants": ["outbound.http.request"],
                "allowedHttpOrigins": ["http://api.example.test"]
            }))] }),
        ),
        (
            "observation without grant",
            json!({ "modules": [module(json!({
                "roomObservation": { "generation": 1, "scope": { "kind": "all-hosted-rooms" } }
            }))] }),
        ),
        (
            "zero generation",
            json!({ "modules": [module(json!({
                "capabilityGrants": ["message.observe"],
                "roomObservation": { "generation": 0, "scope": { "kind": "all-hosted-rooms" } }
            }))] }),
        ),
        (
            "rooms scope without rooms",
            json!({ "modules": [module(json!({
                "capabilityGrants": ["message.observe"],
                "roomObservation": { "generation": 1, "scope": { "kind": "rooms" } }
            }))] }),
        ),
        (
            "all-hosted-rooms with rooms",
            json!({ "modules": [module(json!({
                "capabilityGrants": ["message.observe"],
                "roomObservation": { "generation": 1, "scope": {
                    "kind": "all-hosted-rooms", "rooms": ["a@muc.example.test"]
                } }
            }))] }),
        ),
        (
            "http timeout above invocation timeout",
            json!({ "modules": [module(json!({
                "runtimeLimits": { "invocationTimeoutMs": 1000, "httpTimeoutMs": 2000 }
            }))] }),
        ),
        (
            "default http timeout above invocation timeout",
            json!({ "modules": [module(json!({
                "runtimeLimits": { "invocationTimeoutMs": 1000 }
            }))] }),
        ),
        (
            "cache dir outside persistence",
            json!({ "cacheDir": "/tmp/extensions" }),
        ),
        ("relative cache dir", json!({ "cacheDir": "extensions" })),
        (
            "brokered module with api key",
            json!({ "modules": [module(json!({
                "name": "ai-chatbot",
                "config": { "model": "m", "api_key": "secret" }
            }))] }),
        ),
        (
            "ai-chatbot without model",
            json!({ "modules": [module(json!({ "name": "ai-chatbot" }))] }),
        ),
        (
            "jev with all hosted rooms",
            json!({ "modules": [module(json!({
                "name": "jev-judgments",
                "capabilityGrants": ["message.observe"],
                "roomObservation": { "generation": 1, "scope": { "kind": "all-hosted-rooms" } }
            }))] }),
        ),
    ];
    // Rules not covered by CEL: the CRD enforces ranges and enums through its OpenAPI schema,
    // module names and capability/room lists are unique through `x-kubernetes-list-type`
    // (a map keyed by `name`, and sets), which costs nothing against the CEL budget,
    // and the operator adds cross-field defaults, the persistence
    // mount, and the brokered-inference policy of the bundled modules).
    let operator_only = [
        "duplicate name",
        "zero generation",
        "duplicate namespace",
        "default http timeout above invocation timeout",
        "cache dir outside persistence",
        "brokered module with api key",
        "ai-chatbot without model",
        "jev with all hosted rooms",
    ];
    for (label, extensions) in cases {
        let Ok(ws) = serde_json::from_value::<WaddleServer>(extensions_server_json(extensions))
        else {
            assert_eq!(
                label, "unknown capability",
                "{label}: failed to deserialize"
            );
            continue;
        };
        assert!(
            validate_spec(&ws.spec).is_err(),
            "{label}: operator validation accepted the spec"
        );
        if !operator_only.contains(&label) {
            assert!(
                ws.validate_cel().is_err(),
                "{label}: CRD CEL accepted the spec"
            );
        }
    }
}

fn tenant_secret_deployment(
    mounts: Vec<TenantSecretMount>,
) -> (
    k8s_openapi::api::apps::v1::Deployment,
    BTreeMap<String, String>,
) {
    let ws: WaddleServer =
        serde_json::from_value(extensions_server_json(json!({}))).expect("valid WaddleServer JSON");
    let validated = validate_spec(&ws.spec).expect("spec must validate");
    let mut bindings = extensions_bindings();
    bindings.tenant_secret_mounts = mounts;
    let cm = build_config_map(&ws, &bindings).expect("configmap");
    let digest = config_map_digest(&cm).expect("digest");
    let dep = build_deployment(&ws, &validated, &bindings, &digest).expect("deployment");
    (dep, cm.data.expect("cm data"))
}

fn mount(tenant_id: &str, secret: &str) -> TenantSecretMount {
    TenantSecretMount {
        tenant_id: tenant_id.to_owned(),
        secret_name: secret.to_owned(),
    }
}

#[test]
fn tenant_secrets_dir_is_always_set_but_no_secret_ref_adds_no_volume() {
    let (dep, cm_data) = tenant_secret_deployment(Vec::new());
    assert_eq!(
        cm_data.get("WADDLE_TENANT_SECRETS_DIR").map(String::as_str),
        Some("/etc/waddle/tenant-secrets")
    );
    let pod = dep
        .spec
        .as_ref()
        .and_then(|d| d.template.spec.as_ref())
        .expect("pod");
    assert!(pod
        .volumes
        .iter()
        .flatten()
        .all(|v| !v.name.starts_with("tenant-secret-")));
    let annotations = dep
        .spec
        .as_ref()
        .and_then(|d| d.template.metadata.as_ref())
        .and_then(|m| m.annotations.as_ref())
        .expect("annotations");
    assert!(!annotations.contains_key(ANNOTATION_TENANT_SECRETS_CHECKSUM));
}

#[test]
fn each_tenant_secret_is_a_read_only_volume_at_its_own_directory() {
    let a = mount("a.example", "a-secrets");
    let b = mount("b.example", "b-secrets");
    let (dep, _) = tenant_secret_deployment(vec![a.clone(), b.clone()]);
    let template = &dep.spec.as_ref().expect("spec").template;
    let pod = template.spec.as_ref().expect("pod");
    let container = &pod.containers[0];

    for (m, secret) in [(&a, "a-secrets"), (&b, "b-secrets")] {
        let volume = pod
            .volumes
            .iter()
            .flatten()
            .find(|v| v.name == m.volume_name())
            .expect("tenant volume");
        let source = volume.secret.as_ref().expect("secret volume");
        assert_eq!(source.secret_name.as_deref(), Some(secret));
        assert_eq!(source.default_mode, Some(0o440));
        assert_eq!(source.optional, Some(true));
        assert!(source.items.is_none(), "whole Secret, no key projection");

        let volume_mount = container
            .volume_mounts
            .iter()
            .flatten()
            .find(|vm| vm.name == m.volume_name())
            .expect("tenant mount");
        assert_eq!(volume_mount.mount_path, m.mount_path());
        assert_eq!(volume_mount.read_only, Some(true));
        assert!(
            volume_mount.sub_path.is_none(),
            "no subPath: kubelet refreshes in place"
        );
    }
    assert_ne!(a.volume_name(), b.volume_name());
    assert_eq!(
        pod.security_context.as_ref().and_then(|c| c.fs_group),
        Some(1000)
    );
    assert!(template
        .metadata
        .as_ref()
        .and_then(|m| m.annotations.as_ref())
        .is_some_and(|an| an.contains_key(ANNOTATION_TENANT_SECRETS_CHECKSUM)));
}

#[test]
fn tenant_secret_set_changes_roll_the_deployment_deterministically() {
    let spec_hash = |mounts: Vec<TenantSecretMount>| {
        tenant_secret_deployment(mounts)
            .0
            .metadata
            .annotations
            .and_then(|a| a.get(ANNOTATION_SPEC_HASH).cloned())
            .expect("spec hash")
    };
    let one = spec_hash(vec![mount("a.example", "a-secrets")]);
    assert_eq!(one, spec_hash(vec![mount("a.example", "a-secrets")]));
    assert_ne!(one, spec_hash(vec![mount("a.example", "a-secrets-v2")]));
    assert_ne!(one, spec_hash(Vec::new()));
}

#[test]
fn each_tenant_s2s_certificate_is_a_read_only_volume_and_rolls_the_pod() {
    use waddle_operator::tenant_s2s_tls::{S2sTlsMount, ANNOTATION_TENANT_S2S_TLS_CHECKSUM};

    let ws: WaddleServer =
        serde_json::from_value(extensions_server_json(json!({}))).expect("valid WaddleServer JSON");
    let validated = validate_spec(&ws.spec).expect("spec must validate");
    let render = |mounts: Vec<S2sTlsMount>| {
        let mut bindings = extensions_bindings();
        bindings.s2s_tls_mounts = mounts;
        let cm = build_config_map(&ws, &bindings).expect("configmap");
        let digest = config_map_digest(&cm).expect("digest");
        build_deployment(&ws, &validated, &bindings, &digest).expect("deployment")
    };
    let annotation = |dep: &k8s_openapi::api::apps::v1::Deployment| {
        dep.spec
            .as_ref()
            .and_then(|d| d.template.metadata.as_ref())
            .and_then(|m| m.annotations.as_ref())
            .and_then(|a| a.get(ANNOTATION_TENANT_S2S_TLS_CHECKSUM))
            .cloned()
    };

    assert_eq!(annotation(&render(Vec::new())), None);

    let mount = S2sTlsMount {
        tenant_id: "rawkode.chat".to_owned(),
        secret_name: "waddle-tenant-rawkode-chat-s2s-tls".to_owned(),
    };
    let dep = render(vec![mount.clone()]);
    let pod = dep
        .spec
        .as_ref()
        .and_then(|d| d.template.spec.as_ref())
        .expect("pod");
    let volume = pod
        .volumes
        .iter()
        .flatten()
        .find(|v| v.name == mount.volume_name())
        .expect("s2s tls volume");
    let source = volume.secret.as_ref().expect("secret volume");
    assert_eq!(
        source.secret_name.as_deref(),
        Some("waddle-tenant-rawkode-chat-s2s-tls")
    );
    assert_eq!(source.default_mode, Some(0o440));
    assert_eq!(source.optional, Some(true));
    let volume_mount = pod.containers[0]
        .volume_mounts
        .iter()
        .flatten()
        .find(|vm| vm.name == mount.volume_name())
        .expect("s2s tls mount");
    assert_eq!(volume_mount.mount_path, "/etc/waddle/s2s-tls/rawkode.chat");
    assert_eq!(volume_mount.read_only, Some(true));
    assert!(volume_mount.sub_path.is_none());

    let rolled = render(vec![
        mount,
        S2sTlsMount {
            tenant_id: "waddle.social".to_owned(),
            secret_name: "waddle-tenant-waddle-social-s2s-tls".to_owned(),
        },
    ]);
    assert_ne!(annotation(&dep), annotation(&rolled));
}
