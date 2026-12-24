use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Utc};
use jid::{BareJid, Jid};
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, Mutex as AsyncMutex};
use tokio::time::timeout;
use uuid::Uuid;
use waddle_flutter_timeline::TimelineSnapshot;
use waddle_xmpp_client::mam::{
    parse_fin_from_iq_result, MamIqBuilder, MamPage, MamResultCollector,
};
use waddle_xmpp_client::name_resolver::{
    resolve_remote_name, Admission, LookupSubject, RemoteNamePolicy, SkipReason,
};
use waddle_xmpp_client::pubsub::{build_pubsub_publish_iq, build_pubsub_retract_iq};
use waddle_xmpp_client::xep::threads::{
    build_fetch_threads_iq, parse_threads_response, FetchThreadsQuery,
};
use waddle_xmpp_client::xep::xep0402::BookmarkItem;
use waddle_xmpp_client::{ClientError, ClientEvent};
use waddle_xmpp_client_ffi::{WaddleClient, WaddleError, WaddleHomeServerLookup};

use crate::error::RuntimeError;
use crate::extension_routes::types::{WaddleExtensionRoute, WaddleExtensionRouteItem};
use crate::extension_routes::{
    discover as discover_routes, items as fetch_route_items, RouteError,
};
use crate::request::ConnectArgs;
use crate::wire_dto::{
    WaddleAccountServicesDto, WaddleActivityDto, WaddleAddOutcomeDto, WaddleAdhocActionDto,
    WaddleAdminChannelRefDto, WaddleAdminChannelsAffiliationsArgsDto,
    WaddleAdminChannelsAffiliationsPageDto, WaddleAdminChannelsCreateArgsDto,
    WaddleAdminChannelsKickResultDto, WaddleAdminChannelsListArgsDto,
    WaddleAdminChannelsListPageDto, WaddleAdminChannelsOccupantsArgsDto,
    WaddleAdminChannelsOccupantsPageDto, WaddleAdminChannelsSetAffiliationResultDto,
    WaddleAdminChannelsUpdateArgsDto, WaddleAdminSpaceRefDto, WaddleAdminSpacesCreateArgsDto,
    WaddleAdminSpacesListArgsDto, WaddleAdminSpacesListPageDto, WaddleAdminSpacesMembersArgsDto,
    WaddleAdminSpacesMembersPageDto, WaddleAdminSpacesSetRoleResultDto,
    WaddleAdminSpacesUpdateArgsDto, WaddleAdminUsersPageDto, WaddleAvatarResultDto,
    WaddleBookmarkItemDto, WaddleCalendarDateDto, WaddleCallLifecycleReportDto,
    WaddleCallLifecycleReportOutcomeDto, WaddleCallSessionTerminateOutcomeDto, WaddleChatStateDto,
    WaddleDiscoveredHomeServerDto, WaddleDmBookmarkItemDto, WaddleEventDto,
    WaddleEventOccurrenceDto, WaddleEventParticipationDto, WaddleExtensionCommandDto,
    WaddleExtensionCommandResultDto, WaddleExtensionFormFieldDto, WaddleExternalServiceDto,
    WaddleFeedEntryDto, WaddleFeedPostDto, WaddleFetchThreadsOptionsDto, WaddleFollowedSpaceDto,
    WaddleGroupDmHistoryAccessDto, WaddleHomeServerLookupStartDto, WaddleInCallPresenceFlagsDto,
    WaddleInboxMessageContentDto, WaddleInboxReadFilterDto, WaddleInboxResultDto,
    WaddleJidPartsDto, WaddleJingleReasonDto, WaddleLinkPreviewLookupDto, WaddleMamPageDto,
    WaddleMdsDisplayedEntryDto, WaddleMessageAudienceDto, WaddleMucAffiliationDto,
    WaddleNotifyModeDto, WaddlePepProfileDto, WaddlePinEntryDto, WaddlePinPermissionDto,
    WaddlePlanningItemDto, WaddlePushDeviceCredentialsDto, WaddlePushEnvironmentDto,
    WaddlePushVapidLookupDto, WaddleRegisterDeviceResultDto, WaddleRemoteNameOutcomeDto,
    WaddleRemoteSpaceEventDto, WaddleRemovalOutcomeDto, WaddleRoomBotDto, WaddleRoomConfigDto,
    WaddleRoomConfigPatchDto, WaddleRoomMemberEntryDto, WaddleRoomMembershipDto,
    WaddleRosterContactDto, WaddleSendMessageOutcomeDto, WaddleSendOptionsDto,
    WaddleServerListingDto, WaddleSetDmNotificationModeOutcomeDto,
    WaddleSetRoomMembershipOutcomeDto, WaddleSetRoomNotificationModeOutcomeDto,
    WaddleSpaceAddressDto, WaddleSpaceImageDto, WaddleSpaceImageKindDto, WaddleSpaceImagesDto,
    WaddleSpaceRoleDto, WaddleStatusPreferenceDto, WaddleStickerPackDto, WaddleStoryDto,
    WaddleStoryPostDto, WaddleStoryReactionsDto, WaddleStoryReadDto, WaddleThreadsPageDto,
    WaddleTopologyDto, WaddleTuneDto, WaddleUploadSlotDto, WaddleUserSearchEntryDto,
    WaddleVCard4Dto,
};

const DIRECT_IQ_TIMEOUT: Duration = Duration::from_secs(15);
const MAM_QUERY_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_THREAD_HISTORY_LIMIT: u32 = 50;

#[derive(Deserialize)]
#[serde(tag = "method", content = "args", rename_all = "snake_case")]
pub(crate) enum Operation {
    Connect(Box<ConnectArgs>),
    Disconnect {},

    // Local pure verbs (executed immediately without a connection)
    ParseJid {
        input: String,
    },
    ConsistentColorHue {
        input: String,
    },
    ConsistentColorHex {
        input: String,
        saturation: f64,
        lightness: f64,
    },
    XmppUri {
        jid: String,
    },
    ParseXmppUri {
        uri: String,
    },
    HomeServerLookupStart {
        input: String,
    },
    HomeServerLookupResolve {
        input: String,
        #[serde(default)]
        host_meta_json: Option<String>,
        #[serde(default)]
        host_meta_xrd: Option<String>,
    },
    ExpandCommunityEvent {
        event: Box<WaddleEventDto>,
        from_ms: i64,
        to_ms: i64,
    },

    // Display names & remote name resolution
    DisplayName {
        jid: String,
    },
    ResolveRemoteName {
        jid: String,
        #[serde(default)]
        room_jid: Option<String>,
    },

    // Messaging & MAM archive
    FetchRoomHistory {
        room_jid: String,
        max_messages: u32,
        #[serde(default)]
        before_id: Option<String>,
    },
    FetchRoomThreadHistory {
        room_jid: String,
        thread_id: String,
        max_messages: u32,
        #[serde(default)]
        before_id: Option<String>,
    },
    FetchDmHistory {
        peer_jid: String,
        max_messages: u32,
        #[serde(default)]
        before_id: Option<String>,
    },
    FetchDmThreadHistory {
        peer_jid: String,
        thread_id: String,
        #[serde(default, alias = "page_size")]
        max_messages: Option<u32>,
        #[serde(default)]
        before_id: Option<String>,
        #[serde(default)]
        after_id: Option<String>,
    },
    SearchRoomHistory {
        room_jid: String,
        query: String,
        max_messages: u32,
    },
    SearchDmHistory {
        peer_jid: String,
        query: String,
        max_messages: u32,
    },
    FetchThreads {
        #[serde(default, alias = "options")]
        opts: WaddleFetchThreadsOptionsDto,
    },
    SendGroupchatMessage {
        room_jid: String,
        body: String,
        #[serde(default)]
        options: Option<WaddleSendOptionsDto>,
    },
    SendChatMessage {
        peer_jid: String,
        body: String,
        #[serde(default)]
        options: Option<WaddleSendOptionsDto>,
    },
    JoinRoom {
        room_jid: String,
        nick: String,
        #[serde(default)]
        password: Option<String>,
    },
    LeaveRoom {
        room_jid: String,
        nick: String,
    },
    DiscoverTopology {},
    RoomPinPermission {
        room_jid: String,
    },
    SendPresence {
        #[serde(default)]
        status: Option<String>,
        #[serde(default)]
        show: Option<String>,
        #[serde(default)]
        idle_since: Option<String>,
    },
    RequestAvatar {
        jid: String,
        #[serde(default)]
        known_ids: Vec<String>,
    },
    DiscoverUploadService {},
    RequestUploadSlot {
        service_jid: String,
        filename: String,
        size: u64,
        content_type: String,
    },
    SendReaction {
        target_jid: String,
        target_stanza_id: String,
        emojis: Vec<String>,
        audience: WaddleMessageAudienceDto,
    },
    SendCorrection {
        peer_jid: String,
        target_id: String,
        new_body: String,
        audience: WaddleMessageAudienceDto,
        #[serde(default)]
        options: Option<WaddleSendOptionsDto>,
    },
    SendRetraction {
        peer_jid: String,
        target_stanza_id: String,
        audience: WaddleMessageAudienceDto,
    },
    SendModeration {
        room_jid: String,
        target_stanza_id: String,
        #[serde(default)]
        reason: Option<String>,
    },
    SendChatState {
        peer_jid: String,
        state: WaddleChatStateDto,
        audience: WaddleMessageAudienceDto,
        #[serde(default)]
        thread_id: Option<String>,
        #[serde(default)]
        parent_thread_id: Option<String>,
    },
    SendDisplayed {
        peer_jid: String,
        stanza_id: String,
        audience: WaddleMessageAudienceDto,
    },
    PublishMdsDisplayed {
        chat_jid: String,
        stanza_id: String,
        stanza_id_by: String,
    },
    FetchMdsDisplayed {},
    SubscribeMdsDisplayed {},
    SupportsMdsPublishOptions {},
    FetchRoomPins {
        room_jid: String,
    },
    LookupLinkPreview {
        url: String,
        scope_jid: String,
    },
    PinMessage {
        room_jid: String,
        target_stanza_id: String,
    },
    UnpinMessage {
        room_jid: String,
        target_stanza_id: String,
    },
    PinDirectMessage {
        peer_jid: String,
        target_stanza_id: String,
    },
    UnpinDirectMessage {
        peer_jid: String,
        target_stanza_id: String,
    },
    FetchInbox {
        read_filter: WaddleInboxReadFilterDto,
        message_content: WaddleInboxMessageContentDto,
    },
    MarkInboxRead {
        partner_jid: String,
        #[serde(default)]
        thread_id: Option<String>,
    },
    PingServer {},

    // Roster, blocking, room invitations & group DMs
    FetchRosterContacts {},
    FetchBlockList {},
    BlockJids {
        jids: Vec<String>,
    },
    UnblockJids {
        jids: Vec<String>,
    },
    UnblockAll {},
    InviteToRoom {
        room_jid: String,
        invitee_jid: String,
        #[serde(default)]
        reason: Option<String>,
    },
    DeclineRoomInvitation {
        room_jid: String,
        inviter_jid: String,
        #[serde(default)]
        reason: Option<String>,
    },
    CreateGroupDm {
        name: String,
        member_jids: Vec<String>,
    },
    RenameGroupDm {
        room_jid: String,
        #[serde(default)]
        name: Option<String>,
    },
    LeaveGroupDm {
        room_jid: String,
    },
    InviteToGroupDm {
        room_jid: String,
        invitee_jid: String,
        history: WaddleGroupDmHistoryAccessDto,
    },

    // Profile & status
    PublishAvatar {
        data: Vec<u8>,
        mime_type: String,
        width: u32,
        height: u32,
    },
    DisableAvatar {},
    FetchVcard4 {
        jid: String,
    },
    FetchRemoteVcard4 {
        jid: String,
    },
    FetchOwnVcard4 {},
    PublishVcard4 {
        vcard: WaddleVCard4Dto,
    },
    PublishMood {
        kind: String,
        #[serde(default)]
        text: Option<String>,
    },
    RetractMood {},
    PublishActivity {
        general: String,
        #[serde(default)]
        specific: Option<String>,
        #[serde(default)]
        text: Option<String>,
        #[serde(default)]
        lang: Option<String>,
    },
    RetractActivity {},
    PublishTune {
        tune: WaddleTuneDto,
    },
    RetractTune {},
    FetchOwnActivity {},
    FetchUserPepProfile {
        jid: String,
    },
    FetchStatusPreference {},
    PublishStatusPreference {
        preference: WaddleStatusPreferenceDto,
    },

    // Bookmarks & membership
    FetchUserBookmarks {},
    FetchDmBookmarks {},
    SetRoomNotificationMode {
        room_jid: String,
        mode: WaddleNotifyModeDto,
        #[serde(default)]
        name: Option<String>,
        rich_payload_opt_in: bool,
    },
    SetRoomMembership {
        room_jid: String,
        membership: WaddleRoomMembershipDto,
        #[serde(default)]
        name: Option<String>,
    },
    SetDmNotificationMode {
        dm_jid: String,
        mode: WaddleNotifyModeDto,
        rich_payload_opt_in: bool,
    },

    // Remote spaces, federation, services & space media
    FollowedSpaces {},
    BrowseServer {
        domain: String,
    },
    AddChannel {
        room_jid: String,
        #[serde(default)]
        name: Option<String>,
    },
    FollowSpace {
        space: WaddleSpaceAddressDto,
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        join_rooms: bool,
    },
    AddSpace {
        space: WaddleSpaceAddressDto,
        #[serde(default)]
        name: Option<String>,
    },
    UnfollowSpace {
        space: WaddleSpaceAddressDto,
    },
    AddEverything {
        domain: String,
    },
    RemoveChannel {
        room_jid: String,
    },
    RemoveSpace {
        space: WaddleSpaceAddressDto,
    },
    RemoveServer {
        domain: String,
    },
    SyncSpace {
        space: WaddleSpaceAddressDto,
    },
    ServerDisplayName {
        domain: String,
    },
    SupportsRemoteRooms {},
    AccountServices {},
    RoomCallService {
        room_jid: String,
    },
    PublishSpaceImage {
        service: String,
        node: String,
        kind: WaddleSpaceImageKindDto,
        image: WaddleSpaceImageDto,
    },
    SpaceImages {
        service: String,
        node: String,
    },
    RetractSpaceImage {
        service: String,
        node: String,
        kind: WaddleSpaceImageKindDto,
    },
    PublishSpaceLink {
        spaces_service_jid: String,
        space_node: String,
        room_jid: String,
        name: String,
    },
    RetractSpaceLink {
        spaces_service_jid: String,
        space_node: String,
        room_jid: String,
    },

    // Room & community admin
    ListRoomMembers {
        room_jid: String,
        affiliation: WaddleMucAffiliationDto,
    },
    ListRoomBots {
        room_jid: String,
    },
    SetRoomAffiliation {
        room_jid: String,
        target_jid: String,
        affiliation: WaddleMucAffiliationDto,
        #[serde(default)]
        reason: Option<String>,
    },
    KickOccupant {
        room_jid: String,
        nick: String,
        #[serde(default)]
        reason: Option<String>,
    },
    SearchUsers {
        query: String,
    },
    FetchRoomConfig {
        room_jid: String,
    },
    SubmitRoomConfig {
        room_jid: String,
        patch: Box<WaddleRoomConfigPatchDto>,
    },
    CreateRoom {
        localpart: String,
        nick: String,
        patch: Box<WaddleRoomConfigPatchDto>,
    },
    DestroyRoom {
        room_jid: String,
        #[serde(default)]
        reason: Option<String>,
    },
    IsCommunityOwner {
        #[serde(default)]
        tenant_domain: Option<String>,
    },
    AdministeredTenants {},
    AdminUsersList {
        #[serde(default)]
        prefix: Option<String>,
        #[serde(default)]
        page_size: Option<u32>,
        #[serde(default)]
        after_cursor: Option<String>,
        #[serde(default)]
        tenant_domain: Option<String>,
    },
    AdminSpacesList {
        args: WaddleAdminSpacesListArgsDto,
    },
    AdminSpacesCreate {
        args: WaddleAdminSpacesCreateArgsDto,
    },
    AdminSpacesUpdate {
        args: WaddleAdminSpacesUpdateArgsDto,
    },
    AdminSpacesDelete {
        space_jid: String,
        #[serde(default)]
        space_node: Option<String>,
        #[serde(default)]
        tenant_domain: Option<String>,
    },
    AdminSpacesMembers {
        args: WaddleAdminSpacesMembersArgsDto,
    },
    AdminSpacesSetRole {
        space_jid: String,
        #[serde(default)]
        space_node: Option<String>,
        member_jid: String,
        role: WaddleSpaceRoleDto,
        #[serde(default)]
        tenant_domain: Option<String>,
    },
    AdminChannelsList {
        args: Box<WaddleAdminChannelsListArgsDto>,
    },
    AdminChannelsCreate {
        args: Box<WaddleAdminChannelsCreateArgsDto>,
    },
    AdminChannelsUpdate {
        args: Box<WaddleAdminChannelsUpdateArgsDto>,
    },
    AdminChannelsDelete {
        channel_jid: String,
        #[serde(default)]
        tenant_domain: Option<String>,
    },
    AdminChannelsOccupants {
        args: WaddleAdminChannelsOccupantsArgsDto,
    },
    AdminChannelsAffiliations {
        args: WaddleAdminChannelsAffiliationsArgsDto,
    },
    AdminChannelsSetAffiliation {
        channel_jid: String,
        member_jid: String,
        affiliation: WaddleMucAffiliationDto,
        #[serde(default)]
        reason: Option<String>,
        #[serde(default)]
        tenant_domain: Option<String>,
    },
    AdminChannelsKick {
        channel_jid: String,
        occupant_jid: String,
        #[serde(default)]
        reason: Option<String>,
        #[serde(default)]
        tenant_domain: Option<String>,
    },

    // Social feed, stories, calendar, event planning & stickers
    FetchFeed {
        community_jid: String,
        #[serde(default)]
        max_items: Option<u32>,
    },
    PublishFeedPost {
        community_jid: String,
        post: WaddleFeedPostDto,
    },
    FetchStories {
        author_jid: String,
        #[serde(default)]
        max_items: Option<u32>,
    },
    PublishStory {
        post: WaddleStoryPostDto,
    },
    FetchStoryReads {},
    PublishStoryReads {
        reads: Vec<WaddleStoryReadDto>,
    },
    FetchStoryReactions {
        author_jid: String,
        story_id: String,
    },
    SetStoryReactions {
        author_jid: String,
        story_id: String,
        emojis: Vec<String>,
    },
    FetchCommunityEvents {
        community_jid: String,
    },
    PublishCommunityEvent {
        community_jid: String,
        event: Box<WaddleEventDto>,
    },
    CancelCommunityEventOccurrence {
        community_jid: String,
        item_id: String,
        occurrence: WaddleCalendarDateDto,
    },
    RetractCommunityEvent {
        community_jid: String,
        item_id: String,
    },
    RsvpCommunityEvent {
        community_jid: String,
        uid: String,
        self_jid: String,
        status: WaddleEventParticipationDto,
    },
    EventPlanningItems {
        room_jid: String,
    },
    EventPlanningPublish {
        room_jid: String,
        item: Box<WaddlePlanningItemDto>,
    },
    EventPlanningRetract {
        room_jid: String,
        item_id: String,
    },
    CreateEventRoom {
        name: String,
        private_room: bool,
    },
    FetchStickerPacks {
        #[serde(default)]
        owner_jid: Option<String>,
    },
    FetchStickerPack {
        owner_jid: String,
        #[serde(default)]
        node: Option<String>,
        pack_id: String,
    },
    PublishStickerPack {
        pack: Box<WaddleStickerPackDto>,
    },
    ImportStickerPack {
        owner_jid: String,
        #[serde(default)]
        node: Option<String>,
        pack_id: String,
    },
    RetractStickerPack {
        pack_id: String,
    },

    // Extensions
    DiscoverExtensionCommands {},
    InvokeExtensionCommand {
        service_jid: String,
        node: String,
        #[serde(default)]
        room_jid: Option<String>,
    },
    SubmitExtensionCommandForm {
        service_jid: String,
        node: String,
        #[serde(default)]
        session_id: Option<String>,
        fields: Vec<WaddleExtensionFormFieldDto>,
        action: WaddleAdhocActionDto,
        #[serde(default)]
        room_jid: Option<String>,
    },
    DiscoverExtensionRoutes {
        #[serde(default)]
        user_jid: Option<String>,
    },
    FetchExtensionRouteItems {
        route: Box<WaddleExtensionRoute>,
        room_jid: String,
    },

    // Calls, Muji, push & lifecycle reporting
    SendCallPropose {
        peer_bare_jid: String,
        sid: String,
        audio: bool,
        video: bool,
    },
    SendCallProceed {
        peer_full_jid: String,
        sid: String,
    },
    SendCallRinging {
        #[serde(alias = "peer_bare_jid")]
        peer_full_jid: String,
        sid: String,
    },
    SendInCallReaction {
        to: String,
        audience: WaddleMessageAudienceDto,
        sid: String,
        emoji: String,
    },
    SendCallReject {
        peer_full_jid: String,
        sid: String,
    },
    SendCallRejectTieBreak {
        peer_full_jid: String,
        sid: String,
    },
    SendCallRetract {
        peer_bare_jid: String,
        sid: String,
    },
    SendCallRetractTieBreak {
        peer_full_jid: String,
        sid: String,
    },
    SendCallFinish {
        peer_full_jid: String,
        sid: String,
    },
    SendCallFinishWithReason {
        peer_full_jid: String,
        sid: String,
        reason: WaddleJingleReasonDto,
    },
    SendCallFinishMigrated {
        peer_full_jid: String,
        old_sid: String,
        new_sid: String,
    },
    SendCallSessionInitiate {
        peer_full_jid: String,
        initiator_full_jid: String,
        sid: String,
        audio: bool,
        video: bool,
    },
    SendCallSessionAccept {
        peer_full_jid: String,
        responder_full_jid: String,
        sid: String,
        audio: bool,
        video: bool,
    },
    SendCallSessionTerminate {
        peer_full_jid: String,
        sid: String,
        #[serde(default)]
        reason: Option<WaddleJingleReasonDto>,
    },
    SendCallSessionTerminateWithOutcome {
        peer_full_jid: String,
        sid: String,
        #[serde(default)]
        reason: Option<WaddleJingleReasonDto>,
    },
    FetchExternalServices {},
    SendMujiSessionInitiate {
        room_jid: String,
        mixer_jid: String,
        initiator_full_jid: String,
        sid: String,
        video: bool,
    },
    SendMujiSessionTerminate {
        room_jid: String,
        mixer_jid: String,
        sid: String,
    },
    UpdateMujiPresence {
        room_jid: String,
        nick: String,
        active: bool,
        preparing: bool,
        video: bool,
        flags: WaddleInCallPresenceFlagsDto,
    },
    ReportCallLifecycle {
        report: WaddleCallLifecycleReportDto,
    },
    FetchPushVapidPublicKey {
        push_service_jid: String,
    },
    EnablePushNotifications {
        push_service_jid: String,
        node: String,
    },
    DisablePushNotifications {
        push_service_jid: String,
        #[serde(default)]
        node: Option<String>,
    },
    RegisterPushDevice {
        push_service_jid: String,
        app_id: String,
        environment: WaddlePushEnvironmentDto,
        credentials: WaddlePushDeviceCredentialsDto,
    },
    DisablePushDevice {
        push_service_jid: String,
        node: String,
        device_id: String,
    },
}

#[derive(Serialize)]
#[serde(untagged)]
pub(crate) enum Output {
    Unit,
    Bool(bool),
    F64(f64),
    String(String),
    OptString(Option<String>),
    Strings(Vec<String>),
    Timeline(Box<TimelineSnapshot>),
    ParseJid(Option<WaddleJidPartsDto>),
    HomeServerLookupStart(WaddleHomeServerLookupStartDto),
    HomeServerLookupResolve(WaddleDiscoveredHomeServerDto),
    ExpandCommunityEvent(Vec<WaddleEventOccurrenceDto>),
    ResolveRemoteName(WaddleRemoteNameOutcomeDto),
    MamPage(Box<WaddleMamPageDto>),
    ThreadsPage(WaddleThreadsPageDto),
    SendMessageOutcome(WaddleSendMessageOutcomeDto),
    DiscoverTopology(WaddleTopologyDto),
    RoomPinPermission(Option<WaddlePinPermissionDto>),
    RequestAvatar(Option<WaddleAvatarResultDto>),
    RequestUploadSlot(Option<WaddleUploadSlotDto>),
    FetchMdsDisplayed(Vec<WaddleMdsDisplayedEntryDto>),
    FetchRoomPins(Vec<WaddlePinEntryDto>),
    LookupLinkPreview(Box<WaddleLinkPreviewLookupDto>),
    FetchInbox(WaddleInboxResultDto),
    FetchRosterContacts(Vec<WaddleRosterContactDto>),
    FetchVcard4(Option<WaddleVCard4Dto>),
    FetchOwnActivity(Option<WaddleActivityDto>),
    FetchUserPepProfile(WaddlePepProfileDto),
    FetchStatusPreference(WaddleStatusPreferenceDto),
    FetchUserBookmarks(Vec<WaddleBookmarkItemDto>),
    FetchDmBookmarks(Vec<WaddleDmBookmarkItemDto>),
    SetRoomNotificationMode(WaddleSetRoomNotificationModeOutcomeDto),
    SetRoomMembership(WaddleSetRoomMembershipOutcomeDto),
    SetDmNotificationMode(WaddleSetDmNotificationModeOutcomeDto),
    FollowedSpaces(Vec<WaddleFollowedSpaceDto>),
    BrowseServer(WaddleServerListingDto),
    AddOutcome(WaddleAddOutcomeDto),
    RemovalOutcome(WaddleRemovalOutcomeDto),
    SyncSpace(Vec<WaddleRemoteSpaceEventDto>),
    AccountServices(WaddleAccountServicesDto),
    SpaceImages(WaddleSpaceImagesDto),
    ListRoomMembers(Vec<WaddleRoomMemberEntryDto>),
    ListRoomBots(Vec<WaddleRoomBotDto>),
    SearchUsers(Vec<WaddleUserSearchEntryDto>),
    FetchRoomConfig(Box<WaddleRoomConfigDto>),
    AdminUsersList(WaddleAdminUsersPageDto),
    AdminSpacesList(WaddleAdminSpacesListPageDto),
    AdminSpaceRef(WaddleAdminSpaceRefDto),
    AdminSpacesMembers(WaddleAdminSpacesMembersPageDto),
    AdminSpacesSetRole(WaddleAdminSpacesSetRoleResultDto),
    AdminChannelsList(WaddleAdminChannelsListPageDto),
    AdminChannelRef(WaddleAdminChannelRefDto),
    AdminChannelsOccupants(WaddleAdminChannelsOccupantsPageDto),
    AdminChannelsAffiliations(WaddleAdminChannelsAffiliationsPageDto),
    AdminChannelsSetAffiliation(WaddleAdminChannelsSetAffiliationResultDto),
    AdminChannelsKick(WaddleAdminChannelsKickResultDto),
    FetchFeed(Vec<WaddleFeedEntryDto>),
    PublishFeedPost(WaddleFeedEntryDto),
    FetchStories(Vec<WaddleStoryDto>),
    PublishStory(WaddleStoryDto),
    FetchStoryReads(Vec<WaddleStoryReadDto>),
    FetchStoryReactions(WaddleStoryReactionsDto),
    FetchCommunityEvents(Vec<WaddleEventDto>),
    PublishCommunityEvent(Box<WaddleEventDto>),
    EventPlanningItems(Vec<WaddlePlanningItemDto>),
    EventPlanningPublish(Box<WaddlePlanningItemDto>),
    FetchStickerPacks(Vec<WaddleStickerPackDto>),
    FetchStickerPack(Option<WaddleStickerPackDto>),
    DiscoverExtensionCommands(Vec<WaddleExtensionCommandDto>),
    ExtensionCommandResult(Box<WaddleExtensionCommandResultDto>),
    DiscoverExtensionRoutes(Vec<WaddleExtensionRoute>),
    FetchExtensionRouteItems(Vec<WaddleExtensionRouteItem>),
    SendCallSessionTerminateWithOutcome(WaddleCallSessionTerminateOutcomeDto),
    FetchExternalServices(Vec<WaddleExternalServiceDto>),
    ReportCallLifecycle(WaddleCallLifecycleReportOutcomeDto),
    FetchPushVapidPublicKey(WaddlePushVapidLookupDto),
    RegisterPushDevice(Option<WaddleRegisterDeviceResultDto>),
}

impl Operation {
    pub(crate) fn local(&self) -> Option<Result<Output, RuntimeError>> {
        match self {
            Self::ParseJid { input } => Some(Ok(Output::ParseJid(
                Jid::new(input.trim()).ok().map(|parsed| WaddleJidPartsDto {
                    localpart: parsed.node().map(|node| node.to_string()),
                    domain: parsed.domain().to_string(),
                    resource: parsed.resource().map(|resource| resource.to_string()),
                }),
            ))),
            Self::ConsistentColorHue { input } => Some(Ok(Output::F64(
                waddle_xmpp_core::xep0392::compute_hue(input),
            ))),
            Self::ConsistentColorHex {
                input,
                saturation,
                lightness,
            } => Some(Ok(Output::String(
                waddle_xmpp_core::xep0392::generate_color_with_params(
                    input,
                    *saturation,
                    *lightness,
                )
                .to_hex(),
            ))),
            Self::XmppUri { jid } => Some(
                jid.parse::<BareJid>()
                    .map(|bare| Output::String(waddle_xmpp_core::xmpp_uri::xmpp_uri(&bare)))
                    .map_err(|_| RuntimeError::from(WaddleError::InvalidJid)),
            ),
            Self::ParseXmppUri { uri } => Some(Ok(Output::OptString(
                waddle_xmpp_core::xmpp_uri::bare_jid_of_xmpp_uri(uri).map(|bare| bare.to_string()),
            ))),
            Self::HomeServerLookupStart { input } => Some(
                WaddleHomeServerLookup::new(input.clone())
                    .map(|lookup| {
                        Output::HomeServerLookupStart(WaddleHomeServerLookupStartDto {
                            domain: lookup.domain(),
                            host_meta_json_url: lookup.host_meta_json_url(),
                            host_meta_xrd_url: lookup.host_meta_xrd_url(),
                        })
                    })
                    .map_err(RuntimeError::from),
            ),
            Self::HomeServerLookupResolve {
                input,
                host_meta_json,
                host_meta_xrd,
            } => Some(
                WaddleHomeServerLookup::new(input.clone())
                    .map(|lookup| {
                        Output::HomeServerLookupResolve(
                            lookup
                                .resolve(host_meta_json.clone(), host_meta_xrd.clone())
                                .into(),
                        )
                    })
                    .map_err(RuntimeError::from),
            ),
            Self::ExpandCommunityEvent {
                event,
                from_ms,
                to_ms,
            } => Some(
                waddle_xmpp_client_ffi::expand_community_event(
                    event.as_ref().clone().into(),
                    *from_ms,
                    *to_ms,
                )
                .map(|items| {
                    Output::ExpandCommunityEvent(items.into_iter().map(Into::into).collect())
                })
                .map_err(RuntimeError::from),
            ),
            _ => None,
        }
    }

    pub(crate) async fn dispatch(
        self,
        client: &WaddleClient,
        remote_names: &AsyncMutex<RemoteNamePolicy>,
    ) -> Result<Output, RuntimeError> {
        if let Some(local) = self.local() {
            return local;
        }
        match self {
            Self::Connect(_) | Self::Disconnect {} => Err(RuntimeError::invalid(
                "Lifecycle command dispatched as a client verb",
            )),
            Self::ParseJid { .. }
            | Self::ConsistentColorHue { .. }
            | Self::ConsistentColorHex { .. }
            | Self::XmppUri { .. }
            | Self::ParseXmppUri { .. }
            | Self::HomeServerLookupStart { .. }
            | Self::HomeServerLookupResolve { .. }
            | Self::ExpandCommunityEvent { .. } => {
                Err(RuntimeError::invalid("Local command dispatched remotely"))
            }

            Self::DisplayName { jid } => Ok(Output::OptString(client.display_name(jid))),
            Self::ResolveRemoteName { jid, room_jid } => {
                resolve_remote_name_op(client, remote_names, &jid, room_jid.as_deref()).await
            }

            Self::FetchRoomHistory {
                room_jid,
                max_messages,
                before_id,
            } => Ok(Output::MamPage(Box::new(
                client
                    .fetch_room_history(room_jid, max_messages, before_id)
                    .await
                    .into(),
            ))),
            Self::FetchRoomThreadHistory {
                room_jid,
                thread_id,
                max_messages,
                before_id,
            } => client
                .fetch_room_thread_history(room_jid, thread_id, max_messages, before_id)
                .await
                .map(|page| Output::MamPage(Box::new(page.into())))
                .map_err(RuntimeError::from),
            Self::FetchDmHistory {
                peer_jid,
                max_messages,
                before_id,
            } => Ok(Output::MamPage(Box::new(
                client
                    .fetch_dm_history(peer_jid, max_messages, before_id)
                    .await
                    .into(),
            ))),
            Self::FetchDmThreadHistory {
                peer_jid,
                thread_id,
                max_messages,
                before_id,
                after_id,
            } => {
                fetch_dm_thread_history_op(
                    client,
                    &peer_jid,
                    &thread_id,
                    max_messages.unwrap_or(DEFAULT_THREAD_HISTORY_LIMIT),
                    before_id.as_deref(),
                    after_id.as_deref(),
                )
                .await
            }
            Self::SearchRoomHistory {
                room_jid,
                query,
                max_messages,
            } => Ok(Output::MamPage(Box::new(
                client
                    .search_room_history(room_jid, query, max_messages)
                    .await
                    .into(),
            ))),
            Self::SearchDmHistory {
                peer_jid,
                query,
                max_messages,
            } => Ok(Output::MamPage(Box::new(
                client
                    .search_dm_history(peer_jid, query, max_messages)
                    .await
                    .into(),
            ))),
            Self::FetchThreads { opts } => fetch_threads_op(client, &opts).await,
            Self::SendGroupchatMessage {
                room_jid,
                body,
                options,
            } => Ok(Output::SendMessageOutcome(
                client
                    .send_groupchat_message(room_jid, body, options.map(Into::into))
                    .await
                    .into(),
            )),
            Self::SendChatMessage {
                peer_jid,
                body,
                options,
            } => Ok(Output::SendMessageOutcome(
                client
                    .send_chat_message(peer_jid, body, options.map(Into::into))
                    .await
                    .into(),
            )),
            Self::JoinRoom {
                room_jid,
                nick,
                password,
            } => {
                client.join_room(room_jid, nick, password).await;
                Ok(Output::Unit)
            }
            Self::LeaveRoom { room_jid, nick } => {
                client.leave_room(room_jid, nick).await;
                Ok(Output::Unit)
            }
            Self::DiscoverTopology {} => Ok(Output::DiscoverTopology(
                client.discover_topology().await.into(),
            )),
            Self::RoomPinPermission { room_jid } => client
                .room_pin_permission(room_jid)
                .await
                .map(|perm| Output::RoomPinPermission(perm.map(Into::into)))
                .map_err(RuntimeError::from),
            Self::SendPresence {
                status,
                show,
                idle_since,
            } => {
                client.send_presence(status, show, idle_since).await;
                Ok(Output::Unit)
            }
            Self::RequestAvatar { jid, known_ids } => client
                .request_avatar(jid, known_ids)
                .await
                .map(|avatar| Output::RequestAvatar(avatar.map(Into::into)))
                .map_err(RuntimeError::from),
            Self::DiscoverUploadService {} => {
                Ok(Output::OptString(client.discover_upload_service().await))
            }
            Self::RequestUploadSlot {
                service_jid,
                filename,
                size,
                content_type,
            } => Ok(Output::RequestUploadSlot(
                client
                    .request_upload_slot(service_jid, filename, size, content_type)
                    .await
                    .map(Into::into),
            )),
            Self::SendReaction {
                target_jid,
                target_stanza_id,
                emojis,
                audience,
            } => Ok(Output::Bool(
                client
                    .send_reaction(target_jid, target_stanza_id, emojis, audience.into())
                    .await,
            )),
            Self::SendCorrection {
                peer_jid,
                target_id,
                new_body,
                audience,
                options,
            } => Ok(Output::SendMessageOutcome(
                client
                    .send_correction(
                        peer_jid,
                        target_id,
                        new_body,
                        audience.into(),
                        options.map(Into::into),
                    )
                    .await
                    .into(),
            )),
            Self::SendRetraction {
                peer_jid,
                target_stanza_id,
                audience,
            } => Ok(Output::Bool(
                client
                    .send_retraction(peer_jid, target_stanza_id, audience.into())
                    .await,
            )),
            Self::SendModeration {
                room_jid,
                target_stanza_id,
                reason,
            } => Ok(Output::Bool(
                client
                    .send_moderation(room_jid, target_stanza_id, reason)
                    .await,
            )),
            Self::SendChatState {
                peer_jid,
                state,
                audience,
                thread_id,
                parent_thread_id,
            } => Ok(Output::Bool(
                client
                    .send_chat_state(
                        peer_jid,
                        state.into(),
                        audience.into(),
                        thread_id,
                        parent_thread_id,
                    )
                    .await,
            )),
            Self::SendDisplayed {
                peer_jid,
                stanza_id,
                audience,
            } => Ok(Output::Bool(
                client
                    .send_displayed(peer_jid, stanza_id, audience.into())
                    .await,
            )),
            Self::PublishMdsDisplayed {
                chat_jid,
                stanza_id,
                stanza_id_by,
            } => Ok(Output::Bool(
                client
                    .publish_mds_displayed(chat_jid, stanza_id, stanza_id_by)
                    .await,
            )),
            Self::FetchMdsDisplayed {} => client
                .fetch_mds_displayed()
                .await
                .map(|entries| {
                    Output::FetchMdsDisplayed(entries.into_iter().map(Into::into).collect())
                })
                .map_err(RuntimeError::from),
            Self::SubscribeMdsDisplayed {} => {
                Ok(Output::Bool(client.subscribe_mds_displayed().await))
            }
            Self::SupportsMdsPublishOptions {} => {
                Ok(Output::Bool(client.supports_mds_publish_options().await))
            }
            Self::FetchRoomPins { room_jid } => client
                .fetch_room_pins(room_jid)
                .await
                .map(|entries| Output::FetchRoomPins(entries.into_iter().map(Into::into).collect()))
                .map_err(RuntimeError::from),
            Self::LookupLinkPreview { url, scope_jid } => client
                .lookup_link_preview(url, scope_jid)
                .await
                .map(|lookup| Output::LookupLinkPreview(Box::new(lookup.into())))
                .map_err(RuntimeError::from),
            Self::PinMessage {
                room_jid,
                target_stanza_id,
            } => Ok(Output::Bool(
                client.pin_message(room_jid, target_stanza_id).await,
            )),
            Self::UnpinMessage {
                room_jid,
                target_stanza_id,
            } => Ok(Output::Bool(
                client.unpin_message(room_jid, target_stanza_id).await,
            )),
            Self::PinDirectMessage {
                peer_jid,
                target_stanza_id,
            } => Ok(Output::Bool(
                client.pin_direct_message(peer_jid, target_stanza_id).await,
            )),
            Self::UnpinDirectMessage {
                peer_jid,
                target_stanza_id,
            } => Ok(Output::Bool(
                client
                    .unpin_direct_message(peer_jid, target_stanza_id)
                    .await,
            )),
            Self::FetchInbox {
                read_filter,
                message_content,
            } => client
                .fetch_inbox(read_filter.into(), message_content.into())
                .await
                .map(|inbox| Output::FetchInbox(inbox.into()))
                .map_err(RuntimeError::from),
            Self::MarkInboxRead {
                partner_jid,
                thread_id,
            } => client
                .mark_inbox_read(partner_jid, thread_id)
                .await
                .map(|()| Output::Unit)
                .map_err(RuntimeError::from),
            Self::PingServer {} => client
                .ping_server()
                .await
                .map(|()| Output::Unit)
                .map_err(RuntimeError::from),

            Self::FetchRosterContacts {} => client
                .fetch_roster_contacts()
                .await
                .map(|contacts| {
                    Output::FetchRosterContacts(contacts.into_iter().map(Into::into).collect())
                })
                .map_err(RuntimeError::from),
            Self::FetchBlockList {} => client
                .fetch_block_list()
                .await
                .map(|jids| Output::Strings(jids.into_iter().map(|j| j.to_string()).collect()))
                .map_err(RuntimeError::from),
            Self::BlockJids { jids } => client
                .block_jids(jids)
                .await
                .map(|()| Output::Unit)
                .map_err(RuntimeError::from),
            Self::UnblockJids { jids } => client
                .unblock_jids(jids)
                .await
                .map(|()| Output::Unit)
                .map_err(RuntimeError::from),
            Self::UnblockAll {} => client
                .unblock_all()
                .await
                .map(|()| Output::Unit)
                .map_err(RuntimeError::from),
            Self::InviteToRoom {
                room_jid,
                invitee_jid,
                reason,
            } => client
                .invite_to_room(room_jid, invitee_jid, reason)
                .await
                .map(|()| Output::Unit)
                .map_err(RuntimeError::from),
            Self::DeclineRoomInvitation {
                room_jid,
                inviter_jid,
                reason,
            } => client
                .decline_room_invitation(room_jid, inviter_jid, reason)
                .await
                .map(|()| Output::Unit)
                .map_err(RuntimeError::from),
            Self::CreateGroupDm { name, member_jids } => client
                .create_group_dm(name, member_jids)
                .await
                .map(Output::String)
                .map_err(RuntimeError::from),
            Self::RenameGroupDm { room_jid, name } => client
                .rename_group_dm(room_jid, name)
                .await
                .map(|()| Output::Unit)
                .map_err(RuntimeError::from),
            Self::LeaveGroupDm { room_jid } => client
                .leave_group_dm(room_jid)
                .await
                .map(|()| Output::Unit)
                .map_err(RuntimeError::from),
            Self::InviteToGroupDm {
                room_jid,
                invitee_jid,
                history,
            } => client
                .invite_to_group_dm(room_jid, invitee_jid, history.into())
                .await
                .map(|()| Output::Unit)
                .map_err(RuntimeError::from),

            Self::PublishAvatar {
                data,
                mime_type,
                width,
                height,
            } => client
                .publish_avatar(data, mime_type, width, height)
                .await
                .map(Output::String)
                .map_err(RuntimeError::from),
            Self::DisableAvatar {} => client
                .disable_avatar()
                .await
                .map(|()| Output::Unit)
                .map_err(RuntimeError::from),
            Self::FetchVcard4 { jid } => client
                .fetch_vcard4(jid)
                .await
                .map(|vcard| Output::FetchVcard4(vcard.map(Into::into)))
                .map_err(RuntimeError::from),
            Self::FetchRemoteVcard4 { jid } => client
                .fetch_remote_vcard4(jid)
                .await
                .map(|vcard| Output::FetchVcard4(vcard.map(Into::into)))
                .map_err(RuntimeError::from),
            Self::FetchOwnVcard4 {} => client
                .fetch_own_vcard4()
                .await
                .map(|vcard| Output::FetchVcard4(vcard.map(Into::into)))
                .map_err(RuntimeError::from),
            Self::PublishVcard4 { vcard } => client
                .publish_vcard4(vcard.into())
                .await
                .map(|()| Output::Unit)
                .map_err(RuntimeError::from),
            Self::PublishMood { kind, text } => client
                .publish_mood(kind, text)
                .await
                .map(|()| Output::Unit)
                .map_err(RuntimeError::from),
            Self::RetractMood {} => client
                .retract_mood()
                .await
                .map(|()| Output::Unit)
                .map_err(RuntimeError::from),
            Self::PublishActivity {
                general,
                specific,
                text,
                lang,
            } => client
                .publish_activity(general, specific, text, lang)
                .await
                .map(|()| Output::Unit)
                .map_err(RuntimeError::from),
            Self::RetractActivity {} => client
                .retract_activity()
                .await
                .map(|()| Output::Unit)
                .map_err(RuntimeError::from),
            Self::PublishTune { tune } => client
                .publish_tune(tune.into())
                .await
                .map(|()| Output::Unit)
                .map_err(RuntimeError::from),
            Self::RetractTune {} => client
                .retract_tune()
                .await
                .map(|()| Output::Unit)
                .map_err(RuntimeError::from),
            Self::FetchOwnActivity {} => client
                .fetch_own_activity()
                .await
                .map(|activity| Output::FetchOwnActivity(activity.map(Into::into)))
                .map_err(RuntimeError::from),
            Self::FetchUserPepProfile { jid } => client
                .fetch_user_pep_profile(jid)
                .await
                .map(|profile| Output::FetchUserPepProfile(profile.into()))
                .map_err(RuntimeError::from),
            Self::FetchStatusPreference {} => client
                .fetch_status_preference()
                .await
                .map(|pref| Output::FetchStatusPreference(pref.into()))
                .map_err(RuntimeError::from),
            Self::PublishStatusPreference { preference } => client
                .publish_status_preference(preference.into())
                .await
                .map(|()| Output::Unit)
                .map_err(RuntimeError::from),

            Self::FetchUserBookmarks {} => client
                .fetch_user_bookmarks()
                .await
                .map(|items| {
                    Output::FetchUserBookmarks(items.into_iter().map(Into::into).collect())
                })
                .map_err(RuntimeError::from),
            Self::FetchDmBookmarks {} => client
                .fetch_dm_bookmarks()
                .await
                .map(|items| Output::FetchDmBookmarks(items.into_iter().map(Into::into).collect()))
                .map_err(RuntimeError::from),
            Self::SetRoomNotificationMode {
                room_jid,
                mode,
                name,
                rich_payload_opt_in,
            } => client
                .set_room_notification_mode(room_jid, mode.into(), name, rich_payload_opt_in)
                .await
                .map(|out| Output::SetRoomNotificationMode(out.into()))
                .map_err(RuntimeError::from),
            Self::SetRoomMembership {
                room_jid,
                membership,
                name,
            } => client
                .set_room_membership(room_jid, membership.into(), name)
                .await
                .map(|out| Output::SetRoomMembership(out.into()))
                .map_err(RuntimeError::from),
            Self::SetDmNotificationMode {
                dm_jid,
                mode,
                rich_payload_opt_in,
            } => client
                .set_dm_notification_mode(dm_jid, mode.into(), rich_payload_opt_in)
                .await
                .map(|out| Output::SetDmNotificationMode(out.into()))
                .map_err(RuntimeError::from),

            Self::FollowedSpaces {} => client
                .followed_spaces()
                .await
                .map(|spaces| Output::FollowedSpaces(spaces.into_iter().map(Into::into).collect()))
                .map_err(RuntimeError::from),
            Self::BrowseServer { domain } => client
                .browse_server(domain)
                .await
                .map(|listing| Output::BrowseServer(listing.into()))
                .map_err(RuntimeError::from),
            Self::AddChannel { room_jid, name } => client
                .add_channel(room_jid, name)
                .await
                .map(|()| Output::Unit)
                .map_err(RuntimeError::from),
            Self::FollowSpace {
                space,
                name,
                join_rooms,
            } => client
                .follow_space(space.try_into()?, name, join_rooms)
                .await
                .map(|out| Output::AddOutcome(out.into()))
                .map_err(RuntimeError::from),
            Self::AddSpace { space, name } => client
                .add_space(space.try_into()?, name)
                .await
                .map(|out| Output::AddOutcome(out.into()))
                .map_err(RuntimeError::from),
            Self::UnfollowSpace { space } => client
                .unfollow_space(space.try_into()?)
                .await
                .map(|()| Output::Unit)
                .map_err(RuntimeError::from),
            Self::AddEverything { domain } => client
                .add_everything(domain)
                .await
                .map(|out| Output::AddOutcome(out.into()))
                .map_err(RuntimeError::from),
            Self::RemoveChannel { room_jid } => client
                .remove_channel(room_jid)
                .await
                .map(|()| Output::Unit)
                .map_err(RuntimeError::from),
            Self::RemoveSpace { space } => client
                .remove_space(space.try_into()?)
                .await
                .map(|out| Output::RemovalOutcome(out.into()))
                .map_err(RuntimeError::from),
            Self::RemoveServer { domain } => client
                .remove_server(domain)
                .await
                .map(|out| Output::RemovalOutcome(out.into()))
                .map_err(RuntimeError::from),
            Self::SyncSpace { space } => client
                .sync_space(space.try_into()?)
                .await
                .map(|events| Output::SyncSpace(events.into_iter().map(Into::into).collect()))
                .map_err(RuntimeError::from),
            Self::ServerDisplayName { domain } => {
                Ok(Output::OptString(client.server_display_name(domain).await))
            }
            Self::SupportsRemoteRooms {} => Ok(Output::Bool(client.supports_remote_rooms().await)),
            Self::AccountServices {} => client
                .account_services()
                .await
                .map(|services| Output::AccountServices(services.into()))
                .map_err(RuntimeError::from),
            Self::RoomCallService { room_jid } => client
                .room_call_service(room_jid)
                .await
                .map(Output::OptString)
                .map_err(RuntimeError::from),
            Self::PublishSpaceImage {
                service,
                node,
                kind,
                image,
            } => client
                .publish_space_image(service, node, kind.into(), image.into())
                .await
                .map(|()| Output::Unit)
                .map_err(RuntimeError::from),
            Self::SpaceImages { service, node } => client
                .space_images(service, node)
                .await
                .map(|images| {
                    Output::SpaceImages(WaddleSpaceImagesDto {
                        avatar_url: images.avatar_url,
                        banner_url: images.banner_url,
                    })
                })
                .map_err(RuntimeError::from),
            Self::RetractSpaceImage {
                service,
                node,
                kind,
            } => client
                .retract_space_image(service, node, kind.into())
                .await
                .map(|()| Output::Unit)
                .map_err(RuntimeError::from),
            Self::PublishSpaceLink {
                spaces_service_jid,
                space_node,
                room_jid,
                name,
            } => {
                publish_space_link_op(client, &spaces_service_jid, &space_node, &room_jid, &name)
                    .await
            }
            Self::RetractSpaceLink {
                spaces_service_jid,
                space_node,
                room_jid,
            } => retract_space_link_op(client, &spaces_service_jid, &space_node, &room_jid).await,

            Self::ListRoomMembers {
                room_jid,
                affiliation,
            } => client
                .list_room_members(room_jid, affiliation.into())
                .await
                .map(|members| {
                    Output::ListRoomMembers(members.into_iter().map(Into::into).collect())
                })
                .map_err(RuntimeError::from),
            Self::ListRoomBots { room_jid } => client
                .list_room_bots(room_jid)
                .await
                .map(|bots| {
                    Output::ListRoomBots(
                        bots.into_iter()
                            .map(|bot| WaddleRoomBotDto {
                                jid: bot.jid,
                                name: bot.name,
                            })
                            .collect(),
                    )
                })
                .map_err(RuntimeError::from),
            Self::SetRoomAffiliation {
                room_jid,
                target_jid,
                affiliation,
                reason,
            } => client
                .set_room_affiliation(room_jid, target_jid, affiliation.into(), reason)
                .await
                .map(|()| Output::Unit)
                .map_err(RuntimeError::from),
            Self::KickOccupant {
                room_jid,
                nick,
                reason,
            } => client
                .kick_occupant(room_jid, nick, reason)
                .await
                .map(|()| Output::Unit)
                .map_err(RuntimeError::from),
            Self::SearchUsers { query } => client
                .search_users(query)
                .await
                .map(|entries| Output::SearchUsers(entries.into_iter().map(Into::into).collect()))
                .map_err(RuntimeError::from),
            Self::FetchRoomConfig { room_jid } => client
                .fetch_room_config(room_jid)
                .await
                .map(|config| Output::FetchRoomConfig(Box::new(config.into())))
                .map_err(RuntimeError::from),
            Self::SubmitRoomConfig { room_jid, patch } => client
                .submit_room_config(room_jid, (*patch).into())
                .await
                .map(|()| Output::Unit)
                .map_err(RuntimeError::from),
            Self::CreateRoom {
                localpart,
                nick,
                patch,
            } => client
                .create_room(localpart, nick, (*patch).into())
                .await
                .map(Output::String)
                .map_err(RuntimeError::from),
            Self::DestroyRoom { room_jid, reason } => client
                .destroy_room(room_jid, reason)
                .await
                .map(|()| Output::Unit)
                .map_err(RuntimeError::from),
            Self::IsCommunityOwner { tenant_domain } => {
                Ok(Output::Bool(client.is_community_owner(tenant_domain).await))
            }
            Self::AdministeredTenants {} => client
                .administered_tenants()
                .await
                .map(Output::Strings)
                .map_err(RuntimeError::from),
            Self::AdminUsersList {
                prefix,
                page_size,
                after_cursor,
                tenant_domain,
            } => client
                .admin_users_list(prefix, page_size, after_cursor, tenant_domain)
                .await
                .map(|page| Output::AdminUsersList(page.into()))
                .map_err(RuntimeError::from),
            Self::AdminSpacesList { args } => client
                .admin_spaces_list(args.into())
                .await
                .map(|page| Output::AdminSpacesList(page.into()))
                .map_err(RuntimeError::from),
            Self::AdminSpacesCreate { args } => client
                .admin_spaces_create(args.into())
                .await
                .map(|space| Output::AdminSpaceRef(space.into()))
                .map_err(RuntimeError::from),
            Self::AdminSpacesUpdate { args } => client
                .admin_spaces_update(args.into())
                .await
                .map(|space| Output::AdminSpaceRef(space.into()))
                .map_err(RuntimeError::from),
            Self::AdminSpacesDelete {
                space_jid,
                space_node,
                tenant_domain,
            } => client
                .admin_spaces_delete(space_jid, space_node, tenant_domain)
                .await
                .map(|()| Output::Unit)
                .map_err(RuntimeError::from),
            Self::AdminSpacesMembers { args } => client
                .admin_spaces_members(args.into())
                .await
                .map(|page| Output::AdminSpacesMembers(page.into()))
                .map_err(RuntimeError::from),
            Self::AdminSpacesSetRole {
                space_jid,
                space_node,
                member_jid,
                role,
                tenant_domain,
            } => client
                .admin_spaces_set_role(
                    space_jid,
                    space_node,
                    member_jid,
                    role.into(),
                    tenant_domain,
                )
                .await
                .map(|res| Output::AdminSpacesSetRole(res.into()))
                .map_err(RuntimeError::from),
            Self::AdminChannelsList { args } => client
                .admin_channels_list((*args).into())
                .await
                .map(|page| Output::AdminChannelsList(page.into()))
                .map_err(RuntimeError::from),
            Self::AdminChannelsCreate { args } => client
                .admin_channels_create((*args).into())
                .await
                .map(|channel| Output::AdminChannelRef(channel.into()))
                .map_err(RuntimeError::from),
            Self::AdminChannelsUpdate { args } => client
                .admin_channels_update((*args).into())
                .await
                .map(|channel| Output::AdminChannelRef(channel.into()))
                .map_err(RuntimeError::from),
            Self::AdminChannelsDelete {
                channel_jid,
                tenant_domain,
            } => client
                .admin_channels_delete(channel_jid, tenant_domain)
                .await
                .map(|()| Output::Unit)
                .map_err(RuntimeError::from),
            Self::AdminChannelsOccupants { args } => client
                .admin_channels_occupants(args.into())
                .await
                .map(|page| Output::AdminChannelsOccupants(page.into()))
                .map_err(RuntimeError::from),
            Self::AdminChannelsAffiliations { args } => client
                .admin_channels_affiliations(args.into())
                .await
                .map(|page| Output::AdminChannelsAffiliations(page.into()))
                .map_err(RuntimeError::from),
            Self::AdminChannelsSetAffiliation {
                channel_jid,
                member_jid,
                affiliation,
                reason,
                tenant_domain,
            } => client
                .admin_channels_set_affiliation(
                    channel_jid,
                    member_jid,
                    affiliation.into(),
                    reason,
                    tenant_domain,
                )
                .await
                .map(|res| Output::AdminChannelsSetAffiliation(res.into()))
                .map_err(RuntimeError::from),
            Self::AdminChannelsKick {
                channel_jid,
                occupant_jid,
                reason,
                tenant_domain,
            } => client
                .admin_channels_kick(channel_jid, occupant_jid, reason, tenant_domain)
                .await
                .map(|res| Output::AdminChannelsKick(res.into()))
                .map_err(RuntimeError::from),

            Self::FetchFeed {
                community_jid,
                max_items,
            } => client
                .fetch_feed(community_jid, max_items)
                .await
                .map(|items| Output::FetchFeed(items.into_iter().map(Into::into).collect()))
                .map_err(RuntimeError::from),
            Self::PublishFeedPost {
                community_jid,
                post,
            } => client
                .publish_feed_post(community_jid, post.into())
                .await
                .map(|entry| Output::PublishFeedPost(entry.into()))
                .map_err(RuntimeError::from),
            Self::FetchStories {
                author_jid,
                max_items,
            } => client
                .fetch_stories(author_jid, max_items)
                .await
                .map(|stories| Output::FetchStories(stories.into_iter().map(Into::into).collect()))
                .map_err(RuntimeError::from),
            Self::PublishStory { post } => client
                .publish_story(post.into())
                .await
                .map(|story| Output::PublishStory(story.into()))
                .map_err(RuntimeError::from),
            Self::FetchStoryReads {} => client
                .fetch_story_reads()
                .await
                .map(|reads| Output::FetchStoryReads(reads.into_iter().map(Into::into).collect()))
                .map_err(RuntimeError::from),
            Self::PublishStoryReads { reads } => client
                .publish_story_reads(reads.into_iter().map(Into::into).collect())
                .await
                .map(|()| Output::Unit)
                .map_err(RuntimeError::from),
            Self::FetchStoryReactions {
                author_jid,
                story_id,
            } => client
                .fetch_story_reactions(author_jid, story_id)
                .await
                .map(|reactions| Output::FetchStoryReactions(reactions.into()))
                .map_err(RuntimeError::from),
            Self::SetStoryReactions {
                author_jid,
                story_id,
                emojis,
            } => client
                .set_story_reactions(author_jid, story_id, emojis)
                .await
                .map(|()| Output::Unit)
                .map_err(RuntimeError::from),
            Self::FetchCommunityEvents { community_jid } => client
                .fetch_community_events(community_jid)
                .await
                .map(|events| {
                    Output::FetchCommunityEvents(events.into_iter().map(Into::into).collect())
                })
                .map_err(RuntimeError::from),
            Self::PublishCommunityEvent {
                community_jid,
                event,
            } => client
                .publish_community_event(community_jid, (*event).into())
                .await
                .map(|saved| Output::PublishCommunityEvent(Box::new(saved.into())))
                .map_err(RuntimeError::from),
            Self::CancelCommunityEventOccurrence {
                community_jid,
                item_id,
                occurrence,
            } => client
                .cancel_community_event_occurrence(community_jid, item_id, occurrence.into())
                .await
                .map(|saved| Output::PublishCommunityEvent(Box::new(saved.into())))
                .map_err(RuntimeError::from),
            Self::RetractCommunityEvent {
                community_jid,
                item_id,
            } => client
                .retract_community_event(community_jid, item_id)
                .await
                .map(|()| Output::Unit)
                .map_err(RuntimeError::from),
            Self::RsvpCommunityEvent {
                community_jid,
                uid,
                self_jid,
                status,
            } => client
                .rsvp_community_event(community_jid, uid, self_jid, status.into())
                .await
                .map(|()| Output::Unit)
                .map_err(RuntimeError::from),
            Self::EventPlanningItems { room_jid } => client
                .event_planning_items(room_jid)
                .await
                .map(|items| {
                    Output::EventPlanningItems(items.into_iter().map(Into::into).collect())
                })
                .map_err(RuntimeError::from),
            Self::EventPlanningPublish { room_jid, item } => client
                .event_planning_publish(room_jid, (*item).into())
                .await
                .map(|saved| Output::EventPlanningPublish(Box::new(saved.into())))
                .map_err(RuntimeError::from),
            Self::EventPlanningRetract { room_jid, item_id } => client
                .event_planning_retract(room_jid, item_id)
                .await
                .map(|()| Output::Unit)
                .map_err(RuntimeError::from),
            Self::CreateEventRoom { name, private_room } => client
                .create_event_room(name, private_room)
                .await
                .map(Output::String)
                .map_err(RuntimeError::from),
            Self::FetchStickerPacks { owner_jid } => client
                .fetch_sticker_packs(owner_jid)
                .await
                .map(|packs| Output::FetchStickerPacks(packs.into_iter().map(Into::into).collect()))
                .map_err(RuntimeError::from),
            Self::FetchStickerPack {
                owner_jid,
                node,
                pack_id,
            } => client
                .fetch_sticker_pack(owner_jid, node, pack_id)
                .await
                .map(|pack| Output::FetchStickerPack(pack.map(Into::into)))
                .map_err(RuntimeError::from),
            Self::PublishStickerPack { pack } => client
                .publish_sticker_pack((*pack).into())
                .await
                .map(Output::String)
                .map_err(RuntimeError::from),
            Self::ImportStickerPack {
                owner_jid,
                node,
                pack_id,
            } => client
                .import_sticker_pack(owner_jid, node, pack_id)
                .await
                .map(Output::String)
                .map_err(RuntimeError::from),
            Self::RetractStickerPack { pack_id } => {
                Ok(Output::Bool(client.retract_sticker_pack(pack_id).await))
            }

            Self::DiscoverExtensionCommands {} => client
                .discover_extension_commands()
                .await
                .map(|cmds| {
                    Output::DiscoverExtensionCommands(cmds.into_iter().map(Into::into).collect())
                })
                .map_err(RuntimeError::from),
            Self::InvokeExtensionCommand {
                service_jid,
                node,
                room_jid,
            } => client
                .invoke_extension_command(service_jid, node, room_jid)
                .await
                .map(|res| Output::ExtensionCommandResult(Box::new(res.into())))
                .map_err(RuntimeError::from),
            Self::SubmitExtensionCommandForm {
                service_jid,
                node,
                session_id,
                fields,
                action,
                room_jid,
            } => client
                .submit_extension_command_form(
                    service_jid,
                    node,
                    session_id,
                    fields.into_iter().map(Into::into).collect(),
                    action.into(),
                    room_jid,
                )
                .await
                .map(|res| Output::ExtensionCommandResult(Box::new(res.into())))
                .map_err(RuntimeError::from),
            Self::DiscoverExtensionRoutes { user_jid } => {
                discover_extension_routes_op(client, user_jid.as_deref()).await
            }
            Self::FetchExtensionRouteItems { route, room_jid } => {
                fetch_extension_route_items_op(client, &route, &room_jid).await
            }

            Self::SendCallPropose {
                peer_bare_jid,
                sid,
                audio,
                video,
            } => Ok(Output::Bool(
                client
                    .send_call_propose(peer_bare_jid, sid, audio, video)
                    .await,
            )),
            Self::SendCallProceed { peer_full_jid, sid } => Ok(Output::Bool(
                client.send_call_proceed(peer_full_jid, sid).await,
            )),
            Self::SendCallRinging { peer_full_jid, sid } => Ok(Output::Bool(
                client.send_call_ringing(peer_full_jid, sid).await,
            )),
            Self::SendInCallReaction {
                to,
                audience,
                sid,
                emoji,
            } => Ok(Output::Bool(
                client
                    .send_in_call_reaction(to, audience.into(), sid, emoji)
                    .await,
            )),
            Self::SendCallReject { peer_full_jid, sid } => Ok(Output::Bool(
                client.send_call_reject(peer_full_jid, sid).await,
            )),
            Self::SendCallRejectTieBreak { peer_full_jid, sid } => Ok(Output::Bool(
                client.send_call_reject_tie_break(peer_full_jid, sid).await,
            )),
            Self::SendCallRetract { peer_bare_jid, sid } => Ok(Output::Bool(
                client.send_call_retract(peer_bare_jid, sid).await,
            )),
            Self::SendCallRetractTieBreak { peer_full_jid, sid } => Ok(Output::Bool(
                client.send_call_retract_tie_break(peer_full_jid, sid).await,
            )),
            Self::SendCallFinish { peer_full_jid, sid } => Ok(Output::Bool(
                client.send_call_finish(peer_full_jid, sid).await,
            )),
            Self::SendCallFinishWithReason {
                peer_full_jid,
                sid,
                reason,
            } => Ok(Output::Bool(
                client
                    .send_call_finish_with_reason(peer_full_jid, sid, reason.into())
                    .await,
            )),
            Self::SendCallFinishMigrated {
                peer_full_jid,
                old_sid,
                new_sid,
            } => Ok(Output::Bool(
                client
                    .send_call_finish_migrated(peer_full_jid, old_sid, new_sid)
                    .await,
            )),
            Self::SendCallSessionInitiate {
                peer_full_jid,
                initiator_full_jid,
                sid,
                audio,
                video,
            } => Ok(Output::Bool(
                client
                    .send_call_session_initiate(
                        peer_full_jid,
                        initiator_full_jid,
                        sid,
                        audio,
                        video,
                    )
                    .await,
            )),
            Self::SendCallSessionAccept {
                peer_full_jid,
                responder_full_jid,
                sid,
                audio,
                video,
            } => Ok(Output::Bool(
                client
                    .send_call_session_accept(peer_full_jid, responder_full_jid, sid, audio, video)
                    .await,
            )),
            Self::SendCallSessionTerminate {
                peer_full_jid,
                sid,
                reason,
            } => Ok(Output::Bool(
                client
                    .send_call_session_terminate(peer_full_jid, sid, reason.map(Into::into))
                    .await,
            )),
            Self::SendCallSessionTerminateWithOutcome {
                peer_full_jid,
                sid,
                reason,
            } => Ok(Output::SendCallSessionTerminateWithOutcome(
                client
                    .send_call_session_terminate_with_outcome(
                        peer_full_jid,
                        sid,
                        reason.map(Into::into),
                    )
                    .await
                    .into(),
            )),
            Self::FetchExternalServices {} => client
                .fetch_external_services()
                .await
                .map(|services| {
                    Output::FetchExternalServices(services.into_iter().map(Into::into).collect())
                })
                .map_err(RuntimeError::from),
            Self::SendMujiSessionInitiate {
                room_jid,
                mixer_jid,
                initiator_full_jid,
                sid,
                video,
            } => client
                .send_muji_session_initiate(room_jid, mixer_jid, initiator_full_jid, sid, video)
                .await
                .map(|()| Output::Unit)
                .map_err(RuntimeError::from),
            Self::SendMujiSessionTerminate {
                room_jid,
                mixer_jid,
                sid,
            } => client
                .send_muji_session_terminate(room_jid, mixer_jid, sid)
                .await
                .map(|()| Output::Unit)
                .map_err(RuntimeError::from),
            Self::UpdateMujiPresence {
                room_jid,
                nick,
                active,
                preparing,
                video,
                flags,
            } => {
                update_muji_presence_op(client, &room_jid, &nick, active, preparing, video, flags)
                    .await
            }
            Self::ReportCallLifecycle { report } => Ok(Output::ReportCallLifecycle(
                client.report_call_lifecycle(report.into()).await.into(),
            )),
            Self::FetchPushVapidPublicKey { push_service_jid } => {
                Ok(Output::FetchPushVapidPublicKey(
                    client
                        .fetch_push_vapid_public_key(push_service_jid)
                        .await
                        .into(),
                ))
            }
            Self::EnablePushNotifications {
                push_service_jid,
                node,
            } => Ok(Output::Bool(
                client
                    .enable_push_notifications(push_service_jid, node)
                    .await,
            )),
            Self::DisablePushNotifications {
                push_service_jid,
                node,
            } => Ok(Output::Bool(
                client
                    .disable_push_notifications(push_service_jid, node)
                    .await,
            )),
            Self::RegisterPushDevice {
                push_service_jid,
                app_id,
                environment,
                credentials,
            } => Ok(Output::RegisterPushDevice(
                client
                    .register_push_device(
                        push_service_jid,
                        app_id,
                        environment.into(),
                        credentials.into(),
                    )
                    .await
                    .map(Into::into),
            )),
            Self::DisablePushDevice {
                push_service_jid,
                node,
                device_id,
            } => Ok(Output::Bool(
                client
                    .disable_push_device(push_service_jid, node, device_id)
                    .await,
            )),
        }
    }
}

async fn update_muji_presence_op(
    client: &WaddleClient,
    room_jid: &str,
    nick: &str,
    active: bool,
    preparing: bool,
    video: bool,
    flags: WaddleInCallPresenceFlagsDto,
) -> Result<Output, RuntimeError> {
    let room: BareJid = room_jid
        .parse()
        .map_err(|_| RuntimeError::from(WaddleError::InvalidJid))?;
    if room.node().is_none() || nick.trim().is_empty() {
        return Err(RuntimeError::from(WaddleError::InvalidJid));
    }
    let handle = client
        .rust_client_handle()
        .await
        .ok_or_else(|| RuntimeError::from(WaddleError::NotConnected))?;
    let to = format!("{room}/{nick}");
    let mut builder =
        minidom::Element::builder("presence", waddle_xmpp_client::messaging::NS_CLIENT)
            .attr(minidom::rxml::xml_ncname!("to").to_owned(), to.as_str());
    if preparing || active {
        builder = builder.append(waddle_xmpp_client::messaging::build_muji_element(
            waddle_xmpp_client::messaging::MujiElementOptions {
                preparing,
                audio: active,
                video: active && video,
            },
        ));
        if flags.hand_raised || flags.muted {
            builder = builder.append(
                waddle_xmpp_client::messaging::build_in_call_presence_state_element(
                    waddle_xmpp_client::messaging::InCallPresenceMarkers {
                        hand_raised: flags.hand_raised,
                        muted: flags.muted,
                    },
                ),
            );
        }
    }
    let presence = builder
        .append(waddle_xmpp_client::caps::build_client_caps_element())
        .build();
    handle
        .send_stanza(presence)
        .await
        .map_err(|err| runtime_error_from_client(&err))?;
    Ok(Output::Unit)
}

fn runtime_error_from_client(error: &ClientError) -> RuntimeError {
    match error {
        ClientError::Disconnected => RuntimeError::from(WaddleError::NotConnected),
        ClientError::StanzaError(err) => RuntimeError::from(WaddleError::Stanza {
            condition: err.condition.clone(),
            text: err.text.clone(),
        }),
        ClientError::WebSocketConnectTimeout { .. } | ClientError::IqTimeout { .. } => {
            RuntimeError::from(WaddleError::Timeout)
        }
        _ => RuntimeError::from(WaddleError::Transport),
    }
}

fn route_error_to_runtime(error: RouteError<ClientError>) -> RuntimeError {
    match error {
        RouteError::Transport(client) => runtime_error_from_client(&client),
        RouteError::Invalid => RuntimeError::from(WaddleError::InvalidArgument),
        RouteError::Untrusted => RuntimeError::from(WaddleError::UntrustedReply),
        RouteError::Malformed => RuntimeError::from(WaddleError::MalformedResponse),
    }
}

fn now_epoch_ms() -> u64 {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    u64::try_from(millis).unwrap_or(u64::MAX)
}

async fn resolve_remote_name_op(
    client: &WaddleClient,
    remote_names: &AsyncMutex<RemoteNamePolicy>,
    jid_raw: &str,
    _room_jid: Option<&str>,
) -> Result<Output, RuntimeError> {
    let display_names = client.rust_display_names();
    let parsed: Jid = jid_raw
        .parse()
        .map_err(|_| RuntimeError::from(WaddleError::InvalidJid))?;
    let target_bare = match parsed.clone().try_into_full() {
        Ok(full) => {
            let full_jid = Jid::from(full.clone());
            if let Some(real) = display_names.occupant_real_jid(&full_jid) {
                real
            } else {
                let bare = full.to_bare();
                if display_names.is_room(&bare) {
                    return Ok(Output::ResolveRemoteName(WaddleRemoteNameOutcomeDto {
                        status: "skipped_room",
                        name: None,
                        retry_after_ms: None,
                    }));
                }
                bare
            }
        }
        Err(bare) => bare,
    };
    if let Some(name) = display_names.display_name(&target_bare) {
        return Ok(Output::ResolveRemoteName(WaddleRemoteNameOutcomeDto {
            status: "cached",
            name: Some(name),
            retry_after_ms: None,
        }));
    }
    let own_bare = client.rust_account_bare_jid().map_err(RuntimeError::from)?;
    let is_room = display_names.is_room(&target_bare);
    let subject = LookupSubject {
        jid: &target_bare,
        viewer_domain: own_bare.domain().as_str(),
        name_known: false,
        is_room,
    };
    let handle = client
        .rust_client_handle()
        .await
        .ok_or_else(|| RuntimeError::from(WaddleError::NotConnected))?;
    let admission = {
        let mut policy = remote_names.lock().await;
        policy.request(subject, now_epoch_ms())
    };
    match admission {
        Admission::Start => {
            let resolved = resolve_remote_name(&target_bare, |iq| {
                let handle = &handle;
                async move { handle.send_iq_with_timeout(iq, DIRECT_IQ_TIMEOUT).await }
            })
            .await;
            if let Some(ref name) = resolved.name {
                display_names.record(&target_bare, name);
            }
            {
                let mut policy = remote_names.lock().await;
                policy.finish(&target_bare, resolved.outcome, now_epoch_ms());
            }
            let status = if resolved.name.is_some() {
                "found"
            } else {
                match resolved.outcome {
                    waddle_xmpp_client::name_resolver::LookupOutcome::Found => "found",
                    waddle_xmpp_client::name_resolver::LookupOutcome::Absent => "absent",
                    waddle_xmpp_client::name_resolver::LookupOutcome::Refused => "refused",
                    waddle_xmpp_client::name_resolver::LookupOutcome::Transient => "transient",
                }
            };
            Ok(Output::ResolveRemoteName(WaddleRemoteNameOutcomeDto {
                status,
                name: resolved.name,
                retry_after_ms: None,
            }))
        }
        Admission::InFlight => Ok(Output::ResolveRemoteName(WaddleRemoteNameOutcomeDto {
            status: "in_flight",
            name: None,
            retry_after_ms: Some(250),
        })),
        Admission::Throttled { retry_after_ms } => {
            Ok(Output::ResolveRemoteName(WaddleRemoteNameOutcomeDto {
                status: "throttled",
                name: None,
                retry_after_ms: Some(retry_after_ms),
            }))
        }
        Admission::Skip(reason) => {
            let status = match reason {
                SkipReason::NameKnown => "cached",
                SkipReason::OwnDomain => "skipped_own_domain",
                SkipReason::Room => "skipped_room",
                SkipReason::NotAnAccount => "skipped_not_an_account",
                SkipReason::NegativeCached { .. } => "negative_cached",
            };
            Ok(Output::ResolveRemoteName(WaddleRemoteNameOutcomeDto {
                status,
                name: display_names.display_name(&target_bare),
                retry_after_ms: None,
            }))
        }
    }
}

async fn fetch_dm_thread_history_op(
    client: &WaddleClient,
    peer_jid: &str,
    thread_id: &str,
    max_messages: u32,
    before_id: Option<&str>,
    after_id: Option<&str>,
) -> Result<Output, RuntimeError> {
    let peer: BareJid = peer_jid
        .parse()
        .map_err(|_| RuntimeError::from(WaddleError::InvalidJid))?;
    if thread_id.trim().is_empty() {
        return Err(RuntimeError::from(WaddleError::InvalidArgument));
    }
    let handle = client
        .rust_client_handle()
        .await
        .ok_or_else(|| RuntimeError::from(WaddleError::NotConnected))?;
    let iq_id = Uuid::new_v4().to_string();
    let query_id = Uuid::new_v4().to_string();
    let mut builder = MamIqBuilder::new(&iq_id, &query_id, max_messages)
        .with_jid(peer.as_str())
        .thread_id(thread_id);
    if let Some(before) = before_id {
        builder = builder.before(before);
    }
    if let Some(after) = after_id {
        builder = builder.after(after);
    }
    let iq = builder.build();
    let mut rx = handle.events();
    let account = client
        .rust_account_bare_jid()
        .ok()
        .map(|bare| bare.to_string());
    let query = async {
        let mut collector = MamResultCollector::new(&query_id, None, account.as_deref());
        let mut send_iq_fut = Box::pin(handle.send_iq(iq));
        let fin_el = loop {
            tokio::select! {
                result = &mut send_iq_fut => break result?,
                event = rx.recv() => match event {
                    Ok(ClientEvent::MamResult(archived)) => collector.collect(*archived),
                    Ok(_) => {}
                    Err(broadcast::error::RecvError::Closed) => {
                        return Err(ClientError::Disconnected);
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                }
            }
        };
        loop {
            match rx.try_recv() {
                Ok(ClientEvent::MamResult(archived)) => collector.collect(*archived),
                Ok(_) => continue,
                Err(broadcast::error::TryRecvError::Empty)
                | Err(broadcast::error::TryRecvError::Closed) => break,
                Err(broadcast::error::TryRecvError::Lagged(_)) => continue,
            }
        }
        Ok::<_, ClientError>((fin_el, collector.into_messages()))
    };
    let (fin_el, messages) = timeout(MAM_QUERY_TIMEOUT, query)
        .await
        .map_err(|_| RuntimeError::from(WaddleError::Timeout))?
        .map_err(|err| runtime_error_from_client(&err))?;
    let (rsm, is_complete) = parse_fin_from_iq_result(&fin_el);
    let page = MamPage {
        messages,
        rsm,
        query_id,
        is_complete,
    };
    Ok(Output::MamPage(Box::new(page.into())))
}

async fn fetch_threads_op(
    client: &WaddleClient,
    opts: &WaddleFetchThreadsOptionsDto,
) -> Result<Output, RuntimeError> {
    let active_since = match opts.active_since.as_deref() {
        Some(raw) => Some(
            DateTime::parse_from_rfc3339(raw)
                .map(|dt| dt.with_timezone(&Utc))
                .map_err(|_| RuntimeError::from(WaddleError::InvalidArgument))?,
        ),
        None => None,
    };
    let channel = match opts.channel.as_deref() {
        Some(raw) => Some(
            raw.parse::<BareJid>()
                .map_err(|_| RuntimeError::from(WaddleError::InvalidJid))?,
        ),
        None => None,
    };
    let handle = client
        .rust_client_handle()
        .await
        .ok_or_else(|| RuntimeError::from(WaddleError::NotConnected))?;
    let query = FetchThreadsQuery {
        page_size: opts.page_size,
        after_cursor: opts.after_cursor.as_deref(),
        status: opts.status.into(),
        active_since,
        channel,
        search: opts.search.as_deref(),
        sort: opts.sort.into(),
    };
    let request_id = Uuid::new_v4().to_string();
    let iq = build_fetch_threads_iq(&request_id, &query);
    let reply = handle
        .send_iq_with_timeout(iq, DIRECT_IQ_TIMEOUT)
        .await
        .map_err(|err| runtime_error_from_client(&err))?;
    let page = parse_threads_response(&reply)
        .ok_or_else(|| RuntimeError::from(WaddleError::MalformedResponse))?;
    Ok(Output::ThreadsPage(page.into()))
}

async fn publish_space_link_op(
    client: &WaddleClient,
    spaces_service_jid: &str,
    space_node: &str,
    room_jid: &str,
    name: &str,
) -> Result<Output, RuntimeError> {
    let service: BareJid = spaces_service_jid
        .parse()
        .map_err(|_| RuntimeError::from(WaddleError::InvalidJid))?;
    let room: BareJid = room_jid
        .parse()
        .map_err(|_| RuntimeError::from(WaddleError::InvalidJid))?;
    if space_node.trim().is_empty() {
        return Err(RuntimeError::from(WaddleError::InvalidArgument));
    }
    let handle = client
        .rust_client_handle()
        .await
        .ok_or_else(|| RuntimeError::from(WaddleError::NotConnected))?;
    let clean_name = name.trim();
    let conference = BookmarkItem {
        jid: room.clone(),
        name: (!clean_name.is_empty()).then(|| clean_name.to_owned()),
        autojoin: false,
        nick: None,
        password: None,
        extensions: Vec::new(),
    }
    .build_conference_element();
    let iq = build_pubsub_publish_iq(
        &Uuid::new_v4().to_string(),
        Some(&service),
        space_node,
        Some(room.as_str()),
        conference,
        None,
    );
    handle
        .send_iq_with_timeout(iq, DIRECT_IQ_TIMEOUT)
        .await
        .map_err(|err| runtime_error_from_client(&err))?;
    Ok(Output::Unit)
}

async fn retract_space_link_op(
    client: &WaddleClient,
    spaces_service_jid: &str,
    space_node: &str,
    room_jid: &str,
) -> Result<Output, RuntimeError> {
    let service: BareJid = spaces_service_jid
        .parse()
        .map_err(|_| RuntimeError::from(WaddleError::InvalidJid))?;
    let room: BareJid = room_jid
        .parse()
        .map_err(|_| RuntimeError::from(WaddleError::InvalidJid))?;
    if space_node.trim().is_empty() {
        return Err(RuntimeError::from(WaddleError::InvalidArgument));
    }
    let handle = client
        .rust_client_handle()
        .await
        .ok_or_else(|| RuntimeError::from(WaddleError::NotConnected))?;
    let iq = build_pubsub_retract_iq(
        &Uuid::new_v4().to_string(),
        Some(&service),
        space_node,
        room.as_str(),
    );
    handle
        .send_iq_with_timeout(iq, DIRECT_IQ_TIMEOUT)
        .await
        .map_err(|err| runtime_error_from_client(&err))?;
    Ok(Output::Unit)
}

async fn discover_extension_routes_op(
    client: &WaddleClient,
    user_jid: Option<&str>,
) -> Result<Output, RuntimeError> {
    let domain_jid = match user_jid.filter(|raw| !raw.trim().is_empty()) {
        Some(raw) => raw
            .parse::<BareJid>()
            .map_err(|_| RuntimeError::from(WaddleError::InvalidJid))?,
        None => client.rust_account_bare_jid().map_err(RuntimeError::from)?,
    };
    let handle = client
        .rust_client_handle()
        .await
        .ok_or_else(|| RuntimeError::from(WaddleError::NotConnected))?;
    let routes = discover_routes(
        |iq| {
            let handle = &handle;
            async move { handle.send_iq_with_timeout(iq, DIRECT_IQ_TIMEOUT).await }
        },
        domain_jid.domain().as_str(),
    )
    .await
    .map_err(route_error_to_runtime)?;
    Ok(Output::DiscoverExtensionRoutes(routes))
}

async fn fetch_extension_route_items_op(
    client: &WaddleClient,
    route: &WaddleExtensionRoute,
    room_jid: &str,
) -> Result<Output, RuntimeError> {
    let room: BareJid = room_jid
        .parse()
        .map_err(|_| RuntimeError::from(WaddleError::InvalidJid))?;
    let handle = client
        .rust_client_handle()
        .await
        .ok_or_else(|| RuntimeError::from(WaddleError::NotConnected))?;
    let entries = fetch_route_items(
        |iq| {
            let handle = &handle;
            async move { handle.send_iq_with_timeout(iq, DIRECT_IQ_TIMEOUT).await }
        },
        route,
        &room,
    )
    .await
    .map_err(route_error_to_runtime)?;
    Ok(Output::FetchExtensionRouteItems(entries))
}
