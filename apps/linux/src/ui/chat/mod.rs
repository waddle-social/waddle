//! Integrated chat workspace: header + virtualized timeline / thread drawer + composer.

pub mod composer;
pub mod header;
pub mod timeline;

use gpui_kit::{
    div,
    prelude::{ParentElement, Styled},
    App, AppContext, Context, Entity, FocusHandle, InteractiveElement, IntoElement, TestSupportExt,
    Window,
};

use self::composer::ChatComposerView;
use self::header::ChatHeaderView;
use self::timeline::ChatTimelineView;
use crate::core::settings::MessageOrder;
use crate::theme::polar_tokens;
use crate::ui::app::AppModel;

pub struct ChatWorkspaceView {
    app: Entity<AppModel>,
    header: Entity<ChatHeaderView>,
    timeline: Entity<ChatTimelineView>,
    composer: Entity<ChatComposerView>,
}

impl ChatWorkspaceView {
    pub fn new(app: Entity<AppModel>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let header = cx.new(|cx| ChatHeaderView::new(app.clone(), window, cx));
        let timeline = cx.new(|cx| ChatTimelineView::new(app.clone(), window, cx));
        let composer = cx.new(|cx| ChatComposerView::new(app.clone(), window, cx));
        Self {
            app,
            header,
            timeline,
            composer,
        }
    }

    pub fn composer_focus_handle(&self, cx: &App) -> FocusHandle {
        self.composer.read(cx).input_focus_handle(cx)
    }
}

impl gpui_kit::Render for ChatWorkspaceView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tokens = polar_tokens(cx);
        let order = self.app.read(cx).coordinator.settings.message_order;

        let mut root = div()
            .id("chat-workspace")
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .bg(tokens.bg)
            .child(self.header.clone());

        // Chat mode puts composer at the bottom; Social mode puts composer on top.
        match order {
            MessageOrder::Chat => {
                root = root
                    .child(self.timeline.clone())
                    .child(self.composer.clone());
            }
            MessageOrder::Social => {
                root = root
                    .child(self.composer.clone())
                    .child(self.timeline.clone());
            }
        }
        root.test_support()
    }
}
