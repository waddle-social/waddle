//! Shared Polar Huddle visual primitives: embedded brand illustrations,
//! Lucide icons, pastel initials avatars, shape-coded presence indicators,
//! unread capsules, keycaps, section headers, and illustrated empty states.

use std::sync::{Arc, OnceLock};

use gpui_kit::{
    assets::IconName,
    component::{Icon, StyledExt},
    div, img,
    prelude::{FluentBuilder, ParentElement, Styled},
    px, AnyElement, Div, Hsla, Image, ImageFormat, ImageSource, SharedString,
};

use crate::theme::{avatar_tint_index, PolarTokens, DISPLAY_FONT_FAMILY, MONO_FONT_FAMILY};

static WADDLE_MARK_BYTES: &[u8] = include_bytes!("../../data/illustrations/waddle-mark.svg");
static SPOT_CONVERSATION_BYTES: &[u8] =
    include_bytes!("../../data/illustrations/spot-conversation.svg");
static SPOT_EMPTY_BYTES: &[u8] = include_bytes!("../../data/illustrations/spot-empty.svg");
static SPOT_ERROR_BYTES: &[u8] = include_bytes!("../../data/illustrations/spot-error.svg");

static WADDLE_MARK_IMAGE: OnceLock<Arc<Image>> = OnceLock::new();
static SPOT_CONVERSATION_IMAGE: OnceLock<Arc<Image>> = OnceLock::new();
static SPOT_EMPTY_IMAGE: OnceLock<Arc<Image>> = OnceLock::new();
static SPOT_ERROR_IMAGE: OnceLock<Arc<Image>> = OnceLock::new();

pub fn waddle_mark_image() -> Arc<Image> {
    Arc::clone(WADDLE_MARK_IMAGE.get_or_init(|| {
        Arc::new(Image::from_bytes(
            ImageFormat::Svg,
            WADDLE_MARK_BYTES.to_vec(),
        ))
    }))
}

pub fn spot_conversation_image() -> Arc<Image> {
    Arc::clone(SPOT_CONVERSATION_IMAGE.get_or_init(|| {
        Arc::new(Image::from_bytes(
            ImageFormat::Svg,
            SPOT_CONVERSATION_BYTES.to_vec(),
        ))
    }))
}

pub fn spot_empty_image() -> Arc<Image> {
    Arc::clone(SPOT_EMPTY_IMAGE.get_or_init(|| {
        Arc::new(Image::from_bytes(
            ImageFormat::Svg,
            SPOT_EMPTY_BYTES.to_vec(),
        ))
    }))
}

pub fn spot_error_image() -> Arc<Image> {
    Arc::clone(SPOT_ERROR_IMAGE.get_or_init(|| {
        Arc::new(Image::from_bytes(
            ImageFormat::Svg,
            SPOT_ERROR_BYTES.to_vec(),
        ))
    }))
}

pub fn icon(name: IconName, size_px: f32, color: Hsla) -> Icon {
    Icon::new(name).size(px(size_px)).text_color(color)
}

/// Crisp white "belly" rounded tile holding the Waddle penguin emblem.
pub fn waddle_home_tile(size_px: f32, tokens: &PolarTokens) -> Div {
    let inner = (size_px * 0.72).round();
    div()
        .w(px(size_px))
        .h(px(size_px))
        .rounded(px((size_px * 0.27).round()))
        .bg(gpui_kit::rgb(0xffffff))
        .border_1()
        .border_color(tokens.border_soft)
        .flex()
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .child(
            img(ImageSource::Image(waddle_mark_image()))
                .w(px(inner))
                .h(px(inner)),
        )
}

/// "waddle." display wordmark with Aurora Teal period.
pub fn waddle_wordmark(font_size_px: f32, tokens: &PolarTokens) -> Div {
    div()
        .flex()
        .items_baseline()
        .font_family(DISPLAY_FONT_FAMILY)
        .text_size(px(font_size_px))
        .font_bold()
        .line_height(px(font_size_px * 1.1))
        .child(div().text_color(tokens.fg).child("waddle"))
        .child(div().text_color(tokens.live).child("."))
}

pub fn initials_for(name: &str) -> String {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return "?".to_owned();
    }
    let clean = trimmed.split('@').next().unwrap_or(trimmed);
    let mut parts = clean
        .split(|c: char| c.is_whitespace() || c == '.' || c == '_' || c == '-')
        .filter(|p| !p.is_empty());
    let Some(first) = parts.next() else {
        return "?".to_owned();
    };
    let mut out = String::new();
    if let Some(ch) = first.chars().next() {
        out.extend(ch.to_uppercase());
    }
    if let Some(second) = parts.next() {
        if let Some(ch) = second.chars().next() {
            out.extend(ch.to_uppercase());
        }
    }
    out
}

/// Deterministic Polar Huddle pastel circle avatar matching Web & Apple hashes.
pub fn avatar_circle(name: &str, size_px: f32, tokens: &PolarTokens) -> Div {
    let tint = tokens.avatar_tints[avatar_tint_index(name)];
    let text_px = (size_px * 0.40).clamp(10., 22.);
    div()
        .w(px(size_px))
        .h(px(size_px))
        .rounded_full()
        .bg(tint)
        .border_1()
        .border_color(tokens.border_soft)
        .flex()
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .font_family(DISPLAY_FONT_FAMILY)
        .text_size(px(text_px))
        .font_bold()
        .text_color(tokens.avatar_fg)
        .child(initials_for(name))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresenceKind {
    Available,
    Away,
    Dnd,
    Offline,
}

/// Shape-coded presence dot (Available = solid green circle, Away = amber ring,
/// DND = crimson circle with horizontal cutout bar, Offline = hollow circle).
pub fn presence_dot(kind: PresenceKind, size_px: f32, ring_bg: Hsla, tokens: &PolarTokens) -> Div {
    let outer = size_px + 4.;
    let inner = div()
        .w(px(size_px))
        .h(px(size_px))
        .rounded_full()
        .flex()
        .items_center()
        .justify_center();
    let styled = match kind {
        PresenceKind::Available => inner.bg(tokens.presence_available),
        PresenceKind::Away => inner.bg(tokens.presence_away).child(
            div()
                .w(px(size_px * 0.45))
                .h(px(size_px * 0.45))
                .rounded_full()
                .bg(ring_bg),
        ),
        PresenceKind::Dnd => inner.bg(tokens.presence_dnd).child(
            div()
                .w(px((size_px * 0.6).max(4.)))
                .h(px(2.))
                .rounded_full()
                .bg(ring_bg),
        ),
        PresenceKind::Offline => inner
            .bg(ring_bg)
            .border_2()
            .border_color(tokens.presence_offline),
    };
    div()
        .w(px(outer))
        .h(px(outer))
        .rounded_full()
        .bg(ring_bg)
        .flex()
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .child(styled)
}

/// Unread capsule: Beak Gold for `@mentions` / "for you", neutral muted surface for plain unread.
pub fn unread_pill(count: usize, mention: bool, tokens: &PolarTokens) -> Div {
    let text = if count > 99 {
        "99+".to_owned()
    } else if mention {
        format!("@{count}")
    } else {
        count.to_string()
    };
    let pill = div()
        .h(px(20.))
        .min_w(px(20.))
        .px(px(6.))
        .rounded_full()
        .flex()
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .text_xs()
        .font_bold();
    if mention {
        pill.bg(tokens.gold).text_color(tokens.gold_fg).child(text)
    } else {
        pill.bg(tokens.surface_2)
            .border_1()
            .border_color(tokens.border)
            .text_color(tokens.fg_muted)
            .child(text)
    }
}

/// Monospace keyboard shortcut cap (`Ctrl K`, `Esc`).
pub fn kbd_cap(label: impl Into<SharedString>, tokens: &PolarTokens) -> Div {
    div()
        .px(px(6.))
        .py(px(2.))
        .rounded(px(6.))
        .bg(tokens.surface_2)
        .border_1()
        .border_color(tokens.border)
        .font_family(MONO_FONT_FAMILY)
        .text_size(px(11.))
        .font_semibold()
        .text_color(tokens.fg_muted)
        .flex_shrink_0()
        .child(label.into())
}

/// Illustrated empty state using Polar Huddle penguin spot art.
pub fn empty_state(
    image: Arc<Image>,
    title: impl Into<SharedString>,
    subtitle: impl Into<SharedString>,
    tokens: &PolarTokens,
) -> Div {
    div()
        .flex_1()
        .w_full()
        .p(px(32.))
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap(px(12.))
        .child(img(ImageSource::Image(image)).w(px(112.)).h(px(112.)))
        .child(
            div()
                .font_family(DISPLAY_FONT_FAMILY)
                .text_size(px(18.))
                .font_bold()
                .text_color(tokens.fg)
                .child(title.into()),
        )
        .child(
            div()
                .max_w(px(340.))
                .text_sm()
                .text_center()
                .text_color(tokens.fg_muted)
                .child(subtitle.into()),
        )
}

/// Consistent 56px surface header bar shared by Inbox, Feed, Calendar, People.
pub fn section_header(
    title: impl Into<SharedString>,
    subtitle: Option<String>,
    icon_name: IconName,
    trailing: Option<AnyElement>,
    tokens: &PolarTokens,
) -> Div {
    div()
        .h(px(56.))
        .px(px(20.))
        .bg(tokens.surface)
        .border_b_1()
        .border_color(tokens.border_soft)
        .flex()
        .items_center()
        .justify_between()
        .gap(px(12.))
        .flex_shrink_0()
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(10.))
                .min_w_0()
                .child(
                    div()
                        .w(px(34.))
                        .h(px(34.))
                        .rounded(px(10.))
                        .bg(tokens.surface_2)
                        .border_1()
                        .border_color(tokens.border_soft)
                        .flex()
                        .items_center()
                        .justify_center()
                        .flex_shrink_0()
                        .child(icon(icon_name, 16., tokens.fg)),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .min_w_0()
                        .child(
                            div()
                                .font_family(DISPLAY_FONT_FAMILY)
                                .text_size(px(17.))
                                .font_bold()
                                .text_color(tokens.fg)
                                .child(title.into()),
                        )
                        .when_some(subtitle, |col, sub| {
                            col.child(div().text_xs().text_color(tokens.fg_soft).child(sub))
                        }),
                ),
        )
        .when_some(trailing, |bar, elem| bar.child(elem))
}

#[cfg(test)]
mod tests {
    use super::{
        initials_for, spot_conversation_image, spot_empty_image, spot_error_image,
        waddle_mark_image,
    };
    use gpui_kit::ImageFormat;

    #[test]
    fn embedded_illustrations_load_as_non_empty_svg() {
        for img in [
            waddle_mark_image(),
            spot_conversation_image(),
            spot_empty_image(),
            spot_error_image(),
        ] {
            assert_eq!(img.format, ImageFormat::Svg);
            assert!(!img.bytes().is_empty());
        }
        assert_eq!(initials_for("alice@example.com"), "A");
        assert_eq!(initials_for("Joshua Fox"), "JF");
        assert_eq!(initials_for(""), "?");
    }
}
