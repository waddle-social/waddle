//! Three-step RFC 8628 device-flow sign-in view:
//! 1. Homeserver domain / JID discovery (XEP-0156)
//! 2. Provider selection
//! 3. Device verification code + browser launch + background poll

use gpui_kit::{
    component::{
        button::{Button, ButtonVariants},
        input::{Input, InputEvent, InputState},
        label::Label,
        Sizable, Size, StyledExt,
    },
    div,
    prelude::{FluentBuilder, ParentElement, Styled},
    px, App, AppContext, ClipboardItem, Context, Entity, FocusHandle, Focusable,
    InteractiveElement, IntoElement, Role, StatefulInteractiveElement, Subscription,
    TestSupportExt, Window,
};

use crate::core::auth::{
    DeviceAuthClient, DeviceAuthorization, Provider, ServerUrl, SignedInSession,
};
use crate::core::keyring::{CredentialStore, StoredAccount};
use crate::core::runtime;
use crate::platform::portals;
use crate::theme::{polar_tokens, DISPLAY_FONT_FAMILY, MONO_FONT_FAMILY};

#[derive(Clone)]
pub enum AuthStep {
    Domain,
    ChooseProvider {
        client: DeviceAuthClient,
        providers: Vec<Provider>,
    },
    VerifyCode {
        server: ServerUrl,
        grant: DeviceAuthorization,
    },
}

pub enum AuthViewEvent {
    Completed { account: Box<StoredAccount> },
    Cancelled,
}

pub struct AuthView {
    domain_input: Entity<InputState>,
    step: AuthStep,
    busy: bool,
    status_note: Option<String>,
    error: Option<String>,
    allow_cancel: bool,
    poll_generation: u64,
    api_http: reqwest::Client,
    _sub: Subscription,
}

impl gpui_kit::EventEmitter<AuthViewEvent> for AuthView {}

impl AuthView {
    pub fn new(
        api_http: reqwest::Client,
        prefill_server: Option<&str>,
        allow_cancel: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let prefill = prefill_server.unwrap_or("").to_owned();
        let domain_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("example.com or you@example.com"));
        if !prefill.is_empty() {
            domain_input.update(cx, |s, cx| s.set_value(prefill, window, cx));
        }
        let sub = cx.subscribe_in(&domain_input, window, |this, _, ev: &InputEvent, _, cx| {
            if matches!(ev, InputEvent::PressEnter { .. }) && matches!(this.step, AuthStep::Domain)
            {
                this.submit_domain(cx);
            }
        });
        Self {
            domain_input,
            step: AuthStep::Domain,
            busy: false,
            status_note: None,
            error: None,
            allow_cancel,
            poll_generation: 0,
            api_http,
            _sub: sub,
        }
    }

    pub fn domain_focus_handle(&self, cx: &App) -> FocusHandle {
        self.domain_input.focus_handle(cx)
    }

    pub fn submit_domain(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let raw = self.domain_input.read(cx).value().to_string();
        if raw.trim().is_empty() {
            self.error = Some("Enter a server domain, address, or URL.".into());
            cx.notify();
            return;
        }
        self.busy = true;
        self.error = None;
        self.status_note = Some("Discovering server endpoints…".into());
        let http = self.api_http.clone();
        cx.notify();

        let (tx, rx) = async_channel::bounded(1);
        runtime::spawn(async move {
            let outcome = async {
                let server = ServerUrl::discover(&http, &raw).await?;
                let client = DeviceAuthClient::new(http, server);
                let providers = client.providers().await?;
                Ok::<_, crate::core::auth::DeviceAuthError>((client, providers))
            }
            .await;
            let _ = tx.send(outcome).await;
        });

        cx.spawn(async move |this, cx| {
            if let Ok(result) = rx.recv().await {
                let _ = this.update(cx, |this, cx| {
                    this.busy = false;
                    this.status_note = None;
                    match result {
                        Ok((client, providers)) if providers.len() == 1 => {
                            let provider = providers[0].clone();
                            this.start_device_flow(client, provider, cx);
                        }
                        Ok((client, providers)) if !providers.is_empty() => {
                            this.step = AuthStep::ChooseProvider { client, providers };
                        }
                        Ok(_) => {
                            this.error =
                                Some("This server offers no device sign-in providers.".into());
                        }
                        Err(err) => {
                            this.error = Some(err.to_string());
                        }
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn start_device_flow(
        &mut self,
        client: DeviceAuthClient,
        provider: Provider,
        cx: &mut Context<Self>,
    ) {
        self.busy = true;
        self.error = None;
        self.status_note = Some(format!("Starting sign-in with {}…", provider.display_name));
        let server = client.server().clone();
        cx.notify();

        let (tx, rx) = async_channel::bounded(1);
        runtime::spawn(async move {
            let res = client.start(&provider).await;
            let _ = tx.send((client, res)).await;
        });

        cx.spawn(async move |this, cx| {
            if let Ok((client, res)) = rx.recv().await {
                let _ = this.update(cx, |this, cx| {
                    this.busy = false;
                    this.status_note = None;
                    match res {
                        Ok(grant) => {
                            this.poll_generation = this.poll_generation.saturating_add(1);
                            let gen = this.poll_generation;
                            let url = grant.verification_url.clone();
                            runtime::spawn(async move {
                                let _ = portals::open_validated_url(&url).await;
                            });
                            this.step = AuthStep::VerifyCode {
                                server: server.clone(),
                                grant: grant.clone(),
                            };
                            this.begin_poll(client, grant, gen, cx);
                        }
                        Err(err) => {
                            this.error = Some(err.to_string());
                        }
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn begin_poll(
        &mut self,
        client: DeviceAuthClient,
        grant: DeviceAuthorization,
        gen: u64,
        cx: &mut Context<Self>,
    ) {
        let server = client.server().clone();
        let (tx, rx) = async_channel::bounded(1);
        runtime::spawn(async move {
            let outcome = client.wait_for_approval(&grant).await;
            let _ = tx.send(outcome).await;
        });

        cx.spawn(async move |this, cx| {
            if let Ok(result) = rx.recv().await {
                let _ = this.update(cx, |this, cx| {
                    if this.poll_generation != gen {
                        return;
                    }
                    match result {
                        Ok(session) => {
                            this.persist_and_complete(server, session, cx);
                        }
                        Err(err) => {
                            this.error = Some(err.to_string());
                            this.step = AuthStep::Domain;
                            cx.notify();
                        }
                    }
                });
            }
        })
        .detach();
    }

    fn persist_and_complete(
        &mut self,
        server: ServerUrl,
        session: SignedInSession,
        cx: &mut Context<Self>,
    ) {
        self.busy = true;
        self.status_note = Some("Saving credentials to system keyring…".into());
        let account = StoredAccount::new(server, session);
        let save_account = account.clone();
        let (tx, rx) = async_channel::bounded(1);
        runtime::spawn(async move {
            let res = async {
                let store = CredentialStore::open().await?;
                store.save(&save_account).await
            }
            .await;
            let _ = tx.send(res).await;
        });

        cx.spawn(async move |this, cx| {
            if let Ok(res) = rx.recv().await {
                let _ = this.update(cx, |this, cx| {
                    this.busy = false;
                    this.status_note = None;
                    if let Err(err) = res {
                        this.error = Some(format!(
                            "Signed in, but could not save to keyring ({err}). Session will work until restart."
                        ));
                    }
                    cx.emit(AuthViewEvent::Completed {
                        account: Box::new(account.clone()),
                    });
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn cancel_or_back(&mut self, cx: &mut Context<Self>) {
        self.poll_generation = self.poll_generation.saturating_add(1);
        self.busy = false;
        self.status_note = None;
        self.error = None;
        match self.step {
            AuthStep::Domain => {
                if self.allow_cancel {
                    cx.emit(AuthViewEvent::Cancelled);
                }
            }
            AuthStep::ChooseProvider { .. } | AuthStep::VerifyCode { .. } => {
                self.step = AuthStep::Domain;
                cx.notify();
            }
        }
    }
}

impl gpui_kit::Render for AuthView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tokens = polar_tokens(cx);
        let entity = cx.entity().clone();

        div()
            .id("auth-screen")
            .role(Role::Main)
            .test_support()
            .flex()
            .flex_col()
            .size_full()
            .bg(tokens.bg)
            .text_color(tokens.fg)
            .items_center()
            .justify_center()
            .p(px(24.))
            .child(
                div()
                    .w(px(440.))
                    .max_w_full()
                    .bg(tokens.surface)
                    .border_1()
                    .border_color(tokens.border)
                    .rounded(px(12.))
                    .p(px(24.))
                    .flex()
                    .flex_col()
                    .gap(px(16.))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(4.))
                            .child(
                                Label::new("Sign in to Waddle")
                                    .font_family(DISPLAY_FONT_FAMILY)
                                    .text_xl()
                                    .font_bold(),
                            )
                            .child(
                                Label::new("Connect to your Waddle or XMPP home server")
                                    .text_sm()
                                    .text_color(tokens.fg_muted),
                            ),
                    )
                    .when_some(self.error.clone(), |this, err| {
                        this.child(
                            div()
                                .id("auth-error")
                                .role(Role::Status)
                                .test_support()
                                .p(px(10.))
                                .rounded(px(8.))
                                .bg(tokens.danger_subtle)
                                .border_1()
                                .border_color(tokens.danger)
                                .text_color(tokens.danger_text)
                                .text_sm()
                                .child(err),
                        )
                    })
                    .when_some(self.status_note.clone(), |this, note| {
                        this.child(
                            div()
                                .id("auth-status")
                                .text_sm()
                                .text_color(tokens.fg_muted)
                                .child(note),
                        )
                    })
                    .child(match &self.step {
                        AuthStep::Domain => {
                            let submit_ent = entity.clone();
                            let cancel_ent = entity.clone();
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(12.))
                                .child(Input::new(&self.domain_input).with_size(Size::Large))
                                .child(
                                    div()
                                        .flex()
                                        .gap(px(8.))
                                        .justify_end()
                                        .when(self.allow_cancel, |row| {
                                            row.child(
                                                Button::new("auth-cancel")
                                                    .secondary()
                                                    .label("Cancel")
                                                    .on_click(move |_, _, cx| {
                                                        cancel_ent.update(cx, |v, cx| {
                                                            v.cancel_or_back(cx);
                                                        });
                                                    }),
                                            )
                                        })
                                        .child(
                                            Button::new("auth-continue")
                                                .primary()
                                                .label(if self.busy {
                                                    "Connecting…"
                                                } else {
                                                    "Continue"
                                                })
                                                .accessibility_label("Continue sign-in")
                                                .on_click(move |_, _, cx| {
                                                    submit_ent.update(cx, |v, cx| {
                                                        v.submit_domain(cx);
                                                    });
                                                }),
                                        ),
                                )
                        }
                        AuthStep::ChooseProvider { client, providers } => {
                            let client = client.clone();
                            let back_ent = entity.clone();
                            let mut col = div().flex().flex_col().gap(px(8.)).child(
                                Label::new("Choose an identity provider")
                                    .text_sm()
                                    .text_color(tokens.fg_muted),
                            );
                            for (idx, provider) in providers.iter().cloned().enumerate() {
                                let pick_ent = entity.clone();
                                let c = client.clone();
                                let p = provider.clone();
                                col = col.child(
                                    Button::new(("provider", idx))
                                        .primary()
                                        .label(provider.display_name)
                                        .on_click(move |_, _, cx| {
                                            pick_ent.update(cx, |v, cx| {
                                                v.start_device_flow(c.clone(), p.clone(), cx);
                                            });
                                        }),
                                );
                            }
                            col.child(
                                Button::new("auth-back-provider")
                                    .ghost()
                                    .label("Back")
                                    .on_click(move |_, _, cx| {
                                        back_ent.update(cx, |v, cx| v.cancel_or_back(cx));
                                    }),
                            )
                        }
                        AuthStep::VerifyCode { server, grant } => {
                            let user_code = grant.user_code.clone();
                            let copy_code = user_code.clone();
                            let open_url = grant.verification_url.clone();
                            let back_ent = entity.clone();
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(12.))
                                .child(
                                    Label::new(format!(
                                        "Approve sign-in on {} using this code:",
                                        server
                                    ))
                                    .text_sm()
                                    .text_color(tokens.fg_muted),
                                )
                                .child(
                                    div()
                                        .id("auth-device-code")
                                        .p(px(14.))
                                        .rounded(px(8.))
                                        .bg(tokens.surface_code)
                                        .border_1()
                                        .border_color(tokens.border_soft)
                                        .font_family(MONO_FONT_FAMILY)
                                        .text_xl()
                                        .font_bold()
                                        .flex()
                                        .justify_center()
                                        .child(user_code),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .gap(px(8.))
                                        .child(
                                            Button::new("auth-copy-code")
                                                .secondary()
                                                .label("Copy Code")
                                                .on_click(move |_, _, cx| {
                                                    cx.write_to_clipboard(
                                                        ClipboardItem::new_string(
                                                            copy_code.clone(),
                                                        ),
                                                    );
                                                }),
                                        )
                                        .child(
                                            Button::new("auth-open-browser")
                                                .primary()
                                                .label("Open Browser")
                                                .on_click(move |_, _, _| {
                                                    let u = open_url.clone();
                                                    runtime::spawn(async move {
                                                        let _ =
                                                            portals::open_validated_url(&u).await;
                                                    });
                                                }),
                                        )
                                        .child(
                                            Button::new("auth-cancel-verify")
                                                .ghost()
                                                .label("Cancel")
                                                .on_click(move |_, _, cx| {
                                                    back_ent
                                                        .update(cx, |v, cx| v.cancel_or_back(cx));
                                                }),
                                        ),
                                )
                        }
                    }),
            )
    }
}
