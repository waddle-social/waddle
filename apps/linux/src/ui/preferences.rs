//! The preferences dialog: appearance, message order, name colors, notifications,
//! accounts and about.
//!
//! What is chosen lives in `crate::settings` (a small file in the config
//! directory); sessions stay in the Secret Service, which the accounts list
//! reads through the same `CredentialStore` the window signs in with.

use adw::prelude::*;
use adw::subclass::prelude::ObjectSubclassIsExt;
use gtk::glib;

use super::accounts::AccountSummary;
use super::WaddleWindow;
use crate::accounts::Status;
use crate::settings::{self, Appearance, MessageOrder, ServersView, Settings};

const APPEARANCES: [(Appearance, &str); 3] = [
    (Appearance::System, "Follow System"),
    (Appearance::Light, "Light"),
    (Appearance::Dark, "Dark"),
];

const ORDERS: [(MessageOrder, &str, &str); 2] = [
    (
        MessageOrder::Chat,
        "Chat",
        "Newest at the bottom, composer at the bottom",
    ),
    (
        MessageOrder::Social,
        "Social",
        "Newest first, composer on top, older messages load below",
    ),
];

const SERVERS_VIEWS: [(ServersView, &str); 2] = [
    (ServersView::Together, "All servers together"),
    (ServersView::Isolated, "One server at a time"),
];

/// Apply the saved appearance to the whole app.
pub fn apply_appearance() {
    let scheme = match settings::get().appearance {
        Appearance::System => adw::ColorScheme::Default,
        Appearance::Light => adw::ColorScheme::ForceLight,
        Appearance::Dark => adw::ColorScheme::ForceDark,
    };
    adw::StyleManager::default().set_color_scheme(scheme);
}

impl WaddleWindow {
    /// Open the preferences dialog over this window.
    pub fn show_preferences(&self) {
        let dialog = adw::PreferencesDialog::new();
        dialog.set_title("Preferences");
        let page = adw::PreferencesPage::new();
        let current = settings::get();

        page.add(&self.appearance_group(&dialog, &current));
        page.add(&self.order_group(&dialog, &current));
        page.add(&self.servers_group(&dialog, &current));
        page.add(&self.names_group(&dialog, &current));
        page.add(&self.notifications_group(&dialog, &current));
        page.add(&self.accounts_group(&dialog));
        page.add(&self.about_group());
        dialog.add(&page);
        dialog.present(Some(self));
    }

    fn appearance_group(
        &self,
        dialog: &adw::PreferencesDialog,
        current: &Settings,
    ) -> adw::PreferencesGroup {
        let group = adw::PreferencesGroup::builder().title("Appearance").build();
        let names: Vec<&str> = APPEARANCES.iter().map(|(_, name)| *name).collect();
        let row = adw::ComboRow::builder()
            .title("Color Scheme")
            .model(&gtk::StringList::new(&names))
            .selected(
                APPEARANCES
                    .iter()
                    .position(|(value, _)| *value == current.appearance)
                    .map_or(0, |at| at as u32),
            )
            .build();
        let dialog = dialog.downgrade();
        row.connect_selected_notify(move |row| {
            let Some((appearance, _)) = APPEARANCES.get(row.selected() as usize) else {
                return;
            };
            save(&dialog, |settings| settings.appearance = *appearance);
            apply_appearance();
        });
        group.add(&row);
        group
    }

    fn order_group(
        &self,
        dialog: &adw::PreferencesDialog,
        current: &Settings,
    ) -> adw::PreferencesGroup {
        let group = adw::PreferencesGroup::builder()
            .title("Message Order")
            .description("How a conversation reads.")
            .build();
        let names: Vec<String> = ORDERS
            .iter()
            .map(|(_, name, hint)| format!("{name}: {hint}"))
            .collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let row = adw::ComboRow::builder()
            .title("Order")
            .model(&gtk::StringList::new(&names))
            .selected(
                ORDERS
                    .iter()
                    .position(|(value, ..)| *value == current.message_order)
                    .map_or(0, |at| at as u32),
            )
            .build();
        let dialog = dialog.downgrade();
        let window = self.downgrade();
        row.connect_selected_notify(move |row| {
            let Some((order, ..)) = ORDERS.get(row.selected() as usize) else {
                return;
            };
            if settings::get().message_order == *order {
                return;
            }
            save(&dialog, |settings| settings.message_order = *order);
            if let Some(window) = window.upgrade() {
                window.apply_message_order();
            }
        });
        group.add(&row);
        group
    }

    fn servers_group(
        &self,
        dialog: &adw::PreferencesDialog,
        current: &Settings,
    ) -> adw::PreferencesGroup {
        let group = adw::PreferencesGroup::builder()
            .title("Navigation")
            .description("How the sidebar lists servers. This applies to this device only.")
            .build();
        let names: Vec<&str> = SERVERS_VIEWS.iter().map(|(_, name)| *name).collect();
        let row = adw::ComboRow::builder()
            .title("Servers")
            .model(&gtk::StringList::new(&names))
            .selected(
                SERVERS_VIEWS
                    .iter()
                    .position(|(value, _)| *value == current.servers_view)
                    .map_or(0, |at| at as u32),
            )
            .build();
        let dialog = dialog.downgrade();
        let window = self.downgrade();
        row.connect_selected_notify(move |row| {
            let Some((view, _)) = SERVERS_VIEWS.get(row.selected() as usize) else {
                return;
            };
            if settings::get().servers_view == *view {
                return;
            }
            save(&dialog, |settings| settings.servers_view = *view);
            if let Some(window) = window.upgrade() {
                window.render_conversations();
            }
        });
        group.add(&row);
        group
    }

    fn names_group(
        &self,
        dialog: &adw::PreferencesDialog,
        current: &Settings,
    ) -> adw::PreferencesGroup {
        let group = adw::PreferencesGroup::builder().title("Names").build();
        let row = adw::SwitchRow::builder()
            .title("Colorize Names")
            .subtitle("Give each person a consistent color (XEP-0392). Off uses the theme color.")
            .active(current.colorize_names)
            .build();
        let dialog = dialog.downgrade();
        let window = self.downgrade();
        row.connect_active_notify(move |row| {
            let on = row.is_active();
            save(&dialog, |settings| settings.colorize_names = on);
            if let Some(window) = window.upgrade() {
                window.rebuild_rows();
            }
        });
        group.add(&row);
        group
    }

    fn notifications_group(
        &self,
        dialog: &adw::PreferencesDialog,
        current: &Settings,
    ) -> adw::PreferencesGroup {
        let group = adw::PreferencesGroup::builder()
            .title("Notifications")
            .description("Sound follows your desktop's notification settings.")
            .build();
        let enabled = adw::SwitchRow::builder()
            .title("Desktop Notifications")
            .subtitle("Announce new messages while you are not reading them")
            .active(current.notifications)
            .build();
        let mentions = adw::SwitchRow::builder()
            .title("Mentions Only in Rooms")
            .subtitle(
                "Direct messages always notify. A mode chosen for a room with the bell \
                 overrides this.",
            )
            .active(current.rooms_mentions_only)
            .sensitive(current.notifications)
            .build();

        let weak = dialog.downgrade();
        let window = self.downgrade();
        let mentions_row = mentions.downgrade();
        enabled.connect_active_notify(move |row| {
            let on = row.is_active();
            save(&weak, |settings| settings.notifications = on);
            if let Some(mentions) = mentions_row.upgrade() {
                mentions.set_sensitive(on);
            }
            if let Some(window) = window.upgrade() {
                window.apply_notification_settings();
            }
        });
        let weak = dialog.downgrade();
        let window = self.downgrade();
        mentions.connect_active_notify(move |row| {
            let only = row.is_active();
            save(&weak, |settings| settings.rooms_mentions_only = only);
            if let Some(window) = window.upgrade() {
                window.apply_notification_settings();
            }
        });
        group.add(&enabled);
        group.add(&mentions);
        group
    }

    fn accounts_group(&self, dialog: &adw::PreferencesDialog) -> adw::PreferencesGroup {
        let group = adw::PreferencesGroup::builder()
            .title("Accounts")
            .description(
                "Every account stays connected while the window is open, up to five. \
                 The first stays connected when the window is closed.",
            )
            .build();
        for summary in self.account_summaries() {
            group.add(&self.account_row(dialog, &summary));
        }
        let add = adw::ActionRow::builder()
            .title("Add Account\u{2026}")
            .activatable(true)
            .build();
        add.add_prefix(&gtk::Image::from_icon_name("list-add-symbolic"));
        let window = self.clone();
        let weak = dialog.downgrade();
        add.connect_activated(move |_| {
            if let Some(dialog) = weak.upgrade() {
                dialog.close();
            }
            window.show_sign_in();
        });
        group.add(&add);
        group
    }

    fn account_row(
        &self,
        dialog: &adw::PreferencesDialog,
        summary: &AccountSummary,
    ) -> adw::ActionRow {
        let row = adw::ActionRow::builder()
            .title(glib::markup_escape_text(&summary.jid))
            .subtitle(glib::markup_escape_text(&format!(
                "{} \u{b7} {}{}",
                summary.server,
                summary.status.label(),
                if summary.selected {
                    " \u{b7} shown"
                } else {
                    ""
                }
            )))
            .build();
        let avatar = adw::Avatar::new(32, Some(&summary.name), true);
        super::avatar::set_name(&avatar, &summary.name);
        row.add_prefix(&avatar);

        // Stay connected while the window is closed.
        let stay = gtk::Switch::builder()
            .active(summary.stays_connected)
            .valign(gtk::Align::Center)
            .tooltip_text("Stay connected while the window is closed")
            .build();
        super::a11y::label(
            &stay,
            &format!("Stay connected while the window is closed: {}", summary.jid),
        );
        let (window, key) = (self.downgrade(), summary.key.clone());
        stay.connect_active_notify(move |switch| {
            if let Some(window) = window.upgrade() {
                window.set_stay_connected(&key, switch.is_active());
            }
        });
        row.add_suffix(&stay);

        if !summary.selected {
            let label = if summary.status == Status::NeedsSignIn {
                "Sign In Again"
            } else {
                "Switch"
            };
            let switch = gtk::Button::builder()
                .label(label)
                .valign(gtk::Align::Center)
                .build();
            let (window, weak, key) = (self.clone(), dialog.downgrade(), summary.key.clone());
            switch.connect_clicked(move |_| {
                if let Some(dialog) = weak.upgrade() {
                    dialog.close();
                }
                window.select_account(&key, None);
            });
            row.add_suffix(&switch);
        }

        let sign_out = gtk::Button::builder()
            .label("Sign Out")
            .valign(gtk::Align::Center)
            .build();
        sign_out.add_css_class("destructive-action");
        let (window, weak, key) = (self.clone(), dialog.downgrade(), summary.key.clone());
        sign_out.connect_clicked(move |_| {
            if let Some(dialog) = weak.upgrade() {
                dialog.close();
            }
            let (window, key) = (window.clone(), key.clone());
            glib::spawn_future_local(async move { window.sign_out_account(&key).await });
        });
        row.add_suffix(&sign_out);
        row
    }

    fn about_group(&self) -> adw::PreferencesGroup {
        let group = adw::PreferencesGroup::builder().title("About").build();
        let imp = self.imp();
        let mut facts = vec![("Version", env!("CARGO_PKG_VERSION").to_string())];
        if let Some(account) = imp.account.borrow().as_ref() {
            facts.push(("Server", account.server.to_string()));
            facts.push(("Signed in as", account.session.jid.to_string()));
            facts.push((
                "Connection",
                if imp.connected.get() {
                    "Connected"
                } else {
                    "Not connected"
                }
                .to_string(),
            ));
        }
        for (title, value) in facts {
            let row = adw::ActionRow::builder()
                .title(title)
                .subtitle(glib::markup_escape_text(&value))
                .subtitle_selectable(true)
                .build();
            group.add(&row);
        }
        let about = adw::ActionRow::builder()
            .title("About Waddle")
            .activatable(true)
            .build();
        about.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
        let window = self.clone();
        about.connect_activated(move |_| {
            let _ = WidgetExt::activate_action(&window, "app.about", None);
        });
        group.add(&about);
        group
    }
}

/// Save a change; the dialog says so when it cannot be kept.
fn save(dialog: &glib::WeakRef<adw::PreferencesDialog>, change: impl FnOnce(&mut Settings)) {
    if let Err(error) = settings::update(change) {
        tracing::warn!(%error, "could not save settings");
        if let Some(dialog) = dialog.upgrade() {
            dialog.add_toast(adw::Toast::new(
                "Could not save this setting; it will not survive a restart.",
            ));
        }
    }
}
