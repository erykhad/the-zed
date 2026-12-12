use std::sync::Arc;

use anyhow::Context as _;
use collections::{HashMap, HashSet};
use editor::{Editor, scroll::Autoscroll};
use git::repository::RepoPath;
use github::{
    Comment, DiscussionItem, PullRequest, PullRequestDiscussion, PullRequestKey, PullRequestStore,
    ReviewConversation, ReviewConversationFile,
};
use gpui::{
    AnyElement, App, Context, ElementId, Entity, EventEmitter, FocusHandle, Focusable, Render,
    SharedString, Subscription, WeakEntity, Window,
};
use language::LanguageRegistry;
use markdown::{Markdown, MarkdownElement, MarkdownFont, MarkdownStyle};
use project::git_store::Repository;
use time::OffsetDateTime;
use ui::{Checkbox, Disclosure, Headline, HeadlineSize, Tooltip, prelude::*};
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

/// How many lines of an outdated Review Conversation's diff hunk to show,
/// counted back from the line it was left on, as GitHub does.
const OUTDATED_HUNK_LINES: usize = 8;

/// A GitHub pull request in an editor tab, one per pull request. Its Summary
/// shows what GitHub reports, and links to github.com for what Zed leaves
/// there. Its Review Conversations can be replied to and resolved.
pub struct PullRequestView {
    key: PullRequestKey,
    store: Entity<PullRequestStore>,
    workspace: WeakEntity<Workspace>,
    language_registry: Arc<LanguageRegistry>,
    description: Entity<Markdown>,
    description_source: SharedString,
    /// Rendered comment bodies by comment ID, with the source they were made from.
    comment_bodies: HashMap<SharedString, (SharedString, Entity<Markdown>)>,
    /// Review Conversations shown the other way than by default: resolved
    /// and outdated ones start collapsed, the others expanded.
    toggled_conversations: HashSet<SharedString>,
    reply_editors: HashMap<SharedString, Entity<Editor>>,
    /// Review Conversations with a reply, resolve or unresolve in flight.
    pending_conversations: HashSet<SharedString>,
    conversation_errors: HashMap<SharedString, SharedString>,
    /// Review Conversations checked for "Send Selected to Agent".
    selected_conversations: HashSet<SharedString>,
    send_to_agent_error: Option<SharedString>,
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
        let workspace_handle = cx.weak_entity();
        let view = cx.new(|cx| {
            Self::new(
                key.clone(),
                store.clone(),
                workspace_handle,
                language_registry,
                cx,
            )
        });
        store.update(cx, |store, cx| store.view_pull_request(key, &view, cx));
        workspace.add_item_to_active_pane(Box::new(view), None, true, window, cx);
    }

    fn new(
        key: PullRequestKey,
        store: Entity<PullRequestStore>,
        workspace: WeakEntity<Workspace>,
        language_registry: Arc<LanguageRegistry>,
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
                Some(language_registry.clone()),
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
            this.sync_comment_bodies(cx);
            cx.notify();
        });
        let mut this = Self {
            key,
            store,
            workspace,
            language_registry,
            description,
            description_source,
            comment_bodies: HashMap::default(),
            toggled_conversations: HashSet::default(),
            reply_editors: HashMap::default(),
            pending_conversations: HashSet::default(),
            conversation_errors: HashMap::default(),
            selected_conversations: HashSet::default(),
            send_to_agent_error: None,
            focus_handle: cx.focus_handle(),
            _store_subscription: store_subscription,
        };
        this.sync_comment_bodies(cx);
        this
    }

    /// Keeps a rendered body for every comment in the discussion, and only those.
    fn sync_comment_bodies(&mut self, cx: &mut Context<Self>) {
        let Some(discussion) = self.store.read(cx).discussion(&self.key).cloned() else {
            return;
        };
        let comments = discussion
            .review_conversations
            .iter()
            .flat_map(|conversation| conversation.comments.iter())
            .chain(discussion.pr_comments.iter())
            .collect::<Vec<_>>();
        let ids = comments
            .iter()
            .map(|comment| comment.id.clone())
            .collect::<HashSet<_>>();
        self.comment_bodies.retain(|id, _| ids.contains(id));
        self.selected_conversations.retain(|id| {
            discussion
                .review_conversations
                .iter()
                .any(|conversation| conversation.id == *id)
        });
        for comment in comments {
            match self.comment_bodies.get_mut(&comment.id) {
                Some((source, _)) if *source == comment.body => {}
                Some((source, markdown)) => {
                    *source = comment.body.clone();
                    markdown.update(cx, |markdown, cx| {
                        markdown.replace(comment.body.clone(), cx)
                    });
                }
                None => {
                    let markdown = cx.new(|cx| {
                        Markdown::new(
                            comment.body.clone(),
                            Some(self.language_registry.clone()),
                            None,
                            cx,
                        )
                    });
                    self.comment_bodies
                        .insert(comment.id.clone(), (comment.body.clone(), markdown));
                }
            }
        }
    }

    fn is_expanded(&self, conversation: &ReviewConversation) -> bool {
        let expanded_by_default = !conversation.is_resolved && !conversation.is_outdated;
        expanded_by_default != self.toggled_conversations.contains(&conversation.id)
    }

    fn toggle_conversation(&mut self, id: SharedString, cx: &mut Context<Self>) {
        if !self.toggled_conversations.remove(&id) {
            self.toggled_conversations.insert(id);
        }
        cx.notify();
    }

    fn start_reply(&mut self, id: SharedString, window: &mut Window, cx: &mut Context<Self>) {
        let editor = self
            .reply_editors
            .entry(id)
            .or_insert_with(|| {
                cx.new(|cx| {
                    let mut editor = Editor::auto_height(2, 12, window, cx);
                    editor.set_placeholder_text("Reply…", window, cx);
                    editor
                })
            })
            .clone();
        window.focus(&editor.focus_handle(cx), cx);
        cx.notify();
    }

    fn cancel_reply(&mut self, id: &SharedString, cx: &mut Context<Self>) {
        self.reply_editors.remove(id);
        self.conversation_errors.remove(id);
        cx.notify();
    }

    fn send_reply(&mut self, id: SharedString, cx: &mut Context<Self>) {
        let Some(editor) = self.reply_editors.get(&id) else {
            return;
        };
        let body = editor.read(cx).text(cx);
        let task = self.store.update(cx, |store, cx| {
            store.reply_to_review_conversation(&self.key, id.clone(), body, cx)
        });
        self.finish_edit(id, task, true, cx);
    }

    fn set_resolved(&mut self, id: SharedString, resolved: bool, cx: &mut Context<Self>) {
        let task = self.store.update(cx, |store, cx| {
            store.set_review_conversation_resolved(&self.key, id.clone(), resolved, cx)
        });
        self.finish_edit(id, task, false, cx);
    }

    /// Shows the edit as pending until it finishes, then its error, if any,
    /// on the Review Conversation.
    fn finish_edit(
        &mut self,
        id: SharedString,
        task: gpui::Task<anyhow::Result<()>>,
        is_reply: bool,
        cx: &mut Context<Self>,
    ) {
        self.pending_conversations.insert(id.clone());
        self.conversation_errors.remove(&id);
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.pending_conversations.remove(&id);
                match result {
                    Ok(()) => {
                        if is_reply {
                            this.reply_editors.remove(&id);
                        }
                    }
                    Err(error) => {
                        this.conversation_errors
                            .insert(id, format!("{error:#}").into());
                    }
                }
                cx.notify();
            })
        })
        .detach_and_log_err(cx);
    }

    /// Opens the Review Conversation's file at its first line, in a
    /// repository of this workspace that the pull request belongs to.
    fn open_conversation(
        &mut self,
        conversation: &ReviewConversation,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Err(error) = self.try_open_conversation(conversation, window, cx) {
            self.conversation_errors
                .insert(conversation.id.clone(), format!("{error:#}").into());
            cx.notify();
        }
    }

    fn try_open_conversation(
        &mut self,
        conversation: &ReviewConversation,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<()> {
        let workspace = self
            .workspace
            .upgrade()
            .context("The workspace was closed.")?;
        let repository = self.workspace_repository(&workspace, cx)?;
        let repo_path = RepoPath::new(conversation.path.as_ref())?;
        let project_path = repository
            .read(cx)
            .repo_path_to_project_path(&repo_path, cx)
            .with_context(|| format!("{} isn't in this project.", conversation.path))?;
        let row = conversation
            .lines
            .as_ref()
            .map(|lines| lines.start().saturating_sub(1));
        let open = workspace.update(cx, |workspace, cx| {
            workspace.open_path(project_path, None, true, window, cx)
        });
        let conversation_id = conversation.id.clone();
        cx.spawn_in(window, async move |this, cx| {
            let item = match open.await {
                Ok(item) => item,
                Err(error) => {
                    return this.update(cx, |this, cx| {
                        this.conversation_errors
                            .insert(conversation_id, format!("{error:#}").into());
                        cx.notify();
                    });
                }
            };
            let (Some(row), Some(editor)) = (row, item.downcast::<Editor>()) else {
                return Ok(());
            };
            editor.update_in(cx, |editor, window, cx| {
                if let Some(buffer) = editor.buffer().read(cx).as_singleton() {
                    let point = buffer.read(cx).snapshot().point_from_external_input(row, 0);
                    editor.go_to_singleton_buffer_point(point, window, cx);
                    editor.request_autoscroll(Autoscroll::center(), cx);
                }
            })
        })
        .detach_and_log_err(cx);
        Ok(())
    }

    /// The repository of this workspace that the pull request belongs to.
    fn workspace_repository(
        &self,
        workspace: &Entity<Workspace>,
        cx: &App,
    ) -> anyhow::Result<Entity<Repository>> {
        let project_repositories = workspace
            .read(cx)
            .project()
            .read(cx)
            .git_store()
            .read(cx)
            .repositories()
            .values()
            .map(|repository| repository.entity_id())
            .collect::<HashSet<_>>();
        self.store
            .read(cx)
            .repositories_for(&self.key, cx)
            .into_iter()
            .find(|repository| project_repositories.contains(&repository.entity_id()))
            .with_context(|| {
                format!(
                    "No repository of {}/{} is open in this window.",
                    self.key.repository.owner, self.key.repository.name
                )
            })
    }

    /// Hands Review Conversations or PR Comments to a Linked Thread, or to a
    /// New Thread in the pull request's repository of this window.
    fn send_to_agent(
        &mut self,
        items: Vec<DiscussionItem>,
        new_thread: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let repository = self.workspace_repository(&workspace, cx);
        let fallback_folder = repository
            .as_ref()
            .ok()
            .map(|repository| repository.read(cx).work_directory_abs_path.to_path_buf());
        let hand_off =
            self.store
                .read(cx)
                .send_to_agent_hand_off(&self.key, &items, fallback_folder, cx);
        let Some(hand_off) = hand_off else {
            let error = repository
                .err()
                .map_or_else(String::new, |error| format!("{error:#}"));
            self.send_to_agent_error =
                Some(format!("{error} No Thread is linked to this pull request either.").into());
            cx.notify();
            return;
        };
        self.send_to_agent_error = None;
        cx.notify();
        // Delivering updates the workspace, which may be mid-update now.
        window.defer(cx, move |window, cx| {
            if new_thread {
                crate::hand_off::deliver_to_new_thread(workspace, hand_off, window, cx);
            } else {
                crate::hand_off::deliver(workspace, hand_off, None, window, cx);
            }
        });
    }

    fn send_selected_to_agent(
        &mut self,
        new_thread: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(discussion) = self.store.read(cx).discussion(&self.key).cloned() else {
            return;
        };
        let items = discussion
            .review_conversations_by_file()
            .into_iter()
            .flat_map(|file| file.review_conversations)
            .filter(|conversation| self.selected_conversations.contains(&conversation.id))
            .map(DiscussionItem::ReviewConversation)
            .collect::<Vec<_>>();
        if items.is_empty() {
            return;
        }
        self.selected_conversations.clear();
        self.send_to_agent(items, new_thread, window, cx);
    }

    /// A "Send to Agent" button, with New Thread in its dropdown.
    fn render_send_to_agent_button(
        id: SharedString,
        label: &'static str,
        items: Vec<DiscussionItem>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let this = cx.weak_entity();
        crate::hand_off::render_hand_off_button(id, label, false, move |new_thread, window, cx| {
            this.update(cx, |this, cx| {
                this.send_to_agent(items.clone(), new_thread, window, cx)
            })
            .ok();
        })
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

impl PullRequestView {
    fn render_section_header(title: &'static str, detail: Option<String>) -> impl IntoElement {
        h_flex()
            .gap_2()
            .pt_2()
            .child(Headline::new(title).size(HeadlineSize::Small))
            .when_some(detail, |this, detail| {
                this.child(Label::new(detail).color(Color::Muted))
            })
    }

    fn render_discussion(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let Some(discussion) = self.store.read(cx).discussion(&self.key).cloned() else {
            return v_flex()
                .gap_2()
                .child(Self::render_section_header("Review Conversations", None))
                .child(
                    Label::new("Loading Review Conversations and PR Comments…")
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
                .into_any_element();
        };
        let PullRequestDiscussion {
            review_conversations,
            pr_comments,
        } = &discussion;
        let files = discussion.review_conversations_by_file();
        let selected = self.selected_conversations.len();
        v_flex()
            .gap_2()
            .child(
                h_flex()
                    .gap_2()
                    .justify_between()
                    .child(Self::render_section_header(
                        "Review Conversations",
                        (!review_conversations.is_empty())
                            .then(|| format!("{} unresolved", discussion.unresolved_count())),
                    ))
                    .when(selected > 0, |this| {
                        let view = cx.weak_entity();
                        this.child(
                            h_flex()
                                .gap_1()
                                .child(
                                    Label::new(format!("{selected} selected"))
                                        .size(LabelSize::Small)
                                        .color(Color::Muted),
                                )
                                .child(crate::hand_off::render_hand_off_button(
                                    "send-selected-to-agent",
                                    "Send Selected to Agent",
                                    false,
                                    move |new_thread, window, cx| {
                                        view.update(cx, |this, cx| {
                                            this.send_selected_to_agent(new_thread, window, cx)
                                        })
                                        .ok();
                                    },
                                )),
                        )
                    }),
            )
            .when_some(self.send_to_agent_error.clone(), |this, error| {
                this.child(
                    h_flex()
                        .gap_1()
                        .child(
                            Icon::new(IconName::Warning)
                                .size(IconSize::Small)
                                .color(Color::Error),
                        )
                        .child(Label::new(error).size(LabelSize::Small).color(Color::Error)),
                )
            })
            .when(review_conversations.is_empty(), |this| {
                this.child(
                    Label::new("No Review Conversations.")
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
            })
            .children(
                files
                    .into_iter()
                    .map(|file| self.render_file(file, window, cx)),
            )
            .child(Self::render_section_header(
                "PR Comments",
                (!pr_comments.is_empty()).then(|| pr_comments.len().to_string()),
            ))
            .when(pr_comments.is_empty(), |this| {
                this.child(
                    Label::new("No PR Comments.")
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
            })
            .children(pr_comments.iter().map(|comment| {
                h_flex()
                    .items_start()
                    .justify_between()
                    .gap_2()
                    .border_1()
                    .border_color(cx.theme().colors().border_variant)
                    .rounded_md()
                    .p_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(self.render_comment(comment, window, cx)),
                    )
                    .child(Self::render_send_to_agent_button(
                        format!("send-pr-comment-{}", comment.id).into(),
                        "Send to Agent",
                        vec![DiscussionItem::PrComment(comment.clone())],
                        cx,
                    ))
            }))
            .into_any_element()
    }

    fn render_file(
        &self,
        file: ReviewConversationFile,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let unresolved = file.unresolved_count();
        v_flex()
            .gap_1()
            .child(
                h_flex()
                    .gap_1()
                    .child(
                        Icon::new(IconName::File)
                            .size(IconSize::Small)
                            .color(Color::Muted),
                    )
                    .child(Label::new(file.path.clone()).buffer_font(cx))
                    .when(unresolved > 0, |this| {
                        this.child(
                            Label::new(format!("{unresolved} unresolved"))
                                .size(LabelSize::Small)
                                .color(Color::Warning),
                        )
                    }),
            )
            .children(
                file.review_conversations
                    .iter()
                    .map(|conversation| self.render_conversation(conversation, window, cx)),
            )
            .into_any_element()
    }

    fn render_conversation(
        &self,
        conversation: &ReviewConversation,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = conversation.id.clone();
        let is_expanded = self.is_expanded(conversation);
        let is_pending = self.pending_conversations.contains(&id);
        let border_color = cx.theme().colors().border_variant;
        let location: SharedString = match &conversation.lines {
            Some(lines) if lines.start() == lines.end() => format!("Line {}", lines.start()),
            Some(lines) => format!("Lines {}–{}", lines.start(), lines.end()),
            None => "File".to_string(),
        }
        .into();
        let open_tooltip: SharedString = match &conversation.lines {
            Some(lines) => format!("Open {} at line {}", conversation.path, lines.start()),
            None => format!("Open {}", conversation.path),
        }
        .into();

        let header = h_flex()
            .gap_1()
            .justify_between()
            .child(
                h_flex()
                    .gap_1()
                    .child(
                        Checkbox::new(
                            element_id("select-conversation", &id),
                            self.selected_conversations.contains(&id).into(),
                        )
                        .on_click(cx.listener({
                            let id = id.clone();
                            move |this, state: &ToggleState, _, cx| {
                                if state.selected() {
                                    this.selected_conversations.insert(id.clone());
                                } else {
                                    this.selected_conversations.remove(&id);
                                }
                                cx.notify();
                            }
                        })),
                    )
                    .child(
                        Disclosure::new(element_id("toggle-conversation", &id), is_expanded)
                            .on_click(cx.listener({
                                let id = id.clone();
                                move |this, _, _, cx| this.toggle_conversation(id.clone(), cx)
                            })),
                    )
                    .child(
                        Button::new(element_id("open-conversation", &id), location)
                            .style(ButtonStyle::Transparent)
                            .size(ButtonSize::Compact)
                            .label_size(LabelSize::Small)
                            .tooltip(Tooltip::text(open_tooltip))
                            .on_click(cx.listener({
                                let conversation = conversation.clone();
                                move |this, _, window, cx| {
                                    this.open_conversation(&conversation, window, cx)
                                }
                            })),
                    )
                    .when_some(conversation.comments.first(), |this, comment| {
                        this.child(
                            Label::new(comment.author.clone())
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        )
                    })
                    .when(conversation.comments.len() > 1, |this| {
                        this.child(
                            Label::new(format!("{} comments", conversation.comments.len()))
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        )
                    })
                    .when(conversation.is_outdated, |this| {
                        this.child(
                            Label::new("Outdated")
                                .size(LabelSize::Small)
                                .color(Color::Warning),
                        )
                    })
                    .when(conversation.is_resolved, |this| {
                        this.child(
                            Label::new(match &conversation.resolved_by {
                                Some(login) => format!("Resolved by {login}"),
                                None => "Resolved".to_string(),
                            })
                            .size(LabelSize::Small)
                            .color(Color::Success),
                        )
                    }),
            )
            .child(
                h_flex()
                    .gap_1()
                    .child(Self::render_send_to_agent_button(
                        format!("send-conversation-{id}").into(),
                        "Send to Agent",
                        vec![DiscussionItem::ReviewConversation(conversation.clone())],
                        cx,
                    ))
                    .when(
                        conversation.can_reply && !self.reply_editors.contains_key(&id),
                        |this| {
                            this.child(
                                Button::new(element_id("reply", &id), "Reply")
                                    .style(ButtonStyle::Subtle)
                                    .size(ButtonSize::Compact)
                                    .label_size(LabelSize::Small)
                                    .disabled(is_pending)
                                    .on_click(cx.listener({
                                        let id = id.clone();
                                        move |this, _, window, cx| {
                                            if !this.is_expanded_id(&id, cx) {
                                                this.toggle_conversation(id.clone(), cx);
                                            }
                                            this.start_reply(id.clone(), window, cx)
                                        }
                                    })),
                            )
                        },
                    )
                    .when(
                        conversation.can_resolve || conversation.can_unresolve,
                        |this| {
                            let resolve = !conversation.is_resolved;
                            this.child(
                                Button::new(
                                    element_id("resolve", &id),
                                    if resolve { "Resolve" } else { "Unresolve" },
                                )
                                .style(ButtonStyle::Outlined)
                                .size(ButtonSize::Compact)
                                .label_size(LabelSize::Small)
                                .disabled(is_pending)
                                .on_click(cx.listener({
                                    let id = id.clone();
                                    move |this, _, _, cx| this.set_resolved(id.clone(), resolve, cx)
                                })),
                            )
                        },
                    ),
            );

        v_flex()
            .id(element_id("review-conversation", &id))
            .gap_1()
            .p_2()
            .border_1()
            .border_color(border_color)
            .rounded_md()
            .when(conversation.is_outdated, |this| this.opacity(0.6))
            .child(header)
            .when(is_expanded, |this| {
                this.when(conversation.is_outdated, |this| {
                    this.child(Self::render_hunk(&conversation.diff_hunk, cx))
                })
                .children(conversation.comments.iter().map(|comment| {
                    div()
                        .pl_2()
                        .border_l_2()
                        .border_color(border_color)
                        .child(self.render_comment(comment, window, cx))
                }))
                .when_some(
                    self.reply_editors.get(&id).cloned(),
                    |this, editor| {
                        this.child(self.render_reply_box(id.clone(), editor, is_pending, cx))
                    },
                )
            })
            .when_some(self.conversation_errors.get(&id).cloned(), |this, error| {
                this.child(
                    h_flex()
                        .gap_1()
                        .child(
                            Icon::new(IconName::Warning)
                                .size(IconSize::Small)
                                .color(Color::Error),
                        )
                        .child(Label::new(error).size(LabelSize::Small).color(Color::Error)),
                )
            })
            .into_any_element()
    }

    fn is_expanded_id(&self, id: &SharedString, cx: &App) -> bool {
        self.store
            .read(cx)
            .discussion(&self.key)
            .and_then(|discussion| {
                discussion
                    .review_conversations
                    .iter()
                    .find(|conversation| conversation.id == *id)
            })
            .is_some_and(|conversation| self.is_expanded(conversation))
    }

    fn render_reply_box(
        &self,
        id: SharedString,
        editor: Entity<Editor>,
        is_pending: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        v_flex()
            .gap_1()
            .child(
                div()
                    .p_1()
                    .border_1()
                    .border_color(cx.theme().colors().border)
                    .rounded_sm()
                    .child(editor),
            )
            .child(
                h_flex()
                    .gap_1()
                    .justify_end()
                    .child(
                        Button::new(element_id("cancel-reply", &id), "Cancel")
                            .style(ButtonStyle::Subtle)
                            .size(ButtonSize::Compact)
                            .label_size(LabelSize::Small)
                            .on_click(cx.listener({
                                let id = id.clone();
                                move |this, _, _, cx| this.cancel_reply(&id, cx)
                            })),
                    )
                    .child(
                        Button::new(element_id("send-reply", &id), "Reply")
                            .style(ButtonStyle::Filled)
                            .size(ButtonSize::Compact)
                            .label_size(LabelSize::Small)
                            .disabled(is_pending)
                            .on_click(
                                cx.listener(move |this, _, _, cx| this.send_reply(id.clone(), cx)),
                            ),
                    ),
            )
    }

    /// The end of the diff hunk an outdated Review Conversation was left on.
    fn render_hunk(hunk: &SharedString, cx: &App) -> impl IntoElement {
        let colors = cx.theme().colors();
        let lines = hunk.lines().collect::<Vec<_>>();
        let start = lines.len().saturating_sub(OUTDATED_HUNK_LINES);
        v_flex()
            .p_1()
            .rounded_sm()
            .bg(colors.editor_background)
            .border_1()
            .border_color(colors.border_variant)
            .children(lines[start..].iter().map(|line| {
                let color = if line.starts_with('+') {
                    Color::Created
                } else if line.starts_with('-') {
                    Color::Deleted
                } else {
                    Color::Muted
                };
                Label::new(SharedString::from(line.to_string()))
                    .size(LabelSize::Small)
                    .buffer_font(cx)
                    .color(color)
            }))
    }

    fn render_comment(&self, comment: &Comment, window: &Window, cx: &App) -> impl IntoElement {
        let time = comment.created_at.and_then(|created_at| {
            let timestamp = OffsetDateTime::from_unix_timestamp(created_at.timestamp()).ok()?;
            Some(time_format::format_local_timestamp(
                timestamp,
                OffsetDateTime::now_utc(),
                time_format::TimestampFormat::Relative,
            ))
        });
        v_flex()
            .gap_0p5()
            .child(
                h_flex()
                    .gap_2()
                    .child(Label::new(comment.author.clone()).size(LabelSize::Small))
                    .when_some(time, |this, time| {
                        this.child(Label::new(time).size(LabelSize::Small).color(Color::Muted))
                    }),
            )
            .when_some(self.comment_bodies.get(&comment.id), |this, (_, body)| {
                this.child(div().text_ui(cx).child(MarkdownElement::new(
                    body.clone(),
                    MarkdownStyle::themed(MarkdownFont::Agent, window, cx),
                )))
            })
    }
}

fn element_id(name: &'static str, id: &SharedString) -> ElementId {
    ElementId::from((ElementId::from(name), id.clone()))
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
                            .children(self.render_watch(cx))
                            .children(crate::merge_pull_request_modal::render_merge_area(
                                pull_request,
                                cx,
                            ))
                            .child(Self::render_links(pull_request))
                            .child(self.render_description(window, cx))
                            .child(self.render_discussion(window, cx))
                            .child(crate::pull_request_checks::render_checks_section(
                                &self.key,
                                self.workspace.upgrade(),
                                cx,
                            )),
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

impl PullRequestView {
    /// The Watch: which Linked Thread watches the pull request, why it
    /// stopped, and buttons to turn it on in a Linked Thread or off.
    fn render_watch(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let store = self.store.read(cx);
        let linked_threads = store.linked_threads(&self.key, cx);
        let watch = store.watch_status(&self.key);
        if linked_threads.is_empty() && watch.is_none() {
            return None;
        }
        let title_of = |thread_id| {
            linked_threads
                .iter()
                .find(|linked| linked.thread_id == thread_id)
                .map(|linked| linked.title.clone())
                .unwrap_or_else(|| "another Thread".into())
        };
        let watching_thread = watch
            .as_ref()
            .filter(|watch| watch.stop_reason.is_none())
            .map(|watch| watch.thread_id);
        let mut row = h_flex().gap_2().flex_wrap().child(
            Icon::new(if watching_thread.is_some() {
                IconName::Eye
            } else {
                IconName::EyeOff
            })
            .size(IconSize::Small)
            .color(Color::Muted),
        );
        match (&watch, watching_thread) {
            (_, Some(thread_id)) => {
                row = row
                    .child(
                        Label::new(format!("Watching in {}", title_of(thread_id)))
                            .size(LabelSize::Small),
                    )
                    .child(
                        Button::new("stop-watching", "Stop Watching")
                            .label_size(LabelSize::Small)
                            .on_click(cx.listener(|this, _, _, cx| {
                                let key = this.key.clone();
                                this.store
                                    .update(cx, |store, cx| store.stop_watching(&key, cx));
                            })),
                    )
                    .child(
                        Checkbox::new(
                            "wake-on-failed-checks",
                            watch
                                .as_ref()
                                .is_some_and(|watch| watch.wakes_on_failed_checks)
                                .into(),
                        )
                        .label("Also wake on failed checks")
                        .label_size(LabelSize::Small)
                        .on_click(cx.listener(
                            |this, state: &ToggleState, window, cx| {
                                this.set_wake_on_failed_checks(state.selected(), window, cx)
                            },
                        )),
                    );
            }
            (Some(watch), None) => {
                if let Some(reason) = watch.stop_reason {
                    row = row.child(
                        Label::new(reason.description())
                            .size(LabelSize::Small)
                            .color(Color::Warning),
                    );
                }
            }
            (None, None) => {
                row = row.child(
                    Label::new("Not watched")
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                );
            }
        }
        if watching_thread.is_none() {
            let single = linked_threads.len() == 1;
            for (index, linked) in linked_threads.iter().enumerate() {
                let label = if single {
                    "Watch PR".to_string()
                } else {
                    format!("Watch in {}", linked.title)
                };
                let thread_id = linked.thread_id;
                row = row.child(
                    Button::new(("watch-pull-request", index), label)
                        .label_size(LabelSize::Small)
                        .tooltip(Tooltip::text(
                            "Send the Thread's agent new review comments automatically",
                        ))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.start_watch(thread_id, window, cx)
                        })),
                );
            }
        }
        Some(row.into_any_element())
    }

    fn set_wake_on_failed_checks(
        &mut self,
        wake: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let changed = self.store.update(cx, |store, cx| {
            store.set_wake_on_failed_checks(&self.key, wake, cx)
        });
        let workspace = self.workspace.clone();
        cx.spawn_in(window, async move |_, cx| {
            if let Err(error) = changed.await {
                workspace.update(cx, |workspace, cx| workspace.show_error(error, cx))?;
            }
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    fn start_watch(
        &mut self,
        thread_id: agent_ui::ThreadId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let started = self.store.update(cx, |store, cx| {
            store.watch_pull_request(thread_id, &self.key, cx)
        });
        let workspace = self.workspace.clone();
        cx.spawn_in(window, async move |_, cx| {
            let started = started.await;
            workspace.update(cx, |workspace, cx| match started {
                Ok(started) => {
                    if let Some(notice) = started.notice() {
                        struct WatchMovedToast;
                        workspace.show_toast(
                            workspace::Toast::new(
                                workspace::notifications::NotificationId::unique::<WatchMovedToast>(
                                ),
                                notice,
                            )
                            .autohide(),
                            cx,
                        );
                    }
                }
                Err(error) => workspace.show_error(error, cx),
            })
        })
        .detach_and_log_err(cx);
    }
}
