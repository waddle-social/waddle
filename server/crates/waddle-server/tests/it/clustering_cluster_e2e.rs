//! ADR-0017 Phase 2 Slice 6 — multi-process cluster harness.
//!
//! kameo's `init_global` is a process singleton, so multi-node behaviour is
//! only testable across processes: this harness spawns two real
//! `waddle-server` processes (clustering enabled, shared Postgres control
//! plane) and joins the swarm from the test process as a third node, then
//! asserts the Phase 2 spike exit criteria over the real network:
//!
//! - cross-node relay ask round-trip (ping) and the bounded XML codec on the
//!   wire (thread-preserving stanza echo);
//! - integrity under concurrent large + small payloads (libp2p per-substream
//!   flow control interleaves them; per-pair *sequencing* is Phase 4);
//! - the receiver-applied ask budgets fail a slow handler with the typed
//!   `ReplyTimeout` classification inside the reply budget, and — with those
//!   budgets deliberately inflated past both the handler and the transport
//!   cap, so the receiver cannot proactively reply in time — the sender's
//!   libp2p `request_timeout` fails the ask with the typed `Transport`
//!   classification at ≈ the cap, proving the transport cap is the binding
//!   bound;
//! - relay crash → supervised respawn + same-name re-registration, recovered
//!   by the sender's stale-ref kademlia re-lookup;
//! - revoked-peer-with-live-connection: containment within the allowlist
//!   refresh interval, and recovery after re-enrollment;
//! - node churn: a sequential rolling restart of BOTH original bootstrap
//!   peers (at most one node down at any instant) — each replacement (fresh
//!   node_id + relay name) is re-discovered via kademlia, and both
//!   replacements stay reachable once no original peer survives.
//!
//! Gated on the `clustering` feature and `WADDLE_TEST_POSTGRES_URL` (skips
//! cleanly otherwise).
//!
//! ADR-0017 Phase 3 Slice 11 (harness-maturity capstone) added:
//! `lone_survivor_and_isolation_fencing` (Slice 2 primitives, formally
//! activated here); `whole_node_isolation_fences_then_self_heals_without_operator_intervention`
//! (renamed from the plan's original scaffold name,
//! `partial_partition_degrades_without_fencing`, per the Slice 11 corrigenda
//! — a disconnected node self-fences while its uninvolved peers stay ready,
//! then self-heals — see that test's own doc comment, deviations 107/108,
//! for exactly what is and is not provable given this harness's
//! connectivity primitives); the Slice 5 multi-process kill-one
//! claim-scoped hydration capstone
//! (`orphan_reaper_kills_one_node_and_hydrates_only_its_orphaned_sessions`,
//! upgraded in Phase 4 Slice 1a to exercise the real stale-node watchdog);
//! and the Phase 4 MUC foreign-owned-room proxy wire shape
//! (`muc_join_routes_to_foreign_room_owner`).
//!
//! Deferred as a manual go/no-go measurement (dominated by kademlia's
//! hardcoded 1h record TTL): the dead publisher's record-visibility window.

#![cfg(feature = "clustering")]

#[path = "cluster_support/mod.rs"]
pub mod cluster_support;

#[path = "xep0045_remote_cleanup_retry/mod.rs"]
mod xep0045_remote_cleanup_retry;

#[path = "xep0045_xep0198_remote_cleanup/mod.rs"]
mod xep0045_xep0198_remote_cleanup;

#[path = "xep0045_partial_fanout/mod.rs"]
mod xep0045_partial_fanout;

#[path = "failure_matrix/mod.rs"]
mod failure_matrix;
#[path = "sm_resume_token_support/mod.rs"]
mod sm_resume_token_support;

#[path = "pep_caps_support/mod.rs"]
mod pep_caps_support;

use base64::Engine;
use cluster_support::{
    activate_mailbox_epoch, cluster_e2e_serial_lock, epoch_zero_schema_url, fanout_message,
    free_tcp_port, generate_pool, join_fanout_room, muc_join_presence, open_control_db,
    readiness_status, reset_and_enroll, reset_node_lease_tables, spawn_cluster_node,
    spawn_cluster_server, spawn_cluster_server_with_envs, wait_for_readiness, ClusterNode,
    EnrolledPool, NodeSelectors, CLUSTER_PEER_PASSWORD, CLUSTER_PEER_USERNAME,
};
use libp2p::identity::ed25519;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;
use waddle_server::clustering::claims::{NodeLeaseStore, PostgresClaimStore};
use waddle_server::clustering::codec::RemoteStanza;
use waddle_server::clustering::ordered_relay::{
    OrderedRelayAck, OrderedRelayChannel, OrderedRelayClaim, OrderedRelayEnvelopeClaims,
    OrderedRelayOrigin, OrderedRelayOriginProof, OrderedRelayPayload, OrderedRelayRecipient,
    OrderedRelayReply, OrderedRelaySenderState, OrderedRelaySequence, OriginInboundSequence,
    RemoteStanzaEnvelope,
};
use waddle_server::clustering::relay::{
    RelayAskError, RelayHandle, RelayResourcePresenceReply, RelaySendFailure,
};
use waddle_server::clustering::swarm;
use waddle_server::clustering::NodeId;
use waddle_server::config::{ClusteringBootstrapConfig, ClusteringConfig, ClusteringLeaseConfig};
use waddle_server::db::Database;
use waddle_ws_test_support::{extract_attr_after, TestServer, WsXmppClient};
use waddle_xmpp::ownership::{ClaimEpoch, Entity, EntityType};
use waddle_xmpp::Stanza;

fn keypair_for_peer(pool: &EnrolledPool, peer_id: &libp2p::PeerId) -> libp2p::identity::Keypair {
    for seed in &pool.seeds {
        let mut seed = seed.clone();
        let secret =
            ed25519::SecretKey::try_from_bytes(&mut seed).expect("valid enrolled seed bytes");
        let keypair = libp2p::identity::Keypair::from(ed25519::Keypair::from(secret));
        if keypair.public().to_peer_id() == *peer_id {
            return keypair;
        }
    }
    panic!("test-process peer id was not derived from enrolled pool");
}

fn sign_ordered_envelope(envelope: &mut RemoteStanzaEnvelope, keypair: &libp2p::identity::Keypair) {
    let signing_bytes = envelope.signing_bytes().expect("ordered signing bytes");
    envelope.origin_proof = Some(OrderedRelayOriginProof {
        public_key: keypair.public().encode_protobuf(),
        signature: keypair.sign(&signing_bytes).expect("sign envelope"),
    });
}

/// A standalone swarm does not run `start_if_enabled`'s node-lease setup.
/// Register the same identity its relay advertises and keep that row fresh
/// until this test-process node leaves the mesh.
async fn register_test_swarm_node(
    db: &Database,
    handle: &swarm::SwarmHandle,
    config: &ClusteringConfig,
    stop: CancellationToken,
) -> tokio::task::JoinHandle<()> {
    let store = PostgresClaimStore::new(db.clone());
    let identity = handle.node_identity.current();
    store
        .register_with_peer_id(&identity, None, Some(handle.local_peer_id.to_string()))
        .await
        .expect("register standalone test-process node");
    handle.refresh_membership();
    let interval = config.node_lease.heartbeat_interval;
    let ttl = config.node_lease.lease_ttl;
    tokio::spawn(async move {
        let mut heartbeat = tokio::time::interval(interval);
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                biased;
                _ = stop.cancelled() => break,
                _ = heartbeat.tick() => {
                    assert!(store.heartbeat(&identity, ttl).await.expect("renew test-process node"),
                        "standalone test-process node lost its lease");
                }
            }
        }
        // This process has no XMPP sockets and all test asks have settled.
        // Commit departure after stopping its mesh scope rather than leaving
        // a fresh-looking harness row.
        store
            .retire(&identity)
            .await
            .expect("retire test-process node");
    })
}

async fn reset_fixed_pair_roster(db: &Database) {
    cluster_support::migrate_shared_postgres(db).await;
    let conn = db.guard().await.expect("guard");
    conn.execute(
        "DELETE FROM roster_items \
         WHERE user_jid IN ('admin@localhost', 'cluster-peer@localhost') \
            OR contact_jid IN ('admin@localhost', 'cluster-peer@localhost')",
        (),
    )
    .await
    .expect("clean fixed-pair roster items");
    conn.execute(
        "DELETE FROM roster_versions \
         WHERE user_jid IN ('admin@localhost', 'cluster-peer@localhost')",
        (),
    )
    .await
    .expect("clean fixed-pair roster versions");
}

async fn fixed_pair_roster_snapshot(db: &Database) -> Vec<String> {
    let conn = db.guard().await.expect("guard");
    let mut rows = conn
        .query(
            "SELECT user_jid, contact_jid, subscription, ask, approved \
             FROM roster_items \
             WHERE user_jid IN ('admin@localhost', 'cluster-peer@localhost') \
                OR contact_jid IN ('admin@localhost', 'cluster-peer@localhost') \
             ORDER BY user_jid, contact_jid",
            (),
        )
        .await
        .expect("fixed-pair roster snapshot");
    let mut snapshot = Vec::new();
    while let Some(row) = rows.next().await.expect("fixed-pair roster row") {
        let user: String = row.get(0).expect("user_jid");
        let contact: String = row.get(1).expect("contact_jid");
        let subscription: String = row.get(2).expect("subscription");
        let ask: Option<String> = row.get(3).expect("ask");
        let approved: bool = row.get(4).expect("approved");
        snapshot.push(format!(
            "{user}->{contact}: subscription={subscription}, ask={ask:?}, approved={approved}"
        ));
    }
    snapshot
}

fn stanza_xml(stanza: Stanza) -> String {
    let mut buf = Vec::new();
    stanza
        .to_element()
        .write_to(&mut buf)
        .expect("write stanza");
    String::from_utf8(buf).expect("utf8 stanza")
}

fn presence_xml(
    presence_type: xmpp_parsers::presence::Type,
    to: Option<&str>,
    status: Option<&str>,
) -> String {
    let mut presence = xmpp_parsers::presence::Presence::new(presence_type);
    presence.to = to
        .map(str::parse)
        .transpose()
        .expect("valid presence target");
    if let Some(status) = status {
        presence
            .statuses
            .insert(xmpp_parsers::message::Lang::new(), status.to_string());
    }
    stanza_xml(Stanza::Presence(presence))
}

fn frame_has_attr(frame: &str, name: &str, value: &str) -> bool {
    frame.contains(&format!("{name}='{value}'")) || frame.contains(&format!("{name}=\"{value}\""))
}

/// Whether `frame` is the room's presence for `occupant` carrying `role` in
/// its `muc#user` item, read from the parsed stanza so either attribute
/// quote style matches.
fn frame_is_occupant_role(frame: &str, occupant: &str, role: &str) -> bool {
    frame.parse::<minidom::Element>().is_ok_and(|element| {
        element.is("presence", waddle_xmpp::ns::JABBER_CLIENT)
            && element.attr("from") == Some(occupant)
            && element
                .get_child("x", "http://jabber.org/protocol/muc#user")
                .is_some_and(|x| {
                    x.children().any(|child| {
                        child.is("item", "http://jabber.org/protocol/muc#user")
                            && child.attr("role") == Some(role)
                    })
                })
    })
}

fn frame_attr_starts_with(frame: &str, name: &str, prefix: &str) -> bool {
    frame.contains(&format!("{name}='{prefix}")) || frame.contains(&format!("{name}=\"{prefix}"))
}

async fn send_roster_get(client: &mut WsXmppClient, id: &str) -> String {
    let iq = xmpp_parsers::iq::Iq::Get {
        from: None,
        to: None,
        id: id.to_string(),
        payload: minidom::Element::builder("query", "jabber:iq:roster").build(),
    };
    client
        .send(&stanza_xml(Stanza::Iq(Box::new(iq))))
        .await
        .expect("send roster get");
    client
        .recv_matching(|frame| frame.contains(id))
        .await
        .expect("roster get result")
}

/// Ping a relay with retries until `deadline` (discovery through kademlia can
/// take a few dial/refresh rounds).
async fn ping_until(
    handle: &mut RelayHandle,
    expected_node: &str,
    deadline: Duration,
) -> Result<(), String> {
    let until = Instant::now() + deadline;
    let mut last_error = String::new();
    while Instant::now() < until {
        match handle.ping().await {
            Ok(pong) if pong.node_id.as_str() == expected_node => return Ok(()),
            Ok(pong) => return Err(format!("wrong node answered: {}", pong.node_id)),
            Err(error) => last_error = error.to_string(),
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    Err(format!("relay ping never succeeded: {last_error}"))
}

/// Resolve the committed runtime identity for a stable PeerId, including
/// after explicit fault-driven recovery. Separate cold-start and surge tests
/// require exact startup identities, so this helper cannot mask startup churn.
async fn relay_for_live_peer(
    db: &Database,
    peer_id: &str,
    stop: CancellationToken,
    budget: Duration,
) -> (String, RelayHandle) {
    tokio::time::timeout(budget, async {
        loop {
            let node = {
                let conn = db.control_plane_guard().await.expect("control plane");
                let mut rows = conn.query(
                    "SELECT node_id FROM clustering_nodes WHERE peer_id = ? AND NOT expired AND NOT draining LIMIT 2",
                    waddle_server::db_params![peer_id.to_string()],
                ).await.expect("current peer node identity");
                let node = rows.next().await.expect("node row")
                    .map(|row| row.get::<String>(0).expect("node id"));
                assert!(rows.next().await.expect("second node row").is_none(),
                    "multiple live node identities for peer {peer_id}");
                node
            };
            // Release control-plane rows and connection before network I/O.
            if let Some(node) = node {
                let mut relay = RelayHandle::new(NodeId::new(node.clone()), stop.clone());
                if relay.ping().await.is_ok_and(|pong| pong.node_id.as_str() == node) {
                    return (node, relay);
                }
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }).await.unwrap_or_else(|_| panic!("no current relay for peer {peer_id} within {budget:?}"))
}

fn thread_message(id: &str, body_size: usize) -> RemoteStanza {
    let mut message = xmpp_parsers::message::Message::new(None::<jid::Jid>);
    message.thread = Some(xmpp_parsers::message::Thread {
        id: id.to_string(),
        parent: None,
    });
    message
        .bodies
        .insert(xmpp_parsers::message::Lang::new(), "x".repeat(body_size));
    RemoteStanza(waddle_xmpp::Stanza::Message(message))
}

fn ordered_channel(
    id: &str,
    target: &jid::FullJid,
    origin_epoch: ClaimEpoch,
    target_epoch: ClaimEpoch,
) -> OrderedRelayChannel {
    OrderedRelayChannel {
        origin: OrderedRelayOrigin::SmSession(waddle_xmpp::pending_delivery::SmSessionId::new(id)),
        origin_epoch,
        recipient: OrderedRelayRecipient::FullJid(target.clone()),
        target_epoch,
    }
}

fn ordered_origin_claim(id: &str, epoch: ClaimEpoch) -> OrderedRelayClaim {
    OrderedRelayClaim {
        entity: Entity::new(EntityType::SmSession, id),
        epoch,
    }
}

fn ordered_target_claim(target: &jid::FullJid, epoch: ClaimEpoch) -> OrderedRelayClaim {
    OrderedRelayClaim {
        entity: Entity::new(EntityType::UserActor, target.to_bare().to_string()),
        epoch,
    }
}

fn ordered_sender_full() -> jid::FullJid {
    "ordered-origin@localhost/test-process"
        .parse()
        .expect("ordered sender full jid")
}

fn ordered_sender_claim(epoch: ClaimEpoch) -> OrderedRelayClaim {
    OrderedRelayClaim {
        entity: Entity::new(
            EntityType::UserActor,
            ordered_sender_full().to_bare().to_string(),
        ),
        epoch,
    }
}

fn ordered_message_payload(
    id: &str,
    body_size: usize,
    target: &jid::FullJid,
) -> OrderedRelayPayload {
    let mut stanza = thread_message(id, body_size);
    if let waddle_xmpp::Stanza::Message(message) = &mut stanza.0 {
        message.from = Some(jid::Jid::from(ordered_sender_full()));
        message.to = Some(jid::Jid::from(target.clone()));
    }
    OrderedRelayPayload::Message {
        ingress_append: None,
        recipient: jid::Jid::from(target.clone()),
        stanza,
        received_at: None,
    }
}

/// The whole Phase 2 exit-criteria suite runs as ONE test: the test process
/// hosts a single swarm (kameo `init_global` is a process singleton), and the
/// scenario steps build on each other.
#[tokio::test(flavor = "multi_thread")]
async fn cluster_exit_criteria_end_to_end() {
    let Some(postgres_url) = waddle_ws_test_support::require_test_postgres_url() else {
        eprintln!("skipping: WADDLE_TEST_POSTGRES_URL not set");
        return;
    };
    let _serial = cluster_e2e_serial_lock().lock().await;

    // Surface the test-process swarm's own tracing (lookups, connections,
    // relay registration) when debugging with --nocapture.
    let _ = tracing_subscriber::fmt()
        .with_env_filter("waddle_server::clustering=debug,libp2p_kad=debug")
        .with_test_writer()
        .try_init();

    let pool = generate_pool();
    let db = open_control_db(&postgres_url).await;
    reset_and_enroll(&db, &pool).await;

    // --- Bring up the mesh: A (seed), B (bootstraps to A). Sequential so
    // concurrent first-boot migrations cannot race on the shared database.
    // Production shape: the headless Service resolves to every pod, so every
    // node dials every peer directly. The harness expresses that as one
    // loopback seed per node.
    let port_a = free_tcp_port();
    let port_b = free_tcp_port();
    let (mut server_a, _startup_node_a, peer_a) =
        spawn_cluster_server(&postgres_url, &pool.pool_env, port_a, &[port_b]).await;
    let (server_b, _startup_node_b, peer_b) =
        spawn_cluster_server(&postgres_url, &pool.pool_env, port_b, &[port_a]).await;
    // A full JID whose binding another node hosts is reached by a bound
    // direct request, which the mailbox carries from protocol epoch 2
    // (`docs/planning/2173-direct-lanes.md`, "Bound requests"). Below it
    // such a resource is unavailable and the cross-node legs below could
    // not deliver live. The first node to start builds the schema the
    // epoch row lives in.
    activate_mailbox_epoch(&db).await;

    // --- The test process joins as node C.
    let stop = CancellationToken::new();
    let config = ClusteringConfig {
        enabled: true,
        listen_addrs: vec!["/ip4/127.0.0.1/tcp/0".to_string()],
        bootstrap_peers: vec![
            ClusteringBootstrapConfig {
                dns_name: "localhost".to_string(),
                port: port_a,
            },
            ClusteringBootstrapConfig {
                dns_name: "localhost".to_string(),
                port: port_b,
            },
        ],
        keypair_pool: pool.pool_env.split(',').map(str::to_string).collect(),
        lease: ClusteringLeaseConfig {
            heartbeat_interval: Duration::from_secs(1),
            lease_ttl: Duration::from_secs(10),
        },
        allowlist_refresh_interval: Duration::from_secs(1),
        dial_interval: Duration::from_secs(1),
        // Irrelevant to this in-test-process swarm join (it never spawns
        // `spawn_orphan_reaper_janitor`, an HTTP-server-only janitor), but
        // the field is still required by the struct literal — kept tight
        // for consistency with every other timer above.
        orphan_reaper_interval: Duration::from_secs(1),
        // The binding transport cap for the timeout criterion below. This
        // literal bypasses env parsing, so it must uphold the same element-5
        // invariant the parser enforces: mailbox + reply <= request
        // (0.5s + 1.5s <= 2s).
        messaging: waddle_server::config::ClusteringMessagingConfig {
            request_timeout: Duration::from_secs(2),
            reply_timeout: Duration::from_millis(1_500),
            mailbox_timeout: Duration::from_millis(500),
            ..waddle_server::config::ClusteringMessagingConfig::default()
        },
        fault_injection: false,
        node_id_file: None,
        // Match the subprocess node-lease timings: their watchdog expires
        // every stale node using the same cluster-wide TTL.
        node_lease: waddle_server::config::ClusteringNodeLeaseConfig {
            heartbeat_interval: Duration::from_millis(300),
            lease_ttl: Duration::from_millis(1200),
            claim_release_budget: Duration::from_millis(300),
        },
        self_fence: waddle_server::config::ClusteringSelfFenceConfig::default(),
        steal_intent: waddle_server::config::ClusteringStealIntentConfig::default(),
        resume_handshake: waddle_server::config::ClusteringResumeHandshakeConfig {
            timeout: Duration::from_secs(2),
        },
        pod_template_hash: None,
    };
    let handle = swarm::spawn(
        &config,
        &db,
        stop.clone(),
        swarm::RelayBridges {
            resume_bridge: waddle_server::clustering::resume_bridge::ResumeStealBridge::new(),
            room_local_claims: waddle_server::clustering::local_claims::RoomLocalClaims::new(),
            ordered_relay_delivery_bridge:
                waddle_server::clustering::route_bridge::OrderedRelayDeliveryBridge::new(
                    stop.clone(),
                    &config.messaging,
                ),
        },
    )
    .await
    .expect("test-process swarm joins the mesh");
    assert!(!handle.node_id.as_str().is_empty());
    let node_lease = register_test_swarm_node(&db, &handle, &config, stop.clone()).await;

    // --- Exit criterion: cross-node ask round-trip (real network, two other
    // processes), including discovery of B through the mesh (the test only
    // bootstraps toward A).
    // Exercise the configured receiver-side ask timeouts (ADR element 5)
    // through the handle's wiring, not just config validation.
    let (node_a, relay_a) =
        relay_for_live_peer(&db, &peer_a, stop.clone(), Duration::from_secs(45)).await;
    let mut relay_a = relay_a.with_ask_timeouts(
        config.messaging.mailbox_timeout,
        config.messaging.reply_timeout,
    );
    let (node_b, mut relay_b) =
        relay_for_live_peer(&db, &peer_b, stop.clone(), Duration::from_secs(45)).await;

    // --- Exit criterion: the bounded XML codec on the wire — a
    // thread-carrying stanza survives the round-trip to another process.
    let echoed = relay_a
        .echo_stanza(thread_message("e2e-thread", 64))
        .await
        .expect("cross-node stanza echo");
    match echoed.stanza.0 {
        waddle_xmpp::Stanza::Message(message) => {
            assert_eq!(message.thread.expect("thread survives").id, "e2e-thread");
        }
        other => panic!("expected message, got {}", other.name()),
    }

    // --- Phase 4 Slice 3: ordered relay over the real cross-node relay.
    // The receiver validates origin proof + origin/target claims, delivers
    // to a live target resource on node A, ACKs an exact duplicate
    // idempotently, and NACKs a later gap.
    use waddle_xmpp::ownership::ClaimStore as _;

    let mut ordered_target_client = WsXmppClient::connect_and_auth(
        &server_a.ws_url(),
        "localhost",
        CLUSTER_PEER_USERNAME,
        CLUSTER_PEER_PASSWORD,
        "ordered-device",
    )
    .await
    .expect("cluster-peer target connects to node A");
    let ordered_target_full: jid::FullJid = ordered_target_client
        .full_jid
        .as_ref()
        .expect("target bind full jid")
        .parse()
        .expect("target full jid");

    let claim_store = PostgresClaimStore::new(db.clone());
    let ordered_stream_id = "ordered-e2e-stream";
    let origin_identity = handle.node_identity.current();
    let origin_entity = Entity::new(EntityType::SmSession, ordered_stream_id);
    let origin_epoch = claim_store
        .acquire(&origin_entity, &origin_identity)
        .await
        .expect("test-process origin SM claim");
    let sender_entity = Entity::new(
        EntityType::UserActor,
        ordered_sender_full().to_bare().to_string(),
    );
    let sender_epoch = claim_store
        .acquire(&sender_entity, &origin_identity)
        .await
        .expect("test-process sender UserActor claim");
    let target_entity = Entity::new(
        EntityType::UserActor,
        ordered_target_full.to_bare().to_string(),
    );
    let target_snapshot = {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(snapshot) = claim_store
                .current_claim(&target_entity)
                .await
                .expect("target user claim lookup")
            {
                if snapshot.owner.node_id == node_a && snapshot.owner_lease_fresh {
                    break snapshot;
                }
            }
            assert!(
                Instant::now() < deadline,
                "node A did not publish target UserActor claim for {target_entity}"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };

    let mut ordered_origin_client = WsXmppClient::connect_and_auth(
        &server_b.ws_url(),
        "localhost",
        "admin",
        server_b.fixed_account_password(),
        "ordered-origin",
    )
    .await
    .expect("admin origin connects to node B");
    ordered_origin_client
        .send(r#"<enable xmlns="urn:xmpp:sm:3" resume="true"/>"#)
        .await
        .expect("origin enables SM");
    let origin_enabled = ordered_origin_client
        .recv_matching(|frame| frame.contains("<enabled"))
        .await
        .expect("origin receives SM enabled");
    let origin_stream_id = extract_attr_after(&origin_enabled, "<enabled", "id")
        .expect("origin enabled carries stream id");
    // The claim names the durable session's storage key; the `<enabled/>`
    // id is its resume token.
    let origin_session = sm_resume_token_support::session_stream(&db, &origin_stream_id).await;
    let origin_sm_entity = Entity::new(EntityType::SmSession, origin_session.as_str());
    {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(snapshot) = claim_store
                .current_claim(&origin_sm_entity)
                .await
                .expect("origin SM claim lookup")
            {
                if snapshot.owner.node_id == node_b && snapshot.owner_lease_fresh {
                    break;
                }
            }
            assert!(
                Instant::now() < deadline,
                "node B did not publish origin SM claim for {origin_sm_entity}"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    let mut cross_node_message =
        xmpp_parsers::message::Message::new(Some(jid::Jid::from(ordered_target_full.clone())));
    cross_node_message.thread = Some(xmpp_parsers::message::Thread {
        id: "ordered-websocket-one".to_string(),
        parent: None,
    });
    cross_node_message.bodies.insert(
        xmpp_parsers::message::Lang::new(),
        "phase4 cross-node route".to_string(),
    );
    let cross_node_xml = waddle_xmpp::parser::message_to_string(&cross_node_message)
        .expect("serialize typed cross-node message");
    ordered_origin_client
        .send(&cross_node_xml)
        .await
        .expect("origin sends full-JID message to remote target");
    let delivered = ordered_target_client
        .recv_matching_within(Duration::from_secs(30), |frame| {
            frame.contains("ordered-websocket-one") && frame.contains("phase4 cross-node route")
        })
        .await
        .expect("target receives origin WebSocket cross-node message");
    assert!(
        delivered.contains(ordered_target_full.as_str()),
        "delivered frame should remain addressed to the target full JID: {delivered}"
    );
    ordered_origin_client
        .send(r#"<r xmlns="urn:xmpp:sm:3"/>"#)
        .await
        .expect("origin requests handled count after remote handoff");
    let origin_ack = ordered_origin_client
        .recv_matching_within(Duration::from_secs(30), |frame| {
            frame.contains("<a") && (frame.contains("h=\"1\"") || frame.contains("h='1'"))
        })
        .await
        .expect("origin SM ack advances after remote handoff completion");
    assert!(
        origin_ack.contains("h=\"1\"") || origin_ack.contains("h='1'"),
        "origin handled count should include the cross-node stanza: {origin_ack}"
    );

    // PR #1231 regression: a second resource for the SAME bare JID can land on
    // a non-owner node. The authoritative UserActor claim stays on node A, but
    // node A registers a remote resource whose outbound frames are relayed back
    // to node B's real WebSocket.
    let remote_resource = format!("ordered-remote-device-{}", uuid::Uuid::new_v4());
    let mut remote_target_client = WsXmppClient::connect_and_auth(
        &server_b.ws_url(),
        "localhost",
        CLUSTER_PEER_USERNAME,
        CLUSTER_PEER_PASSWORD,
        &remote_resource,
    )
    .await
    .expect("same-bare remote resource binds on node B without stealing node A's UserActor");
    let remote_target_full: jid::FullJid = remote_target_client
        .full_jid
        .as_ref()
        .expect("remote target bind full jid")
        .parse()
        .expect("remote target full jid");
    let after_remote_bind = claim_store
        .current_claim(&target_entity)
        .await
        .expect("target claim lookup after same-bare remote bind")
        .expect("target claim remains present after same-bare remote bind");
    assert_eq!(
        after_remote_bind.owner.node_id, node_a,
        "same-bare remote bind must not steal the authoritative UserActor claim"
    );
    assert_eq!(
        after_remote_bind.claim_epoch, target_snapshot.claim_epoch,
        "same-bare remote bind must not advance the UserActor claim epoch"
    );

    let mut same_bare_message =
        xmpp_parsers::message::Message::new(Some(jid::Jid::from(remote_target_full.clone())));
    same_bare_message.thread = Some(xmpp_parsers::message::Thread {
        id: "ordered-remote-same-bare".to_string(),
        parent: None,
    });
    same_bare_message.bodies.insert(
        xmpp_parsers::message::Lang::new(),
        "phase4 same-bare remote resource".to_string(),
    );
    let same_bare_xml = waddle_xmpp::parser::message_to_string(&same_bare_message)
        .expect("serialize typed same-bare remote message");
    ordered_origin_client
        .send(&same_bare_xml)
        .await
        .expect("origin sends full-JID message to same-bare remote resource");
    let same_bare_delivered = remote_target_client
        .recv_matching_within(Duration::from_secs(30), |frame| {
            frame.contains("ordered-remote-same-bare")
                && frame.contains("phase4 same-bare remote resource")
        })
        .await
        .expect("same-bare remote resource receives owner-forwarded message");
    assert!(
        same_bare_delivered.contains(remote_target_full.as_str()),
        "same-bare remote frame should remain addressed to the node-B full JID: \
         {same_bare_delivered}"
    );

    let mut remote_origin_message =
        xmpp_parsers::message::Message::new(Some(jid::Jid::from(ordered_target_full.clone())));
    remote_origin_message.thread = Some(xmpp_parsers::message::Thread {
        id: "ordered-remote-origin".to_string(),
        parent: None,
    });
    remote_origin_message.bodies.insert(
        xmpp_parsers::message::Lang::new(),
        "phase4 remote resource origin route".to_string(),
    );
    let remote_origin_xml = waddle_xmpp::parser::message_to_string(&remote_origin_message)
        .expect("serialize typed remote-origin message");
    remote_target_client
        .send(&remote_origin_xml)
        .await
        .expect("same-bare remote resource sends to owner-node sibling resource");
    let remote_origin_result = ordered_target_client
        .recv_matching_within(Duration::from_secs(30), |frame| {
            frame.contains("ordered-remote-origin")
                && frame.contains("phase4 remote resource origin route")
        })
        .await;
    let remote_origin_delivered = match remote_origin_result {
        Ok(frame) => frame,
        Err(error) => {
            // CI diagnostic for the repeatable zero-frame timeout on this
            // leg (issue #1627 / PR #1676): determine which link is dead
            // before panicking. Probe 1 exercises owner-node local
            // delivery to the same sibling connection; probe 2 exercises
            // node-B local echo back to the remote resource itself.
            let mut probe_local = xmpp_parsers::message::Message::new(Some(jid::Jid::from(
                ordered_target_full.clone(),
            )));
            probe_local.bodies.insert(
                xmpp_parsers::message::Lang::new(),
                "diag local-path probe".to_string(),
            );
            let probe_local_xml = waddle_xmpp::parser::message_to_string(&probe_local)
                .expect("serialize diag local probe");
            ordered_origin_client
                .send(&probe_local_xml)
                .await
                .expect("diag: origin sends local-path probe");
            let local_probe = ordered_target_client
                .recv_matching_within(Duration::from_secs(10), |frame| {
                    frame.contains("diag local-path probe")
                })
                .await;
            // Drain whatever node B pushed at the remote resource before
            // (possibly) killing its socket — a stream error or <close/>
            // here names the kill reason. Every diagnostic call is
            // non-panicking so all collected evidence reaches the panic.
            let mut remote_backlog: Vec<String> = Vec::new();
            loop {
                match remote_target_client
                    .recv_timeout(Duration::from_secs(2))
                    .await
                {
                    Ok(frame) => remote_backlog.push(frame),
                    Err(recv_error) => {
                        remote_backlog.push(format!("<recv error: {recv_error}>"));
                        break;
                    }
                }
                if remote_backlog.len() >= 20 {
                    break;
                }
            }
            let resend = remote_target_client.send(&remote_origin_xml).await;
            panic!(
                "owner-node sibling never received the remote-origin message: {error}\n\
                 diag probe 1 (owner-node local delivery to the same sibling connection): {local_probe:?}\n\
                 diag probe 2 (frames node B pushed at the remote resource before/while dying): {remote_backlog:#?}\n\
                 diag probe 3 (re-send on the remote resource socket): {resend:?}"
            );
        }
    };
    assert!(
        remote_origin_delivered.contains(ordered_target_full.as_str()),
        "remote-origin frame should remain addressed to the owner-node full JID: \
         {remote_origin_delivered}"
    );

    let ordered_origin_node = NodeId::new(handle.node_id.as_str().to_string());
    let ordered_channel = ordered_channel(
        ordered_stream_id,
        &ordered_target_full,
        origin_epoch,
        target_snapshot.claim_epoch,
    );
    let origin_claim = ordered_origin_claim(ordered_stream_id, origin_epoch);
    let sender_claim = ordered_sender_claim(sender_epoch);
    let target_claim = ordered_target_claim(&ordered_target_full, target_snapshot.claim_epoch);
    let origin_keypair = keypair_for_peer(&pool, &handle.local_peer_id);
    let mut ordered_sender = OrderedRelaySenderState::default();
    let mut first_ordered = ordered_sender
        .next_envelope(
            ordered_origin_node.clone(),
            ordered_channel.clone(),
            OriginInboundSequence(1),
            OrderedRelayEnvelopeClaims::new(
                origin_claim.clone(),
                sender_claim.clone(),
                target_claim.clone(),
            ),
            ordered_message_payload("ordered-one", 32, &ordered_target_full),
        )
        .expect("first ordered envelope");
    sign_ordered_envelope(&mut first_ordered, &origin_keypair);
    let first_reply = relay_a
        .deliver_ordered(first_ordered.clone())
        .await
        .expect("ordered relay first envelope");
    assert!(
        matches!(
            first_reply,
            OrderedRelayReply::Ack(OrderedRelayAck {
                sequence: OrderedRelaySequence(1),
                duplicate: false,
                next_expected: OrderedRelaySequence(2),
                ..
            })
        ),
        "first ordered envelope must ack sequence 1: {first_reply:?}"
    );
    ordered_target_client
        .recv_matching_within(Duration::from_secs(30), |frame| {
            frame.contains("ordered-one")
        })
        .await
        .expect("target receives direct ordered relay envelope");

    let duplicate_reply = relay_a
        .deliver_ordered(first_ordered)
        .await
        .expect("ordered relay duplicate envelope");
    assert!(matches!(
        duplicate_reply,
        OrderedRelayReply::Ack(OrderedRelayAck {
            sequence: OrderedRelaySequence(1),
            duplicate: true,
            next_expected: OrderedRelaySequence(2),
            ..
        })
    ));

    let mut gap = RemoteStanzaEnvelope {
        asserted_origin_node: ordered_origin_node,
        channel: ordered_channel,
        sequence: OrderedRelaySequence(3),
        origin_inbound_sequence: OriginInboundSequence(3),
        origin_claim,
        sender_claim,
        target_claim,
        payload: ordered_message_payload("ordered-gap", 32, &ordered_target_full),
        provenance: Default::default(),
        origin_proof: None,
    };
    sign_ordered_envelope(&mut gap, &origin_keypair);
    let gap_reply = relay_a
        .deliver_ordered(gap)
        .await
        .expect("ordered relay gap envelope");
    assert!(
        matches!(
            gap_reply,
            OrderedRelayReply::Nack(waddle_server::clustering::ordered_relay::OrderedRelayNack {
                reason: waddle_server::clustering::ordered_relay::OrderedRelayNackReason::Gap {
                    expected: OrderedRelaySequence(2)
                },
                ..
            })
        ),
        "expected ordered relay gap NACK, got {gap_reply:?}"
    );

    // --- #1803: the cross-node resource-presence probe over the real wire.
    // Node A holds this account's `UserActor` claim, hosts one local socket,
    // and mirrors a socket hosted by node B. A third, never-bound resource is the
    // ghost shape that pinned stalled `route_muc` rows in production. Every
    // node answers about the sockets IT holds; the claim decides nothing.
    assert_eq!(
        relay_a
            .resource_presence(ordered_target_full.clone())
            .await
            .expect("presence probe for node A's own socket"),
        RelayResourcePresenceReply::Present,
        "a node's own local socket is present"
    );
    assert_eq!(
        relay_a
            .resource_presence(remote_target_full.clone())
            .await
            .expect("presence probe for the mirrored resource"),
        RelayResourcePresenceReply::Absent,
        "a remote mirror does not make node A the socket's host"
    );
    // The #1803 regression, over the wire: node B holds NO claim for this
    // account — A does — yet B hosts this socket, and B is the only node that
    // knows. A claim-gated answer here would deny a live socket and evict a
    // live user from every room.
    assert_eq!(
        relay_b
            .resource_presence(remote_target_full.clone())
            .await
            .expect("presence probe to the socket's host, which holds no claim"),
        RelayResourcePresenceReply::Present,
        "a node answers for its own socket without owning the account's claim"
    );
    let ghost_resource: jid::FullJid = format!(
        "{}/ghost-{}",
        ordered_target_full.to_bare(),
        uuid::Uuid::new_v4()
    )
    .parse()
    .expect("ghost full jid");
    assert_eq!(
        relay_a
            .resource_presence(ghost_resource.clone())
            .await
            .expect("presence probe to node A for an unknown resource"),
        RelayResourcePresenceReply::Absent,
        "node A must deny a resource it never bound, even while the account is online"
    );
    assert_eq!(
        relay_b
            .resource_presence(ghost_resource.clone())
            .await
            .expect("presence probe to node B for an unknown resource"),
        RelayResourcePresenceReply::Absent,
        "node B must deny it too — an eviction needs EVERY peer to say so"
    );

    drop(ordered_target_client);

    // (Runs AFTER the ordered-relay protocol legs: the synthetic
    // ordered-e2e-stream origin claim above is sessionless, and sleeping
    // before those legs lets the orphan-reaper janitor reap it, which
    // NACKs the first envelope with NotOwner{Origin}.)
    // #1680 regression: the same-bare remote resource must SURVIVE node-lease
    // reconcile ticks. `UserLocalClaims::owned()` used to hand every local
    // socket's bare JID to reconcile, which reported the foreign-owned claim
    // "lost" and force-detached this healthy live socket with <conflict/> on
    // the next tick (node-lease heartbeat here: 300ms — sleep several ticks
    // so the race is deterministic, not timing-lucky).
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let mut post_tick_message =
        xmpp_parsers::message::Message::new(Some(jid::Jid::from(remote_target_full.clone())));
    post_tick_message.bodies.insert(
        xmpp_parsers::message::Lang::new(),
        "phase4 remote resource survives reconcile ticks".to_string(),
    );
    let post_tick_xml = waddle_xmpp::parser::message_to_string(&post_tick_message)
        .expect("serialize typed post-tick message");
    ordered_origin_client
        .send(&post_tick_xml)
        .await
        .expect("origin sends post-tick message to same-bare remote resource");
    let post_tick_delivered = remote_target_client
        .recv_matching(|frame| frame.contains("phase4 remote resource survives reconcile ticks"))
        .await
        .expect(
            "same-bare remote resource still receives after node-lease reconcile ticks \
             (#1680: reconcile must not demote foreign-owned connections)",
        );
    assert!(
        post_tick_delivered.contains(remote_target_full.as_str()),
        "post-tick frame should remain addressed to the node-B full JID: {post_tick_delivered}"
    );
    let _ = remote_target_client.close().await;

    // --- Exit criterion: integrity under concurrent large + small payloads.
    // (Per-(origin→recipient) sequencing is Phase 4; Phase 2 asserts that
    // interleaved large/small asks each come back intact.)
    let mut join_set = tokio::task::JoinSet::new();
    for index in 0..8u32 {
        let node = node_a.clone();
        let stop = stop.clone();
        let size = if index % 2 == 0 { 100 * 1024 } else { 16 };
        let thread_id = format!("mix-{index}");
        join_set.spawn(async move {
            let mut relay = RelayHandle::new(NodeId::new(node), stop);
            let reply = relay
                .echo_stanza(thread_message(&thread_id, size))
                .await
                .expect("concurrent echo");
            match reply.stanza.0 {
                waddle_xmpp::Stanza::Message(message) => {
                    assert_eq!(message.thread.expect("thread").id, thread_id);
                    let body_len = message.bodies.values().next().map(String::len).unwrap_or(0);
                    assert_eq!(body_len, size);
                }
                other => panic!("expected message, got {}", other.name()),
            }
        });
    }
    while let Some(result) = join_set.join_next().await {
        result.expect("concurrent echo task");
    }

    // The relay-fault scenario of a blocked remote occupant lives in
    // `xep0045_partial_fanout`: this test activated the mailbox epoch above,
    // where the durable mailbox, not the relay `RelaySleep` blocks, carries
    // the remote occupant's copy.

    // --- Exit criterion (part 1): the receiver-applied ask budgets. A 5s
    // handler exceeds relay_a's receiver-side reply budget (1.5s): the
    // receiver's local ask times out first and sends a ReplyTimeout error
    // frame back over the wire — the sender observes the typed ReplyTimeout
    // classification within the reply budget, never by waiting out the
    // handler. (With the validated config invariant mailbox + reply <=
    // request, the receiver ALWAYS replies before the transport cap, so this
    // path can never exercise `request_timeout` — that is part 2 below.)
    let started = Instant::now();
    let result = relay_a.sleep(5_000).await;
    let elapsed = started.elapsed();
    let error = match result {
        Ok(_) => panic!("5s receiver handler must fail the ask, but it succeeded"),
        Err(error) => error,
    };
    assert!(
        matches!(
            error,
            RelayAskError::Send {
                failure: RelaySendFailure::ReplyTimeout,
                ..
            }
        ),
        "expected the typed ReplyTimeout classification, got: {error}"
    );
    assert!(
        elapsed < Duration::from_secs(4),
        "ReplyTimeout must fire within the ~1.5s reply budget, not after the 5s handler (took {elapsed:?})"
    );

    // --- Exit criterion (part 2): the transport cap is the binding bound.
    // A dedicated handle grants the receiver ask budgets (10s mailbox/reply)
    // above BOTH the 5s handler and the sender's 2s transport
    // `request_timeout`, so the receiver cannot proactively reply — neither a
    // ReplyTimeout frame (budget outlives the handler) nor the success reply
    // (handler outlives the transport window) can arrive in time. The only
    // bound that can fire is the sender-side libp2p request_response
    // `request_timeout`, surfacing as the typed Transport classification at
    // ≈ the cap. Production config validation forbids this inversion
    // (mailbox + reply <= request), which is exactly why part 1 alone could
    // never prove the transport cap; the per-ask builder lets the harness
    // construct it deliberately. Aimed at B so A's relay is idle for the
    // crash scenario next.
    let mut relay_b_slow = RelayHandle::new(NodeId::new(node_b.clone()), stop.clone())
        .with_ask_timeouts(Duration::from_secs(10), Duration::from_secs(10));
    ping_until(&mut relay_b_slow, &node_b, Duration::from_secs(30))
        .await
        .expect("warm-up ping resolves B before timing the transport cap");
    let started = Instant::now();
    let result = relay_b_slow.sleep(5_000).await;
    let elapsed = started.elapsed();
    let error = match result {
        Ok(_) => panic!(
            "5s receiver handler must fail sender-side at the 2s transport cap, but it succeeded"
        ),
        Err(error) => error,
    };
    assert!(
        matches!(
            error,
            RelayAskError::Send {
                failure: RelaySendFailure::Transport,
                ..
            }
        ),
        "expected the typed Transport classification (sender-side request_timeout), got: {error}"
    );
    assert!(
        elapsed >= Duration::from_millis(1_500),
        "transport-cap failure fired suspiciously early — not the 2s request_timeout (took {elapsed:?})"
    );
    assert!(
        elapsed < Duration::from_secs(4),
        "transport-cap failure must fire at ~2s, not after the 5s handler (took {elapsed:?})"
    );

    // --- Exit criterion: relay crash → supervised respawn + same-name
    // re-registration; the sender's cached ref goes stale (new ActorId) and
    // recovers via the bounded-backoff kademlia re-lookup.
    relay_a.crash().await.expect("crash request goes out");
    ping_until(&mut relay_a, &node_a, Duration::from_secs(30))
        .await
        .expect("relay respawned, re-registered under the same name, and re-resolved");

    let mut cached_relay_a = RelayHandle::new(NodeId::new(node_a.clone()), stop.clone());
    ping_until(&mut cached_relay_a, &node_a, Duration::from_secs(30))
        .await
        .expect("cache actor reference before identity rotation");

    // --- Exit criterion: revoked-peer-with-live-connection. Revoke A
    // cluster-wide (delete its allowlist row, using the peer id A published
    // in its node-id file): every node's refresh closes live connections to A
    // within ~1 refresh interval, and re-dials are denied. Observed from the
    // test process: pings to A start failing.
    let conn = db.guard().await.expect("guard");
    conn.execute(
        "DELETE FROM clustering_peer_allowlist WHERE peer_id = ?",
        waddle_server::db_params![peer_a.clone()],
    )
    .await
    .expect("revoke A");
    let revoked_deadline = Instant::now() + Duration::from_secs(10);
    loop {
        tokio::time::sleep(Duration::from_millis(500)).await;
        if relay_a.ping().await.is_err() {
            break; // revocation landed: A unreachable from the test node
        }
        assert!(
            Instant::now() < revoked_deadline,
            "revoked peer A still reachable after the containment window"
        );
    }
    // Explicitly expire A's original incarnation while disconnected so the
    // identity-rotation assertion does not depend on isolation-heuristic
    // timing. Recovery remains blocked on connectivity until re-enrollment.
    conn.execute(
        "UPDATE clustering_nodes SET expired = TRUE WHERE node_id = ?",
        waddle_server::db_params![node_a.clone()],
    )
    .await
    .expect("expire A lease to trigger production self-fence");
    wait_for_readiness(&server_a, false, Duration::from_secs(15)).await;
    // Re-enroll A: connectivity must recover via the periodic re-dial.
    conn.execute(
        "INSERT INTO clustering_peer_allowlist (peer_id) VALUES (?)",
        waddle_server::db_params![peer_a.clone()],
    )
    .await
    .expect("re-enroll A");
    wait_for_readiness(&server_a, true, Duration::from_secs(30)).await;
    let mut rows = conn.query(
        "SELECT node_id FROM clustering_nodes WHERE peer_id = ? AND NOT expired AND NOT draining",
        waddle_server::db_params![peer_a.clone()],
    ).await.expect("read recovered node identity");
    let recovered_a: String = rows
        .next()
        .await
        .expect("row")
        .expect("live node")
        .get(0)
        .expect("node id");
    assert_ne!(recovered_a, node_a, "self-fence must rotate node identity");
    assert!(rows.next().await.expect("next row").is_none());
    let mut recovered_relay = RelayHandle::new(NodeId::new(recovered_a.clone()), stop.clone());
    // Darwin can retain the revoked TCP tuple in TIME_WAIT for about 60s.
    // Successful discovery returns immediately; allow that transport recovery
    // independently of the relay registration deadline on other platforms.
    ping_until(&mut recovered_relay, &recovered_a, Duration::from_secs(90))
        .await
        .expect("fresh ownership identity must resolve to the recovered relay and pong");
    // Existing in-flight refs still reach the same actor, which reports its current identity.
    ping_until(&mut cached_relay_a, &recovered_a, Duration::from_secs(30))
        .await
        .expect("cached relay reference reports the rotated identity");
    recovered_relay.crash().await.expect("crash rotated relay");
    ping_until(&mut recovered_relay, &recovered_a, Duration::from_secs(30))
        .await
        .expect("supervisor respawns under the rotated name");

    // --- Exit criterion: re-discovery through a rolling restart of BOTH
    // bootstrap peers, sequential, at most one node down at any instant.
    //
    // Leg 1: hard-kill B (SIGKILL — an unclean pod death) and replace it with
    // a fresh process on the SAME swarm port (exactly what a replacement pod
    // behind the same headless Service looks like): new node_id, new relay
    // name, new leased slot. The mesh's periodic re-dial reconnects and the
    // newcomer's periodic re-registration makes its relay resolvable.
    drop(server_b);
    let (server_b2, _startup_node_b2, peer_b2) =
        spawn_cluster_server(&postgres_url, &pool.pool_env, port_b, &[port_a]).await;
    let (node_b2, mut relay_b2) =
        relay_for_live_peer(&db, &peer_b2, stop.clone(), Duration::from_secs(45)).await;
    assert_ne!(node_b2, node_b, "restarted node must mint a fresh node_id");

    // Leg 2: with B's replacement verified live, cycle A too — the graceful
    // path this time (SIGTERM is what a real rolling restart sends), which
    // drains: the keypair slot is released for the replacement and the relay
    // proactively unregisters. After this NO original bootstrap peer
    // survives, so the test process must reach both replacements via the
    // periodic re-dial + kademlia re-discovery alone.
    server_a.send_sigterm();
    assert!(
        server_a.wait_for_exit(Duration::from_secs(30)).await,
        "node A did not exit after SIGTERM"
    );
    // #1295: a completed graceful shutdown retires its disabled identity, so
    // survivors may reclaim every claim it still held without waiting for
    // the orphan reaper.
    assert_eq!(
        node_expired_flag(&db, &recovered_a).await,
        Some(true),
        "a gracefully shut down node commits its own row expired before exit"
    );
    drop(server_a);
    let (server_a2, _startup_node_a2, peer_a2) =
        spawn_cluster_server(&postgres_url, &pool.pool_env, port_a, &[port_b]).await;
    let (node_a2, _relay_a2) =
        relay_for_live_peer(&db, &peer_a2, stop.clone(), Duration::from_secs(45)).await;
    assert_ne!(node_a2, node_a, "restarted node must mint a fresh node_id");
    // Full cross-node discovery holds with zero original peers left: B's
    // replacement must still answer alongside A's.
    ping_until(&mut relay_b2, &node_b2, Duration::from_secs(30))
        .await
        .expect("B's replacement still reachable after the full rolling restart");

    // --- Shutdown.
    stop.cancel();
    node_lease.await.expect("test-process node lease stops");
    drop(server_b2);
    drop(server_a2);
}

/// Read `clustering_nodes.expired` for `node_id` directly (Slice 11 harness
/// assertions need to observe the exact same committed flag the
/// production CAS predicates read — see `session_janitors.rs`'s identical
/// single-process helper, `expired_flag`, which this mirrors for the
/// multi-process harness since that helper is private to its own crate).
async fn node_expired_flag(db: &Database, node_id: &str) -> Option<bool> {
    let conn = db.guard().await.expect("guard");
    let mut rows = conn
        .query(
            "SELECT expired FROM clustering_nodes WHERE node_id = ?",
            waddle_server::db_params![node_id.to_string()],
        )
        .await
        .expect("query expired flag");
    rows.next()
        .await
        .expect("row")
        .map(|row| row.get::<bool>(0).expect("expired column"))
}

/// Capture the incarnation that is serving this peer immediately before a
/// controlled fault, rather than a possibly superseded startup-file identity.
async fn current_live_node_for_peer(db: &Database, peer_id: &str) -> String {
    let conn = db.control_plane_guard().await.expect("control plane");
    let mut rows = conn.query(
        "SELECT node_id FROM clustering_nodes WHERE peer_id = ? AND NOT expired AND NOT draining LIMIT 2",
        waddle_server::db_params![peer_id.to_string()],
    ).await.expect("current peer node identity");
    let node = rows
        .next()
        .await
        .expect("node row")
        .expect("peer has a live node")
        .get::<String>(0)
        .expect("node id");
    assert!(
        rows.next().await.expect("second node row").is_none(),
        "multiple live node identities for peer {peer_id}"
    );
    node
}

const DURABLE_STATE_LIVE: i64 = 1;
const DURABLE_STATE_DETACHED: i64 = 2;

/// The fields of an `sm_durable_sessions` row that the orphan reaper must
/// leave alone when it settles a reclaimed claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DurableSessionRow {
    state: i64,
    generation: i64,
    detached_at_ms: Option<i64>,
}

async fn durable_session_row(db: &Database, session_id: &str) -> Option<DurableSessionRow> {
    let conn = db.guard().await.expect("guard");
    let mut rows = conn
        .query(
            "SELECT CAST(state AS BIGINT), CAST(generation AS BIGINT), \
                    CAST(detached_at_ms AS BIGINT) \
             FROM sm_durable_sessions WHERE session_id = ?",
            waddle_server::db_params![session_id.to_owned()],
        )
        .await
        .expect("read durable session");
    rows.next()
        .await
        .expect("durable session row")
        .map(|row| DurableSessionRow {
            state: row.get(0).expect("state"),
            generation: row.get(1).expect("generation"),
            detached_at_ms: row.get(2).expect("detached_at_ms"),
        })
}

/// Whether the durable authority stored a detached session's resource
/// snapshot (its `sm_sessions` row).
async fn sm_resource_snapshot_exists(db: &Database, stream_id: &str) -> bool {
    let conn = db.guard().await.expect("guard");
    let mut rows = conn
        .query(
            "SELECT 1 FROM sm_sessions WHERE stream_id = ?",
            waddle_server::db_params![stream_id.to_owned()],
        )
        .await
        .expect("read resource snapshot");
    rows.next().await.expect("resource snapshot row").is_some()
}

/// Wait until the owner detached the session and stored its resource
/// snapshot; returns the detached row.
async fn wait_for_detached_session(db: &Database, session_id: &str) -> DurableSessionRow {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let row = durable_session_row(db, session_id).await;
        if let Some(row) = row.filter(|row| row.state == DURABLE_STATE_DETACHED) {
            if row.detached_at_ms.is_some() && sm_resource_snapshot_exists(db, session_id).await {
                return row;
            }
        }
        assert!(
            Instant::now() < deadline,
            "session {session_id} was not detached with a resource snapshot: {row:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Read `(node_id, claim_epoch)` for a `clustering_claims` row keyed by its
/// already-encoded `entity` string (`"sm_session:<stream_id>"`, mirroring
/// `clustering::claims::entity_key`'s own encoding — see that function's
/// doc comment). `None` if the row does not exist.
async fn sm_session_claim_owner(db: &Database, stream_id: &str) -> Option<(String, i64)> {
    let conn = db.guard().await.expect("guard");
    let entity = format!("sm_session:{stream_id}");
    let mut rows = conn
        .query(
            "SELECT node_id, claim_epoch FROM clustering_claims WHERE entity = ?",
            waddle_server::db_params![entity],
        )
        .await
        .expect("query claim owner");
    match rows.next().await.expect("row") {
        Some(row) => {
            let node_id: String = row.get(0).expect("node_id column");
            let claim_epoch: i64 = row.get(1).expect("claim_epoch column");
            Some((node_id, claim_epoch))
        }
        None => None,
    }
}

const DEFAULT_MESH_TIMING: [(&str, &str); 6] = [
    ("WADDLE_CLUSTERING_ALLOWLIST_REFRESH_MS", "30000"),
    ("WADDLE_CLUSTERING_DIAL_INTERVAL_MS", "15000"),
    (
        "WADDLE_CLUSTERING_NODE_LEASE_HEARTBEAT_INTERVAL_MS",
        "10000",
    ),
    ("WADDLE_CLUSTERING_NODE_LEASE_TTL_MS", "30000"),
    ("WADDLE_CLUSTERING_CLAIM_RELEASE_BUDGET_MS", "5000"),
    ("WADDLE_CLUSTERING_ISOLATION_INTERVALS", "3"),
];

/// A cold mesh must form before the default isolation window, without
/// treating startup admission lag as a partition and rotating its identities.
#[tokio::test(flavor = "multi_thread")]
async fn cold_mesh_admits_registered_peers_before_default_isolation_window() {
    let Some(postgres_url) = waddle_ws_test_support::require_test_postgres_url() else {
        return;
    };
    let _serial = cluster_e2e_serial_lock().lock().await;
    let db = open_control_db(&postgres_url).await;
    let pool = generate_pool();
    reset_and_enroll(&db, &pool).await;
    let ports = [free_tcp_port(), free_tcp_port(), free_tcp_port()];
    // Do not wait for a healthy mesh between starts: that would hide the
    // initial admission/refresh race this regression needs to exercise.
    let (server_a, node_a, peer_a) = spawn_cluster_server_with_envs(
        &postgres_url,
        &pool.pool_env,
        ports[0],
        &ports[1..],
        &DEFAULT_MESH_TIMING,
    )
    .await;
    let (server_b, node_b, peer_b) = spawn_cluster_server_with_envs(
        &postgres_url,
        &pool.pool_env,
        ports[1],
        &[ports[0], ports[2]],
        &DEFAULT_MESH_TIMING,
    )
    .await;
    let (server_c, node_c, peer_c) = spawn_cluster_server_with_envs(
        &postgres_url,
        &pool.pool_env,
        ports[2],
        &ports[..2],
        &DEFAULT_MESH_TIMING,
    )
    .await;
    tokio::time::timeout(Duration::from_secs(20), async {
        wait_for_cross_node_registration(&db, &server_a, &server_b, &peer_a).await;
        wait_for_cross_node_registration(&db, &server_a, &server_c, &peer_a).await;
    })
    .await
    .expect("cold mesh must connect before the three default heartbeat ticks can fence it");
    for (server, node, peer) in [
        (&server_a, &node_a, &peer_a),
        (&server_b, &node_b, &peer_b),
        (&server_c, &node_c, &peer_c),
    ] {
        assert_eq!(
            current_live_node_for_peer(&db, peer).await,
            *node,
            "startup must preserve the exact original node identity"
        );
        assert_eq!(node_expired_flag(&db, node).await, Some(false));
        assert_eq!(readiness_status(server).await, Some(true));
    }
}

/// A registered surge node must join two already-connected survivors even
/// when their periodic enrollment refresh will not run for thirty seconds.
#[tokio::test(flavor = "multi_thread")]
async fn surge_node_joins_default_mesh_without_rotating_startup_identity() {
    let Some(postgres_url) = waddle_ws_test_support::require_test_postgres_url() else {
        return;
    };
    let _serial = cluster_e2e_serial_lock().lock().await;
    let db = open_control_db(&postgres_url).await;
    let pool = generate_pool();
    reset_and_enroll(&db, &pool).await;
    let ports = [free_tcp_port(), free_tcp_port(), free_tcp_port()];
    let (server_a, node_a, peer_a) = spawn_cluster_server_with_envs(
        &postgres_url,
        &pool.pool_env,
        ports[0],
        &ports[1..],
        &DEFAULT_MESH_TIMING,
    )
    .await;
    let (server_b, node_b, peer_b) = spawn_cluster_server_with_envs(
        &postgres_url,
        &pool.pool_env,
        ports[1],
        &[ports[0], ports[2]],
        &DEFAULT_MESH_TIMING,
    )
    .await;
    wait_for_cross_node_registration(&db, &server_a, &server_b, &peer_a).await;
    for (server, node, peer) in [(&server_a, &node_a, &peer_a), (&server_b, &node_b, &peer_b)] {
        assert_eq!(current_live_node_for_peer(&db, peer).await, *node);
        assert_eq!(node_expired_flag(&db, node).await, Some(false));
        assert_eq!(readiness_status(server).await, Some(true));
    }

    // The survivors' fresh membership snapshots do not include C. Do not
    // normalize its startup identity through recovery while waiting to join.
    let (server_c, node_c, peer_c) = spawn_cluster_server_with_envs(
        &postgres_url,
        &pool.pool_env,
        ports[2],
        &ports[..2],
        &DEFAULT_MESH_TIMING,
    )
    .await;
    tokio::time::timeout(
        Duration::from_secs(20),
        wait_for_cross_node_registration(&db, &server_a, &server_c, &peer_a),
    )
    .await
    .expect("surge node must join before the default isolation window");
    for (server, node, peer) in [
        (&server_a, &node_a, &peer_a),
        (&server_b, &node_b, &peer_b),
        (&server_c, &node_c, &peer_c),
    ] {
        assert_eq!(
            current_live_node_for_peer(&db, peer).await,
            *node,
            "surge admission must preserve the exact startup identity"
        );
        assert_eq!(node_expired_flag(&db, node).await, Some(false));
        assert_eq!(readiness_status(server).await, Some(true));
    }
}

/// ADR-0017 Phase 3 Slice 2: lone-survivor-at-N=2 keeps serving despite zero
/// reachable swarm peers (the N=2 carve-out — a single other live row is
/// never enough corroboration to blame isolation on); isolation-fencing DOES
/// trip once a node is swarm-isolated from >= 2 other live nodes for the
/// configured M consecutive intervals.
///
/// Exercises the REAL production node-lease/self-fence loop end-to-end, not
/// a harness-only reimplementation: every node spawned here
/// (`spawn_cluster_server`) is a full `waddle-server` subprocess that runs
/// `clustering::start_if_enabled`'s production bring-up unconditionally
/// (`server::start_with_config` always calls it — see `server/mod.rs`), so
/// `run_node_lease` is already driving each subprocess's readiness signal
/// with no harness-side wiring required. The one gap this fills: the
/// pre-existing harness never drove a *third* in-process node through this
/// path (the test-process node C in `cluster_exit_criteria_end_to_end` calls
/// `swarm::spawn` directly, bypassing `start_if_enabled`) — but this
/// scenario needs no in-process node at all, only real HTTP `/ready` polling
/// against subprocess servers, so it sidesteps that gap entirely rather than
/// needing to close it.
///
/// Wall clock: node-lease heartbeat/TTL/isolation-interval envs are tuned to
/// a few hundred milliseconds (see `spawn_cluster_server`), so both legs
/// below complete in single-digit seconds of real time.
#[tokio::test(flavor = "multi_thread")]
async fn lone_survivor_and_isolation_fencing() {
    let Some(postgres_url) = waddle_ws_test_support::require_test_postgres_url() else {
        eprintln!("skipping: WADDLE_TEST_POSTGRES_URL not set");
        return;
    };
    let _serial = cluster_e2e_serial_lock().lock().await;

    // --- Part 1: N=2 lone survivor. Kill one of two nodes; the survivor
    // sees at most one other "live" `clustering_nodes` row and zero
    // reachable swarm peers, but must never isolation-fence — element 4's
    // N=2 carve-out requires >= 2 other live rows before swarm
    // unreachability alone is trusted to mean isolation.
    {
        let pool = generate_pool();
        let db = open_control_db(&postgres_url).await;
        reset_and_enroll(&db, &pool).await;
        reset_node_lease_tables(&db).await;

        let port_a = free_tcp_port();
        let port_b = free_tcp_port();
        let (server_a, _node_a, _peer_a) =
            spawn_cluster_server(&postgres_url, &pool.pool_env, port_a, &[port_b]).await;
        let (server_b, _node_b, _peer_b) =
            spawn_cluster_server(&postgres_url, &pool.pool_env, port_b, &[port_a]).await;

        wait_for_readiness(&server_a, true, Duration::from_secs(15)).await;
        wait_for_readiness(&server_b, true, Duration::from_secs(15)).await;

        // Hard-kill B (SIGKILL via `Drop`) — an unclean death, exactly the
        // shape `cluster_exit_criteria_end_to_end`'s own rolling-restart leg
        // uses. A initially observes 1 other live row; once B's heartbeat
        // goes stale it stops counting under the freshness filter, and a
        // survivor janitor may also commit `expired = true`. Both states
        // are below the N=2 isolation carve-out, so the carve-out holds
        // across the whole window either way.
        drop(server_b);

        // Poll across several node-lease heartbeat/isolation-interval
        // windows: the survivor must stay ready the whole time.
        let deadline = Instant::now() + Duration::from_secs(6);
        while Instant::now() < deadline {
            assert_eq!(
                readiness_status(&server_a).await,
                Some(true),
                "lone survivor at N=2 must never isolation-fence, even with zero \
                 reachable swarm peers"
            );
            tokio::time::sleep(Duration::from_millis(300)).await;
        }

        drop(server_a);
    }

    // --- Part 2: N>=3 isolation DOES fence. Three live nodes; isolate one
    // of them (D) from the swarm by revoking its OWN peer-allowlist entry
    // (symmetric enforcement, per `cluster_exit_criteria_end_to_end`'s own
    // revocation leg: A and B's refreshes close their side of the
    // connection to D within one allowlist-refresh interval, which tears
    // down D's side too, and D's own re-dials are rejected by A/B's
    // accept-side check) while A and B stay genuinely alive and
    // heartbeating throughout, so `clustering_nodes` truthfully shows D
    // >= 2 other live rows for the whole window — this is swarm isolation
    // with Postgres fully reachable to D, not a Postgres partition.
    {
        let pool = generate_pool();
        let db = open_control_db(&postgres_url).await;
        reset_and_enroll(&db, &pool).await;
        reset_node_lease_tables(&db).await;

        let port_a = free_tcp_port();
        let port_b = free_tcp_port();
        let port_d = free_tcp_port();
        let (server_a, _node_a, peer_a) =
            spawn_cluster_server(&postgres_url, &pool.pool_env, port_a, &[port_b, port_d]).await;
        let (server_b, _node_b, _peer_b) =
            spawn_cluster_server(&postgres_url, &pool.pool_env, port_b, &[port_a, port_d]).await;
        wait_for_cross_node_registration(&db, &server_a, &server_b, &peer_a).await;
        let (server_d, _node_d, peer_d) =
            spawn_cluster_server(&postgres_url, &pool.pool_env, port_d, &[port_a, port_b]).await;

        wait_for_cross_node_registration(&db, &server_a, &server_d, &peer_a).await;
        wait_for_cross_node_registration(&db, &server_a, &server_b, &peer_a).await;
        wait_for_readiness(&server_a, true, Duration::from_secs(15)).await;
        wait_for_readiness(&server_b, true, Duration::from_secs(15)).await;
        wait_for_readiness(&server_d, true, Duration::from_secs(15)).await;

        let node_d = current_live_node_for_peer(&db, &peer_d).await;
        assert_eq!(
            node_expired_flag(&db, &node_d).await,
            Some(false),
            "D must be live before the isolation fault"
        );
        let conn = db.guard().await.expect("guard");
        conn.execute(
            "DELETE FROM clustering_peer_allowlist WHERE peer_id = ?",
            waddle_server::db_params![peer_d.clone()],
        )
        .await
        .expect("revoke D");

        // D must self-fence: readiness flips not-ready within a modest
        // deadline (a few allowlist-refresh + isolation-interval windows).
        wait_for_readiness(&server_d, false, Duration::from_secs(15)).await;

        // A and B were never isolated from each other — they must stay
        // ready throughout, proving this is a targeted fence of the
        // isolated node, not a cluster-wide wobble.
        assert_eq!(
            readiness_status(&server_a).await,
            Some(true),
            "uninvolved peer A must stay ready"
        );
        assert_eq!(
            readiness_status(&server_b).await,
            Some(true),
            "uninvolved peer B must stay ready"
        );

        drop(server_a);
        drop(server_b);
        drop(server_d);
    }
}

/// Prove authoritative registration across a healthy relay path before a
/// controlled isolation fault or a bounded live-owner SM handshake.
async fn wait_for_cross_node_registration(
    db: &Database,
    server_a: &TestServer,
    server_b: &TestServer,
    peer_a: &str,
) {
    use waddle_xmpp::ownership::ClaimStore as _;

    let store = PostgresClaimStore::new(db.clone());
    let account = Entity::new(EntityType::UserActor, "cluster-peer@localhost");
    let mut last_error = "remote probe has not bound".to_string();
    let mut last_claim = None;
    let setup = tokio::time::timeout(Duration::from_secs(30), async {
        let probe_a = WsXmppClient::connect_and_auth(
            &server_a.ws_url(), "localhost", CLUSTER_PEER_USERNAME,
            CLUSTER_PEER_PASSWORD, &format!("relay-probe-a-{}", uuid::Uuid::new_v4()),
        ).await.expect("local relay probe binds on A without SM");
        let resource_b = format!("relay-probe-b-{}", uuid::Uuid::new_v4());
        loop {
            match WsXmppClient::connect_and_auth(
                &server_b.ws_url(), "localhost", CLUSTER_PEER_USERNAME,
                CLUSTER_PEER_PASSWORD, &resource_b,
            ).await {
                Ok(probe_b) => {
                    let claim = store.current_claim(&account).await.expect("probe account claim")
                        .expect("bound probe account retains a claim");
                    let owner_peer = store.peer_id_for_node(&claim.owner).await.expect("probe owner binding");
                    assert_eq!(owner_peer.as_deref(), Some(peer_a),
                        "probe B must register through A's exact peer, not local takeover: {claim:?}");
                    probe_b.close().await.expect("close remote relay probe");
                    probe_a.close().await.expect("close local relay probe");
                    return;
                }
                Err(error) => {
                    last_error = error;
                    last_claim = store.current_claim(&account).await.expect("probe account claim after bind failure");
                }
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }).await;
    assert!(setup.is_ok(),
        "cross-node relay setup did not become ready: last bind error={last_error}; claim={last_claim:?}");
}

/// ADR-0017 Phase 3 Slice 6: the cross-node XEP-0198 resume live-steal
/// handshake, end to end, against two real `waddle-server` processes
/// sharing one Postgres control plane (co-located clustering claims + SM
/// persistence, per Slice 4's design). A client enables resumable stream
/// management on node A and STAYS CONNECTED (a genuinely live session, no
/// detach) while a second connection resumes the same `previd` against node
/// B. Node B has no local record and no persisted snapshot to read, so it
/// must ask node A over the real swarm relay (`RelayResumeSteal`) to
/// force-detach — proving the whole handshake: the relay message
/// round-trip, node A's own identity check gating the destructive close,
/// the `<conflict/>` stream error actually reaching client A's live socket,
/// and node B's subsequent claim-steal + hydrate succeeding against the
/// now-persisted snapshot.
#[tokio::test]
async fn cross_node_resume_live_steal_handshake() {
    let _serial = cluster_e2e_serial_lock().lock().await;
    let Some(postgres_url) = waddle_ws_test_support::require_test_postgres_url() else {
        eprintln!(
            "skipping cross_node_resume_live_steal_handshake: WADDLE_TEST_POSTGRES_URL not set"
        );
        return;
    };

    let db = open_control_db(&postgres_url).await;
    let pool = generate_pool();
    reset_and_enroll(&db, &pool).await;
    reset_node_lease_tables(&db).await;

    let port_a = free_tcp_port();
    let port_b = free_tcp_port();
    let (server_a, _node_a, peer_a) =
        spawn_cluster_server(&postgres_url, &pool.pool_env, port_a, &[port_b]).await;
    let (server_b, _node_b, _peer_b) =
        spawn_cluster_server(&postgres_url, &pool.pool_env, port_b, &[port_a]).await;
    wait_for_cross_node_registration(&db, &server_a, &server_b, &peer_a).await;

    const DOMAIN: &str = "localhost";
    const USERNAME: &str = "admin";
    // The fixed test account is shared (same Postgres users table) but each
    // `TestServer` reseeds it delete-then-recreate on its own startup with
    // its own randomly generated password — whichever server started LAST
    // (server_b) is the one whose password is actually live in the shared
    // table by the time both are up.
    let password = server_b.fixed_account_password().to_string();

    // Client A connects to node A and enables resumable SM. It stays
    // connected for the whole test — this IS the "live, owned elsewhere"
    // branch (no detach, so no persisted snapshot exists until node A's
    // force-detach lands).
    let resource_a = format!("cross-node-resume-a-{}", uuid::Uuid::new_v4());
    let mut client_a = WsXmppClient::connect_and_auth(
        &server_a.ws_url(),
        DOMAIN,
        USERNAME,
        &password,
        &resource_a,
    )
    .await
    .expect("client A connects to node A");
    client_a
        .send(r#"<enable xmlns="urn:xmpp:sm:3" resume="true"/>"#)
        .await
        .expect("enable stream management");
    let enabled = client_a
        .recv_matching(|frame| frame.contains("<enabled"))
        .await
        .expect("stream management enabled");
    let previd = extract_attr_after(&enabled, "<enabled", "id")
        .unwrap_or_else(|| panic!("enabled missing id: {enabled}"));

    // Client B connects to node B (a DIFFERENT process) and resumes the
    // SAME previd while client A is still live on node A. This can only
    // succeed via the cross-node live-steal handshake: node B has no local
    // claim and nothing persisted to read until node A force-detaches.
    let mut client_b = WsXmppClient::connect(&server_b.ws_url())
        .await
        .expect("client B connects to node B");
    client_b
        .authenticate(DOMAIN, USERNAME, &password)
        .await
        .expect("client B authenticates against node B");
    client_b
        .send(&format!(
            r#"<resume xmlns="urn:xmpp:sm:3" previd="{previd}" h="0"/>"#
        ))
        .await
        .expect("send cross-node resume");

    // The handshake involves a real swarm round-trip (kademlia discovery +
    // relay ask), so allow a generous deadline; poll rather than a single
    // fixed-timeout recv so a slow CI runner cannot flake this.
    let resumption = client_b
        .recv_matching(|frame| frame.contains("<resumed") || frame.contains("<failed"))
        .await
        .expect("cross-node resume reply from node B");
    assert!(
        resumption.contains("<resumed"),
        "cross-node live-steal handshake must resume onto node B, got: {resumption}"
    );
    assert!(
        resumption.contains(&previd),
        "resumed previd must match: {resumption}"
    );

    // Client A's live socket must have been force-detached: XEP-0198
    // "Resumption"'s `<conflict/>` stream error, then the transport close.
    let conflict_or_close = client_a
        .recv_matching(|frame| frame.contains("conflict") || frame.contains("<close"))
        .await
        .expect("client A observes the force-detach close");
    assert!(
        conflict_or_close.contains("conflict") || conflict_or_close.contains("<close"),
        "client A must see the <conflict/> stream error (or the framing close that follows): {conflict_or_close}"
    );

    drop(server_a);
    drop(server_b);
}

/// ADR-0017 Phase 3 Slice 11 (binding FIX 6b, council-adjudicated): the
/// multi-process capstone of Slice 5's own single-process
/// `session_janitors::orphan_reaper_sweep_tests` — two real processes,
/// shared Postgres, kill one, and assert the survivor's REAL
/// `spawn_orphan_reaper_janitor` loop (not a harness reimplementation —
/// `run_orphan_reaper_sweep` is `pub(crate)`-private to `waddle-server`, so
/// this test cannot call it directly even if it wanted to; it can only wait
/// for the real subprocess's own janitor tick and observe its effects
/// through Postgres) steals ONLY the dead node's orphaned `sm_session`
/// claim, never re-touching the survivor's own already-claimed session.
///
/// A reclaimed SM claim is settled through the durable authority: the
/// survivor records the owner loss under the stolen claim and then releases
/// the claim, so the session stays detached and resumable on any node. The
/// test therefore observes the claim leaving the dead node and the detached
/// session staying exactly as its owner left it, not the survivor holding
/// the claim.
///
/// Phase 4 Slice 1a closes the earlier carried risk directly: the survivor's
/// real orphan-reaper sweep first runs a bounded stale-node watchdog that
/// discovers heartbeat-stale, non-expired node rows and feeds each candidate
/// through `NodeLeaseStore::expire`. Only after that committed-expired flag
/// lands does `list_orphaned_sm_session_claims` surface the dead node's SM
/// claim for the ordinary `steal_stale(OwnerStale)` CAS. This test therefore
/// no longer seeds `expired = true`; it waits for B's production janitor to
/// flip A's row and reclaim A's claim. ADR-0017 Phase 3 Slice 11 corrigenda
/// (deviation 111, FIX C): the loop's *cadence* is now env-
/// overridable (`WADDLE_CLUSTERING_ORPHAN_REAPER_INTERVAL_MS`, wired through
/// `ClusteringConfig::orphan_reaper_interval`), and `spawn_cluster_server`
/// sets it to 500ms for every subprocess this harness spawns — a minimal,
/// explicitly-sanctioned production change (only the timer's period, never
/// its logic) made so this test observes a real sweep in seconds rather
/// than waiting out the 120s production default per attempt.
///
/// Wall clock: dominated by the harness's 500ms `WADDLE_CLUSTERING_ORPHAN_REAPER_INTERVAL_MS`
/// override, not the 120s production default.
#[tokio::test(flavor = "multi_thread")]
async fn orphan_reaper_kills_one_node_and_hydrates_only_its_orphaned_sessions() {
    let Some(postgres_url) = waddle_ws_test_support::require_test_postgres_url() else {
        eprintln!(
            "skipping orphan_reaper_kills_one_node_and_hydrates_only_its_orphaned_sessions: \
             WADDLE_TEST_POSTGRES_URL not set"
        );
        return;
    };
    let _serial = cluster_e2e_serial_lock().lock().await;

    let db = open_control_db(&postgres_url).await;
    let pool = generate_pool();
    reset_and_enroll(&db, &pool).await;
    reset_node_lease_tables(&db).await;

    const DOMAIN: &str = "localhost";
    const OWNER_USERNAME: &str = "admin";
    // The node-lease TTL this harness configures every subprocess with
    // (`spawn_cluster_server`'s `WADDLE_CLUSTERING_NODE_LEASE_TTL_MS`) —
    // reused below so the wait for heartbeat staleness lines up with the
    // real subprocess config, not an arbitrarily different value.
    const NODE_LEASE_TTL: Duration = Duration::from_millis(1200);

    let port_a = free_tcp_port();
    let port_b = free_tcp_port();
    let (server_a, node_a, _peer_a) =
        spawn_cluster_server(&postgres_url, &pool.pool_env, port_a, &[port_b]).await;
    let (server_b, node_b, _peer_b) =
        spawn_cluster_server(&postgres_url, &pool.pool_env, port_b, &[port_a]).await;

    wait_for_readiness(&server_a, true, Duration::from_secs(15)).await;
    wait_for_readiness(&server_b, true, Duration::from_secs(15)).await;

    // Shared fixed test account; whichever server started LAST (server_b)
    // is the one whose reseeded password is live in the shared Postgres
    // users table (same convention `cross_node_resume_live_steal_handshake`
    // documents and relies on). The B-side control client deliberately uses
    // a different bare JID: once UserActor claims are live, two concurrent
    // local UserActors for the same bare JID on different nodes are not a
    // valid harness shortcut.
    let owner_password = server_b.fixed_account_password().to_string();

    // Client A enables resumable SM on node A: `handle_sm_enable` acquires
    // the `sm_session` `ClaimStore` claim immediately (before any detach —
    // see `session_registry/claims.rs`'s `ensure_claimed` call site), so
    // node A genuinely, currently owns this claim in the SAME shared
    // Postgres `clustering_claims` table the orphan reaper reads.
    let resource_a = format!("orphan-a-{}", uuid::Uuid::new_v4());
    let mut client_a = WsXmppClient::connect_and_auth(
        &server_a.ws_url(),
        DOMAIN,
        OWNER_USERNAME,
        &owner_password,
        &resource_a,
    )
    .await
    .expect("client A connects to node A");
    client_a
        .send(r#"<enable xmlns="urn:xmpp:sm:3" resume="true"/>"#)
        .await
        .expect("client A enables resumable SM");
    let enabled_a = client_a
        .recv_matching(|frame| frame.contains("<enabled"))
        .await
        .expect("client A's SM enabled ack");
    let token_a = extract_attr_after(&enabled_a, "<enabled", "id")
        .unwrap_or_else(|| panic!("enabled missing id: {enabled_a}"));
    // The claim names the durable session's storage key; the `<enabled/>`
    // id is its resume token.
    let stream_a = sm_resume_token_support::session_stream(&db, &token_a)
        .await
        .as_str()
        .to_owned();

    // Client B enables resumable SM on node B — the CONTROL: this claim
    // must survive the whole test completely untouched (same owner, same
    // epoch), proving the orphan reaper's targeted scan never re-touches a
    // survivor's own already-claimed sessions.
    let resource_b = format!("orphan-b-{}", uuid::Uuid::new_v4());
    let mut client_b = WsXmppClient::connect_and_auth(
        &server_b.ws_url(),
        DOMAIN,
        CLUSTER_PEER_USERNAME,
        CLUSTER_PEER_PASSWORD,
        &resource_b,
    )
    .await
    .expect("client B connects to node B");
    client_b
        .send(r#"<enable xmlns="urn:xmpp:sm:3" resume="true"/>"#)
        .await
        .expect("client B enables resumable SM");
    let enabled_b = client_b
        .recv_matching(|frame| frame.contains("<enabled"))
        .await
        .expect("client B's SM enabled ack");
    let token_b = extract_attr_after(&enabled_b, "<enabled", "id")
        .unwrap_or_else(|| panic!("enabled missing id: {enabled_b}"));
    let stream_b = sm_resume_token_support::session_stream(&db, &token_b)
        .await
        .as_str()
        .to_owned();

    // Precondition sanity: both claims exist, owned exactly as expected,
    // before anything is killed.
    let (owner_a_before, epoch_a_before) = sm_session_claim_owner(&db, &stream_a)
        .await
        .expect("A's sm_session claim must exist before the kill");
    assert_eq!(
        owner_a_before, node_a,
        "A must own its own freshly-enabled claim"
    );
    let (owner_b_before, epoch_b_before) = sm_session_claim_owner(&db, &stream_b)
        .await
        .expect("B's sm_session claim must exist before the kill");
    assert_eq!(
        owner_b_before, node_b,
        "B must own its own freshly-enabled claim"
    );

    assert_eq!(
        node_expired_flag(&db, &node_a).await,
        Some(false),
        "A's clustering_nodes row must start non-expired before the kill"
    );

    // The orphan reaper reclaims only sessions with a stored resource
    // snapshot, which the durable authority writes when a session detaches.
    // Drop client A's socket without a stream close, so node A detaches the
    // session exactly as production does. A detached session keeps its claim
    // on the node that detached it, so node A still owns it until node B's
    // janitor reclaims it.
    drop(client_a);
    let detached_a = wait_for_detached_session(&db, &stream_a).await;
    let (owner_a_detached, epoch_a_detached) = sm_session_claim_owner(&db, &stream_a)
        .await
        .expect("A's detached session must keep its claim");
    assert_eq!(
        owner_a_detached, node_a,
        "a detached session keeps its claim on the node that detached it"
    );
    assert!(
        epoch_a_detached >= epoch_a_before,
        "detaching must not move A's claim to an older epoch \
         (was {epoch_a_before}, now {epoch_a_detached})"
    );

    // Hard-kill A (SIGKILL via `Drop`, exactly like `lone_survivor_and_
    // isolation_fencing`'s own unclean-death leg), with no self-expire.
    drop(server_a);

    // Let A's heartbeat genuinely lapse past the configured node-lease TTL
    // before waiting for B's real stale-node watchdog. The production
    // `expire()` CAS itself is gated on heartbeat staleness
    // (`heartbeat < now() - lease_ttl`), so this sleep is not cosmetic.
    tokio::time::sleep(NODE_LEASE_TTL * 2).await;

    // From here on, everything is B's real production
    // `spawn_orphan_reaper_janitor` loop: the stale-node watchdog flips A's
    // node row, the committed-expired orphan scan steals A's claim, the
    // durable authority records the owner loss under the stolen claim, and
    // B releases the claim so whichever node resumes or expires the session
    // takes a free one. Poll Postgres for the effect rather than driving the
    // sweep (it is crate-private; this harness cannot call it). The reaper
    // runs every 500ms here, so a reclaim takes a few sweeps after the
    // lease lapses; the bound only absorbs a slow host.
    const RECLAIM_BOUND: Duration = Duration::from_secs(60);
    let reclaim_started = Instant::now();
    loop {
        let reclaimed = match sm_session_claim_owner(&db, &stream_a).await {
            None => true,
            Some((owner, epoch)) => owner == node_b && epoch > epoch_a_detached,
        };
        if reclaimed && node_expired_flag(&db, &node_a).await == Some(true) {
            break;
        }
        assert!(
            reclaim_started.elapsed() < RECLAIM_BOUND,
            "node B's real orphan-reaper janitor never reclaimed A's orphaned sm_session \
             claim within {RECLAIM_BOUND:?} of the wait starting \
             (claim: {:?})",
            sm_session_claim_owner(&db, &stream_a).await
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    // Targeted, exactly-once settlement, proven via Postgres alone (this
    // harness has no in-process view into B's own SM session registry; the
    // claims and durable session tables are the shared, observable ground
    // truth both processes and this test agree on). Over several further
    // sweeps:
    // - A's claim never returns to A, and is either released or still held
    //   by B under the stolen epoch.
    // - A's session stays detached with its resource snapshot, its
    //   generation and its first detach time unchanged: the session was
    //   already detached, so recording the owner loss writes nothing, and it
    //   stays resumable for the rest of its window.
    // - B's own claim keeps its owner and epoch, and B's own session stays
    //   live: the targeted scan never touches a survivor's session.
    let settled_until = Instant::now() + Duration::from_secs(3);
    loop {
        if let Some((owner, epoch)) = sm_session_claim_owner(&db, &stream_a).await {
            assert_eq!(
                owner, node_b,
                "A's reclaimed sm_session claim may only be held by B"
            );
            assert!(
                epoch > epoch_a_detached,
                "B can hold A's claim only under a stolen epoch \
                 (A detached at {epoch_a_detached}, now {epoch})"
            );
        }
        assert_eq!(
            durable_session_row(&db, &stream_a).await,
            Some(detached_a),
            "A's detached session must be left exactly as A detached it"
        );
        assert!(
            sm_resource_snapshot_exists(&db, &stream_a).await,
            "A's resource snapshot must survive the reclaim"
        );

        let (owner_b_after, epoch_b_after) = sm_session_claim_owner(&db, &stream_b)
            .await
            .expect("B's own claim must still exist");
        assert_eq!(
            owner_b_after, node_b,
            "B's own claim must still be owned by B"
        );
        assert_eq!(
            epoch_b_after, epoch_b_before,
            "B's own claim epoch must be unchanged: never re-stolen"
        );
        assert_eq!(
            durable_session_row(&db, &stream_b)
                .await
                .map(|row| row.state),
            Some(DURABLE_STATE_LIVE),
            "B's own session must stay live"
        );

        if Instant::now() >= settled_until {
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }

    drop(server_b);
    drop(client_b);
}

/// ADR-0017 Phase 3 Slice 7 (deviation 21/34, council-adjudicated): the
/// deposed-owner-with-live-socket harness scenario's `RoomActor` variant —
/// bound to this slice per the phase plan's own text ("the `RoomActor`
/// variant of this same scenario is NOT carried [to Phase 4] — it already
/// lands in Slice 7"). Deviation 34 (no production `UserActor` claim
/// acquisition) is retired: UserActor claims are acquired in production,
/// and a graceful shutdown hands off the ones it still holds by retiring
/// the node identity (#1295). This harness still covers only the
/// `RoomActor` variant.
///
/// Scenario: a genuinely wedged, genuinely-claimed `RoomActor` (this node
/// really holds its Postgres claim via `PostgresClaimStore`), contested via
/// the steal-intent veto path (Slice 3, element 4's "Unwedge" text) —
/// proving the veto scan's health-check-fails branch reaches a real
/// `RoomActor` through `RoomLocalClaims`, not just `self_fence.rs`'s own
/// `FakeLocalClaims` unit tests. "Genuinely wedged" is produced only after
/// the room has completed durable restore and been published: its next
/// config persist never resolves, so the actor's mailbox loop is genuinely,
/// durably stuck processing a production mutation ahead of the health check.
/// This preserves the "wedged, not merely slow" precondition without asking
/// the registry to publish an actor whose initial restore never completed.
///
/// No cross-node proxy/production steal-intent reporter exists this phase
/// (Slice 3's `report_steal_intent` has no production caller until a
/// future slice wires cross-node MUC routing), so — mirroring Slice 3's
/// own dedicated tests — this harness seeds the steal-intent row directly
/// via `NodeLeaseStore::report_steal_intent` rather than faking a
/// production reporter call site that does not exist yet.
///
/// Runs the REAL `self_fence::run_node_lease` loop (not a reimplementation)
/// against real Postgres, with a short heartbeat interval, and asserts the
/// wedged `RoomActor` is hard-killed within one heartbeat interval of the
/// intent being seeded — "reconciliation conflict-closes within one
/// heartbeat interval," the exact bound element 4's veto-scan text
/// promises.
#[tokio::test]
async fn deposed_owner_with_live_socket_room_actor_scenario() {
    use std::future::pending;
    use std::pin::Pin;
    use waddle_server::clustering::claims::NodeLeaseStore as _;
    use waddle_server::clustering::local_claims::RoomLocalClaims;
    use waddle_server::clustering::self_fence::{
        self, ConnectedPeerCount, LocallyClaimedEntities, NodeLeaseRunConfig,
    };
    use waddle_server::clustering::NodeLifecycle;
    use waddle_server::config::{ClusteringNodeLeaseConfig, ClusteringSelfFenceConfig};
    use waddle_xmpp::muc::durable::{
        DurableRoomState, MucDurableFuture, MucDurableStore, RoomClaimFenceContext,
    };
    use waddle_xmpp::muc::room_actor::{ConfigEffectPlan, HealthCheck, UpdateConfig};
    use waddle_xmpp::muc::{RoomConfig, RoomRegistry};
    use waddle_xmpp::ownership::{
        ClaimStore, Entity, EntityType, NodeIdentity, SharedNodeIdentity,
    };
    use waddle_xmpp::xep::xep0421::OccupantIdSecret;

    let Some(url) = waddle_ws_test_support::require_test_postgres_url() else {
        return;
    };
    let _guard = cluster_e2e_serial_lock().lock().await;

    let db = open_control_db(&url).await;
    reset_node_lease_tables(&db).await;
    db.guard()
        .await
        .expect("guard")
        .execute("DELETE FROM clustering_steal_intents", ())
        .await
        .expect("clean steal intents");

    // Initial restore succeeds so the room can be published. Its first
    // durable config mutation is the deliberate post-publication wedge.
    struct HangingDurableStore {
        expected_fence: RoomClaimFenceContext,
    }

    impl HangingDurableStore {
        fn new(expected_fence: RoomClaimFenceContext) -> Self {
            Self { expected_fence }
        }

        fn validate_fence(
            &self,
            room_jid: &jid::BareJid,
            fence: &RoomClaimFenceContext,
        ) -> Result<(), waddle_xmpp::XmppError> {
            let expected_entity = Entity::new(EntityType::RoomActor, room_jid.to_string());
            if fence.entity == expected_entity && fence == &self.expected_fence {
                Ok(())
            } else {
                Err(waddle_xmpp::XmppError::internal(
                    "test store received an unexpected exact room claim fence",
                ))
            }
        }
    }

    impl MucDurableStore for HangingDurableStore {
        fn load_room_state_fenced<'a>(
            &'a self,
            room_jid: &'a jid::BareJid,
            fence: &'a RoomClaimFenceContext,
        ) -> MucDurableFuture<'a, Option<DurableRoomState>> {
            let validation = self.validate_fence(room_jid, fence);
            Box::pin(async move {
                validation?;
                Ok(None)
            })
        }

        fn commit_room_mutation<'a>(
            &'a self,
            room_jid: &'a jid::BareJid,
            fence: &'a RoomClaimFenceContext,
            intent: waddle_xmpp::muc::RoomDurableMutation,
            _effects: waddle_xmpp::muc::RoomMutationEffects,
        ) -> waddle_xmpp::muc::RoomCommitFuture<'a> {
            if let Err(error) = self.validate_fence(room_jid, fence) {
                return Box::pin(async move {
                    let _ = error;
                    Err(waddle_xmpp::muc::RoomCommitError::NotOwner)
                });
            }
            if matches!(intent, waddle_xmpp::muc::RoomDurableMutation::Config { .. }) {
                return Box::pin(pending()) as Pin<Box<_>>;
            }
            Box::pin(async move {
                Ok(waddle_xmpp::muc::RoomCommitOutcome {
                    coordinates: waddle_xmpp::muc::RoomCommittedCoordinates {
                        lifecycle: waddle_xmpp::muc::RoomLifecycleId::generate(),
                        revision: waddle_xmpp::muc::RoomRevision::initial(),
                    },
                    reservation: None,
                })
            })
        }

        fn check_exact_claim_fence<'a>(
            &'a self,
            room_jid: &'a jid::BareJid,
            fence: &'a RoomClaimFenceContext,
        ) -> MucDurableFuture<'a, bool> {
            let matches = self.validate_fence(room_jid, fence).is_ok();
            Box::pin(async move { Ok(matches) })
        }
    }

    let identity = NodeIdentity::new(
        uuid::Uuid::new_v4().to_string(),
        uuid::Uuid::new_v4().to_string(),
    );
    let node_lease_store = PostgresClaimStore::new(db.clone());
    node_lease_store
        .register(&identity, None)
        .await
        .expect("register node lease");
    let claim_store: std::sync::Arc<dyn ClaimStore> =
        std::sync::Arc::new(PostgresClaimStore::new(db.clone()));
    let room_jid: jid::BareJid = format!("wedged-{}@muc.example.com", uuid::Uuid::new_v4())
        .parse()
        .expect("valid room JID");
    let entity = Entity::new(EntityType::RoomActor, room_jid.to_string());
    let expected_epoch = claim_store
        .ensure_claimed(&entity, &identity)
        .await
        .expect("pre-acquire the exact room claim expected by the durable-store fake");
    let expected_fence =
        RoomClaimFenceContext::new(entity.clone(), identity.clone(), expected_epoch);

    let occupant_id_secret =
        OccupantIdSecret::try_new(b"test-occupant-id-secret-32-bytes-long".to_vec())
            .expect("valid test occupant-id secret");
    let room_registry = RoomRegistry::spawn(
        "muc.example.com".to_string(),
        occupant_id_secret,
        waddle_xmpp::xep::xep0317::ServerHats::default(),
        None,
    );
    room_registry
        .wire_clustering_claims(
            std::sync::Arc::clone(&claim_store),
            SharedNodeIdentity::new(identity.clone()),
            Some(std::sync::Arc::new(HangingDurableStore::new(
                expected_fence,
            ))),
            None,
        )
        .await;

    let room_local_claims = RoomLocalClaims::new();
    room_local_claims.wire(room_registry.clone());

    let actor_ref = room_registry
        .get_or_create_room(
            room_jid.clone(),
            "w-1".to_string(),
            "c-1".to_string(),
            RoomConfig::default(),
        )
        .await
        .expect("get_or_create_room genuinely claims and spawns the room")
        .actor_ref;

    actor_ref
        .tell(UpdateConfig {
            config: RoomConfig::default(),
            effect_plan: ConfigEffectPlan::DirectAudience,
        })
        .await
        .expect("enqueue post-publication mutation wedge");

    // Confirm genuinely wedged before proceeding: the config update is FIFO
    // ahead of this bounded health ask and cannot finish its durable persist.
    let health = actor_ref
        .ask(HealthCheck)
        .mailbox_timeout(Duration::from_millis(300))
        .reply_timeout(Duration::from_millis(300))
        .await;
    assert!(
        health.is_err(),
        "the room actor must be genuinely wedged for this scenario to be meaningful"
    );

    // Seed the steal-intent (Slice 3's veto path) from a distinct
    // "reporter" identity — mirroring Slice 3's own dedicated tests, since
    // no production reporter call site exists for RoomActor claims yet.
    let reporter = NodeIdentity::new(
        uuid::Uuid::new_v4().to_string(),
        uuid::Uuid::new_v4().to_string(),
    );
    node_lease_store
        .report_steal_intent(&entity, &reporter)
        .await
        .expect("report steal intent");

    // Drive the REAL node-lease loop with a short heartbeat interval so
    // the veto scan's next tick is imminent.
    let heartbeat_interval = Duration::from_millis(200);
    let stop_token = CancellationToken::new();
    let local_claims: std::sync::Arc<dyn LocallyClaimedEntities> = room_local_claims;
    let live_identity = SharedNodeIdentity::new(identity.clone());
    tokio::spawn(self_fence::run_node_lease(
        node_lease_store,
        identity,
        stop_token.clone(),
        NodeLeaseRunConfig {
            pod_template_hash: None,
            lease_config: ClusteringNodeLeaseConfig {
                heartbeat_interval,
                lease_ttl: Duration::from_secs(30),
                claim_release_budget: Duration::from_secs(5),
            },
            self_fence_config: ClusteringSelfFenceConfig::default(),
            connected_peers: ConnectedPeerCount::new(),
            local_claims,
            readiness: NodeLifecycle::new(),
            live_identity,
            peer_id: None,
            claim_store,
            claim_release_budget: Duration::from_secs(5),
            shutdown_sm_drain: None,
        },
    ));

    // The veto scan's next tick must observe the health-check failure and
    // proactively demote (hard-kill) the wedged room actor —
    // "reconciliation conflict-closes within one heartbeat interval" once
    // the health-ask itself resolves. `RoomLocalClaims::health_check`'s own
    // bounded ask (`ROOM_HEALTH_CHECK_TIMEOUT`, 5s in production) is the
    // dominant term, not the heartbeat interval itself (which only governs
    // how promptly the scan *starts*) — the deadline below accounts for
    // that bound plus one heartbeat interval of scheduling slack.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8) + heartbeat_interval;
    loop {
        if !actor_ref.is_alive() {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the wedged, genuinely-claimed RoomActor was never hard-killed by the \
             veto scan within the expected window"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    stop_token.cancel();
}

/// ADR-0017 Phase 4: the MUC join proxy wire shape, over two real processes.
/// Phase 3 deliberately bounced this exact case because the room owner was
/// fresh on another node and no cross-node MUC routing existed yet. Phase 4
/// changes that contract: node B must preserve node A as the single
/// authoritative RoomActor writer and proxy the join over the ordered relay,
/// carrying the owner-built XEP-0045 replies back to client B.
///
/// Client A joins a fresh instant room on node A (a real production join:
/// `RoomRegistryActor::acquire_room_claim` genuinely acquires the Postgres
/// claim under node A's identity) and stays connected, keeping A's
/// node-lease fresh — `steal_from_dead_owner` only ever applies to a
/// stale/dead owner (see `owner_lease_fresh`), so a live owner's claim is
/// never contested. Client B then joins the SAME room JID against node B:
/// node B's own `RoomRegistryActor` sees a fresh foreign owner, proxies the
/// join, and must return the owner node's roster/self-presence/subject
/// sequence instead of a local retry error.
#[tokio::test]
async fn muc_join_routes_to_foreign_room_owner() {
    let Some(postgres_url) = waddle_ws_test_support::require_test_postgres_url() else {
        eprintln!(
            "skipping muc_join_routes_to_foreign_room_owner: \
             WADDLE_TEST_POSTGRES_URL not set"
        );
        return;
    };
    let _serial = cluster_e2e_serial_lock().lock().await;

    let db = open_control_db(&postgres_url).await;
    let pool = generate_pool();
    reset_and_enroll(&db, &pool).await;
    reset_node_lease_tables(&db).await;

    const DOMAIN: &str = "localhost";
    const OWNER_USERNAME: &str = "admin";
    const NS_MUC: &str = "http://jabber.org/protocol/muc";

    let port_a = free_tcp_port();
    let port_b = free_tcp_port();
    let (server_a, _node_a, _peer_a) =
        spawn_cluster_server(&postgres_url, &pool.pool_env, port_a, &[port_b]).await;
    let (server_b, _node_b, _peer_b) =
        spawn_cluster_server(&postgres_url, &pool.pool_env, port_b, &[port_a]).await;

    wait_for_readiness(&server_a, true, Duration::from_secs(15)).await;
    wait_for_readiness(&server_b, true, Duration::from_secs(15)).await;

    let owner_password = server_b.fixed_account_password().to_string();

    let room = format!("slice11-foreign-{}@muc.{DOMAIN}", uuid::Uuid::new_v4());

    // Client A joins first, against node A: an XEP-0045 instant-room join
    // (bare `<x xmlns='.../muc'/>`), which genuinely creates the room and
    // grants Owner — the real production `acquire_room_claim` path, not a
    // seeded/faked claim.
    let resource_a = format!("muc-owner-a-{}", uuid::Uuid::new_v4());
    let mut client_a = WsXmppClient::connect_and_auth(
        &server_a.ws_url(),
        DOMAIN,
        OWNER_USERNAME,
        &owner_password,
        &resource_a,
    )
    .await
    .expect("client A connects to node A");
    client_a
        .send(&format!(
            r#"<presence to="{room}/owner-a"><x xmlns="{NS_MUC}"/></presence>"#
        ))
        .await
        .expect("client A sends join presence");
    client_a
        .recv_until(|frame| frame.contains("<subject"))
        .await
        .expect("client A's join completes (room created, A is Owner)");
    // A new room is locked until its owner configures it (XEP-0045
    // section 10.1.1); unlock it so client B's join is admitted.
    waddle_ws_test_support::iq::unlock_created_room(&mut client_a, &room).await;

    // Client B, a SEPARATE bare JID on node B (a different process),
    // attempts to join the SAME room while A is still live. Node B must not
    // steal the room claim or bounce locally; it proxies the join to node A
    // and writes node A's XEP-0045 join replies back to B's client.
    let resource_b = format!("muc-joiner-b-{}", uuid::Uuid::new_v4());
    let mut client_b = WsXmppClient::connect_and_auth(
        &server_b.ws_url(),
        DOMAIN,
        CLUSTER_PEER_USERNAME,
        CLUSTER_PEER_PASSWORD,
        &resource_b,
    )
    .await
    .expect("client B connects to node B");
    client_b
        .send(&format!(
            r#"<presence to="{room}/joiner-b"><x xmlns="{NS_MUC}"/></presence>"#
        ))
        .await
        .expect("client B sends join presence against the foreign-owned room");

    let join_replies = client_b
        .recv_until(|frame| frame.contains("<subject"))
        .await
        .expect("client B's remote-owner join completes");

    assert!(
        join_replies.iter().all(|frame| {
            !(frame.contains("<presence") && frame.contains("type='error'"))
        }),
        "remote MUC join must not fall back to the Phase 3 resource-constraint bounce: {join_replies:?}"
    );
    assert!(
        join_replies.iter().any(|frame| {
            frame.contains("<presence")
                && (frame.contains("from='") || frame.contains("from=\""))
                && frame.contains("/joiner-b")
                && (frame.contains("status code='110'") || frame.contains("status code=\"110\""))
        }),
        "remote MUC join must include XEP-0045 self-presence status 110: {join_replies:?}"
    );

    client_b
        .close()
        .await
        .expect("client B closes after remote-owner join");
    let unavailable = client_a
        .recv_matching(|frame| {
            frame.contains("<presence")
                && frame.contains(&room)
                && frame.contains("/joiner-b")
                && (frame.contains("type='unavailable'") || frame.contains("type=\"unavailable\""))
        })
        .await
        .expect("client A receives remote MUC unavailable for client B");
    assert!(
        unavailable.contains(&room) && unavailable.contains("/joiner-b"),
        "remote MUC cleanup must relay occupant unavailable through the owner node: {unavailable}"
    );

    drop(server_a);
    drop(server_b);
    drop(client_a);
}

/// #1749: both local-owner fan-out and relayed ingress must deliver the
/// XEP-0045 §7.4 reflection and receipt every canonical obligation.
///
/// Runs at whatever ingress protocol epoch the database has reached: the
/// relay carries the stanza and the canonical envelope has no manifest
/// below the mailbox epoch, and the mailbox carries it with a sealed
/// manifest from that epoch on.
#[tokio::test]
async fn groupchat_fanout_reaches_foreign_node_occupant_and_terminalizes() {
    groupchat_fanout_terminalizes(false).await;
}

/// The same exchange at the mailbox epoch: every copy of a sealed room
/// message, the copy for the occupant on the other node included, is
/// receipted, so the canonical rows become terminal.
#[tokio::test]
async fn groupchat_fanout_terminalizes_at_the_mailbox_epoch() {
    groupchat_fanout_terminalizes(true).await;
}

async fn groupchat_fanout_terminalizes(mailbox_epoch: bool) {
    let Some(postgres_url) = waddle_ws_test_support::require_test_postgres_url() else {
        eprintln!("skipping groupchat fan-out regression: WADDLE_TEST_POSTGRES_URL not set");
        return;
    };
    let _serial = cluster_e2e_serial_lock().lock().await;
    let db = open_control_db(&postgres_url).await;
    let pool = generate_pool();
    reset_and_enroll(&db, &pool).await;
    reset_node_lease_tables(&db).await;
    let port_a = free_tcp_port();
    let port_b = free_tcp_port();
    let (server_a, _node_a, _peer_a) =
        spawn_cluster_server(&postgres_url, &pool.pool_env, port_a, &[port_b]).await;
    let (server_b, _node_b, _peer_b) =
        spawn_cluster_server(&postgres_url, &pool.pool_env, port_b, &[port_a]).await;
    wait_for_readiness(&server_a, true, Duration::from_secs(15)).await;
    wait_for_readiness(&server_b, true, Duration::from_secs(15)).await;
    if mailbox_epoch {
        activate_mailbox_epoch(&db).await;
    }

    // Use the database clock, preserving sub-millisecond precision. Never
    // include old non-terminal rows left by another test in the shared DB.
    let started_at: String = {
        let conn = db.guard().await.expect("test start DB guard");
        let mut rows = conn
            .query("SELECT now()::text", ())
            .await
            .expect("DB clock");
        rows.next()
            .await
            .expect("clock query")
            .expect("clock row")
            .get(0)
            .expect("clock timestamp")
    };
    let room: jid::BareJid = format!("fanout-{}@muc.localhost", uuid::Uuid::new_v4())
        .parse()
        .expect("unique room JID");
    let owner = room
        .with_resource_str("owner-a")
        .expect("owner occupant JID");
    let joiner = room
        .with_resource_str("joiner-b")
        .expect("joiner occupant JID");
    let mut client_a = WsXmppClient::connect_and_auth(
        &server_a.ws_url(),
        "localhost",
        "admin",
        server_b.fixed_account_password(),
        &format!("fanout-a-{}", uuid::Uuid::new_v4()),
    )
    .await
    .expect("client A authenticates on node A");
    join_fanout_room(&mut client_a, &room, "owner-a").await;
    let mut client_b = WsXmppClient::connect_and_auth(
        &server_b.ws_url(),
        "localhost",
        CLUSTER_PEER_USERNAME,
        CLUSTER_PEER_PASSWORD,
        &format!("fanout-b-{}", uuid::Uuid::new_v4()),
    )
    .await
    .expect("client B authenticates on node B");
    join_fanout_room(&mut client_b, &room, "joiner-b").await;

    let body_a = format!("local-owner-{}", uuid::Uuid::new_v4());
    let body_b = format!("relayed-owner-{}", uuid::Uuid::new_v4());
    // Retain socket failures until after the DB check so a failed reflection
    // also reports which canonical obligations are stuck.
    let mut failures = Vec::new();
    client_a
        .send(&String::from(&fanout_message(&room, "m1", Some(&body_a))))
        .await
        .expect("A sends local-owner groupchat");
    for (client, label) in [
        (&mut client_b, "B receives local-owner copy"),
        (&mut client_a, "A receives local self-reflection"),
    ] {
        if let Err(error) =
            receive_fanout_copy(client, &owner, "m1", Some(&body_a), FANOUT_COPY_BUDGET).await
        {
            failures.push(format!("{label}: {error}"));
        }
    }
    client_b
        .send(&String::from(&fanout_message(&room, "m2", Some(&body_b))))
        .await
        .expect("B sends relayed groupchat");
    for (client, label) in [
        (&mut client_a, "A receives relayed copy"),
        (&mut client_b, "B receives ACK self-reflection"),
    ] {
        if let Err(error) =
            receive_fanout_copy(client, &joiner, "m2", Some(&body_b), FANOUT_COPY_BUDGET).await
        {
            failures.push(format!("{label}: {error}"));
        }
    }
    client_a
        .send(&String::from(&fanout_message(&room, "chat-state", None)))
        .await
        .expect("A sends bodyless composing groupchat");
    if let Err(error) = receive_fanout_copy(
        &mut client_b,
        &owner,
        "chat-state",
        None,
        FANOUT_COPY_BUDGET,
    )
    .await
    {
        failures.push(format!("B receives bodyless composing: {error}"));
    }
    if let Err(error) = wait_for_fanout_receipts(&db, &started_at, mailbox_epoch).await {
        failures.push(error);
    }
    for (client, label) in [(&mut client_a, "A"), (&mut client_b, "B")] {
        // Earlier receives reject stale IDs; this final bounded drain catches
        // duplicates queued after the final expected reflection as well.
        match client
            .recv_matching_within(Duration::from_millis(500), |frame| {
                frame.parse::<minidom::Element>().is_ok_and(|element| {
                    element.is("message", waddle_xmpp::ns::JABBER_CLIENT)
                        && matches!(element.attr("id"), Some("m1" | "m2"))
                })
            })
            .await
        {
            Ok(frame) => failures.push(format!("{label} received duplicate reflection: {frame}")),
            Err(error) if error.starts_with("Timeout waiting") => {}
            Err(error) => failures.push(format!("{label} duplicate check failed: {error}")),
        }
    }
    eprintln!("fanout socket/receipt failures: {failures:?}");

    client_b.close().await.expect("client B closes");
    let unavailable = client_a
        .recv_matching_within(Duration::from_secs(10), |frame| {
            frame.parse::<minidom::Element>().is_ok_and(|element| {
                element.is("presence", waddle_xmpp::ns::JABBER_CLIENT)
                    && element.attr("from") == Some(joiner.to_string().as_str())
                    && element.attr("type") == Some("unavailable")
            })
        })
        .await
        .expect("A receives B's remote unavailable presence");
    eprintln!("remote cleanup: {unavailable}");
    client_a.close().await.expect("client A closes");
    assert!(
        failures.is_empty(),
        "groupchat regression failures: {failures:#?}"
    );
}

/// #1757: a blocked remote relay leaves durable progress for the local
/// non-sender only. Reuse the singleton swarm's fault handle; no second
/// `swarm::spawn` is legal in this integration-test binary.
///
/// A same-origin retransmission after relay recovery completes the remaining
/// copy before the maintenance grace period. The two subprocesses share
/// eligible rows, so aging this row cannot isolate origin-node maintenance:
/// B's maintenance can legitimately deliver its own local occupant copy.
async fn partial_room_fanout_completes_on_retransmission_after_relay_recovery(
    db: &Database,
    server_a: &TestServer,
    server_b: &TestServer,
    relay_b: &mut RelayHandle,
    node_a: &str,
    node_b: &str,
) {
    let epoch: i64 = {
        let conn = db.guard().await.expect("epoch guard");
        let mut rows = conn
            .query(
                "SELECT epoch::bigint FROM ingress_protocol_epoch WHERE id = 1",
                (),
            )
            .await
            .expect("ingress protocol epoch");
        rows.next()
            .await
            .expect("epoch query")
            .expect("epoch row")
            .get(0)
            .expect("epoch")
    };
    assert!(
        epoch < 2,
        "blocking B's relay blocks the remote copy only below the mailbox epoch (epoch {epoch}); \
         the durable mailbox carries it from epoch 2 on"
    );
    let room: jid::BareJid = format!("partial-{}@muc.localhost", uuid::Uuid::new_v4())
        .parse()
        .expect("unique partial room");
    let mut sender = WsXmppClient::connect_and_auth(
        &server_a.ws_url(),
        "localhost",
        CLUSTER_PEER_USERNAME,
        CLUSTER_PEER_PASSWORD,
        &format!("partial-s-{}", uuid::Uuid::new_v4()),
    )
    .await
    .expect("partial sender");
    join_fanout_room(&mut sender, &room, "sender").await;
    let mut local = WsXmppClient::connect_and_auth(
        &server_a.ws_url(),
        "localhost",
        CLUSTER_PEER_USERNAME,
        CLUSTER_PEER_PASSWORD,
        &format!("partial-a-{}", uuid::Uuid::new_v4()),
    )
    .await
    .expect("local non-sender");
    join_fanout_room(&mut local, &room, "local").await;
    let mut remote = WsXmppClient::connect_and_auth(
        &server_b.ws_url(),
        "localhost",
        "admin",
        server_b.fixed_account_password(),
        &format!("partial-b-{}", uuid::Uuid::new_v4()),
    )
    .await
    .expect("remote non-sender");
    join_fanout_room(&mut remote, &room, "remote").await;
    let local_jid: jid::FullJid = local
        .full_jid
        .as_ref()
        .expect("bound local JID")
        .parse()
        .expect("typed local JID");
    let remote_jid: jid::FullJid = remote
        .full_jid
        .as_ref()
        .expect("bound remote JID")
        .parse()
        .expect("typed remote JID");
    let from = room.with_resource_str("sender").expect("sender occupant");

    // Earlier singleton scenarios keep cluster-peer owned on A and admin
    // owned on B. Reuse those owners; socket placement alone is not proof.
    use waddle_xmpp::ownership::ClaimStore;
    let claims = PostgresClaimStore::new(db.clone());
    let local_claim = claims
        .current_claim(&Entity::new(
            EntityType::UserActor,
            local_jid.to_bare().to_string(),
        ))
        .await
        .expect("local owner lookup")
        .expect("local owner");
    let room_claim = claims
        .current_claim(&Entity::new(EntityType::RoomActor, room.to_string()))
        .await
        .expect("room owner lookup")
        .expect("room owner");
    let remote_claim = claims
        .current_claim(&Entity::new(
            EntityType::UserActor,
            remote_jid.to_bare().to_string(),
        ))
        .await
        .expect("remote owner lookup")
        .expect("remote owner");
    assert!(local_claim.owner_lease_fresh && room_claim.owner_lease_fresh);
    assert!(remote_claim.owner_lease_fresh);
    assert_eq!(room_claim.owner, local_claim.owner);
    assert_eq!(local_claim.owner.node_id, node_a);
    assert_eq!(remote_claim.owner.node_id, node_b);

    // Establish a complete broadcast baseline before injecting the fault.
    let baseline = send_partial_fanout(&mut sender, &room, "m1").await;
    receive_fanout_copy(&mut local, &from, "m1", None, FANOUT_COPY_BUDGET)
        .await
        .expect("warm local copy");
    receive_fanout_copy(&mut remote, &from, "m1", None, FANOUT_COPY_BUDGET)
        .await
        .expect("warm remote copy");
    receive_fanout_copy(&mut sender, &from, "m1", None, FANOUT_COPY_BUDGET)
        .await
        .expect("warm reflection");
    let baseline_key = partial_fanout_key(db, &baseline).await;
    tokio::time::timeout(Duration::from_secs(15), async {
        while !partial_fanout_terminal(db, baseline_key).await {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("warm broadcast terminalizes");

    // A healthy same-origin retry must use completed canonical progress rather
    // than sending the remote occupant's copy a second time.
    send_partial_fanout_with_origin(&mut sender, &room, "m1", baseline).await;
    for (client, label) in [(&mut local, "local"), (&mut remote, "remote")] {
        let duplicate = client
            .recv_matching_within(Duration::from_millis(500), |frame| {
                frame.parse::<minidom::Element>().is_ok_and(|element| {
                    element.is("message", waddle_xmpp::ns::JABBER_CLIENT)
                        && element.attr("id") == Some("m1")
                })
            })
            .await;
        assert!(
            matches!(duplicate, Err(ref error) if error.starts_with("Timeout waiting")),
            "completed {label} occupant copy cannot repeat: {duplicate:?}"
        );
    }

    // RelaySleep blocks only the relay actor, preserving B's live resource,
    // fresh user claim and room membership. The fault ask itself times out
    // before the handler wakes; assertions stay inside the 60s recovery grace.
    let blocked_at = tokio::time::Instant::now();
    assert!(
        relay_b.sleep(30_000).await.is_err(),
        "sleep ask must time out"
    );
    let pending = send_partial_fanout(&mut sender, &room, "m2").await;
    receive_fanout_copy(&mut local, &from, "m2", None, FANOUT_COPY_BUDGET)
        .await
        .expect("local copy before timeout");
    let pending_key = partial_fanout_key(db, &pending).await;
    tokio::time::timeout(Duration::from_secs(15), async {
        while partial_fanout_resources(db, pending_key).await != vec![local_jid.clone()] {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("only local non-sender has progress");
    assert!(!partial_fanout_terminal(db, pending_key).await);
    assert!(
        blocked_at.elapsed() < Duration::from_secs(25),
        "assert while relay is blocked and before maintenance eligibility"
    );
    assert_eq!(
        partial_fanout_resources(db, pending_key).await,
        vec![local_jid.clone()]
    );
    assert!(!partial_fanout_terminal(db, pending_key).await);
    {
        let conn = db.guard().await.expect("aggregate receipt snapshot");
        let mut rows = conn.query(
            "SELECT count(*) FROM ingress_effect_receipts WHERE message_key = ?::uuid AND kind = 2",
            waddle_server::db_params![pending_key.to_string()],
        ).await.expect("aggregate receipt count");
        let count: i64 = rows
            .next()
            .await
            .expect("aggregate query")
            .expect("aggregate row")
            .get(0)
            .expect("aggregate count");
        assert_eq!(
            count, 0,
            "local progress cannot settle the remote obligation"
        );
    }
    let claim = PostgresClaimStore::new(db.clone())
        .current_claim(&Entity::new(
            EntityType::UserActor,
            remote_jid.to_bare().to_string(),
        ))
        .await
        .expect("remote claim lookup")
        .expect("remote claim");
    assert!(claim.owner_lease_fresh);
    assert_eq!(
        claim.owner.node_id, node_b,
        "B remains remote-owned during the relay fault"
    );
    let absent = remote
        .recv_matching_within(Duration::from_millis(250), |frame| {
            frame.parse::<minidom::Element>().is_ok_and(|element| {
                element.is("message", waddle_xmpp::ns::JABBER_CLIENT)
                    && element.attr("id") == Some("m2")
            })
        })
        .await;
    assert!(
        matches!(absent, Err(ref error) if error.starts_with("Timeout waiting")),
        "remote occupant must have no copy while relay is blocked: {absent:?}"
    );

    // The original reflection may already have completed before the relay
    // stall. Its exact receipt prevents a retransmission from resending it.
    let first_reflection = sender
        .recv_matching_within(Duration::from_millis(250), |frame| {
            frame.parse::<minidom::Element>().is_ok_and(|element| {
                element.is("message", waddle_xmpp::ns::JABBER_CLIENT)
                    && element.attr("id") == Some("m2")
            })
        })
        .await;
    assert!(
        first_reflection.is_ok()
            || matches!(&first_reflection, Err(error) if error.starts_with("Timeout waiting")),
        "sender remains connected while the relay is blocked: {first_reflection:?}"
    );
    // Restore reachability, then exercise a real same-origin retransmission.
    // The socket and durable receipts prove recovery; this does not assume
    // that the failed attempt permanently diverted an unchanged channel.
    ping_until(relay_b, node_b, Duration::from_secs(35))
        .await
        .expect("B relay wakes");
    send_partial_fanout_with_origin(&mut sender, &room, "m2", pending).await;
    if first_reflection.is_err() {
        receive_fanout_copy(&mut sender, &from, "m2", None, FANOUT_COPY_BUDGET)
            .await
            .expect("the original reflection must arrive after relay recovery");
    }
    receive_fanout_copy(&mut remote, &from, "m2", None, FANOUT_COPY_BUDGET)
        .await
        .expect("remaining remote copy arrives after relay recovery");
    assert_eq!(partial_fanout_key(db, &pending).await, pending_key);
    let mut completed = vec![local_jid, remote_jid];
    completed.sort();
    tokio::time::timeout(Duration::from_secs(15), async {
        while partial_fanout_resources(db, pending_key).await != completed
            || !partial_fanout_terminal(db, pending_key).await
        {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("both occupant receipts settle the partial fanout and terminalize the row");
    {
        let conn = db
            .guard()
            .await
            .expect("recovered aggregate receipt snapshot");
        let mut rows = conn.query(
            "SELECT count(*) FROM ingress_effect_receipts WHERE message_key = ?::uuid AND kind = 2",
            waddle_server::db_params![pending_key.to_string()],
        ).await.expect("recovered aggregate receipt count");
        let count: i64 = rows
            .next()
            .await
            .expect("aggregate query")
            .expect("aggregate row")
            .get(0)
            .expect("aggregate count");
        assert_eq!(count, 1, "all non-sender copies settle the aggregate");
    }
    // The local occupant's append is keyed by (obligation, resource) in
    // `sm_ingress_appends`, so the retry can never allocate it twice.
    let local_duplicate = local
        .recv_matching_within(Duration::from_millis(500), |frame| {
            frame.parse::<minidom::Element>().is_ok_and(|element| {
                element.is("message", waddle_xmpp::ns::JABBER_CLIENT)
                    && element.attr("id") == Some("m2")
            })
        })
        .await;
    assert!(
        matches!(local_duplicate, Err(ref error) if error.starts_with("Timeout waiting")),
        "retransmission must not duplicate the local copy: {local_duplicate:?}"
    );
    // The remote occupant's copy is at-least-once: the fault-delayed first
    // relay attempt can land on node B after the relay wakes, and the retry's
    // relayed copy lands as well. This occupant is LIVE, so its copy is a live
    // socket send, and live sends carry no idempotency key (#1776). It is NOT
    // the #1778 residue: since #1778 the receiving node's *detached* append is
    // keyed by the origin's obligation, which is what the local assertion above
    // proves. Any extra frame must be the same canonical message, never a
    // different one.
    let remote_duplicate = remote
        .recv_matching_within(Duration::from_millis(500), |frame| {
            frame.parse::<minidom::Element>().is_ok_and(|element| {
                element.is("message", waddle_xmpp::ns::JABBER_CLIENT)
                    && element.attr("id") == Some("m2")
            })
        })
        .await;
    if let Ok(frame) = remote_duplicate {
        let element: minidom::Element = frame.parse().expect("duplicate remote copy parses");
        assert_eq!(element.attr("from"), Some(from.to_string().as_str()));
        assert_eq!(element.attr("type"), Some("groupchat"));
        eprintln!("remote copy delivered at-least-once after relay recovery (live send, #1776)");
    }
    assert!(partial_fanout_terminal(db, pending_key).await);
    assert!(
        blocked_at.elapsed() < Duration::from_secs(55),
        "check completion before maintenance eligibility"
    );
    remote.close().await.expect("remote closes");
    local.close().await.expect("local closes");
    sender.close().await.expect("sender closes");
}

async fn send_partial_fanout(
    sender: &mut WsXmppClient,
    room: &jid::BareJid,
    id: &str,
) -> uuid::Uuid {
    let origin = uuid::Uuid::new_v4();
    send_partial_fanout_with_origin(sender, room, id, origin).await;
    origin
}

async fn send_partial_fanout_with_origin(
    sender: &mut WsXmppClient,
    room: &jid::BareJid,
    id: &str,
    origin: uuid::Uuid,
) {
    use minidom::rxml::xml_ncname;
    use minidom::Element;
    let mut message = fanout_message(room, id, None);
    message.append_child(
        Element::builder("origin-id", waddle_xmpp::xep::NS_SID)
            .attr(xml_ncname!("id").to_owned(), origin.to_string())
            .build(),
    );
    sender
        .send(&String::from(&message))
        .await
        .expect("send partial fanout");
}

async fn partial_fanout_key(db: &Database, origin: &uuid::Uuid) -> uuid::Uuid {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let conn = db.guard().await.expect("partial key guard");
            let mut rows = conn
                .query(
                    "SELECT message_key::text FROM ingress_origin_aliases WHERE origin_id = ?",
                    waddle_server::db_params![origin.to_string()],
                )
                .await
                .expect("partial canonical key");
            if let Some(row) = rows.next().await.expect("partial alias query") {
                let key: String = row.get(0).expect("stored message key");
                return key.parse().expect("typed message key");
            }
            drop(rows);
            drop(conn);
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("partial fanout admission")
}

async fn partial_fanout_terminal(db: &Database, key: uuid::Uuid) -> bool {
    let conn = db.guard().await.expect("terminal guard");
    let mut rows = conn
        .query(
            "SELECT terminal_at IS NOT NULL FROM ingress_messages WHERE message_key = ?::uuid",
            waddle_server::db_params![key.to_string()],
        )
        .await
        .expect("terminal query");
    rows.next()
        .await
        .expect("terminal row query")
        .expect("canonical row")
        .get(0)
        .expect("terminal flag")
}

async fn partial_fanout_resources(db: &Database, key: uuid::Uuid) -> Vec<jid::FullJid> {
    let conn = db.guard().await.expect("progress guard");
    let mut rows = conn.query(
        "SELECT resource FROM ingress_delivery_receipts WHERE message_key = ?::uuid AND kind = 2 ORDER BY resource",
        waddle_server::db_params![key.to_string()],
    ).await.expect("per-occupant progress query");
    let mut resources = Vec::new();
    while let Some(row) = rows.next().await.expect("progress row") {
        let resource: String = row.get(0).expect("stored resource");
        resources.push(resource.parse().expect("typed occupant resource"));
    }
    resources
}

const FANOUT_COPY_BUDGET: Duration = Duration::from_secs(10);

async fn receive_fanout_copy(
    client: &mut WsXmppClient,
    from: &jid::FullJid,
    id: &str,
    body: Option<&str>,
    budget: Duration,
) -> Result<(), String> {
    let frame = client
        .recv_matching_within(budget, |frame| {
            frame.parse::<minidom::Element>().is_ok_and(|element| {
                element.is("message", waddle_xmpp::ns::JABBER_CLIENT)
                    && matches!(element.attr("id"), Some("m1" | "m2" | "chat-state"))
            })
        })
        .await?;
    eprintln!("reflection {id}: {frame}");
    let element: minidom::Element = frame.parse().map_err(|error| format!("{error}"))?;
    if element.attr("id") != Some(id)
        || element.attr("type") != Some("groupchat")
        || element.attr("from") != Some(from.to_string().as_str())
    {
        return Err(format!("expected groupchat from {from}: {frame}"));
    }
    if let Some(body) = body {
        let room = from.to_bare().to_string();
        let ids: Vec<_> = element
            .children()
            .filter(|child| {
                child.is("stanza-id", "urn:xmpp:sid:0") && child.attr("by") == Some(room.as_str())
            })
            .collect();
        if element
            .get_child("body", waddle_xmpp::ns::JABBER_CLIENT)
            .map(|b| b.text())
            != Some(body.to_string())
            || ids.len() != 1
            || ids[0].attr("id").is_none_or(str::is_empty)
        {
            return Err(format!(
                "expected body and one nonempty room stanza-id: {frame}"
            ));
        }
    } else if element
        .get_child("composing", waddle_xmpp::xep::xep0085::NS_CHATSTATES)
        .is_none()
        || element
            .get_child("body", waddle_xmpp::ns::JABBER_CLIENT)
            .is_some()
    {
        return Err(format!("expected bodyless composing reflection: {frame}"));
    }
    Ok(())
}

/// Wait until every canonical row since `started_at` is terminal with all
/// its receipts. Each row must carry the envelope of the epoch it was
/// committed at: version 1 below the mailbox epoch and version 2, which
/// holds the sealed room manifest, from it on. `require_mailbox_epoch`
/// refuses a database that has not reached the mailbox epoch.
async fn wait_for_fanout_receipts(
    db: &Database,
    started_at: &str,
    require_mailbox_epoch: bool,
) -> Result<(), String> {
    let epoch: i64 = {
        let conn = db.guard().await.expect("epoch read guard");
        let mut rows = conn
            .query(
                "SELECT epoch::bigint FROM ingress_protocol_epoch WHERE id = 1",
                (),
            )
            .await
            .expect("ingress protocol epoch");
        rows.next()
            .await
            .expect("epoch query")
            .expect("epoch row")
            .get(0)
            .expect("epoch")
    };
    if require_mailbox_epoch && epoch < 2 {
        return Err(format!(
            "the database is at ingress protocol epoch {epoch}, not the mailbox epoch"
        ));
    }
    let envelope_version: i64 = if epoch >= 2 { 2 } else { 1 };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    let mut diagnostic = Vec::new();
    loop {
        let snapshot = async {
            let conn = db.guard().await.expect("ingress snapshot guard");
            let mut rows = conn
                .query(
                    "SELECT m.message_key::text, m.created_at::text, m.terminal_at IS NOT NULL,
                    (SELECT count(*) FROM ingress_effect_intents i
                     WHERE i.message_key = m.message_key AND i.kind = 2),
                    (SELECT count(*) FROM ingress_effect_intents i
                     WHERE i.message_key = m.message_key AND NOT EXISTS (
                         SELECT 1 FROM ingress_effect_receipts r
                         WHERE r.message_key = i.message_key AND r.kind = i.kind
                           AND r.semantic_identity_hash = i.semantic_identity_hash)),
                    (SELECT coalesce(string_agg(i.kind::text, ',' ORDER BY i.kind), '')
                     FROM ingress_effect_intents i WHERE i.message_key = m.message_key
                       AND NOT EXISTS (SELECT 1 FROM ingress_effect_receipts r
                         WHERE r.message_key = i.message_key AND r.kind = i.kind
                           AND r.semantic_identity_hash = i.semantic_identity_hash)),
                    m.envelope_version = ?
                 FROM ingress_messages m WHERE m.created_at >= CAST(? AS timestamptz)
                 ORDER BY m.created_at, m.message_key",
                    waddle_server::db_params![envelope_version, started_at.to_string()],
                )
                .await
                .expect("scoped canonical receipt snapshot");
            let mut count = 0;
            let mut route_rows = 0;
            let mut complete = true;
            let mut details = Vec::new();
            while let Some(row) = rows.next().await.expect("canonical row") {
                let key: String = row.get(0).expect("message key");
                let created: String = row.get(1).expect("created_at");
                let terminal: bool = row.get(2).expect("terminal flag");
                let routes: i64 = row.get(3).expect("route intent count");
                let missing: i64 = row.get(4).expect("missing receipt count");
                let pending: String = row.get(5).expect("pending kinds");
                let envelope: bool = row.get(6).expect("envelope version flag");
                count += 1;
                route_rows += usize::from(routes > 0);
                complete &= terminal && missing == 0 && envelope;
                details.push(format!("{key} created_at={created} terminal={terminal} envelope_v{envelope_version}={envelope} route_intents={routes} missing={missing} pending kinds=[{pending}]"));
            }
            // All three sends, including the bodyless state, must have a
            // canonical route row; zero rows is never success.
            (complete && count >= 3 && route_rows >= 3, details)
        };
        let (complete, details) = match tokio::time::timeout_at(deadline, snapshot).await {
            Ok(result) => result,
            Err(_) => {
                return Err(format!(
                    "ingress query exceeded 15s; last rows: {diagnostic:#?}"
                ))
            }
        };
        diagnostic = details;
        if complete {
            eprintln!("terminal canonical rows since {started_at}: {diagnostic:#?}");
            return Ok(());
        }
        if tokio::time::Instant::now() + Duration::from_millis(250) >= deadline {
            return Err(format!("ingress did not terminalize with all receipts and three route rows within 15s (start={started_at}): {diagnostic:#?}"));
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// #1445: a Muji (XEP-0272) `session-initiate` whose signaling lands on
/// the replica that does NOT own the room actor must succeed — relayed
/// to the claim owner, minted there, replies written back through the
/// receiving node — instead of the historical `room_not_found`
/// `<forbidden/>` denial (~29% of production joins at 2 replicas).
///
/// Negative control: a room no node has ever created (no claim row
/// anywhere) still denies with `<forbidden/>` — the relay must not turn
/// genuinely-nonexistent rooms into retry loops.
#[tokio::test]
async fn muji_initiate_routes_to_foreign_room_owner() {
    let Some(postgres_url) = waddle_ws_test_support::require_test_postgres_url() else {
        eprintln!(
            "skipping muji_initiate_routes_to_foreign_room_owner: \
             WADDLE_TEST_POSTGRES_URL not set"
        );
        return;
    };
    let _serial = cluster_e2e_serial_lock().lock().await;

    let db = open_control_db(&postgres_url).await;
    let pool = generate_pool();
    reset_and_enroll(&db, &pool).await;
    reset_node_lease_tables(&db).await;

    const DOMAIN: &str = "localhost";
    const OWNER_USERNAME: &str = "admin";
    const NS_MUC: &str = "http://jabber.org/protocol/muc";
    // Keep the fixture alive across both nodes: preparation performs actual
    // admin HTTP probes, answered here with an empty provider inventory.
    let livekit_admin = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
        .mount(&livekit_admin)
        .await;
    let livekit_ws_url = livekit_admin.uri().replacen("http://", "ws://", 1);
    let livekit_envs: &[(&str, &str)] = &[
        ("LIVEKIT_API_KEY", "APItestkeycluster"),
        (
            "LIVEKIT_API_SECRET",
            "test-secret-with-at-least-32-bytes-of-payload",
        ),
        ("LIVEKIT_WS_URL", &livekit_ws_url),
        ("LIVEKIT_TURN_HOST", "turn.example.test"),
        (
            "LIVEKIT_TURN_SHARED_SECRET",
            "turn-shared-secret-value-also-long-enough",
        ),
        (
            "LIVEKIT_WEBHOOK_SECRET",
            "test-webhook-secret-with-at-least-32-bytes",
        ),
    ];

    let port_a = free_tcp_port();
    let port_b = free_tcp_port();
    let (server_a, _node_a, _peer_a) = spawn_cluster_server_with_envs(
        &postgres_url,
        &pool.pool_env,
        port_a,
        &[port_b],
        livekit_envs,
    )
    .await;
    let (server_b, _node_b, _peer_b) = spawn_cluster_server_with_envs(
        &postgres_url,
        &pool.pool_env,
        port_b,
        &[port_a],
        livekit_envs,
    )
    .await;

    wait_for_readiness(&server_a, true, Duration::from_secs(15)).await;
    wait_for_readiness(&server_b, true, Duration::from_secs(15)).await;

    let owner_password = server_b.fixed_account_password().to_string();
    let room = format!("muji-foreign-{}@muc.{DOMAIN}", uuid::Uuid::new_v4());

    // Client A creates and joins the room on node A — node A holds the
    // room claim and the occupancy.
    let resource_a = format!("muji-owner-a-{}", uuid::Uuid::new_v4());
    let mut client_a = WsXmppClient::connect_and_auth(
        &server_a.ws_url(),
        DOMAIN,
        OWNER_USERNAME,
        &owner_password,
        &resource_a,
    )
    .await
    .expect("client A connects to node A");
    client_a
        .send(&format!(
            r#"<presence to="{room}/owner-a"><x xmlns="{NS_MUC}"/></presence>"#
        ))
        .await
        .expect("client A sends join presence");
    client_a
        .recv_until(|frame| frame.contains("<subject"))
        .await
        .expect("client A's join completes (room created, A is Owner)");
    // A new room is locked until its owner configures it (XEP-0045
    // section 10.1.1); unlock it so client B's join is admitted.
    waddle_ws_test_support::iq::unlock_created_room(&mut client_a, &room).await;

    // Client B joins the same room THROUGH NODE B (relayed join), so B
    // is an occupant whose occupancy lives on node A.
    let resource_b = format!("muji-joiner-b-{}", uuid::Uuid::new_v4());
    let mut client_b = WsXmppClient::connect_and_auth(
        &server_b.ws_url(),
        DOMAIN,
        CLUSTER_PEER_USERNAME,
        CLUSTER_PEER_PASSWORD,
        &resource_b,
    )
    .await
    .expect("client B connects to node B");
    client_b
        .send(&format!(
            r#"<presence to="{room}/joiner-b"><x xmlns="{NS_MUC}"/></presence>"#
        ))
        .await
        .expect("client B sends join presence");
    client_b
        .recv_until(|frame| frame.contains("<subject"))
        .await
        .expect("client B's relayed join completes");

    // Client B's Muji session-initiate hits node B, which has no room
    // actor. Pre-#1445 this denied with room_not_found; now it must be
    // relayed to node A, minted there, and answered with the IQ ack +
    // the focus's session-accept carrying a real token.
    client_b
        .send(&String::from(&muji_initiate_iq(&room, "cross-node-1")))
        .await
        .expect("client B sends Muji session-initiate against node B");
    let replies = client_b
        .recv_until(|frame| frame.contains("session-accept"))
        .await
        .expect("client B receives the focus's session-accept via the relay");
    assert!(
        replies.iter().all(|frame| !frame.contains("<forbidden")
            && !frame.contains("type='error'")
            && !frame.contains("type=\"error\"")),
        "cross-node Muji join must not be denied: {replies:?}"
    );
    assert!(
        replies.iter().any(|frame| {
            frame.contains("session-accept")
                && frame.contains("<token")
                && frame.contains("isfocus")
        }),
        "the relayed mint must produce a token-bearing session-accept: {replies:?}"
    );

    // Cross-node teardown (#1445): the terminate must reach the SAME
    // node the initiate registered on, or the owner keeps a phantom
    // in-call participant — which additionally suppresses DeleteRoom
    // for every other occupant. Here we assert only that the relayed
    // terminate is accepted rather than erroring; the owner-side
    // registry effect is pinned deterministically by
    // `jingle_muji_relay`'s unit tests, which can observe the SFU
    // registry directly instead of inferring it from the wire.
    client_b
        .send(&String::from(&muji_terminate_iq(&room, "cross-node-1")))
        .await
        .expect("client B sends Muji session-terminate against node B");
    let terminate_reply = client_b
        .recv_matching(|frame| frame.contains("mjt-cross-node-1"))
        .await
        .expect("the relayed terminate is answered");
    assert!(
        !terminate_reply.contains("<error"),
        "a cross-node hangup must never fail: {terminate_reply}"
    );

    // XEP-0272 puts `<muji/>` only on the initiate: a plain XEP-0166
    // `session-terminate` names its session by `sid` alone. Node B never
    // owned the registration, so it must resolve the sid to the room it
    // relayed the initiate for and carry the hangup to node A, which clears
    // the participant's call presence for the other occupants.
    client_b
        .send(&muji_active_presence(&room, "joiner-b"))
        .await
        .expect("client B advertises an active call");
    // Frames A receives are kept, so a failure shows what arrived instead.
    let mut seen_by_a = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    let saw_active_call = loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match client_a.recv_timeout(remaining).await {
            Ok(frame) => {
                let matched = frame.contains("<presence")
                    && frame.contains(&format!("{room}/joiner-b"))
                    && frame.contains("<muji");
                seen_by_a.push(frame);
                if matched {
                    break true;
                }
            }
            Err(_) => break false,
        }
    };
    assert!(
        saw_active_call,
        "client A sees client B's active call presence; frames received: {seen_by_a:#?}"
    );
    client_b
        .send(&String::from(&muji_initiate_iq(&room, "cross-node-2")))
        .await
        .expect("client B re-initiates on node B");
    client_b
        .recv_until(|frame| frame.contains("session-accept"))
        .await
        .expect("client B's second session is accepted");
    client_b
        .send(&String::from(&plain_terminate_iq("cross-node-2")))
        .await
        .expect("client B sends a plain terminate against node B");
    let plain_reply = client_b
        .recv_matching(|frame| frame.contains("mjt-plain-cross-node-2"))
        .await
        .expect("the plain terminate is answered");
    assert!(
        !plain_reply.contains("<error"),
        "a plain terminate of a relayed session must succeed: {plain_reply}"
    );
    client_a
        .recv_matching(|frame| {
            frame.contains("<presence")
                && frame.contains(&format!("{room}/joiner-b"))
                && !frame.contains("<muji")
        })
        .await
        .expect("a plain terminate clears the caller's call presence on the owner");
    client_b
        .send(&String::from(&plain_terminate_iq("never-initiated")))
        .await
        .expect("client B sends a plain terminate for an unknown session");
    let unknown_reply = client_b
        .recv_matching(|frame| frame.contains("mjt-plain-never-initiated"))
        .await
        .expect("the unknown session is answered");
    assert!(
        unknown_reply.contains("unknown-session"),
        "an unknown sid stays an unknown session: {unknown_reply}"
    );

    // Negative control: a room with NO claim anywhere is genuinely
    // nonexistent — the terminal room_not_found denial survives.
    let ghost = format!("muji-ghost-{}@muc.{DOMAIN}", uuid::Uuid::new_v4());
    client_b
        .send(&String::from(&muji_initiate_iq(&ghost, "ghost-1")))
        .await
        .expect("client B sends Muji session-initiate for an unclaimed room");
    let denial = client_b
        .recv_matching(|frame| frame.contains("mji-ghost-1") && frame.contains("<error"))
        .await
        .expect("unclaimed room still denies");
    assert!(
        denial.contains("<forbidden"),
        "unclaimed-room denial must keep the historical <forbidden/> shape: {denial}"
    );

    client_b.close().await.expect("client B closes");
    drop(server_a);
    drop(server_b);
    drop(client_a);
}

/// XEP-0045 §7.13 and §8.6 voice requests and approvals for a room whose
/// actor lives on the other replica: a visitor on node B asks for voice, the
/// moderators (on both nodes) receive the approval form, and a moderator
/// on node B approves it, all carried to the claim owner on node A.
#[tokio::test]
async fn voice_request_and_approval_route_to_foreign_room_owner() {
    let Some(postgres_url) = waddle_ws_test_support::require_test_postgres_url() else {
        eprintln!(
            "skipping voice_request_and_approval_route_to_foreign_room_owner: \
             WADDLE_TEST_POSTGRES_URL not set"
        );
        return;
    };
    let _serial = cluster_e2e_serial_lock().lock().await;

    let db = open_control_db(&postgres_url).await;
    let pool = generate_pool();
    reset_and_enroll(&db, &pool).await;
    reset_node_lease_tables(&db).await;

    const DOMAIN: &str = "localhost";
    const NS_MUC: &str = "http://jabber.org/protocol/muc";
    const NS_MUC_ADMIN: &str = "http://jabber.org/protocol/muc#admin";
    const NS_XDATA: &str = "jabber:x:data";
    const FORM_TYPE_REQUEST: &str = "http://jabber.org/protocol/muc#request";

    let port_a = free_tcp_port();
    let port_b = free_tcp_port();
    // The harness's server-owner accounts (`admin`, `cluster-peer`) hold the
    // owner affiliation in every room, and XEP-0045 section 8.4 forbids
    // revoking an owner's voice by anyone. The visitor is therefore a plain
    // account, seeded on both nodes under one password.
    const VISITOR_USERNAME: &str = "voice-visitor";
    const VISITOR_PASSWORD: &str = "voice-visitor-password";
    let accounts = [(VISITOR_USERNAME, VISITOR_PASSWORD)];
    let ports_a = [port_b];
    let ports_b = [port_a];
    let (server_a, _node_a, _peer_a) = spawn_cluster_node(ClusterNode {
        postgres_url: &postgres_url,
        pool_env: &pool.pool_env,
        swarm_port: port_a,
        bootstrap_ports: &ports_a,
        selectors: NodeSelectors::DURABLE_COORDINATOR,
        accounts: &accounts,
        extra_envs: &[],
    })
    .await;
    let (server_b, _node_b, _peer_b) = spawn_cluster_node(ClusterNode {
        postgres_url: &postgres_url,
        pool_env: &pool.pool_env,
        swarm_port: port_b,
        bootstrap_ports: &ports_b,
        selectors: NodeSelectors::DURABLE_COORDINATOR,
        accounts: &accounts,
        extra_envs: &[],
    })
    .await;
    wait_for_readiness(&server_a, true, Duration::from_secs(15)).await;
    wait_for_readiness(&server_b, true, Duration::from_secs(15)).await;

    let owner_password = server_b.fixed_account_password().to_string();
    let room = format!("voice-foreign-{}@muc.{DOMAIN}", uuid::Uuid::new_v4());

    // Node A holds the room claim and its owner.
    let mut owner = WsXmppClient::connect_and_auth(
        &server_a.ws_url(),
        DOMAIN,
        "admin",
        &owner_password,
        &format!("voice-owner-{}", uuid::Uuid::new_v4()),
    )
    .await
    .expect("the owner connects to node A");
    owner
        .send(&format!(
            r#"<presence to="{room}/owner"><x xmlns="{NS_MUC}"/></presence>"#
        ))
        .await
        .expect("the owner joins");
    owner
        .recv_until(|frame| frame.contains("<subject"))
        .await
        .expect("the owner's join completes");
    waddle_ws_test_support::iq::unlock_created_room(&mut owner, &room).await;

    // Two sessions of the peer account join through node B, whose room
    // actor is on node A: a moderator and a visitor.
    let connect_b = |resource: &str| {
        let url = server_b.ws_url();
        let resource = format!("{resource}-{}", uuid::Uuid::new_v4());
        async move {
            WsXmppClient::connect_and_auth(
                &url,
                DOMAIN,
                CLUSTER_PEER_USERNAME,
                CLUSTER_PEER_PASSWORD,
                &resource,
            )
            .await
            .expect("a client connects to node B")
        }
    };
    let mut moderator = connect_b("voice-mod").await;
    let mut visitor = WsXmppClient::connect_and_auth(
        &server_b.ws_url(),
        DOMAIN,
        VISITOR_USERNAME,
        VISITOR_PASSWORD,
        &format!("voice-visitor-{}", uuid::Uuid::new_v4()),
    )
    .await
    .expect("the visitor account connects to node B");
    for (client, nick) in [(&mut moderator, "mod-b"), (&mut visitor, "visitor-b")] {
        client
            .send(&format!(
                r#"<presence to="{room}/{nick}"><x xmlns="{NS_MUC}"/></presence>"#
            ))
            .await
            .expect("a client of node B joins");
        client
            .recv_until(|frame| frame.contains("<subject"))
            .await
            .expect("the relayed join completes");
    }
    let set_role = |id: &str, nick: &str, role: &str| {
        format!(
            r#"<iq type="set" id="{id}" to="{room}"><query xmlns="{NS_MUC_ADMIN}"><item nick="{nick}" role="{role}"/></query></iq>"#
        )
    };
    for (id, nick, role) in [
        ("role-mod", "mod-b", "moderator"),
        ("role-visitor", "visitor-b", "visitor"),
    ] {
        owner
            .send(&set_role(id, nick, role))
            .await
            .expect("the owner changes a role");
        let answer = owner
            .recv_matching(|frame| frame.contains(id) && frame.contains("<iq"))
            .await
            .expect("the role change is answered");
        assert!(
            frame_has_attr(&answer, "type", "result"),
            "the owner's role change succeeds: {answer}"
        );
    }
    // The visitor has been told of its role before it asks.
    let visitor_occupant = format!("{room}/visitor-b");
    visitor
        .recv_matching_within(Duration::from_secs(15), |frame| {
            frame_is_occupant_role(frame, &visitor_occupant, "visitor")
        })
        .await
        .expect("the visitor learns of its role");

    // §7.13: the visitor on node B asks the room.
    let form = |extra: &str| {
        format!(
            r#"<x xmlns="{NS_XDATA}" type="submit"><field var="FORM_TYPE"><value>{FORM_TYPE_REQUEST}</value></field><field var="muc#role"><value>participant</value></field>{extra}</x>"#
        )
    };
    visitor
        .send(&format!(
            r#"<message to="{room}" id="voice-req">{}</message>"#,
            form("")
        ))
        .await
        .expect("the visitor requests voice");
    // The owner's session and the moderator on node B both receive the
    // approval form, from the room.
    let at_owner = owner
        .recv_matching(|frame| frame.contains(FORM_TYPE_REQUEST) && frame.contains("visitor-b"))
        .await
        .expect("the owner receives the approval form");
    assert!(
        at_owner.contains(&format!("from=\"{room}\""))
            || at_owner.contains(&format!("from='{room}'")),
        "{at_owner}"
    );
    let at_moderator = moderator
        .recv_matching(|frame| frame.contains(FORM_TYPE_REQUEST) && frame.contains("visitor-b"))
        .await
        .expect("the moderator on node B receives the approval form");
    assert!(!at_moderator.contains("type=\"error\"") && !at_moderator.contains("type='error'"));

    // A second request in quick succession is refused by the owner and the
    // refusal reaches the visitor on node B.
    visitor
        .send(&format!(
            r#"<message to="{room}" id="voice-req-2">{}</message>"#,
            form("")
        ))
        .await
        .expect("the visitor requests voice again");
    let refused = visitor
        .recv_matching(|frame| frame.contains("voice-req-2") && frame.contains("<error"))
        .await
        .expect("the repeat request is refused");
    assert!(refused.contains("resource-constraint"), "{refused}");

    // §8.6: the moderator on node B answers with the form, allowed.
    let visitor_full = {
        at_moderator
            .split("muc#jid")
            .nth(1)
            .and_then(|rest| rest.split("<value>").nth(1))
            .and_then(|rest| rest.split("</value>").next())
            .expect("the approval form names the requester")
            .to_owned()
    };
    moderator
        .send(&format!(
            r#"<message to="{room}" id="voice-allow">{}</message>"#,
            form(&format!(
                r#"<field var="muc#jid"><value>{visitor_full}</value></field><field var="muc#roomnick"><value>visitor-b</value></field><field var="muc#request_allow"><value>true</value></field>"#
            ))
        ))
        .await
        .expect("the moderator approves");
    let granted = visitor
        .recv_until(|frame| frame_is_occupant_role(frame, &visitor_occupant, "participant"))
        .await
        .expect("the visitor is granted voice");
    assert!(
        granted
            .iter()
            .all(|frame| !frame.contains("type=\"error\"")),
        "{granted:?}"
    );
    owner
        .recv_matching(|frame| frame_is_occupant_role(frame, &visitor_occupant, "participant"))
        .await
        .expect("the owner sees the role change");

    // A non-moderator on node B is refused, and the refusal comes back.
    visitor
        .send(&format!(
            r#"<message to="{room}" id="voice-forged">{}</message>"#,
            form(&format!(
                r#"<field var="muc#jid"><value>{visitor_full}</value></field><field var="muc#roomnick"><value>visitor-b</value></field><field var="muc#request_allow"><value>true</value></field>"#
            ))
        ))
        .await
        .expect("the visitor sends a forged approval");
    let forged = visitor
        .recv_matching(|frame| frame.contains("voice-forged") && frame.contains("<error"))
        .await
        .expect("the forged approval is refused");
    assert!(forged.contains("forbidden"), "{forged}");

    drop(owner);
    drop(moderator);
    drop(visitor);
    drop(server_a);
    drop(server_b);
}

/// #1594: a `participant_joined` webhook that lands on the replica NOT
/// holding the room's claim must converge that participant's media
/// grants immediately — relayed to the claim owner, which re-derives
/// the occupant's XEP-0045 voice from its authoritative room actor and
/// pushes it to LiveKit. Observable as the owner's Twirp
/// `UpdateParticipant` call against the (mocked) LiveKit admin API,
/// where pre-#1594 the delivery was merely acknowledged and enforcement
/// waited for the owner's 60s reconciliation tick.
#[tokio::test]
async fn participant_joined_webhook_reasserts_grants_on_foreign_room_owner() {
    let Some(postgres_url) = waddle_ws_test_support::require_test_postgres_url() else {
        eprintln!(
            "skipping participant_joined_webhook_reasserts_grants_on_foreign_room_owner: \
             WADDLE_TEST_POSTGRES_URL not set"
        );
        return;
    };
    let _serial = cluster_e2e_serial_lock().lock().await;

    let db = open_control_db(&postgres_url).await;
    let pool = generate_pool();
    reset_and_enroll(&db, &pool).await;
    reset_node_lease_tables(&db).await;

    const DOMAIN: &str = "localhost";
    const OWNER_USERNAME: &str = "admin";
    const WEBHOOK_SECRET: &str = "test-webhook-secret-with-at-least-32-bytes";

    // Fake LiveKit admin origins, ONE PER NODE. `admin_base_url_from_ws`
    // derives the admin REST base by swapping the `LIVEKIT_WS_URL`
    // scheme (`ws://` → `http://`) on the same authority, so giving
    // each node its own mock attributes every admin call to the node
    // that made it — the assertion below is "the OWNER pushed", not
    // "someone pushed".
    async fn fake_livekit_admin() -> (wiremock::MockServer, String) {
        let mock = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .mount(&mock)
            .await;
        let ws_url = mock.uri().replacen("http://", "ws://", 1);
        (mock, ws_url)
    }
    let (livekit_admin_a, ws_url_a) = fake_livekit_admin().await;
    let (livekit_admin_b, ws_url_b) = fake_livekit_admin().await;

    fn livekit_envs(ws_url: &str) -> Vec<(&str, &str)> {
        vec![
            ("LIVEKIT_API_KEY", "APItestkeycluster"),
            (
                "LIVEKIT_API_SECRET",
                "test-secret-with-at-least-32-bytes-of-payload",
            ),
            ("LIVEKIT_WS_URL", ws_url),
            ("LIVEKIT_TURN_HOST", "turn.example.test"),
            (
                "LIVEKIT_TURN_SHARED_SECRET",
                "turn-shared-secret-value-also-long-enough",
            ),
            ("LIVEKIT_WEBHOOK_SECRET", WEBHOOK_SECRET),
        ]
    }

    let port_a = free_tcp_port();
    let port_b = free_tcp_port();
    let (server_a, _node_a, _peer_a) = spawn_cluster_server_with_envs(
        &postgres_url,
        &pool.pool_env,
        port_a,
        &[port_b],
        &livekit_envs(&ws_url_a),
    )
    .await;
    let (server_b, _node_b, _peer_b) = spawn_cluster_server_with_envs(
        &postgres_url,
        &pool.pool_env,
        port_b,
        &[port_a],
        &livekit_envs(&ws_url_b),
    )
    .await;

    wait_for_readiness(&server_a, true, Duration::from_secs(15)).await;
    wait_for_readiness(&server_b, true, Duration::from_secs(15)).await;

    let owner_password = server_b.fixed_account_password().to_string();
    let room = format!("grants-foreign-{}@muc.{DOMAIN}", uuid::Uuid::new_v4());

    // Client A creates and joins the room on node A — node A holds the
    // room claim and the authoritative occupancy.
    let resource_a = format!("grants-owner-a-{}", uuid::Uuid::new_v4());
    let mut client_a = WsXmppClient::connect_and_auth(
        &server_a.ws_url(),
        DOMAIN,
        OWNER_USERNAME,
        &owner_password,
        &resource_a,
    )
    .await
    .expect("client A connects to node A");
    client_a
        .send(&String::from(&muc_join_presence(&room, "owner-a")))
        .await
        .expect("client A sends join presence");
    client_a
        .recv_until(|frame| frame.contains("<subject"))
        .await
        .expect("client A's join completes (room created, A is Owner)");
    // A new room is locked until its owner configures it (XEP-0045
    // section 10.1.1); unlock it so client B's join is admitted.
    waddle_ws_test_support::iq::unlock_created_room(&mut client_a, &room).await;

    // Client B joins the same room THROUGH NODE B (relayed join), so
    // B's occupancy — and therefore B's voice — lives on node A while
    // node B has no room actor.
    let resource_b = format!("grants-joiner-b-{}", uuid::Uuid::new_v4());
    let mut client_b = WsXmppClient::connect_and_auth(
        &server_b.ws_url(),
        DOMAIN,
        CLUSTER_PEER_USERNAME,
        CLUSTER_PEER_PASSWORD,
        &resource_b,
    )
    .await
    .expect("client B connects to node B");
    client_b
        .send(&String::from(&muc_join_presence(&room, "joiner-b")))
        .await
        .expect("client B sends join presence");
    client_b
        .recv_until(|frame| frame.contains("<subject"))
        .await
        .expect("client B's relayed join completes");

    // LiveKit reports B's SFU join to node B — the NON-owning replica.
    // Pre-#1594 this was acknowledged with grants unenforced until the
    // owner's reconcile tick; now node B must relay the re-assert to
    // node A synchronously with the delivery.
    // Capture the provider attributes from credentials authorized for this
    // exact room seat, rather than inventing a generation in the webhook.
    let media_sid = format!("grants-media-{}", uuid::Uuid::new_v4());
    client_b
        .send(&String::from(&muji_initiate_iq(&room, &media_sid)))
        .await
        .expect("client B requests issued Muji credentials");
    let media_accept = client_b
        .recv_matching(|frame| frame.contains("session-accept") && frame.contains(&media_sid))
        .await
        .expect("owner issues Muji credentials to client B");
    let media_accept: xmpp_parsers::minidom::Element =
        media_accept.parse().expect("session accept XML");
    let issued = media_accept
        .children()
        .find(|child| child.name() == "jingle")
        .and_then(|jingle| jingle.children().find(|child| child.name() == "content"))
        .and_then(|content| content.children().find(|child| child.name() == "transport"))
        .and_then(|transport| transport.children().find(|child| child.name() == "token"))
        .expect("issued JWT")
        .text();
    #[derive(serde::Deserialize)]
    struct MediaClaims {
        attributes: waddle_sfu::ParticipantAttributes,
    }
    let mut validation = jsonwebtoken::Validation::new(jsonwebtoken::Algorithm::HS256);
    validation.set_required_spec_claims::<&str>(&[]);
    let attributes = jsonwebtoken::decode::<MediaClaims>(
        &issued,
        &jsonwebtoken::DecodingKey::from_secret(b"test-secret-with-at-least-32-bytes-of-payload"),
        &validation,
    )
    .expect("verify owner-issued JWT")
    .claims
    .attributes;
    assert!(attributes.media_generation.is_some());
    let identity = format!("{CLUSTER_PEER_USERNAME}@{DOMAIN}/{resource_b}");
    let body = serde_json::to_vec(&serde_json::json!({
        "id": format!("EV_{}", uuid::Uuid::new_v4()),
        "event": "participant_joined",
        "room": { "name": room, "sid": "RM_cluster_grants" },
        "participant": {
            "identity": identity,
            "sid": "PA_cluster_grants",
            "attributes": attributes
        },
    }))
    .expect("webhook body");
    let response = reqwest::Client::new()
        .post(format!(
            "{}/api/v1/livekit/webhook",
            server_b.http_base_url()
        ))
        .header("Authorization", livekit_webhook_auth(WEBHOOK_SECRET, &body))
        .body(body)
        .send()
        .await
        .expect("post LiveKit webhook to the non-owning node");
    assert!(
        response.status().is_success(),
        "a cross-node re-assertable join must be acknowledged, got {}",
        response.status()
    );

    // The OWNER (node A) pushes the re-derived grant to LiveKit. The
    // push is fire-and-forget after the relay reply, so poll briefly.
    // Each node has its own mock, so this attributes the push to node
    // A structurally, not by timing alone.
    let is_update_for_identity = |request: &wiremock::Request| {
        request.url.path() == "/twirp/livekit.RoomService/UpdateParticipant"
            && String::from_utf8_lossy(&request.body).contains(&identity)
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let requests = livekit_admin_a
            .received_requests()
            .await
            .unwrap_or_default();
        if requests.iter().any(is_update_for_identity) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the claim owner (node A) must push an UpdateParticipant for the \
             relayed re-assert; node A admin requests seen: {:?}",
            requests
                .iter()
                .map(|request| request.url.path().to_string())
                .collect::<Vec<_>>()
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    // And the non-owning webhook receiver must NOT have pushed it —
    // node B has no local actor, so an UpdateParticipant from B would
    // mean the relay was bypassed by some local fallback.
    let node_b_requests = livekit_admin_b
        .received_requests()
        .await
        .unwrap_or_default();
    assert!(
        !node_b_requests.iter().any(is_update_for_identity),
        "the non-owning node must not push grants for this join; node B \
         admin requests seen: {:?}",
        node_b_requests
            .iter()
            .map(|request| request.url.path().to_string())
            .collect::<Vec<_>>()
    );

    client_b.close().await.expect("client B closes");
    drop(server_a);
    drop(server_b);
    drop(client_a);
}

/// Signed `Authorization` header for a synthetic LiveKit webhook body,
/// matching LiveKit's scheme: a JWT over the body's SHA-256, signed
/// with the deployment's webhook secret.
fn livekit_webhook_auth(secret: &str, body: &[u8]) -> String {
    use sha2::Digest;
    let mut hasher = sha2::Sha256::new();
    hasher.update(body);
    let claims = serde_json::json!({
        "sha256": base64::engine::general_purpose::STANDARD.encode(hasher.finalize()),
        "exp": (chrono::Utc::now() + chrono::Duration::seconds(60)).timestamp(),
        "iat": chrono::Utc::now().timestamp(),
    });
    let token = jsonwebtoken::encode(
        &jsonwebtoken::Header::default(),
        &claims,
        &jsonwebtoken::EncodingKey::from_secret(secret.as_bytes()),
    )
    .expect("sign LiveKit webhook");
    format!("Bearer {token}")
}

/// Muji `session-terminate` IQ for `room` — the hangup counterpart of
/// [`muji_initiate_iq`]. XEP-0272 requires only the `<muji room='…'/>`
/// marker on terminate, no contents.
fn muji_terminate_iq(room: &str, sid: &str) -> xmpp_parsers::minidom::Element {
    use waddle_xmpp::xep::xep0166::NS_JINGLE;
    use waddle_xmpp::xep::xep0272::NS_MUJI;
    use xmpp_parsers::minidom::Element;

    let jingle = Element::builder("jingle", NS_JINGLE)
        .attr(
            minidom::rxml::xml_ncname!("action").to_owned(),
            "session-terminate",
        )
        .attr(minidom::rxml::xml_ncname!("sid").to_owned(), sid)
        .append(
            Element::builder("muji", NS_MUJI)
                .attr(minidom::rxml::xml_ncname!("room").to_owned(), room)
                .build(),
        )
        .build();
    Element::builder("iq", waddle_xmpp::ns::JABBER_CLIENT)
        .attr(minidom::rxml::xml_ncname!("type").to_owned(), "set")
        .attr(
            minidom::rxml::xml_ncname!("id").to_owned(),
            format!("mjt-{sid}"),
        )
        .attr(
            minidom::rxml::xml_ncname!("to").to_owned(),
            "calls.localhost",
        )
        .append(jingle)
        .build()
}

/// Plain (`<muji/>`-less) XEP-0166 `session-terminate` for `sid`.
fn plain_terminate_iq(sid: &str) -> xmpp_parsers::minidom::Element {
    use waddle_xmpp::xep::xep0166::NS_JINGLE;
    use xmpp_parsers::minidom::Element;

    let jingle = Element::builder("jingle", NS_JINGLE)
        .attr(
            minidom::rxml::xml_ncname!("action").to_owned(),
            "session-terminate",
        )
        .attr(minidom::rxml::xml_ncname!("sid").to_owned(), sid)
        .build();
    Element::builder("iq", waddle_xmpp::ns::JABBER_CLIENT)
        .attr(minidom::rxml::xml_ncname!("type").to_owned(), "set")
        .attr(
            minidom::rxml::xml_ncname!("id").to_owned(),
            format!("mjt-plain-{sid}"),
        )
        .attr(
            minidom::rxml::xml_ncname!("to").to_owned(),
            "calls.localhost",
        )
        .append(jingle)
        .build()
}

/// XEP-0272 presence advertising an active audio call from `room/nick`.
fn muji_active_presence(room: &str, nick: &str) -> String {
    use waddle_xmpp::xep::xep0272::NS_MUJI;
    use xmpp_parsers::minidom::Element;

    let content = Element::builder("content", NS_MUJI)
        .attr(
            minidom::rxml::xml_ncname!("creator").to_owned(),
            "initiator",
        )
        .attr(minidom::rxml::xml_ncname!("name").to_owned(), "audio")
        .append(
            Element::builder("description", "urn:xmpp:jingle:apps:rtp:1")
                .attr(minidom::rxml::xml_ncname!("media").to_owned(), "audio")
                .build(),
        )
        .build();
    let presence = Element::builder("presence", waddle_xmpp::ns::JABBER_CLIENT)
        .attr(
            minidom::rxml::xml_ncname!("to").to_owned(),
            format!("{room}/{nick}"),
        )
        .append(Element::builder("x", "http://jabber.org/protocol/muc").build())
        .append(Element::builder("muji", NS_MUJI).append(content).build())
        .build();
    String::from(&presence)
}

/// Muji `session-initiate` IQ for `room`, built with minidom builders
/// per the repo's XML-generation rule (id = `mji-{sid}`).
fn muji_initiate_iq(room: &str, sid: &str) -> xmpp_parsers::minidom::Element {
    use waddle_xmpp::xep::xep0166::NS_JINGLE;
    use waddle_xmpp::xep::xep0167::NS_JINGLE_RTP;
    use waddle_xmpp::xep::xep0272::NS_MUJI;
    use waddle_xmpp::xep::xep_waddle_livekit_transport::NS_WADDLE_LIVEKIT_TRANSPORT;
    use xmpp_parsers::minidom::Element;

    let payload_type = Element::builder("payload-type", NS_JINGLE_RTP)
        .attr(minidom::rxml::xml_ncname!("id").to_owned(), "111")
        .attr(minidom::rxml::xml_ncname!("name").to_owned(), "opus")
        .attr(minidom::rxml::xml_ncname!("clockrate").to_owned(), "48000")
        .attr(minidom::rxml::xml_ncname!("channels").to_owned(), "2")
        .build();
    let description = Element::builder("description", NS_JINGLE_RTP)
        .attr(minidom::rxml::xml_ncname!("media").to_owned(), "audio")
        .append(payload_type)
        .build();
    let content = Element::builder("content", NS_JINGLE)
        .attr(
            minidom::rxml::xml_ncname!("creator").to_owned(),
            "initiator",
        )
        .attr(minidom::rxml::xml_ncname!("name").to_owned(), "audio")
        .append(description)
        .append(Element::builder("transport", NS_WADDLE_LIVEKIT_TRANSPORT).build())
        .build();
    let jingle = Element::builder("jingle", NS_JINGLE)
        .attr(
            minidom::rxml::xml_ncname!("action").to_owned(),
            "session-initiate",
        )
        .attr(minidom::rxml::xml_ncname!("sid").to_owned(), sid)
        .append(content)
        .append(
            Element::builder("muji", NS_MUJI)
                .attr(minidom::rxml::xml_ncname!("room").to_owned(), room)
                .build(),
        )
        .build();
    Element::builder("iq", waddle_xmpp::ns::JABBER_CLIENT)
        .attr(minidom::rxml::xml_ncname!("type").to_owned(), "set")
        .attr(
            minidom::rxml::xml_ncname!("id").to_owned(),
            format!("mji-{sid}"),
        )
        .attr(
            minidom::rxml::xml_ncname!("to").to_owned(),
            "calls.localhost",
        )
        .append(jingle)
        .build()
}

/// ADR-0017 Phase 4: subscription presence and probes use the same ordered
/// relay as direct messages, while preserving RFC 6121 sender-local side
/// effects on the node that owns the originating resource.
#[tokio::test]
async fn subscription_presence_and_probe_route_to_foreign_user_owner() {
    let Some(postgres_url) = waddle_ws_test_support::require_test_postgres_url() else {
        eprintln!(
            "skipping subscription_presence_and_probe_route_to_foreign_user_owner: \
             WADDLE_TEST_POSTGRES_URL not set"
        );
        return;
    };
    let _serial = cluster_e2e_serial_lock().lock().await;

    let db = open_control_db(&postgres_url).await;
    let pool = generate_pool();
    reset_and_enroll(&db, &pool).await;
    reset_node_lease_tables(&db).await;
    reset_fixed_pair_roster(&db).await;

    const DOMAIN: &str = "localhost";
    const ADMIN_BARE: &str = "admin@localhost";
    const PEER_BARE: &str = "cluster-peer@localhost";

    let port_a = free_tcp_port();
    let port_b = free_tcp_port();
    let (server_a, node_a, _peer_a) =
        spawn_cluster_server(&postgres_url, &pool.pool_env, port_a, &[port_b]).await;
    let (server_b, node_b, _peer_b) =
        spawn_cluster_server(&postgres_url, &pool.pool_env, port_b, &[port_a]).await;

    wait_for_readiness(&server_a, true, Duration::from_secs(15)).await;
    wait_for_readiness(&server_b, true, Duration::from_secs(15)).await;

    // Both subprocesses share the same Postgres `users` table, and
    // `TestServer` reseeds the fixed admin account on startup. Server B is
    // started last, so its generated password is the live credential for
    // admin on both nodes.
    let admin_password = server_b.fixed_account_password().to_string();
    let admin_resource = format!("sub-owner-a-{}", uuid::Uuid::new_v4());
    let peer_resource = format!("sub-peer-b-{}", uuid::Uuid::new_v4());
    let mut admin = WsXmppClient::connect_and_auth(
        &server_a.ws_url(),
        DOMAIN,
        "admin",
        &admin_password,
        &admin_resource,
    )
    .await
    .expect("admin connects to node A");
    let mut peer = WsXmppClient::connect_and_auth(
        &server_b.ws_url(),
        DOMAIN,
        CLUSTER_PEER_USERNAME,
        CLUSTER_PEER_PASSWORD,
        &peer_resource,
    )
    .await
    .expect("cluster peer connects to node B");

    let _ = send_roster_get(&mut admin, "cluster-admin-roster-init").await;
    let _ = send_roster_get(&mut peer, "cluster-peer-roster-init").await;
    admin
        .send(&presence_xml(
            xmpp_parsers::presence::Type::None,
            None,
            Some("cluster-ready"),
        ))
        .await
        .expect("admin sends available presence");
    peer.send(&presence_xml(
        xmpp_parsers::presence::Type::None,
        None,
        None,
    ))
    .await
    .expect("peer sends available presence");

    peer.send(&presence_xml(
        xmpp_parsers::presence::Type::Subscribe,
        Some(ADMIN_BARE),
        None,
    ))
    .await
    .expect("peer sends cross-node subscribe");
    let peer_pending_push = peer
        .recv_matching(|frame| {
            frame.contains("jabber:iq:roster")
                && frame.contains(ADMIN_BARE)
                && frame_has_attr(frame, "ask", "subscribe")
        })
        .await
        .expect("peer receives sender-local pending subscribe roster push");
    assert!(
        peer_pending_push.contains(ADMIN_BARE),
        "sender-local subscribe roster push must name admin contact: {peer_pending_push}"
    );
    let admin_subscribe = admin
        .recv_matching(|frame| {
            frame.contains("<presence")
                && frame_has_attr(frame, "type", "subscribe")
                && frame_attr_starts_with(frame, "from", PEER_BARE)
        })
        .await
        .expect("admin receives subscribe through ordered relay");
    assert!(
        frame_has_attr(&admin_subscribe, "type", "subscribe"),
        "remote subscribe must retain RFC 6121 type: {admin_subscribe}"
    );
    use waddle_xmpp::ownership::ClaimStore as _;
    let claim_store = PostgresClaimStore::new(db.clone());
    let admin_claim = claim_store
        .current_claim(&Entity::new(EntityType::UserActor, ADMIN_BARE.to_string()))
        .await
        .expect("admin UserActor claim lookup")
        .expect("admin UserActor claim exists");
    assert_eq!(
        admin_claim.owner.node_id, node_a,
        "admin UserActor claim must stay on node A before approval"
    );
    let peer_claim = claim_store
        .current_claim(&Entity::new(EntityType::UserActor, PEER_BARE.to_string()))
        .await
        .expect("peer UserActor claim lookup")
        .expect("peer UserActor claim exists");
    assert_eq!(
        peer_claim.owner.node_id, node_b,
        "peer UserActor claim must stay on node B before approval"
    );

    admin
        .send(&presence_xml(
            xmpp_parsers::presence::Type::Subscribed,
            Some(PEER_BARE),
            None,
        ))
        .await
        .expect("admin approves peer subscription");
    let admin_approval_push = admin
        .recv_matching(|frame| {
            frame.contains("jabber:iq:roster")
                && frame.contains(PEER_BARE)
                && frame_has_attr(frame, "subscription", "from")
        })
        .await
        .expect("admin receives sender-local approval roster push");
    assert!(
        admin_approval_push.contains(PEER_BARE),
        "approval roster catch-up must name peer contact: {admin_approval_push}"
    );
    let mut approval_frames = Vec::new();
    let approval_deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < approval_deadline {
        let frame = peer
            .recv_timeout(Duration::from_millis(500))
            .await
            .unwrap_or_default();
        if !frame.is_empty() {
            approval_frames.push(frame);
        }
        let has_roster_push = approval_frames.iter().any(|frame| {
            frame.contains("jabber:iq:roster")
                && frame.contains(ADMIN_BARE)
                && frame_has_attr(frame, "subscription", "to")
        });
        let has_subscribed = approval_frames.iter().any(|frame| {
            frame.contains("<presence")
                && frame_has_attr(frame, "type", "subscribed")
                && frame_attr_starts_with(frame, "from", ADMIN_BARE)
        });
        let has_current_presence = approval_frames.iter().any(|frame| {
            frame.contains("<presence")
                && !frame_has_attr(frame, "type", "subscribed")
                && frame_attr_starts_with(frame, "from", &format!("{ADMIN_BARE}/"))
                && frame.contains("cluster-ready")
        });
        if has_roster_push && has_subscribed && has_current_presence {
            break;
        }
    }
    let roster_after_approval = fixed_pair_roster_snapshot(&db).await;
    assert!(
        approval_frames.iter().any(|frame| {
            frame.contains("jabber:iq:roster")
                && frame.contains(ADMIN_BARE)
                && frame_has_attr(frame, "subscription", "to")
        }),
        "peer approval roster push must name admin contact with subscription='to': frames={approval_frames:?}, roster={roster_after_approval:?}"
    );
    assert!(
        approval_frames.iter().any(|frame| {
            frame.contains("<presence")
                && frame_has_attr(frame, "type", "subscribed")
                && frame_attr_starts_with(frame, "from", ADMIN_BARE)
        }),
        "approval must stay an RFC 6121 subscribed presence: {approval_frames:?}"
    );
    let current_presence = approval_frames
        .iter()
        .find(|frame| {
            frame.contains("<presence")
                && !frame_has_attr(frame, "type", "subscribed")
                && frame_attr_starts_with(frame, "from", &format!("{ADMIN_BARE}/"))
                && frame.contains("cluster-ready")
        })
        .unwrap_or_else(|| {
            panic!("peer receives admin current presence after approval: {approval_frames:?}")
        });
    assert!(
        current_presence.contains("cluster-ready"),
        "approval catch-up must relay current presence from admin: {current_presence}"
    );

    peer.send(&presence_xml(
        xmpp_parsers::presence::Type::Probe,
        Some(ADMIN_BARE),
        None,
    ))
    .await
    .expect("peer sends cross-node probe");
    let probe_reply = peer
        .recv_matching(|frame| {
            frame.contains("<presence")
                && frame_attr_starts_with(frame, "from", &format!("{ADMIN_BARE}/"))
                && frame.contains("cluster-ready")
        })
        .await
        .expect("peer receives probe reply from foreign user owner");
    assert!(
        !frame_has_attr(&probe_reply, "type", "unsubscribed"),
        "authorized cross-node probe must return current presence, not unsubscribed: {probe_reply}"
    );

    let _ = admin.close().await;
    let _ = peer.close().await;
    drop(server_a);
    drop(server_b);
}

/// XEP-0163 section 3 on a cluster: a publication is filtered by the
/// caps of each contact resource on the replica that processed the publish,
/// which does not hold a contact's socket when the contact is connected to
/// another replica. The caps are resolved by the replica that holds the
/// socket (disco#info reply, XEP-0115 section 5.4), so they must be shared:
/// the `<c/>` in the contact's replicated presence names the key, and the
/// shared `entity_caps` table holds the verified answer.
///
/// Admin publishes on node A; its contact `cluster-peer` is on node B with
/// one resource advertising `+notify` and one that does not. Before caps were
/// shared, node A found no caps for either resource and notified neither.
#[tokio::test]
#[ignore = "fails on main since the multi-tenancy merges; Postgres clustering is not run in production (#2973)"]
async fn pep_notification_reaches_a_contact_connected_to_another_node() {
    let Some(postgres_url) = waddle_ws_test_support::require_test_postgres_url() else {
        eprintln!(
            "skipping pep_notification_reaches_a_contact_connected_to_another_node: \
             WADDLE_TEST_POSTGRES_URL not set"
        );
        return;
    };
    let _serial = cluster_e2e_serial_lock().lock().await;

    let db = open_control_db(&postgres_url).await;
    let pool = generate_pool();
    reset_and_enroll(&db, &pool).await;
    reset_node_lease_tables(&db).await;
    reset_fixed_pair_roster(&db).await;

    const DOMAIN: &str = "localhost";
    const ADMIN_BARE: &str = "admin@localhost";
    const PEER_BARE: &str = "cluster-peer@localhost";
    const TUNE_NODE: &str = "http://jabber.org/protocol/tune";
    const TUNE_NOTIFY: &str = "http://jabber.org/protocol/tune+notify";
    const NS_PUBSUB: &str = "http://jabber.org/protocol/pubsub";

    let port_a = free_tcp_port();
    let port_b = free_tcp_port();
    let (server_a, _node_a, _peer_a) =
        spawn_cluster_server(&postgres_url, &pool.pool_env, port_a, &[port_b]).await;
    let (server_b, _node_b, _peer_b) =
        spawn_cluster_server(&postgres_url, &pool.pool_env, port_b, &[port_a]).await;
    wait_for_readiness(&server_a, true, Duration::from_secs(15)).await;
    wait_for_readiness(&server_b, true, Duration::from_secs(15)).await;

    // Node B started last: its generated password is admin's live credential.
    let admin_password = server_b.fixed_account_password().to_string();
    let mut admin = WsXmppClient::connect_and_auth(
        &server_a.ws_url(),
        DOMAIN,
        "admin",
        &admin_password,
        &format!("pep-xnode-pub-{}", uuid::Uuid::new_v4()),
    )
    .await
    .expect("admin connects to node A");
    let mut interested = WsXmppClient::connect_and_auth(
        &server_b.ws_url(),
        DOMAIN,
        CLUSTER_PEER_USERNAME,
        CLUSTER_PEER_PASSWORD,
        &format!("pep-xnode-notify-{}", uuid::Uuid::new_v4()),
    )
    .await
    .expect("cluster peer connects to node B");
    let mut uninterested = WsXmppClient::connect_and_auth(
        &server_b.ws_url(),
        DOMAIN,
        CLUSTER_PEER_USERNAME,
        CLUSTER_PEER_PASSWORD,
        &format!("pep-xnode-quiet-{}", uuid::Uuid::new_v4()),
    )
    .await
    .expect("second cluster peer resource connects to node B");

    let _ = send_roster_get(&mut admin, "pep-xnode-admin-roster").await;
    let _ = send_roster_get(&mut interested, "pep-xnode-peer-roster").await;
    admin
        .send(&presence_xml(
            xmpp_parsers::presence::Type::None,
            None,
            None,
        ))
        .await
        .expect("admin sends available presence");
    interested
        .send(&presence_xml(
            xmpp_parsers::presence::Type::None,
            None,
            None,
        ))
        .await
        .expect("peer sends available presence");

    // The peer becomes a presence-from contact of admin: the roster
    // standing XEP-0163 section 3 delivers to.
    interested
        .send(&presence_xml(
            xmpp_parsers::presence::Type::Subscribe,
            Some(ADMIN_BARE),
            None,
        ))
        .await
        .expect("peer subscribes to admin");
    admin
        .recv_matching(|frame| {
            frame.contains("<presence")
                && frame_has_attr(frame, "type", "subscribe")
                && frame_attr_starts_with(frame, "from", PEER_BARE)
        })
        .await
        .expect("admin receives the subscription request");
    admin
        .send(&presence_xml(
            xmpp_parsers::presence::Type::Subscribed,
            Some(PEER_BARE),
            None,
        ))
        .await
        .expect("admin approves");
    interested
        .recv_matching(|frame| {
            frame.contains("<presence")
                && frame_has_attr(frame, "type", "subscribed")
                && frame_attr_starts_with(frame, "from", ADMIN_BARE)
        })
        .await
        .expect("peer receives the approval");

    // Each peer resource advertises caps that node B resolves. The names are
    // unique per run: the verified answer for a `ver` persists in the shared
    // database, and a known `ver` is not queried again.
    let run = uuid::Uuid::new_v4();
    pep_caps_support::go_available_with_caps(
        &mut interested,
        &format!("pep-xnode-notify-{run}"),
        &["http://jabber.org/protocol/disco#info", TUNE_NOTIFY],
    )
    .await;
    pep_caps_support::go_available_with_caps(
        &mut uninterested,
        &format!("pep-xnode-quiet-{run}"),
        &["http://jabber.org/protocol/disco#info"],
    )
    .await;
    // Frames of one connection are handled in order: the ping result proves
    // node B handled the disco#info answer and recorded the caps.
    for (client, id) in [
        (&mut interested, "pep-xnode-ping-notify"),
        (&mut uninterested, "pep-xnode-ping-quiet"),
    ] {
        client
            .send(&format!(
                "<iq xmlns=\"jabber:client\" type=\"get\" id=\"{id}\">\
                 <ping xmlns=\"urn:xmpp:ping\"/></iq>"
            ))
            .await
            .expect("ping");
        client
            .recv_matching(|frame| frame.contains(&format!("id='{id}'")) && frame.contains("<iq"))
            .await
            .expect("ping result");
    }

    admin
        .send(&format!(
            "<iq xmlns=\"jabber:client\" type=\"set\" id=\"pep-xnode-publish\">\
             <pubsub xmlns=\"{NS_PUBSUB}\"><publish node=\"{TUNE_NODE}\">\
             <item id=\"current\"><tune xmlns=\"{TUNE_NODE}\"><artist>Waddle</artist></tune></item>\
             </publish></pubsub></iq>"
        ))
        .await
        .expect("admin publishes");
    let publish_result = admin
        .recv_matching(|frame| frame.contains("id='pep-xnode-publish'") && frame.contains("<iq"))
        .await
        .expect("publish result");
    assert!(
        publish_result.contains("type='result'"),
        "publish succeeds: {publish_result}"
    );

    let notification =
        pep_caps_support::wait_for_event(&mut interested, TUNE_NODE, Duration::from_secs(10))
            .await
            .expect(
                "a contact resource on another node that advertised +notify receives the \
                 publication",
            );
    assert!(
        frame_attr_starts_with(&notification, "from", ADMIN_BARE),
        "the notification comes from the owner's bare JID: {notification}"
    );
    assert!(
        frame_attr_starts_with(
            &notification,
            "to",
            &format!("{PEER_BARE}/pep-xnode-notify-")
        ),
        "the notification is addressed to the interested resource: {notification}"
    );
    // The fan-out pass that reached the first resource also decided on the
    // second: without +notify it is not notified.
    assert!(
        pep_caps_support::wait_for_event(&mut uninterested, TUNE_NODE, Duration::from_secs(2))
            .await
            .is_none(),
        "a resource without +notify is not notified"
    );

    let _ = admin.close().await;
    let _ = interested.close().await;
    let _ = uninterested.close().await;
    drop(server_a);
    drop(server_b);
}

const NS_PUBSUB_EVENT: &str = "http://jabber.org/protocol/pubsub#event";

/// An attribute name for the element builder, which takes owned `NcName`s.
fn attr_name(name: &str) -> minidom::rxml::NcName {
    <minidom::rxml::NcName as std::convert::TryFrom<&str>>::try_from(name)
        .expect("valid attribute name")
}

fn parse_frame(frame: &str) -> Option<minidom::Element> {
    frame.parse::<minidom::Element>().ok()
}

/// Whether `frame` is the `result` IQ answering request `id`, read from the
/// parsed stanza so either attribute quote style matches.
fn frame_is_iq_result(frame: &str, id: &str) -> bool {
    parse_frame(frame).is_some_and(|element| {
        element.name() == "iq"
            && element.attr("id") == Some(id)
            && element.attr("type") == Some("result")
    })
}

fn iq_set_xml(id: &str, payload: minidom::Element) -> String {
    stanza_xml(Stanza::Iq(Box::new(xmpp_parsers::iq::Iq::Set {
        from: None,
        to: None,
        id: id.to_string(),
        payload,
    })))
}

fn pep_publish_payload(node: &str, item_id: &str) -> minidom::Element {
    const NS_PUBSUB: &str = "http://jabber.org/protocol/pubsub";
    minidom::Element::builder("pubsub", NS_PUBSUB)
        .append(
            minidom::Element::builder("publish", NS_PUBSUB)
                .attr(attr_name("node"), node)
                .append(
                    minidom::Element::builder("item", NS_PUBSUB)
                        .attr(attr_name("id"), item_id)
                        .append(
                            minidom::Element::builder("tune", node)
                                .append(minidom::Element::builder("artist", node).append("Waddle")),
                        ),
                ),
        )
        .build()
}

/// Send `payload` as an IQ set and require its `result`.
async fn send_iq_set_expecting_result(
    client: &mut WsXmppClient,
    id: &str,
    payload: minidom::Element,
) {
    client
        .send(&iq_set_xml(id, payload))
        .await
        .unwrap_or_else(|error| panic!("send {id}: {error}"));
    client
        .recv_matching(|frame| {
            parse_frame(frame).is_some_and(|element| {
                element.name() == "iq"
                    && element.attr("id") == Some(id)
                    && matches!(element.attr("type"), Some("result" | "error"))
            })
        })
        .await
        .map(|frame| {
            assert!(
                frame_is_iq_result(&frame, id),
                "{id} is answered with a result: {frame}"
            );
        })
        .unwrap_or_else(|error| panic!("{id} is answered: {error}"));
}

/// The first `<message>` the client receives within `budget` that carries a
/// XEP-0060 event for `node` listing item `item_id`.
async fn wait_for_pep_event_item(
    client: &mut WsXmppClient,
    node: &str,
    item_id: &str,
    budget: Duration,
) -> Option<minidom::Element> {
    let deadline = Instant::now() + budget;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let frame = client.recv_timeout(remaining).await.ok()?;
        let Some(message) = parse_frame(&frame).filter(|element| element.name() == "message")
        else {
            continue;
        };
        let carries_item = message
            .get_child("event", NS_PUBSUB_EVENT)
            .and_then(|event| event.get_child("items", NS_PUBSUB_EVENT))
            .is_some_and(|items| {
                items.attr("node") == Some(node)
                    && items.children().any(|item| {
                        item.is("item", NS_PUBSUB_EVENT) && item.attr("id") == Some(item_id)
                    })
            });
        if carries_item {
            return Some(message);
        }
    }
}

/// XEP-0060 section 7.1 on a cluster: a publication is delivered to every
/// resource of an explicit subscriber, wherever it is connected. A bare-JID
/// subscription expands to the account's resources on every node (section
/// 6.1.6), but the node that processed the publish holds only its own
/// sockets, so a resource connected to another node was neither written to
/// nor reached through the cluster.
///
/// Admin subscribes to its own tune node from a resource on node B, without
/// advertising caps so the caps-driven pass of XEP-0163 section 3 cannot
/// notify it, and publishes from a resource on node A. Only the explicit
/// subscription can carry the event to node B.
#[tokio::test]
async fn explicit_pubsub_subscriber_on_another_node_receives_the_publication() {
    let Some(postgres_url) = waddle_ws_test_support::require_test_postgres_url() else {
        eprintln!(
            "skipping explicit_pubsub_subscriber_on_another_node_receives_the_publication: \
             WADDLE_TEST_POSTGRES_URL not set"
        );
        return;
    };
    let _serial = cluster_e2e_serial_lock().lock().await;

    let db = open_control_db(&postgres_url).await;
    let pool = generate_pool();
    reset_and_enroll(&db, &pool).await;
    reset_node_lease_tables(&db).await;
    reset_fixed_pair_roster(&db).await;

    const DOMAIN: &str = "localhost";
    const ADMIN_BARE: &str = "admin@localhost";
    const TUNE_NODE: &str = "http://jabber.org/protocol/tune";
    const NS_PUBSUB: &str = "http://jabber.org/protocol/pubsub";

    let port_a = free_tcp_port();
    let port_b = free_tcp_port();
    let (server_a, _node_a, _peer_a) =
        spawn_cluster_server(&postgres_url, &pool.pool_env, port_a, &[port_b]).await;
    let (server_b, _node_b, _peer_b) =
        spawn_cluster_server(&postgres_url, &pool.pool_env, port_b, &[port_a]).await;
    wait_for_readiness(&server_a, true, Duration::from_secs(15)).await;
    wait_for_readiness(&server_b, true, Duration::from_secs(15)).await;

    // Node B started last: its generated password is admin's live credential.
    let admin_password = server_b.fixed_account_password().to_string();
    let run = uuid::Uuid::new_v4();
    let mut publisher = WsXmppClient::connect_and_auth(
        &server_a.ws_url(),
        DOMAIN,
        "admin",
        &admin_password,
        &format!("sub-xnode-pub-{run}"),
    )
    .await
    .expect("admin connects to node A");
    let mut subscriber = WsXmppClient::connect_and_auth(
        &server_b.ws_url(),
        DOMAIN,
        "admin",
        &admin_password,
        &format!("sub-xnode-sub-{run}"),
    )
    .await
    .expect("admin's second resource connects to node B");

    // The first publication creates the node; the subscription follows it.
    send_iq_set_expecting_result(
        &mut publisher,
        "sub-xnode-publish-1",
        pep_publish_payload(TUNE_NODE, "first"),
    )
    .await;
    send_iq_set_expecting_result(
        &mut subscriber,
        "sub-xnode-subscribe",
        minidom::Element::builder("pubsub", NS_PUBSUB)
            .append(
                minidom::Element::builder("subscribe", NS_PUBSUB)
                    .attr(attr_name("node"), TUNE_NODE)
                    .attr(attr_name("jid"), ADMIN_BARE),
            )
            .build(),
    )
    .await;

    send_iq_set_expecting_result(
        &mut publisher,
        "sub-xnode-publish-2",
        pep_publish_payload(TUNE_NODE, "second"),
    )
    .await;

    let event = wait_for_pep_event_item(
        &mut subscriber,
        TUNE_NODE,
        "second",
        Duration::from_secs(10),
    )
    .await
    .expect("an explicit subscriber's resource on another node receives the publication");
    assert_eq!(
        event.attr("from"),
        Some(ADMIN_BARE),
        "the event comes from the node's owner: {event:?}"
    );
    assert!(
        event
            .attr("to")
            .is_some_and(|to| to.starts_with(&format!("{ADMIN_BARE}/sub-xnode-sub-"))),
        "the event is addressed to the subscriber's resource on node B: {event:?}"
    );

    let _ = publisher.close().await;
    let _ = subscriber.close().await;
    drop(server_a);
    drop(server_b);
}

/// XEP-0163 "Sending the Last Published Item" on a cluster: a resource that
/// becomes available on a node other than the one that took the publication
/// is sent the node's last item. The item lives in the shared store and the
/// resource's own connection receives it, so no cross-node hand-over is
/// involved, and this pins that the replay reads the shared store rather
/// than anything the publishing node held.
///
/// Admin publishes on node A and configures the node to send the last item
/// on presence, then a second admin resource on node B goes available with
/// caps advertising `+notify`.
#[tokio::test]
async fn last_item_replay_reaches_a_resource_that_becomes_available_on_another_node() {
    let Some(postgres_url) = waddle_ws_test_support::require_test_postgres_url() else {
        eprintln!(
            "skipping last_item_replay_reaches_a_resource_that_becomes_available_on_another_node: \
             WADDLE_TEST_POSTGRES_URL not set"
        );
        return;
    };
    let _serial = cluster_e2e_serial_lock().lock().await;

    let db = open_control_db(&postgres_url).await;
    let pool = generate_pool();
    reset_and_enroll(&db, &pool).await;
    reset_node_lease_tables(&db).await;
    reset_fixed_pair_roster(&db).await;

    const DOMAIN: &str = "localhost";
    const TUNE_NODE: &str = "http://jabber.org/protocol/tune";
    const TUNE_NOTIFY: &str = "http://jabber.org/protocol/tune+notify";
    const NS_PUBSUB_OWNER: &str = "http://jabber.org/protocol/pubsub#owner";
    const NS_DATA: &str = "jabber:x:data";

    let port_a = free_tcp_port();
    let port_b = free_tcp_port();
    let (server_a, _node_a, _peer_a) =
        spawn_cluster_server(&postgres_url, &pool.pool_env, port_a, &[port_b]).await;
    let (server_b, _node_b, _peer_b) =
        spawn_cluster_server(&postgres_url, &pool.pool_env, port_b, &[port_a]).await;
    wait_for_readiness(&server_a, true, Duration::from_secs(15)).await;
    wait_for_readiness(&server_b, true, Duration::from_secs(15)).await;

    let admin_password = server_b.fixed_account_password().to_string();
    let run = uuid::Uuid::new_v4();
    let mut publisher = WsXmppClient::connect_and_auth(
        &server_a.ws_url(),
        DOMAIN,
        "admin",
        &admin_password,
        &format!("last-xnode-pub-{run}"),
    )
    .await
    .expect("admin connects to node A");

    send_iq_set_expecting_result(
        &mut publisher,
        "last-xnode-publish",
        pep_publish_payload(TUNE_NODE, "last"),
    )
    .await;
    let field = |var: &str, value: &str| {
        minidom::Element::builder("field", NS_DATA)
            .attr(attr_name("var"), var)
            .append(minidom::Element::builder("value", NS_DATA).append(value))
    };
    send_iq_set_expecting_result(
        &mut publisher,
        "last-xnode-configure",
        minidom::Element::builder("pubsub", NS_PUBSUB_OWNER)
            .append(
                minidom::Element::builder("configure", NS_PUBSUB_OWNER)
                    .attr(attr_name("node"), TUNE_NODE)
                    .append(
                        minidom::Element::builder("x", NS_DATA)
                            .attr(attr_name("type"), "submit")
                            .append(
                                field("FORM_TYPE", "http://jabber.org/protocol/pubsub#node_config")
                                    .attr(attr_name("type"), "hidden"),
                            )
                            .append(field(
                                "pubsub#send_last_published_item",
                                "on_sub_and_presence",
                            )),
                    ),
            )
            .build(),
    )
    .await;

    let name = format!("last-xnode-late-{run}");
    let mut late =
        WsXmppClient::connect_and_auth(&server_b.ws_url(), DOMAIN, "admin", &admin_password, &name)
            .await
            .expect("admin's second resource connects to node B");
    let _ = send_roster_get(&mut late, "last-xnode-roster").await;
    pep_caps_support::go_available_with_caps(
        &mut late,
        &name,
        &["http://jabber.org/protocol/disco#info", TUNE_NOTIFY],
    )
    .await;

    let replay = wait_for_pep_event_item(&mut late, TUNE_NODE, "last", Duration::from_secs(10))
        .await
        .expect("a resource that became available on another node is sent the last item");
    assert!(
        replay.children().any(|child| child.name() == "delay"),
        "the replayed item carries its publication time (XEP-0203): {replay:?}"
    );

    let _ = publisher.close().await;
    let _ = late.close().await;
    drop(server_a);
    drop(server_b);
}

/// ADR-0017 Phase 3 Slice 11 (this slice's own harness-fencing scaffold,
/// deferred from Phase 2, activated here per the phase plan's own Slice 11
/// text). Originally named `partial_partition_degrades_without_fencing`
/// (the plan's own scaffold name) — renamed here, per the Slice 11
/// corrigenda, to describe what this test actually proves: a fully,
/// symmetrically isolated node self-fences and then, unattended, self-heals
/// once connectivity returns. Exit criterion 3 (phase-level) as originally
/// scoped reads "a single dead link among three nodes degrades to the
/// durable queue without fencing either endpoint" — deviations 107/108
/// below explain precisely which half of that criterion this test can and
/// cannot prove; see also the phase-level exit-criteria section's own
/// caveat for criterion 3.
///
/// **Deviation 107 (harness limitation, documented not fabricated) — no
/// pairwise link-severing primitive exists.** This harness's only
/// connectivity-affecting primitive reachable from a NEW test is
/// `clustering_peer_allowlist` revocation (`clustering/allowlist.rs`): a
/// single global `HashSet<PeerId>`, enforced identically and symmetrically
/// by every node's own refresh — revoking a peer_id cuts it off from the
/// WHOLE mesh, never from one specific counterpart. There is no per-pair
/// column, gate, or config knob. The relay actor's own fault-injection
/// messages (`RelayCrash`/`RelaySleep`, `clustering/relay.rs`) are the only
/// other candidate, but triggering either from THIS test would require a
/// `RelayHandle`, which requires this test process itself to join the
/// swarm via `swarm::spawn` — and this file's own module doc states
/// plainly that "kameo's `init_global` is a process singleton," so only ONE
/// test in this whole binary may ever do that; `cluster_exit_criteria_end_to_end`
/// already claims that slot. Building a genuine single-edge partition
/// primitive is squarely a production-code change (e.g. a per-peer
/// connection-gating config knob) — out of scope for a harness-only slice
/// per this slice's own HARD RULES, flagged here rather than added
/// speculatively. Closest faithful substitute implemented below: full,
/// symmetric isolation of ONE of three nodes (the same primitive
/// `lone_survivor_and_isolation_fencing`'s Part 2 uses), extended with an
/// assertion Part 2 does NOT make — genuine, unattended SELF-RECOVERY
/// (re-registration under a fresh identity, `self_fence.rs`'s
/// `readiness.serve()` re-arm path) once connectivity returns, with
/// no process restart. This is the most faithful available proof that a
/// connectivity degradation "degrades... without [permanently] fencing"
/// rather than requiring manual/operator intervention to recover.
///
/// **Deviation 108 (precise restatement, per the Slice 11 corrigenda) —
/// the durable-`pending_delivery`-fallback half of this criterion would be
/// NON-DIAGNOSTIC if asserted inside a partition test, not unobservable.**
/// `OfflineDeliveryHandler`/`queue_offline_delivery`
/// (`server/routes/interpret/offline_delivery.rs`) fires on the purely-LOCAL
/// headless-recipient pass (`route_to_connection.rs`'s
/// `select_bare_jid_live_targets`, which consults only the in-process
/// `UserRegistryActor` — no clustering/claims lookup anywhere in that
/// path), and `clustering/relay.rs`'s own module doc states plainly:
/// discovery/handshake only, "not wired into the stanza delivery path
/// (Phase 4)." That write path is real and harness-observable — a bare-JID
/// message to a recipient whose only live session is on ANOTHER node gets
/// written to `pending_delivery` on the sending node regardless of whether
/// the two nodes' link is healthy or severed, because cross-node liveness
/// is never consulted at all (Phase 4 scope). Asserting that write inside
/// THIS test would therefore re-prove deviation 14's already-recorded
/// Non-goal ("No cross-node janitor-flush test... requires the GA
/// cross-node stanza routing this phase explicitly excludes... deferred to
/// Phase 4") under a partition label it does not need — the write happens
/// identically in a fully healthy two-node cluster, so it demonstrates
/// nothing about partition-triggered fallback behavior specifically. Not
/// re-litigated here; this test proves only what a partition scenario can
/// actually distinguish (targeted isolation-fencing plus genuine
/// self-healing recovery), consistent with that already-settled scope
/// boundary.
///
/// Wall clock: dominated by the isolation-fencing window plus the
/// re-registration/re-dial recovery window (a few seconds each, per this
/// harness's fast-timer subprocess config) — single-digit-to-low-tens of
/// seconds total, reported at the end of this test run.
/// XEP-0045 §10.9: the owner who destroys a room receives the destroy
/// presence and then the IQ result. The destroy commits before the handler
/// claims the completion it delivers inline, and every node runs a janitor
/// that drains committed completions once a second. This holds the handler
/// between the commit and its claim for longer than two janitor ticks on
/// both nodes: the completion must still be the handler's to deliver.
#[tokio::test]
async fn room_destroy_reply_survives_janitor_ticks_between_commit_and_inline_claim() {
    let Some(postgres_url) = waddle_ws_test_support::require_test_postgres_url() else {
        eprintln!(
            "skipping room_destroy_reply_survives_janitor_ticks_between_commit_and_inline_claim: \
             WADDLE_TEST_POSTGRES_URL not set"
        );
        return;
    };
    let _serial = cluster_e2e_serial_lock().lock().await;

    let db = open_control_db(&postgres_url).await;
    let pool = generate_pool();
    reset_and_enroll(&db, &pool).await;
    reset_node_lease_tables(&db).await;

    const DOMAIN: &str = "localhost";
    const NS_MUC: &str = "http://jabber.org/protocol/muc";
    const NS_MUC_OWNER: &str = "http://jabber.org/protocol/muc#owner";

    let seam = tempfile::tempdir().expect("seam directory");
    let seam_directory = seam.path().display().to_string();
    let hold = seam.path().join("hold-inline-claim");
    let events = seam.path().join("events");

    let port_a = free_tcp_port();
    let port_b = free_tcp_port();
    let (server_a, _node_a, _peer_a) = spawn_cluster_server_with_envs(
        &postgres_url,
        &pool.pool_env,
        port_a,
        &[port_b],
        &[(
            "WADDLE_TEST_SEAM_DESTROY_COMPLETION_DIRECTORY",
            seam_directory.as_str(),
        )],
    )
    .await;
    let (server_b, _node_b, _peer_b) =
        spawn_cluster_server(&postgres_url, &pool.pool_env, port_b, &[port_a]).await;
    wait_for_readiness(&server_a, true, Duration::from_secs(15)).await;
    wait_for_readiness(&server_b, true, Duration::from_secs(15)).await;

    let owner_password = server_b.fixed_account_password().to_string();
    let mut owner = WsXmppClient::connect_and_auth(
        &server_a.ws_url(),
        DOMAIN,
        "admin",
        &owner_password,
        &format!("destroy-owner-{}", uuid::Uuid::new_v4()),
    )
    .await
    .expect("the owner connects to node A");
    let room = format!("destroy-held-{}@muc.{DOMAIN}", uuid::Uuid::new_v4());
    owner
        .send(&format!(
            r#"<presence to="{room}/owner"><x xmlns="{NS_MUC}"/></presence>"#
        ))
        .await
        .expect("the owner creates the room");
    owner
        .recv_until(|frame| frame.contains("<subject"))
        .await
        .expect("the room is created");

    std::fs::write(&hold, b"").expect("arm the inline claim hold");
    owner
        .send(&format!(
            r#"<iq type="set" id="destroy-held" to="{room}"><query xmlns="{NS_MUC_OWNER}"><destroy/></query></iq>"#
        ))
        .await
        .expect("the owner destroys the room");
    let engaged = Instant::now() + Duration::from_secs(20);
    while !std::fs::read_to_string(&events).is_ok_and(|log| log.starts_with("held ")) {
        assert!(
            Instant::now() < engaged,
            "the inline claim hold never engaged"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // Both nodes' janitors tick at least twice while the handler is held.
    tokio::time::sleep(Duration::from_millis(2500)).await;
    std::fs::remove_file(&hold).expect("release the inline claim hold");

    let frames = owner
        .recv_until(|frame| frame.contains("<iq") && frame.contains("destroy-held"))
        .await
        .expect("the destroy request is answered");
    let reply = frames.last().expect("the IQ reply");
    assert!(
        reply.contains("type='result'") || reply.contains("type=\"result\""),
        "the owner must receive a result for the destroyed room: {frames:?}"
    );
    let presence = frames
        .iter()
        .position(|frame| {
            frame.contains("<presence") && frame.contains(&room) && frame.contains("<destroy")
        })
        .unwrap_or_else(|| panic!("the owner must receive the destroy presence: {frames:?}"));
    assert!(
        presence < frames.len() - 1,
        "the destroy presence must precede the IQ result: {frames:?}"
    );
    assert_eq!(
        frames
            .iter()
            .filter(|frame| frame.contains("<presence") && frame.contains("<destroy"))
            .count(),
        1,
        "the destroy presence must be delivered once: {frames:?}"
    );

    let log = std::fs::read_to_string(&events).expect("seam events");
    assert_eq!(
        log.lines()
            .map(|line| line.split(' ').next().unwrap_or_default())
            .collect::<Vec<_>>(),
        ["held", "released"],
        "the hold must engage exactly once: {log}"
    );
    let conn = db.guard().await.expect("control connection");
    let mut rows = conn
        .query(
            "SELECT (SELECT count(*) FROM clustering_muc_rooms WHERE room_jid = ?), \
                    (SELECT count(*) FROM clustering_muc_room_lifecycles \
                      WHERE room_jid = ? AND state = 'tombstoned'), \
                    (SELECT count(*) FROM clustering_muc_destroy_outbox)",
            waddle_server::db_params![room.clone(), room.clone()],
        )
        .await
        .expect("read the destroyed room");
    let row = rows.next().await.expect("row").expect("one row");
    assert_eq!(
        (
            row.get::<i64>(0).expect("rooms"),
            row.get::<i64>(1).expect("tombstones"),
            row.get::<i64>(2).expect("outbox rows"),
        ),
        (0, 1, 0),
        "the room is destroyed once and its completion settled"
    );
    drop(rows);
    drop(conn);

    drop(owner);
    drop(server_a);
    drop(server_b);
}

/// A run of owner destroys on a two-node cluster, with both nodes'
/// completion janitors ticking throughout, is answered with a result every
/// time. This is a statistical companion to the held-claim test above: it
/// exercises the unheld timing the servers actually run with.
#[tokio::test]
async fn consecutive_room_destroys_are_each_answered_with_a_result() {
    let Some(postgres_url) = waddle_ws_test_support::require_test_postgres_url() else {
        eprintln!(
            "skipping consecutive_room_destroys_are_each_answered_with_a_result: \
             WADDLE_TEST_POSTGRES_URL not set"
        );
        return;
    };
    let _serial = cluster_e2e_serial_lock().lock().await;

    let db = open_control_db(&postgres_url).await;
    let pool = generate_pool();
    reset_and_enroll(&db, &pool).await;
    reset_node_lease_tables(&db).await;

    const DOMAIN: &str = "localhost";
    const NS_MUC: &str = "http://jabber.org/protocol/muc";
    const NS_MUC_OWNER: &str = "http://jabber.org/protocol/muc#owner";
    const ROOMS: usize = 30;

    let port_a = free_tcp_port();
    let port_b = free_tcp_port();
    let (server_a, _node_a, _peer_a) =
        spawn_cluster_server(&postgres_url, &pool.pool_env, port_a, &[port_b]).await;
    let (server_b, _node_b, _peer_b) =
        spawn_cluster_server(&postgres_url, &pool.pool_env, port_b, &[port_a]).await;
    wait_for_readiness(&server_a, true, Duration::from_secs(15)).await;
    wait_for_readiness(&server_b, true, Duration::from_secs(15)).await;

    let owner_password = server_b.fixed_account_password().to_string();
    let mut owner = WsXmppClient::connect_and_auth(
        &server_a.ws_url(),
        DOMAIN,
        "admin",
        &owner_password,
        &format!("destroy-owner-{}", uuid::Uuid::new_v4()),
    )
    .await
    .expect("the owner connects to node A");

    let mut replies = Vec::new();
    for index in 0..ROOMS {
        let room = format!("destroy-reply-{}@muc.{DOMAIN}", uuid::Uuid::new_v4());
        owner
            .send(&format!(
                r#"<presence to="{room}/owner"><x xmlns="{NS_MUC}"/></presence>"#
            ))
            .await
            .expect("the owner creates the room");
        owner
            .recv_until(|frame| frame.contains("<subject"))
            .await
            .expect("the room is created");
        let id = format!("destroy-{index}");
        owner
            .send(&format!(
                r#"<iq type="set" id="{id}" to="{room}"><query xmlns="{NS_MUC_OWNER}"><destroy/></query></iq>"#
            ))
            .await
            .expect("the owner destroys the room");
        let reply = owner
            .recv_matching(|frame| frame.contains("<iq") && frame.contains(&id))
            .await
            .expect("the destroy request is answered");
        replies.push(reply);
    }
    let errors: Vec<&String> = replies
        .iter()
        .filter(|reply| !(reply.contains("type='result'") || reply.contains("type=\"result\"")))
        .collect();
    assert!(
        errors.is_empty(),
        "{} of {ROOMS} destroy requests were not answered with a result: {errors:#?}",
        errors.len()
    );

    drop(owner);
    drop(server_a);
    drop(server_b);
}

#[tokio::test(flavor = "multi_thread")]
async fn whole_node_isolation_fences_then_self_heals_without_operator_intervention() {
    let Some(postgres_url) = waddle_ws_test_support::require_test_postgres_url() else {
        eprintln!(
            "skipping whole_node_isolation_fences_then_self_heals_without_operator_intervention: \
             WADDLE_TEST_POSTGRES_URL not set"
        );
        return;
    };
    let _serial = cluster_e2e_serial_lock().lock().await;

    let pool = generate_pool();
    let db = open_control_db(&postgres_url).await;
    reset_and_enroll(&db, &pool).await;
    reset_node_lease_tables(&db).await;

    let port_a = free_tcp_port();
    let port_b = free_tcp_port();
    let port_c = free_tcp_port();
    let (server_a, _node_a, peer_a) =
        spawn_cluster_server(&postgres_url, &pool.pool_env, port_a, &[port_b, port_c]).await;
    let (server_b, _node_b, _peer_b) =
        spawn_cluster_server(&postgres_url, &pool.pool_env, port_b, &[port_a, port_c]).await;
    wait_for_cross_node_registration(&db, &server_a, &server_b, &peer_a).await;
    let (server_c, _startup_node_c, peer_c) =
        spawn_cluster_server(&postgres_url, &pool.pool_env, port_c, &[port_a, port_b]).await;

    wait_for_cross_node_registration(&db, &server_a, &server_c, &peer_a).await;
    wait_for_cross_node_registration(&db, &server_a, &server_b, &peer_a).await;
    wait_for_readiness(&server_a, true, Duration::from_secs(15)).await;
    wait_for_readiness(&server_b, true, Duration::from_secs(15)).await;
    wait_for_readiness(&server_c, true, Duration::from_secs(15)).await;

    let node_c = current_live_node_for_peer(&db, &peer_c).await;
    assert_eq!(
        node_expired_flag(&db, &node_c).await,
        Some(false),
        "C must be live before the isolation fault"
    );

    // --- Induce (closest available primitive, see deviation 107): revoke
    // C's peer_id cluster-wide.
    let conn = db.guard().await.expect("guard");
    conn.execute(
        "DELETE FROM clustering_peer_allowlist WHERE peer_id = ?",
        waddle_server::db_params![peer_c.clone()],
    )
    .await
    .expect("revoke C");

    // C must self-fence: readiness flips not-ready within a modest
    // deadline (a few allowlist-refresh + isolation-interval windows) —
    // same shape `lone_survivor_and_isolation_fencing`'s Part 2 proves.
    wait_for_readiness(&server_c, false, Duration::from_secs(15)).await;

    // A and B were never isolated from EACH OTHER (only from C) — across
    // the whole isolation window, both must stay ready throughout, proving
    // a targeted fence of the disconnected node, never a cluster-wide
    // wobble that also touches the two nodes that kept their own link
    // alive.
    let hold_deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < hold_deadline {
        assert_eq!(
            readiness_status(&server_a).await,
            Some(true),
            "uninvolved peer A must stay ready throughout C's isolation window"
        );
        assert_eq!(
            readiness_status(&server_b).await,
            Some(true),
            "uninvolved peer B must stay ready throughout C's isolation window"
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
    }

    // --- Degrades WITHOUT [permanently] fencing: re-enroll C and assert
    // genuine, unattended SELF-RECOVERY — no process restart, a fresh
    // internal identity re-registers and readiness re-arms once swarm
    // connectivity actually returns (`self_fence.rs`'s
    // `can_reacquire_claims`/`readiness.serve()` path).
    conn.execute(
        "INSERT INTO clustering_peer_allowlist (peer_id) VALUES (?)",
        waddle_server::db_params![peer_c.clone()],
    )
    .await
    .expect("re-enroll C");

    wait_for_readiness(&server_c, true, Duration::from_secs(30)).await;

    // Prove the recovery is REAL re-registration (a fresh `NodeIdentity`),
    // not a stale readiness flag: C's pre-fault `clustering_nodes` row must
    // now be committed-expired (`self_fence.rs`'s successful-recovery path
    // explicitly calls `expire_bounded` on the just-superseded identity),
    // and exactly three live (not expired, not draining) rows must exist
    // cluster-wide — A, B, and C's fresh post-recovery identity.
    assert_eq!(
        node_expired_flag(&db, &node_c).await,
        Some(true),
        "C's pre-fault clustering_nodes row must be committed-expired after self-healing \
         re-registration under a fresh identity"
    );
    let mut rows = conn
        .query(
            "SELECT COUNT(*) FROM clustering_nodes WHERE NOT expired AND NOT draining",
            (),
        )
        .await
        .expect("count live nodes");
    let live_count: i64 = rows
        .next()
        .await
        .expect("row")
        .expect("row present")
        .get(0)
        .expect("count column");
    assert_eq!(
        live_count, 3,
        "exactly three live node rows must exist post-recovery: A, B, and C's fresh \
         re-registered identity (C's original row is expired, not deleted)"
    );

    // A and B must still be ready too — full-mesh recovery, not just C's
    // own local view of itself.
    assert_eq!(readiness_status(&server_a).await, Some(true));
    assert_eq!(readiness_status(&server_b).await, Some(true));

    drop(server_a);
    drop(server_b);
    drop(server_c);
}

/// DEFERRED (manual go/no-go measurement): the visibility window of a
/// hard-killed publisher's kademlia provider+metadata records is dominated by
/// kameo's hardcoded 1h record TTL / 30min republish — measure against the
/// acceptance threshold out-of-band; graceful stops proactively unregister.
#[tokio::test]
#[ignore = "manual measurement: dominated by kademlia's hardcoded 1h record TTL"]
async fn dead_publisher_record_visibility_window() {}
