use github::{PullRequest, PullRequestKey, PullRequestStore};
use gpui::{
    AnyElement, App, Context, Entity, EventEmitter, FocusHandle, Focusable, Render, SharedString,
    Subscription, Window,
};
use markdown::{Markdown, MarkdownElement, MarkdownFont, MarkdownStyle};
use ui::{Headline, HeadlineSize, Tooltip, prelude::*};
use workspace::{
    Workspace,
    item::{Item, ItemEvent, TabTooltipContent},
};
use zed_actions::github::OpenPullRequest;

use crate::pull_request_badge::{
    checks_style, mergeability_label, review_label, state_style, unresolved_label,
};

pub(crate) fn register(workspace: &mut Workspace) {
    workspace.register_action(|workspace, action: &OpenPullRequest, window, cx| {
        PullRequestView::open(PullRequestKey::from(action), workspace, window, cx);
    });
}

/// A GitHub pull request in an editor tab, one per pull request. Its Summary
/// shows what GitHub reports, and links to github.com for what Zed leaves there.
pub struct PullRequestView {
    key: PullRequestKey,
    store: Entity<PullRequestStore>,
    description: Entity<Markdown>,
    description_source: SharedString,
    focus_handle: FocusHandle,
    _store_subscription: Subscription,
}

impl PullRequestView {
    /// Focuses the pull request's tab, or opens one.
    pub fn open(
        key: PullRequestKey,
        workspace: &mut Workspace,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        let Some(store) = PullRequestStore::global(cx) else {
            return;
        };
        let existing = workspace
            .items_of_type::<Self>(cx)
            .find(|view| view.read(cx).key == key);
        if let Some(existing) = existing {
            workspace.activate_item(&existing, true, true, window, cx);
            return;
        }
        let language_registry = workspace.project().read(cx).languages().clone();
        let view = cx.new(|cx| Self::new(key.clone(), store.clone(), language_registry, cx));
        store.update(cx, |store, cx| store.view_pull_request(key, &view, cx));
        workspace.add_item_to_active_pane(Box::new(view), None, true, window, cx);
    }

    fn new(
        key: PullRequestKey,
        store: Entity<PullRequestStore>,
        language_registry: std::sync::Arc<language::LanguageRegistry>,
        cx: &mut Context<Self>,
    ) -> Self {
        let description_source = store
            .read(cx)
            .pull_request(&key)
            .map(|pull_request| pull_request.body)
            .unwrap_or_default();
        let description = cx.new(|cx| {
            Markdown::new(
                description_source.clone(),
                Some(language_registry),
                None,
                cx,
            )
        });
        let store_subscription = cx.observe(&store, |this, store, cx| {
            if let Some(pull_request) = store.read(cx).pull_request(&this.key)
                && pull_request.body != this.description_source
            {
                this.description_source = pull_request.body.clone();
                this.description.update(cx, |description, cx| {
                    description.replace(pull_request.body, cx)
                });
            }
            cx.notify();
        });
        Self {
            key,
            store,
            description,
            description_source,
            focus_handle: cx.focus_handle(),
            _store_subscription: store_subscription,
        }
    }

    fn pull_request(&self, cx: &App) -> Option<PullRequest> {
        self.store.read(cx).pull_request(&self.key)
    }

    fn repository_label(&self) -> SharedString {
        format!(
            "{}/{}#{}",
            self.key.repository.owner, self.key.repository.name, self.key.number
        )
        .into()
    }

    fn render_context(&self, cx: &App) -> impl IntoElement {
        let linked_threads = self.store.read(cx).linked_threads(&self.key, cx);
        h_flex()
            .gap_3()
            .flex_wrap()
            .child(
                h_flex()
                    .gap_1()
                    .child(
                        Icon::new(IconName::Github)
                            .size(IconSize::Small)
                            .color(Color::Muted),
                    )
                    .child(
                        Label::new(format!(
                            "{}/{}",
                            self.key.repository.owner, self.key.repository.name
                        ))
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                    ),
            )
            .child(
                h_flex().gap_1().child(
                    Label::new(if linked_threads.is_empty() {
                        "Not linked to a Thread".to_string()
                    } else {
                        let threads = linked_threads
                            .iter()
                            .map(|linked| match linked.folder.file_name() {
                                Some(folder) => {
                                    format!("{} ({})", linked.title, folder.to_string_lossy())
                                }
                                None => linked.title.to_string(),
                            })
                            .collect::<Vec<_>>()
                            .join(", ");
                        format!("Thread: {threads}")
                    })
                    .size(LabelSize::Small)
                    .color(Color::Muted),
                ),
            )
    }

    fn render_status(pull_request: &PullRequest) -> impl IntoElement {
        let (state_label, state_color) = state_style(pull_request.state);
        let unresolved = pull_request.unresolved_review_conversations;
        h_flex()
            .gap_3()
            .flex_wrap()
            .child(
                h_flex()
                    .gap_1()
                    .child(
                        Icon::new(IconName::PullRequest)
                            .size(IconSize::Small)
                            .color(state_color),
                    )
                    .child(Label::new(state_label).color(state_color)),
            )
            .when_some(pull_request.review_decision, |this, decision| {
                this.child(Label::new(review_label(decision)).color(Color::Muted))
            })
            .when_some(mergeability_label(pull_request), |this, label| {
                this.child(Label::new(label).color(Color::Muted))
            })
            .when_some(
                pull_request.checks.map(checks_style),
                |this, (icon, color, label)| {
                    this.child(
                        h_flex()
                            .gap_1()
                            .child(Icon::new(icon).size(IconSize::Small).color(color))
                            .child(Label::new(label).color(Color::Muted)),
                    )
                },
            )
            .child(
                h_flex()
                    .gap_1()
                    .child(Icon::new(IconName::Chat).size(IconSize::Small).color(
                        if unresolved > 0 {
                            Color::Warning
                        } else {
                            Color::Muted
                        },
                    ))
                    .child(Label::new(unresolved_label(unresolved)).color(Color::Muted)),
            )
    }

    fn render_links(pull_request: &PullRequest) -> impl IntoElement {
        let link = |id: &'static str, label: &'static str, tooltip: &'static str, url: String| {
            Button::new(id, label)
                .style(ButtonStyle::Outlined)
                .size(ButtonSize::Compact)
                .label_size(LabelSize::Small)
                .end_icon(
                    Icon::new(IconName::ArrowUpRight)
                        .size(IconSize::XSmall)
                        .color(Color::Muted),
                )
                .tooltip(Tooltip::text(tooltip))
                .on_click(move |_, _, cx| cx.open_url(&url))
        };
        let url = pull_request.url.to_string();
        h_flex()
            .gap_1()
            .flex_wrap()
            .child(link(
                "open-on-github",
                "Open on GitHub",
                "Open the pull request on GitHub",
                url.clone(),
            ))
            .child(link(
                "submit-review-on-github",
                "Submit a Review on GitHub",
                "Approve, comment or request changes in GitHub's Files Changed view",
                format!("{url}/files"),
            ))
            .child(link(
                "edit-reviewers-on-github",
                "Edit Reviewers and Labels on GitHub",
                "Reviewers, labels and assignees are edited on GitHub",
                url,
            ))
    }

    fn render_description(&self, window: &Window, cx: &App) -> AnyElement {
        let colors = cx.theme().colors();
        let body = if self.description_source.trim().is_empty() {
            div()
                .child(
                    Label::new("No description provided.")
                        .size(LabelSize::Small)
                        .color(Color::Muted)
                        .italic(),
                )
                .into_any_element()
        } else {
            div()
                .text_ui(cx)
                .child(MarkdownElement::new(
                    self.description.clone(),
                    MarkdownStyle::themed(MarkdownFont::Agent, window, cx),
                ))
                .into_any_element()
        };
        v_flex()
            .w_full()
            .border_1()
            .border_color(colors.border_variant)
            .rounded_md()
            .child(
                h_flex()
                    .px_2()
                    .py_1()
                    .gap_1()
                    .border_b_1()
                    .border_color(colors.border_variant)
                    .bg(colors.surface_background)
                    .child(
                        Icon::new(IconName::Github)
                            .size(IconSize::XSmall)
                            .color(Color::Muted),
                    )
                    .child(
                        Label::new("Description from GitHub")
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    ),
            )
            .child(div().p_3().child(body))
            .into_any_element()
    }
}

impl EventEmitter<ItemEvent> for PullRequestView {}

impl Focusable for PullRequestView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Item for PullRequestView {
    type Event = ItemEvent;

    fn tab_icon(&self, _window: &Window, _cx: &App) -> Option<Icon> {
        Some(Icon::new(IconName::PullRequest))
    }

    fn tab_content_text(&self, _detail: usize, cx: &App) -> SharedString {
        match self.pull_request(cx) {
            Some(pull_request) => format!("#{} {}", self.key.number, pull_request.title).into(),
            None => format!("#{}", self.key.number).into(),
        }
    }

    fn tab_tooltip_content(&self, cx: &App) -> Option<TabTooltipContent> {
        let title = self.pull_request(cx).map(|pull_request| pull_request.title);
        let repository = self.repository_label();
        let threads = self
            .store
            .read(cx)
            .linked_threads(&self.key, cx)
            .into_iter()
            .map(|linked| linked.title)
            .collect::<Vec<_>>();
        Some(TabTooltipContent::Custom(Box::new(Tooltip::element(
            move |_, _| {
                v_flex()
                    .when_some(title.clone(), |this, title| this.child(Label::new(title)))
                    .child(
                        Label::new(repository.clone())
                            .color(Color::Muted)
                            .size(LabelSize::Small),
                    )
                    .children(threads.iter().map(|thread| {
                        Label::new(format!("Thread: {thread}"))
                            .color(Color::Muted)
                            .size(LabelSize::Small)
                    }))
                    .into_any_element()
            },
        ))))
    }

    fn show_toolbar(&self) -> bool {
        false
    }

    fn to_item_events(event: &Self::Event, f: &mut dyn FnMut(ItemEvent)) {
        f(*event)
    }
}

impl Render for PullRequestView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let pull_request = self.pull_request(cx);
        let title: SharedString = match &pull_request {
            Some(pull_request) => pull_request.title.clone(),
            None => self.repository_label(),
        };
        v_flex()
            .id("pull-request-view")
            .key_context("PullRequestView")
            .track_focus(&self.focus_handle)
            .size_full()
            .overflow_y_scroll()
            .bg(cx.theme().colors().editor_background)
            .child(
                v_flex()
                    .w_full()
                    .max_w(rems(60.))
                    .p_4()
                    .gap_3()
                    .child(
                        v_flex()
                            .gap_1()
                            .child(
                                h_flex()
                                    .gap_2()
                                    .child(Headline::new(title).size(HeadlineSize::Medium))
                                    .child(
                                        Label::new(format!("#{}", self.key.number))
                                            .size(LabelSize::Large)
                                            .color(Color::Muted),
                                    ),
                            )
                            .child(self.render_context(cx)),
                    )
                    .map(|this| match &pull_request {
                        Some(pull_request) => this
                            .child(Self::render_status(pull_request))
                            .children(crate::merge_pull_request_modal::render_merge_area(
                                pull_request,
                                cx,
                            ))
                            .child(Self::render_links(pull_request))
                            .child(self.render_description(window, cx)),
                        None => this.child(
                            Label::new(format!(
                                "Waiting for GitHub. If this stays, check that Zed has a token \
                                 for {} that can read this repository.",
                                self.key.repository.host
                            ))
                            .color(Color::Muted),
                        ),
                    }),
            )
    }
}
