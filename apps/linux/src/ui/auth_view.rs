//! Three-step RFC 8628 device-flow sign-in view:
//! 1. Homeserver domain / JID discovery (XEP-0156)
//! 2. Provider selection
//! 3. Device verification code + browser launch + background poll

use gpui_kit::{
    assets::IconName,
    component::{
        button::{Button, ButtonVariants},
        input::{Input, InputEvent, InputState},
        label::Label,
        Sizable, Size, StyledExt,
    },
    div, img, linear_color_stop, linear_gradient,
    prelude::{FluentBuilder, ParentElement, Styled},
    px, App, AppContext, ClipboardItem, Context, Entity, FocusHandle, Focusable, ImageSource,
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
use crate::ui::brand::{icon, spot_conversation_image, spot_error_image, waddle_wordmark};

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
    copied: bool,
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
            copied: false,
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
        self.copied = false;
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
        self.copied = false;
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
        self.copied = false;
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
        let spot_image = if self.error.is_some() {
            spot_error_image()
        } else {
            spot_conversation_image()
        };
        let active_step_ix = match &self.step {
            AuthStep::Domain => 0usize,
            AuthStep::ChooseProvider { .. } => 1,
            AuthStep::VerifyCode { .. } => 2,
        };
        let backdrop = if tokens.is_dark {
            linear_gradient(
                180.,
                linear_color_stop(tokens.sea_shallow, 0.),
                linear_color_stop(tokens.bg, 0.55),
            )
        } else {
            linear_gradient(
                180.,
                linear_color_stop(tokens.sea, 0.),
                linear_color_stop(tokens.bg, 0.55),
            )
        };

        let mut step_pills = div().flex().items_center().gap(px(8.));
        for (ix, label) in ["1  Server", "2  Provider", "3  Approve"]
            .into_iter()
            .enumerate()
        {
            let active = ix == active_step_ix;
            let done = ix < active_step_ix;
            let (pill_bg, pill_border, pill_fg) = if active {
                (tokens.action_subtle, tokens.action, tokens.action_text)
            } else if done {
                (tokens.live_subtle, tokens.live, tokens.live_text)
            } else {
                (tokens.surface_2, tokens.border_soft, tokens.fg_soft)
            };
            step_pills = step_pills.child(
                div()
                    .flex_1()
                    .h(px(28.))
                    .px(px(10.))
                    .rounded(px(8.))
                    .bg(pill_bg)
                    .border_1()
                    .border_color(pill_border)
                    .flex()
                    .items_center()
                    .justify_center()
                    .gap(px(5.))
                    .when(done, |r| {
                        r.child(icon(IconName::Check, 12., tokens.live_text))
                    })
                    .when(active, |r| {
                        r.child(div().w(px(6.)).h(px(6.)).rounded_full().bg(tokens.action))
                    })
                    .child(
                        div()
                            .text_xs()
                            .font_semibold()
                            .text_color(pill_fg)
                            .child(label),
                    ),
            );
        }

        div()
            .id("auth-screen")
            .role(Role::Main)
            .test_support()
            .flex()
            .flex_col()
            .size_full()
            .bg(backdrop)
            .text_color(tokens.fg)
            .items_center()
            .justify_center()
            .p(px(24.))
            .child(
                div()
                    .w(px(420.))
                    .max_w_full()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(20.))
                    // 1. Brand mark + wordmark + headline
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .items_center()
                            .gap(px(8.))
                            .child(img(ImageSource::Image(spot_image)).w(px(120.)).h(px(120.)))
                            .child(waddle_wordmark(28., &tokens))
                            .child(
                                div()
                                    .font_family(DISPLAY_FONT_FAMILY)
                                    .text_size(px(24.))
                                    .font_bold()
                                    .text_color(tokens.fg)
                                    .child("Sign in to Waddle"),
                            )
                            .child(
                                div()
                                    .text_sm()
                                    .text_center()
                                    .text_color(tokens.fg_muted)
                                    .child("Rooms, threads, and the people in them."),
                            ),
                    )
                    // 2. Elevated Polar Huddle sign-in card
                    .child(
                        div()
                            .w_full()
                            .bg(tokens.surface)
                            .border_1()
                            .border_color(tokens.border)
                            .rounded(px(20.))
                            .shadow(tokens.elev_3())
                            .p(px(24.))
                            .flex()
                            .flex_col()
                            .gap(px(16.))
                            .child(step_pills)
                            .when_some(self.error.clone(), |this, err| {
                                this.child(
                                    div()
                                        .id("auth-error")
                                        .role(Role::Status)
                                        .test_support()
                                        .p(px(12.))
                                        .rounded(px(12.))
                                        .bg(tokens.danger_subtle)
                                        .border_1()
                                        .border_color(tokens.danger)
                                        .flex()
                                        .items_center()
                                        .gap(px(8.))
                                        .child(icon(IconName::Info, 15., tokens.danger_text))
                                        .child(
                                            div()
                                                .flex_1()
                                                .text_sm()
                                                .text_color(tokens.danger_text)
                                                .child(err),
                                        ),
                                )
                            })
                            .when_some(self.status_note.clone(), |this, note| {
                                this.child(
                                    div()
                                        .id("auth-status")
                                        .px(px(12.))
                                        .py(px(8.))
                                        .rounded(px(10.))
                                        .bg(tokens.live_subtle)
                                        .border_1()
                                        .border_color(tokens.live)
                                        .flex()
                                        .items_center()
                                        .gap(px(8.))
                                        .child(
                                            div()
                                                .w(px(8.))
                                                .h(px(8.))
                                                .rounded_full()
                                                .bg(tokens.live),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_semibold()
                                                .text_color(tokens.live_text)
                                                .child(note),
                                        ),
                                )
                            })
                            .child(match &self.step {
                                AuthStep::Domain => {
                                    let submit_ent = entity.clone();
                                    let cancel_ent = entity.clone();
                                    let input_for_preset = self.domain_input.clone();
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap(px(14.))
                                        .child(
                                            div()
                                                .flex()
                                                .flex_col()
                                                .gap(px(6.))
                                                .child(
                                                    div()
                                                        .flex()
                                                        .items_center()
                                                        .justify_between()
                                                        .child(
                                                            div()
                                                                .text_xs()
                                                                .font_bold()
                                                                .text_color(tokens.fg_soft)
                                                                .child("HOMESERVER"),
                                                        )
                                                        .child(
                                                            div()
                                                                .flex()
                                                                .items_center()
                                                                .gap(px(5.))
                                                                .child(
                                                                    div()
                                                                        .w(px(7.))
                                                                        .h(px(7.))
                                                                        .rounded_full()
                                                                        .bg(tokens.live),
                                                                )
                                                                .child(
                                                                    div()
                                                                        .text_xs()
                                                                        .text_color(tokens.fg_muted)
                                                                        .child("XEP-0156"),
                                                                ),
                                                        ),
                                                )
                                                .child(
                                                    Input::new(&self.domain_input)
                                                        .with_size(Size::Large),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .gap(px(8.))
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(tokens.fg_soft)
                                                        .child("Try:"),
                                                )
                                                .child(
                                                    Button::new("auth-preset-waddle")
                                                        .outline()
                                                        .with_size(Size::XSmall)
                                                        .icon(IconName::Globe)
                                                        .label("waddle.social")
                                                        .on_click(move |_, window, cx| {
                                                            input_for_preset.update(cx, |s, cx| {
                                                                s.set_value(
                                                                    "waddle.social",
                                                                    window,
                                                                    cx,
                                                                );
                                                            });
                                                        }),
                                                ),
                                        )
                                        .child(div().h(px(1.)).w_full().bg(tokens.border_soft))
                                        .child(
                                            div()
                                                .flex()
                                                .gap(px(8.))
                                                .when(self.allow_cancel, |row| {
                                                    row.child(
                                                        Button::new("auth-cancel")
                                                            .secondary()
                                                            .with_size(Size::Large)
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
                                                        .with_size(Size::Large)
                                                        .flex_1()
                                                        .icon(IconName::ArrowRight)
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
                                    let server_host = client.server().to_string();
                                    let back_ent = entity.clone();
                                    let mut col = div()
                                        .flex()
                                        .flex_col()
                                        .gap(px(12.))
                                        .child(
                                            div()
                                                .px(px(12.))
                                                .py(px(10.))
                                                .rounded(px(12.))
                                                .bg(tokens.surface_2)
                                                .border_1()
                                                .border_color(tokens.border_soft)
                                                .flex()
                                                .items_center()
                                                .justify_between()
                                                .child(
                                                    div()
                                                        .flex()
                                                        .items_center()
                                                        .gap(px(8.))
                                                        .child(
                                                            div()
                                                                .w(px(8.))
                                                                .h(px(8.))
                                                                .rounded_full()
                                                                .bg(tokens.live),
                                                        )
                                                        .child(
                                                            div()
                                                                .font_family(MONO_FONT_FAMILY)
                                                                .text_xs()
                                                                .font_semibold()
                                                                .text_color(tokens.fg)
                                                                .child(server_host),
                                                        ),
                                                )
                                                .child(
                                                    Button::new("auth-back-provider")
                                                        .ghost()
                                                        .with_size(Size::XSmall)
                                                        .icon(IconName::ArrowLeft)
                                                        .label("Change")
                                                        .on_click(move |_, _, cx| {
                                                            back_ent.update(cx, |v, cx| {
                                                                v.cancel_or_back(cx)
                                                            });
                                                        }),
                                                ),
                                        )
                                        .child(div().h(px(1.)).w_full().bg(tokens.border_soft))
                                        .child(
                                            Label::new("Choose an identity provider")
                                                .text_xs()
                                                .font_semibold()
                                                .text_color(tokens.fg_muted),
                                        );
                                    for (idx, provider) in providers.iter().cloned().enumerate() {
                                        let pick_ent = entity.clone();
                                        let c = client.clone();
                                        let p = provider.clone();
                                        let btn = Button::new(("provider", idx))
                                            .with_size(Size::Large)
                                            .icon(IconName::ArrowRight)
                                            .label(provider.display_name);
                                        let btn = if idx == 0 {
                                            btn.primary()
                                        } else {
                                            btn.secondary()
                                        };
                                        col = col.child(btn.on_click(move |_, _, cx| {
                                            pick_ent.update(cx, |v, cx| {
                                                v.start_device_flow(c.clone(), p.clone(), cx);
                                            });
                                        }));
                                    }
                                    col
                                }
                                AuthStep::VerifyCode { server, grant } => {
                                    let user_code = grant.user_code.clone();
                                    let copy_code = user_code.clone();
                                    let open_url = grant.verification_url.clone();
                                    let back_ent = entity.clone();
                                    let copy_ent = entity.clone();
                                    let copied = self.copied;
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap(px(14.))
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .justify_between()
                                                .child(
                                                    Label::new("Approve this device code")
                                                        .text_sm()
                                                        .font_semibold(),
                                                )
                                                .child(
                                                    div()
                                                        .px(px(8.))
                                                        .py(px(3.))
                                                        .rounded(px(6.))
                                                        .bg(tokens.surface_2)
                                                        .font_family(MONO_FONT_FAMILY)
                                                        .text_xs()
                                                        .text_color(tokens.fg_muted)
                                                        .child(server.to_string()),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .id("auth-device-code")
                                                .py(px(18.))
                                                .px(px(16.))
                                                .rounded(px(16.))
                                                .bg(tokens.surface_2)
                                                .border_1()
                                                .border_color(tokens.border)
                                                .font_family(MONO_FONT_FAMILY)
                                                .text_size(px(28.))
                                                .font_bold()
                                                .text_color(tokens.fg)
                                                .flex()
                                                .justify_center()
                                                .child(user_code),
                                        )
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .gap(px(8.))
                                                .child(
                                                    div()
                                                        .w(px(8.))
                                                        .h(px(8.))
                                                        .rounded_full()
                                                        .bg(tokens.live),
                                                )
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(tokens.live_text)
                                                        .child("Waiting for approval in browser…"),
                                                ),
                                        )
                                        .child(div().h(px(1.)).w_full().bg(tokens.border_soft))
                                        .child(
                                            div()
                                                .flex()
                                                .flex_col()
                                                .gap(px(8.))
                                                .child(
                                                    Button::new("auth-open-browser")
                                                        .primary()
                                                        .with_size(Size::Large)
                                                        .icon(IconName::ExternalLink)
                                                        .label("Open Browser")
                                                        .on_click(move |_, _, _| {
                                                            let u = open_url.clone();
                                                            runtime::spawn(async move {
                                                                let _ =
                                                                    portals::open_validated_url(&u)
                                                                        .await;
                                                            });
                                                        }),
                                                )
                                                .child(
                                                    div()
                                                        .flex()
                                                        .gap(px(8.))
                                                        .child(
                                                            Button::new("auth-copy-code")
                                                                .secondary()
                                                                .flex_1()
                                                                .icon(if copied {
                                                                    IconName::Check
                                                                } else {
                                                                    IconName::Copy
                                                                })
                                                                .label(if copied {
                                                                    "Copied"
                                                                } else {
                                                                    "Copy Code"
                                                                })
                                                                .on_click(move |_, _, cx| {
                                                                    cx.write_to_clipboard(
                                                                        ClipboardItem::new_string(
                                                                            copy_code.clone(),
                                                                        ),
                                                                    );
                                                                    copy_ent.update(cx, |v, cx| {
                                                                        v.copied = true;
                                                                        cx.notify();
                                                                    });
                                                                }),
                                                        )
                                                        .child(
                                                            Button::new("auth-cancel-verify")
                                                                .ghost()
                                                                .label("Back")
                                                                .on_click(move |_, _, cx| {
                                                                    back_ent.update(cx, |v, cx| {
                                                                        v.cancel_or_back(cx);
                                                                    });
                                                                }),
                                                        ),
                                                ),
                                        )
                                }
                            }),
                    )
                    // 3. Subtle federation footer
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .child(icon(IconName::Shield, 13., tokens.fg_soft))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(tokens.fg_soft)
                                    .child("XMPP-native federation via XEP-0156 & RFC 8628"),
                            ),
                    ),
            )
    }
}
