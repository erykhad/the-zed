use std::path::Path;

use askpass::AskPassDelegate;
use editor::Editor;
use git_ui_core::askpass_modal::AskPassModal;
use github::{NewPullRequest, PullRequest, PullRequestDefaults, PullRequestStore};
use gpui::{DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, Task, WeakEntity};
use notifications::status_toast::StatusToast;
use project::git_store::Repository;
use ui::{
    Checkbox, ContextMenu, DropdownMenu, DropdownStyle, Modal, ModalFooter, ModalHeader, Section,
    ToggleState, prelude::*,
};
use ui_input::InputField;
use url::Url;
use util::ResultExt as _;
use workspace::{ModalView, Workspace};

use crate::git_panel::GitPanel;

/// Opens the Create PR dialog for the active repository. Returns `false`
/// when the repository isn't on GitHub, so the caller can open the browser.
pub(crate) fn toggle_for_active_repository(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) -> bool {
    let Some(repository) = workspace.project().read(cx).active_repository(cx) else {
        return false;
    };
    toggle(workspace, repository, window, cx)
}

/// Opens the Create PR dialog for the repository that contains `folder`,
/// such as a Thread's folder from the sidebar.
pub(crate) fn toggle_for_folder(
    workspace: &mut Workspace,
    folder: &Path,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let Some(repository) =
        PullRequestStore::global(cx).and_then(|store| store.read(cx).repository_for_path(folder))
    else {
        return;
    };
    toggle(workspace, repository, window, cx);
}

fn toggle(
    workspace: &mut Workspace,
    repository: Entity<Repository>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) -> bool {
    let Some(store) = PullRequestStore::global(cx) else {
        return false;
    };
    if !store.read(cx).creates_pull_requests_for(&repository, cx) {
        return false;
    }
    let mut repositories = workspace
        .project()
        .read(cx)
        .git_store()
        .read(cx)
        .repositories()
        .values()
        .cloned()
        .collect::<Vec<_>>();
    if !repositories.contains(&repository) {
        repositories = vec![repository.clone()];
    }
    repositories.sort_by_key(|repository| repository.read(cx).display_name());
    let workspace_handle = cx.weak_entity();
    workspace.toggle_modal(window, cx, |window, cx| {
        CreatePullRequestModal::new(
            workspace_handle,
            store,
            repositories,
            repository,
            window,
            cx,
        )
    });
    true
}

enum Defaults {
    Loading { _task: Task<()> },
    Loaded(PullRequestDefaults),
    Failed(SharedString),
}

/// Opens a GitHub pull request for a repository's checked-out branch.
pub(crate) struct CreatePullRequestModal {
    workspace: WeakEntity<Workspace>,
    store: Entity<PullRequestStore>,
    repositories: Vec<Entity<Repository>>,
    repository: Entity<Repository>,
    defaults: Defaults,
    target_index: usize,
    base_input: Entity<InputField>,
    title_input: Entity<InputField>,
    body_editor: Entity<Editor>,
    draft: bool,
    error: Option<SharedString>,
    is_creating: bool,
}

impl EventEmitter<DismissEvent> for CreatePullRequestModal {}

impl ModalView for CreatePullRequestModal {}

impl Focusable for CreatePullRequestModal {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.title_input.focus_handle(cx)
    }
}

impl CreatePullRequestModal {
    fn new(
        workspace: WeakEntity<Workspace>,
        store: Entity<PullRequestStore>,
        repositories: Vec<Entity<Repository>>,
        repository: Entity<Repository>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let title_input = cx.new(|cx| {
            InputField::new(window, cx, "Title")
                .label("Title")
                .tab_index(0)
        });
        let body_editor = cx.new(|cx| {
            let mut editor = Editor::auto_height(8, 16, window, cx);
            editor.set_placeholder_text("Description", window, cx);
            editor.set_show_gutter(false, cx);
            editor
        });
        let base_input = cx.new(|cx| {
            InputField::new(window, cx, "main")
                .label("Base")
                .tab_index(2)
        });
        let mut this = Self {
            workspace,
            store,
            repositories,
            repository,
            defaults: Defaults::Failed(SharedString::default()),
            target_index: 0,
            base_input,
            title_input,
            body_editor,
            draft: false,
            error: None,
            is_creating: false,
        };
        this.load_defaults(window, cx);
        this
    }

    fn load_defaults(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let task = self.store.update(cx, |store, cx| {
            store.pull_request_defaults(&self.repository, cx)
        });
        self.target_index = 0;
        self.error = None;
        let task = cx.spawn_in(window, async move |this, cx| {
            let defaults = task.await;
            this.update_in(cx, |this, window, cx| {
                match defaults {
                    Ok(defaults) => {
                        if let Some(template) = &defaults.template
                            && this.body_editor.read(cx).text(cx).trim().is_empty()
                        {
                            let template = template.clone();
                            this.body_editor
                                .update(cx, |editor, cx| editor.set_text(template, window, cx));
                        }
                        this.defaults = Defaults::Loaded(defaults);
                        this.reset_base(window, cx);
                    }
                    Err(error) => this.defaults = Defaults::Failed(format!("{error:#}").into()),
                }
                cx.notify();
            })
            .ok();
        });
        self.defaults = Defaults::Loading { _task: task };
        cx.notify();
    }

    fn reset_base(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let default_branch = self
            .target()
            .and_then(|target| target.default_branch.clone())
            .unwrap_or_default();
        self.base_input
            .update(cx, |input, cx| input.set_text(&default_branch, window, cx));
    }

    fn target(&self) -> Option<&github::PullRequestTarget> {
        match &self.defaults {
            Defaults::Loaded(defaults) => defaults.targets.get(self.target_index),
            Defaults::Loading { .. } | Defaults::Failed(_) => None,
        }
    }

    fn select_repository(
        &mut self,
        repository: Entity<Repository>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if repository == self.repository {
            return;
        }
        self.repository = repository;
        self.body_editor
            .update(cx, |editor, cx| editor.set_text("", window, cx));
        self.load_defaults(window, cx);
    }

    fn select_target(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.target_index = index;
        self.reset_base(window, cx);
        cx.notify();
    }

    fn new_pull_request(&self, cx: &App) -> Option<NewPullRequest> {
        let target = self.target()?;
        Some(NewPullRequest {
            target: target.repository.clone(),
            head: target.head.clone(),
            base: self.base_input.read(cx).text(cx).trim().to_string().into(),
            title: self.title_input.read(cx).text(cx).trim().to_string(),
            body: self.body_editor.read(cx).text(cx),
            draft: self.draft,
        })
    }

    fn confirm(&mut self, _: &menu::Confirm, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_creating {
            return;
        }
        let Some(request) = self.new_pull_request(cx) else {
            return;
        };
        let askpass = askpass_delegate(self.workspace.clone(), window, cx);
        let task = self.store.update(cx, |store, cx| {
            store.create_pull_request(&self.repository, request, askpass, cx)
        });
        self.is_creating = true;
        self.error = None;
        cx.notify();

        // Detached, because a password prompt during the push replaces this
        // dialog, and the pull request should still be created.
        let workspace = self.workspace.clone();
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let shown_in_dialog = this
                .update(cx, |this, cx| {
                    this.is_creating = false;
                    match &result {
                        Ok(_) => cx.emit(DismissEvent),
                        Err(error) => this.error = Some(error.to_string().into()),
                    }
                    cx.notify();
                })
                .is_ok();
            workspace
                .update(cx, |workspace, cx| match result {
                    Ok(pull_request) => show_created_toast(workspace, &pull_request, cx),
                    Err(error) if !shown_in_dialog => {
                        show_failed_toast(workspace, error.to_string(), cx)
                    }
                    Err(_) => {}
                })
                .ok();
        })
        .detach();
    }

    fn open_in_browser(&mut self, cx: &mut Context<Self>) {
        let url = match self.new_pull_request(cx) {
            Some(request) => compare_url(&request),
            None => GitPanel::repository_create_pull_request_url(&self.repository, cx).log_err(),
        };
        if let Some(url) = url {
            cx.open_url(url.as_str());
            cx.emit(DismissEvent);
        }
    }

    /// Closes the dialog and puts a prompt into a Thread's message editor
    /// asking its agent to write the title and description and open the
    /// pull request with `gh`.
    fn write_description_with_agent(
        &mut self,
        new_thread: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(request) = self.new_pull_request(cx) else {
            return;
        };
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let Some(hand_off) =
            self.store
                .read(cx)
                .write_description_hand_off(&self.repository, &request, cx)
        else {
            return;
        };
        cx.emit(DismissEvent);
        window.defer(cx, move |window, cx| {
            if new_thread {
                crate::hand_off::deliver_to_new_thread(workspace, hand_off, window, cx);
            } else {
                crate::hand_off::deliver(workspace, hand_off, None, window, cx);
            }
        });
    }

    fn cancel(&mut self, _: &menu::Cancel, _window: &mut Window, cx: &mut Context<Self>) {
        cx.emit(DismissEvent);
    }

    fn render_repository_picker(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let this = cx.weak_entity();
        let repositories = self.repositories.clone();
        DropdownMenu::new(
            "create-pull-request-repository",
            self.repository.read(cx).display_name(),
            ContextMenu::build(window, cx, move |mut menu, _, cx| {
                for repository in repositories {
                    let this = this.clone();
                    let label = repository.read(cx).display_name();
                    menu = menu.entry(label, None, move |window, cx| {
                        this.update(cx, |this, cx| {
                            this.select_repository(repository.clone(), window, cx)
                        })
                        .ok();
                    });
                }
                menu
            }),
        )
        .style(DropdownStyle::Outlined)
        .full_width(true)
        .into_any_element()
    }

    fn render_target_picker(
        &self,
        defaults: &PullRequestDefaults,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let label = |target: &github::PullRequestTarget| {
            let name = format!("{}/{}", target.repository.owner, target.repository.name);
            if target.is_fork_parent {
                SharedString::from(format!("{name} (fork parent)"))
            } else {
                SharedString::from(name)
            }
        };
        let labels = defaults.targets.iter().map(label).collect::<Vec<_>>();
        let selected = labels.get(self.target_index).cloned().unwrap_or_default();
        let this = cx.weak_entity();
        DropdownMenu::new(
            "create-pull-request-target",
            selected,
            ContextMenu::build(window, cx, move |mut menu, _, _| {
                for (index, label) in labels.into_iter().enumerate() {
                    let this = this.clone();
                    menu = menu.entry(label, None, move |window, cx| {
                        this.update(cx, |this, cx| this.select_target(index, window, cx))
                            .ok();
                    });
                }
                menu
            }),
        )
        .style(DropdownStyle::Outlined)
        .full_width(true)
        .into_any_element()
    }
}

fn labeled(label: &'static str, child: impl IntoElement) -> impl IntoElement {
    v_flex()
        .gap_1()
        .child(Label::new(label).size(LabelSize::Small))
        .child(child)
}

impl Render for CreatePullRequestModal {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let repository_picker =
            (self.repositories.len() > 1).then(|| self.render_repository_picker(window, cx));
        let (status, target_picker, push_note) = match &self.defaults {
            Defaults::Loading { .. } => (
                Some(Label::new("Reading the repository on GitHub…").color(Color::Muted)),
                None,
                None,
            ),
            Defaults::Failed(error) => (
                Some(Label::new(error.clone()).color(Color::Error)),
                None,
                None,
            ),
            Defaults::Loaded(defaults) => {
                let push_note = defaults.needs_push.then(|| {
                    Label::new(format!(
                        "Create pushes {} first, because it has no upstream.",
                        defaults.branch
                    ))
                    .size(LabelSize::Small)
                    .color(Color::Muted)
                });
                (
                    None,
                    Some(self.render_target_picker(&defaults.clone(), window, cx)),
                    push_note,
                )
            }
        };
        let can_create = self.target().is_some() && !self.is_creating;
        let body_border = cx.theme().colors().border_variant;

        v_flex()
            .key_context("CreatePullRequestModal")
            .on_action(cx.listener(Self::confirm))
            .on_action(cx.listener(Self::cancel))
            .elevation_3(cx)
            .w(rems(36.))
            .child(
                Modal::new("create-pull-request", None)
                    .header(
                        ModalHeader::new()
                            .headline("Create Pull Request")
                            .show_dismiss_button(true),
                    )
                    .section(
                        Section::new().child(
                            v_flex()
                                .gap_2()
                                .when_some(repository_picker, |this, picker| {
                                    this.child(labeled("Repository", picker))
                                })
                                .when_some(target_picker, |this, picker| {
                                    this.child(labeled("Target Repository", picker))
                                })
                                .children(status.map(|label| label.size(LabelSize::Small)))
                                .child(self.base_input.clone())
                                .child(self.title_input.clone())
                                .child(labeled(
                                    "Description",
                                    div()
                                        .p_1()
                                        .border_1()
                                        .border_color(body_border)
                                        .rounded_sm()
                                        .child(self.body_editor.clone()),
                                ))
                                .child(
                                    Checkbox::new(
                                        "create-pull-request-draft",
                                        ToggleState::from(self.draft),
                                    )
                                    .label("Draft")
                                    .on_click(cx.listener(
                                        |this, state: &ToggleState, _, cx| {
                                            this.draft = state.selected();
                                            cx.notify();
                                        },
                                    )),
                                )
                                .children(push_note)
                                .when_some(self.error.clone(), |this, error| {
                                    this.child(
                                        Label::new(error)
                                            .size(LabelSize::Small)
                                            .color(Color::Error),
                                    )
                                }),
                        ),
                    )
                    .footer(
                        ModalFooter::new()
                            .start_slot(
                                h_flex()
                                    .gap_1()
                                    .child(
                                        Button::new(
                                            "create-pull-request-browser",
                                            "Open in Browser",
                                        )
                                        .end_icon(
                                            Icon::new(IconName::ArrowUpRight)
                                                .size(IconSize::XSmall)
                                                .color(Color::Muted),
                                        )
                                        .on_click(
                                            cx.listener(|this, _, _, cx| this.open_in_browser(cx)),
                                        ),
                                    )
                                    .child(crate::hand_off::render_hand_off_button(
                                        "create-pull-request-agent",
                                        "Write Description with Agent",
                                        self.target().is_none() || self.is_creating,
                                        {
                                            let this = cx.weak_entity();
                                            move |new_thread, window, cx| {
                                                this.update(cx, |this, cx| {
                                                    this.write_description_with_agent(
                                                        new_thread, window, cx,
                                                    )
                                                })
                                                .ok();
                                            }
                                        },
                                    )),
                            )
                            .end_slot(
                                Button::new(
                                    "create-pull-request-confirm",
                                    if self.is_creating {
                                        "Creating…"
                                    } else {
                                        "Create"
                                    },
                                )
                                .style(ButtonStyle::Filled)
                                .disabled(!can_create)
                                .on_click(cx.listener(
                                    |this, _, window, cx| this.confirm(&menu::Confirm, window, cx),
                                )),
                            ),
                    ),
            )
    }
}

/// GitHub's own form for the same pull request, prefilled with the title and description.
fn compare_url(request: &NewPullRequest) -> Option<Url> {
    let target = &request.target;
    let mut url = Url::parse(&format!("https://{}", target.host)).log_err()?;
    url.path_segments_mut()
        .ok()?
        .extend([target.owner.as_ref(), target.name.as_ref(), "compare"])
        .push(&format!("{}...{}", request.base, request.head));
    {
        let mut query = url.query_pairs_mut();
        query.append_pair("expand", "1");
        if !request.title.is_empty() {
            query.append_pair("title", &request.title);
        }
        if !request.body.trim().is_empty() {
            query.append_pair("body", &request.body);
        }
        if request.draft {
            query.append_pair("draft", "1");
        }
    }
    Some(url)
}

fn show_created_toast(
    workspace: &mut Workspace,
    pull_request: &PullRequest,
    cx: &mut Context<Workspace>,
) {
    let message = format!(
        "Created {}/{}#{}",
        pull_request.key.repository.owner,
        pull_request.key.repository.name,
        pull_request.key.number
    );
    let url = pull_request.url.clone();
    let toast = StatusToast::new(message, cx, move |this, _| {
        this.icon(
            Icon::new(IconName::PullRequest)
                .size(IconSize::Small)
                .color(Color::Muted),
        )
        .action("Open on GitHub", move |_, cx| cx.open_url(&url))
        .dismiss_button(true)
    });
    workspace.toggle_status_toast(toast, cx);
}

fn show_failed_toast(workspace: &mut Workspace, message: String, cx: &mut Context<Workspace>) {
    let toast = StatusToast::new(message, cx, |this, _| {
        this.icon(
            Icon::new(IconName::XCircle)
                .size(IconSize::Small)
                .color(Color::Error),
        )
        .dismiss_button(true)
    });
    workspace.toggle_status_toast(toast, cx);
}

/// Asks for a password in a modal when the push needs one.
fn askpass_delegate(
    workspace: WeakEntity<Workspace>,
    window: &mut Window,
    cx: &mut Context<CreatePullRequestModal>,
) -> AskPassDelegate {
    let window = window.window_handle();
    AskPassDelegate::new_with_cancellation(
        &mut cx.to_async(),
        move |prompt, tx, cancellation, cx| {
            window
                .update(cx, |_, window, cx| {
                    workspace.update(cx, |workspace, cx| {
                        workspace.toggle_modal(window, cx, |window, cx| {
                            AskPassModal::new(
                                "git push".into(),
                                prompt.into(),
                                tx,
                                cancellation,
                                window,
                                cx,
                            )
                        });
                    })
                })
                .ok();
        },
    )
}
