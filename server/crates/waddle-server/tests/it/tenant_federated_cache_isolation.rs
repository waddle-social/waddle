//! T1-F08-05: Federated `BareJid` caches never leak state across tenants.

use jid::BareJid;
use waddle_broker_core::identity::TenantId;
use waddle_broker_core::tenant_cache::TenantScopedCache;

#[test]
fn federated_barejid_caches_never_leak_across_tenants() {
    let tenant_acme = TenantId::parse("acme.example").expect("valid acme tenant");
    let tenant_globex = TenantId::parse("globex.example").expect("valid globex tenant");
    let remote_jid: BareJid = "bob@remote.example".parse().expect("valid remote bare jid");

    let fed_cache: TenantScopedCache<BareJid, String> = TenantScopedCache::new();
    fed_cache.insert(
        tenant_acme.clone(),
        remote_jid.clone(),
        "caps:acme:sha256-aaa".to_owned(),
    );
    fed_cache.insert(
        tenant_globex.clone(),
        remote_jid.clone(),
        "caps:globex:sha256-bbb".to_owned(),
    );

    assert_eq!(
        fed_cache.get_cloned(&tenant_acme, &remote_jid).as_deref(),
        Some("caps:acme:sha256-aaa")
    );
    assert_eq!(
        fed_cache.get_cloned(&tenant_globex, &remote_jid).as_deref(),
        Some("caps:globex:sha256-bbb")
    );

    // Clearing Acme's federated cache must leave Globex's entry untouched.
    assert_eq!(fed_cache.clear_tenant(&tenant_acme), 1);
    assert!(fed_cache.get_cloned(&tenant_acme, &remote_jid).is_none());
    assert_eq!(
        fed_cache.get_cloned(&tenant_globex, &remote_jid).as_deref(),
        Some("caps:globex:sha256-bbb")
    );
    assert_eq!(fed_cache.len_for_tenant(&tenant_acme), 0);
    assert_eq!(fed_cache.len_for_tenant(&tenant_globex), 1);
}
