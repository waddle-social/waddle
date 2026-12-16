//! XDG Desktop Portals: appearance color-scheme, network availability,
//! notifications (with `notify-rust` fallback when portal is absent), file
//! chooser, and `http(s)` URI opening.

use std::path::PathBuf;

use ashpd::desktop::file_chooser::{FileFilter, SelectedFiles};
use ashpd::desktop::network_monitor::NetworkMonitor;
use ashpd::desktop::notification::{Button, Category, Notification, NotificationProxy, Priority};
use ashpd::desktop::open_uri::OpenFileRequest;
use ashpd::desktop::settings::{ColorScheme, Settings, APPEARANCE_NAMESPACE, COLOR_SCHEME_KEY};
use futures_util::StreamExt;
use gpui_kit::component::ThemeMode;
use url::Url;

use crate::core::http::validate_browser_url;

/// Actions routed from desktop notification clicks back into the app.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PortalEvent {
    ColorSchemeChanged(ThemeMode),
    NetworkAvailableChanged(bool),
    OpenConversation {
        account_key: String,
        conversation_key: String,
        focus_composer: bool,
    },
    MarkConversationRead {
        account_key: String,
        conversation_key: String,
    },
    AnswerCall {
        account_key: String,
        sid: String,
    },
    DeclineCall {
        account_key: String,
        sid: String,
    },
    ShowCall,
}

pub enum NotificationKind {
    Message {
        account_key: String,
        conversation_key: String,
        title: String,
        body: String,
    },
    IncomingCall {
        account_key: String,
        sid: String,
        caller: String,
    },
}

/// Convert `ashpd` `ColorScheme` to `gpui_kit::component::ThemeMode`.
pub fn theme_mode_from_portal(scheme: ColorScheme) -> ThemeMode {
    match scheme {
        ColorScheme::PreferLight => ThemeMode::Light,
        ColorScheme::PreferDark | ColorScheme::NoPreference => ThemeMode::Dark,
    }
}

/// Read the desktop's initial color scheme via XDG Settings Portal.
pub async fn read_system_theme_mode() -> ThemeMode {
    let Ok(proxy) = Settings::new().await else {
        return ThemeMode::Dark;
    };
    match proxy
        .read::<ColorScheme>(APPEARANCE_NAMESPACE, COLOR_SCHEME_KEY)
        .await
    {
        Ok(scheme) => theme_mode_from_portal(scheme),
        Err(_) => ThemeMode::Dark,
    }
}

/// Open an external `http` or `https` URL (never local files or JS URIs, and
/// never URLs carrying embedded credentials).
pub async fn open_external_url(raw: &str) -> Result<(), String> {
    let url = validate_browser_url(raw)
        .ok_or_else(|| "refusing to open non-http(s) or credentialed URL".to_string())?;
    open_validated_url(&url).await
}

pub async fn open_validated_url(url: &Url) -> Result<(), String> {
    if validate_browser_url(url.as_str()).is_none() {
        return Err("refusing to open invalid URL".into());
    }
    let parsed = ashpd::Uri::parse(url.as_str()).map_err(|err| err.to_string())?;
    OpenFileRequest::default()
        .send_uri(&parsed)
        .await
        .map(|_| ())
        .map_err(|err| err.to_string())
}

/// Pick one local file for upload/avatar/story via the XDG FileChooser portal.
pub async fn pick_open_file(title: &str, images_only: bool) -> Option<PathBuf> {
    let mut req = SelectedFiles::open_file().title(title).modal(true);
    if images_only {
        req = req.filter(
            FileFilter::new("Images")
                .mimetype("image/png")
                .mimetype("image/jpeg")
                .mimetype("image/gif")
                .mimetype("image/webp"),
        );
    }
    let response = req.send().await.ok()?.response().ok()?;
    let uri = response.uris().first()?;
    Url::parse(uri.as_str()).ok()?.to_file_path().ok()
}

/// Pick a destination path for saving a downloaded attachment via XDG FileChooser.
pub async fn pick_save_file(title: &str, suggested_name: &str) -> Option<PathBuf> {
    let response = SelectedFiles::save_file()
        .title(title)
        .current_name(suggested_name)
        .modal(true)
        .send()
        .await
        .ok()?
        .response()
        .ok()?;
    let uri = response.uris().first()?;
    Url::parse(uri.as_str()).ok()?.to_file_path().ok()
}

/// Post a desktop notification via `org.freedesktop.portal.Notification`,
/// falling back to `notify-rust` when the portal is unavailable outside Flatpak.
pub async fn post_notification(id: &str, kind: &NotificationKind) {
    if post_via_portal(id, kind).await.is_ok() {
        return;
    }
    let (title, body) = match kind {
        NotificationKind::Message { title, body, .. } => (title.clone(), body.clone()),
        NotificationKind::IncomingCall { caller, .. } => {
            ("Incoming call".to_string(), caller.clone())
        }
    };
    let _ = notify_rust::Notification::new()
        .summary(&title)
        .body(&body)
        .appname("Waddle")
        .show();
}

pub async fn withdraw_notification(id: &str) {
    if let Ok(proxy) = NotificationProxy::new().await {
        let _ = proxy.remove_notification(id).await;
    }
}

async fn post_via_portal(id: &str, kind: &NotificationKind) -> ashpd::Result<()> {
    let proxy = NotificationProxy::new().await?;
    let notif = match kind {
        NotificationKind::Message {
            account_key,
            conversation_key,
            title,
            body,
        } => {
            let target = format!("{account_key}\n{conversation_key}");
            Notification::new(title)
                .body(body.as_str())
                .category(Category::ImMessage)
                .priority(Priority::Normal)
                .default_action("open-conversation")
                .default_action_target(target.as_str())
                .button(Button::new("Reply", "reply-conversation").target(target.as_str()))
                .button(Button::new("Mark as Read", "mark-read").target(target.as_str()))
        }
        NotificationKind::IncomingCall {
            account_key,
            sid,
            caller,
        } => {
            let target = format!("{account_key}\n{sid}");
            Notification::new("Incoming call")
                .body(caller.as_str())
                .category(Category::IncomingCall)
                .priority(Priority::Urgent)
                .default_action("show-call")
                .button(Button::new("Answer", "answer-call").target(target.as_str()))
                .button(Button::new("Decline", "decline-call").target(target.as_str()))
        }
    };
    proxy.add_notification(id, notif).await
}

/// Start background listeners for portal appearance changes, network changes,
/// and notification action clicks, forwarding events over `tx`.
pub fn spawn_portal_listeners(tx: async_channel::Sender<PortalEvent>) {
    let tx_theme = tx.clone();
    async_io_spawn(async move {
        let Ok(settings) = Settings::new().await else {
            return;
        };
        if let Ok(initial) = settings.color_scheme().await {
            let _ = tx_theme
                .send(PortalEvent::ColorSchemeChanged(theme_mode_from_portal(
                    initial,
                )))
                .await;
        }
        let stream_res = settings.receive_setting_changed().await;
        if let Ok(mut stream) = stream_res {
            while let Some(setting) = stream.next().await {
                if setting.namespace() == APPEARANCE_NAMESPACE && setting.key() == COLOR_SCHEME_KEY
                {
                    if let Ok(scheme) = ColorScheme::try_from(setting.value().clone()) {
                        let _ = tx_theme
                            .send(PortalEvent::ColorSchemeChanged(theme_mode_from_portal(
                                scheme,
                            )))
                            .await;
                    }
                }
            }
        }
    });

    let tx_net = tx.clone();
    async_io_spawn(async move {
        let Ok(monitor) = NetworkMonitor::new().await else {
            return;
        };
        if let Ok(available) = monitor.is_available().await {
            let _ = tx_net
                .send(PortalEvent::NetworkAvailableChanged(available))
                .await;
        }
        let stream_res = monitor.receive_changed().await;
        if let Ok(mut stream) = stream_res {
            while stream.next().await.is_some() {
                if let Ok(available) = monitor.is_available().await {
                    let _ = tx_net
                        .send(PortalEvent::NetworkAvailableChanged(available))
                        .await;
                }
            }
        }
    });

    async_io_spawn(async move {
        let Ok(proxy) = NotificationProxy::new().await else {
            return;
        };
        let stream_res = proxy.receive_action_invoked().await;
        if let Ok(mut stream) = stream_res {
            while let Some(action) = stream.next().await {
                if let Some(event) = parse_portal_action(
                    action.name(),
                    action
                        .parameter()
                        .first()
                        .and_then(|v| v.downcast_ref::<&str>().ok()),
                ) {
                    let _ = tx.send(event).await;
                }
            }
        }
    });
}

fn async_io_spawn<F>(fut: F)
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    // ashpd uses `async-io` / `zbus`, which runs cleanly on Tokio as long as
    // we don't mix `tokio`-only primitives; spawning on std::thread + futures
    // keeps it detached from Tokio shutdown cleanly.
    std::thread::Builder::new()
        .name("waddle-portal".into())
        .spawn(move || futures_executor_block_on(fut))
        .ok();
}

fn futures_executor_block_on<F: std::future::Future<Output = ()>>(fut: F) {
    futures_util::pin_mut!(fut);
    let parker = std::thread::current();
    let waker = std::sync::Arc::new(ThreadWaker(parker)).into();
    let mut cx = std::task::Context::from_waker(&waker);
    loop {
        if fut.as_mut().poll(&mut cx).is_ready() {
            return;
        }
        std::thread::park();
    }
}

struct ThreadWaker(std::thread::Thread);

impl std::task::Wake for ThreadWaker {
    fn wake(self: std::sync::Arc<Self>) {
        self.0.unpark();
    }
}

pub(crate) fn parse_portal_action(name: &str, param: Option<&str>) -> Option<PortalEvent> {
    let split_pair = || -> Option<(String, String)> {
        let raw = param?;
        let (a, b) = raw.split_once('\n')?;
        Some((a.to_owned(), b.to_owned()))
    };
    match name {
        "open-conversation" => {
            let (account_key, conversation_key) = split_pair()?;
            Some(PortalEvent::OpenConversation {
                account_key,
                conversation_key,
                focus_composer: false,
            })
        }
        "reply-conversation" => {
            let (account_key, conversation_key) = split_pair()?;
            Some(PortalEvent::OpenConversation {
                account_key,
                conversation_key,
                focus_composer: true,
            })
        }
        "mark-read" => {
            let (account_key, conversation_key) = split_pair()?;
            Some(PortalEvent::MarkConversationRead {
                account_key,
                conversation_key,
            })
        }
        "answer-call" => {
            let (account_key, sid) = split_pair()?;
            Some(PortalEvent::AnswerCall { account_key, sid })
        }
        "decline-call" => {
            let (account_key, sid) = split_pair()?;
            Some(PortalEvent::DeclineCall { account_key, sid })
        }
        "show-call" => Some(PortalEvent::ShowCall),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{parse_portal_action, theme_mode_from_portal, PortalEvent};
    use ashpd::desktop::settings::ColorScheme;
    use gpui_kit::component::ThemeMode;

    #[test]
    fn maps_portal_color_schemes_and_notification_actions() {
        assert_eq!(
            theme_mode_from_portal(ColorScheme::PreferLight),
            ThemeMode::Light
        );
        assert_eq!(
            theme_mode_from_portal(ColorScheme::PreferDark),
            ThemeMode::Dark
        );
        assert_eq!(
            parse_portal_action("reply-conversation", Some("0123456789abcdef\nroom@muc")),
            Some(PortalEvent::OpenConversation {
                account_key: "0123456789abcdef".into(),
                conversation_key: "room@muc".into(),
                focus_composer: true,
            })
        );
        assert_eq!(
            parse_portal_action("show-call", None),
            Some(PortalEvent::ShowCall)
        );
        assert_eq!(parse_portal_action("unknown", None), None);
    }
}
