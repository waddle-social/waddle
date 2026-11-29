//! The window's side of staying connected: the timers that drive each
//! account's reconnect controller, the offline banner, and the focus and
//! network triggers.
//!
//! Every account has its own controller (`AccountRuntime::controller`), so one
//! that is offline retries on its own schedule and never holds another back.
//! The banner shows the selected account's.
//!
//! `LinkState` is also where the delivery, typing and read-marker state of
//! the window lives (`delivery.rs`, `typing.rs` and `read_markers.rs` in
//! this directory); it is one field of the window so those features do not
//! each grow it.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::time::Duration;

use adw::prelude::*;
use adw::subclass::prelude::ObjectSubclassIsExt;
use gtk::{gio, glib};

use super::accounts::AccountRuntime;
use super::WaddleWindow;
use crate::delivery::Outbox;
use crate::read_sync::ReadMarks;
use crate::reconnect::Action;
use crate::typing;
use std::rc::Rc;

#[derive(Default)]
pub struct LinkState {
    pub banner: RefCell<Option<adw::Banner>>,
    /// Unsent messages of the selected account (see `delivery.rs`).
    pub outbox: RefCell<Outbox>,
    pub flushing: Cell<bool>,
    /// Origin ids of messages the user discarded; their rows stay in the
    /// timeline (rows are addressed by position) but are not shown.
    pub discarded: RefCell<HashSet<String>>,
    /// Origin ids the server refused outright.
    pub rejected: RefCell<HashSet<String>>,
    pub typing_sender: RefCell<typing::Sender>,
    pub typing_book: RefCell<typing::Book>,
    pub typing_label: RefCell<Option<gtk::Label>>,
    pub typing_ticking: Cell<bool>,
    pub marks: RefCell<ReadMarks>,
}

impl WaddleWindow {
    /// Once per window: the banner above the content, and the focus and
    /// network triggers.
    pub(super) fn setup_link(&self) {
        let imp = self.imp();
        let banner = adw::Banner::builder()
            .button_label("Reconnect Now")
            .revealed(false)
            .build();
        let window = self.downgrade();
        banner.connect_button_clicked(move |_| {
            if let Some(window) = window.upgrade() {
                window.link_resume_all();
            }
        });
        // The banner sits above everything the toast overlay holds.
        if let Some(content) = imp.toast_overlay.child() {
            imp.toast_overlay.set_child(None::<&gtk::Widget>);
            let column = gtk::Box::new(gtk::Orientation::Vertical, 0);
            column.append(&banner);
            content.set_vexpand(true);
            column.append(&content);
            imp.toast_overlay.set_child(Some(&column));
        }
        imp.link.banner.replace(Some(banner));

        // Back in front of the user: do not leave them waiting out a backoff.
        self.connect_is_active_notify(|window| {
            if window.is_active() {
                window.link_resume_all();
            }
        });
        let monitor = gio::NetworkMonitor::default();
        let window = self.downgrade();
        monitor.connect_network_available_notify(move |monitor| {
            if let Some(window) = window.upgrade() {
                window.link_network_all(monitor.is_network_available());
            }
        });
        self.setup_typing();
    }

    /// The selected account's view starts over (switching away, signing
    /// out): what the window held for it goes, the account's controller
    /// is not touched.
    pub(super) fn link_reset_view(&self) {
        let imp = self.imp();
        imp.link.typing_sender.borrow_mut().reset();
        imp.link.typing_book.borrow_mut().clear();
        imp.link.marks.borrow_mut().clear();
        imp.link.discarded.borrow_mut().clear();
        imp.link.rejected.borrow_mut().clear();
        imp.link.outbox.replace(Default::default());
        imp.link.flushing.set(false);
        self.refresh_typing_line();
        self.refresh_banner();
    }

    /// The selected account's connection was lost: its view waits.
    pub(super) fn link_view_disconnected(&self) {
        let imp = self.imp();
        imp.link.outbox.borrow_mut().connection_lost();
        imp.link.typing_sender.borrow_mut().reset();
        imp.account_status.set_title("Reconnecting…");
        imp.composer.set_sensitive(false);
        self.refresh_banner();
        self.refresh_delivery_rows();
    }

    /// Carry out what an account's controller asked for.
    pub(super) fn link_perform(&self, rt: &Rc<AccountRuntime>, run: u64, actions: Vec<Action>) {
        for action in actions {
            match action {
                Action::Connect => {
                    if let Some(session) = rt.session.borrow().as_ref() {
                        session.connect();
                    }
                }
                Action::Arm { token, after } => {
                    let window = self.clone();
                    let rt = rt.clone();
                    glib::timeout_add_local_once(after.max(Duration::from_millis(1)), move || {
                        window.link_timer(&rt, run, token);
                    });
                }
            }
        }
    }

    /// A timer an account's controller armed fired. One from an earlier run
    /// of the session (it was stopped or restarted since) is ignored.
    fn link_timer(&self, rt: &Rc<AccountRuntime>, run: u64, token: u64) {
        if rt.run.get() != run {
            return;
        }
        let actions = rt
            .controller
            .borrow_mut()
            .timer(token, glib::random_double());
        if !actions.is_empty() && self.shows(rt) {
            let imp = self.imp();
            imp.account_status.set_title("Reconnecting…");
            imp.composer.set_sensitive(false);
        }
        self.link_perform(rt, run, actions);
        self.refresh_banner();
        self.refresh_rail();
    }

    /// The window is in front again: no account waits out its backoff.
    pub(super) fn link_resume_all(&self) {
        for rt in self.all_runtimes() {
            let actions = rt.controller.borrow_mut().resume();
            self.link_perform(&rt, rt.run.get(), actions);
        }
        self.refresh_banner();
        self.refresh_rail();
    }

    fn link_network_all(&self, available: bool) {
        for rt in self.all_runtimes() {
            let actions = rt.controller.borrow_mut().network_changed(available);
            self.link_perform(&rt, rt.run.get(), actions);
        }
        self.refresh_banner();
        self.refresh_rail();
    }

    pub(super) fn refresh_banner(&self) {
        let imp = self.imp();
        let text = self
            .active_runtime()
            .and_then(|rt| rt.controller.borrow().banner());
        if let Some(banner) = imp.link.banner.borrow().as_ref() {
            if let Some(text) = text {
                banner.set_title(text);
            }
            banner.set_revealed(text.is_some());
        }
    }
}
