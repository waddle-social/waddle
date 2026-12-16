//! Community Feed (XEP-0472) & Stories (XEP-0501 / XEP-0470):
//! story rail, 6-second auto-advancing Story Viewer with pause/nav/read/react,
//! story composer, and social feed post composer + stream.

use std::sync::Arc;
use std::time::Duration;

use gpui_kit::{
    assets::IconName,
    component::{
        button::{Button, ButtonVariants},
        input::{Input, InputState},
        label::Label,
        scroll::ScrollableElement,
        Sizable, Size, StyledExt,
    },
    div, img,
    prelude::{FluentBuilder, ParentElement, Styled},
    px, AnyElement, AppContext, Context, Entity, ImageSource, InteractiveElement, IntoElement,
    ObjectFit, Role, StatefulInteractiveElement, StyledImage, Task, TestSupportExt, Window,
};
use waddle_xmpp_client_ffi::{WaddleFeedPost, WaddleStoryPost, WaddleStoryRead};

use crate::core::accounts::AccountKey;
use crate::core::runtime;
use crate::core::session::community::feed_source_label;
use crate::core::session::presence::display_name_for_jid;
use crate::platform::portals;
use crate::theme::polar_tokens;
use crate::ui::app::{AppModel, MediaCacheEntry, MediaFetchRequest};
use crate::ui::brand::{avatar_circle, empty_state, icon, section_header, spot_empty_image};

const STORY_ADVANCE_DURATION: Duration = Duration::from_secs(6);

pub struct FeedView {
    app: Entity<AppModel>,
    post_input: Entity<InputState>,
    story_caption_input: Entity<InputState>,
    story_url_input: Entity<InputState>,
    active_viewer: Option<(String, usize)>,
    viewer_paused: bool,
    loaded_for: Option<AccountKey>,
    status: Option<String>,
    _story_timer: Option<Task<()>>,
}

impl FeedView {
    pub fn new(app: Entity<AppModel>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self {
            app,
            post_input: cx
                .new(|cx| InputState::new(window, cx).placeholder("Share a community update…")),
            story_caption_input: cx
                .new(|cx| InputState::new(window, cx).placeholder("Story caption (optional)")),
            story_url_input: cx
                .new(|cx| InputState::new(window, cx).placeholder("Story image URL (https://…)")),
            active_viewer: None,
            viewer_paused: false,
            loaded_for: None,
            status: None,
            _story_timer: None,
        }
    }

    pub fn refresh_feed_and_stories(&mut self, cx: &mut Context<Self>) {
        let (origin_key, client_opt, community_jid, authors, own_jid) = {
            let m = self.app.read(cx);
            let Some(acc) = m.coordinator.active() else {
                return;
            };
            let community = acc.services.as_ref().and_then(|s| s.community.clone());
            let mut authors: Vec<String> = acc.roster.iter().map(|r| r.jid.clone()).collect();
            let own = acc.own_bare_jid().to_string();
            if !authors.iter().any(|a| a.eq_ignore_ascii_case(&own)) {
                authors.push(own.clone());
            }
            (
                acc.key.clone(),
                acc.session.as_ref().map(|s| Arc::clone(&s.client)),
                community,
                authors,
                own,
            )
        };
        self.loaded_for = Some(origin_key.clone());
        let Some(client) = client_opt else {
            return;
        };
        let app_h = self.app.clone();
        let (tx, rx) = async_channel::bounded(1);
        runtime::spawn(async move {
            let feed = match community_jid {
                Some(cjid) => client
                    .fetch_feed(cjid, Some(30))
                    .await
                    .ok()
                    .unwrap_or_default(),
                None => Vec::new(),
            };
            let mut all_stories = Vec::new();
            for author in authors.into_iter().take(16) {
                if let Ok(list) = client.fetch_stories(author, Some(10)).await {
                    all_stories.extend(list);
                }
            }
            let reads = client.fetch_story_reads().await.ok().unwrap_or_default();
            let _ = tx.send((feed, all_stories, reads)).await;
        });

        cx.spawn(async move |_, cx| {
            if let Ok((feed, stories, reads)) = rx.recv().await {
                app_h.update(cx, |app, cx| {
                    if let Some(acc) = app.coordinator.accounts.get_mut(&origin_key) {
                        acc.feed_stories.posts = feed;
                        acc.feed_stories.last_fetched_ms =
                            Some(chrono::Utc::now().timestamp_millis());
                        acc.feed_stories
                            .merge_seen(reads.into_iter().map(|r| r.story_id));
                        let now_ms = chrono::Utc::now().timestamp_millis();
                        acc.feed_stories.rebuild_buckets(stories, &own_jid, now_ms);
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn publish_feed_post(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let body = self.post_input.read(cx).value().trim().to_owned();
        if body.is_empty() {
            return;
        }
        let (origin_key, client_opt, community_jid) = {
            let m = self.app.read(cx);
            let Some(acc) = m.coordinator.active() else {
                return;
            };
            (
                acc.key.clone(),
                acc.session.as_ref().map(|s| Arc::clone(&s.client)),
                acc.services.as_ref().and_then(|s| s.community.clone()),
            )
        };
        let (Some(client), Some(cjid)) = (client_opt, community_jid) else {
            self.status = Some("Community feed service unavailable.".into());
            cx.notify();
            return;
        };
        let (tx, rx) = async_channel::bounded(1);
        runtime::spawn(async move {
            let res = client
                .publish_feed_post(
                    cjid,
                    WaddleFeedPost {
                        title: None,
                        body,
                        link: None,
                    },
                )
                .await;
            let _ = tx.send(res).await;
        });

        let app_h = self.app.clone();
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(res) = rx.recv().await {
                let _ = this.update_in(cx, |this, window, cx| {
                    match res {
                        Ok(entry) => {
                            this.post_input
                                .update(cx, |s, cx| s.set_value("", window, cx));
                            app_h.update(cx, |app, cx| {
                                if let Some(acc) = app.coordinator.accounts.get_mut(&origin_key) {
                                    acc.feed_stories.posts.insert(0, entry);
                                }
                                cx.notify();
                            });
                        }
                        Err(e) => this.status = Some(format!("Post failed: {e}")),
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn publish_story(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let media_url = self.story_url_input.read(cx).value().trim().to_owned();
        let caption = self.story_caption_input.read(cx).value().trim().to_owned();
        if media_url.is_empty() {
            self.status = Some("Enter a story image URL.".into());
            cx.notify();
            return;
        }
        let client_opt = self
            .app
            .read(cx)
            .coordinator
            .active()
            .and_then(|a| a.session.as_ref())
            .map(|s| Arc::clone(&s.client));
        let Some(client) = client_opt else {
            return;
        };
        let (tx, rx) = async_channel::bounded(1);
        runtime::spawn(async move {
            let res = client
                .publish_story(WaddleStoryPost {
                    body: (!caption.is_empty()).then_some(caption),
                    media_url,
                    media_type: Some("image/png".into()),
                    expiry_hours: Some(24),
                })
                .await;
            let _ = tx.send(res).await;
        });

        cx.spawn_in(window, async move |this, cx| {
            if let Ok(res) = rx.recv().await {
                let _ = this.update_in(cx, |this, window, cx| {
                    match res {
                        Ok(_) => {
                            this.story_url_input
                                .update(cx, |s, cx| s.set_value("", window, cx));
                            this.story_caption_input
                                .update(cx, |s, cx| s.set_value("", window, cx));
                            this.status = Some("Story published.".into());
                            this.refresh_feed_and_stories(cx);
                        }
                        Err(e) => this.status = Some(format!("Story publish failed: {e}")),
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn open_story_bucket(&mut self, author: String, cx: &mut Context<Self>) {
        self.active_viewer = Some((author, 0));
        self.viewer_paused = false;
        self.mark_active_story_seen(cx);
        self.schedule_story_advance(cx);
        cx.notify();
    }

    fn mark_active_story_seen(&mut self, cx: &mut Context<Self>) {
        let Some((author, idx)) = self.active_viewer.clone() else {
            return;
        };
        self.app.update(cx, |app, _| {
            if let Some(acc) = app.coordinator.active_mut() {
                if let Some(bucket) = acc.feed_stories.buckets.iter().find(|b| b.author == author) {
                    if let Some(story) = bucket.stories.get(idx) {
                        let story_id = story.id.clone();
                        if acc.feed_stories.merge_seen([story_id]) {
                            if let Some(s) = &acc.session {
                                let cli = Arc::clone(&s.client);
                                let now = chrono::Utc::now().timestamp_millis();
                                let reads: Vec<WaddleStoryRead> = acc
                                    .feed_stories
                                    .seen_ids
                                    .iter()
                                    .map(|id| WaddleStoryRead {
                                        story_id: id.clone(),
                                        read_at_ms: now,
                                    })
                                    .collect();
                                runtime::spawn(async move {
                                    let _ = cli.publish_story_reads(reads).await;
                                });
                            }
                        }
                    }
                }
            }
        });
    }

    fn step_story(&mut self, delta: isize, cx: &mut Context<Self>) {
        let Some((author, idx)) = self.active_viewer.clone() else {
            return;
        };
        let len = self
            .app
            .read(cx)
            .coordinator
            .active()
            .and_then(|a| a.feed_stories.buckets.iter().find(|b| b.author == author))
            .map_or(0, |b| b.stories.len());
        if delta < 0 {
            self.active_viewer = Some((author, idx.saturating_sub(1)));
        } else if idx + 1 < len {
            self.active_viewer = Some((author, idx + 1));
        } else {
            self.active_viewer = None;
            self._story_timer = None;
            cx.notify();
            return;
        }
        self.mark_active_story_seen(cx);
        self.schedule_story_advance(cx);
        cx.notify();
    }

    fn schedule_story_advance(&mut self, cx: &mut Context<Self>) {
        let task = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(STORY_ADVANCE_DURATION).await;
            let _ = this.update(cx, |this, cx| {
                if this.active_viewer.is_some() && !this.viewer_paused {
                    this.step_story(1, cx);
                }
            });
        });
        self._story_timer = Some(task);
    }
}

impl gpui_kit::Render for FeedView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tokens = polar_tokens(cx);
        let active_viewer_ref = self.active_viewer.clone();
        let (buckets, posts, active_story_media, missing_media) = {
            let m = self.app.read(cx);
            let (buckets, posts) = if let Some(acc) = m.coordinator.active() {
                (
                    acc.feed_stories.buckets.clone(),
                    acc.feed_stories.posts.clone(),
                )
            } else {
                (Vec::new(), Vec::new())
            };
            let mut missing = Vec::new();
            let active_entry = active_viewer_ref.as_ref().and_then(|(author, idx)| {
                let story = buckets
                    .iter()
                    .find(|b| b.author == *author)
                    .and_then(|b| b.stories.get(*idx))?;
                let url = story.media_url.trim();
                if url.is_empty() {
                    return None;
                }
                let entry = m.media_cache_get(url).cloned();
                if entry.is_none() {
                    missing.push(MediaFetchRequest::RemoteUrl(url.to_owned()));
                }
                Some((url.to_owned(), entry))
            });
            (buckets, posts, active_entry, missing)
        };
        if !missing_media.is_empty() {
            let app_fetch = self.app.clone();
            window.defer(cx, move |_window, cx| {
                app_fetch.update(cx, |app, cx| {
                    app.ensure_media_requests(missing_media, cx);
                });
            });
        }

        let ent_refresh = cx.entity().clone();
        let ent_post = cx.entity().clone();
        let ent_story = cx.entity().clone();

        let mut rail = div().flex().flex_wrap().gap(px(10.));
        for (ix, bucket) in buckets.iter().enumerate() {
            let ent_b = cx.entity().clone();
            let author = bucket.author.clone();
            let short_name = if bucket.is_own {
                "Your Story".to_owned()
            } else {
                display_name_for_jid(&bucket.author)
            };
            rail = rail.child(
                div()
                    .id(("story-bucket", ix))
                    .px(px(10.))
                    .py(px(6.))
                    .rounded_full()
                    .bg(tokens.surface)
                    .border_1()
                    .border_color(if bucket.has_unseen {
                        tokens.live
                    } else {
                        tokens.border_soft
                    })
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .cursor_pointer()
                    .hover(|s| s.border_color(tokens.border))
                    .on_click(move |_, _, cx| {
                        let a = author.clone();
                        ent_b.update(cx, |v, cx| v.open_story_bucket(a, cx));
                    })
                    .child(
                        div()
                            .p(px(2.))
                            .rounded_full()
                            .border_2()
                            .border_color(if bucket.has_unseen {
                                tokens.live
                            } else {
                                tokens.border_soft
                            })
                            .child(avatar_circle(&short_name, 26., &tokens)),
                    )
                    .child(Label::new(short_name).text_xs().font_semibold())
                    .child(
                        div()
                            .px(px(6.))
                            .py(px(1.))
                            .rounded_full()
                            .bg(tokens.surface_2)
                            .text_xs()
                            .text_color(tokens.fg_muted)
                            .child(bucket.stories.len().to_string()),
                    ),
            );
        }

        let viewer_box = self.active_viewer.as_ref().and_then(|(author, idx)| {
            let bucket = buckets.iter().find(|b| b.author == *author)?;
            let story = bucket.stories.get(*idx)?.clone();
            let ent_prev = cx.entity().clone();
            let ent_pause = cx.entity().clone();
            let ent_next = cx.entity().clone();
            let ent_close = cx.entity().clone();
            let ent_react = cx.entity().clone();
            let app_r = self.app.clone();
            let paused = self.viewer_paused;
            let media_u = story.media_url.clone();
            let s_id = story.id.clone();
            let s_author = author.clone();

            Some(
                div()
                    .id("story-viewer")
                    .p(px(14.))
                    .rounded(px(10.))
                    .bg(tokens.surface_2)
                    .border_1()
                    .border_color(tokens.action)
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                Label::new(format!(
                                    "{} · {}/{}",
                                    display_name_for_jid(author),
                                    idx + 1,
                                    bucket.stories.len()
                                ))
                                .text_sm()
                                .font_bold(),
                            )
                            .child(
                                div()
                                    .flex()
                                    .gap(px(4.))
                                    .child(
                                        Button::new("sv-prev")
                                            .ghost()
                                            .with_size(Size::XSmall)
                                            .label("Prev")
                                            .on_click(move |_, _, cx| {
                                                ent_prev.update(cx, |v, cx| v.step_story(-1, cx));
                                            }),
                                    )
                                    .child(
                                        Button::new("sv-pause")
                                            .ghost()
                                            .with_size(Size::XSmall)
                                            .label(if paused { "Resume" } else { "Pause" })
                                            .on_click(move |_, _, cx| {
                                                ent_pause.update(cx, |v, cx| {
                                                    v.viewer_paused = !v.viewer_paused;
                                                    if !v.viewer_paused {
                                                        v.schedule_story_advance(cx);
                                                    }
                                                    cx.notify();
                                                });
                                            }),
                                    )
                                    .child(
                                        Button::new("sv-next")
                                            .ghost()
                                            .with_size(Size::XSmall)
                                            .label("Next")
                                            .on_click(move |_, _, cx| {
                                                ent_next.update(cx, |v, cx| v.step_story(1, cx));
                                            }),
                                    )
                                    .child(
                                        Button::new("sv-close")
                                            .ghost()
                                            .with_size(Size::XSmall)
                                            .label("Close")
                                            .on_click(move |_, _, cx| {
                                                ent_close.update(cx, |v, cx| {
                                                    v.active_viewer = None;
                                                    v._story_timer = None;
                                                    cx.notify();
                                                });
                                            }),
                                    ),
                            ),
                    )
                    .when_some(story.body.clone(), |c, b| c.child(Label::new(b).text_sm()))
                    .when_some(active_story_media.clone(), |col, (story_url, entry)| {
                        let app_lb = self.app.clone();
                        let story_title = format!("{} story", display_name_for_jid(author));
                        let media_box = match entry {
                            Some(MediaCacheEntry::Ready(image, _, _)) => div()
                                .id("story-media-stage")
                                .role(Role::Button)
                                .w_full()
                                .h(px(300.))
                                .rounded(px(14.))
                                .overflow_hidden()
                                .bg(tokens.surface)
                                .border_1()
                                .border_color(tokens.border_soft)
                                .cursor_pointer()
                                .hover(|s| s.border_color(tokens.action))
                                .on_click(move |_, _, cx| {
                                    app_lb.update(cx, |app, cx| {
                                        app.open_media_lightbox(
                                            story_url.clone(),
                                            story_title.clone(),
                                            Some(story_url.clone()),
                                            cx,
                                        );
                                    });
                                })
                                .child(
                                    img(ImageSource::Image(image))
                                        .w_full()
                                        .h_full()
                                        .object_fit(ObjectFit::Contain),
                                )
                                .into_any_element(),
                            Some(MediaCacheEntry::Failed(err)) => div()
                                .p(px(12.))
                                .rounded(px(12.))
                                .bg(tokens.surface)
                                .border_1()
                                .border_color(tokens.border_soft)
                                .flex()
                                .items_center()
                                .gap(px(8.))
                                .child(icon(IconName::Image, 15., tokens.fg_soft))
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(tokens.fg_muted)
                                        .child(format!("Story media unavailable: {err}")),
                                )
                                .into_any_element(),
                            Some(MediaCacheEntry::Loading) | None => div()
                                .w_full()
                                .h(px(180.))
                                .rounded(px(14.))
                                .bg(tokens.surface)
                                .border_1()
                                .border_color(tokens.border_soft)
                                .flex()
                                .flex_col()
                                .items_center()
                                .justify_center()
                                .gap(px(6.))
                                .child(icon(IconName::Image, 22., tokens.fg_soft))
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(tokens.fg_muted)
                                        .child("Loading story media…"),
                                )
                                .into_any_element(),
                        };
                        col.child(media_box)
                    })
                    .child(
                        div()
                            .flex()
                            .gap(px(8.))
                            .child(
                                Button::new("sv-open-media")
                                    .secondary()
                                    .with_size(Size::XSmall)
                                    .label(format!("Media: {}", story.media_url))
                                    .on_click(move |_, _, _| {
                                        let u = media_u.clone();
                                        runtime::spawn(async move {
                                            let _ = portals::open_external_url(&u).await;
                                        });
                                    }),
                            )
                            .child(
                                Button::new("sv-like")
                                    .primary()
                                    .with_size(Size::XSmall)
                                    .label("❤️ React")
                                    .on_click(move |_, _, cx| {
                                        if let Some(sess) = app_r
                                            .read(cx)
                                            .coordinator
                                            .active()
                                            .and_then(|a| a.session.as_ref())
                                        {
                                            let cli = Arc::clone(&sess.client);
                                            let a = s_author.clone();
                                            let sid = s_id.clone();
                                            runtime::spawn(async move {
                                                let _ = cli
                                                    .set_story_reactions(a, sid, vec!["❤️".into()])
                                                    .await;
                                            });
                                        }
                                        ent_react.update(cx, |v, cx| {
                                            v.status = Some("Reaction sent.".into());
                                            cx.notify();
                                        });
                                    }),
                            ),
                    ),
            )
        });

        let mut posts_col = div().flex().flex_col().gap(px(10.));
        if posts.is_empty() {
            posts_col = posts_col.child(empty_state(
                spot_empty_image(),
                "No feed posts yet",
                "Share an update or story above to get your community feed moving.",
                &tokens,
            ));
        } else {
            for (ix, post) in posts.into_iter().take(25).enumerate() {
                let author = post
                    .author
                    .as_deref()
                    .map(display_name_for_jid)
                    .unwrap_or_else(|| "Community".into());
                let kind_lbl = post.source.map(feed_source_label).unwrap_or("Post");
                posts_col = posts_col.child(
                    div()
                        .id(("feed-post", ix))
                        .p(px(14.))
                        .rounded(px(14.))
                        .bg(tokens.surface)
                        .border_1()
                        .border_color(tokens.border_soft)
                        .shadow(tokens.elev_1())
                        .flex()
                        .flex_col()
                        .gap(px(8.))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(10.))
                                .child(avatar_circle(&author, 32., &tokens))
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .child(Label::new(author).text_sm().font_bold())
                                        .child(
                                            Label::new(kind_lbl)
                                                .text_xs()
                                                .text_color(tokens.fg_soft),
                                        ),
                                ),
                        )
                        .when_some(post.title, |c, t| {
                            c.child(Label::new(t).text_sm().font_bold())
                        })
                        .child(Label::new(post.body).text_sm().text_color(tokens.fg)),
                );
            }
        }

        let active_connected = {
            let m = self.app.read(cx);
            m.coordinator
                .active()
                .filter(|a| a.session.is_some() && a.services.is_some())
                .map(|a| a.key.clone())
        };
        if let Some(key) = active_connected {
            if self.loaded_for.as_ref() != Some(&key) {
                self.refresh_feed_and_stories(cx);
            }
        } else {
            self.loaded_for = None;
        }
        let refresh_btn: AnyElement = Button::new("feed-refresh")
            .secondary()
            .with_size(Size::Small)
            .icon(IconName::RefreshCw)
            .label("Refresh")
            .on_click(move |_, _, cx| {
                ent_refresh.update(cx, |v, cx| v.refresh_feed_and_stories(cx));
            })
            .into_any_element();

        div()
            .id("feed-view")
            .role(Role::Region)
            .test_support()
            .flex_1()
            .min_h_0()
            .bg(tokens.bg)
            .flex()
            .flex_col()
            .child(section_header(
                "Feed & Stories",
                Some("24-hour community stories & XEP-0472 microblogging".into()),
                IconName::Compass,
                Some(refresh_btn),
                &tokens,
            ))
            .child(
                div()
                    .id("feed-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .p(px(20.))
                    .flex()
                    .flex_col()
                    .gap(px(14.))
                    .when(!buckets.is_empty(), |col| {
                        col.child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(8.))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(6.))
                                        .child(icon(IconName::Sparkles, 12., tokens.live_text))
                                        .child(
                                            div()
                                                .text_size(px(11.))
                                                .font_bold()
                                                .text_color(tokens.fg_soft)
                                                .child("STORIES"),
                                        ),
                                )
                                .child(rail),
                        )
                    })
                    .when_some(viewer_box, |c, v| c.child(v))
                    .child(
                        div()
                            .p(px(14.))
                            .rounded(px(16.))
                            .bg(tokens.surface)
                            .border_1()
                            .border_color(tokens.border_soft)
                            .shadow(tokens.elev_1())
                            .flex()
                            .flex_col()
                            .gap(px(10.))
                            .child(
                                div()
                                    .flex()
                                    .gap(px(8.))
                                    .child(div().flex_1().child(Input::new(&self.post_input)))
                                    .child(
                                        Button::new("feed-post-btn")
                                            .primary()
                                            .with_size(Size::Small)
                                            .icon(IconName::Send)
                                            .label("Publish Post")
                                            .on_click(move |_, window, cx| {
                                                ent_post.update(cx, |v, cx| {
                                                    v.publish_feed_post(window, cx)
                                                });
                                            }),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .gap(px(6.))
                                    .child(div().flex_1().child(Input::new(&self.story_url_input)))
                                    .child(
                                        div().flex_1().child(Input::new(&self.story_caption_input)),
                                    )
                                    .child(
                                        Button::new("story-post")
                                            .secondary()
                                            .with_size(Size::Small)
                                            .icon(IconName::Image)
                                            .label("Post Story")
                                            .on_click(move |_, window, cx| {
                                                ent_story.update(cx, |v, cx| {
                                                    v.publish_story(window, cx)
                                                });
                                            }),
                                    ),
                            ),
                    )
                    .when_some(self.status.clone(), |c, s| {
                        c.child(Label::new(s).text_xs().text_color(tokens.fg_muted))
                    })
                    .child(posts_col),
            )
    }
}
