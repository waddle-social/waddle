use jid::BareJid;
use waddle_xmpp_core::mam::{ArchiveOrdinal, MamQuery};

use crate::mam::storage::MamSql;
use crate::mam::MamArchiveKind;

/// Pre-computed bind values for the SQL `with` filter.
///
/// XEP-0313 §4.3.1 distinguishes the owner self-chat case from ordinary
/// bare and full `with` semantics. Pre-computing the classification and
/// bind values keeps their lifetimes stable and makes the
/// matching shape readable at the SQL emit site.
pub(super) struct WithFilter {
    /// The bare form of the query `with`. Used for both equality
    /// (against an archived bare JID) and as the prefix in
    /// `LIKE 'bare/%'` (against an archived full JID).
    bare: String,
    /// `Some(full_form)` when the query `with` carries a resource;
    /// in that case the SQL emits an exact-equality match against the
    /// full form. `None` when the query `with` is bare.
    full: Option<String>,
    /// Whether this is a personal archive queried with the owner's bare JID.
    /// This case requires both archived endpoints to match `bare`.
    owner_self: bool,
}

impl WithFilter {
    pub(super) fn new(
        archive_jid: &BareJid,
        archive_kind: MamArchiveKind,
        with: &jid::Jid,
    ) -> Self {
        let bare = with.to_bare();
        Self {
            owner_self: archive_kind == MamArchiveKind::Personal
                && with.resource().is_none()
                && &bare == archive_jid,
            bare: bare.to_string(),
            full: with.resource().is_some().then(|| with.to_string()),
        }
    }

    /// SQL `LIKE` pattern matching `<bare>/<any-resource>`. The bare
    /// portion is escaped so any `%`, `_`, or `\` characters in the
    /// localpart (legal per RFC 7622) are treated literally instead of
    /// as LIKE wildcards. Pair the produced pattern with `ESCAPE '\\'`
    /// at the SQL site (see [`LIKE_ESCAPE`]).
    fn bare_resource_prefix(&self) -> String {
        format!("{}/%", escape_like_pattern(&self.bare))
    }
}

/// Escape character used with the SQL `LIKE ... ESCAPE '\'` clause. A
/// single backslash, doubled to escape the Rust string literal.
const LIKE_ESCAPE: &str = "\\";

/// Escape SQL `LIKE` pattern metacharacters in `value` so they match
/// literally. Mirrors the `ESCAPE '\\'` clause emitted alongside the
/// resulting bind. Order matters: the escape character itself must be
/// doubled first so the subsequent `%`/`_` substitutions don't double-
/// escape.
pub(super) fn escape_like_pattern(value: &str) -> String {
    value
        .replace(LIKE_ESCAPE, "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

/// Bind every whitespace-separated XEP-0431 term as a literal,
/// Unicode-case-insensitive substring match on SQLite.
///
/// SQLite's built-in `LOWER()` and `LIKE` only fold ASCII, so `LIKE`
/// would never match `Ü` for a search of `ü`. `GLOB` is case-sensitive
/// and has no wildcard escape other than bracket classes, which lets
/// each character of the term become a class of its case variants
/// (see [`sqlite_fulltext_glob`]) with no custom SQL function.
fn push_sqlite_fulltext_filter(builder: &mut MamSql, query: &MamQuery) {
    let Some(fulltext) = query.fulltext.as_ref() else {
        return;
    };
    for term in fulltext.as_str().split_whitespace() {
        builder
            .push(" AND body GLOB ")
            .push_bind(sqlite_fulltext_glob(term));
    }
}

/// Build a `GLOB` pattern matching `term` as a case-insensitive
/// substring: `*[uU]...*`. Glob metacharacters in the term are
/// neutralised as one-character classes (`[*]`, `[?]`, `[[]`).
pub(super) fn sqlite_fulltext_glob(term: &str) -> String {
    let mut pattern = String::from("*");
    for ch in term.to_lowercase().chars() {
        let mut upper = ch.to_uppercase();
        let upper_ch = match (upper.next(), upper.next()) {
            (Some(single), None) if single != ch => Some(single),
            _ => None,
        };
        match (ch, upper_ch) {
            ('*' | '?' | '[', _) => {
                pattern.push('[');
                pattern.push(ch);
                pattern.push(']');
            }
            (_, Some(upper_ch)) => {
                pattern.push('[');
                pattern.push(ch);
                pattern.push(upper_ch);
                pattern.push(']');
            }
            _ => pattern.push(ch),
        }
    }
    pattern.push('*');
    pattern
}

macro_rules! push_common_mam_filters {
    ($builder:expr, $query:expr, $with_filter:expr) => {{
        if let Some(with) = $with_filter {
            // Owner `with`: both archived endpoints must be bare-equivalent
            // to the owner, even when the supplied `with` is full.
            //
            // Ordinary bare `with`: archived JID may be bare (`= bare`) or full
            // with any resource (`LIKE 'bare/%'`). The resource prefix
            // MUST include the `/` separator so domain prefix
            // collisions (`example.com` vs `example.com.evil`) cannot
            // match.
            //
            // Ordinary full `with`: archived JID must equal exactly.
            if with.owner_self {
                let bare = with.bare.as_str();
                let resource_prefix = with.bare_resource_prefix();
                $builder
                    .push(" AND ((from_jid = ")
                    .push_bind(bare)
                    .push(" OR from_jid LIKE ")
                    .push_bind(resource_prefix.clone())
                    .push(" ESCAPE '\\') AND (to_jid = ")
                    .push_bind(bare)
                    .push(" OR to_jid LIKE ")
                    .push_bind(resource_prefix)
                    .push(" ESCAPE '\\'))");
            } else if let Some(full) = with.full.as_deref() {
                $builder
                    .push(" AND (from_jid = ")
                    .push_bind(full)
                    .push(" OR to_jid = ")
                    .push_bind(full)
                    .push(")");
            } else {
                let bare = with.bare.as_str();
                let resource_prefix = with.bare_resource_prefix();
                $builder
                    .push(" AND (from_jid = ")
                    .push_bind(bare)
                    .push(" OR from_jid LIKE ")
                    .push_bind(resource_prefix.clone())
                    .push(" ESCAPE '\\' OR to_jid = ")
                    .push_bind(bare)
                    .push(" OR to_jid LIKE ")
                    .push_bind(resource_prefix)
                    .push(" ESCAPE '\\')");
            }
        }
        if !$query.ids.is_empty() {
            $builder.push(" AND id IN (");
            $builder.push_bind_list($query.ids.iter().map(String::as_str));
            $builder.push(")");
        }
        if !$query.stanza_ids.is_empty() {
            // Room pins pass archive-primary IDs. DM pins pass the pair-stable
            // logical message ID, stored as the wire `<message id>` on each
            // participant's personal archive row. Match both so the same MAM
            // filter hydrates pinned bodies for rooms and DMs.
            $builder.push(" AND (id IN (");
            $builder.push_bind_list($query.stanza_ids.iter().map(|id| id.as_str()));
            $builder.push(") OR stanza_id IN (");
            $builder.push_bind_list($query.stanza_ids.iter().map(|id| id.as_str()));
            $builder.push("))");
        }
    }};
}

/// Keep the thread predicate identical for base rows and their mutation
/// targets, including the legacy reply-only form of a thread.
fn push_thread_member(builder: &mut MamSql, alias: &str, thread: &str) {
    builder
        .push(&format!("({alias}.id = "))
        .push_bind(thread)
        .push(&format!(" OR {alias}.stanza_id = "))
        .push_bind(thread)
        .push(&format!(" OR {alias}.thread_id = "))
        .push_bind(thread)
        .push(&format!(
            " OR ({alias}.thread_id IS NULL AND {alias}.reply_to_id = "
        ))
        .push_bind(thread)
        .push("))");
}

/// The room checks XEP-0308 against the latest preceding wire id, scoped
/// to the same occupant. XEP-0444, XEP-0424 and XEP-0425 name a room-assigned XEP-0359
/// stanza-id (the archive primary key). Never substitute one for the other.
/// Apply this before RSM so every result counts and every page stays bounded.
fn push_room_thread_mutations(builder: &mut MamSql, thread: &str) {
    builder.push(
        " OR (thread_id IS NULL AND message_type = 'groupchat' AND rich_payload IS NOT NULL AND (
            (json_extract(rich_payload, '$.payload.Correction.replaces_id') IS NOT NULL AND
             (SELECT target.from_jid = mam_messages.from_jid
                AND target.nickname_generation IS mam_messages.nickname_generation
                AND ",
    );
    push_thread_member(builder, "target", thread);
    builder.push(
        " FROM main.mam_messages target
          WHERE target.room_jid = mam_messages.room_jid
            AND target.stanza_id = json_extract(mam_messages.rich_payload, '$.payload.Correction.replaces_id')
            AND target.archive_seq < mam_messages.archive_seq
          ORDER BY target.archive_seq DESC LIMIT 1))
         OR EXISTS (SELECT 1 FROM main.mam_messages target
             WHERE target.room_jid = mam_messages.room_jid
               AND target.id = COALESCE(
                   json_extract(mam_messages.rich_payload, '$.payload.Reactions.target_id'),
                   json_extract(mam_messages.rich_payload, '$.payload.Retraction.target_id'),
                   CASE WHEN mam_messages.from_jid = mam_messages.room_jid
                       THEN json_extract(mam_messages.rich_payload, '$.payload.Moderation.target_id') END)
               AND (json_extract(mam_messages.rich_payload, '$.payload.Retraction.target_id') IS NULL
                    OR mam_messages.from_jid = target.from_jid)
               AND target.archive_seq < mam_messages.archive_seq
               AND ",
    );
    push_thread_member(builder, "target", thread);
    builder.push(")))");
}

pub(super) fn push_sqlite_mam_filters(
    builder: &mut MamSql,
    archive_jid: &str,
    archive_kind: MamArchiveKind,
    query: &MamQuery,
    with_filter: Option<&WithFilter>,
    filter_before: Option<ArchiveOrdinal>,
    filter_after: Option<ArchiveOrdinal>,
) {
    builder.push_bind(archive_jid);
    if let Some(start) = query.start {
        builder
            .push(" AND timestamp >= ")
            .push_bind(start.to_rfc3339());
    }
    if let Some(end) = query.end {
        builder
            .push(" AND timestamp <= ")
            .push_bind(end.to_rfc3339());
    }
    if let Some(cursor) = filter_before {
        builder
            .push(" AND archive_seq < ")
            .push_bind(cursor.to_storage());
    }
    if let Some(cursor) = filter_after {
        builder
            .push(" AND archive_seq > ")
            .push_bind(cursor.to_storage());
    }
    push_common_mam_filters!(builder, query, with_filter);
    if let Some(thread) = query.thread_id.as_ref() {
        builder.push(" AND (");
        push_thread_member(builder, "mam_messages", thread.as_str());
        if archive_kind == MamArchiveKind::Room {
            push_room_thread_mutations(builder, thread.as_str());
        }
        builder.push(")");
    }
    push_sqlite_fulltext_filter(builder, query);
}
