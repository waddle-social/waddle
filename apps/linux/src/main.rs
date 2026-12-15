//! Waddle for Linux: GPUI + gpui-kit client.

#[expect(dead_code)]
mod core;
#[expect(dead_code)]
mod platform;
mod theme;

use gpui_kit::{
    component::{label::Label, ThemeMode},
    div,
    prelude::{ParentElement, Styled},
    AppContext, Context, InteractiveElement, IntoElement, Render, Role, StatefulInteractiveElement,
    TaskExt, TestSupportExt, Window, WindowOptions,
};

pub const APP_ID: &str = "social.waddle.Waddle";

/// rustls needs a process-wide crypto provider; aws-lc-rs, as in
/// `waddle-xmpp-client`. Installing twice is harmless.
pub(crate) fn install_crypto_provider() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
}

struct WaddleShell;

impl Render for WaddleShell {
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
            .items_center()
            .justify_center()
            .child(Label::new("Waddle"))
    }
}

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    install_crypto_provider();

    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(|cx| {
            gpui_kit::init(cx);
            theme::register_fonts(cx);
            theme::init_polar_theme(ThemeMode::Dark, None, cx);
            gpui_kit::open_window(WindowOptions::default(), cx, |_, cx| {
                cx.new(|_| WaddleShell)
            })
            .detach_and_log_err(cx);
        });
}

#[cfg(test)]
mod tests {
    use super::WaddleShell;
    use gpui_kit::test::TestWindowExt;
    use gpui_kit::{px, size, AppContext, Role, TestAppContext};

    #[gpui_kit::test]
    fn shell_renders_headlessly(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let window = cx.open_window(size(px(800.), px(600.)), |window, cx| {
            let view = cx.new(|_| WaddleShell);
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
