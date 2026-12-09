//! The statements of one ingress message, against the real tenant schema.
//!
//! The list follows the J0 baseline report (34 statements, 13 tables) and the
//! SQL text of the current server: `ingress_substrate/substrate.rs`,
//! `ingress_uow/{repositories,archive_dispatch}.rs`,
//! `ingress_substrate/authority.rs`, `waddle-xmpp/src/mam/storage/sql/`,
//! `waddle-server/src/inbox/implementation.rs` and the `waddle-sm`
//! persistence and pending-delivery code. Parameters are built before the
//! timed region; the three values the SQL itself produces (the stream's
//! handled ordinal and the two archive sequence numbers) are fed forward
//! inside the closure exactly as the real code does.

use std::str::FromStr;

use clap::ValueEnum;
use waddle_tenancy::{TenantDbError, TenantTx, TenantValue};

/// Which statements one message runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ShapeKind {
    /// All 34 statements (direct message to an offline recipient).
    Full,
    /// The 10-statement subset of the baseline's "lite" shape.
    Light,
}

impl ShapeKind {
    pub fn name(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Light => "light",
        }
    }

    fn includes(self, idx: u8) -> bool {
        match self {
            Self::Full => true,
            Self::Light => LIGHT_IDX.contains(&idx),
        }
    }

    /// Number of statements one message runs.
    pub fn statement_count(self) -> usize {
        match self {
            Self::Full => 34,
            Self::Light => LIGHT_IDX.len(),
        }
    }
}

/// Statement numbers (1-based, as in the baseline report) of the light shape.
const LIGHT_IDX: [u8; 10] = [3, 4, 7, 11, 14, 17, 18, 29, 30, 32];

/// A value the closure carries from one statement into later ones.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Feed {
    None,
    /// Row 0, column 1 of this query is the stream's handled ordinal.
    CaptureFrontier,
    /// Params 0 and 2 are the new and the expected handled ordinal.
    UseFrontier,
    /// Row 0, column 0 of this query is the archive sequence just allocated.
    CaptureSeq,
    /// Param `n` is the last allocated archive sequence.
    UseSeq(usize),
}

struct Stmt {
    idx: u8,
    sql: &'static str,
    params: Vec<TenantValue>,
    returns_rows: bool,
    feed: Feed,
}

/// One message, ready to run inside a `TenantDb::transaction` closure.
pub struct Message {
    stmts: Vec<Stmt>,
}

const LOCK_STREAM: &str = "SELECT sm_ingress_id, CAST(handled_ordinal AS TEXT) FROM ingress_sm_streams WHERE stream_id = ?";
const LOCK_ALIAS: &str = "SELECT m.message_key, m.digest_version, m.digest, a.sender_bare_jid, a.target_kind, a.target_jid, a.origin_id FROM ingress_origin_aliases a JOIN ingress_messages m USING (message_key) WHERE a.alias_key_hash = ?";
const INSERT_MESSAGE: &str = "INSERT INTO ingress_messages (message_key, digest_version, digest, envelope_version, envelope, source_binding_version, source_bare_jid, source_auth_context_id, source_auth_context_version, source_auth_epoch, source_sm_ingress_id, source_ingress_ordinal) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) ON CONFLICT (message_key) DO NOTHING";
const INSERT_ALIAS: &str = "INSERT INTO ingress_origin_aliases (alias_key_hash, sender_bare_jid, target_kind, target_jid, origin_id, message_key) VALUES (?, ?, ?, ?, ?, ?) ON CONFLICT (alias_key_hash) DO NOTHING";
const LOCK_MESSAGE: &str = "SELECT 1 FROM ingress_messages WHERE message_key = ?";
const LOAD_EFFECTS: &str = "SELECT kind, semantic_identity_hash, CAST(effect_ordinal AS TEXT), payload_version, payload FROM ingress_effect_intents WHERE message_key = ? ORDER BY effect_ordinal";
const INSERT_EFFECT: &str = "INSERT INTO ingress_effect_intents (message_key, effect_ordinal, kind, semantic_identity_hash, payload_version, payload) VALUES (?, ?, ?, ?, 1, ?)";
const INSERT_SM_REF: &str = "INSERT INTO ingress_sm_refs (sm_ingress_id, ingress_ordinal, wire_h, wire_generation, message_key) VALUES (?, ?, ?, ?, ?) ON CONFLICT (sm_ingress_id, ingress_ordinal) DO NOTHING";
const FRONTIER_WRITE: &str = "UPDATE ingress_sm_streams SET handled_ordinal = ?, row_revision = row_revision + 1, updated_at = CURRENT_TIMESTAMP WHERE sm_ingress_id = ? AND handled_ordinal = ?";
const MESSAGE_CREATED_AT: &str = "SELECT created_at FROM ingress_messages WHERE message_key = ?";
const MAM_LOCK: &str = "INSERT INTO main.mam_archive_sequences (archive_jid, next_seq) VALUES (?, 0) ON CONFLICT (archive_jid) DO UPDATE SET next_seq = next_seq";
const MAM_ALLOCATE: &str = "INSERT INTO main.mam_archive_sequences (archive_jid, next_seq) VALUES (?, 1) ON CONFLICT (archive_jid) DO UPDATE SET next_seq = next_seq + 1 RETURNING next_seq";
const MAM_BY_ID: &str = "SELECT id, room_jid, timestamp, from_jid, to_jid, body, stanza_id, thread_id, reply_to_id, reply_to_jid, origin_id, message_type, stanza_xml, rich_payload, nickname_generation, parent_thread_id, archive_seq FROM main.mam_messages WHERE id = ?";
const MAM_BY_ORIGIN: &str = "SELECT id, room_jid, timestamp, from_jid, to_jid, body, stanza_id, thread_id, reply_to_id, reply_to_jid, origin_id, message_type, stanza_xml, rich_payload, nickname_generation, parent_thread_id, archive_seq FROM main.mam_messages WHERE room_jid = ? AND origin_id = ? ORDER BY archive_seq ASC";
const MAM_INSERT: &str = "INSERT INTO main.mam_messages (id, room_jid, timestamp, from_jid, to_jid, body, stanza_id, thread_id, reply_to_id, reply_to_jid, origin_id, message_type, stanza_xml, rich_payload, nickname_generation, parent_thread_id, archive_seq) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) ON CONFLICT (id) DO NOTHING RETURNING id";
const ARCHIVE_DISPATCH: &str = "INSERT INTO ingress_archive_dispatch (archive_jid, archive_seq, message_key, kind, semantic_identity_hash, resource, pending_row_id) VALUES (?, ?, ?, ?, ?, '', ?) ON CONFLICT DO NOTHING";
const EFFECT_RECEIPT: &str = "INSERT INTO ingress_effect_receipts (message_key, kind, semantic_identity_hash) VALUES (?, ?, ?) ON CONFLICT (message_key, kind, semantic_identity_hash) DO NOTHING";
const INBOX_UPSERT: &str = "INSERT INTO inbox_entries (user_jid, partner_jid, thread_id, kind, last_stanza_id, last_updated, unread, preview, thread_title, reply_count, author, call_thread_kind, call_thread_media, call_ended_at, call_duration) VALUES (?, ?, ?, ?, ?, ?, CASE WHEN ? != 0 THEN 1 ELSE 0 END, ?, ?, ?, ?, ?, ?, ?, ?) ON CONFLICT(user_jid, partner_jid, thread_id) DO UPDATE SET kind = CASE WHEN excluded.last_updated >= inbox_entries.last_updated THEN excluded.kind ELSE inbox_entries.kind END, last_stanza_id = CASE WHEN excluded.last_updated >= inbox_entries.last_updated THEN excluded.last_stanza_id ELSE inbox_entries.last_stanza_id END, last_updated = CASE WHEN excluded.last_updated >= inbox_entries.last_updated THEN excluded.last_updated ELSE inbox_entries.last_updated END, preview = CASE WHEN excluded.last_updated >= inbox_entries.last_updated THEN excluded.preview ELSE inbox_entries.preview END, unread = CASE WHEN ? != 0 THEN inbox_entries.unread + 1 ELSE inbox_entries.unread END, thread_title = COALESCE(excluded.thread_title, inbox_entries.thread_title), reply_count = CASE WHEN ? != 0 THEN inbox_entries.reply_count + 1 ELSE inbox_entries.reply_count END, author = CASE WHEN excluded.last_updated >= inbox_entries.last_updated THEN COALESCE(excluded.author, inbox_entries.author) ELSE inbox_entries.author END, call_thread_kind = COALESCE(excluded.call_thread_kind, inbox_entries.call_thread_kind), call_thread_media = COALESCE(excluded.call_thread_media, inbox_entries.call_thread_media), call_ended_at = COALESCE(excluded.call_ended_at, inbox_entries.call_ended_at), call_duration = COALESCE(excluded.call_duration, inbox_entries.call_duration) RETURNING partner_jid, thread_id, kind, last_stanza_id, last_updated, unread, preview, thread_title, reply_count, author, call_thread_kind, call_thread_media, call_ended_at, call_duration";
const SM_SESSION_UPDATE: &str = "UPDATE sm_sessions SET inbound_count = ?, outbound_count = ?, last_acked = ?, replay_gap_through = ?, occupancy_session = COALESCE(occupancy_session, ?) WHERE stream_id = ?";
const SM_WINDOW: &str = "INSERT INTO sm_acknowledged_windows (stream_id, from_exclusive, to_inclusive) VALUES (?, ?, ?) ON CONFLICT (stream_id, from_exclusive, to_inclusive) DO NOTHING";
const PENDING_INSERT: &str = "INSERT INTO pending_delivery (row_id, recipient_jid, original_receipt_at, payload_kind, archive_stanza_by, archive_stanza_id, transient_xml, flushed_in_session, outbound_sequence ) VALUES (?, ?, ?, ?, ?, ?, ?, NULL, NULL)";
const TERMINALIZE: &str =
    "UPDATE ingress_messages SET terminal_at = ? WHERE message_key = ? AND terminal_at IS NULL";

/// Distinct users and streams of a seeded tenant file.
pub const SEED_STREAM_SQL: &str =
    "INSERT INTO ingress_sm_streams (sm_ingress_id, stream_id) VALUES (?, ?)";
pub const SEED_SESSION_SQL: &str = "INSERT INTO sm_sessions (stream_id, user_id, full_jid, inbound_count, outbound_count, last_acked, detached_at_ms, max_resume_duration_ms, carbons_enabled, roster_interested, presence_available, presence_priority) VALUES (?, ?, ?, 0, 0, 0, 0, 0, 1, 1, 1, 0)";

/// Deterministic 64-bit mixer (splitmix64) for keys and hashes.
fn mix(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

/// 32 distinct bytes derived from `(n, salt)`.
fn hash32(n: u64, salt: u64) -> Vec<u8> {
    let mut out = Vec::with_capacity(32);
    for lane in 0..4u64 {
        out.extend_from_slice(&mix(n ^ salt.rotate_left(17) ^ (lane << 56)).to_le_bytes());
    }
    out
}

fn blob(len: usize, n: u64) -> Vec<u8> {
    (0..len)
        .map(|i| mix(n.wrapping_add(i as u64 / 8)).to_le_bytes()[i % 8])
        .collect()
}

fn text(s: impl Into<String>) -> TenantValue {
    TenantValue::Text(s.into())
}

fn int(v: impl Into<i64>) -> TenantValue {
    TenantValue::Integer(v.into())
}

fn user_jid(user: u64) -> String {
    format!("user{user}@bench.example")
}

fn stream_id(stream: u64) -> String {
    format!("stream-{stream}")
}

fn sm_ingress_id(stream: u64) -> String {
    format!("sm-{stream}")
}

/// Values of the seed rows, shared with the loader so the message statements
/// find the rows they update.
pub fn seed_stream_ids(stream: u64) -> (String, String) {
    (sm_ingress_id(stream), stream_id(stream))
}

pub fn seed_session_params(stream: u64) -> Vec<TenantValue> {
    vec![
        text(stream_id(stream)),
        text(user_jid(stream).replace('@', "-session@")),
        text(format!("{}/res", user_jid(stream))),
    ]
}

/// Build message number `n` of a tenant with `users` distinct users and
/// `streams` seeded SM streams. `salt` separates tenants.
pub fn build_message(kind: ShapeKind, salt: u64, n: u64, users: u64, streams: u64) -> Message {
    let users = users.max(2);
    let streams = streams.max(1);
    let key = format!("{:016x}{:016x}", salt, n);
    let sender_user = n % users;
    let recipient_user = (sender_user + 1 + mix(n) % (users - 1)) % users;
    let sender = user_jid(sender_user);
    let recipient = user_jid(recipient_user);
    let stream = n % streams;
    let sm_id = sm_ingress_id(stream);
    let ordinal = (n / streams + 1).to_string();
    let origin = format!("origin-{salt}-{n}");
    let stanza_id = format!("stanza-{salt}-{n}");
    let body = "x".repeat(160);
    let stanza_xml = format!(
        "<message xmlns='jabber:client' from='{sender}/res' to='{recipient}' type='chat' id='{origin}'><body>{}</body></message>",
        "x".repeat(160)
    );
    let now_ms = 1_700_000_000_000_i64 + i64::try_from(n).unwrap_or(0);
    let timestamp = "2026-01-01T00:00:00+00:00";
    let effect_hashes = [hash32(n, 1), hash32(n, 2), hash32(n, 3)];

    let mut s: Vec<Stmt> = Vec::with_capacity(34);
    let mut add = |idx: u8, sql: &'static str, params: Vec<TenantValue>, rows: bool, feed: Feed| {
        if kind.includes(idx) {
            s.push(Stmt {
                idx,
                sql,
                params,
                returns_rows: rows,
                feed,
            });
        }
    };
    add(
        1,
        LOCK_STREAM,
        vec![text(stream_id(stream))],
        true,
        Feed::CaptureFrontier,
    );
    add(
        2,
        LOCK_ALIAS,
        vec![TenantValue::Blob(hash32(n, 9))],
        true,
        Feed::None,
    );
    add(
        3,
        INSERT_MESSAGE,
        vec![
            text(key.as_str()),
            int(1),
            TenantValue::Blob(hash32(n, 4)),
            int(1),
            TenantValue::Blob(blob(600, n)),
            int(1),
            text(sender.as_str()),
            text("auth-context"),
            text("1"),
            text("1"),
            text(sm_id.as_str()),
            text(ordinal.as_str()),
        ],
        false,
        Feed::None,
    );
    add(
        4,
        INSERT_ALIAS,
        vec![
            TenantValue::Blob(hash32(n, 9)),
            text(sender.as_str()),
            int(1),
            text(recipient.as_str()),
            text(origin.as_str()),
            text(key.as_str()),
        ],
        false,
        Feed::None,
    );
    add(5, LOCK_MESSAGE, vec![text(key.as_str())], true, Feed::None);
    add(6, LOAD_EFFECTS, vec![text(key.as_str())], true, Feed::None);
    for (i, hash) in effect_hashes.iter().enumerate() {
        add(
            7 + i as u8,
            INSERT_EFFECT,
            vec![
                text(key.as_str()),
                text(i.to_string()),
                int(1 + i as i64),
                TenantValue::Blob(hash.clone()),
                TenantValue::Blob(blob(150, n + i as u64)),
            ],
            false,
            Feed::None,
        );
    }
    add(10, LOAD_EFFECTS, vec![text(key.as_str())], true, Feed::None);
    add(
        11,
        INSERT_SM_REF,
        vec![
            text(sm_id.as_str()),
            text(ordinal.as_str()),
            int(i64::try_from(n / streams + 1).unwrap_or(1)),
            int(0),
            text(key.as_str()),
        ],
        false,
        Feed::None,
    );
    add(
        12,
        FRONTIER_WRITE,
        vec![text(""), text(sm_id.as_str()), text("")],
        false,
        Feed::UseFrontier,
    );
    add(
        13,
        MESSAGE_CREATED_AT,
        vec![text(key.as_str())],
        true,
        Feed::None,
    );

    // Sender's archive (statements 14-20) then the recipient's (21-27).
    for (base, archive, effect) in [
        (14u8, sender.as_str(), 0usize),
        (21u8, recipient.as_str(), 1),
    ] {
        let id = format!("mam-{salt}-{n}-{effect}");
        add(base, MAM_LOCK, vec![text(archive)], false, Feed::None);
        add(
            base + 1,
            MAM_BY_ID,
            vec![text(id.as_str())],
            true,
            Feed::None,
        );
        add(
            base + 2,
            MAM_BY_ORIGIN,
            vec![text(archive), text(origin.as_str())],
            true,
            Feed::None,
        );
        add(
            base + 3,
            MAM_ALLOCATE,
            vec![text(archive)],
            true,
            Feed::CaptureSeq,
        );
        add(
            base + 4,
            MAM_INSERT,
            vec![
                text(id.as_str()),
                text(archive),
                text(timestamp),
                text(sender.as_str()),
                text(recipient.as_str()),
                text(body.as_str()),
                text(stanza_id.as_str()),
                TenantValue::Null,
                TenantValue::Null,
                TenantValue::Null,
                text(origin.as_str()),
                text("chat"),
                text(stanza_xml.as_str()),
                TenantValue::Null,
                TenantValue::Null,
                TenantValue::Null,
                int(0),
            ],
            true,
            Feed::UseSeq(16),
        );
        add(
            base + 5,
            ARCHIVE_DISPATCH,
            vec![
                text(archive),
                int(0),
                text(key.as_str()),
                int(1 + effect as i64),
                TenantValue::Blob(effect_hashes[effect].clone()),
                text(""),
            ],
            false,
            Feed::UseSeq(1),
        );
        add(
            base + 6,
            EFFECT_RECEIPT,
            vec![
                text(key.as_str()),
                int(1 + effect as i64),
                TenantValue::Blob(effect_hashes[effect].clone()),
            ],
            false,
            Feed::None,
        );
    }

    for (idx, user, partner, unread) in [
        (28u8, sender.as_str(), recipient.as_str(), 0i64),
        (29, recipient.as_str(), sender.as_str(), 1),
    ] {
        add(
            idx,
            INBOX_UPSERT,
            vec![
                text(user),
                text(partner),
                text(""),
                text("chat"),
                text(stanza_id.as_str()),
                int(now_ms),
                int(unread),
                text("x".repeat(60)),
                TenantValue::Null,
                int(0),
                text(sender.as_str()),
                TenantValue::Null,
                TenantValue::Null,
                TenantValue::Null,
                TenantValue::Null,
                int(unread),
                int(0),
            ],
            true,
            Feed::None,
        );
    }
    let count = i64::try_from(n).unwrap_or(0);
    add(
        30,
        SM_SESSION_UPDATE,
        vec![
            int(count),
            int(count),
            int(count),
            TenantValue::Null,
            text("occupancy"),
            text(stream_id(stream)),
        ],
        false,
        Feed::None,
    );
    add(
        31,
        SM_WINDOW,
        vec![text(stream_id(stream)), int(count), int(count + 1)],
        false,
        Feed::None,
    );
    add(
        32,
        PENDING_INSERT,
        vec![
            text(format!("pending-{salt}-{n}")),
            text(recipient.as_str()),
            int(now_ms),
            text("archive_ref"),
            text(recipient.as_str()),
            text(stanza_id.as_str()),
            TenantValue::Null,
        ],
        false,
        Feed::None,
    );
    add(
        33,
        EFFECT_RECEIPT,
        vec![
            text(key.as_str()),
            int(3),
            TenantValue::Blob(effect_hashes[2].clone()),
        ],
        false,
        Feed::None,
    );
    add(
        34,
        TERMINALIZE,
        vec![text("2026-01-01T00:00:01.000Z"), text(key.as_str())],
        false,
        Feed::None,
    );
    Message { stmts: s }
}

/// Run a message inside the writer's closure. Any statement error aborts the
/// closure (the engine rolls back only this message in a group commit).
pub fn run(tx: &mut TenantTx<'_>, message: Message) -> Result<(), TenantDbError> {
    let mut frontier = String::new();
    let mut seq = 0_i64;
    for mut stmt in message.stmts {
        match stmt.feed {
            Feed::UseFrontier => {
                let old = frontier.clone();
                let next = u64::from_str(&old).unwrap_or(0) + 1;
                stmt.params[0] = text(next.to_string());
                stmt.params[2] = text(old);
            }
            Feed::UseSeq(slot) => stmt.params[slot] = int(seq),
            Feed::None | Feed::CaptureFrontier | Feed::CaptureSeq => {}
        }
        if stmt.returns_rows {
            let rows = tx.query(stmt.sql, stmt.params)?;
            let first = rows.first();
            match stmt.feed {
                Feed::CaptureFrontier => {
                    if let Some(row) = first {
                        frontier = row.text(1)?.to_owned();
                    }
                }
                Feed::CaptureSeq => {
                    if let Some(row) = first {
                        seq = row.i64(0)?;
                    }
                }
                _ => {}
            }
        } else {
            let changed = tx.execute(stmt.sql, stmt.params)?;
            // The frontier update is the only write whose row count matters:
            // 0 would mean the fed-forward ordinal was stale.
            if stmt.idx == 12 && changed == 0 {
                return Err(TenantDbError::Sql(
                    "handled ordinal update matched no row".to_owned(),
                ));
            }
        }
    }
    Ok(())
}
