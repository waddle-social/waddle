//! Presence mode + auto-away (10m Away / 30m XA), vCard4, avatars (XEP-0084
//! <=512px PNG resize), PEP mood/activity/tune, People directory, and
//! rate-limited remote vCard name lookup.

use std::collections::HashMap;
use std::io::Cursor;
use std::time::{Duration, Instant};

use image::imageops::FilterType;
use image::ImageFormat;
use waddle_xmpp_client_ffi::{
    WaddleActivity, WaddleManualStatus, WaddleMood, WaddlePresence, WaddleStatusPreference,
    WaddleTune,
};

use super::media::{decode_image_safe, ImageDecodeError};

pub const AUTO_AWAY_DELAY: Duration = Duration::from_secs(10 * 60);
pub const AUTO_XA_DELAY: Duration = Duration::from_secs(30 * 60);
const MAX_AVATAR_DIM: u32 = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresenceMode {
    Automatic,
    Online,
    Away,
    Dnd,
}

impl From<WaddleStatusPreference> for PresenceMode {
    fn from(pref: WaddleStatusPreference) -> Self {
        match pref {
            WaddleStatusPreference::Automatic => Self::Automatic,
            WaddleStatusPreference::Manual { status } => match status {
                WaddleManualStatus::Available | WaddleManualStatus::Chat => Self::Online,
                WaddleManualStatus::Away => Self::Away,
                WaddleManualStatus::Dnd => Self::Dnd,
            },
        }
    }
}

impl From<PresenceMode> for WaddleStatusPreference {
    fn from(mode: PresenceMode) -> Self {
        match mode {
            PresenceMode::Automatic => Self::Automatic,
            PresenceMode::Online => Self::Manual {
                status: WaddleManualStatus::Available,
            },
            PresenceMode::Away => Self::Manual {
                status: WaddleManualStatus::Away,
            },
            PresenceMode::Dnd => Self::Manual {
                status: WaddleManualStatus::Dnd,
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EffectiveShow {
    Online,
    Away,
    Xa,
    Dnd,
    Offline,
}

impl EffectiveShow {
    pub fn label(self) -> &'static str {
        match self {
            Self::Online => "Online",
            Self::Away => "Away",
            Self::Xa => "Extended away",
            Self::Dnd => "Do not disturb",
            Self::Offline => "Offline",
        }
    }
}

pub fn display_name_for_jid(jid: &str) -> String {
    let bare = jid.split('/').next().unwrap_or(jid);
    bare.split('@')
        .next()
        .filter(|local| !local.is_empty())
        .unwrap_or(bare)
        .to_owned()
}

pub fn presence_from_ffi(presence_type: &str, show: Option<&str>) -> EffectiveShow {
    if presence_type == "unavailable" {
        EffectiveShow::Offline
    } else {
        match show {
            Some("away") => EffectiveShow::Away,
            Some("xa") => EffectiveShow::Xa,
            Some("dnd") => EffectiveShow::Dnd,
            _ => EffectiveShow::Online,
        }
    }
}

#[derive(Debug)]
pub struct PresenceState {
    pub mode: PresenceMode,
    pub status_message: Option<String>,
    pub last_input: Instant,
    pub own_activity: Option<WaddleActivity>,
    pub by_jid: HashMap<String, EffectiveShow>,
    pub status_by_jid: HashMap<String, String>,
}

impl Default for PresenceState {
    fn default() -> Self {
        Self {
            mode: PresenceMode::Automatic,
            status_message: None,
            last_input: Instant::now(),
            own_activity: None,
            by_jid: HashMap::new(),
            status_by_jid: HashMap::new(),
        }
    }
}

impl PresenceState {
    pub fn record_input(&mut self, now: Instant) {
        self.last_input = now;
    }

    pub fn effective_own_show(&self, now: Instant) -> EffectiveShow {
        match self.mode {
            PresenceMode::Online => EffectiveShow::Online,
            PresenceMode::Away => EffectiveShow::Away,
            PresenceMode::Dnd => EffectiveShow::Dnd,
            PresenceMode::Automatic => {
                let idle = now.saturating_duration_since(self.last_input);
                if idle >= AUTO_XA_DELAY {
                    EffectiveShow::Xa
                } else if idle >= AUTO_AWAY_DELAY {
                    EffectiveShow::Away
                } else {
                    EffectiveShow::Online
                }
            }
        }
    }

    pub fn observe_presence(&mut self, presence: &WaddlePresence, own_bare_jid: &str) {
        let Some(from) = presence.from.as_deref() else {
            return;
        };
        let bare = from.split('/').next().unwrap_or(from);
        if bare.eq_ignore_ascii_case(own_bare_jid) {
            return;
        }
        let show = presence_from_ffi(&presence.presence_type, presence.show.as_deref());
        self.by_jid.insert(bare.to_owned(), show);
        if let Some(status) = presence.status.as_ref().filter(|s| !s.trim().is_empty()) {
            self.status_by_jid.insert(bare.to_owned(), status.clone());
        }
    }

    /// True if another device of this account is advertising `talking` activity
    /// (so our profile editor must not overwrite or clear it).
    pub fn has_remote_call_activity(&self) -> bool {
        self.own_activity
            .as_ref()
            .is_some_and(|act| act.general == "talking")
    }
}

/// XEP-0108 general activities offered in the picker (intentionally excludes
/// `talking`, which is reserved for active calls).
pub const PICKER_ACTIVITIES: &[&str] = &[
    "doing_chores",
    "drinking",
    "eating",
    "exercising",
    "grooming",
    "having_appointment",
    "inactive",
    "relaxing",
    "traveling",
    "working",
];

pub const PICKER_MOODS: &[&str] = &[
    "happy", "excited", "calm", "curious", "focused", "tired", "sad", "stressed", "playful",
    "grateful",
];

/// Resize and re-encode an uploaded avatar image to at most 512x512 PNG.
pub fn encode_avatar_png(bytes: &[u8]) -> Result<(Vec<u8>, u32, u32), ImageDecodeError> {
    let decoded = decode_image_safe(bytes)?;
    let frame = decoded
        .frames
        .into_iter()
        .next()
        .ok_or(ImageDecodeError::Decode)?;
    let dyn_img = image::DynamicImage::ImageRgba8(frame);
    let resized = if dyn_img.width() > MAX_AVATAR_DIM || dyn_img.height() > MAX_AVATAR_DIM {
        dyn_img.resize(MAX_AVATAR_DIM, MAX_AVATAR_DIM, FilterType::Lanczos3)
    } else {
        dyn_img
    };
    let w = resized.width();
    let h = resized.height();
    let mut out = Vec::new();
    resized
        .write_to(&mut Cursor::new(&mut out), ImageFormat::Png)
        .map_err(|_| ImageDecodeError::Decode)?;
    Ok((out, w, h))
}

pub fn mood_label(mood: &WaddleMood) -> String {
    match &mood.text {
        Some(text) if !text.trim().is_empty() => format!("{} ({text})", mood.kind),
        _ => mood.kind.clone(),
    }
}

pub fn tune_label(tune: &WaddleTune) -> Option<String> {
    match (tune.artist.as_deref(), tune.title.as_deref()) {
        (Some(a), Some(t)) => Some(format!("{t} — {a}")),
        (None, Some(t)) => Some(t.to_owned()),
        (Some(a), None) => Some(a.to_owned()),
        (None, None) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        encode_avatar_png, EffectiveShow, PresenceMode, PresenceState, AUTO_AWAY_DELAY,
        AUTO_XA_DELAY,
    };
    use image::{ImageFormat, RgbaImage};
    use std::io::Cursor;
    use std::time::Instant;

    #[test]
    fn auto_away_transitions_at_10m_and_30m() {
        let now = Instant::now();
        let mut p = PresenceState::default();
        p.record_input(now);
        assert_eq!(p.effective_own_show(now), EffectiveShow::Online);
        assert_eq!(
            p.effective_own_show(now + AUTO_AWAY_DELAY),
            EffectiveShow::Away
        );
        assert_eq!(p.effective_own_show(now + AUTO_XA_DELAY), EffectiveShow::Xa);
        p.mode = PresenceMode::Dnd;
        assert_eq!(
            p.effective_own_show(now + AUTO_XA_DELAY),
            EffectiveShow::Dnd
        );
    }

    #[test]
    fn avatar_resize_caps_dimensions_at_512() {
        let big = RgbaImage::new(800, 400);
        let mut png = Vec::new();
        big.write_to(&mut Cursor::new(&mut png), ImageFormat::Png)
            .unwrap();
        let (_out, w, h) = encode_avatar_png(&png).unwrap();
        assert!(w <= 512 && h <= 512);
        assert_eq!((w, h), (512, 256));
    }
}
