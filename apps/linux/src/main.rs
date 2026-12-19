//! Waddle for Linux: GPUI + gpui-kit client.

mod core;
mod platform;
mod theme;
mod ui;

use gpui_kit::{
    component::{Root, ThemeMode},
    px, size, AppContext, Bounds, TaskExt, TitlebarOptions, WindowBounds, WindowOptions,
};

use crate::platform::portals;
use crate::platform::single_instance::{claim_or_activate, InstanceRole};
use crate::ui::app::AppModel;
use crate::ui::shell::WaddleWindow;
use crate::ui::shortcuts::bind_global_shortcuts;

pub const APP_ID: &str = "social.waddle.Waddle";

/// rustls needs a process-wide crypto provider; aws-lc-rs, as in
/// `waddle-xmpp-client`. Installing twice is harmless.
pub(crate) fn install_crypto_provider() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
}

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    install_crypto_provider();

    let (act_tx, act_rx) = async_channel::unbounded();
    let _instance_guard = match claim_or_activate(act_tx) {
        InstanceRole::SecondaryNotified => return,
        other => other,
    };

    let (portal_tx, portal_rx) = async_channel::unbounded();
    portals::spawn_portal_listeners(portal_tx);

    gpui_kit::application()
        .with_assets(gpui_kit::assets::AllAssets)
        .run(move |cx| {
            gpui_kit::init(cx);
            bind_global_shortcuts(cx);
            theme::register_fonts(cx);
            theme::init_polar_theme(ThemeMode::Dark, None, cx);

            let portal_rx = portal_rx.clone();
            let act_rx = act_rx.clone();
            let options = WindowOptions {
                app_id: Some(APP_ID.into()),
                window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                    None,
                    size(px(1240.), px(820.)),
                    cx,
                ))),
                window_min_size: Some(size(px(760.), px(520.))),
                titlebar: Some(TitlebarOptions {
                    title: Some("Waddle".into()),
                    appears_transparent: true,
                    traffic_light_position: None,
                }),
                ..WindowOptions::default()
            };
            gpui_kit::open_window(options, cx, move |window, cx| {
                let app_model =
                    cx.new(|cx| AppModel::new(portal_rx, Some(act_rx), true, window, cx));
                let shell = cx.new(|cx| WaddleWindow::new(app_model, window, cx));
                cx.new(|cx| Root::new(shell, window, cx))
            })
            .detach_and_log_err(cx);
        });

    core::runtime::shutdown();
}

#[cfg(test)]
mod tests {
    use super::theme;
    use gpui_kit::test::TestWindowExt;
    use gpui_kit::{
        div, px, size, AppContext, Context, InteractiveElement, IntoElement, Render, Role,
        StatefulInteractiveElement, Styled, TestAppContext, TestSupportExt, Window,
    };

    struct TestShell;

    impl Render for TestShell {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let tokens = theme::polar_tokens(cx);
            div()
                .id("waddle-shell")
                .role(Role::Main)
                .test_support()
                .flex()
                .flex_col()
                .size_full()
                .bg(tokens.bg)
                .text_color(tokens.fg)
        }
    }

    #[gpui_kit::test]
    fn shell_renders_headlessly(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let window = cx.open_window(size(px(800.), px(600.)), |window, cx| {
            let view = cx.new(|_| TestShell);
            gpui_kit::base::Root::new(view, window, cx)
        });
        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            let shell = window.find("waddle-shell");
            assert_eq!(shell.role(), Some(Role::Main));
            assert!(shell.visible());
        })
        .unwrap();
    }
}
