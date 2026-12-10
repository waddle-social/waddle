//! Serde DTO wrappers bridging `waddle_xmpp_client_ffi` / `waddle_xmpp_client`
//! types across the JSON C ABI without adding `serde` to UniFFI crates.

use serde::{Deserialize, Serialize};
use waddle_xmpp_client::discovery::RoomBot;
use waddle_xmpp_client::mam::{ArchivedMessage, MamPage};
use waddle_xmpp_client::messaging::CallEventKind;
use waddle_xmpp_client::xep::call_thread::{CallThreadKind, CallThreadMedia};
use waddle_xmpp_client::xep::safety_scores::{SafetyCategory, SafetyScoresFastening};
use waddle_xmpp_client::xep::threads::{
    ThreadCallEndedSummary, ThreadCallSummary, ThreadEntry, ThreadSort, ThreadStatusFilter,
    ThreadsPage,
};
use waddle_xmpp_client::{MarkupSpan, MarkupSpanType};
use waddle_xmpp_client_ffi::{
    WaddleAccountServices, WaddleActivity, WaddleAddOutcome, WaddleAdhocAction, WaddleAdhocStatus,
    WaddleAdminChannelAffiliationEntry, WaddleAdminChannelListEntry,
    WaddleAdminChannelOccupantEntry, WaddleAdminChannelRef, WaddleAdminChannelsAffiliationsArgs,
    WaddleAdminChannelsAffiliationsPage, WaddleAdminChannelsCreateArgs,
    WaddleAdminChannelsKickResult, WaddleAdminChannelsListArgs, WaddleAdminChannelsListPage,
    WaddleAdminChannelsOccupantsArgs, WaddleAdminChannelsOccupantsPage,
    WaddleAdminChannelsSetAffiliationResult, WaddleAdminChannelsUpdateArgs, WaddleAdminSpaceEntry,
    WaddleAdminSpaceMemberEntry, WaddleAdminSpaceRef, WaddleAdminSpacesCreateArgs,
    WaddleAdminSpacesListArgs, WaddleAdminSpacesListPage, WaddleAdminSpacesMembersArgs,
    WaddleAdminSpacesMembersPage, WaddleAdminSpacesSetRoleResult, WaddleAdminSpacesUpdateArgs,
    WaddleAdminUserEntry, WaddleAdminUsersPage, WaddleArchivedMessage, WaddleAttendanceStatus,
    WaddleAvatar, WaddleAvatarResult, WaddleBlockListChange, WaddleBookmarkItem,
    WaddleBroadcastKind, WaddleBroadcastSpan, WaddleCalendarDate, WaddleCallDurationBucket,
    WaddleCallEndReason, WaddleCallEvent, WaddleCallEventKind, WaddleCallLifecycleKind,
    WaddleCallLifecycleReport, WaddleCallLifecycleReportOutcome, WaddleCallMedia,
    WaddleCallReconnectBucket, WaddleCallSessionTerminateOutcome, WaddleCallSetupOutcome,
    WaddleCallThreadAnchor, WaddleCallThreadEnded, WaddleCarbonDirection, WaddleChannel,
    WaddleChatState, WaddleDiscoveredHomeServer, WaddleDmBookmarkItem, WaddleEncryptedFile,
    WaddleEncryptedFileHash, WaddleError, WaddleEvent, WaddleEventAttendee, WaddleEventOccurrence,
    WaddleEventOverride, WaddleEventParticipation, WaddleExtensionCommand,
    WaddleExtensionCommandForm, WaddleExtensionCommandFormField, WaddleExtensionCommandNote,
    WaddleExtensionCommandResult, WaddleExtensionCommandScope, WaddleExtensionFieldOption,
    WaddleExtensionFieldType, WaddleExtensionFormField, WaddleExtensionNoteType,
    WaddleExternalService, WaddleExternalServiceTransport, WaddleExternalServiceType,
    WaddleFallbackRange, WaddleFeedEntry, WaddleFeedPost, WaddleFeedSource, WaddleFollowedRoom,
    WaddleFollowedSpace, WaddleForumPostKind, WaddleGroupDmHistoryAccess, WaddleHomeServerSource,
    WaddleInCallReaction, WaddleInboxEntry, WaddleInboxMessageContent, WaddleInboxReadFilter,
    WaddleInboxResult, WaddleJingleReason, WaddleLinkPreview, WaddleLinkPreviewImage,
    WaddleLinkPreviewLookup, WaddleLinkPreviewLookupPreview, WaddleLinkPreviewLookupStatus,
    WaddleLinkPreviewPlayer, WaddleLinkPreviewVideo, WaddleLiveKitJoin, WaddleMamPage,
    WaddleManualStatus, WaddleMarkupSpan, WaddleMarkupSpanType, WaddleMdsDisplayedEntry,
    WaddleMentionDirectory, WaddleMentionTarget, WaddleMessage, WaddleMessageAudience, WaddleMood,
    WaddleMucAffiliation, WaddleMucInvitation, WaddleMucInvitationContinuation,
    WaddleMucInvitationDecline, WaddleMucInvitationEvent, WaddleMucRole, WaddleMujiPresence,
    WaddleNotifyMode, WaddlePackSticker, WaddlePepProfile, WaddlePinAction, WaddlePinEntry,
    WaddlePinEvent, WaddlePinPermission, WaddlePinPreview, WaddlePlanningItem, WaddlePlanningKind,
    WaddlePlanningOption, WaddlePlanningStatus, WaddlePresence, WaddlePresenceHat,
    WaddlePushDeviceCredentials, WaddlePushEnvironment, WaddlePushVapidLookup, WaddleRecurrence,
    WaddleRecurrenceEnd, WaddleRecurrenceFrequency, WaddleReference, WaddleReferenceType,
    WaddleRegisterDeviceResult, WaddleRemoteRoom, WaddleRemoteSpace, WaddleRemoteSpaceEvent,
    WaddleRemovalOutcome, WaddleReplyTarget, WaddleRoomConfig, WaddleRoomConfigPatch,
    WaddleRoomMemberEntry, WaddleRoomMembership, WaddleRosterContact, WaddleSafetyCategory,
    WaddleSafetyScore, WaddleSafetyScores, WaddleSafetyScoresFastening, WaddleSaslCondition,
    WaddleSendMessageOutcome, WaddleSendOptions, WaddleServerListing,
    WaddleSetDmNotificationModeOutcome, WaddleSetRoomMembershipOutcome,
    WaddleSetRoomNotificationModeOutcome, WaddleSharedFile, WaddleSpace, WaddleSpaceAddress,
    WaddleSpaceImage, WaddleSpaceImageKind, WaddleSpaceRole, WaddleStanzaErrorType, WaddleStanzaId,
    WaddleStatusPreference, WaddleStickerHash, WaddleStickerPack, WaddleStickerRef, WaddleStory,
    WaddleStoryPost, WaddleStoryReaction, WaddleStoryReactions, WaddleStoryRead,
    WaddleThreadTarget, WaddleTopology, WaddleTune, WaddleUploadHeader, WaddleUploadSlot,
    WaddleUserSearchEntry, WaddleVCard4, WaddleWeekday,
};
use xmpp_parsers::jingle::Reason as JingleReason;

// ── Shared helpers ───────────────────────────────────────────────────────────

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct WaddleStanzaIdDto {
    pub(crate) id: String,
    pub(crate) by: String,
}

impl From<WaddleStanzaId> for WaddleStanzaIdDto {
    fn from(v: WaddleStanzaId) -> Self {
        Self { id: v.id, by: v.by }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WaddleChatStateDto {
    Active,
    Composing,
    Paused,
    Inactive,
    Gone,
}

impl From<WaddleChatState> for WaddleChatStateDto {
    fn from(v: WaddleChatState) -> Self {
        match v {
            WaddleChatState::Active => Self::Active,
            WaddleChatState::Composing => Self::Composing,
            WaddleChatState::Paused => Self::Paused,
            WaddleChatState::Inactive => Self::Inactive,
            WaddleChatState::Gone => Self::Gone,
        }
    }
}

impl From<WaddleChatStateDto> for WaddleChatState {
    fn from(v: WaddleChatStateDto) -> Self {
        match v {
            WaddleChatStateDto::Active => Self::Active,
            WaddleChatStateDto::Composing => Self::Composing,
            WaddleChatStateDto::Paused => Self::Paused,
            WaddleChatStateDto::Inactive => Self::Inactive,
            WaddleChatStateDto::Gone => Self::Gone,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WaddleForumPostKindDto {
    Topic,
    Reply,
}

impl From<WaddleForumPostKind> for WaddleForumPostKindDto {
    fn from(v: WaddleForumPostKind) -> Self {
        match v {
            WaddleForumPostKind::Topic => Self::Topic,
            WaddleForumPostKind::Reply => Self::Reply,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WaddleStanzaErrorTypeDto {
    Auth,
    Cancel,
    Continue,
    Modify,
    Wait,
    Unknown,
}

impl From<WaddleStanzaErrorType> for WaddleStanzaErrorTypeDto {
    fn from(v: WaddleStanzaErrorType) -> Self {
        match v {
            WaddleStanzaErrorType::Auth => Self::Auth,
            WaddleStanzaErrorType::Cancel => Self::Cancel,
            WaddleStanzaErrorType::Continue => Self::Continue,
            WaddleStanzaErrorType::Modify => Self::Modify,
            WaddleStanzaErrorType::Wait => Self::Wait,
            WaddleStanzaErrorType::Unknown => Self::Unknown,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WaddleSaslConditionDto {
    Aborted,
    AccountDisabled,
    CredentialsExpired,
    EncryptionRequired,
    IncorrectEncoding,
    InvalidAuthzid,
    InvalidMechanism,
    MalformedRequest,
    MechanismTooWeak,
    NotAuthorized,
    TemporaryAuthFailure,
    Unknown,
}

impl From<WaddleSaslCondition> for WaddleSaslConditionDto {
    fn from(v: WaddleSaslCondition) -> Self {
        match v {
            WaddleSaslCondition::Aborted => Self::Aborted,
            WaddleSaslCondition::AccountDisabled => Self::AccountDisabled,
            WaddleSaslCondition::CredentialsExpired => Self::CredentialsExpired,
            WaddleSaslCondition::EncryptionRequired => Self::EncryptionRequired,
            WaddleSaslCondition::IncorrectEncoding => Self::IncorrectEncoding,
            WaddleSaslCondition::InvalidAuthzid => Self::InvalidAuthzid,
            WaddleSaslCondition::InvalidMechanism => Self::InvalidMechanism,
            WaddleSaslCondition::MalformedRequest => Self::MalformedRequest,
            WaddleSaslCondition::MechanismTooWeak => Self::MechanismTooWeak,
            WaddleSaslCondition::NotAuthorized => Self::NotAuthorized,
            WaddleSaslCondition::TemporaryAuthFailure => Self::TemporaryAuthFailure,
            WaddleSaslCondition::Unknown => Self::Unknown,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WaddleMarkupSpanTypeDto {
    Bold,
    Italic,
    Strikethrough,
    Code,
    CodeBlock,
    Blockquote,
    Link,
}

impl From<WaddleMarkupSpanType> for WaddleMarkupSpanTypeDto {
    fn from(v: WaddleMarkupSpanType) -> Self {
        match v {
            WaddleMarkupSpanType::Bold => Self::Bold,
            WaddleMarkupSpanType::Italic => Self::Italic,
            WaddleMarkupSpanType::Strikethrough => Self::Strikethrough,
            WaddleMarkupSpanType::Code => Self::Code,
            WaddleMarkupSpanType::CodeBlock => Self::CodeBlock,
            WaddleMarkupSpanType::Blockquote => Self::Blockquote,
            WaddleMarkupSpanType::Link => Self::Link,
        }
    }
}

impl From<WaddleMarkupSpanTypeDto> for WaddleMarkupSpanType {
    fn from(v: WaddleMarkupSpanTypeDto) -> Self {
        match v {
            WaddleMarkupSpanTypeDto::Bold => Self::Bold,
            WaddleMarkupSpanTypeDto::Italic => Self::Italic,
            WaddleMarkupSpanTypeDto::Strikethrough => Self::Strikethrough,
            WaddleMarkupSpanTypeDto::Code => Self::Code,
            WaddleMarkupSpanTypeDto::CodeBlock => Self::CodeBlock,
            WaddleMarkupSpanTypeDto::Blockquote => Self::Blockquote,
            WaddleMarkupSpanTypeDto::Link => Self::Link,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct WaddleMarkupSpanDto {
    pub(crate) span_type: WaddleMarkupSpanTypeDto,
    pub(crate) start: u32,
    pub(crate) end: u32,
    #[serde(default)]
    pub(crate) uri: Option<String>,
}

impl From<WaddleMarkupSpan> for WaddleMarkupSpanDto {
    fn from(v: WaddleMarkupSpan) -> Self {
        Self {
            span_type: v.span_type.into(),
            start: v.start,
            end: v.end,
            uri: v.uri,
        }
    }
}

impl From<WaddleMarkupSpanDto> for WaddleMarkupSpan {
    fn from(v: WaddleMarkupSpanDto) -> Self {
        Self {
            span_type: v.span_type.into(),
            start: v.start,
            end: v.end,
            uri: v.uri,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WaddleBroadcastKindDto {
    Everyone,
    Here,
}

impl From<WaddleBroadcastKind> for WaddleBroadcastKindDto {
    fn from(v: WaddleBroadcastKind) -> Self {
        match v {
            WaddleBroadcastKind::Everyone => Self::Everyone,
            WaddleBroadcastKind::Here => Self::Here,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct WaddleBroadcastSpanDto {
    pub(crate) kind: WaddleBroadcastKindDto,
    pub(crate) start: u32,
    pub(crate) end: u32,
}

impl From<WaddleBroadcastSpan> for WaddleBroadcastSpanDto {
    fn from(v: WaddleBroadcastSpan) -> Self {
        Self {
            kind: v.kind.into(),
            start: v.start,
            end: v.end,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum WaddleReferenceTypeDto {
    Mention,
    Data,
    Other { value: String },
}

impl From<WaddleReferenceType> for WaddleReferenceTypeDto {
    fn from(v: WaddleReferenceType) -> Self {
        match v {
            WaddleReferenceType::Mention => Self::Mention,
            WaddleReferenceType::Data => Self::Data,
            WaddleReferenceType::Other { value } => Self::Other { value },
        }
    }
}

impl From<WaddleReferenceTypeDto> for WaddleReferenceType {
    fn from(v: WaddleReferenceTypeDto) -> Self {
        match v {
            WaddleReferenceTypeDto::Mention => Self::Mention,
            WaddleReferenceTypeDto::Data => Self::Data,
            WaddleReferenceTypeDto::Other { value } => Self::Other { value },
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct WaddleReferenceDto {
    pub(crate) ref_type: WaddleReferenceTypeDto,
    pub(crate) uri: String,
    pub(crate) begin: u32,
    pub(crate) end: u32,
    #[serde(default)]
    pub(crate) anchor: Option<String>,
}

impl From<WaddleReference> for WaddleReferenceDto {
    fn from(v: WaddleReference) -> Self {
        Self {
            ref_type: v.ref_type.into(),
            uri: v.uri,
            begin: v.begin,
            end: v.end,
            anchor: v.anchor,
        }
    }
}

impl From<WaddleReferenceDto> for WaddleReference {
    fn from(v: WaddleReferenceDto) -> Self {
        Self {
            ref_type: v.ref_type.into(),
            uri: v.uri,
            begin: v.begin,
            end: v.end,
            anchor: v.anchor,
        }
    }
}

// ── Link previews & pins ─────────────────────────────────────────────────────

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct WaddleLinkPreviewImageDto {
    pub(crate) url: String,
    pub(crate) media_type: String,
    pub(crate) width: Option<u32>,
    pub(crate) height: Option<u32>,
    pub(crate) alt: Option<String>,
}

impl From<WaddleLinkPreviewImage> for WaddleLinkPreviewImageDto {
    fn from(v: WaddleLinkPreviewImage) -> Self {
        Self {
            url: v.url,
            media_type: v.media_type,
            width: v.width,
            height: v.height,
            alt: v.alt,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct WaddleLinkPreviewVideoDto {
    pub(crate) url: String,
    pub(crate) media_type: String,
}

impl From<WaddleLinkPreviewVideo> for WaddleLinkPreviewVideoDto {
    fn from(v: WaddleLinkPreviewVideo) -> Self {
        Self {
            url: v.url,
            media_type: v.media_type,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct WaddleLinkPreviewPlayerDto {
    pub(crate) url: String,
    pub(crate) width: Option<u32>,
    pub(crate) height: Option<u32>,
}

impl From<WaddleLinkPreviewPlayer> for WaddleLinkPreviewPlayerDto {
    fn from(v: WaddleLinkPreviewPlayer) -> Self {
        Self {
            url: v.url,
            width: v.width,
            height: v.height,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct WaddleLinkPreviewDto {
    pub(crate) original_url: String,
    pub(crate) normalized_url: Option<String>,
    pub(crate) title: Option<String>,
    pub(crate) description: Option<String>,
    pub(crate) image: Option<WaddleLinkPreviewImageDto>,
    pub(crate) video: Option<WaddleLinkPreviewVideoDto>,
    pub(crate) player_embed: Option<WaddleLinkPreviewPlayerDto>,
    pub(crate) remote_media_unavailable: bool,
}

impl From<WaddleLinkPreview> for WaddleLinkPreviewDto {
    fn from(v: WaddleLinkPreview) -> Self {
        Self {
            original_url: v.original_url,
            normalized_url: v.normalized_url,
            title: v.title,
            description: v.description,
            image: v.image.map(Into::into),
            video: v.video.map(Into::into),
            player_embed: v.player_embed.map(Into::into),
            remote_media_unavailable: v.remote_media_unavailable,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WaddleLinkPreviewLookupStatusDto {
    Ready,
    Unsupported,
    Blocked,
    Failed,
}

impl From<WaddleLinkPreviewLookupStatus> for WaddleLinkPreviewLookupStatusDto {
    fn from(v: WaddleLinkPreviewLookupStatus) -> Self {
        match v {
            WaddleLinkPreviewLookupStatus::Ready => Self::Ready,
            WaddleLinkPreviewLookupStatus::Unsupported => Self::Unsupported,
            WaddleLinkPreviewLookupStatus::Blocked => Self::Blocked,
            WaddleLinkPreviewLookupStatus::Failed => Self::Failed,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct WaddleLinkPreviewLookupPreviewDto {
    pub(crate) token: String,
    pub(crate) original_url: String,
    pub(crate) normalized_url: String,
    pub(crate) expires_at: String,
    pub(crate) title: Option<String>,
    pub(crate) description: Option<String>,
    pub(crate) image: Option<WaddleLinkPreviewImageDto>,
    pub(crate) player_embed: Option<WaddleLinkPreviewPlayerDto>,
}

impl From<WaddleLinkPreviewLookupPreview> for WaddleLinkPreviewLookupPreviewDto {
    fn from(v: WaddleLinkPreviewLookupPreview) -> Self {
        Self {
            token: v.token,
            original_url: v.original_url,
            normalized_url: v.normalized_url,
            expires_at: v.expires_at,
            title: v.title,
            description: v.description,
            image: v.image.map(Into::into),
            player_embed: v.player_embed.map(Into::into),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct WaddleLinkPreviewLookupDto {
    pub(crate) status: WaddleLinkPreviewLookupStatusDto,
    pub(crate) preview: Option<WaddleLinkPreviewLookupPreviewDto>,
}

impl From<WaddleLinkPreviewLookup> for WaddleLinkPreviewLookupDto {
    fn from(v: WaddleLinkPreviewLookup) -> Self {
        Self {
            status: v.status.into(),
            preview: v.preview.map(Into::into),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WaddlePinActionDto {
    Pinned,
    Unpinned,
}

impl From<WaddlePinAction> for WaddlePinActionDto {
    fn from(v: WaddlePinAction) -> Self {
        match v {
            WaddlePinAction::Pinned => Self::Pinned,
            WaddlePinAction::Unpinned => Self::Unpinned,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct WaddlePinPreviewDto {
    pub(crate) author_jid: String,
    pub(crate) author_nick: Option<String>,
    pub(crate) text: String,
    pub(crate) message_timestamp: String,
}

impl From<WaddlePinPreview> for WaddlePinPreviewDto {
    fn from(v: WaddlePinPreview) -> Self {
        Self {
            author_jid: v.author_jid,
            author_nick: v.author_nick,
            text: v.text,
            message_timestamp: v.message_timestamp,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct WaddlePinEventDto {
    pub(crate) action: WaddlePinActionDto,
    pub(crate) target_stanza_id: String,
    pub(crate) by: String,
    pub(crate) reason: Option<String>,
    pub(crate) preview: Option<WaddlePinPreviewDto>,
}

impl From<WaddlePinEvent> for WaddlePinEventDto {
    fn from(v: WaddlePinEvent) -> Self {
        Self {
            action: v.action.into(),
            target_stanza_id: v.target_stanza_id,
            by: v.by,
            reason: v.reason,
            preview: v.preview.map(Into::into),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct WaddlePinEntryDto {
    pub(crate) target_stanza_id: String,
    pub(crate) pinner_jid: String,
    pub(crate) pinned_at: String,
    pub(crate) preview: WaddlePinPreviewDto,
}

impl From<WaddlePinEntry> for WaddlePinEntryDto {
    fn from(v: WaddlePinEntry) -> Self {
        Self {
            target_stanza_id: v.target_stanza_id,
            pinner_jid: v.pinner_jid,
            pinned_at: v.pinned_at,
            preview: v.preview.into(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WaddleCarbonDirectionDto {
    Sent,
    Received,
}

impl From<WaddleCarbonDirection> for WaddleCarbonDirectionDto {
    fn from(v: WaddleCarbonDirection) -> Self {
        match v {
            WaddleCarbonDirection::Sent => Self::Sent,
            WaddleCarbonDirection::Received => Self::Received,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct WaddleMdsDisplayedEntryDto {
    pub(crate) chat_id: String,
    pub(crate) stanza_id: String,
    pub(crate) stanza_id_by: String,
}

impl From<WaddleMdsDisplayedEntry> for WaddleMdsDisplayedEntryDto {
    fn from(v: WaddleMdsDisplayedEntry) -> Self {
        Self {
            chat_id: v.chat_id,
            stanza_id: v.stanza_id,
            stanza_id_by: v.stanza_id_by,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct WaddleInCallReactionDto {
    pub(crate) sid: String,
    pub(crate) emoji: String,
}

impl From<WaddleInCallReaction> for WaddleInCallReactionDto {
    fn from(v: WaddleInCallReaction) -> Self {
        Self {
            sid: v.sid,
            emoji: v.emoji,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct WaddleCallThreadAnchorDto {
    pub(crate) kind: String,
    pub(crate) sid: String,
    pub(crate) media: Vec<String>,
    pub(crate) initiator: String,
    pub(crate) started: String,
}

impl From<WaddleCallThreadAnchor> for WaddleCallThreadAnchorDto {
    fn from(v: WaddleCallThreadAnchor) -> Self {
        Self {
            kind: v.kind,
            sid: v.sid,
            media: v.media,
            initiator: v.initiator,
            started: v.started,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct WaddleCallThreadEndedDto {
    pub(crate) anchor_id: String,
    pub(crate) ended: String,
    pub(crate) duration: String,
}

impl From<WaddleCallThreadEnded> for WaddleCallThreadEndedDto {
    fn from(v: WaddleCallThreadEnded) -> Self {
        Self {
            anchor_id: v.anchor_id,
            ended: v.ended,
            duration: v.duration,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WaddleSafetyCategoryDto {
    IsQuestion,
    HateSpeech,
    Explicit,
    Harassment,
    Violence,
    SelfHarm,
    Spam,
    Scam,
}

impl From<WaddleSafetyCategory> for WaddleSafetyCategoryDto {
    fn from(v: WaddleSafetyCategory) -> Self {
        match v {
            WaddleSafetyCategory::IsQuestion => Self::IsQuestion,
            WaddleSafetyCategory::HateSpeech => Self::HateSpeech,
            WaddleSafetyCategory::Explicit => Self::Explicit,
            WaddleSafetyCategory::Harassment => Self::Harassment,
            WaddleSafetyCategory::Violence => Self::Violence,
            WaddleSafetyCategory::SelfHarm => Self::SelfHarm,
            WaddleSafetyCategory::Spam => Self::Spam,
            WaddleSafetyCategory::Scam => Self::Scam,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct WaddleSafetyScoreDto {
    pub(crate) category: WaddleSafetyCategoryDto,
    pub(crate) probability: f64,
    pub(crate) taxonomy_version: String,
}

impl From<WaddleSafetyScore> for WaddleSafetyScoreDto {
    fn from(v: WaddleSafetyScore) -> Self {
        Self {
            category: v.category.into(),
            probability: v.probability,
            taxonomy_version: v.taxonomy_version,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct WaddleSafetyScoresDto {
    pub(crate) model_version: String,
    pub(crate) scores: Vec<WaddleSafetyScoreDto>,
}

impl From<WaddleSafetyScores> for WaddleSafetyScoresDto {
    fn from(v: WaddleSafetyScores) -> Self {
        Self {
            model_version: v.model_version,
            scores: v.scores.into_iter().map(Into::into).collect(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct WaddleSafetyScoresFasteningDto {
    pub(crate) target_origin_id: String,
    pub(crate) target_stanza_id: String,
    pub(crate) target_stanza_by: String,
    pub(crate) source_revision_id: String,
    pub(crate) scores: WaddleSafetyScoresDto,
}

impl From<WaddleSafetyScoresFastening> for WaddleSafetyScoresFasteningDto {
    fn from(v: WaddleSafetyScoresFastening) -> Self {
        Self {
            target_origin_id: v.target_origin_id,
            target_stanza_id: v.target_stanza_id,
            target_stanza_by: v.target_stanza_by,
            source_revision_id: v.source_revision_id,
            scores: v.scores.into(),
        }
    }
}

// ── Stickers & shared files ──────────────────────────────────────────────────

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct WaddleStickerHashDto {
    pub(crate) algo: String,
    pub(crate) value_b64: String,
}

impl From<WaddleStickerHash> for WaddleStickerHashDto {
    fn from(v: WaddleStickerHash) -> Self {
        Self {
            algo: v.algo,
            value_b64: v.value_b64,
        }
    }
}

impl From<WaddleStickerHashDto> for WaddleStickerHash {
    fn from(v: WaddleStickerHashDto) -> Self {
        Self {
            algo: v.algo,
            value_b64: v.value_b64,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct WaddlePackStickerDto {
    pub(crate) desc: String,
    #[serde(default)]
    pub(crate) media_type: Option<String>,
    #[serde(default)]
    pub(crate) size: Option<u64>,
    #[serde(default)]
    pub(crate) width: Option<u32>,
    #[serde(default)]
    pub(crate) height: Option<u32>,
    #[serde(default)]
    pub(crate) hashes: Vec<WaddleStickerHashDto>,
    #[serde(default)]
    pub(crate) sources: Vec<String>,
    #[serde(default)]
    pub(crate) suggests: Vec<String>,
}

impl From<WaddlePackSticker> for WaddlePackStickerDto {
    fn from(v: WaddlePackSticker) -> Self {
        Self {
            desc: v.desc,
            media_type: v.media_type,
            size: v.size,
            width: v.width,
            height: v.height,
            hashes: v.hashes.into_iter().map(Into::into).collect(),
            sources: v.sources,
            suggests: v.suggests,
        }
    }
}

impl From<WaddlePackStickerDto> for WaddlePackSticker {
    fn from(v: WaddlePackStickerDto) -> Self {
        Self {
            desc: v.desc,
            media_type: v.media_type,
            size: v.size,
            width: v.width,
            height: v.height,
            hashes: v.hashes.into_iter().map(Into::into).collect(),
            sources: v.sources,
            suggests: v.suggests,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct WaddleStickerPackDto {
    #[serde(default)]
    pub(crate) id: String,
    #[serde(default)]
    pub(crate) name: Option<String>,
    #[serde(default)]
    pub(crate) summary: Option<String>,
    #[serde(default)]
    pub(crate) restricted: bool,
    #[serde(default)]
    pub(crate) stickers: Vec<WaddlePackStickerDto>,
}

impl From<WaddleStickerPack> for WaddleStickerPackDto {
    fn from(v: WaddleStickerPack) -> Self {
        Self {
            id: v.id,
            name: v.name,
            summary: v.summary,
            restricted: v.restricted,
            stickers: v.stickers.into_iter().map(Into::into).collect(),
        }
    }
}

impl From<WaddleStickerPackDto> for WaddleStickerPack {
    fn from(v: WaddleStickerPackDto) -> Self {
        Self {
            id: v.id,
            name: v.name,
            summary: v.summary,
            restricted: v.restricted,
            stickers: v.stickers.into_iter().map(Into::into).collect(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct WaddleStickerRefDto {
    pub(crate) pack_id: String,
    #[serde(default)]
    pub(crate) pack_jid: Option<String>,
    #[serde(default)]
    pub(crate) pack_node: Option<String>,
}

impl From<WaddleStickerRef> for WaddleStickerRefDto {
    fn from(v: WaddleStickerRef) -> Self {
        Self {
            pack_id: v.pack_id,
            pack_jid: v.pack_jid,
            pack_node: v.pack_node,
        }
    }
}

impl From<WaddleStickerRefDto> for WaddleStickerRef {
    fn from(v: WaddleStickerRefDto) -> Self {
        Self {
            pack_id: v.pack_id,
            pack_jid: v.pack_jid,
            pack_node: v.pack_node,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct WaddleEncryptedFileHashDto {
    pub(crate) algo: String,
    pub(crate) value_b64: String,
}

impl From<WaddleEncryptedFileHash> for WaddleEncryptedFileHashDto {
    fn from(v: WaddleEncryptedFileHash) -> Self {
        Self {
            algo: v.algo,
            value_b64: v.value_b64,
        }
    }
}

impl From<WaddleEncryptedFileHashDto> for WaddleEncryptedFileHash {
    fn from(v: WaddleEncryptedFileHashDto) -> Self {
        Self {
            algo: v.algo,
            value_b64: v.value_b64,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct WaddleEncryptedFileDto {
    pub(crate) cipher: String,
    pub(crate) key_b64: String,
    pub(crate) iv_b64: String,
    #[serde(default)]
    pub(crate) hashes: Vec<WaddleEncryptedFileHashDto>,
    pub(crate) sources: Vec<String>,
}

impl From<WaddleEncryptedFile> for WaddleEncryptedFileDto {
    fn from(v: WaddleEncryptedFile) -> Self {
        Self {
            cipher: v.cipher,
            key_b64: v.key_b64,
            iv_b64: v.iv_b64,
            hashes: v.hashes.into_iter().map(Into::into).collect(),
            sources: v.sources,
        }
    }
}

impl From<WaddleEncryptedFileDto> for WaddleEncryptedFile {
    fn from(v: WaddleEncryptedFileDto) -> Self {
        Self {
            cipher: v.cipher,
            key_b64: v.key_b64,
            iv_b64: v.iv_b64,
            hashes: v.hashes.into_iter().map(Into::into).collect(),
            sources: v.sources,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct WaddleSharedFileDto {
    pub(crate) url: String,
    #[serde(default)]
    pub(crate) name: Option<String>,
    #[serde(default)]
    pub(crate) media_type: Option<String>,
    #[serde(default)]
    pub(crate) size: Option<u64>,
    #[serde(default)]
    pub(crate) width: Option<u32>,
    #[serde(default)]
    pub(crate) height: Option<u32>,
    #[serde(default)]
    pub(crate) desc: Option<String>,
    #[serde(default)]
    pub(crate) hashes: Vec<WaddleStickerHashDto>,
    pub(crate) disposition: String,
    #[serde(default)]
    pub(crate) encrypted: Option<WaddleEncryptedFileDto>,
}

impl From<WaddleSharedFile> for WaddleSharedFileDto {
    fn from(v: WaddleSharedFile) -> Self {
        Self {
            url: v.url,
            name: v.name,
            media_type: v.media_type,
            size: v.size,
            width: v.width,
            height: v.height,
            desc: v.desc,
            hashes: v.hashes.into_iter().map(Into::into).collect(),
            disposition: v.disposition,
            encrypted: v.encrypted.map(Into::into),
        }
    }
}

impl From<WaddleSharedFileDto> for WaddleSharedFile {
    fn from(v: WaddleSharedFileDto) -> Self {
        Self {
            url: v.url,
            name: v.name,
            media_type: v.media_type,
            size: v.size,
            width: v.width,
            height: v.height,
            desc: v.desc,
            hashes: v.hashes.into_iter().map(Into::into).collect(),
            disposition: v.disposition,
            encrypted: v.encrypted.map(Into::into),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct WaddleUploadHeaderDto {
    pub(crate) name: String,
    pub(crate) value: String,
}

impl From<WaddleUploadHeader> for WaddleUploadHeaderDto {
    fn from(v: WaddleUploadHeader) -> Self {
        Self {
            name: v.name,
            value: v.value,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct WaddleUploadSlotDto {
    pub(crate) put_url: String,
    pub(crate) get_url: String,
    pub(crate) put_headers: Vec<WaddleUploadHeaderDto>,
}

impl From<WaddleUploadSlot> for WaddleUploadSlotDto {
    fn from(v: WaddleUploadSlot) -> Self {
        Self {
            put_url: v.put_url,
            get_url: v.get_url,
            put_headers: v.put_headers.into_iter().map(Into::into).collect(),
        }
    }
}

// ── Outbound messaging options ───────────────────────────────────────────────

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct WaddleReplyTargetDto {
    pub(crate) author_jid: String,
    pub(crate) message_id: String,
}

impl From<WaddleReplyTargetDto> for WaddleReplyTarget {
    fn from(v: WaddleReplyTargetDto) -> Self {
        Self {
            author_jid: v.author_jid,
            message_id: v.message_id,
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct WaddleFallbackRangeDto {
    pub(crate) start: u32,
    pub(crate) end: u32,
}

impl From<WaddleFallbackRangeDto> for WaddleFallbackRange {
    fn from(v: WaddleFallbackRangeDto) -> Self {
        Self {
            start: v.start,
            end: v.end,
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct WaddleThreadTargetDto {
    pub(crate) id: String,
    #[serde(default)]
    pub(crate) parent: Option<String>,
}

impl From<WaddleThreadTargetDto> for WaddleThreadTarget {
    fn from(v: WaddleThreadTargetDto) -> Self {
        Self {
            id: v.id,
            parent: v.parent,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub(crate) struct WaddleMentionTargetDto {
    pub(crate) label: String,
    pub(crate) jid: String,
    #[serde(default)]
    pub(crate) display_name: Option<String>,
}

impl From<WaddleMentionTargetDto> for WaddleMentionTarget {
    fn from(v: WaddleMentionTargetDto) -> Self {
        Self {
            label: v.label,
            jid: v.jid,
            display_name: v.display_name,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub(crate) struct WaddleMentionDirectoryDto {
    pub(crate) targets: Vec<WaddleMentionTargetDto>,
    pub(crate) broadcasts: bool,
}

impl From<WaddleMentionDirectoryDto> for WaddleMentionDirectory {
    fn from(v: WaddleMentionDirectoryDto) -> Self {
        Self {
            targets: v.targets.into_iter().map(Into::into).collect(),
            broadcasts: v.broadcasts,
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct WaddleSendOptionsDto {
    pub(crate) stanza_id: Option<String>,
    pub(crate) subject: Option<String>,
    pub(crate) reply: Option<WaddleReplyTargetDto>,
    pub(crate) fallback: Option<WaddleFallbackRangeDto>,
    pub(crate) thread: Option<WaddleThreadTargetDto>,
    pub(crate) markup_spans: Vec<WaddleMarkupSpanDto>,
    pub(crate) references: Vec<WaddleReferenceDto>,
    pub(crate) shared_files: Vec<WaddleSharedFileDto>,
    pub(crate) link_preview_token: Option<String>,
    pub(crate) request_displayed_marker: bool,
    pub(crate) chat_state_active: bool,
    pub(crate) muc_pm: bool,
    pub(crate) sticker: Option<WaddleStickerRefDto>,
    pub(crate) mention_directory: Option<WaddleMentionDirectoryDto>,
}

impl From<WaddleSendOptionsDto> for WaddleSendOptions {
    fn from(v: WaddleSendOptionsDto) -> Self {
        Self {
            stanza_id: v.stanza_id,
            subject: v.subject,
            reply: v.reply.map(Into::into),
            fallback: v.fallback.map(Into::into),
            thread: v.thread.map(Into::into),
            markup_spans: v.markup_spans.into_iter().map(Into::into).collect(),
            references: v.references.into_iter().map(Into::into).collect(),
            shared_files: v.shared_files.into_iter().map(Into::into).collect(),
            link_preview_token: v.link_preview_token,
            request_displayed_marker: v.request_displayed_marker,
            chat_state_active: v.chat_state_active,
            muc_pm: v.muc_pm,
            sticker: v.sticker.map(Into::into),
            mention_directory: v.mention_directory.map(Into::into),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum WaddleSendMessageOutcomeDto {
    Sent { stanza_id: String },
    NotConnected,
    InvalidRecipient,
    InvalidOptions,
    StanzaError,
    TransportError,
    Error,
}

impl From<WaddleSendMessageOutcome> for WaddleSendMessageOutcomeDto {
    fn from(v: WaddleSendMessageOutcome) -> Self {
        match v {
            WaddleSendMessageOutcome::Sent { stanza_id } => Self::Sent { stanza_id },
            WaddleSendMessageOutcome::NotConnected => Self::NotConnected,
            WaddleSendMessageOutcome::InvalidRecipient => Self::InvalidRecipient,
            WaddleSendMessageOutcome::InvalidOptions => Self::InvalidOptions,
            WaddleSendMessageOutcome::StanzaError => Self::StanzaError,
            WaddleSendMessageOutcome::TransportError => Self::TransportError,
            WaddleSendMessageOutcome::Error => Self::Error,
        }
    }
}

// ── Calls & extdisco ─────────────────────────────────────────────────────────

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct WaddleCallMediaDto {
    pub(crate) audio: bool,
    pub(crate) video: bool,
}

impl From<WaddleCallMedia> for WaddleCallMediaDto {
    fn from(v: WaddleCallMedia) -> Self {
        Self {
            audio: v.audio,
            video: v.video,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct WaddleLiveKitJoinDto {
    pub(crate) url: String,
    pub(crate) room: String,
    pub(crate) identity: String,
    pub(crate) token: String,
}

impl From<WaddleLiveKitJoin> for WaddleLiveKitJoinDto {
    fn from(v: WaddleLiveKitJoin) -> Self {
        Self {
            url: v.url,
            room: v.room,
            identity: v.identity,
            token: v.token,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WaddleJingleReasonDto {
    AlternativeSession,
    Busy,
    Cancel,
    ConnectivityError,
    Decline,
    Expired,
    FailedApplication,
    FailedTransport,
    GeneralError,
    Gone,
    IncompatibleParameters,
    MediaError,
    SecurityError,
    Success,
    Timeout,
    UnsupportedApplications,
    UnsupportedTransports,
}

impl From<WaddleJingleReason> for WaddleJingleReasonDto {
    fn from(v: WaddleJingleReason) -> Self {
        match v {
            WaddleJingleReason::AlternativeSession => Self::AlternativeSession,
            WaddleJingleReason::Busy => Self::Busy,
            WaddleJingleReason::Cancel => Self::Cancel,
            WaddleJingleReason::ConnectivityError => Self::ConnectivityError,
            WaddleJingleReason::Decline => Self::Decline,
            WaddleJingleReason::Expired => Self::Expired,
            WaddleJingleReason::FailedApplication => Self::FailedApplication,
            WaddleJingleReason::FailedTransport => Self::FailedTransport,
            WaddleJingleReason::GeneralError => Self::GeneralError,
            WaddleJingleReason::Gone => Self::Gone,
            WaddleJingleReason::IncompatibleParameters => Self::IncompatibleParameters,
            WaddleJingleReason::MediaError => Self::MediaError,
            WaddleJingleReason::SecurityError => Self::SecurityError,
            WaddleJingleReason::Success => Self::Success,
            WaddleJingleReason::Timeout => Self::Timeout,
            WaddleJingleReason::UnsupportedApplications => Self::UnsupportedApplications,
            WaddleJingleReason::UnsupportedTransports => Self::UnsupportedTransports,
        }
    }
}

impl From<WaddleJingleReasonDto> for WaddleJingleReason {
    fn from(v: WaddleJingleReasonDto) -> Self {
        match v {
            WaddleJingleReasonDto::AlternativeSession => Self::AlternativeSession,
            WaddleJingleReasonDto::Busy => Self::Busy,
            WaddleJingleReasonDto::Cancel => Self::Cancel,
            WaddleJingleReasonDto::ConnectivityError => Self::ConnectivityError,
            WaddleJingleReasonDto::Decline => Self::Decline,
            WaddleJingleReasonDto::Expired => Self::Expired,
            WaddleJingleReasonDto::FailedApplication => Self::FailedApplication,
            WaddleJingleReasonDto::FailedTransport => Self::FailedTransport,
            WaddleJingleReasonDto::GeneralError => Self::GeneralError,
            WaddleJingleReasonDto::Gone => Self::Gone,
            WaddleJingleReasonDto::IncompatibleParameters => Self::IncompatibleParameters,
            WaddleJingleReasonDto::MediaError => Self::MediaError,
            WaddleJingleReasonDto::SecurityError => Self::SecurityError,
            WaddleJingleReasonDto::Success => Self::Success,
            WaddleJingleReasonDto::Timeout => Self::Timeout,
            WaddleJingleReasonDto::UnsupportedApplications => Self::UnsupportedApplications,
            WaddleJingleReasonDto::UnsupportedTransports => Self::UnsupportedTransports,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum WaddleCallEventKindDto {
    Propose {
        media: WaddleCallMediaDto,
    },
    Ringing,
    Proceed,
    Reject {
        reason: Option<WaddleJingleReasonDto>,
        tie_break: bool,
    },
    Retract {
        reason: Option<WaddleJingleReasonDto>,
        tie_break: bool,
    },
    Finish {
        reason: Option<WaddleJingleReasonDto>,
        migrated_to: Option<String>,
    },
    SessionInitiate {
        join: WaddleLiveKitJoinDto,
        media: WaddleCallMediaDto,
    },
    SessionAccept {
        join: WaddleLiveKitJoinDto,
        media: WaddleCallMediaDto,
    },
    SessionTerminate {
        reason: Option<WaddleJingleReasonDto>,
    },
}

impl From<WaddleCallEventKind> for WaddleCallEventKindDto {
    fn from(v: WaddleCallEventKind) -> Self {
        match v {
            WaddleCallEventKind::Propose { media } => Self::Propose {
                media: media.into(),
            },
            WaddleCallEventKind::Ringing => Self::Ringing,
            WaddleCallEventKind::Proceed => Self::Proceed,
            WaddleCallEventKind::Reject { reason, tie_break } => Self::Reject {
                reason: reason.map(Into::into),
                tie_break,
            },
            WaddleCallEventKind::Retract { reason, tie_break } => Self::Retract {
                reason: reason.map(Into::into),
                tie_break,
            },
            WaddleCallEventKind::Finish {
                reason,
                migrated_to,
            } => Self::Finish {
                reason: reason.map(Into::into),
                migrated_to,
            },
            WaddleCallEventKind::SessionInitiate { join, media } => Self::SessionInitiate {
                join: join.into(),
                media: media.into(),
            },
            WaddleCallEventKind::SessionAccept { join, media } => Self::SessionAccept {
                join: join.into(),
                media: media.into(),
            },
            WaddleCallEventKind::SessionTerminate { reason } => Self::SessionTerminate {
                reason: reason.map(Into::into),
            },
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct WaddleCallEventDto {
    pub(crate) from: String,
    pub(crate) to: Option<String>,
    pub(crate) sid: String,
    pub(crate) kind: WaddleCallEventKindDto,
}

impl From<WaddleCallEvent> for WaddleCallEventDto {
    fn from(v: WaddleCallEvent) -> Self {
        Self {
            from: v.from,
            to: v.to,
            sid: v.sid,
            kind: v.kind.into(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WaddleCallSessionTerminateOutcomeDto {
    Ok,
    Orphaned,
    Error,
}

impl From<WaddleCallSessionTerminateOutcome> for WaddleCallSessionTerminateOutcomeDto {
    fn from(v: WaddleCallSessionTerminateOutcome) -> Self {
        match v {
            WaddleCallSessionTerminateOutcome::Ok => Self::Ok,
            WaddleCallSessionTerminateOutcome::Orphaned => Self::Orphaned,
            WaddleCallSessionTerminateOutcome::Error => Self::Error,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WaddleExternalServiceTypeDto {
    Stun,
    Turn,
    Turns,
}

impl From<WaddleExternalServiceType> for WaddleExternalServiceTypeDto {
    fn from(v: WaddleExternalServiceType) -> Self {
        match v {
            WaddleExternalServiceType::Stun => Self::Stun,
            WaddleExternalServiceType::Turn => Self::Turn,
            WaddleExternalServiceType::Turns => Self::Turns,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WaddleExternalServiceTransportDto {
    Udp,
    Tcp,
}

impl From<WaddleExternalServiceTransport> for WaddleExternalServiceTransportDto {
    fn from(v: WaddleExternalServiceTransport) -> Self {
        match v {
            WaddleExternalServiceTransport::Udp => Self::Udp,
            WaddleExternalServiceTransport::Tcp => Self::Tcp,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct WaddleExternalServiceDto {
    pub(crate) service_type: WaddleExternalServiceTypeDto,
    pub(crate) host: String,
    pub(crate) port: Option<u16>,
    pub(crate) transport: Option<WaddleExternalServiceTransportDto>,
    pub(crate) username: Option<String>,
    pub(crate) password: Option<String>,
    pub(crate) expires: Option<String>,
    pub(crate) restricted: bool,
}

impl From<WaddleExternalService> for WaddleExternalServiceDto {
    fn from(v: WaddleExternalService) -> Self {
        Self {
            service_type: v.service_type.into(),
            host: v.host,
            port: v.port,
            transport: v.transport.map(Into::into),
            username: v.username,
            password: v.password,
            expires: v.expires,
            restricted: v.restricted,
        }
    }
}

// ── Push notifications ───────────────────────────────────────────────────────

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum WaddlePushVapidLookupDto {
    Advertised { public_key: String, kid: String },
    NotAdvertised,
    Failed,
}

impl From<WaddlePushVapidLookup> for WaddlePushVapidLookupDto {
    fn from(v: WaddlePushVapidLookup) -> Self {
        match v {
            WaddlePushVapidLookup::Advertised { public_key, kid } => {
                Self::Advertised { public_key, kid }
            }
            WaddlePushVapidLookup::NotAdvertised => Self::NotAdvertised,
            WaddlePushVapidLookup::Failed => Self::Failed,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct WaddleRegisterDeviceResultDto {
    pub(crate) node: String,
    pub(crate) device_id: String,
}

impl From<WaddleRegisterDeviceResult> for WaddleRegisterDeviceResultDto {
    fn from(v: WaddleRegisterDeviceResult) -> Self {
        Self {
            node: v.node,
            device_id: v.device_id,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WaddlePushEnvironmentDto {
    Production,
    Sandbox,
}

impl From<WaddlePushEnvironmentDto> for WaddlePushEnvironment {
    fn from(v: WaddlePushEnvironmentDto) -> Self {
        match v {
            WaddlePushEnvironmentDto::Production => Self::Production,
            WaddlePushEnvironmentDto::Sandbox => Self::Sandbox,
        }
    }
}

#[derive(Clone, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum WaddlePushDeviceCredentialsDto {
    WebPush {
        endpoint: String,
        p256dh: String,
        auth: String,
    },
    Apns {
        device_token: String,
    },
    Fcm {
        registration_token: String,
        p256dh: String,
        auth: String,
    },
}

impl From<WaddlePushDeviceCredentialsDto> for WaddlePushDeviceCredentials {
    fn from(v: WaddlePushDeviceCredentialsDto) -> Self {
        match v {
            WaddlePushDeviceCredentialsDto::WebPush {
                endpoint,
                p256dh,
                auth,
            } => Self::WebPush {
                endpoint,
                p256dh,
                auth,
            },
            WaddlePushDeviceCredentialsDto::Apns { device_token } => Self::Apns { device_token },
            WaddlePushDeviceCredentialsDto::Fcm {
                registration_token,
                p256dh,
                auth,
            } => Self::Fcm {
                registration_token,
                p256dh,
                auth,
            },
        }
    }
}

// ── Extension commands ───────────────────────────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WaddleExtensionCommandScopeDto {
    Global,
    Channel,
}

impl From<WaddleExtensionCommandScope> for WaddleExtensionCommandScopeDto {
    fn from(v: WaddleExtensionCommandScope) -> Self {
        match v {
            WaddleExtensionCommandScope::Global => Self::Global,
            WaddleExtensionCommandScope::Channel => Self::Channel,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct WaddleExtensionCommandDto {
    pub(crate) service_jid: String,
    pub(crate) node: String,
    pub(crate) name: String,
    pub(crate) scope: WaddleExtensionCommandScopeDto,
    pub(crate) composer_prefix: Option<String>,
    pub(crate) inline_field: Option<String>,
    pub(crate) composer_execute: bool,
}

impl From<WaddleExtensionCommand> for WaddleExtensionCommandDto {
    fn from(v: WaddleExtensionCommand) -> Self {
        Self {
            service_jid: v.service_jid,
            node: v.node,
            name: v.name,
            scope: v.scope.into(),
            composer_prefix: v.composer_prefix,
            inline_field: v.inline_field,
            composer_execute: v.composer_execute,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WaddleAdhocActionDto {
    Execute,
    Cancel,
    Next,
    Prev,
    Complete,
}

impl From<WaddleAdhocAction> for WaddleAdhocActionDto {
    fn from(v: WaddleAdhocAction) -> Self {
        match v {
            WaddleAdhocAction::Execute => Self::Execute,
            WaddleAdhocAction::Cancel => Self::Cancel,
            WaddleAdhocAction::Next => Self::Next,
            WaddleAdhocAction::Prev => Self::Prev,
            WaddleAdhocAction::Complete => Self::Complete,
        }
    }
}

impl From<WaddleAdhocActionDto> for WaddleAdhocAction {
    fn from(v: WaddleAdhocActionDto) -> Self {
        match v {
            WaddleAdhocActionDto::Execute => Self::Execute,
            WaddleAdhocActionDto::Cancel => Self::Cancel,
            WaddleAdhocActionDto::Next => Self::Next,
            WaddleAdhocActionDto::Prev => Self::Prev,
            WaddleAdhocActionDto::Complete => Self::Complete,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WaddleAdhocStatusDto {
    Executing,
    Completed,
    Canceled,
}

impl From<WaddleAdhocStatus> for WaddleAdhocStatusDto {
    fn from(v: WaddleAdhocStatus) -> Self {
        match v {
            WaddleAdhocStatus::Executing => Self::Executing,
            WaddleAdhocStatus::Completed => Self::Completed,
            WaddleAdhocStatus::Canceled => Self::Canceled,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WaddleExtensionFieldTypeDto {
    Boolean,
    Fixed,
    Hidden,
    JidMulti,
    JidSingle,
    ListMulti,
    ListSingle,
    TextMulti,
    TextPrivate,
    TextSingle,
}

impl From<WaddleExtensionFieldType> for WaddleExtensionFieldTypeDto {
    fn from(v: WaddleExtensionFieldType) -> Self {
        match v {
            WaddleExtensionFieldType::Boolean => Self::Boolean,
            WaddleExtensionFieldType::Fixed => Self::Fixed,
            WaddleExtensionFieldType::Hidden => Self::Hidden,
            WaddleExtensionFieldType::JidMulti => Self::JidMulti,
            WaddleExtensionFieldType::JidSingle => Self::JidSingle,
            WaddleExtensionFieldType::ListMulti => Self::ListMulti,
            WaddleExtensionFieldType::ListSingle => Self::ListSingle,
            WaddleExtensionFieldType::TextMulti => Self::TextMulti,
            WaddleExtensionFieldType::TextPrivate => Self::TextPrivate,
            WaddleExtensionFieldType::TextSingle => Self::TextSingle,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct WaddleExtensionFieldOptionDto {
    pub(crate) label: Option<String>,
    pub(crate) value: String,
}

impl From<WaddleExtensionFieldOption> for WaddleExtensionFieldOptionDto {
    fn from(v: WaddleExtensionFieldOption) -> Self {
        Self {
            label: v.label,
            value: v.value,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct WaddleExtensionCommandFormFieldDto {
    #[serde(rename = "name", alias = "var")]
    pub(crate) var: String,
    pub(crate) label: Option<String>,
    pub(crate) field_type: WaddleExtensionFieldTypeDto,
    pub(crate) required: bool,
    pub(crate) blocked: bool,
    pub(crate) options: Vec<WaddleExtensionFieldOptionDto>,
    pub(crate) values: Vec<String>,
}

impl From<WaddleExtensionCommandFormField> for WaddleExtensionCommandFormFieldDto {
    fn from(v: WaddleExtensionCommandFormField) -> Self {
        Self {
            var: v.var,
            label: v.label,
            field_type: v.field_type.into(),
            required: v.required,
            blocked: v.blocked,
            options: v.options.into_iter().map(Into::into).collect(),
            values: v.values,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct WaddleExtensionCommandFormDto {
    pub(crate) title: Option<String>,
    pub(crate) instructions: Option<String>,
    pub(crate) fields: Vec<WaddleExtensionCommandFormFieldDto>,
}

impl From<WaddleExtensionCommandForm> for WaddleExtensionCommandFormDto {
    fn from(v: WaddleExtensionCommandForm) -> Self {
        Self {
            title: v.title,
            instructions: v.instructions,
            fields: v.fields.into_iter().map(Into::into).collect(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WaddleExtensionNoteTypeDto {
    Info,
    Warn,
    Error,
}

impl From<WaddleExtensionNoteType> for WaddleExtensionNoteTypeDto {
    fn from(v: WaddleExtensionNoteType) -> Self {
        match v {
            WaddleExtensionNoteType::Info => Self::Info,
            WaddleExtensionNoteType::Warn => Self::Warn,
            WaddleExtensionNoteType::Error => Self::Error,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct WaddleExtensionCommandNoteDto {
    pub(crate) note_type: WaddleExtensionNoteTypeDto,
    pub(crate) value: String,
}

impl From<WaddleExtensionCommandNote> for WaddleExtensionCommandNoteDto {
    fn from(v: WaddleExtensionCommandNote) -> Self {
        Self {
            note_type: v.note_type.into(),
            value: v.value,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct WaddleExtensionCommandResultDto {
    pub(crate) status: WaddleAdhocStatusDto,
    pub(crate) session_id: Option<String>,
    pub(crate) actions: Vec<WaddleAdhocActionDto>,
    pub(crate) form: Option<WaddleExtensionCommandFormDto>,
    pub(crate) notes: Vec<WaddleExtensionCommandNoteDto>,
}

impl From<WaddleExtensionCommandResult> for WaddleExtensionCommandResultDto {
    fn from(v: WaddleExtensionCommandResult) -> Self {
        Self {
            status: v.status.into(),
            session_id: v.session_id,
            actions: v.actions.into_iter().map(Into::into).collect(),
            form: v.form.map(Into::into),
            notes: v.notes.into_iter().map(Into::into).collect(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub(crate) struct WaddleExtensionFormFieldDto {
    #[serde(rename = "name", alias = "var")]
    pub(crate) var: String,
    #[serde(default)]
    pub(crate) values: Vec<String>,
}

impl From<WaddleExtensionFormFieldDto> for WaddleExtensionFormField {
    fn from(v: WaddleExtensionFormFieldDto) -> Self {
        Self {
            var: v.var,
            values: v.values,
        }
    }
}

// ── Messages, MAM & Presence ─────────────────────────────────────────────────

#[derive(Clone, Debug, Serialize)]
pub(crate) struct WaddleMessageDto {
    pub(crate) id: Option<String>,
    pub(crate) from: Option<String>,
    pub(crate) to: Option<String>,
    pub(crate) body: Option<String>,
    pub(crate) subject: Option<String>,
    pub(crate) message_type: String,
    pub(crate) timestamp: Option<String>,
    pub(crate) stanza_id: Option<String>,
    pub(crate) stanza_id_by: Option<String>,
    pub(crate) stanza_ids: Vec<WaddleStanzaIdDto>,
    pub(crate) origin_id: Option<String>,
    pub(crate) replaces_id: Option<String>,
    pub(crate) retracts_id: Option<String>,
    pub(crate) retraction_id: Option<String>,
    pub(crate) is_retracted: bool,
    pub(crate) moderation_target_id: Option<String>,
    pub(crate) moderated_by: Option<String>,
    pub(crate) moderation_reason: Option<String>,
    pub(crate) reaction_target_id: Option<String>,
    pub(crate) reaction_emojis: Vec<String>,
    pub(crate) chat_state: Option<WaddleChatStateDto>,
    pub(crate) displayed_marker_requested: bool,
    pub(crate) displayed_marker_id: Option<String>,
    pub(crate) is_muc: bool,
    pub(crate) muc_user: bool,
    pub(crate) muc_status_codes: Vec<u16>,
    pub(crate) thread: Option<String>,
    pub(crate) parent_thread_id: Option<String>,
    pub(crate) markup_spans: Vec<WaddleMarkupSpanDto>,
    pub(crate) broadcast_mention: Option<String>,
    pub(crate) broadcast_spans: Vec<WaddleBroadcastSpanDto>,
    pub(crate) mention_uris: Vec<String>,
    pub(crate) references: Vec<WaddleReferenceDto>,
    pub(crate) forum_post_kind: Option<WaddleForumPostKindDto>,
    pub(crate) forum_title: Option<String>,
    pub(crate) is_sticker: bool,
    pub(crate) sticker_pack: Option<WaddleStickerRefDto>,
    pub(crate) link_previews: Vec<WaddleLinkPreviewDto>,
    pub(crate) pin_event: Option<WaddlePinEventDto>,
    pub(crate) call_thread_ended: Option<WaddleCallThreadEndedDto>,
    pub(crate) safety_scores: Option<WaddleSafetyScoresFasteningDto>,
    pub(crate) carbon: Option<WaddleCarbonDirectionDto>,
    pub(crate) reply_to_id: Option<String>,
    pub(crate) reply_to_sender: Option<String>,
    pub(crate) reply_fallback_start: Option<u32>,
    pub(crate) reply_fallback_end: Option<u32>,
    pub(crate) call_thread: Option<WaddleCallThreadAnchorDto>,
    pub(crate) shared_files: Vec<WaddleSharedFileDto>,
    pub(crate) mds_displayed: Option<Vec<WaddleMdsDisplayedEntryDto>>,
    pub(crate) in_call_reaction: Option<WaddleInCallReactionDto>,
    pub(crate) sender_display_name: Option<String>,
}

impl From<WaddleMessage> for WaddleMessageDto {
    fn from(v: WaddleMessage) -> Self {
        Self {
            id: v.id,
            from: v.from,
            to: v.to,
            body: v.body,
            subject: v.subject,
            message_type: v.message_type,
            timestamp: v.timestamp,
            stanza_id: v.stanza_id,
            stanza_id_by: v.stanza_id_by,
            stanza_ids: v.stanza_ids.into_iter().map(Into::into).collect(),
            origin_id: v.origin_id,
            replaces_id: v.replaces_id,
            retracts_id: v.retracts_id,
            retraction_id: v.retraction_id,
            is_retracted: v.is_retracted,
            moderation_target_id: v.moderation_target_id,
            moderated_by: v.moderated_by,
            moderation_reason: v.moderation_reason,
            reaction_target_id: v.reaction_target_id,
            reaction_emojis: v.reaction_emojis,
            chat_state: v.chat_state.map(Into::into),
            displayed_marker_requested: v.displayed_marker_requested,
            displayed_marker_id: v.displayed_marker_id,
            is_muc: v.is_muc,
            muc_user: v.muc_user,
            muc_status_codes: v.muc_status_codes,
            thread: v.thread,
            parent_thread_id: v.parent_thread_id,
            markup_spans: v.markup_spans.into_iter().map(Into::into).collect(),
            broadcast_mention: v.broadcast_mention,
            broadcast_spans: v.broadcast_spans.into_iter().map(Into::into).collect(),
            mention_uris: v.mention_uris,
            references: v.references.into_iter().map(Into::into).collect(),
            forum_post_kind: v.forum_post_kind.map(Into::into),
            forum_title: v.forum_title,
            is_sticker: v.is_sticker,
            sticker_pack: v.sticker_pack.map(Into::into),
            link_previews: v.link_previews.into_iter().map(Into::into).collect(),
            pin_event: v.pin_event.map(Into::into),
            call_thread_ended: v.call_thread_ended.map(Into::into),
            safety_scores: v.safety_scores.map(Into::into),
            carbon: v.carbon.map(Into::into),
            reply_to_id: v.reply_to_id,
            reply_to_sender: v.reply_to_sender,
            reply_fallback_start: v.reply_fallback_start,
            reply_fallback_end: v.reply_fallback_end,
            call_thread: v.call_thread.map(Into::into),
            shared_files: v.shared_files.into_iter().map(Into::into).collect(),
            mds_displayed: v
                .mds_displayed
                .map(|entries| entries.into_iter().map(Into::into).collect()),
            in_call_reaction: v.in_call_reaction.map(Into::into),
            sender_display_name: v.sender_display_name,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct WaddleArchivedMessageDto {
    pub(crate) mam_id: String,
    pub(crate) query_id: Option<String>,
    pub(crate) id: Option<String>,
    pub(crate) stanza_id: Option<String>,
    pub(crate) stanza_id_by: Option<String>,
    pub(crate) stanza_ids: Vec<WaddleStanzaIdDto>,
    pub(crate) origin_id: Option<String>,
    pub(crate) timestamp: Option<String>,
    pub(crate) from: Option<String>,
    pub(crate) to: Option<String>,
    pub(crate) message_type: String,
    pub(crate) body: Option<String>,
    pub(crate) subject: Option<String>,
    pub(crate) replaces_id: Option<String>,
    pub(crate) retracts_id: Option<String>,
    pub(crate) retraction_id: Option<String>,
    pub(crate) is_retracted: bool,
    pub(crate) moderation_target_id: Option<String>,
    pub(crate) moderated_by: Option<String>,
    pub(crate) moderation_reason: Option<String>,
    pub(crate) reaction_target_id: Option<String>,
    pub(crate) reaction_emojis: Vec<String>,
    pub(crate) thread: Option<String>,
    pub(crate) parent_thread_id: Option<String>,
    pub(crate) reply_to_id: Option<String>,
    pub(crate) reply_to_sender: Option<String>,
    pub(crate) reply_fallback_start: Option<u32>,
    pub(crate) reply_fallback_end: Option<u32>,
    pub(crate) markup_spans: Vec<WaddleMarkupSpanDto>,
    pub(crate) broadcast_mention: Option<String>,
    pub(crate) broadcast_spans: Vec<WaddleBroadcastSpanDto>,
    pub(crate) mention_uris: Vec<String>,
    pub(crate) references: Vec<WaddleReferenceDto>,
    pub(crate) forum_post_kind: Option<WaddleForumPostKindDto>,
    pub(crate) forum_title: Option<String>,
    pub(crate) is_sticker: bool,
    pub(crate) sticker_pack: Option<WaddleStickerRefDto>,
    pub(crate) muc_user: bool,
    pub(crate) author_real_jid: Option<String>,
    pub(crate) call_thread: Option<WaddleCallThreadAnchorDto>,
    pub(crate) call_thread_ended: Option<WaddleCallThreadEndedDto>,
    pub(crate) safety_scores: Option<WaddleSafetyScoresFasteningDto>,
    pub(crate) shared_files: Vec<WaddleSharedFileDto>,
    pub(crate) link_previews: Vec<WaddleLinkPreviewDto>,
    pub(crate) call_event: Option<WaddleCallEventDto>,
    pub(crate) sender_display_name: Option<String>,
}

impl From<WaddleArchivedMessage> for WaddleArchivedMessageDto {
    fn from(v: WaddleArchivedMessage) -> Self {
        Self {
            mam_id: v.mam_id,
            query_id: v.query_id,
            id: v.id,
            stanza_id: v.stanza_id,
            stanza_id_by: v.stanza_id_by,
            stanza_ids: v.stanza_ids.into_iter().map(Into::into).collect(),
            origin_id: v.origin_id,
            timestamp: v.timestamp,
            from: v.from,
            to: v.to,
            message_type: v.message_type,
            body: v.body,
            subject: v.subject,
            replaces_id: v.replaces_id,
            retracts_id: v.retracts_id,
            retraction_id: v.retraction_id,
            is_retracted: v.is_retracted,
            moderation_target_id: v.moderation_target_id,
            moderated_by: v.moderated_by,
            moderation_reason: v.moderation_reason,
            reaction_target_id: v.reaction_target_id,
            reaction_emojis: v.reaction_emojis,
            thread: v.thread,
            parent_thread_id: v.parent_thread_id,
            reply_to_id: v.reply_to_id,
            reply_to_sender: v.reply_to_sender,
            reply_fallback_start: v.reply_fallback_start,
            reply_fallback_end: v.reply_fallback_end,
            markup_spans: v.markup_spans.into_iter().map(Into::into).collect(),
            broadcast_mention: v.broadcast_mention,
            broadcast_spans: v.broadcast_spans.into_iter().map(Into::into).collect(),
            mention_uris: v.mention_uris,
            references: v.references.into_iter().map(Into::into).collect(),
            forum_post_kind: v.forum_post_kind.map(Into::into),
            forum_title: v.forum_title,
            is_sticker: v.is_sticker,
            sticker_pack: v.sticker_pack.map(Into::into),
            muc_user: v.muc_user,
            author_real_jid: v.author_real_jid,
            call_thread: v.call_thread.map(Into::into),
            call_thread_ended: v.call_thread_ended.map(Into::into),
            safety_scores: v.safety_scores.map(Into::into),
            shared_files: v.shared_files.into_iter().map(Into::into).collect(),
            link_previews: v.link_previews.into_iter().map(Into::into).collect(),
            call_event: v.call_event.map(Into::into),
            sender_display_name: v.sender_display_name,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct WaddleMamPageDto {
    pub(crate) messages: Vec<WaddleArchivedMessageDto>,
    pub(crate) first_id: Option<String>,
    pub(crate) last_id: Option<String>,
    pub(crate) is_complete: bool,
}

impl From<WaddleMamPage> for WaddleMamPageDto {
    fn from(v: WaddleMamPage) -> Self {
        Self {
            messages: v.messages.into_iter().map(Into::into).collect(),
            first_id: v.first_id,
            last_id: v.last_id,
            is_complete: v.is_complete,
        }
    }
}

impl From<MamPage> for WaddleMamPageDto {
    fn from(page: MamPage) -> Self {
        Self {
            messages: page
                .messages
                .into_iter()
                .filter_map(core_archived_to_dto)
                .collect(),
            first_id: page.rsm.first,
            last_id: page.rsm.last,
            is_complete: page.is_complete,
        }
    }
}

fn core_archived_to_dto(archived: ArchivedMessage) -> Option<WaddleArchivedMessageDto> {
    if archived.payload.message.is_none() && archived.payload.call.is_none() {
        return None;
    }
    let parsed = archived.payload.message.as_deref();
    let call_event = archived
        .payload
        .call
        .as_ref()
        .map(|call| core_call_event_to_dto((**call).clone()));
    let (fb_start, fb_end) = parsed
        .and_then(|m| m.reply_fallback)
        .map(|(s, e)| (Some(s), Some(e)))
        .unwrap_or((None, None));
    Some(WaddleArchivedMessageDto {
        mam_id: archived.mam_id,
        query_id: archived.query_id,
        id: archived.id.map(|id| id.to_string()),
        stanza_id: archived.stanza_id.as_ref().map(ToString::to_string),
        stanza_id_by: archived.stanza_id.map(|id| id.by.to_string()),
        stanza_ids: archived
            .stanza_ids
            .into_iter()
            .map(|sid| WaddleStanzaIdDto {
                id: sid.id,
                by: sid.by.to_string(),
            })
            .collect(),
        origin_id: archived.origin_id.map(|id| id.to_string()),
        timestamp: archived.timestamp.map(|t| t.to_rfc3339()),
        sender_display_name: parsed.and_then(|m| m.sender_display_name.clone()),
        from: archived.from,
        to: archived.to,
        message_type: archived.message_type,
        body: archived.body,
        subject: parsed.and_then(|m| m.subject.clone()),
        replaces_id: parsed.and_then(|m| m.replaces_id.clone()),
        retracts_id: parsed.and_then(|m| m.retracts_id.clone()),
        retraction_id: parsed.and_then(|m| m.retraction_id.clone()),
        is_retracted: parsed.is_some_and(|m| m.is_retracted),
        moderation_target_id: parsed.and_then(|m| m.moderation_target_id.clone()),
        moderated_by: parsed.and_then(|m| m.moderated_by.as_ref().map(ToString::to_string)),
        moderation_reason: parsed.and_then(|m| m.moderation_reason.clone()),
        reaction_target_id: parsed.and_then(|m| m.reaction_target_id.clone()),
        reaction_emojis: parsed
            .map(|m| m.reaction_emojis.clone())
            .unwrap_or_default(),
        thread: archived.thread,
        parent_thread_id: archived.parent_thread_id,
        reply_to_id: parsed.and_then(|m| m.reply_to_id.clone()),
        reply_to_sender: parsed.and_then(|m| m.reply_to_sender.clone()),
        reply_fallback_start: fb_start,
        reply_fallback_end: fb_end,
        markup_spans: parsed
            .map(|m| {
                m.markup_spans
                    .iter()
                    .filter_map(core_markup_span_to_dto)
                    .collect()
            })
            .unwrap_or_default(),
        broadcast_mention: parsed.and_then(|m| m.broadcast_mention.clone()),
        broadcast_spans: parsed
            .map(|m| {
                m.broadcast_spans
                    .iter()
                    .map(|span| WaddleBroadcastSpanDto {
                        kind: match span.kind {
                            waddle_xmpp_client::messaging::BroadcastMention::Everyone => {
                                WaddleBroadcastKindDto::Everyone
                            }
                            waddle_xmpp_client::messaging::BroadcastMention::Here => {
                                WaddleBroadcastKindDto::Here
                            }
                        },
                        start: span.begin,
                        end: span.end,
                    })
                    .collect()
            })
            .unwrap_or_default(),
        mention_uris: parsed.map(|m| m.mention_uris.clone()).unwrap_or_default(),
        references: parsed
            .map(|m| {
                m.references
                    .iter()
                    .map(|r| WaddleReferenceDto {
                        ref_type: match r.ref_type.as_str() {
                            "mention" => WaddleReferenceTypeDto::Mention,
                            "data" => WaddleReferenceTypeDto::Data,
                            _ => WaddleReferenceTypeDto::Other {
                                value: r.ref_type.clone(),
                            },
                        },
                        uri: r.uri.clone(),
                        begin: r.begin,
                        end: r.end,
                        anchor: r.anchor.clone(),
                    })
                    .collect()
            })
            .unwrap_or_default(),
        forum_post_kind: parsed
            .and_then(|m| m.forum_post_kind.as_deref())
            .and_then(|kind| match kind {
                "topic" => Some(WaddleForumPostKindDto::Topic),
                "reply" => Some(WaddleForumPostKindDto::Reply),
                _ => None,
            }),
        forum_title: parsed.and_then(|m| m.forum_title.clone()),
        is_sticker: parsed.is_some_and(|m| m.is_sticker),
        sticker_pack: parsed.and_then(|m| m.sticker_pack.as_ref()).map(|pack| {
            WaddleStickerRefDto {
                pack_id: pack.id.to_string(),
                pack_jid: pack.jid.as_ref().map(ToString::to_string),
                pack_node: pack.node.clone(),
            }
        }),
        muc_user: parsed.is_some_and(|m| m.muc_pm),
        author_real_jid: archived.author_real_jid,
        call_thread: parsed.and_then(|m| m.call_thread.as_ref()).map(|anchor| {
            let kind = match anchor.kind {
                CallThreadKind::Dm => "dm",
                CallThreadKind::Muc => "muc",
                _ => "unknown",
            };
            let mut media = Vec::new();
            if anchor.media.audio {
                media.push("audio".to_owned());
            }
            if anchor.media.video {
                media.push("video".to_owned());
            }
            WaddleCallThreadAnchorDto {
                kind: kind.to_owned(),
                sid: anchor.sid.0.clone(),
                media,
                initiator: anchor.initiator.to_string(),
                started: anchor.started.to_rfc3339(),
            }
        }),
        call_thread_ended: parsed
            .and_then(|m| m.call_thread_ended.as_ref())
            .map(|ended| WaddleCallThreadEndedDto {
                anchor_id: ended.anchor_id.clone(),
                ended: ended.ended.to_rfc3339(),
                duration: ended.duration.as_str().to_owned(),
            }),
        safety_scores: parsed
            .and_then(|m| m.safety_scores.as_ref())
            .map(core_safety_scores_to_dto),
        shared_files: parsed
            .map(|m| {
                m.shared_files
                    .iter()
                    .map(|f| WaddleSharedFileDto {
                        url: f.url.clone(),
                        name: f.name.clone(),
                        media_type: f.media_type.clone(),
                        size: f.size,
                        width: f.width,
                        height: f.height,
                        desc: f.desc.clone(),
                        hashes: f
                            .hashes
                            .iter()
                            .map(|h| WaddleStickerHashDto {
                                algo: h.algo.as_str().to_owned(),
                                value_b64: h.value_b64.clone(),
                            })
                            .collect(),
                        disposition: f.disposition.as_str().to_owned(),
                        encrypted: f.encrypted.as_ref().map(|enc| WaddleEncryptedFileDto {
                            cipher: enc.cipher.as_uri().to_owned(),
                            key_b64: enc.key_b64.clone(),
                            iv_b64: enc.iv_b64.clone(),
                            hashes: enc
                                .hashes
                                .iter()
                                .map(|h| WaddleEncryptedFileHashDto {
                                    algo: h.algo.clone(),
                                    value_b64: h.value_b64.clone(),
                                })
                                .collect(),
                            sources: enc.sources.clone(),
                        }),
                    })
                    .collect()
            })
            .unwrap_or_default(),
        link_previews: parsed
            .map(|m| {
                m.link_previews
                    .iter()
                    .map(|p| WaddleLinkPreviewDto {
                        original_url: p.original_url.to_string(),
                        normalized_url: p.normalized_url.as_ref().map(ToString::to_string),
                        title: p.title.clone(),
                        description: p.description.clone(),
                        image: p.image.as_ref().map(|i| WaddleLinkPreviewImageDto {
                            url: i.url.to_string(),
                            media_type: i.media_type.as_str().to_owned(),
                            width: i.width,
                            height: i.height,
                            alt: i.alt.clone(),
                        }),
                        video: p.video.as_ref().map(|v| WaddleLinkPreviewVideoDto {
                            url: v.url.to_string(),
                            media_type: v.media_type.as_str().to_owned(),
                        }),
                        player_embed: p.player_embed.as_ref().map(|pl| {
                            WaddleLinkPreviewPlayerDto {
                                url: pl.url.to_string(),
                                width: pl.width,
                                height: pl.height,
                            }
                        }),
                        remote_media_unavailable: p.remote_media_unavailable,
                    })
                    .collect()
            })
            .unwrap_or_default(),
        call_event,
    })
}

fn core_markup_span_to_dto(span: &MarkupSpan) -> Option<WaddleMarkupSpanDto> {
    let span_type = match span.span_type {
        MarkupSpanType::Bold => WaddleMarkupSpanTypeDto::Bold,
        MarkupSpanType::Italic => WaddleMarkupSpanTypeDto::Italic,
        MarkupSpanType::Strikethrough => WaddleMarkupSpanTypeDto::Strikethrough,
        MarkupSpanType::Code => WaddleMarkupSpanTypeDto::Code,
        MarkupSpanType::CodeBlock => WaddleMarkupSpanTypeDto::CodeBlock,
        MarkupSpanType::Blockquote => WaddleMarkupSpanTypeDto::Blockquote,
        MarkupSpanType::Link => WaddleMarkupSpanTypeDto::Link,
        _ => return None,
    };
    Some(WaddleMarkupSpanDto {
        span_type,
        start: u32::try_from(span.start).unwrap_or(u32::MAX),
        end: u32::try_from(span.end).unwrap_or(u32::MAX),
        uri: span.uri.clone(),
    })
}

fn core_safety_scores_to_dto(f: &SafetyScoresFastening) -> WaddleSafetyScoresFasteningDto {
    WaddleSafetyScoresFasteningDto {
        target_origin_id: f.target_origin_id.id.clone(),
        target_stanza_id: f.target_stanza_id.id.clone(),
        target_stanza_by: f.target_stanza_id.by.to_string(),
        source_revision_id: f.source_revision_id.id.clone(),
        scores: WaddleSafetyScoresDto {
            model_version: f.scores.model_version.as_str().to_owned(),
            scores: f
                .scores
                .scores
                .iter()
                .filter_map(|s| {
                    let category = match s.category {
                        SafetyCategory::IsQuestion => WaddleSafetyCategoryDto::IsQuestion,
                        SafetyCategory::HateSpeech => WaddleSafetyCategoryDto::HateSpeech,
                        SafetyCategory::Explicit => WaddleSafetyCategoryDto::Explicit,
                        SafetyCategory::Harassment => WaddleSafetyCategoryDto::Harassment,
                        SafetyCategory::Violence => WaddleSafetyCategoryDto::Violence,
                        SafetyCategory::SelfHarm => WaddleSafetyCategoryDto::SelfHarm,
                        SafetyCategory::Spam => WaddleSafetyCategoryDto::Spam,
                        SafetyCategory::Scam => WaddleSafetyCategoryDto::Scam,
                        _ => return None,
                    };
                    Some(WaddleSafetyScoreDto {
                        category,
                        probability: s.probability.value(),
                        taxonomy_version: s.taxonomy_version.as_str().to_owned(),
                    })
                })
                .collect(),
        },
    }
}

fn core_jingle_reason_to_dto(reason: JingleReason) -> WaddleJingleReasonDto {
    match reason {
        JingleReason::AlternativeSession { .. } => WaddleJingleReasonDto::AlternativeSession,
        JingleReason::Busy => WaddleJingleReasonDto::Busy,
        JingleReason::Cancel => WaddleJingleReasonDto::Cancel,
        JingleReason::ConnectivityError => WaddleJingleReasonDto::ConnectivityError,
        JingleReason::Decline => WaddleJingleReasonDto::Decline,
        JingleReason::Expired => WaddleJingleReasonDto::Expired,
        JingleReason::FailedApplication => WaddleJingleReasonDto::FailedApplication,
        JingleReason::FailedTransport => WaddleJingleReasonDto::FailedTransport,
        JingleReason::GeneralError => WaddleJingleReasonDto::GeneralError,
        JingleReason::Gone => WaddleJingleReasonDto::Gone,
        JingleReason::IncompatibleParameters => WaddleJingleReasonDto::IncompatibleParameters,
        JingleReason::MediaError => WaddleJingleReasonDto::MediaError,
        JingleReason::SecurityError => WaddleJingleReasonDto::SecurityError,
        JingleReason::Success => WaddleJingleReasonDto::Success,
        JingleReason::Timeout => WaddleJingleReasonDto::Timeout,
        JingleReason::UnsupportedApplications => WaddleJingleReasonDto::UnsupportedApplications,
        JingleReason::UnsupportedTransports => WaddleJingleReasonDto::UnsupportedTransports,
    }
}

fn core_call_event_to_dto(
    event: waddle_xmpp_client::messaging::InboundCallEvent,
) -> WaddleCallEventDto {
    let kind = match event.kind {
        CallEventKind::Propose { media } => WaddleCallEventKindDto::Propose {
            media: WaddleCallMediaDto {
                audio: media.audio,
                video: media.video,
            },
        },
        CallEventKind::Ringing => WaddleCallEventKindDto::Ringing,
        CallEventKind::Proceed => WaddleCallEventKindDto::Proceed,
        CallEventKind::Reject { reason, tie_break } => WaddleCallEventKindDto::Reject {
            reason: reason.map(core_jingle_reason_to_dto),
            tie_break,
        },
        CallEventKind::Retract { reason, tie_break } => WaddleCallEventKindDto::Retract {
            reason: reason.map(core_jingle_reason_to_dto),
            tie_break,
        },
        CallEventKind::Finish {
            reason,
            migrated_to,
        } => WaddleCallEventKindDto::Finish {
            reason: reason.map(core_jingle_reason_to_dto),
            migrated_to: migrated_to.map(|sid| sid.0),
        },
        CallEventKind::SessionInitiate { join, media } => WaddleCallEventKindDto::SessionInitiate {
            join: WaddleLiveKitJoinDto {
                url: join.url,
                room: join.room,
                identity: join.identity,
                token: join.token,
            },
            media: WaddleCallMediaDto {
                audio: media.audio,
                video: media.video,
            },
        },
        CallEventKind::SessionAccept { join, media } => WaddleCallEventKindDto::SessionAccept {
            join: WaddleLiveKitJoinDto {
                url: join.url,
                room: join.room,
                identity: join.identity,
                token: join.token,
            },
            media: WaddleCallMediaDto {
                audio: media.audio,
                video: media.video,
            },
        },
        CallEventKind::SessionTerminate { reason } => WaddleCallEventKindDto::SessionTerminate {
            reason: reason.map(core_jingle_reason_to_dto),
        },
        _ => WaddleCallEventKindDto::SessionTerminate { reason: None },
    };
    WaddleCallEventDto {
        from: event.from.to_string(),
        to: event.to.map(|jid| jid.to_string()),
        sid: event.sid.0,
        kind,
    }
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct WaddlePresenceHatDto {
    pub(crate) uri: String,
    pub(crate) title: String,
}

impl From<WaddlePresenceHat> for WaddlePresenceHatDto {
    fn from(v: WaddlePresenceHat) -> Self {
        Self {
            uri: v.uri,
            title: v.title,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WaddleMucAffiliationDto {
    Owner,
    Admin,
    Member,
    Outcast,
    None,
}

impl From<WaddleMucAffiliation> for WaddleMucAffiliationDto {
    fn from(v: WaddleMucAffiliation) -> Self {
        match v {
            WaddleMucAffiliation::Owner => Self::Owner,
            WaddleMucAffiliation::Admin => Self::Admin,
            WaddleMucAffiliation::Member => Self::Member,
            WaddleMucAffiliation::Outcast => Self::Outcast,
            WaddleMucAffiliation::None => Self::None,
        }
    }
}

impl From<WaddleMucAffiliationDto> for WaddleMucAffiliation {
    fn from(v: WaddleMucAffiliationDto) -> Self {
        match v {
            WaddleMucAffiliationDto::Owner => Self::Owner,
            WaddleMucAffiliationDto::Admin => Self::Admin,
            WaddleMucAffiliationDto::Member => Self::Member,
            WaddleMucAffiliationDto::Outcast => Self::Outcast,
            WaddleMucAffiliationDto::None => Self::None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WaddleMucRoleDto {
    Moderator,
    Participant,
    Visitor,
    None,
}

impl From<WaddleMucRole> for WaddleMucRoleDto {
    fn from(v: WaddleMucRole) -> Self {
        match v {
            WaddleMucRole::Moderator => Self::Moderator,
            WaddleMucRole::Participant => Self::Participant,
            WaddleMucRole::Visitor => Self::Visitor,
            WaddleMucRole::None => Self::None,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct WaddleMujiPresenceDto {
    pub(crate) preparing: bool,
    pub(crate) active: bool,
    pub(crate) audio: bool,
    pub(crate) video: bool,
}

impl From<WaddleMujiPresence> for WaddleMujiPresenceDto {
    fn from(v: WaddleMujiPresence) -> Self {
        Self {
            preparing: v.preparing,
            active: v.active,
            audio: v.audio,
            video: v.video,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct WaddlePresenceDto {
    pub(crate) from: Option<String>,
    pub(crate) to: Option<String>,
    pub(crate) presence_type: String,
    pub(crate) show: Option<String>,
    pub(crate) status: Option<String>,
    pub(crate) hats: Vec<WaddlePresenceHatDto>,
    pub(crate) muc_affiliation: Option<WaddleMucAffiliationDto>,
    pub(crate) muc_role: Option<WaddleMucRoleDto>,
    pub(crate) muc_jid: Option<String>,
    pub(crate) muc_status_codes: Vec<u16>,
    pub(crate) muc_destroyed: bool,
    pub(crate) vcard_avatar: Option<String>,
    pub(crate) idle_since: Option<String>,
    pub(crate) error_condition: Option<String>,
    pub(crate) error_type: Option<WaddleStanzaErrorTypeDto>,
    pub(crate) error_text: Option<String>,
    pub(crate) hand_raised: bool,
    pub(crate) muted: bool,
    pub(crate) muji: Option<WaddleMujiPresenceDto>,
    pub(crate) display_name: Option<String>,
}

impl From<WaddlePresence> for WaddlePresenceDto {
    fn from(v: WaddlePresence) -> Self {
        Self {
            from: v.from,
            to: v.to,
            presence_type: v.presence_type,
            show: v.show,
            status: v.status,
            hats: v.hats.into_iter().map(Into::into).collect(),
            muc_affiliation: v.muc_affiliation.map(Into::into),
            muc_role: v.muc_role.map(Into::into),
            muc_jid: v.muc_jid,
            muc_status_codes: v.muc_status_codes,
            muc_destroyed: v.muc_destroyed,
            vcard_avatar: v.vcard_avatar,
            idle_since: v.idle_since,
            error_condition: v.error_condition,
            error_type: v.error_type.map(Into::into),
            error_text: v.error_text,
            hand_raised: v.hand_raised,
            muted: v.muted,
            muji: v.muji.map(Into::into),
            display_name: v.display_name,
        }
    }
}

// ── Topology, inbox, avatars & messaging verbs ───────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WaddlePinPermissionDto {
    AdminsOnly,
    Anyone,
}

impl From<WaddlePinPermission> for WaddlePinPermissionDto {
    fn from(v: WaddlePinPermission) -> Self {
        match v {
            WaddlePinPermission::AdminsOnly => Self::AdminsOnly,
            WaddlePinPermission::Anyone => Self::Anyone,
        }
    }
}

impl From<WaddlePinPermissionDto> for WaddlePinPermission {
    fn from(v: WaddlePinPermissionDto) -> Self {
        match v {
            WaddlePinPermissionDto::AdminsOnly => Self::AdminsOnly,
            WaddlePinPermissionDto::Anyone => Self::Anyone,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct WaddleSpaceDto {
    pub(crate) id: String,
    pub(crate) service_jid: String,
    pub(crate) name: String,
    pub(crate) description: Option<String>,
    pub(crate) avatar_url: Option<String>,
    pub(crate) banner_url: Option<String>,
}

impl From<WaddleSpace> for WaddleSpaceDto {
    fn from(v: WaddleSpace) -> Self {
        Self {
            id: v.id,
            service_jid: v.service_jid,
            name: v.name,
            description: v.description,
            avatar_url: v.avatar_url,
            banner_url: v.banner_url,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct WaddleChannelDto {
    pub(crate) id: String,
    pub(crate) room_jid: String,
    pub(crate) name: String,
    pub(crate) description: Option<String>,
    pub(crate) channel_type: String,
    pub(crate) position: i32,
    pub(crate) space_id: String,
    pub(crate) autojoin: bool,
    pub(crate) has_left: bool,
    pub(crate) bookmark_name: Option<String>,
    pub(crate) is_group_dm: bool,
    pub(crate) members_only: Option<bool>,
    pub(crate) pin_permission: Option<WaddlePinPermissionDto>,
}

impl From<WaddleChannel> for WaddleChannelDto {
    fn from(v: WaddleChannel) -> Self {
        Self {
            id: v.id,
            room_jid: v.room_jid,
            name: v.name,
            description: v.description,
            channel_type: v.channel_type,
            position: v.position,
            space_id: v.space_id,
            autojoin: v.autojoin,
            has_left: v.has_left,
            bookmark_name: v.bookmark_name,
            is_group_dm: v.is_group_dm,
            members_only: v.members_only,
            pin_permission: v.pin_permission.map(Into::into),
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct WaddleTopologyDto {
    pub(crate) spaces: Vec<WaddleSpaceDto>,
    pub(crate) channels: Vec<WaddleChannelDto>,
    pub(crate) bookmarks_loaded: bool,
}

impl From<WaddleTopology> for WaddleTopologyDto {
    fn from(v: WaddleTopology) -> Self {
        Self {
            spaces: v.spaces.into_iter().map(Into::into).collect(),
            channels: v.channels.into_iter().map(Into::into).collect(),
            bookmarks_loaded: v.bookmarks_loaded,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct WaddleAvatarDto {
    pub(crate) jid: String,
    pub(crate) id: String,
    pub(crate) mime_type: String,
    pub(crate) data: Vec<u8>,
}

impl From<WaddleAvatar> for WaddleAvatarDto {
    fn from(v: WaddleAvatar) -> Self {
        Self {
            jid: v.jid,
            id: v.id,
            mime_type: v.mime_type,
            data: v.data,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct WaddleAvatarResultDto {
    pub(crate) id: String,
    pub(crate) avatar: Option<WaddleAvatarDto>,
}

impl From<WaddleAvatarResult> for WaddleAvatarResultDto {
    fn from(v: WaddleAvatarResult) -> Self {
        Self {
            id: v.id,
            avatar: v.avatar.map(Into::into),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct WaddleInboxEntryDto {
    pub(crate) partner: String,
    pub(crate) kind: String,
    pub(crate) last_stanza_id: Option<String>,
    pub(crate) last_updated: Option<i64>,
    pub(crate) unread: u32,
    pub(crate) preview: Option<String>,
    pub(crate) thread_id: Option<String>,
    pub(crate) thread_title: Option<String>,
    pub(crate) reply_count: Option<u32>,
    pub(crate) author: Option<String>,
}

impl From<WaddleInboxEntry> for WaddleInboxEntryDto {
    fn from(v: WaddleInboxEntry) -> Self {
        Self {
            partner: v.partner,
            kind: v.kind,
            last_stanza_id: v.last_stanza_id,
            last_updated: v.last_updated,
            unread: v.unread,
            preview: v.preview,
            thread_id: v.thread_id,
            thread_title: v.thread_title,
            reply_count: v.reply_count,
            author: v.author,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct WaddleInboxResultDto {
    pub(crate) total: u32,
    pub(crate) unread: u32,
    pub(crate) all_unread: u32,
    pub(crate) conversations: Vec<WaddleInboxEntryDto>,
}

impl From<WaddleInboxResult> for WaddleInboxResultDto {
    fn from(v: WaddleInboxResult) -> Self {
        Self {
            total: v.total,
            unread: v.unread,
            all_unread: v.all_unread,
            conversations: v.conversations.into_iter().map(Into::into).collect(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WaddleMessageAudienceDto {
    Direct,
    Muc,
}

impl From<WaddleMessageAudienceDto> for WaddleMessageAudience {
    fn from(v: WaddleMessageAudienceDto) -> Self {
        match v {
            WaddleMessageAudienceDto::Direct => Self::Direct,
            WaddleMessageAudienceDto::Muc => Self::Muc,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WaddleInboxReadFilterDto {
    All,
    UnreadOnly,
}

impl From<WaddleInboxReadFilterDto> for WaddleInboxReadFilter {
    fn from(v: WaddleInboxReadFilterDto) -> Self {
        match v {
            WaddleInboxReadFilterDto::All => Self::All,
            WaddleInboxReadFilterDto::UnreadOnly => Self::UnreadOnly,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WaddleInboxMessageContentDto {
    Include,
    Omit,
}

impl From<WaddleInboxMessageContentDto> for WaddleInboxMessageContent {
    fn from(v: WaddleInboxMessageContentDto) -> Self {
        match v {
            WaddleInboxMessageContentDto::Include => Self::Include,
            WaddleInboxMessageContentDto::Omit => Self::Omit,
        }
    }
}

// ── Profile & status preference ──────────────────────────────────────────────

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct WaddleVCard4Dto {
    #[serde(default)]
    pub(crate) full_name: Option<String>,
    #[serde(default)]
    pub(crate) nickname: Option<String>,
    #[serde(default)]
    pub(crate) pronouns: Option<String>,
    #[serde(default)]
    pub(crate) note: Option<String>,
    #[serde(default)]
    pub(crate) url: Option<String>,
    #[serde(default)]
    pub(crate) photo_uri: Option<String>,
}

impl From<WaddleVCard4> for WaddleVCard4Dto {
    fn from(v: WaddleVCard4) -> Self {
        Self {
            full_name: v.full_name,
            nickname: v.nickname,
            pronouns: v.pronouns,
            note: v.note,
            url: v.url,
            photo_uri: v.photo_uri,
        }
    }
}

impl From<WaddleVCard4Dto> for WaddleVCard4 {
    fn from(v: WaddleVCard4Dto) -> Self {
        Self {
            full_name: v.full_name,
            nickname: v.nickname,
            pronouns: v.pronouns,
            note: v.note,
            url: v.url,
            photo_uri: v.photo_uri,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct WaddleMoodDto {
    pub(crate) kind: String,
    pub(crate) text: Option<String>,
}

impl From<WaddleMood> for WaddleMoodDto {
    fn from(v: WaddleMood) -> Self {
        Self {
            kind: v.kind,
            text: v.text,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct WaddleActivityDto {
    pub(crate) general: String,
    pub(crate) specific: Option<String>,
    pub(crate) text: Option<String>,
}

impl From<WaddleActivity> for WaddleActivityDto {
    fn from(v: WaddleActivity) -> Self {
        Self {
            general: v.general,
            specific: v.specific,
            text: v.text,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct WaddleTuneDto {
    pub(crate) artist: Option<String>,
    pub(crate) title: Option<String>,
    pub(crate) source: Option<String>,
    pub(crate) track: Option<String>,
    pub(crate) uri: Option<String>,
    pub(crate) length_seconds: Option<u32>,
    pub(crate) rating: Option<u8>,
}

impl From<WaddleTune> for WaddleTuneDto {
    fn from(v: WaddleTune) -> Self {
        Self {
            artist: v.artist,
            title: v.title,
            source: v.source,
            track: v.track,
            uri: v.uri,
            length_seconds: v.length_seconds,
            rating: v.rating,
        }
    }
}

impl From<WaddleTuneDto> for WaddleTune {
    fn from(v: WaddleTuneDto) -> Self {
        Self {
            artist: v.artist,
            title: v.title,
            source: v.source,
            track: v.track,
            uri: v.uri,
            length_seconds: v.length_seconds,
            rating: v.rating,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct WaddlePepProfileDto {
    pub(crate) mood: Option<WaddleMoodDto>,
    pub(crate) activity: Option<WaddleActivityDto>,
    pub(crate) tune: Option<WaddleTuneDto>,
}

impl From<WaddlePepProfile> for WaddlePepProfileDto {
    fn from(v: WaddlePepProfile) -> Self {
        Self {
            mood: v.mood.map(Into::into),
            activity: v.activity.map(Into::into),
            tune: v.tune.map(Into::into),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WaddleManualStatusDto {
    Available,
    Chat,
    Away,
    Dnd,
}

impl From<WaddleManualStatus> for WaddleManualStatusDto {
    fn from(v: WaddleManualStatus) -> Self {
        match v {
            WaddleManualStatus::Available => Self::Available,
            WaddleManualStatus::Chat => Self::Chat,
            WaddleManualStatus::Away => Self::Away,
            WaddleManualStatus::Dnd => Self::Dnd,
        }
    }
}

impl From<WaddleManualStatusDto> for WaddleManualStatus {
    fn from(v: WaddleManualStatusDto) -> Self {
        match v {
            WaddleManualStatusDto::Available => Self::Available,
            WaddleManualStatusDto::Chat => Self::Chat,
            WaddleManualStatusDto::Away => Self::Away,
            WaddleManualStatusDto::Dnd => Self::Dnd,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum WaddleStatusPreferenceDto {
    Automatic,
    Manual { status: WaddleManualStatusDto },
}

impl From<WaddleStatusPreference> for WaddleStatusPreferenceDto {
    fn from(v: WaddleStatusPreference) -> Self {
        match v {
            WaddleStatusPreference::Automatic => Self::Automatic,
            WaddleStatusPreference::Manual { status } => Self::Manual {
                status: status.into(),
            },
        }
    }
}

impl From<WaddleStatusPreferenceDto> for WaddleStatusPreference {
    fn from(v: WaddleStatusPreferenceDto) -> Self {
        match v {
            WaddleStatusPreferenceDto::Automatic => Self::Automatic,
            WaddleStatusPreferenceDto::Manual { status } => Self::Manual {
                status: status.into(),
            },
        }
    }
}

// ── Bookmarks & notification settings ────────────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WaddleNotifyModeDto {
    Always,
    OnMention,
    Never,
}

impl From<WaddleNotifyMode> for WaddleNotifyModeDto {
    fn from(v: WaddleNotifyMode) -> Self {
        match v {
            WaddleNotifyMode::Always => Self::Always,
            WaddleNotifyMode::OnMention => Self::OnMention,
            WaddleNotifyMode::Never => Self::Never,
        }
    }
}

impl From<WaddleNotifyModeDto> for WaddleNotifyMode {
    fn from(v: WaddleNotifyModeDto) -> Self {
        match v {
            WaddleNotifyModeDto::Always => Self::Always,
            WaddleNotifyModeDto::OnMention => Self::OnMention,
            WaddleNotifyModeDto::Never => Self::Never,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct WaddleBookmarkItemDto {
    pub(crate) jid: String,
    pub(crate) name: Option<String>,
    pub(crate) autojoin: bool,
    pub(crate) notify_mode: Option<WaddleNotifyModeDto>,
    pub(crate) rich_payload_opt_in: bool,
}

impl From<WaddleBookmarkItem> for WaddleBookmarkItemDto {
    fn from(v: WaddleBookmarkItem) -> Self {
        Self {
            jid: v.jid,
            name: v.name,
            autojoin: v.autojoin,
            notify_mode: v.notify_mode.map(Into::into),
            rich_payload_opt_in: v.rich_payload_opt_in,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct WaddleDmBookmarkItemDto {
    pub(crate) jid: String,
    pub(crate) notify_mode: Option<WaddleNotifyModeDto>,
    pub(crate) rich_payload_opt_in: bool,
}

impl From<WaddleDmBookmarkItem> for WaddleDmBookmarkItemDto {
    fn from(v: WaddleDmBookmarkItem) -> Self {
        Self {
            jid: v.jid,
            notify_mode: v.notify_mode.map(Into::into),
            rich_payload_opt_in: v.rich_payload_opt_in,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum WaddleSetRoomNotificationModeOutcomeDto {
    Ok { item: WaddleBookmarkItemDto },
    NodeConfigMismatch,
    Error,
}

impl From<WaddleSetRoomNotificationModeOutcome> for WaddleSetRoomNotificationModeOutcomeDto {
    fn from(v: WaddleSetRoomNotificationModeOutcome) -> Self {
        match v {
            WaddleSetRoomNotificationModeOutcome::Ok { item } => Self::Ok { item: item.into() },
            WaddleSetRoomNotificationModeOutcome::NodeConfigMismatch => Self::NodeConfigMismatch,
            WaddleSetRoomNotificationModeOutcome::Error => Self::Error,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum WaddleRoomMembershipDto {
    Left,
    Joined { notify_mode: WaddleNotifyModeDto },
}

impl From<WaddleRoomMembershipDto> for WaddleRoomMembership {
    fn from(v: WaddleRoomMembershipDto) -> Self {
        match v {
            WaddleRoomMembershipDto::Left => Self::Left,
            WaddleRoomMembershipDto::Joined { notify_mode } => Self::Joined {
                notify_mode: notify_mode.into(),
            },
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum WaddleSetRoomMembershipOutcomeDto {
    Ok { item: WaddleBookmarkItemDto },
    NodeConfigMismatch,
    Error,
}

impl From<WaddleSetRoomMembershipOutcome> for WaddleSetRoomMembershipOutcomeDto {
    fn from(v: WaddleSetRoomMembershipOutcome) -> Self {
        match v {
            WaddleSetRoomMembershipOutcome::Ok { item } => Self::Ok { item: item.into() },
            WaddleSetRoomMembershipOutcome::NodeConfigMismatch => Self::NodeConfigMismatch,
            WaddleSetRoomMembershipOutcome::Error => Self::Error,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum WaddleSetDmNotificationModeOutcomeDto {
    Ok { item: WaddleDmBookmarkItemDto },
    Removed { jid: String },
    NodeConfigMismatch,
    Error,
}

impl From<WaddleSetDmNotificationModeOutcome> for WaddleSetDmNotificationModeOutcomeDto {
    fn from(v: WaddleSetDmNotificationModeOutcome) -> Self {
        match v {
            WaddleSetDmNotificationModeOutcome::Ok { item } => Self::Ok { item: item.into() },
            WaddleSetDmNotificationModeOutcome::Removed { jid } => Self::Removed { jid },
            WaddleSetDmNotificationModeOutcome::NodeConfigMismatch => Self::NodeConfigMismatch,
            WaddleSetDmNotificationModeOutcome::Error => Self::Error,
        }
    }
}

// ── Room admin & user search ─────────────────────────────────────────────────

#[derive(Clone, Debug, Serialize)]
pub(crate) struct WaddleRoomMemberEntryDto {
    pub(crate) jid: String,
    pub(crate) affiliation: WaddleMucAffiliationDto,
    pub(crate) nick: Option<String>,
    pub(crate) reason: Option<String>,
}

impl From<WaddleRoomMemberEntry> for WaddleRoomMemberEntryDto {
    fn from(v: WaddleRoomMemberEntry) -> Self {
        Self {
            jid: v.jid,
            affiliation: v.affiliation.into(),
            nick: v.nick,
            reason: v.reason,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct WaddleRoomBotDto {
    pub(crate) jid: String,
    pub(crate) name: Option<String>,
}

impl From<RoomBot> for WaddleRoomBotDto {
    fn from(v: RoomBot) -> Self {
        Self {
            jid: v.jid.to_string(),
            name: v.name,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct WaddleRoomConfigDto {
    pub(crate) name: Option<String>,
    pub(crate) description: Option<String>,
    pub(crate) members_only: Option<bool>,
    pub(crate) public_room: Option<bool>,
    pub(crate) moderated: Option<bool>,
    pub(crate) forum: Option<bool>,
    pub(crate) pin_permission: Option<WaddlePinPermissionDto>,
    pub(crate) password_protected: Option<bool>,
}

impl From<WaddleRoomConfig> for WaddleRoomConfigDto {
    fn from(v: WaddleRoomConfig) -> Self {
        Self {
            name: v.name,
            description: v.description,
            members_only: v.members_only,
            public_room: v.public_room,
            moderated: v.moderated,
            forum: v.forum,
            pin_permission: v.pin_permission.map(Into::into),
            password_protected: v.password_protected,
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct WaddleRoomConfigPatchDto {
    pub(crate) members_only: Option<bool>,
    pub(crate) public_room: Option<bool>,
    pub(crate) persistent_room: Option<bool>,
    pub(crate) name: Option<String>,
    pub(crate) description: Option<String>,
    pub(crate) forum: Option<bool>,
    pub(crate) pin_permission: Option<WaddlePinPermissionDto>,
    pub(crate) password: Option<String>,
}

impl From<WaddleRoomConfigPatchDto> for WaddleRoomConfigPatch {
    fn from(v: WaddleRoomConfigPatchDto) -> Self {
        Self {
            members_only: v.members_only,
            public_room: v.public_room,
            persistent_room: v.persistent_room,
            name: v.name,
            description: v.description,
            forum: v.forum,
            pin_permission: v.pin_permission.map(Into::into),
            password: v.password,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct WaddleUserSearchEntryDto {
    pub(crate) jid: String,
    pub(crate) username: String,
    pub(crate) display_name: Option<String>,
}

impl From<WaddleUserSearchEntry> for WaddleUserSearchEntryDto {
    fn from(v: WaddleUserSearchEntry) -> Self {
        Self {
            jid: v.jid,
            username: v.username,
            display_name: v.display_name,
        }
    }
}

// ── Community admin ──────────────────────────────────────────────────────────

#[derive(Clone, Debug, Serialize)]
pub(crate) struct WaddleAdminUserEntryDto {
    pub(crate) jid: String,
    pub(crate) display_name: Option<String>,
    pub(crate) has_owner_hat: bool,
}

impl From<WaddleAdminUserEntry> for WaddleAdminUserEntryDto {
    fn from(v: WaddleAdminUserEntry) -> Self {
        Self {
            jid: v.jid,
            display_name: v.display_name,
            has_owner_hat: v.has_owner_hat,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct WaddleAdminUsersPageDto {
    pub(crate) entries: Vec<WaddleAdminUserEntryDto>,
    pub(crate) next_cursor: Option<String>,
}

impl From<WaddleAdminUsersPage> for WaddleAdminUsersPageDto {
    fn from(v: WaddleAdminUsersPage) -> Self {
        Self {
            entries: v.entries.into_iter().map(Into::into).collect(),
            next_cursor: v.next_cursor,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WaddleSpaceRoleDto {
    Owner,
    Admin,
    Member,
    None,
}

impl From<WaddleSpaceRole> for WaddleSpaceRoleDto {
    fn from(v: WaddleSpaceRole) -> Self {
        match v {
            WaddleSpaceRole::Owner => Self::Owner,
            WaddleSpaceRole::Admin => Self::Admin,
            WaddleSpaceRole::Member => Self::Member,
            WaddleSpaceRole::None => Self::None,
        }
    }
}

impl From<WaddleSpaceRoleDto> for WaddleSpaceRole {
    fn from(v: WaddleSpaceRoleDto) -> Self {
        match v {
            WaddleSpaceRoleDto::Owner => Self::Owner,
            WaddleSpaceRoleDto::Admin => Self::Admin,
            WaddleSpaceRoleDto::Member => Self::Member,
            WaddleSpaceRoleDto::None => Self::None,
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct WaddleAdminSpacesListArgsDto {
    pub(crate) prefix: Option<String>,
    pub(crate) page_size: Option<u32>,
    pub(crate) after_cursor: Option<String>,
    pub(crate) tenant_domain: Option<String>,
}

impl From<WaddleAdminSpacesListArgsDto> for WaddleAdminSpacesListArgs {
    fn from(v: WaddleAdminSpacesListArgsDto) -> Self {
        Self {
            prefix: v.prefix,
            page_size: v.page_size,
            after_cursor: v.after_cursor,
            tenant_domain: v.tenant_domain,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct WaddleAdminSpaceEntryDto {
    pub(crate) space_jid: String,
    pub(crate) space_node: String,
    pub(crate) name: String,
    pub(crate) description: Option<String>,
    pub(crate) icon_url: Option<String>,
    pub(crate) channel_count: u32,
    pub(crate) member_count: u32,
}

impl From<WaddleAdminSpaceEntry> for WaddleAdminSpaceEntryDto {
    fn from(v: WaddleAdminSpaceEntry) -> Self {
        Self {
            space_jid: v.space_jid,
            space_node: v.space_node,
            name: v.name,
            description: v.description,
            icon_url: v.icon_url,
            channel_count: v.channel_count,
            member_count: v.member_count,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct WaddleAdminSpacesListPageDto {
    pub(crate) entries: Vec<WaddleAdminSpaceEntryDto>,
    pub(crate) next_cursor: Option<String>,
}

impl From<WaddleAdminSpacesListPage> for WaddleAdminSpacesListPageDto {
    fn from(v: WaddleAdminSpacesListPage) -> Self {
        Self {
            entries: v.entries.into_iter().map(Into::into).collect(),
            next_cursor: v.next_cursor,
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct WaddleAdminSpacesCreateArgsDto {
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) description: Option<String>,
    #[serde(default)]
    pub(crate) icon_url: Option<String>,
    #[serde(default)]
    pub(crate) tenant_domain: Option<String>,
}

impl From<WaddleAdminSpacesCreateArgsDto> for WaddleAdminSpacesCreateArgs {
    fn from(v: WaddleAdminSpacesCreateArgsDto) -> Self {
        Self {
            name: v.name,
            description: v.description,
            icon_url: v.icon_url,
            tenant_domain: v.tenant_domain,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct WaddleAdminSpaceRefDto {
    pub(crate) space_jid: String,
    pub(crate) space_node: String,
    pub(crate) name: String,
    pub(crate) description: Option<String>,
    pub(crate) icon_url: Option<String>,
}

impl From<WaddleAdminSpaceRef> for WaddleAdminSpaceRefDto {
    fn from(v: WaddleAdminSpaceRef) -> Self {
        Self {
            space_jid: v.space_jid,
            space_node: v.space_node,
            name: v.name,
            description: v.description,
            icon_url: v.icon_url,
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct WaddleAdminSpacesUpdateArgsDto {
    pub(crate) space_jid: String,
    #[serde(default)]
    pub(crate) space_node: Option<String>,
    #[serde(default)]
    pub(crate) name: Option<String>,
    #[serde(default)]
    pub(crate) description: Option<String>,
    #[serde(default)]
    pub(crate) icon_url: Option<String>,
    #[serde(default)]
    pub(crate) tenant_domain: Option<String>,
}

impl From<WaddleAdminSpacesUpdateArgsDto> for WaddleAdminSpacesUpdateArgs {
    fn from(v: WaddleAdminSpacesUpdateArgsDto) -> Self {
        Self {
            space_jid: v.space_jid,
            space_node: v.space_node,
            name: v.name,
            description: v.description,
            icon_url: v.icon_url,
            tenant_domain: v.tenant_domain,
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct WaddleAdminSpacesMembersArgsDto {
    pub(crate) space_jid: String,
    #[serde(default)]
    pub(crate) space_node: Option<String>,
    #[serde(default)]
    pub(crate) page_size: Option<u32>,
    #[serde(default)]
    pub(crate) after_cursor: Option<String>,
    #[serde(default)]
    pub(crate) tenant_domain: Option<String>,
}

impl From<WaddleAdminSpacesMembersArgsDto> for WaddleAdminSpacesMembersArgs {
    fn from(v: WaddleAdminSpacesMembersArgsDto) -> Self {
        Self {
            space_jid: v.space_jid,
            space_node: v.space_node,
            page_size: v.page_size,
            after_cursor: v.after_cursor,
            tenant_domain: v.tenant_domain,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct WaddleAdminSpaceMemberEntryDto {
    pub(crate) jid: String,
    pub(crate) role: WaddleSpaceRoleDto,
}

impl From<WaddleAdminSpaceMemberEntry> for WaddleAdminSpaceMemberEntryDto {
    fn from(v: WaddleAdminSpaceMemberEntry) -> Self {
        Self {
            jid: v.jid,
            role: v.role.into(),
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct WaddleAdminSpacesMembersPageDto {
    pub(crate) entries: Vec<WaddleAdminSpaceMemberEntryDto>,
    pub(crate) next_cursor: Option<String>,
}

impl From<WaddleAdminSpacesMembersPage> for WaddleAdminSpacesMembersPageDto {
    fn from(v: WaddleAdminSpacesMembersPage) -> Self {
        Self {
            entries: v.entries.into_iter().map(Into::into).collect(),
            next_cursor: v.next_cursor,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct WaddleAdminSpacesSetRoleResultDto {
    pub(crate) member_jid: String,
    pub(crate) role: WaddleSpaceRoleDto,
}

impl From<WaddleAdminSpacesSetRoleResult> for WaddleAdminSpacesSetRoleResultDto {
    fn from(v: WaddleAdminSpacesSetRoleResult) -> Self {
        Self {
            member_jid: v.member_jid,
            role: v.role.into(),
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct WaddleAdminChannelsListArgsDto {
    pub(crate) space_jid: Option<String>,
    pub(crate) space_node: Option<String>,
    pub(crate) prefix: Option<String>,
    pub(crate) page_size: Option<u32>,
    pub(crate) after_cursor: Option<String>,
    pub(crate) tenant_domain: Option<String>,
}

impl From<WaddleAdminChannelsListArgsDto> for WaddleAdminChannelsListArgs {
    fn from(v: WaddleAdminChannelsListArgsDto) -> Self {
        Self {
            space_jid: v.space_jid,
            space_node: v.space_node,
            prefix: v.prefix,
            page_size: v.page_size,
            after_cursor: v.after_cursor,
            tenant_domain: v.tenant_domain,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct WaddleAdminChannelListEntryDto {
    pub(crate) channel_jid: String,
    pub(crate) name: String,
    pub(crate) topic: Option<String>,
    pub(crate) channel_type: String,
    pub(crate) is_public: bool,
    pub(crate) members_only: bool,
    pub(crate) password_protected: bool,
    pub(crate) occupant_count: u32,
    pub(crate) owner_count: u32,
    pub(crate) admin_count: u32,
    pub(crate) member_count: u32,
    pub(crate) outcast_count: u32,
}

impl From<WaddleAdminChannelListEntry> for WaddleAdminChannelListEntryDto {
    fn from(v: WaddleAdminChannelListEntry) -> Self {
        Self {
            channel_jid: v.channel_jid,
            name: v.name,
            topic: v.topic,
            channel_type: v.channel_type,
            is_public: v.is_public,
            members_only: v.members_only,
            password_protected: v.password_protected,
            occupant_count: v.occupant_count,
            owner_count: v.owner_count,
            admin_count: v.admin_count,
            member_count: v.member_count,
            outcast_count: v.outcast_count,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct WaddleAdminChannelsListPageDto {
    pub(crate) entries: Vec<WaddleAdminChannelListEntryDto>,
    pub(crate) next_cursor: Option<String>,
}

impl From<WaddleAdminChannelsListPage> for WaddleAdminChannelsListPageDto {
    fn from(v: WaddleAdminChannelsListPage) -> Self {
        Self {
            entries: v.entries.into_iter().map(Into::into).collect(),
            next_cursor: v.next_cursor,
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct WaddleAdminChannelsCreateArgsDto {
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) topic: Option<String>,
    #[serde(default)]
    pub(crate) channel_type: Option<String>,
    #[serde(default)]
    pub(crate) space_jid: Option<String>,
    #[serde(default)]
    pub(crate) space_node: Option<String>,
    #[serde(default)]
    pub(crate) is_public: Option<bool>,
    #[serde(default)]
    pub(crate) members_only: Option<bool>,
    #[serde(default)]
    pub(crate) password: Option<String>,
    #[serde(default)]
    pub(crate) tenant_domain: Option<String>,
}

impl From<WaddleAdminChannelsCreateArgsDto> for WaddleAdminChannelsCreateArgs {
    fn from(v: WaddleAdminChannelsCreateArgsDto) -> Self {
        Self {
            name: v.name,
            topic: v.topic,
            channel_type: v.channel_type,
            space_jid: v.space_jid,
            space_node: v.space_node,
            is_public: v.is_public,
            members_only: v.members_only,
            password: v.password,
            tenant_domain: v.tenant_domain,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct WaddleAdminChannelRefDto {
    pub(crate) channel_jid: String,
    pub(crate) name: String,
    pub(crate) topic: Option<String>,
    pub(crate) channel_type: String,
    pub(crate) is_public: bool,
    pub(crate) members_only: bool,
    pub(crate) password_protected: bool,
}

impl From<WaddleAdminChannelRef> for WaddleAdminChannelRefDto {
    fn from(v: WaddleAdminChannelRef) -> Self {
        Self {
            channel_jid: v.channel_jid,
            name: v.name,
            topic: v.topic,
            channel_type: v.channel_type,
            is_public: v.is_public,
            members_only: v.members_only,
            password_protected: v.password_protected,
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct WaddleAdminChannelsUpdateArgsDto {
    pub(crate) channel_jid: String,
    #[serde(default)]
    pub(crate) name: Option<String>,
    #[serde(default)]
    pub(crate) topic: Option<String>,
    #[serde(default)]
    pub(crate) channel_type: Option<String>,
    #[serde(default)]
    pub(crate) is_public: Option<bool>,
    #[serde(default)]
    pub(crate) members_only: Option<bool>,
    #[serde(default)]
    pub(crate) password: Option<String>,
    #[serde(default)]
    pub(crate) tenant_domain: Option<String>,
}

impl From<WaddleAdminChannelsUpdateArgsDto> for WaddleAdminChannelsUpdateArgs {
    fn from(v: WaddleAdminChannelsUpdateArgsDto) -> Self {
        Self {
            channel_jid: v.channel_jid,
            name: v.name,
            topic: v.topic,
            channel_type: v.channel_type,
            is_public: v.is_public,
            members_only: v.members_only,
            password: v.password,
            tenant_domain: v.tenant_domain,
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct WaddleAdminChannelsOccupantsArgsDto {
    pub(crate) channel_jid: String,
    #[serde(default)]
    pub(crate) page_size: Option<u32>,
    #[serde(default)]
    pub(crate) after_cursor: Option<String>,
    #[serde(default)]
    pub(crate) tenant_domain: Option<String>,
}

impl From<WaddleAdminChannelsOccupantsArgsDto> for WaddleAdminChannelsOccupantsArgs {
    fn from(v: WaddleAdminChannelsOccupantsArgsDto) -> Self {
        Self {
            channel_jid: v.channel_jid,
            page_size: v.page_size,
            after_cursor: v.after_cursor,
            tenant_domain: v.tenant_domain,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct WaddleAdminChannelOccupantEntryDto {
    pub(crate) nick: String,
    pub(crate) real_jid: String,
    pub(crate) role: WaddleMucRoleDto,
    pub(crate) affiliation: WaddleMucAffiliationDto,
}

impl From<WaddleAdminChannelOccupantEntry> for WaddleAdminChannelOccupantEntryDto {
    fn from(v: WaddleAdminChannelOccupantEntry) -> Self {
        Self {
            nick: v.nick,
            real_jid: v.real_jid,
            role: v.role.into(),
            affiliation: v.affiliation.into(),
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct WaddleAdminChannelsOccupantsPageDto {
    pub(crate) entries: Vec<WaddleAdminChannelOccupantEntryDto>,
    pub(crate) next_cursor: Option<String>,
}

impl From<WaddleAdminChannelsOccupantsPage> for WaddleAdminChannelsOccupantsPageDto {
    fn from(v: WaddleAdminChannelsOccupantsPage) -> Self {
        Self {
            entries: v.entries.into_iter().map(Into::into).collect(),
            next_cursor: v.next_cursor,
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct WaddleAdminChannelsAffiliationsArgsDto {
    pub(crate) channel_jid: String,
    #[serde(default)]
    pub(crate) filter: Option<WaddleMucAffiliationDto>,
    #[serde(default)]
    pub(crate) page_size: Option<u32>,
    #[serde(default)]
    pub(crate) after_cursor: Option<String>,
    #[serde(default)]
    pub(crate) tenant_domain: Option<String>,
}

impl From<WaddleAdminChannelsAffiliationsArgsDto> for WaddleAdminChannelsAffiliationsArgs {
    fn from(v: WaddleAdminChannelsAffiliationsArgsDto) -> Self {
        Self {
            channel_jid: v.channel_jid,
            filter: v.filter.map(Into::into),
            page_size: v.page_size,
            after_cursor: v.after_cursor,
            tenant_domain: v.tenant_domain,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct WaddleAdminChannelAffiliationEntryDto {
    pub(crate) jid: String,
    pub(crate) affiliation: WaddleMucAffiliationDto,
    pub(crate) reason: Option<String>,
}

impl From<WaddleAdminChannelAffiliationEntry> for WaddleAdminChannelAffiliationEntryDto {
    fn from(v: WaddleAdminChannelAffiliationEntry) -> Self {
        Self {
            jid: v.jid,
            affiliation: v.affiliation.into(),
            reason: v.reason,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct WaddleAdminChannelsAffiliationsPageDto {
    pub(crate) entries: Vec<WaddleAdminChannelAffiliationEntryDto>,
    pub(crate) next_cursor: Option<String>,
}

impl From<WaddleAdminChannelsAffiliationsPage> for WaddleAdminChannelsAffiliationsPageDto {
    fn from(v: WaddleAdminChannelsAffiliationsPage) -> Self {
        Self {
            entries: v.entries.into_iter().map(Into::into).collect(),
            next_cursor: v.next_cursor,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct WaddleAdminChannelsSetAffiliationResultDto {
    pub(crate) member_jid: String,
    pub(crate) affiliation: WaddleMucAffiliationDto,
}

impl From<WaddleAdminChannelsSetAffiliationResult> for WaddleAdminChannelsSetAffiliationResultDto {
    fn from(v: WaddleAdminChannelsSetAffiliationResult) -> Self {
        Self {
            member_jid: v.member_jid,
            affiliation: v.affiliation.into(),
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct WaddleAdminChannelsKickResultDto {
    pub(crate) occupant_jid: String,
}

impl From<WaddleAdminChannelsKickResult> for WaddleAdminChannelsKickResultDto {
    fn from(v: WaddleAdminChannelsKickResult) -> Self {
        Self {
            occupant_jid: v.occupant_jid,
        }
    }
}

// ── Account services, home server, roster, group DM, block list, invites ────

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct WaddleAccountServicesDto {
    pub(crate) muc: String,
    pub(crate) spaces: String,
    pub(crate) push: Option<String>,
    pub(crate) community: Option<String>,
    pub(crate) calls: Option<String>,
    pub(crate) discovered_muc: Option<String>,
    pub(crate) discovered_spaces: Option<String>,
    pub(crate) components: Vec<String>,
}

impl From<WaddleAccountServices> for WaddleAccountServicesDto {
    fn from(v: WaddleAccountServices) -> Self {
        Self {
            muc: v.muc,
            spaces: v.spaces,
            push: v.push,
            community: v.community,
            calls: v.calls,
            discovered_muc: v.discovered_muc,
            discovered_spaces: v.discovered_spaces,
            components: v.components,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct WaddleJidPartsDto {
    pub(crate) localpart: Option<String>,
    pub(crate) domain: String,
    pub(crate) resource: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WaddleHomeServerSourceDto {
    HostMetaJson,
    HostMetaXrd,
    Domain,
}

impl From<WaddleHomeServerSource> for WaddleHomeServerSourceDto {
    fn from(v: WaddleHomeServerSource) -> Self {
        match v {
            WaddleHomeServerSource::HostMetaJson => Self::HostMetaJson,
            WaddleHomeServerSource::HostMetaXrd => Self::HostMetaXrd,
            WaddleHomeServerSource::Domain => Self::Domain,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct WaddleHomeServerLookupStartDto {
    pub(crate) domain: String,
    pub(crate) host_meta_json_url: String,
    pub(crate) host_meta_xrd_url: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct WaddleDiscoveredHomeServerDto {
    pub(crate) origin: String,
    pub(crate) websocket_url: Option<String>,
    pub(crate) source: WaddleHomeServerSourceDto,
}

impl From<WaddleDiscoveredHomeServer> for WaddleDiscoveredHomeServerDto {
    fn from(v: WaddleDiscoveredHomeServer) -> Self {
        Self {
            origin: v.origin,
            websocket_url: v.websocket_url,
            source: v.source.into(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct WaddleRosterContactDto {
    pub(crate) jid: String,
    pub(crate) name: Option<String>,
    pub(crate) receives_our_presence: bool,
}

impl From<WaddleRosterContact> for WaddleRosterContactDto {
    fn from(v: WaddleRosterContact) -> Self {
        Self {
            jid: v.jid,
            name: v.name,
            receives_our_presence: v.receives_our_presence,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WaddleGroupDmHistoryAccessDto {
    FromJoin,
    Full,
}

impl From<WaddleGroupDmHistoryAccessDto> for WaddleGroupDmHistoryAccess {
    fn from(v: WaddleGroupDmHistoryAccessDto) -> Self {
        match v {
            WaddleGroupDmHistoryAccessDto::FromJoin => Self::FromJoin,
            WaddleGroupDmHistoryAccessDto::Full => Self::Full,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct WaddleInCallPresenceFlagsDto {
    pub(crate) hand_raised: bool,
    pub(crate) muted: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum WaddleBlockListChangeDto {
    Blocked { jids: Vec<String> },
    Unblocked { jids: Vec<String> },
    UnblockedAll,
}

impl From<WaddleBlockListChange> for WaddleBlockListChangeDto {
    fn from(v: WaddleBlockListChange) -> Self {
        match v {
            WaddleBlockListChange::Blocked { jids } => Self::Blocked {
                jids: jids.into_iter().map(|j| j.to_string()).collect(),
            },
            WaddleBlockListChange::Unblocked { jids } => Self::Unblocked {
                jids: jids.into_iter().map(|j| j.to_string()).collect(),
            },
            WaddleBlockListChange::UnblockedAll => Self::UnblockedAll,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct WaddleMucInvitationContinuationDto {
    pub(crate) thread: Option<String>,
}

impl From<WaddleMucInvitationContinuation> for WaddleMucInvitationContinuationDto {
    fn from(v: WaddleMucInvitationContinuation) -> Self {
        Self { thread: v.thread }
    }
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct WaddleMucInvitationDto {
    pub(crate) room: String,
    pub(crate) inviter: String,
    pub(crate) reason: Option<String>,
    pub(crate) password: Option<String>,
    pub(crate) continuation: Option<WaddleMucInvitationContinuationDto>,
}

impl From<WaddleMucInvitation> for WaddleMucInvitationDto {
    fn from(v: WaddleMucInvitation) -> Self {
        Self {
            room: v.room.to_string(),
            inviter: v.inviter.to_string(),
            reason: v.reason,
            password: v.password,
            continuation: v.continuation.map(Into::into),
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct WaddleMucInvitationDeclineDto {
    pub(crate) room: String,
    pub(crate) invitee: String,
    pub(crate) reason: Option<String>,
}

impl From<WaddleMucInvitationDecline> for WaddleMucInvitationDeclineDto {
    fn from(v: WaddleMucInvitationDecline) -> Self {
        Self {
            room: v.room.to_string(),
            invitee: v.invitee.to_string(),
            reason: v.reason,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum WaddleMucInvitationEventDto {
    Invited {
        invitation: WaddleMucInvitationDto,
    },
    Declined {
        decline: WaddleMucInvitationDeclineDto,
    },
}

impl From<WaddleMucInvitationEvent> for WaddleMucInvitationEventDto {
    fn from(v: WaddleMucInvitationEvent) -> Self {
        match v {
            WaddleMucInvitationEvent::Invited { invitation } => Self::Invited {
                invitation: invitation.into(),
            },
            WaddleMucInvitationEvent::Declined { decline } => Self::Declined {
                decline: decline.into(),
            },
        }
    }
}

// ── Remote spaces & space images ─────────────────────────────────────────────

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct WaddleSpaceAddressDto {
    pub(crate) service: String,
    pub(crate) node: String,
}

impl From<WaddleSpaceAddress> for WaddleSpaceAddressDto {
    fn from(v: WaddleSpaceAddress) -> Self {
        Self {
            service: v.service.to_string(),
            node: v.node,
        }
    }
}

impl TryFrom<WaddleSpaceAddressDto> for WaddleSpaceAddress {
    type Error = WaddleError;

    fn try_from(v: WaddleSpaceAddressDto) -> Result<Self, Self::Error> {
        Ok(Self {
            service: v.service.parse().map_err(|_| WaddleError::InvalidJid)?,
            node: v.node,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct WaddleRemoteRoomDto {
    pub(crate) jid: String,
    pub(crate) name: Option<String>,
    pub(crate) joinable: bool,
}

impl From<WaddleRemoteRoom> for WaddleRemoteRoomDto {
    fn from(v: WaddleRemoteRoom) -> Self {
        Self {
            jid: v.jid.to_string(),
            name: v.name,
            joinable: v.joinable,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct WaddleRemoteSpaceDto {
    pub(crate) address: WaddleSpaceAddressDto,
    pub(crate) title: Option<String>,
    pub(crate) description: Option<String>,
    pub(crate) rooms: Option<Vec<WaddleRemoteRoomDto>>,
}

impl From<WaddleRemoteSpace> for WaddleRemoteSpaceDto {
    fn from(v: WaddleRemoteSpace) -> Self {
        Self {
            address: v.address.into(),
            title: v.title,
            description: v.description,
            rooms: v
                .rooms
                .map(|rooms| rooms.into_iter().map(Into::into).collect()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct WaddleServerListingDto {
    pub(crate) domain: String,
    pub(crate) muc_service: Option<String>,
    pub(crate) spaces_service: Option<String>,
    pub(crate) spaces: Vec<WaddleRemoteSpaceDto>,
    pub(crate) loose_rooms: Vec<WaddleRemoteRoomDto>,
}

impl From<WaddleServerListing> for WaddleServerListingDto {
    fn from(v: WaddleServerListing) -> Self {
        Self {
            domain: v.domain,
            muc_service: v.muc_service.map(|j| j.to_string()),
            spaces_service: v.spaces_service.map(|j| j.to_string()),
            spaces: v.spaces.into_iter().map(Into::into).collect(),
            loose_rooms: v.loose_rooms.into_iter().map(Into::into).collect(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct WaddleFollowedRoomDto {
    pub(crate) jid: String,
    #[serde(default)]
    pub(crate) name: Option<String>,
}

impl From<WaddleFollowedRoom> for WaddleFollowedRoomDto {
    fn from(v: WaddleFollowedRoom) -> Self {
        Self {
            jid: v.jid.to_string(),
            name: v.name,
        }
    }
}

impl TryFrom<WaddleFollowedRoomDto> for WaddleFollowedRoom {
    type Error = WaddleError;

    fn try_from(v: WaddleFollowedRoomDto) -> Result<Self, Self::Error> {
        Ok(Self {
            jid: v.jid.parse().map_err(|_| WaddleError::InvalidJid)?,
            name: v.name,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct WaddleFollowedSpaceDto {
    pub(crate) address: WaddleSpaceAddressDto,
    #[serde(default)]
    pub(crate) name: Option<String>,
    #[serde(default)]
    pub(crate) subscription_id: Option<String>,
    #[serde(default)]
    pub(crate) rooms: Vec<WaddleFollowedRoomDto>,
    #[serde(default)]
    pub(crate) join_new: bool,
}

impl From<WaddleFollowedSpace> for WaddleFollowedSpaceDto {
    fn from(v: WaddleFollowedSpace) -> Self {
        Self {
            address: v.address.into(),
            name: v.name,
            subscription_id: v.subscription_id,
            rooms: v.rooms.into_iter().map(Into::into).collect(),
            join_new: v.join_new,
        }
    }
}

impl TryFrom<WaddleFollowedSpaceDto> for WaddleFollowedSpace {
    type Error = WaddleError;

    fn try_from(v: WaddleFollowedSpaceDto) -> Result<Self, Self::Error> {
        Ok(Self {
            address: v.address.try_into()?,
            name: v.name,
            subscription_id: v.subscription_id,
            rooms: v
                .rooms
                .into_iter()
                .map(TryInto::try_into)
                .collect::<Result<Vec<_>, _>>()?,
            join_new: v.join_new,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[allow(clippy::enum_variant_names)]
pub(crate) enum WaddleRemoteSpaceEventDto {
    RoomAdded {
        space: WaddleSpaceAddressDto,
        room: String,
        name: Option<String>,
        joined: bool,
    },
    RoomRemoved {
        space: WaddleSpaceAddressDto,
        room: String,
    },
    RoomRenamed {
        space: WaddleSpaceAddressDto,
        room: String,
        name: Option<String>,
    },
}

impl From<WaddleRemoteSpaceEvent> for WaddleRemoteSpaceEventDto {
    fn from(v: WaddleRemoteSpaceEvent) -> Self {
        match v {
            WaddleRemoteSpaceEvent::RoomAdded {
                space,
                room,
                name,
                joined,
            } => Self::RoomAdded {
                space: space.into(),
                room: room.to_string(),
                name,
                joined,
            },
            WaddleRemoteSpaceEvent::RoomRemoved { space, room } => Self::RoomRemoved {
                space: space.into(),
                room: room.to_string(),
            },
            WaddleRemoteSpaceEvent::RoomRenamed { space, room, name } => Self::RoomRenamed {
                space: space.into(),
                room: room.to_string(),
                name,
            },
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub(crate) struct WaddleAddOutcomeDto {
    pub(crate) followed: Vec<WaddleSpaceAddressDto>,
    pub(crate) joined: Vec<String>,
    pub(crate) failed: Vec<String>,
    pub(crate) other_server: Vec<String>,
}

impl From<WaddleAddOutcome> for WaddleAddOutcomeDto {
    fn from(v: WaddleAddOutcome) -> Self {
        Self {
            followed: v.followed.into_iter().map(Into::into).collect(),
            joined: v.joined.into_iter().map(|j| j.to_string()).collect(),
            failed: v.failed.into_iter().map(|j| j.to_string()).collect(),
            other_server: v.other_server.into_iter().map(|j| j.to_string()).collect(),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub(crate) struct WaddleRemovalOutcomeDto {
    pub(crate) unfollowed: Vec<WaddleSpaceAddressDto>,
    pub(crate) unsubscribe_failed: Vec<WaddleSpaceAddressDto>,
    pub(crate) removed: Vec<String>,
    pub(crate) failed: Vec<String>,
}

impl From<WaddleRemovalOutcome> for WaddleRemovalOutcomeDto {
    fn from(v: WaddleRemovalOutcome) -> Self {
        Self {
            unfollowed: v.unfollowed.into_iter().map(Into::into).collect(),
            unsubscribe_failed: v.unsubscribe_failed.into_iter().map(Into::into).collect(),
            removed: v.removed.into_iter().map(|j| j.to_string()).collect(),
            failed: v.failed.into_iter().map(|j| j.to_string()).collect(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WaddleSpaceImageKindDto {
    Avatar,
    Banner,
}

impl From<WaddleSpaceImageKindDto> for WaddleSpaceImageKind {
    fn from(v: WaddleSpaceImageKindDto) -> Self {
        match v {
            WaddleSpaceImageKindDto::Avatar => Self::Avatar,
            WaddleSpaceImageKindDto::Banner => Self::Banner,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub(crate) struct WaddleSpaceImagesDto {
    pub(crate) avatar_url: Option<String>,
    pub(crate) banner_url: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct WaddleSpaceImageDto {
    pub(crate) url: String,
    pub(crate) content_type: String,
    pub(crate) bytes: u32,
    pub(crate) id: String,
}

impl From<WaddleSpaceImageDto> for WaddleSpaceImage {
    fn from(v: WaddleSpaceImageDto) -> Self {
        Self {
            url: v.url,
            content_type: v.content_type,
            bytes: v.bytes,
            id: v.id,
        }
    }
}

// ── Social feed, stories, calendar, event planning & call lifecycle ─────────

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WaddleFeedSourceDto {
    Mood,
    Activity,
    Tune,
    Avatar,
    Profile,
    EventReply,
    Other,
}

impl From<WaddleFeedSource> for WaddleFeedSourceDto {
    fn from(v: WaddleFeedSource) -> Self {
        match v {
            WaddleFeedSource::Mood => Self::Mood,
            WaddleFeedSource::Activity => Self::Activity,
            WaddleFeedSource::Tune => Self::Tune,
            WaddleFeedSource::Avatar => Self::Avatar,
            WaddleFeedSource::Profile => Self::Profile,
            WaddleFeedSource::EventReply => Self::EventReply,
            WaddleFeedSource::Other => Self::Other,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct WaddleFeedEntryDto {
    pub(crate) id: String,
    pub(crate) title: Option<String>,
    pub(crate) body: String,
    pub(crate) author: Option<String>,
    pub(crate) published_ms: Option<i64>,
    pub(crate) link: Option<String>,
    pub(crate) source: Option<WaddleFeedSourceDto>,
}

impl From<WaddleFeedEntry> for WaddleFeedEntryDto {
    fn from(v: WaddleFeedEntry) -> Self {
        Self {
            id: v.id,
            title: v.title,
            body: v.body,
            author: v.author,
            published_ms: v.published_ms,
            link: v.link,
            source: v.source.map(Into::into),
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct WaddleFeedPostDto {
    #[serde(default)]
    pub(crate) title: Option<String>,
    pub(crate) body: String,
    #[serde(default)]
    pub(crate) link: Option<String>,
}

impl From<WaddleFeedPostDto> for WaddleFeedPost {
    fn from(v: WaddleFeedPostDto) -> Self {
        Self {
            title: v.title,
            body: v.body,
            link: v.link,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct WaddleStoryDto {
    pub(crate) id: String,
    pub(crate) body: Option<String>,
    pub(crate) media_url: String,
    pub(crate) media_type: Option<String>,
    pub(crate) author: Option<String>,
    pub(crate) posted_ms: Option<i64>,
    pub(crate) expires_ms: Option<i64>,
}

impl From<WaddleStory> for WaddleStoryDto {
    fn from(v: WaddleStory) -> Self {
        Self {
            id: v.id,
            body: v.body,
            media_url: v.media_url,
            media_type: v.media_type,
            author: v.author,
            posted_ms: v.posted_ms,
            expires_ms: v.expires_ms,
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct WaddleStoryPostDto {
    #[serde(default)]
    pub(crate) body: Option<String>,
    pub(crate) media_url: String,
    #[serde(default)]
    pub(crate) media_type: Option<String>,
    #[serde(default)]
    pub(crate) expiry_hours: Option<u32>,
}

impl From<WaddleStoryPostDto> for WaddleStoryPost {
    fn from(v: WaddleStoryPostDto) -> Self {
        Self {
            body: v.body,
            media_url: v.media_url,
            media_type: v.media_type,
            expiry_hours: v.expiry_hours,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct WaddleStoryReadDto {
    pub(crate) story_id: String,
    pub(crate) read_at_ms: i64,
}

impl From<WaddleStoryRead> for WaddleStoryReadDto {
    fn from(v: WaddleStoryRead) -> Self {
        Self {
            story_id: v.story_id,
            read_at_ms: v.read_at_ms,
        }
    }
}

impl From<WaddleStoryReadDto> for WaddleStoryRead {
    fn from(v: WaddleStoryReadDto) -> Self {
        Self {
            story_id: v.story_id,
            read_at_ms: v.read_at_ms,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct WaddleStoryReactionDto {
    pub(crate) emoji: String,
    pub(crate) count: u32,
}

impl From<WaddleStoryReaction> for WaddleStoryReactionDto {
    fn from(v: WaddleStoryReaction) -> Self {
        Self {
            emoji: v.emoji,
            count: v.count,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct WaddleStoryReactionsDto {
    pub(crate) reactions: Vec<WaddleStoryReactionDto>,
    pub(crate) mine: Vec<String>,
}

impl From<WaddleStoryReactions> for WaddleStoryReactionsDto {
    fn from(v: WaddleStoryReactions) -> Self {
        Self {
            reactions: v.reactions.into_iter().map(Into::into).collect(),
            mine: v.mine,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum WaddleCalendarDateDto {
    Date { date: String },
    DateTime { timestamp_ms: i64 },
}

impl From<WaddleCalendarDate> for WaddleCalendarDateDto {
    fn from(v: WaddleCalendarDate) -> Self {
        match v {
            WaddleCalendarDate::Date { date } => Self::Date { date },
            WaddleCalendarDate::DateTime { timestamp_ms } => Self::DateTime { timestamp_ms },
        }
    }
}

impl From<WaddleCalendarDateDto> for WaddleCalendarDate {
    fn from(v: WaddleCalendarDateDto) -> Self {
        match v {
            WaddleCalendarDateDto::Date { date } => Self::Date { date },
            WaddleCalendarDateDto::DateTime { timestamp_ms } => Self::DateTime { timestamp_ms },
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WaddleEventParticipationDto {
    NeedsAction,
    Accepted,
    Declined,
    Tentative,
}

impl From<WaddleEventParticipation> for WaddleEventParticipationDto {
    fn from(v: WaddleEventParticipation) -> Self {
        match v {
            WaddleEventParticipation::NeedsAction => Self::NeedsAction,
            WaddleEventParticipation::Accepted => Self::Accepted,
            WaddleEventParticipation::Declined => Self::Declined,
            WaddleEventParticipation::Tentative => Self::Tentative,
        }
    }
}

impl From<WaddleEventParticipationDto> for WaddleEventParticipation {
    fn from(v: WaddleEventParticipationDto) -> Self {
        match v {
            WaddleEventParticipationDto::NeedsAction => Self::NeedsAction,
            WaddleEventParticipationDto::Accepted => Self::Accepted,
            WaddleEventParticipationDto::Declined => Self::Declined,
            WaddleEventParticipationDto::Tentative => Self::Tentative,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WaddleRecurrenceFrequencyDto {
    Daily,
    Weekly,
    Monthly,
    Yearly,
}

impl From<WaddleRecurrenceFrequency> for WaddleRecurrenceFrequencyDto {
    fn from(v: WaddleRecurrenceFrequency) -> Self {
        match v {
            WaddleRecurrenceFrequency::Daily => Self::Daily,
            WaddleRecurrenceFrequency::Weekly => Self::Weekly,
            WaddleRecurrenceFrequency::Monthly => Self::Monthly,
            WaddleRecurrenceFrequency::Yearly => Self::Yearly,
        }
    }
}

impl From<WaddleRecurrenceFrequencyDto> for WaddleRecurrenceFrequency {
    fn from(v: WaddleRecurrenceFrequencyDto) -> Self {
        match v {
            WaddleRecurrenceFrequencyDto::Daily => Self::Daily,
            WaddleRecurrenceFrequencyDto::Weekly => Self::Weekly,
            WaddleRecurrenceFrequencyDto::Monthly => Self::Monthly,
            WaddleRecurrenceFrequencyDto::Yearly => Self::Yearly,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WaddleWeekdayDto {
    Sunday,
    Monday,
    Tuesday,
    Wednesday,
    Thursday,
    Friday,
    Saturday,
}

impl From<WaddleWeekday> for WaddleWeekdayDto {
    fn from(v: WaddleWeekday) -> Self {
        match v {
            WaddleWeekday::Sunday => Self::Sunday,
            WaddleWeekday::Monday => Self::Monday,
            WaddleWeekday::Tuesday => Self::Tuesday,
            WaddleWeekday::Wednesday => Self::Wednesday,
            WaddleWeekday::Thursday => Self::Thursday,
            WaddleWeekday::Friday => Self::Friday,
            WaddleWeekday::Saturday => Self::Saturday,
        }
    }
}

impl From<WaddleWeekdayDto> for WaddleWeekday {
    fn from(v: WaddleWeekdayDto) -> Self {
        match v {
            WaddleWeekdayDto::Sunday => Self::Sunday,
            WaddleWeekdayDto::Monday => Self::Monday,
            WaddleWeekdayDto::Tuesday => Self::Tuesday,
            WaddleWeekdayDto::Wednesday => Self::Wednesday,
            WaddleWeekdayDto::Thursday => Self::Thursday,
            WaddleWeekdayDto::Friday => Self::Friday,
            WaddleWeekdayDto::Saturday => Self::Saturday,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum WaddleRecurrenceEndDto {
    Never,
    Count { count: u32 },
    Until { timestamp_ms: i64 },
}

impl From<WaddleRecurrenceEnd> for WaddleRecurrenceEndDto {
    fn from(v: WaddleRecurrenceEnd) -> Self {
        match v {
            WaddleRecurrenceEnd::Never => Self::Never,
            WaddleRecurrenceEnd::Count { count } => Self::Count { count },
            WaddleRecurrenceEnd::Until { timestamp_ms } => Self::Until { timestamp_ms },
        }
    }
}

impl From<WaddleRecurrenceEndDto> for WaddleRecurrenceEnd {
    fn from(v: WaddleRecurrenceEndDto) -> Self {
        match v {
            WaddleRecurrenceEndDto::Never => Self::Never,
            WaddleRecurrenceEndDto::Count { count } => Self::Count { count },
            WaddleRecurrenceEndDto::Until { timestamp_ms } => Self::Until { timestamp_ms },
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct WaddleRecurrenceDto {
    pub(crate) frequency: WaddleRecurrenceFrequencyDto,
    #[serde(default = "default_interval")]
    pub(crate) interval: u32,
    #[serde(default)]
    pub(crate) weekdays: Vec<WaddleWeekdayDto>,
    #[serde(default)]
    pub(crate) month_days: Vec<i32>,
    pub(crate) end: WaddleRecurrenceEndDto,
}

fn default_interval() -> u32 {
    1
}

impl From<WaddleRecurrence> for WaddleRecurrenceDto {
    fn from(v: WaddleRecurrence) -> Self {
        Self {
            frequency: v.frequency.into(),
            interval: v.interval,
            weekdays: v.weekdays.into_iter().map(Into::into).collect(),
            month_days: v.month_days,
            end: v.end.into(),
        }
    }
}

impl From<WaddleRecurrenceDto> for WaddleRecurrence {
    fn from(v: WaddleRecurrenceDto) -> Self {
        Self {
            frequency: v.frequency.into(),
            interval: v.interval,
            weekdays: v.weekdays.into_iter().map(Into::into).collect(),
            month_days: v.month_days,
            end: v.end.into(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct WaddleEventOverrideDto {
    pub(crate) recurrence_id: WaddleCalendarDateDto,
    #[serde(default)]
    pub(crate) summary: Option<String>,
    #[serde(default)]
    pub(crate) description: Option<String>,
    #[serde(default)]
    pub(crate) location: Option<String>,
    #[serde(default)]
    pub(crate) start: Option<WaddleCalendarDateDto>,
    #[serde(default)]
    pub(crate) end: Option<WaddleCalendarDateDto>,
}

impl From<WaddleEventOverride> for WaddleEventOverrideDto {
    fn from(v: WaddleEventOverride) -> Self {
        Self {
            recurrence_id: v.recurrence_id.into(),
            summary: v.summary,
            description: v.description,
            location: v.location,
            start: v.start.map(Into::into),
            end: v.end.map(Into::into),
        }
    }
}

impl From<WaddleEventOverrideDto> for WaddleEventOverride {
    fn from(v: WaddleEventOverrideDto) -> Self {
        Self {
            recurrence_id: v.recurrence_id.into(),
            summary: v.summary,
            description: v.description,
            location: v.location,
            start: v.start.map(Into::into),
            end: v.end.map(Into::into),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct WaddleEventAttendeeDto {
    pub(crate) uri: String,
    pub(crate) status: WaddleEventParticipationDto,
}

impl From<WaddleEventAttendee> for WaddleEventAttendeeDto {
    fn from(v: WaddleEventAttendee) -> Self {
        Self {
            uri: v.uri,
            status: v.status.into(),
        }
    }
}

impl From<WaddleEventAttendeeDto> for WaddleEventAttendee {
    fn from(v: WaddleEventAttendeeDto) -> Self {
        Self {
            uri: v.uri,
            status: v.status.into(),
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct WaddleEventDto {
    pub(crate) id: String,
    pub(crate) uid: String,
    pub(crate) summary: String,
    pub(crate) description: Option<String>,
    pub(crate) location: Option<String>,
    pub(crate) organizer: Option<String>,
    pub(crate) workspace_room: Option<String>,
    pub(crate) start: Option<WaddleCalendarDateDto>,
    pub(crate) end: Option<WaddleCalendarDateDto>,
    pub(crate) attendees: Vec<WaddleEventAttendeeDto>,
    pub(crate) recurrence: Option<WaddleRecurrenceDto>,
    pub(crate) excluded: Vec<WaddleCalendarDateDto>,
    pub(crate) overrides: Vec<WaddleEventOverrideDto>,
}

impl From<WaddleEvent> for WaddleEventDto {
    fn from(v: WaddleEvent) -> Self {
        Self {
            id: v.id,
            uid: v.uid,
            summary: v.summary,
            description: v.description,
            location: v.location,
            organizer: v.organizer,
            workspace_room: v.workspace_room,
            start: v.start.map(Into::into),
            end: v.end.map(Into::into),
            attendees: v.attendees.into_iter().map(Into::into).collect(),
            recurrence: v.recurrence.map(Into::into),
            excluded: v.excluded.into_iter().map(Into::into).collect(),
            overrides: v.overrides.into_iter().map(Into::into).collect(),
        }
    }
}

impl From<WaddleEventDto> for WaddleEvent {
    fn from(v: WaddleEventDto) -> Self {
        Self {
            id: v.id,
            uid: v.uid,
            summary: v.summary,
            description: v.description,
            location: v.location,
            organizer: v.organizer,
            workspace_room: v.workspace_room,
            start: v.start.map(Into::into),
            end: v.end.map(Into::into),
            attendees: v.attendees.into_iter().map(Into::into).collect(),
            recurrence: v.recurrence.map(Into::into),
            excluded: v.excluded.into_iter().map(Into::into).collect(),
            overrides: v.overrides.into_iter().map(Into::into).collect(),
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct WaddleEventOccurrenceDto {
    pub(crate) recurrence_id: Option<WaddleCalendarDateDto>,
    pub(crate) start: WaddleCalendarDateDto,
    pub(crate) end: Option<WaddleCalendarDateDto>,
    pub(crate) summary: String,
    pub(crate) description: Option<String>,
    pub(crate) location: Option<String>,
}

impl From<WaddleEventOccurrence> for WaddleEventOccurrenceDto {
    fn from(v: WaddleEventOccurrence) -> Self {
        Self {
            recurrence_id: v.recurrence_id.map(Into::into),
            start: v.start.into(),
            end: v.end.map(Into::into),
            summary: v.summary,
            description: v.description,
            location: v.location,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WaddlePlanningKindDto {
    Event,
    Link,
    Task,
    Itinerary,
    Decision,
    Travel,
    Expense,
    Poll,
    Vote,
    Attendance,
}

impl From<WaddlePlanningKind> for WaddlePlanningKindDto {
    fn from(v: WaddlePlanningKind) -> Self {
        match v {
            WaddlePlanningKind::Event => Self::Event,
            WaddlePlanningKind::Link => Self::Link,
            WaddlePlanningKind::Task => Self::Task,
            WaddlePlanningKind::Itinerary => Self::Itinerary,
            WaddlePlanningKind::Decision => Self::Decision,
            WaddlePlanningKind::Travel => Self::Travel,
            WaddlePlanningKind::Expense => Self::Expense,
            WaddlePlanningKind::Poll => Self::Poll,
            WaddlePlanningKind::Vote => Self::Vote,
            WaddlePlanningKind::Attendance => Self::Attendance,
        }
    }
}

impl From<WaddlePlanningKindDto> for WaddlePlanningKind {
    fn from(v: WaddlePlanningKindDto) -> Self {
        match v {
            WaddlePlanningKindDto::Event => Self::Event,
            WaddlePlanningKindDto::Link => Self::Link,
            WaddlePlanningKindDto::Task => Self::Task,
            WaddlePlanningKindDto::Itinerary => Self::Itinerary,
            WaddlePlanningKindDto::Decision => Self::Decision,
            WaddlePlanningKindDto::Travel => Self::Travel,
            WaddlePlanningKindDto::Expense => Self::Expense,
            WaddlePlanningKindDto::Poll => Self::Poll,
            WaddlePlanningKindDto::Vote => Self::Vote,
            WaddlePlanningKindDto::Attendance => Self::Attendance,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WaddleAttendanceStatusDto {
    Invited,
    Interested,
    Going,
    Declined,
}

impl From<WaddleAttendanceStatus> for WaddleAttendanceStatusDto {
    fn from(v: WaddleAttendanceStatus) -> Self {
        match v {
            WaddleAttendanceStatus::Invited => Self::Invited,
            WaddleAttendanceStatus::Interested => Self::Interested,
            WaddleAttendanceStatus::Going => Self::Going,
            WaddleAttendanceStatus::Declined => Self::Declined,
        }
    }
}

impl From<WaddleAttendanceStatusDto> for WaddleAttendanceStatus {
    fn from(v: WaddleAttendanceStatusDto) -> Self {
        match v {
            WaddleAttendanceStatusDto::Invited => Self::Invited,
            WaddleAttendanceStatusDto::Interested => Self::Interested,
            WaddleAttendanceStatusDto::Going => Self::Going,
            WaddleAttendanceStatusDto::Declined => Self::Declined,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WaddlePlanningStatusDto {
    Proposed,
    Confirmed,
    Cancelled,
}

impl From<WaddlePlanningStatus> for WaddlePlanningStatusDto {
    fn from(v: WaddlePlanningStatus) -> Self {
        match v {
            WaddlePlanningStatus::Proposed => Self::Proposed,
            WaddlePlanningStatus::Confirmed => Self::Confirmed,
            WaddlePlanningStatus::Cancelled => Self::Cancelled,
        }
    }
}

impl From<WaddlePlanningStatusDto> for WaddlePlanningStatus {
    fn from(v: WaddlePlanningStatusDto) -> Self {
        match v {
            WaddlePlanningStatusDto::Proposed => Self::Proposed,
            WaddlePlanningStatusDto::Confirmed => Self::Confirmed,
            WaddlePlanningStatusDto::Cancelled => Self::Cancelled,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct WaddlePlanningOptionDto {
    pub(crate) id: String,
    pub(crate) label: String,
}

impl From<WaddlePlanningOption> for WaddlePlanningOptionDto {
    fn from(v: WaddlePlanningOption) -> Self {
        Self {
            id: v.id,
            label: v.label,
        }
    }
}

impl From<WaddlePlanningOptionDto> for WaddlePlanningOption {
    fn from(v: WaddlePlanningOptionDto) -> Self {
        Self {
            id: v.id,
            label: v.label,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct WaddlePlanningItemDto {
    pub(crate) id: String,
    pub(crate) kind: WaddlePlanningKindDto,
    #[serde(default)]
    pub(crate) author: Option<String>,
    pub(crate) title: String,
    #[serde(default)]
    pub(crate) description: Option<String>,
    #[serde(default)]
    pub(crate) url: Option<String>,
    #[serde(default)]
    pub(crate) category: Option<String>,
    #[serde(default)]
    pub(crate) location: Option<String>,
    #[serde(default)]
    pub(crate) timezone: Option<String>,
    #[serde(default)]
    pub(crate) starts_at: Option<i64>,
    #[serde(default)]
    pub(crate) ends_at: Option<i64>,
    #[serde(default)]
    pub(crate) assignee: Option<String>,
    #[serde(default)]
    pub(crate) completed: bool,
    #[serde(default)]
    pub(crate) pinned: bool,
    #[serde(default)]
    pub(crate) amount_minor: Option<i64>,
    #[serde(default)]
    pub(crate) currency: Option<String>,
    #[serde(default)]
    pub(crate) participants: Vec<String>,
    #[serde(default)]
    pub(crate) options: Vec<WaddlePlanningOptionDto>,
    #[serde(default)]
    pub(crate) selections: Vec<String>,
    #[serde(default)]
    pub(crate) subject: Option<String>,
    #[serde(default)]
    pub(crate) attendance: Option<WaddleAttendanceStatusDto>,
    #[serde(default)]
    pub(crate) status: Option<WaddlePlanningStatusDto>,
}

impl From<WaddlePlanningItem> for WaddlePlanningItemDto {
    fn from(v: WaddlePlanningItem) -> Self {
        Self {
            id: v.id,
            kind: v.kind.into(),
            author: v.author,
            title: v.title,
            description: v.description,
            url: v.url,
            category: v.category,
            location: v.location,
            timezone: v.timezone,
            starts_at: v.starts_at,
            ends_at: v.ends_at,
            assignee: v.assignee,
            completed: v.completed,
            pinned: v.pinned,
            amount_minor: v.amount_minor,
            currency: v.currency,
            participants: v.participants,
            options: v.options.into_iter().map(Into::into).collect(),
            selections: v.selections,
            subject: v.subject,
            attendance: v.attendance.map(Into::into),
            status: v.status.map(Into::into),
        }
    }
}

impl From<WaddlePlanningItemDto> for WaddlePlanningItem {
    fn from(v: WaddlePlanningItemDto) -> Self {
        Self {
            id: v.id,
            kind: v.kind.into(),
            author: v.author,
            title: v.title,
            description: v.description,
            url: v.url,
            category: v.category,
            location: v.location,
            timezone: v.timezone,
            starts_at: v.starts_at,
            ends_at: v.ends_at,
            assignee: v.assignee,
            completed: v.completed,
            pinned: v.pinned,
            amount_minor: v.amount_minor,
            currency: v.currency,
            participants: v.participants,
            options: v.options.into_iter().map(Into::into).collect(),
            selections: v.selections,
            subject: v.subject,
            attendance: v.attendance.map(Into::into),
            status: v.status.map(Into::into),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WaddleCallLifecycleKindDto {
    Dm,
    Muc,
}

impl From<WaddleCallLifecycleKindDto> for WaddleCallLifecycleKind {
    fn from(v: WaddleCallLifecycleKindDto) -> Self {
        match v {
            WaddleCallLifecycleKindDto::Dm => Self::Dm,
            WaddleCallLifecycleKindDto::Muc => Self::Muc,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WaddleCallSetupOutcomeDto {
    Proposed,
    Accepted,
    Declined,
    Timeout,
    Failed,
}

impl From<WaddleCallSetupOutcomeDto> for WaddleCallSetupOutcome {
    fn from(v: WaddleCallSetupOutcomeDto) -> Self {
        match v {
            WaddleCallSetupOutcomeDto::Proposed => Self::Proposed,
            WaddleCallSetupOutcomeDto::Accepted => Self::Accepted,
            WaddleCallSetupOutcomeDto::Declined => Self::Declined,
            WaddleCallSetupOutcomeDto::Timeout => Self::Timeout,
            WaddleCallSetupOutcomeDto::Failed => Self::Failed,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WaddleCallEndReasonDto {
    Hangup,
    PeerLeft,
    Error,
    ReconnectExhausted,
}

impl From<WaddleCallEndReasonDto> for WaddleCallEndReason {
    fn from(v: WaddleCallEndReasonDto) -> Self {
        match v {
            WaddleCallEndReasonDto::Hangup => Self::Hangup,
            WaddleCallEndReasonDto::PeerLeft => Self::PeerLeft,
            WaddleCallEndReasonDto::Error => Self::Error,
            WaddleCallEndReasonDto::ReconnectExhausted => Self::ReconnectExhausted,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WaddleCallDurationBucketDto {
    None,
    UnderOneMinute,
    OneToTenMinutes,
    TenToSixtyMinutes,
    OverSixtyMinutes,
}

impl From<WaddleCallDurationBucketDto> for WaddleCallDurationBucket {
    fn from(v: WaddleCallDurationBucketDto) -> Self {
        match v {
            WaddleCallDurationBucketDto::None => Self::None,
            WaddleCallDurationBucketDto::UnderOneMinute => Self::UnderOneMinute,
            WaddleCallDurationBucketDto::OneToTenMinutes => Self::OneToTenMinutes,
            WaddleCallDurationBucketDto::TenToSixtyMinutes => Self::TenToSixtyMinutes,
            WaddleCallDurationBucketDto::OverSixtyMinutes => Self::OverSixtyMinutes,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WaddleCallReconnectBucketDto {
    None,
    Once,
    Multiple,
}

impl From<WaddleCallReconnectBucketDto> for WaddleCallReconnectBucket {
    fn from(v: WaddleCallReconnectBucketDto) -> Self {
        match v {
            WaddleCallReconnectBucketDto::None => Self::None,
            WaddleCallReconnectBucketDto::Once => Self::Once,
            WaddleCallReconnectBucketDto::Multiple => Self::Multiple,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
pub(crate) struct WaddleCallLifecycleReportDto {
    pub(crate) kind: WaddleCallLifecycleKindDto,
    pub(crate) setup_outcome: WaddleCallSetupOutcomeDto,
    pub(crate) end_reason: WaddleCallEndReasonDto,
    pub(crate) duration: WaddleCallDurationBucketDto,
    pub(crate) reconnects: WaddleCallReconnectBucketDto,
}

impl From<WaddleCallLifecycleReportDto> for WaddleCallLifecycleReport {
    fn from(v: WaddleCallLifecycleReportDto) -> Self {
        Self {
            kind: v.kind.into(),
            setup_outcome: v.setup_outcome.into(),
            end_reason: v.end_reason.into(),
            duration: v.duration.into(),
            reconnects: v.reconnects.into(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WaddleCallLifecycleReportOutcomeDto {
    Accepted,
    Unsupported,
    RateLimited,
    Failed,
}

impl From<WaddleCallLifecycleReportOutcome> for WaddleCallLifecycleReportOutcomeDto {
    fn from(v: WaddleCallLifecycleReportOutcome) -> Self {
        match v {
            WaddleCallLifecycleReportOutcome::Accepted => Self::Accepted,
            WaddleCallLifecycleReportOutcome::Unsupported => Self::Unsupported,
            WaddleCallLifecycleReportOutcome::RateLimited => Self::RateLimited,
            WaddleCallLifecycleReportOutcome::Failed => Self::Failed,
        }
    }
}

// ── Threads & remote-name direct DTOs ────────────────────────────────────────

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WaddleThreadStatusFilterDto {
    #[default]
    All,
    Unread,
    Following,
}

impl From<WaddleThreadStatusFilterDto> for ThreadStatusFilter {
    fn from(v: WaddleThreadStatusFilterDto) -> Self {
        match v {
            WaddleThreadStatusFilterDto::All => Self::All,
            WaddleThreadStatusFilterDto::Unread => Self::Unread,
            WaddleThreadStatusFilterDto::Following => Self::Following,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WaddleThreadSortDto {
    #[default]
    Recent,
    Unread,
    Replies,
}

impl From<WaddleThreadSortDto> for ThreadSort {
    fn from(v: WaddleThreadSortDto) -> Self {
        match v {
            WaddleThreadSortDto::Recent => Self::Recent,
            WaddleThreadSortDto::Unread => Self::Unread,
            WaddleThreadSortDto::Replies => Self::Replies,
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct WaddleFetchThreadsOptionsDto {
    pub(crate) page_size: Option<u32>,
    pub(crate) after_cursor: Option<String>,
    pub(crate) status: WaddleThreadStatusFilterDto,
    pub(crate) active_since: Option<String>,
    pub(crate) channel: Option<String>,
    pub(crate) search: Option<String>,
    pub(crate) sort: WaddleThreadSortDto,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct WaddleThreadCallSummaryDto {
    pub(crate) kind: String,
    pub(crate) media: Vec<String>,
}

impl From<ThreadCallSummary> for WaddleThreadCallSummaryDto {
    fn from(v: ThreadCallSummary) -> Self {
        let kind = match v.kind {
            CallThreadKind::Dm => "dm",
            CallThreadKind::Muc => "muc",
            _ => "unknown",
        };
        let mut media = Vec::with_capacity(2);
        let CallThreadMedia { audio, video } = v.media;
        if audio {
            media.push("audio".to_owned());
        }
        if video {
            media.push("video".to_owned());
        }
        Self {
            kind: kind.to_owned(),
            media,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct WaddleThreadCallEndedSummaryDto {
    pub(crate) ended: String,
    pub(crate) duration: String,
}

impl From<ThreadCallEndedSummary> for WaddleThreadCallEndedSummaryDto {
    fn from(v: ThreadCallEndedSummary) -> Self {
        Self {
            ended: v.ended,
            duration: v.duration,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct WaddleThreadEntryDto {
    pub(crate) channel: String,
    pub(crate) thread_id: String,
    pub(crate) last_stanza_id: String,
    pub(crate) last_activity: String,
    pub(crate) unread: u32,
    pub(crate) reply_count: u32,
    pub(crate) has_unread: bool,
    pub(crate) root_author: Option<String>,
    pub(crate) preview: Option<String>,
    pub(crate) thread_title: Option<String>,
    pub(crate) call_thread: Option<WaddleThreadCallSummaryDto>,
    pub(crate) call_thread_ended: Option<WaddleThreadCallEndedSummaryDto>,
}

impl From<ThreadEntry> for WaddleThreadEntryDto {
    fn from(v: ThreadEntry) -> Self {
        Self {
            channel: v.channel,
            thread_id: v.thread_id,
            last_stanza_id: v.last_stanza_id,
            last_activity: v.last_activity,
            unread: v.unread,
            reply_count: v.reply_count,
            has_unread: v.has_unread,
            root_author: v.root_author,
            preview: v.preview,
            thread_title: v.thread_title,
            call_thread: v.call_thread.map(Into::into),
            call_thread_ended: v.call_thread_ended.map(Into::into),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct WaddleThreadsPageDto {
    pub(crate) total: u64,
    pub(crate) unread_threads: u64,
    pub(crate) entries: Vec<WaddleThreadEntryDto>,
    pub(crate) next_cursor: Option<String>,
}

impl From<ThreadsPage> for WaddleThreadsPageDto {
    fn from(v: ThreadsPage) -> Self {
        Self {
            total: v.total,
            unread_threads: v.unread_threads,
            entries: v.entries.into_iter().map(Into::into).collect(),
            next_cursor: v.next_cursor,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct WaddleRemoteNameOutcomeDto {
    pub(crate) status: &'static str,
    pub(crate) name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) retry_after_ms: Option<u64>,
}
