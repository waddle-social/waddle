use adw::prelude::{
    ActionMapExtManual, AdwDialogExt, ApplicationExt, Cast, GtkApplicationExt, GtkWindowExt,
    StaticVariantType,
};
use adw::subclass::prelude::{
    AdwApplicationImpl, ApplicationImpl, ApplicationImplExt, GtkApplicationImpl, ObjectImpl,
    ObjectImplExt, ObjectSubclass, ObjectSubclassExt,
};
use gtk::{gio, glib};

use crate::ui::{read_notification_target, WaddleWindow};

/// Load the Night tokens when `dark`, and nothing when light.
fn load_night(provider: &gtk::CssProvider, dark: bool) {
    provider.load_from_string(if dark {
        include_str!("../data/night.css")
    } else {
        ""
    });
}

mod imp {
    #[cfg_attr(
        not(test),
        expect(
            clippy::wildcard_imports,
            reason = "inline subclass parent imports are an explicit Rust style exception"
        )
    )]
    use super::*;

    #[derive(Default)]
    pub struct WaddleApplication;

    #[glib::object_subclass]
    impl ObjectSubclass for WaddleApplication {
        const NAME: &'static str = "WaddleApplication";
        type Type = super::WaddleApplication;
        type ParentType = adw::Application;
    }

    impl ObjectImpl for WaddleApplication {
        fn constructed(&self) {
            self.parent_constructed();
            self.obj().setup_actions();
        }
    }

    impl ApplicationImpl for WaddleApplication {
        fn startup(&self) {
            self.parent_startup();
            crate::ui::apply_appearance();
            let provider = gtk::CssProvider::new();
            provider.load_from_string(include_str!("../data/style.css"));
            // Night replaces the Daylight tokens while libadwaita is dark.
            // GTK 4.18 has no `prefers-color-scheme` media query, so the
            // sheet is swapped when the style manager changes.
            let night = gtk::CssProvider::new();
            let styles = adw::StyleManager::default();
            load_night(&night, styles.is_dark());
            let night_for_display = night.clone();
            styles.connect_dark_notify(move |styles| load_night(&night, styles.is_dark()));
            if let Some(display) = gtk::gdk::Display::default() {
                gtk::style_context_add_provider_for_display(
                    &display,
                    &provider,
                    gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
                );
                gtk::style_context_add_provider_for_display(
                    &display,
                    &night_for_display,
                    gtk::STYLE_PROVIDER_PRIORITY_APPLICATION + 1,
                );
                // Icons the user's icon theme lacks fall back to the copies
                // under data/icons: found through the source tree when run from a
                // checkout (`cargo run`, debug or release), and installed into
                // hicolor in the Flatpak, where this path does not exist.
                let icons = gtk::IconTheme::for_display(&display);
                let dev_icons = concat!(env!("CARGO_MANIFEST_DIR"), "/data/icons");
                if std::path::Path::new(dev_icons).is_dir() {
                    icons.add_search_path(dev_icons);
                }
            }
        }

        fn activate(&self) {
            self.obj().window().present();
        }
    }

    impl GtkApplicationImpl for WaddleApplication {}
    impl AdwApplicationImpl for WaddleApplication {}
}

glib::wrapper! {
    pub struct WaddleApplication(ObjectSubclass<imp::WaddleApplication>)
        @extends gio::Application, gtk::Application, adw::Application,
        @implements gio::ActionGroup, gio::ActionMap;
}

impl WaddleApplication {
    pub fn new() -> Self {
        glib::Object::builder()
            .property("application-id", crate::APP_ID)
            .property("flags", gio::ApplicationFlags::default())
            .build()
    }

    fn setup_actions(&self) {
        let about = gio::ActionEntry::builder("about")
            .activate(|app: &Self, _, _| app.show_about())
            .build();
        let quit = gio::ActionEntry::builder("quit")
            .activate(|app: &Self, _, _| app.quit())
            .build();
        // A notification's actions carry (account key, conversation key), so
        // each acts on the account that received the message, whichever
        // account is showing.
        let target_type = <(String, String)>::static_variant_type();
        // A notification's default action: show that conversation.
        let open = gio::ActionEntry::builder("open-conversation")
            .parameter_type(Some(&target_type))
            .activate(|app: &Self, _, target| {
                let Some((account, key)) = target.and_then(read_notification_target) else {
                    return;
                };
                app.window().open_account_conversation(&account, &key);
            })
            .build();
        let reply = gio::ActionEntry::builder("reply-conversation")
            .parameter_type(Some(&target_type))
            .activate(|app: &Self, _, target| {
                if let Some((account, key)) = target.and_then(read_notification_target) {
                    app.window().reply_in_conversation(&account, &key);
                }
            })
            .build();
        let mark_read = gio::ActionEntry::builder("mark-conversation-read")
            .parameter_type(Some(&target_type))
            .activate(|app: &Self, _, target| {
                if let Some((account, key)) = target.and_then(read_notification_target) {
                    app.window().mark_conversation_read(&account, &key);
                }
            })
            .build();
        // A ringing call's notification: answer, decline, or just look.
        let answer = gio::ActionEntry::builder("answer-call")
            .parameter_type(Some(glib::VariantTy::STRING))
            .activate(|app: &Self, _, target| {
                if let Some(sid) = target.and_then(|target| target.get::<String>()) {
                    app.window().answer_call(&sid);
                }
            })
            .build();
        let decline = gio::ActionEntry::builder("decline-call")
            .parameter_type(Some(glib::VariantTy::STRING))
            .activate(|app: &Self, _, target| {
                if let Some(sid) = target.and_then(|target| target.get::<String>()) {
                    app.window().decline_call(&sid);
                }
            })
            .build();
        let show_call = gio::ActionEntry::builder("show-call")
            .activate(|app: &Self, _, _| app.window().show_call())
            .build();
        let preferences = gio::ActionEntry::builder("preferences")
            .activate(|app: &Self, _, _| {
                let window = app.window();
                window.present();
                window.show_preferences();
            })
            .build();
        self.add_action_entries([
            about,
            quit,
            open,
            reply,
            mark_read,
            preferences,
            answer,
            decline,
            show_call,
        ]);
        // One table feeds these and the Keyboard Shortcuts window.
        for (action, accel) in crate::shortcuts::bindings() {
            self.set_accels_for_action(action, &[accel]);
        }
    }

    /// The one window, made on first use. It hides on close, so it
    /// outlives being closed.
    fn window(&self) -> WaddleWindow {
        self.windows()
            .into_iter()
            .find_map(|window| window.downcast::<WaddleWindow>().ok())
            .unwrap_or_else(|| WaddleWindow::new(self))
    }

    fn show_about(&self) {
        let about = adw::AboutDialog::builder()
            .application_name("Waddle")
            .application_icon(crate::APP_ID)
            .developer_name("Waddle Contributors")
            .version(env!("CARGO_PKG_VERSION"))
            .website("https://waddle.social")
            .issue_url("https://github.com/waddle-social/waddle/issues")
            .license_type(gtk::License::Agpl30)
            .build();
        about.present(self.active_window().as_ref());
    }
}

impl Default for WaddleApplication {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    #[test]
    #[ignore = "requires a GTK display; run with xvfb-run and --ignored --test-threads=1"]
    fn the_style_sheet_parses_without_errors_in_both_schemes() {
        adw::init().expect("GTK display");
        let sheet = [
            include_str!("../data/style.css"),
            include_str!("../data/night.css"),
        ]
        .concat();
        let sheet = sheet.as_str();
        for scheme in [adw::ColorScheme::ForceLight, adw::ColorScheme::ForceDark] {
            adw::StyleManager::default().set_color_scheme(scheme);
            let errors = Rc::new(RefCell::new(Vec::new()));
            let provider = gtk::CssProvider::new();
            let sink = errors.clone();
            provider.connect_parsing_error(move |_, section, error| {
                sink.borrow_mut().push(format!("{section}: {error}"));
            });
            provider.load_from_string(sheet);
            assert!(errors.borrow().is_empty(), "{:?}", errors.borrow());
        }
    }
}
