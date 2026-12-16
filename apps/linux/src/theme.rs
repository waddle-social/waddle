//! Polar Huddle design tokens and theme mapping onto `gpui_kit::component::Theme`.

use std::rc::Rc;

use gpui_kit::{
    component::{ActiveTheme, Theme, ThemeConfig, ThemeMode},
    point, px, rgb, rgba, App, BoxShadow, Hsla, SharedString, Window,
};
use waddle_xmpp_core::xep0392;

pub const UI_FONT_FAMILY: &str = "Atkinson Hyperlegible Next";
pub const DISPLAY_FONT_FAMILY: &str = "Bricolage Grotesque";
pub const MONO_FONT_FAMILY: &str = "Atkinson Hyperlegible Mono";

/// Semantic Polar Huddle tokens for custom surfaces (rail, presence, gold badges,
/// avatar tints, code blocks, message bubbles) alongside `gpui-component`'s `Theme`.
#[derive(Debug, Clone, Copy)]
pub struct PolarTokens {
    pub is_dark: bool,
    pub bg: Hsla,
    pub bg_rail: Hsla,
    pub surface: Hsla,
    pub surface_2: Hsla,
    pub surface_code: Hsla,
    pub sea: Hsla,
    pub sea_shallow: Hsla,
    pub border_soft: Hsla,
    pub border: Hsla,
    pub border_strong: Hsla,
    pub fg: Hsla,
    pub fg_muted: Hsla,
    pub fg_soft: Hsla,
    pub action: Hsla,
    pub action_fg: Hsla,
    pub action_text: Hsla,
    pub action_subtle: Hsla,
    pub gold: Hsla,
    pub gold_fg: Hsla,
    pub gold_text: Hsla,
    pub gold_subtle: Hsla,
    pub live: Hsla,
    pub live_text: Hsla,
    pub live_subtle: Hsla,
    pub danger: Hsla,
    pub danger_text: Hsla,
    pub danger_subtle: Hsla,
    pub warning: Hsla,
    pub warning_text: Hsla,
    pub warning_subtle: Hsla,
    pub presence_available: Hsla,
    pub presence_away: Hsla,
    pub presence_dnd: Hsla,
    pub presence_offline: Hsla,
    pub state_hover: Hsla,
    pub state_selected: Hsla,
    pub scrim: Hsla,
    pub edge_light: Hsla,
    pub avatar_fg: Hsla,
    pub avatar_tints: [Hsla; 6],
}

impl PolarTokens {
    /// Resting card & composer elevation (`elev.1`).
    pub fn elev_1(&self) -> Vec<BoxShadow> {
        if self.is_dark {
            vec![
                BoxShadow {
                    color: self.edge_light,
                    offset: point(px(0.), px(1.)),
                    blur_radius: px(0.),
                    spread_radius: px(0.),
                    inset: true,
                },
                BoxShadow {
                    color: hex_a(0x0000_0066),
                    offset: point(px(0.), px(1.)),
                    blur_radius: px(3.),
                    spread_radius: px(0.),
                    inset: false,
                },
            ]
        } else {
            vec![BoxShadow {
                color: hex_a(0x0b0e_1312),
                offset: point(px(0.), px(1.)),
                blur_radius: px(3.),
                spread_radius: px(0.),
                inset: false,
            }]
        }
    }

    /// Hover toolbar & popover elevation (`elev.2`).
    pub fn elev_2(&self) -> Vec<BoxShadow> {
        if self.is_dark {
            vec![
                BoxShadow {
                    color: self.edge_light,
                    offset: point(px(0.), px(1.)),
                    blur_radius: px(0.),
                    spread_radius: px(0.),
                    inset: true,
                },
                BoxShadow {
                    color: hex_a(0x0000_0099),
                    offset: point(px(0.), px(10.)),
                    blur_radius: px(24.),
                    spread_radius: px(-6.),
                    inset: false,
                },
                BoxShadow {
                    color: hex_a(0x0000_0059),
                    offset: point(px(0.), px(2.)),
                    blur_radius: px(6.),
                    spread_radius: px(0.),
                    inset: false,
                },
            ]
        } else {
            vec![
                BoxShadow {
                    color: hex_a(0x0b0e_1326),
                    offset: point(px(0.), px(10.)),
                    blur_radius: px(24.),
                    spread_radius: px(-6.),
                    inset: false,
                },
                BoxShadow {
                    color: hex_a(0x0b0e_1310),
                    offset: point(px(0.), px(2.)),
                    blur_radius: px(6.),
                    spread_radius: px(0.),
                    inset: false,
                },
            ]
        }
    }

    /// Dialog, sign-in card & modal elevation (`elev.3`).
    pub fn elev_3(&self) -> Vec<BoxShadow> {
        if self.is_dark {
            vec![
                BoxShadow {
                    color: self.edge_light,
                    offset: point(px(0.), px(1.)),
                    blur_radius: px(0.),
                    spread_radius: px(0.),
                    inset: true,
                },
                BoxShadow {
                    color: hex_a(0x0000_00b3),
                    offset: point(px(0.), px(24.)),
                    blur_radius: px(56.),
                    spread_radius: px(-12.),
                    inset: false,
                },
            ]
        } else {
            vec![
                BoxShadow {
                    color: hex_a(0x0b0e_1333),
                    offset: point(px(0.), px(24.)),
                    blur_radius: px(52.),
                    spread_radius: px(-14.),
                    inset: false,
                },
                BoxShadow {
                    color: hex_a(0x0b0e_1314),
                    offset: point(px(0.), px(2.)),
                    blur_radius: px(8.),
                    spread_radius: px(0.),
                    inset: false,
                },
            ]
        }
    }
}

fn hex(value: u32) -> Hsla {
    rgb(value).into()
}

fn hex_a(value: u32) -> Hsla {
    rgba(value).into()
}

pub fn daylight_tokens() -> PolarTokens {
    PolarTokens {
        is_dark: false,
        bg: hex(0xf8fafd),
        bg_rail: hex(0xffffff),
        surface: hex(0xffffff),
        surface_2: hex(0xedf0f4),
        surface_code: hex(0xedf0f4),
        sea: hex(0xf1f8ff),
        sea_shallow: hex(0xc4dfff),
        border_soft: hex(0xdbe0e6),
        border: hex(0xc8ced6),
        border_strong: hex(0x737d88),
        fg: hex(0x060f19),
        fg_muted: hex(0x38424e),
        fg_soft: hex(0x525c67),
        action: hex(0x0f4376),
        action_fg: hex(0xffffff),
        action_text: hex(0x6b4c00),
        action_subtle: hex(0xffeed0),
        gold: hex(0xffc139),
        gold_fg: hex(0x060f19),
        gold_text: hex(0x6b4c00),
        gold_subtle: hex(0xffeed0),
        live: hex(0x007176),
        live_text: hex(0x005256),
        live_subtle: hex(0xebfafb),
        danger: hex(0xd33944),
        danger_text: hex(0xaa1d2c),
        danger_subtle: hex(0xfff4f3),
        warning: hex(0xe77412),
        warning_text: hex(0x924500),
        warning_subtle: hex(0xfff4ee),
        presence_available: hex(0x0a924b),
        presence_away: hex(0xbb8800),
        presence_dnd: hex(0xd33944),
        presence_offline: hex(0x737d88),
        state_hover: hex_a(0x060f_190f),
        state_selected: hex_a(0x060f_191a),
        scrim: hex_a(0x060f_1980),
        edge_light: hex_a(0x0000_0000),
        avatar_fg: hex(0x060f19),
        avatar_tints: [
            hex(0xffe0a9),
            hex(0xc4dfff),
            hex(0xdbe0e6),
            hex(0xb4eef1),
            hex(0xffcfcc),
            hex(0xbceac7),
        ],
    }
}

pub fn night_tokens() -> PolarTokens {
    PolarTokens {
        is_dark: true,
        bg: hex(0x060f19),
        bg_rail: hex(0x0a131e),
        surface: hex(0x111a25),
        surface_2: hex(0x1a242f),
        surface_code: hex(0x020912),
        sea: hex(0x041a32),
        sea_shallow: hex(0x062c50),
        border_soft: hex(0x28333f),
        border: hex(0x3b4653),
        border_strong: hex(0x9aa2ad),
        fg: hex(0xedf0f4),
        fg_muted: hex(0xc1c8d0),
        fg_soft: hex(0x9aa2ad),
        action: hex(0xffc139),
        action_fg: hex(0x060f19),
        action_text: hex(0xffd27d),
        action_subtle: hex(0x2b1c00),
        gold: hex(0xffc139),
        gold_fg: hex(0x060f19),
        gold_text: hex(0xffd27d),
        gold_subtle: hex(0x2b1c00),
        live: hex(0x4ed7df),
        live_text: hex(0x85e5ea),
        live_subtle: hex(0x002021),
        danger: hex(0xd33944),
        danger_text: hex(0xffafac),
        danger_subtle: hex(0x360307),
        warning: hex(0xfc924b),
        warning_text: hex(0xffb486),
        warning_subtle: hex(0x2d1000),
        presence_available: hex(0x67c986),
        presence_away: hex(0xffc139),
        presence_dnd: hex(0xff8987),
        presence_offline: hex(0x9aa2ad),
        state_hover: hex_a(0xedf0_f40f),
        state_selected: hex_a(0xedf0_f41a),
        scrim: hex_a(0x0209_12b8),
        edge_light: hex_a(0xffff_ff0f),
        avatar_fg: hex(0x060f19),
        avatar_tints: [
            hex(0xffe0a9),
            hex(0xc4dfff),
            hex(0xdbe0e6),
            hex(0xb4eef1),
            hex(0xffcfcc),
            hex(0xbceac7),
        ],
    }
}

pub fn polar_tokens(cx: &App) -> PolarTokens {
    if cx.theme().mode.is_dark() {
        night_tokens()
    } else {
        daylight_tokens()
    }
}

/// Waddle's desktop navigation rail and channel sidebar stay Night-themed
/// (`#0a131e`) in both Night and Daylight modes for anchored contrast.
pub fn chrome_tokens() -> PolarTokens {
    night_tokens()
}

fn daylight_config() -> ThemeConfig {
    let mut cfg: ThemeConfig = serde_json::from_str(
        r##"{
            "name": "Polar Huddle Daylight",
            "mode": "light",
            "font.family": "Atkinson Hyperlegible Next",
            "font.size": 15.0,
            "mono_font.family": "Atkinson Hyperlegible Mono",
            "mono_font.size": 13.0,
            "radius": 8,
            "radius.lg": 14,
            "colors": {
                "background": "#f8fafd",
                "foreground": "#060f19",
                "muted.background": "#edf0f4",
                "muted.foreground": "#525c67",
                "border": "#c8ced6",
                "ring": "#397dc4",
                "accent.background": "#ffeed0",
                "accent.foreground": "#060f19",
                "primary.background": "#0f4376",
                "primary.hover.background": "#062c50",
                "primary.active.background": "#062c50",
                "primary.foreground": "#ffffff",
                "secondary.background": "#edf0f4",
                "secondary.hover.background": "#dbe0e6",
                "secondary.foreground": "#060f19",
                "popover.background": "#ffffff",
                "popover.foreground": "#060f19",
                "sidebar.background": "#ffffff",
                "sidebar.foreground": "#060f19",
                "sidebar.border": "#dbe0e6",
                "sidebar.accent.background": "#edf0f4",
                "sidebar.accent.foreground": "#060f19",
                "sidebar.primary.background": "#0f4376",
                "sidebar.primary.foreground": "#ffffff",
                "list.background": "#f8fafd",
                "list.hover.background": "#edf0f4",
                "list.active.background": "#dbe0e6",
                "list.active.border": "#0f4376",
                "info.background": "#397dc4",
                "success.background": "#0a924b",
                "warning.background": "#e77412",
                "link.hover": "#062c50"
            }
        }"##,
    )
    .expect("valid Polar Huddle Daylight ThemeConfig JSON");
    cfg.is_default = true;
    cfg
}

fn night_config() -> ThemeConfig {
    let mut cfg: ThemeConfig = serde_json::from_str(
        r##"{
            "name": "Polar Huddle Night",
            "mode": "dark",
            "font.family": "Atkinson Hyperlegible Next",
            "font.size": 15.0,
            "mono_font.family": "Atkinson Hyperlegible Mono",
            "mono_font.size": 13.0,
            "radius": 8,
            "radius.lg": 14,
            "colors": {
                "background": "#060f19",
                "foreground": "#edf0f4",
                "muted.background": "#1a242f",
                "muted.foreground": "#9aa2ad",
                "border": "#3b4653",
                "ring": "#9eccff",
                "accent.background": "#2b1c00",
                "accent.foreground": "#ffd27d",
                "primary.background": "#ffc139",
                "primary.hover.background": "#ffd27d",
                "primary.active.background": "#ffd27d",
                "primary.foreground": "#060f19",
                "secondary.background": "#1a242f",
                "secondary.hover.background": "#232e39",
                "secondary.foreground": "#edf0f4",
                "popover.background": "#111a25",
                "popover.foreground": "#edf0f4",
                "sidebar.background": "#0a131e",
                "sidebar.foreground": "#edf0f4",
                "sidebar.border": "#28333f",
                "sidebar.accent.background": "#1a242f",
                "sidebar.accent.foreground": "#edf0f4",
                "sidebar.primary.background": "#ffc139",
                "sidebar.primary.foreground": "#060f19",
                "list.background": "#060f19",
                "list.hover.background": "#111a25",
                "list.active.background": "#1a242f",
                "list.active.border": "#ffc139",
                "info.background": "#78b5f9",
                "success.background": "#67c986",
                "warning.background": "#fc924b",
                "link.hover": "#ffd27d"
            }
        }"##,
    )
    .expect("valid Polar Huddle Night ThemeConfig JSON");
    cfg.is_default = true;
    cfg
}

pub fn register_fonts(cx: &App) {
    let fonts = vec![
        include_bytes!("../data/fonts/AtkinsonHyperlegibleNext.ttf")
            .as_slice()
            .into(),
        include_bytes!("../data/fonts/AtkinsonHyperlegibleNext-Italic.ttf")
            .as_slice()
            .into(),
        include_bytes!("../data/fonts/AtkinsonHyperlegibleMono.ttf")
            .as_slice()
            .into(),
        include_bytes!("../data/fonts/AtkinsonHyperlegibleMono-Italic.ttf")
            .as_slice()
            .into(),
        include_bytes!("../data/fonts/BricolageGrotesque.ttf")
            .as_slice()
            .into(),
    ];
    if let Err(error) = cx.text_system().add_fonts(fonts) {
        tracing::warn!(%error, "failed to register embedded Polar Huddle fonts");
    }
}

pub fn init_polar_theme(mode: ThemeMode, window: Option<&mut Window>, cx: &mut App) {
    let light = Rc::new(daylight_config());
    let dark = Rc::new(night_config());
    Theme::update(cx, |theme| {
        theme.light_theme = light;
        theme.dark_theme = dark;
        theme.font_family = SharedString::from(UI_FONT_FAMILY);
        theme.mono_font_family = SharedString::from(MONO_FONT_FAMILY);
    });
    Theme::change(mode, window, cx);
}

/// XEP-0392 consistent color for an author identifier (nick in MUC, bare JID in DM).
pub fn nick_color(identifier: &str, dark: bool) -> Hsla {
    let lightness = if dark { 68.0 } else { 45.0 };
    let (r, g, b) = xep0392::generate_color_with_params(identifier, 100.0, lightness).to_rgb();
    hex((u32::from(r) << 16) | (u32::from(g) << 8) | u32::from(b))
}

/// DJB2 modulo 6 avatar tint index matching Apple/web clients.
pub fn avatar_tint_index(name: &str) -> usize {
    let mut hash: u32 = 5381;
    for byte in name.as_bytes() {
        hash = hash.wrapping_mul(33).wrapping_add(u32::from(*byte));
    }
    (hash as usize) % 6
}

#[cfg(test)]
mod tests {
    use super::{avatar_tint_index, daylight_tokens, init_polar_theme, nick_color, night_tokens};
    use gpui_kit::{
        component::{ActiveTheme, ThemeMode},
        TestAppContext,
    };

    #[test]
    fn nick_color_and_avatar_tint_are_deterministic() {
        assert_eq!(
            nick_color("alice@waddle.social", true),
            nick_color("alice@waddle.social", true)
        );
        assert_ne!(
            nick_color("alice@waddle.social", true),
            nick_color("alice@waddle.social", false)
        );
        assert!(avatar_tint_index("Alice") < 6);
        assert_eq!(avatar_tint_index("Alice"), avatar_tint_index("Alice"));
    }

    #[gpui_kit::test]
    fn polar_theme_switches_between_daylight_and_night(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            init_polar_theme(ThemeMode::Light, None, cx);
            assert_eq!(cx.theme().mode, ThemeMode::Light);
            assert_eq!(cx.theme().background, daylight_tokens().bg);

            init_polar_theme(ThemeMode::Dark, None, cx);
            assert_eq!(cx.theme().mode, ThemeMode::Dark);
            assert_eq!(cx.theme().background, night_tokens().bg);
        });
    }
}
