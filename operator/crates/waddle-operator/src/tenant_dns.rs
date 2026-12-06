//! DNS records and sign-in redirect URIs a tenant needs, published in its status.

use std::net::IpAddr;

use waddle_operator_crd::{
    ResolvedIngressMode, ResolvedTenantIngress, TenantDnsRecord, TenantDnsRecordManagement,
    WaddleServer, WaddleTenant, TENANT_S2S_COMPONENT_PREFIXES,
};

/// What a tenant's hostnames and XMPP domain need from DNS and from its sign-in providers.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TenantDnsPlan {
    /// Records the tenant needs, with who publishes each one.
    pub records: Vec<TenantDnsRecord>,
    /// `https://<hostname>/api/auth/callback` for every hostname, when the tenant has
    /// sign-in providers (each provider must allow all of them).
    pub auth_redirect_uris: Vec<String>,
    /// `DnsReady` condition `(status, reason, message)`; `None` when the operator does
    /// not route the tenant (`Disabled`).
    pub condition: Option<(&'static str, &'static str, String)>,
}

/// Computes the DNS records and redirect URIs for `wt` on `ws` under `resolved`.
#[must_use]
pub fn tenant_dns_plan(
    ws: &WaddleServer,
    wt: &WaddleTenant,
    resolved: &ResolvedTenantIngress,
) -> TenantDnsPlan {
    let has_providers = wt
        .spec
        .auth
        .as_ref()
        .is_some_and(|auth| !auth.providers.is_empty());
    let auth_redirect_uris = if has_providers {
        resolved
            .hostnames
            .iter()
            .map(|host| format!("https://{host}/api/auth/callback"))
            .collect()
    } else {
        Vec::new()
    };

    let managed_by = match resolved.mode {
        ResolvedIngressMode::Disabled => {
            return TenantDnsPlan {
                auth_redirect_uris,
                ..TenantDnsPlan::default()
            };
        }
        ResolvedIngressMode::ManagedSubdomain if !ws.spec.ingress.target_ips.is_empty() => {
            TenantDnsRecordManagement::ExternalDns
        }
        ResolvedIngressMode::ManagedSubdomain | ResolvedIngressMode::CustomDomain => {
            TenantDnsRecordManagement::Manual
        }
    };

    let (ipv4, ipv6) = split_ips(&ws.spec.ingress.target_ips);

    let mut records = Vec::new();
    for host in &resolved.hostnames {
        if !ipv4.is_empty() {
            records.push(TenantDnsRecord {
                name: host.clone(),
                record_type: "A".to_owned(),
                targets: ipv4.clone(),
                managed_by,
            });
        }
        if !ipv6.is_empty() {
            records.push(TenantDnsRecord {
                name: host.clone(),
                record_type: "AAAA".to_owned(),
                targets: ipv6.clone(),
                managed_by,
            });
        }
    }

    let tenant_id = &wt.spec.tenant_id;
    let primary_host = resolved.hostnames.first().cloned().unwrap_or_default();
    // Peers find the server through SRV for the tenant's domain and for each component
    // domain, and the target is the server's canonical host
    // (docs/operations/tenant-domain-onboarding.md), not a tenant hostname.
    let s2s_host = canonical_server_host(&ws.spec.base_url).unwrap_or_else(|| primary_host.clone());
    if ws.spec.s2s.enabled && !s2s_host.is_empty() {
        let domains = std::iter::once(tenant_id.clone()).chain(
            TENANT_S2S_COMPONENT_PREFIXES
                .iter()
                .map(|prefix| format!("{prefix}.{tenant_id}")),
        );
        for domain in domains {
            records.push(TenantDnsRecord {
                name: format!("_xmpp-server._tcp.{domain}"),
                record_type: "SRV".to_owned(),
                targets: vec![format!("0 5 {} {s2s_host}.", ws.spec.s2s.port)],
                managed_by: TenantDnsRecordManagement::Manual,
            });
        }
    }

    let mut notes = Vec::new();
    if ipv4.is_empty() && ipv6.is_empty() {
        notes.push(format!(
            "point {} at the Gateway's external address (WaddleServer spec.ingress.targetIps is empty)",
            resolved.hostnames.join(", ")
        ));
    }
    let manual: Vec<String> = records
        .iter()
        .filter(|r| r.managed_by == TenantDnsRecordManagement::Manual)
        .map(|r| format!("{} {} {}", r.name, r.record_type, r.targets.join(" ")))
        .collect();
    if !manual.is_empty() {
        notes.push(format!("create: {}", manual.join("; ")));
    }
    if !resolved.hostnames.iter().any(|h| h == tenant_id) {
        notes.push(format!(
            "XMPP domain {tenant_id} is not served by these hostnames: https://{tenant_id}/.well-known/host-meta must advertise wss://{primary_host}/ws (XEP-0156)"
        ));
    }
    if resolved.mode == ResolvedIngressMode::CustomDomain {
        notes.push(
            "the TLS certificate is issued only after the hostnames resolve to the Gateway (A/AAAA records, or a CNAME to the server's canonical host)"
                .to_owned(),
        );
    }

    let condition = if notes.is_empty() {
        Some((
            "True",
            "ExternalDnsManaged",
            format!(
                "ExternalDNS publishes the records for {}",
                resolved.hostnames.join(", ")
            ),
        ))
    } else {
        Some(("Unknown", "ManualDnsRequired", notes.join("; ")))
    };

    TenantDnsPlan {
        records,
        auth_redirect_uris,
        condition,
    }
}

/// The host of the server's base URL: the canonical name tenants point their SRV records
/// and, as an alternative to an address record, their web hostnames at.
fn canonical_server_host(base_url: &str) -> Option<String> {
    url::Url::parse(base_url)
        .ok()?
        .host_str()
        .map(str::to_owned)
}

/// Splits the parseable addresses in `raw` into `(ipv4, ipv6)` text.
fn split_ips(raw: &[String]) -> (Vec<String>, Vec<String>) {
    let mut v4 = Vec::new();
    let mut v6 = Vec::new();
    for ip in raw.iter().filter_map(|r| r.parse::<IpAddr>().ok()) {
        match ip {
            IpAddr::V4(addr) => v4.push(addr.to_string()),
            IpAddr::V6(addr) => v6.push(addr.to_string()),
        }
    }
    (v4, v6)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn server(target_ips: &[&str], s2s: bool) -> WaddleServer {
        serde_json::from_value(json!({
            "apiVersion": "waddle.social/v1alpha1",
            "kind": "WaddleServer",
            "metadata": { "name": "waddle", "namespace": "waddle-next" },
            "spec": {
                "baseUrl": "https://next.apps.waddle.chat",
                "xmpp": { "domain": "waddle.social" },
                "storage": { "backend": "Turso", "turso": { "dataDir": "/var/lib/waddle/tenants" } },
                "authz": { "backend": "OpenFga", "openfga": { "serviceName": "openfga" } },
                "secrets": { "mode": "ExternalSecrets", "externalSecrets": { "externalSecretName": "waddle-runtime-secrets" } },
                "s2s": { "enabled": s2s },
                "ingress": { "enabled": true, "targetIps": target_ips }
            }
        }))
        .expect("server")
    }

    fn tenant(tenant_id: &str, with_auth: bool) -> WaddleTenant {
        let mut spec = json!({
            "serverRef": { "name": "waddle" },
            "tenantId": tenant_id,
            "admins": [format!("rawkode@{tenant_id}")]
        });
        if with_auth {
            spec["auth"] = json!({ "providers": [{
                "id": "rawkode-academy",
                "displayName": "Rawkode Academy",
                "kind": "oidc",
                "clientId": "waddle-rawkode-chat",
                "scopes": ["openid"],
                "issuer": "https://id.rawkode.academy"
            }] });
        }
        serde_json::from_value(json!({
            "apiVersion": "waddle.social/v1alpha1",
            "kind": "WaddleTenant",
            "metadata": { "name": "t", "namespace": "waddle-next" },
            "spec": spec
        }))
        .expect("tenant")
    }

    #[test]
    fn custom_domain_publishes_manual_records_host_meta_and_redirect_uris() {
        let ws = server(&["51.159.109.202", "2001:db8::1"], true);
        let wt = tenant("rawkode.chat", true);
        let plan = tenant_dns_plan(
            &ws,
            &wt,
            &ResolvedTenantIngress {
                mode: ResolvedIngressMode::CustomDomain,
                hostnames: vec!["waddle.rawkode.chat".to_owned()],
            },
        );
        assert_eq!(
            plan.auth_redirect_uris,
            vec!["https://waddle.rawkode.chat/api/auth/callback"]
        );
        assert_eq!(plan.records.len(), 5);
        assert_eq!(plan.records[0].record_type, "A");
        assert_eq!(plan.records[0].targets, vec!["51.159.109.202"]);
        assert_eq!(plan.records[1].record_type, "AAAA");
        assert_eq!(plan.records[2].name, "_xmpp-server._tcp.rawkode.chat");
        // Peers are sent to the server's canonical host, for the domain and for each S2S
        // component.
        let srv: Vec<_> = plan.records[2..]
            .iter()
            .map(|r| (r.name.as_str(), r.targets[0].as_str()))
            .collect();
        assert_eq!(
            srv,
            [
                (
                    "_xmpp-server._tcp.rawkode.chat",
                    "0 5 5269 next.apps.waddle.chat."
                ),
                (
                    "_xmpp-server._tcp.muc.rawkode.chat",
                    "0 5 5269 next.apps.waddle.chat."
                ),
                (
                    "_xmpp-server._tcp.spaces.rawkode.chat",
                    "0 5 5269 next.apps.waddle.chat."
                ),
            ]
        );
        assert!(plan
            .records
            .iter()
            .all(|r| r.managed_by == TenantDnsRecordManagement::Manual));
        let (status, reason, message) = plan.condition.expect("condition");
        assert_eq!((status, reason), ("Unknown", "ManualDnsRequired"));
        assert!(message.contains("waddle.rawkode.chat A 51.159.109.202"));
        assert!(message.contains("https://rawkode.chat/.well-known/host-meta"));
    }

    #[test]
    fn managed_subdomain_with_target_ips_is_external_dns_managed() {
        let ws = server(&["51.159.109.202"], false);
        let wt = tenant("example.waddle.social", false);
        let plan = tenant_dns_plan(
            &ws,
            &wt,
            &ResolvedTenantIngress {
                mode: ResolvedIngressMode::ManagedSubdomain,
                hostnames: vec!["example.waddle.social".to_owned()],
            },
        );
        assert!(plan.auth_redirect_uris.is_empty());
        assert_eq!(plan.records.len(), 1);
        assert_eq!(
            plan.records[0].managed_by,
            TenantDnsRecordManagement::ExternalDns
        );
        assert_eq!(plan.condition.expect("condition").1, "ExternalDnsManaged");
    }

    #[test]
    fn disabled_ingress_only_reports_redirect_uris() {
        let ws = server(&["51.159.109.202"], false);
        let wt = tenant("waddle.social", true);
        let plan = tenant_dns_plan(
            &ws,
            &wt,
            &ResolvedTenantIngress {
                mode: ResolvedIngressMode::Disabled,
                hostnames: vec![
                    "waddle.social".to_owned(),
                    "next.apps.waddle.chat".to_owned(),
                ],
            },
        );
        assert!(plan.records.is_empty());
        assert!(plan.condition.is_none());
        assert_eq!(plan.auth_redirect_uris.len(), 2);
    }
}
