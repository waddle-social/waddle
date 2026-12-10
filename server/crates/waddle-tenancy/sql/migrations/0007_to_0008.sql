-- Tenant schema 7 -> 8: retracted-message suppression and read-clear pushes.

-- XEP-0424 / XEP-0425: a notification pending for a retracted or moderated
-- message is closed with suppressed_reason 'message_retracted', and every
-- candidate of the message records retracted_at_ms. Widening the CHECK
-- rebuilds the table; every row and index is preserved.
CREATE TABLE notification_candidates_v7 (
            recipient_bare_jid TEXT NOT NULL,
            conversation_jid TEXT NOT NULL,
            sender_jid TEXT NOT NULL,
            thread_id TEXT NOT NULL DEFAULT '',
            stanza_id_by TEXT NOT NULL,
            stanza_id TEXT NOT NULL,
            class TEXT NOT NULL CONSTRAINT notification_candidates_v7_class_check CHECK (class IN ('dm', 'dm_mention', 'personal_mention', 'channel_mention', 'active_channel_mention', 'notify_all', 'call', 'missed_call')),
            reason TEXT NOT NULL CONSTRAINT notification_candidates_v7_reason_check CHECK (reason IN ('offline_dm', 'offline_dm_mention', 'groupchat_personal_mention', 'groupchat_channel_mention', 'groupchat_active_channel_mention', 'groupchat_notify_all', 'offline_call', 'call_retracted', 'call_unanswered')),
            created_at_ms INTEGER NOT NULL,
            policy_error_count INTEGER NOT NULL DEFAULT 0,
            next_attempt_at_ms INTEGER,
            outboxed_at_ms INTEGER,
            suppressed_reason TEXT CONSTRAINT notification_candidates_v7_suppressed_reason_check CHECK (suppressed_reason IS NULL OR suppressed_reason IN ('xep0357_self', 'xep0357_no_registration', 'xep0357_registration_disabled', 'xep0492_never', 'xep0492_on_mention_miss', 'xep0191_blocked', 'xep0513_noping', 'xep0513_active_miss', 'waddle_dnd', 'provider_rejected', 'provider_token_expired', 'xep0357_push_service_degraded', 'unread_zero_at_publish', 'policy_retries_exhausted', 'xep0444_reaction')),
            noping INTEGER NOT NULL DEFAULT 0,
            no_store INTEGER NOT NULL DEFAULT 0,
            no_permanent_store INTEGER NOT NULL DEFAULT 0,
            last_message_body TEXT,
            reaction INTEGER NOT NULL DEFAULT 0,
            delivery_id TEXT,
            quarantined_at_ms INTEGER,
            quarantined_suppressed_reason TEXT,
            call_sid TEXT,
            call_video INTEGER,
            PRIMARY KEY (recipient_bare_jid, conversation_jid, thread_id, stanza_id_by, stanza_id, class)
        );

INSERT INTO notification_candidates_v7 (recipient_bare_jid, conversation_jid, sender_jid, thread_id, stanza_id_by, stanza_id, class, reason, created_at_ms, policy_error_count, next_attempt_at_ms, outboxed_at_ms, suppressed_reason, noping, no_store, no_permanent_store, last_message_body, reaction, delivery_id, quarantined_at_ms, quarantined_suppressed_reason, call_sid, call_video)
SELECT recipient_bare_jid, conversation_jid, sender_jid, thread_id, stanza_id_by, stanza_id, class, reason, created_at_ms, policy_error_count, next_attempt_at_ms, outboxed_at_ms, suppressed_reason, noping, no_store, no_permanent_store, last_message_body, reaction, delivery_id, quarantined_at_ms, quarantined_suppressed_reason, call_sid, call_video FROM notification_candidates;

DROP TABLE notification_candidates;

CREATE TABLE notification_candidates (
            recipient_bare_jid TEXT NOT NULL,
            conversation_jid TEXT NOT NULL,
            sender_jid TEXT NOT NULL,
            thread_id TEXT NOT NULL DEFAULT '',
            stanza_id_by TEXT NOT NULL,
            stanza_id TEXT NOT NULL,
            class TEXT NOT NULL CONSTRAINT notification_candidates_class_check CHECK (class IN ('dm', 'dm_mention', 'personal_mention', 'channel_mention', 'active_channel_mention', 'notify_all', 'call', 'missed_call')),
            reason TEXT NOT NULL CONSTRAINT notification_candidates_reason_check CHECK (reason IN ('offline_dm', 'offline_dm_mention', 'groupchat_personal_mention', 'groupchat_channel_mention', 'groupchat_active_channel_mention', 'groupchat_notify_all', 'offline_call', 'call_retracted', 'call_unanswered')),
            created_at_ms INTEGER NOT NULL,
            policy_error_count INTEGER NOT NULL DEFAULT 0,
            next_attempt_at_ms INTEGER,
            outboxed_at_ms INTEGER,
            suppressed_reason TEXT CONSTRAINT notification_candidates_suppressed_reason_check CHECK (suppressed_reason IS NULL OR suppressed_reason IN ('xep0357_self', 'xep0357_no_registration', 'xep0357_registration_disabled', 'xep0492_never', 'xep0492_on_mention_miss', 'xep0191_blocked', 'xep0513_noping', 'xep0513_active_miss', 'waddle_dnd', 'provider_rejected', 'provider_token_expired', 'xep0357_push_service_degraded', 'unread_zero_at_publish', 'policy_retries_exhausted', 'xep0444_reaction', 'message_retracted')),
            noping INTEGER NOT NULL DEFAULT 0,
            no_store INTEGER NOT NULL DEFAULT 0,
            no_permanent_store INTEGER NOT NULL DEFAULT 0,
            last_message_body TEXT,
            reaction INTEGER NOT NULL DEFAULT 0,
            delivery_id TEXT,
            quarantined_at_ms INTEGER,
            quarantined_suppressed_reason TEXT,
            call_sid TEXT,
            call_video INTEGER,
            retracted_at_ms INTEGER,
            PRIMARY KEY (recipient_bare_jid, conversation_jid, thread_id, stanza_id_by, stanza_id, class)
        );

INSERT INTO notification_candidates (recipient_bare_jid, conversation_jid, sender_jid, thread_id, stanza_id_by, stanza_id, class, reason, created_at_ms, policy_error_count, next_attempt_at_ms, outboxed_at_ms, suppressed_reason, noping, no_store, no_permanent_store, last_message_body, reaction, delivery_id, quarantined_at_ms, quarantined_suppressed_reason, call_sid, call_video)
SELECT recipient_bare_jid, conversation_jid, sender_jid, thread_id, stanza_id_by, stanza_id, class, reason, created_at_ms, policy_error_count, next_attempt_at_ms, outboxed_at_ms, suppressed_reason, noping, no_store, no_permanent_store, last_message_body, reaction, delivery_id, quarantined_at_ms, quarantined_suppressed_reason, call_sid, call_video FROM notification_candidates_v7;

DROP TABLE notification_candidates_v7;

CREATE UNIQUE INDEX idx_notification_candidates_identity ON notification_candidates (recipient_bare_jid, conversation_jid, thread_id, stanza_id, class);

CREATE UNIQUE INDEX idx_notification_candidates_missed_call
    ON notification_candidates (recipient_bare_jid, conversation_jid, call_sid)
    WHERE class = 'missed_call';

CREATE INDEX idx_notification_candidates_outboxed_prune ON notification_candidates (outboxed_at_ms, recipient_bare_jid, conversation_jid, thread_id, stanza_id_by, stanza_id, class) WHERE outboxed_at_ms IS NOT NULL;

CREATE INDEX idx_notification_candidates_pending_worker ON notification_candidates (created_at_ms, recipient_bare_jid, conversation_jid, thread_id, stanza_id_by, stanza_id, class) WHERE outboxed_at_ms IS NULL;

CREATE INDEX idx_notification_candidates_recipient_created ON notification_candidates (recipient_bare_jid, created_at_ms);

-- The highest archive position (seq) of a banner sent to a device for a
-- conversation or thread, so a read elsewhere clears it on exactly the
-- devices whose banner the read covers. Written before the provider send.
CREATE TABLE push_banner_marks (
                    owner_bare_jid TEXT NOT NULL,
                    conversation TEXT NOT NULL,
                    thread TEXT NOT NULL DEFAULT '',
                    node TEXT NOT NULL,
                    device_id TEXT NOT NULL,
                    seq INTEGER,
                    PRIMARY KEY (owner_bare_jid, conversation, thread, node, device_id),
                    FOREIGN KEY (node, device_id) REFERENCES push_devices(node, device_id) ON DELETE CASCADE
                );
