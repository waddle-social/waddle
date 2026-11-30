use super::{sync_extension_grants, ExtensionManager, GrantSync};
use crate::ingress::test_support::IngressFixture;
use crate::ingress_uow::{ConfiguredPluginGrants, ExtensionGrantRepository};
use waddle_extensions::{ExtensionCapability, ExtensionConfig, ExtensionModuleConfig, PluginId};

fn tenant() -> jid::DomainPart {
    "example.com".parse().expect("tenant domain")
}

fn muc() -> jid::DomainPart {
    "muc.example.com".parse().expect("MUC domain")
}

fn config(can_send: bool, rooms: &[&str]) -> ExtensionConfig {
    let capability = if can_send {
        ExtensionCapability::HostMessageSend
    } else {
        ExtensionCapability::MessageEnrich
    };
    ExtensionConfig {
        modules: vec![ExtensionModuleConfig {
            room_observation: None,
            runtime_limits: Default::default(),
            name: "message-hook-fixture".into(),
            registry: String::new(),
            digest: None,
            tag: None,
            namespace: "urn:test:message-hook".into(),
            // The fixture exposes a single capability selected by its WIT enum index.
            config: serde_json::json!(if can_send { 8 } else { 0 }),
            capability_grants: vec![capability, ExtensionCapability::HostMessageSend],
            allowed_http_origins: Vec::new(),
            provider_room_grants: rooms.iter().map(|room| (*room).to_owned()).collect(),
            config_secret_files: Default::default(),
            local_path: Some(
                std::path::PathBuf::from(
                    std::env::var_os("CARGO_MANIFEST_DIR")
                        .expect("test runner sets CARGO_MANIFEST_DIR"),
                )
                .join("../waddle-extensions/tests/it/fixtures/message_hook.wat")
                .to_string_lossy()
                .into_owned(),
            ),
        }],
        ..ExtensionConfig::default()
    }
}

async fn startup_sync(fixture: IngressFixture) {
    let plugin = PluginId::try_new("message-hook-fixture").expect("plugin");
    let removed = PluginId::try_new("removed-plugin").expect("removed plugin");
    let room: jid::BareJid = "room@muc.example.com".parse().expect("room");
    let old_room: jid::BareJid = "old@muc.example.com".parse().expect("old room");
    let mut tx = fixture.uow.begin().await.expect("seed transaction");
    ExtensionGrantRepository::sync_configured(
        &mut tx,
        &tenant(),
        &[
            ConfiguredPluginGrants {
                plugin: removed.clone(),
                can_send: true,
                provider_rooms: vec![],
            },
            ConfiguredPluginGrants {
                plugin: plugin.clone(),
                can_send: true,
                provider_rooms: vec![old_room.clone()],
            },
        ],
    )
    .await
    .expect("seed grants");
    tx.commit().await.expect("commit seed");

    let manager = ExtensionManager::from_config(config(true, &["room@muc.example.com"]))
        .await
        .expect("loaded manager");
    let result = sync_extension_grants(&tenant(), Some((&manager, &muc())), &fixture.uow)
        .await
        .expect("sync startup");
    assert_eq!(
        result,
        GrantSync {
            inserted: 1,
            revoked: 2
        }
    );
    let mut tx = fixture.uow.begin().await.expect("read grants");
    let send = ExtensionGrantRepository::active_send_grant(&mut tx, &tenant(), &plugin)
        .await
        .expect("send lookup");
    assert!(send.is_some());
    assert!(
        ExtensionGrantRepository::active_room_grant(&mut tx, &tenant(), &plugin, &room)
            .await
            .expect("room lookup")
            .is_some()
    );
    assert!(
        ExtensionGrantRepository::active_room_grant(&mut tx, &tenant(), &plugin, &old_room)
            .await
            .expect("old room lookup")
            .is_none()
    );
    assert!(
        ExtensionGrantRepository::active_send_grant(&mut tx, &tenant(), &removed)
            .await
            .expect("removed lookup")
            .is_none()
    );
    tx.commit().await.expect("read commit");
    assert_eq!(
        sync_extension_grants(&tenant(), Some((&manager, &muc())), &fixture.uow)
            .await
            .expect("idempotent sync"),
        GrantSync::default()
    );

    let no_send = ExtensionManager::from_config(config(false, &["room@muc.example.com"]))
        .await
        .expect("manifest without send despite config grant");
    assert_eq!(
        sync_extension_grants(&tenant(), Some((&no_send, &muc())), &fixture.uow)
            .await
            .expect("capability loss"),
        GrantSync {
            inserted: 0,
            revoked: 2
        }
    );
    for enabled in [false, true] {
        sync_extension_grants(&tenant(), Some((&manager, &muc())), &fixture.uow)
            .await
            .expect("restore grants");
        let mut empty_config = config(true, &["room@muc.example.com"]);
        empty_config.enabled = enabled;
        if enabled {
            empty_config.modules.clear();
        }
        let empty = ExtensionManager::from_config(empty_config)
            .await
            .expect("disabled or empty manager");
        assert_eq!(
            sync_extension_grants(&tenant(), Some((&empty, &muc())), &fixture.uow)
                .await
                .expect("revoke all"),
            GrantSync {
                inserted: 0,
                revoked: 2
            }
        );
    }
    fixture.close().await;
}

#[tokio::test]
async fn sqlite_startup_sync_uses_complete_loaded_configuration() {
    startup_sync(IngressFixture::sqlite().await).await;
}

#[tokio::test]
async fn postgres_startup_sync_uses_complete_loaded_configuration() {
    if let Some(fixture) = IngressFixture::postgres("extension_startup_sync").await {
        startup_sync(fixture).await;
    }
}

/// A tenant's runtime holds room grants only for rooms of its own MUC
/// service: a provider room the catalog configures at another tenant's
/// service grants that tenant's runtime nothing there.
#[tokio::test]
async fn provider_room_grants_stay_within_the_tenants_muc_service() {
    let fixture = IngressFixture::sqlite().await;
    let plugin = PluginId::try_new("message-hook-fixture").expect("plugin");
    let own: jid::BareJid = "room@muc.example.com".parse().expect("own room");
    let foreign: jid::BareJid = "room@muc.other.test".parse().expect("foreign room");
    let manager = ExtensionManager::from_config(config(
        true,
        &["room@muc.example.com", "room@muc.other.test"],
    ))
    .await
    .expect("loaded manager");
    sync_extension_grants(&tenant(), Some((&manager, &muc())), &fixture.uow)
        .await
        .expect("sync");
    let mut tx = fixture.uow.begin().await.expect("read grants");
    assert!(
        ExtensionGrantRepository::active_room_grant(&mut tx, &tenant(), &plugin, &own)
            .await
            .expect("own room lookup")
            .is_some()
    );
    assert!(
        ExtensionGrantRepository::active_room_grant(&mut tx, &tenant(), &plugin, &foreign)
            .await
            .expect("foreign room lookup")
            .is_none(),
        "a room of another tenant's MUC service is granted to no runtime of this tenant"
    );
    tx.commit().await.expect("read commit");
    fixture.close().await;
}
