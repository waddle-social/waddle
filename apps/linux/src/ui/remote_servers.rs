//! Other servers: browse one and add its channels, Spaces or everything,
//! remove what was added, and keep the sidebar grouped by server and Space.
//!
//! What may be offered and how it reads is in `remote_servers.rs`; the
//! protocol calls are the shared core's, through `session_remote.rs`. This
//! module is the two dialogs (Browse a Server, Manage Servers), the sidebar
//! headers, and the bookkeeping that applies a followed Space's live room
//! changes.

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

use adw::prelude::*;
use adw::subclass::prelude::ObjectSubclassIsExt;
use gtk::{gio, glib};

use super::rooms::{boxed_list, confirm, form_box, note, scrolled, Shell};
use super::WaddleWindow;
use crate::remote_servers::{
    self as remote, AddReport, Failure, Followed, Header, Known, Listing, ListingView, ManagedRoom,
    ManagedServer, ManagedSpace, RoomChange, RoomState, RoomView, Section, SpaceEvent, SpaceKey,
    SpaceView, Tier,
};
use crate::session::{Conversation, Flavor, Kind, Session};

/// The window's view of other servers: the Spaces the account follows.
#[derive(Default)]
pub struct RemoteState {
    followed: Vec<Followed>,
    /// The account's own server's Spaces, with their rooms.
    home_spaces: Vec<Followed>,
    /// What each server calls itself, by domain, once asked.
    server_names: std::collections::HashMap<String, String>,
    /// The avatar each of the account's own Spaces published, by name.
    space_avatars: std::collections::HashMap<String, String>,
    /// The banner each of them published, by name.
    space_banners: std::collections::HashMap<String, String>,
    /// The Spaces each other server lists its rooms under, by domain: read
    /// once per session so rooms joined on their own sit under their real
    /// Space. Display only; none is followed.
    listed_spaces: std::collections::HashMap<String, Vec<Followed>>,
    /// Servers whose listing was asked for this session.
    listing_asked: std::collections::HashSet<String>,
    /// The avatar and banner each followed Space published, by key.
    remote_avatars: std::collections::HashMap<SpaceKey, String>,
    remote_banners: std::collections::HashMap<SpaceKey, String>,
    /// Followed Spaces whose images were asked for this session.
    remote_images_asked: std::collections::HashSet<SpaceKey>,
    /// Avatars fetched so far, by URL.
    avatar_textures: std::collections::HashMap<String, gtk::gdk::Texture>,
    /// Avatar URLs already asked for, so a redraw does not ask again.
    avatar_requests: std::collections::HashSet<String>,
}

fn failure_message(failure: &Failure, subject: &str) -> String {
    let (title, detail) = remote::failure_text(failure, subject);
    format!("{title}. {detail}")
}

impl WaddleWindow {
    pub(super) fn setup_remote_tools(&self) {
        let browse = gio::ActionEntry::builder("browse-server")
            .activate(|window: &WaddleWindow, _, _| window.show_browse_server())
            .build();
        let manage = gio::ActionEntry::builder("manage-servers")
            .activate(|window: &WaddleWindow, _, _| window.show_manage_servers())
            .build();
        self.add_action_entries([browse, manage]);
    }

    pub(super) fn reset_remote(&self) {
        self.imp().remote.replace(RemoteState::default());
    }

    /// The account's own domain, which decides what is "another server".
    fn home_domain(&self) -> String {
        self.imp()
            .session
            .borrow()
            .as_ref()
            .map(|session| session.me.bare.domain().to_string())
            .unwrap_or_default()
    }

    pub(super) fn set_followed(&self, followed: Vec<Followed>) {
        self.imp().remote.borrow_mut().followed = followed;
    }

    pub(super) fn set_space_images(&self, images: crate::session::SpaceImages) {
        {
            let mut remote = self.imp().remote.borrow_mut();
            remote.space_avatars = images.avatars;
            remote.space_banners = images.banners;
        }
        self.imp().room_list.invalidate_headers();
    }

    /// The texture of an own-server Space avatar, asking for it the first
    /// time and redrawing the headers when it arrives.
    fn space_avatar(&self, url: &str) -> Option<gtk::gdk::Texture> {
        let imp = self.imp();
        {
            let mut remote = imp.remote.borrow_mut();
            if let Some(texture) = remote.avatar_textures.get(url) {
                return Some(texture.clone());
            }
            if !remote.avatar_requests.insert(url.to_string()) {
                return None;
            }
        }
        let session = imp.session.borrow().clone()?;
        let (window, url) = (self.clone(), url.to_string());
        let generation = imp.generation.get();
        glib::spawn_future_local(async move {
            let Ok(bytes) = session.fetch_public(url.clone()).await else {
                return;
            };
            let Ok(decoded) = super::images::decode_off_main(bytes).await else {
                return;
            };
            if window.imp().generation.get() != generation {
                return;
            }
            window
                .imp()
                .remote
                .borrow_mut()
                .avatar_textures
                .insert(url, decoded.texture());
            window.imp().room_list.invalidate_headers();
        });
        None
    }

    pub(super) fn set_home_spaces(&self, spaces: Vec<Followed>) {
        self.imp().remote.borrow_mut().home_spaces = spaces;
    }

    fn server_name(&self, domain: &str) -> Option<String> {
        self.imp().remote.borrow().server_names.get(domain).cloned()
    }

    /// Ask each listed server (the own one and those followed) for the name
    /// it gives itself, once, and redraw the headings when one answers.
    pub(super) fn load_server_names(&self, session: Session, generation: u64) {
        let window = self.clone();
        glib::spawn_future_local(async move {
            let mut domains = vec![session.me.bare.domain().to_string()];
            domains.extend(
                window
                    .followed()
                    .iter()
                    .map(|space| remote::server_domain_for_host(&space.key.service)),
            );
            domains.sort();
            domains.dedup();
            for domain in domains {
                if window.server_name(&domain).is_some() {
                    continue;
                }
                let name = session.server_name(&domain).await;
                if window.imp().generation.get() != generation {
                    return;
                }
                if let Some(name) = name {
                    window
                        .imp()
                        .remote
                        .borrow_mut()
                        .server_names
                        .insert(domain, name);
                    window.render_conversations();
                }
            }
        });
    }

    fn home_spaces(&self) -> Vec<Followed> {
        self.imp().remote.borrow().home_spaces.clone()
    }

    fn followed(&self) -> Vec<Followed> {
        self.imp().remote.borrow().followed.clone()
    }

    /// What groups the sidebar's rooms: the followed Spaces, then the listed
    /// ones no followed Space duplicates.
    fn grouping(&self) -> Vec<Followed> {
        let remote = self.imp().remote.borrow();
        let mut spaces = remote.followed.clone();
        for listed in remote.listed_spaces.values().flatten() {
            if !spaces.iter().any(|space| space.key == listed.key) {
                spaces.push(listed.clone());
            }
        }
        spaces
    }

    /// Ask each other server once which Spaces it lists its rooms under,
    /// then regroup. A server that cannot be read leaves its rooms ungrouped.
    pub(super) fn load_listed_spaces(&self, session: Session, generation: u64) {
        let window = self.clone();
        glib::spawn_future_local(async move {
            let domains: Vec<String> = window.listed_servers().into_iter().skip(1).collect();
            for domain in domains {
                let fresh = window
                    .imp()
                    .remote
                    .borrow_mut()
                    .listing_asked
                    .insert(domain.clone());
                if !fresh {
                    continue;
                }
                let listing = session.browse_server(&domain).await;
                if window.imp().generation.get() != generation {
                    return;
                }
                let Ok(listing) = listing else { continue };
                // Only rooms the browsed server hosts: a Space listing a room on
                // another server is the publisher's claim, not placement.
                let mut hosted = listing.clone();
                for space in &mut hosted.spaces {
                    if let Some(rooms) = space.rooms.as_mut() {
                        rooms.retain(|room| room.joinable);
                    }
                }
                let spaces: Vec<Followed> = remote::spaces_of_listing(&hosted)
                    .into_iter()
                    .filter(|space| !space.rooms.is_empty())
                    .collect();
                window
                    .imp()
                    .remote
                    .borrow_mut()
                    .listed_spaces
                    .insert(domain, spaces);
                window.render_conversations();
            }
        });
    }

    /// Read the followed Spaces again and regroup the sidebar.
    async fn load_followed(&self, session: Session, generation: u64) {
        let home = session.me.bare.domain().to_string();
        let (followed, home_listing) =
            tokio::join!(session.followed_spaces(), session.browse_server(&home));
        if self.imp().generation.get() != generation {
            return;
        }
        if let Ok(listing) = home_listing {
            self.set_home_spaces(remote::spaces_of_listing(&listing));
        }
        if let Ok(followed) = followed {
            self.set_followed(followed);
        }
        self.render_conversations();
        self.load_server_names(session.clone(), generation);
        self.load_followed_images(session, generation);
    }

    /// Ask each followed Space for its avatar and banner, once per session,
    /// and redraw the headers as they arrive. A Space that does not answer
    /// keeps its generated tile.
    fn load_followed_images(&self, session: Session, generation: u64) {
        let window = self.clone();
        glib::spawn_future_local(async move {
            for space in window.followed() {
                let fresh = window
                    .imp()
                    .remote
                    .borrow_mut()
                    .remote_images_asked
                    .insert(space.key.clone());
                if !fresh {
                    continue;
                }
                let images = session.space_images(&space.key).await;
                if window.imp().generation.get() != generation {
                    return;
                }
                let Some((avatar, banner)) = images else {
                    window
                        .imp()
                        .remote
                        .borrow_mut()
                        .remote_images_asked
                        .remove(&space.key);
                    continue;
                };
                {
                    let mut remote = window.imp().remote.borrow_mut();
                    if let Some(url) = avatar {
                        remote.remote_avatars.insert(space.key.clone(), url);
                    }
                    if let Some(url) = banner {
                        remote.remote_banners.insert(space.key.clone(), url);
                    }
                }
                window.imp().room_list.invalidate_headers();
            }
        });
    }

    fn reload_followed(&self, session: Session, generation: u64) {
        let window = self.clone();
        glib::spawn_future_local(async move { window.load_followed(session, generation).await });
    }

    // ── Sidebar ─────────────────────────────────────────────────────────

    fn section_of(
        &self,
        conversation: &Conversation,
        home: &str,
        home_spaces: &[Followed],
        followed: &[Followed],
    ) -> Section {
        let tier = match (conversation.kind, conversation.flavor) {
            (Kind::Direct, _) => Tier::Direct,
            (Kind::Room, Flavor::Group) => Tier::GroupChat,
            (Kind::Room, _) => Tier::Room,
        };
        remote::section_of(tier, &conversation.jid, home, home_spaces, followed)
    }

    /// Put the sidebar's rooms under their server and Space.
    pub(super) fn sort_conversations(&self) {
        let (home, home_spaces, followed) =
            (self.home_domain(), self.home_spaces(), self.grouping());
        let mut all = self.imp().conversations.borrow_mut();
        remote::sort_by_section(&mut all, |conversation| {
            self.section_of(conversation, &home, &home_spaces, &followed)
        });
    }

    /// The servers a one-at-a-time sidebar offers.
    fn listed_servers(&self) -> Vec<String> {
        let rooms: Vec<String> = self
            .imp()
            .conversations
            .borrow()
            .iter()
            .filter(|conversation| conversation.kind == Kind::Room)
            .map(|conversation| conversation.jid.clone())
            .collect();
        remote::listed_servers(&self.home_domain(), &self.followed(), rooms)
    }

    /// The server the sidebar is limited to; `None` lists them together.
    pub(super) fn shown_server(&self) -> Option<String> {
        let current = crate::settings::get();
        if current.servers_view != crate::settings::ServersView::Isolated {
            return None;
        }
        let domains = self.listed_servers();
        if domains.len() < 2 {
            return None;
        }
        Some(remote::shown_server(
            current.active_server.as_deref(),
            &domains,
            &self.home_domain(),
        ))
    }

    /// Whether `conversation` is listed when only `shown` is.
    pub(super) fn listed_on(&self, conversation: &Conversation, shown: Option<&str>) -> bool {
        let Some(shown) = shown else {
            return true;
        };
        let (home, home_spaces, followed) =
            (self.home_domain(), self.home_spaces(), self.grouping());
        remote::visible_on(
            &self.section_of(conversation, &home, &home_spaces, &followed),
            shown,
            &home,
        )
    }

    /// The menu over the list that picks the server in the one-at-a-time
    /// view; hidden when the list is together or only one server is listed.
    pub(super) fn refresh_server_switcher(&self) {
        let switcher = &self.imp().server_switcher;
        while let Some(child) = switcher.first_child() {
            switcher.remove(&child);
        }
        let Some(shown) = self.shown_server() else {
            switcher.set_visible(false);
            return;
        };
        let domains = self.listed_servers();
        let names: Vec<String> = domains
            .iter()
            .map(|domain| self.server_name(domain).unwrap_or_else(|| domain.clone()))
            .collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let menu = gtk::DropDown::builder()
            .model(&gtk::StringList::new(&names))
            .selected(
                domains
                    .iter()
                    .position(|domain| *domain == shown)
                    .map_or(0, |at| at as u32),
            )
            .hexpand(true)
            .build();
        let window = self.downgrade();
        menu.connect_selected_notify(move |menu| {
            let (Some(window), Some(domain)) =
                (window.upgrade(), domains.get(menu.selected() as usize))
            else {
                return;
            };
            if window.shown_server().as_deref() == Some(domain.as_str()) {
                return;
            }
            let domain = domain.clone();
            if let Err(error) =
                crate::settings::update(|settings| settings.active_server = Some(domain))
            {
                tracing::warn!(%error, "could not save the chosen server");
            }
            // Redraw once the menu has closed: this rebuilds the menu itself.
            glib::idle_add_local_once(move || window.render_conversations());
        });
        switcher.append(&menu);
        switcher.set_visible(true);
    }

    /// The header above the sidebar row at `index`, if one starts there.
    pub(super) fn sidebar_header(&self, index: i32, previous: Option<i32>) -> Option<Header> {
        let (home, home_spaces, followed) =
            (self.home_domain(), self.home_spaces(), self.grouping());
        let section = |index: i32| {
            self.conversation_at(index)
                .map(|conversation| self.section_of(&conversation, &home, &home_spaces, &followed))
        };
        let section_here = section(index)?;
        remote::header_for(&section_here, previous.and_then(section).as_ref()).map(|header| {
            let remote_state = self.imp().remote.borrow();
            let avatar = remote::image_for(
                &section_here,
                &remote_state.space_avatars,
                &remote_state.remote_avatars,
            );
            let banner = remote::image_for(
                &section_here,
                &remote_state.space_banners,
                &remote_state.remote_banners,
            );
            drop(remote_state);
            Header {
                avatar,
                banner,
                ..header
            }
            .named(|domain| self.server_name(domain))
        })
    }

    /// Show the rooms the account joined that the sidebar does not have.
    pub(super) fn add_remote_rooms(&self, rooms: &[(String, String)]) {
        let imp = self.imp();
        for (jid, name) in rooms {
            let conversation = Conversation {
                jid: jid.clone(),
                name: name.clone(),
                kind: Kind::Room,
                autojoin: true,
                flavor: Flavor::Plain,
                thread: None,
            };
            let mut all = imp.conversations.borrow_mut();
            if all
                .iter()
                .all(|known| !known.jid.eq_ignore_ascii_case(jid) || known.thread.is_some())
                && all.iter().all(|known| known.key() != conversation.key())
            {
                let at = crate::rooms::placement(&all, conversation.flavor);
                all.insert(at, conversation);
            }
        }
        self.render_conversations();
    }

    fn in_sidebar(&self, jid: &str) -> bool {
        self.imp()
            .conversations
            .borrow()
            .iter()
            .any(|conversation| {
                conversation.kind == Kind::Room
                    && conversation.thread.is_none()
                    && conversation.jid.eq_ignore_ascii_case(jid)
            })
    }

    /// A followed Space added, removed or renamed a room while connected.
    pub(super) fn on_space_event(&self, event: SpaceEvent, generation: u64) {
        if let Some(change) = remote::room_change(&event, |jid| self.in_sidebar(jid)) {
            match change {
                RoomChange::Add { room, name } => {
                    self.add_remote_rooms(&[(room, name.clone())]);
                    self.toast(&format!("{name} was added to a Space you follow."));
                }
                RoomChange::Remove { room } => {
                    let name = self
                        .imp()
                        .conversations
                        .borrow()
                        .iter()
                        .find(|c| c.jid.eq_ignore_ascii_case(&room) && c.thread.is_none())
                        .map(|c| c.name.clone());
                    self.forget_conversation(&room);
                    if let Some(name) = name {
                        self.toast(&format!("{name} was removed from a Space you follow."));
                    }
                }
                RoomChange::Rename { room, name } => {
                    self.rename_conversation(&room, &name, None);
                }
            }
        }
        // The record changed with the event; group by what it says now.
        if let Some(session) = self.imp().session.borrow().clone() {
            self.reload_followed(session, generation);
        }
    }

    fn known(&self) -> Known {
        let followed = self.followed();
        let conversations = self.imp().conversations.borrow();
        Known::new(
            conversations
                .iter()
                .filter(|c| c.kind == Kind::Room && c.thread.is_none())
                .map(|c| c.jid.as_str()),
            &followed,
        )
    }

    fn remote_rooms(&self) -> Vec<(String, String)> {
        self.imp()
            .conversations
            .borrow()
            .iter()
            .filter(|c| c.kind == Kind::Room && c.flavor != Flavor::Group && c.thread.is_none())
            .map(|c| (c.jid.clone(), c.name.clone()))
            .collect()
    }

    // ── Browse a server ─────────────────────────────────────────────────

    fn show_browse_server(&self) {
        let Some(session) = self.ready_session() else {
            return;
        };
        let entry = adw::EntryRow::builder()
            .title("Server address")
            .show_apply_button(true)
            .build();
        let address = boxed_list();
        address.append(&entry);

        let hint = note(
            "Type a server's address, such as waddle.social, to see its Spaces and rooms. \
             You can add one channel, one Space, or everything.",
        );
        let status = adw::StatusPage::builder().vexpand(true).build();
        status.add_css_class("compact");
        let spinner = gtk::Spinner::builder()
            .spinning(true)
            .halign(gtk::Align::Center)
            .valign(gtk::Align::Center)
            .vexpand(true)
            .width_request(32)
            .height_request(32)
            .build();
        let listing_box = form_box();
        listing_box.set_margin_start(0);
        listing_box.set_margin_end(0);
        let stack = gtk::Stack::new();
        stack.add_named(&hint, Some("hint"));
        stack.add_named(&spinner, Some("loading"));
        stack.add_named(&status, Some("status"));
        stack.add_named(&listing_box, Some("listing"));
        stack.set_vexpand(true);

        let body = form_box();
        body.append(&address);
        body.append(&stack);
        let shell = Rc::new(Shell::new("Browse a Server", 480, &scrolled(&body), &[]));
        let view = Rc::new(Browse {
            window: self.downgrade(),
            session,
            generation: self.imp().generation.get(),
            shell: Rc::clone(&shell),
            entry: entry.clone(),
            stack,
            status,
            listing_box,
            listing: RefCell::new(None),
            request: Cell::new(0),
            busy: Cell::new(false),
        });
        let weak = Rc::downgrade(&view);
        entry.connect_apply(move |_| {
            if let Some(view) = weak.upgrade() {
                view.start();
            }
        });
        let weak = Rc::downgrade(&view);
        entry.connect_entry_activated(move |_| {
            if let Some(view) = weak.upgrade() {
                view.start();
            }
        });
        // The dialog owns the view until it closes.
        let keep = RefCell::new(Some(Rc::clone(&view)));
        shell.dialog.connect_closed(move |_| {
            keep.borrow_mut().take();
        });
        view.stack.set_visible_child_name("hint");
        Shell::present(&shell, self);
        entry.grab_focus();
    }

    // ── Manage servers ──────────────────────────────────────────────────

    fn show_manage_servers(&self) {
        let Some(session) = self.ready_session() else {
            return;
        };
        let body = form_box();
        let shell = Rc::new(Shell::new("Manage Servers", 480, &scrolled(&body), &[]));
        let view = Rc::new(Manage {
            window: self.downgrade(),
            session,
            generation: self.imp().generation.get(),
            shell: Rc::clone(&shell),
            body,
            busy: Cell::new(false),
        });
        view.render();
        let keep = RefCell::new(Some(Rc::clone(&view)));
        shell.dialog.connect_closed(move |_| {
            keep.borrow_mut().take();
        });
        Shell::present(&shell, self);
    }
}

/// The header widget above a sidebar row.
pub(super) fn header_widget(window: &WaddleWindow, header: &Header) -> gtk::Widget {
    let column = gtk::Box::new(gtk::Orientation::Vertical, 0);
    if let Some(heading) = &header.heading {
        let label = gtk::Label::builder()
            .label(heading)
            .xalign(0.0)
            .margin_start(16)
            .margin_top(12)
            .margin_bottom(if header.subheading.is_some() { 2 } else { 6 })
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .build();
        label.add_css_class("section-heading");
        label.add_css_class("heading");
        if !header.server {
            label.add_css_class("dim-label");
        }
        column.append(&label);
    }
    if let Some(detail) = &header.detail {
        let label = gtk::Label::builder()
            .label(detail)
            .xalign(0.0)
            .margin_start(16)
            .margin_bottom(if header.subheading.is_some() { 2 } else { 6 })
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .build();
        label.add_css_class("monospace");
        label.add_css_class("caption");
        label.add_css_class("dim-label");
        column.append(&label);
    }
    if let Some(sub) = &header.subheading {
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        row.set_margin_start(16);
        row.set_margin_top(if header.heading.is_some() { 0 } else { 8 });
        row.set_margin_bottom(4);
        let (initial, tint) = remote::generated_tile(sub);
        let tile = gtk::Label::new(Some(&initial));
        tile.add_css_class("name-tile");
        tile.add_css_class(&format!("name-tile-{tint}"));
        match header
            .avatar
            .as_deref()
            .and_then(|url| window.space_avatar(url))
        {
            Some(texture) => {
                let picture = gtk::Picture::for_paintable(&texture);
                picture.set_content_fit(gtk::ContentFit::Cover);
                picture.set_size_request(18, 18);
                picture.set_can_shrink(true);
                picture.add_css_class("name-tile");
                row.append(&picture);
            }
            None => row.append(&tile),
        }
        let label = gtk::Label::builder()
            .label(sub)
            .xalign(0.0)
            .hexpand(true)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .build();
        label.add_css_class("space-heading");
        row.append(&label);
        column.append(&row);
        // The Space's banner, a wide strip under its title.
        if let Some(texture) = header
            .banner
            .as_deref()
            .and_then(|url| window.space_avatar(url))
        {
            let picture = gtk::Picture::for_paintable(&texture);
            picture.set_content_fit(gtk::ContentFit::Cover);
            picture.set_can_shrink(true);
            picture.set_size_request(-1, 56);
            picture.set_margin_start(16);
            picture.set_margin_end(8);
            picture.set_margin_bottom(6);
            picture.add_css_class("space-banner");
            column.append(&picture);
        }
    }
    column.upcast()
}

// ── Browse view ─────────────────────────────────────────────────────────

struct Browse {
    window: glib::WeakRef<WaddleWindow>,
    session: Session,
    generation: u64,
    shell: Rc<Shell>,
    entry: adw::EntryRow,
    stack: gtk::Stack,
    status: adw::StatusPage,
    listing_box: gtk::Box,
    listing: RefCell<Option<Listing>>,
    /// Bumped on each lookup so a slow answer to an earlier one is ignored.
    request: Cell<u64>,
    busy: Cell<bool>,
}

fn space_button(label: &str, suggested: bool) -> gtk::Button {
    let button = gtk::Button::with_label(label);
    button.set_valign(gtk::Align::Center);
    if suggested {
        button.add_css_class("suggested-action");
    }
    button
}

impl Browse {
    /// The window, when it still shows the account this dialog was opened
    /// for.
    fn window(&self) -> Option<WaddleWindow> {
        self.window
            .upgrade()
            .filter(|window| window.imp().generation.get() == self.generation)
    }

    fn start(self: &Rc<Self>) {
        let domain = match remote::parse_domain(&self.entry.text()) {
            Ok(domain) => domain,
            Err(why) => {
                self.show_status(
                    "dialog-warning-symbolic",
                    "Check the address",
                    why.message(),
                );
                return;
            }
        };
        self.request.set(self.request.get() + 1);
        let request = self.request.get();
        self.listing.replace(None);
        self.stack.set_visible_child_name("loading");
        let view = Rc::clone(self);
        glib::spawn_future_local(async move {
            let listing = view.session.browse_server(&domain).await;
            if view.request.get() != request {
                return;
            }
            match listing {
                Ok(listing) => {
                    view.listing.replace(Some(listing));
                    view.show();
                }
                Err(failure) => {
                    let (title, detail) = remote::failure_text(&failure, "server");
                    view.show_status("network-error-symbolic", &title, &detail);
                }
            }
        });
    }

    fn show_status(&self, icon: &str, title: &str, detail: &str) {
        self.status.set_icon_name(Some(icon));
        self.status.set_title(title);
        self.status.set_description(Some(detail));
        self.stack.set_visible_child_name("status");
    }

    /// Draw the listing against what the account has now.
    fn show(self: &Rc<Self>) {
        let (Some(window), Some(listing)) = (self.window(), self.listing.borrow().clone()) else {
            return;
        };
        let view = ListingView::new(&listing, &window.known());
        if view.is_empty() {
            self.show_status(
                "folder-symbolic",
                "Nothing to add",
                &format!("{} lists no public Spaces or rooms.", view.domain),
            );
            return;
        }
        while let Some(child) = self.listing_box.first_child() {
            self.listing_box.remove(&child);
        }
        let busy = self.busy.get();

        let everything = adw::PreferencesGroup::builder()
            .title(glib::markup_escape_text(&view.domain))
            .description("Add everything follows every public Space here and joins its rooms, like joining a Discord server.")
            .build();
        let all = space_button("Add Everything", true);
        all.set_sensitive(!busy && view.can_add_everything());
        let domain = view.domain.clone();
        let weak = Rc::downgrade(self);
        let titles = view.clone();
        all.connect_clicked(move |_| {
            if let Some(this) = weak.upgrade() {
                this.add_everything(&domain, &titles);
            }
        });
        everything.set_header_suffix(Some(&all));
        self.listing_box.append(&everything);
        if view.unreadable_spaces() > 0 {
            self.listing_box.append(&note(&format!(
                "{} could not be read, so its rooms are not shown.",
                if view.unreadable_spaces() == 1 {
                    "One Space".to_string()
                } else {
                    format!("{} Spaces", view.unreadable_spaces())
                }
            )));
        }

        for space in &view.spaces {
            self.listing_box
                .append(&self.space_group(space, &view, busy));
        }
        if !view.loose_rooms.is_empty() {
            let group = adw::PreferencesGroup::builder()
                .title(remote::LOOSE_LABEL)
                .description("Public rooms that are in no Space.")
                .build();
            for room in &view.loose_rooms {
                group.add(&self.room_row(room, busy));
            }
            self.listing_box.append(&group);
        }
        self.stack.set_visible_child_name("listing");
    }

    fn space_group(
        self: &Rc<Self>,
        space: &SpaceView,
        view: &ListingView,
        busy: bool,
    ) -> adw::PreferencesGroup {
        let group = adw::PreferencesGroup::builder()
            .title(glib::markup_escape_text(&space.title))
            .build();
        if let Some(description) = &space.description {
            group.set_description(Some(&glib::markup_escape_text(description)));
        }
        if space.added {
            let added = gtk::Label::new(Some("Following"));
            added.add_css_class("dim-label");
            added.set_valign(gtk::Align::Center);
            group.set_header_suffix(Some(&added));
        } else {
            let add = space_button("Add Space", false);
            add.set_sensitive(!busy);
            add.set_tooltip_text(Some(&match space.joins_rooms() {
                0 => "Follow this Space".to_string(),
                1 => "Follow this Space and join its room".to_string(),
                n => format!("Follow this Space and join its {n} rooms"),
            }));
            let weak = Rc::downgrade(self);
            let (key, title, view) = (space.key.clone(), space.title.clone(), view.clone());
            add.connect_clicked(move |_| {
                if let Some(this) = weak.upgrade() {
                    this.add_space(&key, &title, &view);
                }
            });
            group.set_header_suffix(Some(&add));
        }
        match &space.rooms {
            None => group.add(
                &adw::ActionRow::builder()
                    .title("Its rooms could not be read")
                    .subtitle("Try again later.")
                    .build(),
            ),
            Some(rooms) if rooms.is_empty() => {
                group.add(&adw::ActionRow::builder().title("No rooms yet").build())
            }
            Some(rooms) => {
                for room in rooms {
                    group.add(&self.room_row(room, busy));
                }
            }
        }
        group
    }

    fn room_row(self: &Rc<Self>, room: &RoomView, busy: bool) -> adw::ActionRow {
        let row = adw::ActionRow::builder()
            .title(glib::markup_escape_text(&room.title))
            .subtitle(glib::markup_escape_text(&room.jid))
            .use_markup(true)
            .subtitle_selectable(true)
            .build();
        let prefix = gtk::Label::new(Some("#"));
        prefix.add_css_class("room-tile");
        prefix.set_size_request(28, 28);
        row.add_prefix(&prefix);
        match room.state {
            RoomState::Joinable => {
                let add = space_button("Add Channel", false);
                add.set_sensitive(!busy);
                let weak = Rc::downgrade(self);
                let room = room.clone();
                add.connect_clicked(move |_| {
                    if let Some(this) = weak.upgrade() {
                        this.add_channel(&room);
                    }
                });
                row.add_suffix(&add);
            }
            RoomState::Added => {
                let added = gtk::Label::new(Some("Added"));
                added.add_css_class("dim-label");
                row.add_suffix(&added);
            }
            RoomState::OtherServer => {
                let other = gtk::Label::new(Some("Hosted elsewhere"));
                other.add_css_class("dim-label");
                other.set_tooltip_text(Some(
                    "Another server hosts this room. Its own server decides who may join, so it is not added in bulk.",
                ));
                row.add_suffix(&other);
            }
        }
        row
    }

    /// Run one add: the dialog's buttons wait, then `done` says what
    /// happened and the listing is drawn again.
    fn run<T: 'static>(
        self: &Rc<Self>,
        work: impl std::future::Future<Output = Result<T, Failure>> + 'static,
        subject: &'static str,
        done: impl FnOnce(&WaddleWindow, T) -> String + 'static,
    ) {
        if self.busy.replace(true) {
            return;
        }
        self.show();
        let view = Rc::clone(self);
        glib::spawn_future_local(async move {
            let result = work.await;
            view.busy.set(false);
            let Some(window) = view.window() else {
                view.shell.dialog.close();
                return;
            };
            match result {
                Ok(value) => {
                    let message = done(&window, value);
                    view.shell.toast(&message);
                    // So the listing can mark a Space as followed.
                    window
                        .load_followed(view.session.clone(), view.generation)
                        .await;
                }
                Err(failure) => view.shell.toast(&failure_message(&failure, subject)),
            }
            view.show();
        });
    }

    fn add_channel(self: &Rc<Self>, room: &RoomView) {
        let session = self.session.clone();
        let (jid, title) = (room.jid.clone(), room.title.clone());
        let work = {
            let (jid, title) = (jid.clone(), title.clone());
            async move { session.add_channel(&jid, Some(title)).await }
        };
        self.run(work, "room", move |window, report: AddReport| {
            window.add_remote_rooms(&[(jid, title.clone())]);
            if report.not_saved > 0 {
                format!(
                    "{title} added here, but your server can't keep it private for your other devices, so they won't list it."
                )
            } else {
                format!("{title} added. Its own server decides who may post.")
            }
        });
    }

    fn add_space(self: &Rc<Self>, key: &SpaceKey, title: &str, view: &ListingView) {
        let session = self.session.clone();
        let (space, name) = (key.clone(), title.to_string());
        let view = view.clone();
        self.run(
            async move { session.add_space(&space, Some(name)).await },
            "Space",
            move |window, report: AddReport| {
                window.add_remote_rooms(&view.conversations_for(&report.joined));
                report.summary()
            },
        );
    }

    fn add_everything(self: &Rc<Self>, domain: &str, view: &ListingView) {
        let session = self.session.clone();
        let domain = domain.to_string();
        let view = view.clone();
        self.run(
            async move { session.add_everything(&domain).await },
            "server",
            move |window, report: AddReport| {
                window.add_remote_rooms(&view.conversations_for(&report.joined));
                report.summary()
            },
        );
    }
}

// ── Manage view ─────────────────────────────────────────────────────────

struct Manage {
    window: glib::WeakRef<WaddleWindow>,
    session: Session,
    generation: u64,
    shell: Rc<Shell>,
    body: gtk::Box,
    busy: Cell<bool>,
}

/// What a removal asks for.
enum Removal {
    Channel(ManagedRoom),
    Space(ManagedSpace),
    Server(ManagedServer),
}

fn remove_button(label: &str, tooltip: &str) -> gtk::Button {
    let button = gtk::Button::with_label(label);
    button.set_valign(gtk::Align::Center);
    button.add_css_class("destructive-action");
    button.set_tooltip_text(Some(tooltip));
    button
}

impl Manage {
    fn window(&self) -> Option<WaddleWindow> {
        self.window
            .upgrade()
            .filter(|window| window.imp().generation.get() == self.generation)
    }

    fn render(self: &Rc<Self>) {
        while let Some(child) = self.body.first_child() {
            self.body.remove(&child);
        }
        let Some(window) = self.window() else {
            return;
        };
        let servers = remote::managed_servers(
            &window.remote_rooms(),
            &window.home_domain(),
            &window.followed(),
        );
        if servers.is_empty() {
            let empty = adw::StatusPage::builder()
                .icon_name("network-server-symbolic")
                .title("No other servers")
                .description(
                    "Use Browse a Server to add channels or Spaces from another server. \
                     What you add is listed here, where you can remove it.",
                )
                .vexpand(true)
                .build();
            empty.add_css_class("compact");
            self.body.append(&empty);
            return;
        }
        let busy = self.busy.get();
        for server in servers {
            let group = adw::PreferencesGroup::builder()
                .title(glib::markup_escape_text(&server.domain))
                .build();
            let remove = remove_button(
                "Remove Server",
                "Leave every room and unfollow every Space from this server",
            );
            remove.set_sensitive(!busy);
            self.connect_remove(&remove, Removal::Server(server.clone()));
            group.set_header_suffix(Some(&remove));
            for space in &server.spaces {
                group.add(&self.space_row(space, busy));
            }
            for room in &server.channels {
                group.add(&self.channel_row(room, "Channel", busy));
            }
            self.body.append(&group);
        }
    }

    fn space_row(self: &Rc<Self>, space: &ManagedSpace, busy: bool) -> adw::ExpanderRow {
        let row = adw::ExpanderRow::builder()
            .title(glib::markup_escape_text(&space.title))
            .subtitle(match space.rooms.len() {
                0 => "Space, no rooms joined".to_string(),
                1 => "Space, 1 room".to_string(),
                n => format!("Space, {n} rooms"),
            })
            .build();
        let remove = remove_button("Remove Space", "Unfollow this Space and leave its rooms");
        remove.set_sensitive(!busy);
        self.connect_remove(&remove, Removal::Space(space.clone()));
        row.add_suffix(&remove);
        for room in &space.rooms {
            row.add_row(&self.channel_row(room, &room.jid, busy));
        }
        row
    }

    fn channel_row(
        self: &Rc<Self>,
        room: &ManagedRoom,
        subtitle: &str,
        busy: bool,
    ) -> adw::ActionRow {
        let row = adw::ActionRow::builder()
            .title(glib::markup_escape_text(&room.name))
            .subtitle(glib::markup_escape_text(subtitle))
            .build();
        let remove = remove_button("Remove", "Leave this channel");
        remove.set_sensitive(!busy);
        self.connect_remove(&remove, Removal::Channel(room.clone()));
        row.add_suffix(&remove);
        row
    }

    fn connect_remove(self: &Rc<Self>, button: &gtk::Button, removal: Removal) {
        let weak: Weak<Self> = Rc::downgrade(self);
        let removal = Rc::new(removal);
        button.connect_clicked(move |button| {
            let Some(this) = weak.upgrade() else {
                return;
            };
            let (title, body, verb) = match removal.as_ref() {
                Removal::Channel(room) => (
                    format!("Remove {}?", room.name),
                    "You will leave the channel and it will be removed from your bookmarks on every device."
                        .to_string(),
                    "Remove",
                ),
                Removal::Space(space) => (
                    format!("Remove {}?", space.title),
                    "You will unfollow the Space, leave its rooms and delete their bookmarks.".to_string(),
                    "Remove Space",
                ),
                Removal::Server(server) => (
                    format!("Remove {}?", server.domain),
                    "You will leave every room from this server, unfollow its Spaces and delete the bookmarks."
                        .to_string(),
                    "Remove Server",
                ),
            };
            let (weak, removal) = (Rc::downgrade(&this), Rc::clone(&removal));
            confirm(button, &title, &body, verb, true, move || {
                if let Some(this) = weak.upgrade() {
                    this.remove(&removal);
                }
            });
        });
    }

    fn remove(self: &Rc<Self>, removal: &Removal) {
        if self.busy.replace(true) {
            return;
        }
        self.render();
        let session = self.session.clone();
        let view = Rc::clone(self);
        let (subject, work): (_, std::pin::Pin<Box<dyn std::future::Future<Output = _>>>) =
            match removal {
                Removal::Channel(room) => {
                    let jid = room.jid.clone();
                    (
                        "room",
                        Box::pin(async move {
                            session
                                .remove_channel(&jid)
                                .await
                                .map(|()| (None, vec![jid]))
                        }),
                    )
                }
                Removal::Space(space) => {
                    let key = space.key.clone();
                    (
                        "Space",
                        Box::pin(async move {
                            session
                                .remove_space(&key)
                                .await
                                .map(|(report, rooms)| (Some(report), rooms))
                        }),
                    )
                }
                Removal::Server(server) => {
                    let domain = server.domain.clone();
                    (
                        "server",
                        Box::pin(async move {
                            session
                                .remove_server(&domain)
                                .await
                                .map(|(report, rooms)| (Some(report), rooms))
                        }),
                    )
                }
            };
        glib::spawn_future_local(async move {
            let result = work.await;
            view.busy.set(false);
            let Some(window) = view.window() else {
                view.shell.dialog.close();
                return;
            };
            match result {
                Ok((report, rooms)) => {
                    for room in &rooms {
                        window.forget_conversation(room);
                    }
                    window
                        .load_followed(view.session.clone(), view.generation)
                        .await;
                    view.shell.toast(&match report {
                        Some(report) => report.summary(),
                        None => "Removed.".to_string(),
                    });
                }
                Err(failure) => view.shell.toast(&failure_message(&failure, subject)),
            }
            view.render();
        });
    }
}
