//! Typed track information from LiveKit's participant listing.

use serde::Deserialize;

use crate::call::{CallBindingId, Identity, TrackSid};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParticipantPublications {
    pub identity: Identity,
    pub binding_id: Option<CallBindingId>,
    pub tracks: Vec<TrackPublication>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct TrackPublication {
    pub sid: TrackSid,
    #[serde(rename = "type", default)]
    pub kind: TrackKind,
    #[serde(default)]
    pub source: TrackSource,
    #[serde(default)]
    pub muted: bool,
}

impl TrackPublication {
    /// A person's own voice: an audio track from a microphone, or one
    /// that declares no source. Screen-share audio is shared content,
    /// which a moderator's mute leaves alone.
    pub fn is_voice(&self) -> bool {
        self.kind == TrackKind::Audio
            && matches!(self.source, TrackSource::Microphone | TrackSource::Unknown)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(from = "ProtoEnum")]
pub enum TrackKind {
    #[default]
    Audio,
    Video,
    Data,
    Unknown,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(from = "ProtoEnum")]
pub enum TrackSource {
    #[default]
    Unknown,
    Camera,
    Microphone,
    ScreenShare,
    ScreenShareAudio,
}

impl From<ProtoEnum> for TrackSource {
    fn from(value: ProtoEnum) -> Self {
        match value {
            ProtoEnum::Number(1) => Self::Camera,
            ProtoEnum::Number(2) => Self::Microphone,
            ProtoEnum::Number(3) => Self::ScreenShare,
            ProtoEnum::Number(4) => Self::ScreenShareAudio,
            ProtoEnum::Name(name) => match name.as_str() {
                "CAMERA" => Self::Camera,
                "MICROPHONE" => Self::Microphone,
                "SCREEN_SHARE" => Self::ScreenShare,
                "SCREEN_SHARE_AUDIO" => Self::ScreenShareAudio,
                _ => Self::Unknown,
            },
            ProtoEnum::Number(_) => Self::Unknown,
        }
    }
}

// Protobuf JSON accepts the enum name or its number. Unknown values
// remain distinct from omitted fields, which get the protobuf default.
#[derive(Deserialize)]
#[serde(untagged)]
enum ProtoEnum {
    Name(String),
    Number(i32),
}

impl From<ProtoEnum> for TrackKind {
    fn from(value: ProtoEnum) -> Self {
        match value {
            ProtoEnum::Number(0) => Self::Audio,
            ProtoEnum::Number(1) => Self::Video,
            ProtoEnum::Number(2) => Self::Data,
            ProtoEnum::Name(name) => match name.as_str() {
                "AUDIO" => Self::Audio,
                "VIDEO" => Self::Video,
                "DATA" => Self::Data,
                _ => Self::Unknown,
            },
            ProtoEnum::Number(_) => Self::Unknown,
        }
    }
}
