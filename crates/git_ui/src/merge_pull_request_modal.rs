use github::{
    AutoMerge, MergeAction, MergeError, MergeMethod, MergeOptions, PullRequest, PullRequestKey,
    PullRequestState, PullRequestStore, UnpushedCommits,
};
use gpui::{AnyElement, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, Task};
use ui::{Checkbox, Modal, ModalFooter, ModalHeader, Section, Tooltip, prelude::*};
use workspace::{ModalView, Workspace};

/// The Merge button of the PR tab and the git panel's PR section. With local
/// commits the pull request lacks, it says how many, and merging asks first.
pub(crate) fn render_merge_button(
    id: &'static str,
    pull_request: &PullRequest,
    unpushed: Option<&UnpushedCommits>,
) -> AnyElement {
    let label = match unpushed {
        Some(unpushed) => format!("Merge · {}", unpushed.label()),
        None => "Merge".to_string(),
    };
    let key = pull_request.key.clone();
    Button::new(id, label)
        .size(ButtonSize::Compact)
        .label_size(LabelSize::Small)
        .style(ButtonStyle::Outlined)
        .when(unpushed.is_some(), |this| {
            this.start_icon(
                Icon::new(IconName::Warning)
                    .size(IconSize::XSmall)
                    .color(Color::Warning),
            )
        })
        .when_some(
            unpushed.map(|unpushed| unpushed.branch.clone()),
            |this, branch| {
                this.tooltip(Tooltip::text(format!(
                    "{branch} has commits the pull request doesn't have"
                )))
            },
        )
        .on_click(move |_, window, cx| {
            cx.stop_propagation();
            let Some(workspace) = Workspace::for_window(window, cx) else {
                return;
            };
            let key = key.clone();
            workspace.update(cx, |workspace, cx| {
                MergePullRequestModal::toggle(key, workspace, window, cx)
            });
        })
        .into_any_element()
}

/// The PR tab's Merge area, while the pull request is open.
pub(crate) fn render_merge_area(pull_request: &PullRequest, cx: &App) -> Option<AnyElement> {
    if pull_request.state != PullRequestState::Open {
        return None;
    }
    let unpushed = PullRequestStore::global(cx)?
        .read(cx)
        .unpushed_commits(&pull_request.key);
    Some(
        h_flex()
            .gap_2()
            .child(render_merge_button(
                "pull-request-view-merge",
                pull_request,
                unpushed.as_ref(),
            ))
            .into_any_element(),
    )
}

fn merge_action(method: MergeMethod, expected_head_sha: SharedString) -> MergeAction {
    MergeAction::Merge {
        method,
        expected_head_sha,
    }
}

fn enable_auto_merge_action(method: MergeMethod, expected_head_sha: SharedString) -> MergeAction {
    MergeAction::EnableAutoMerge {
        method,
        expected_head_sha,
    }
}

enum Stage {
    Loading,
    LoadFailed(SharedString),
    Ready,
    Merged { branch_deleted: bool },
}

/// Merges a pull request with a method the repository allows, or turns
/// auto-merge on or off, then offers to delete the remote branch.
pub(crate) struct MergePullRequestModal {
    key: PullRequestKey,
    title: SharedString,
    /// The head the user saw. GitHub refuses the merge if it moved.
    expected_head_sha: SharedString,
    unpushed: Option<UnpushedCommits>,
    unpushed_confirmed: bool,
    stage: Stage,
    options: Option<MergeOptions>,
    method: Option<MergeMethod>,
    error: Option<SharedString>,
    focus_handle: FocusHandle,
    pending: Option<Task<()>>,
}

impl EventEmitter<DismissEvent> for MergePullRequestModal {}

impl ModalView for MergePullRequestModal {}

impl Focusable for MergePullRequestModal {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl MergePullRequestModal {
    pub(crate) fn toggle(
        key: PullRequestKey,
        workspace: &mut Workspace,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        let Some(store) = PullRequestStore::global(cx) else {
            return;
        };
        let Some(pull_request) = store.read(cx).pull_request(&key) else {
            return;
        };
        workspace.toggle_modal(window, cx, |_, cx| Self::new(pull_request, store, cx));
    }

    fn new(
        pull_request: PullRequest,
        store: Entity<PullRequestStore>,
        cx: &mut Context<Self>,
    ) -> Self {
        let key = pull_request.key.clone();
        let unpushed = store.read(cx).unpushed_commits(&key);
        let load = store.update(cx, |store, cx| store.merge_options(&key, cx));
        let pending = cx.spawn(async move |this, cx| {
            let options = load.await;
            this.update(cx, |this, cx| {
                this.pending = None;
                match options {
                    Ok(options) => {
                        this.method = options.default_method;
                        this.options = Some(options);
                        this.stage = Stage::Ready;
                    }
                    Err(error) => this.stage = Stage::LoadFailed(error.to_string().into()),
                }
                cx.notify();
            })
            .ok();
        });
        Self {
            key,
            title: pull_request.title,
            expected_head_sha: pull_request.head_sha,
            unpushed,
            unpushed_confirmed: false,
            stage: Stage::Loading,
            options: None,
            method: None,
            error: None,
            focus_handle: cx.focus_handle(),
            pending: Some(pending),
        }
    }

    fn run(
        &mut self,
        task: impl FnOnce(
            &mut PullRequestStore,
            &mut Context<PullRequestStore>,
        ) -> Task<Result<(), MergeError>>,
        on_success: impl FnOnce(&mut Self, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) {
        if self.pending.is_some() {
            return;
        }
        let Some(store) = PullRequestStore::global(cx) else {
            return;
        };
        let task = store.update(cx, task);
        self.error = None;
        self.pending = Some(cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.pending = None;
                match result {
                    Ok(()) => on_success(this, cx),
                    Err(error) => this.error = Some(error.to_string().into()),
                }
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    /// The action with the chosen method, when the dialog's options allow it. Paired Devices
    /// get the same check.
    fn allowed_action(
        &self,
        action: impl FnOnce(MergeMethod, SharedString) -> MergeAction,
    ) -> Option<(MergeOptions, MergeMethod)> {
        let (options, method) = (self.options.clone()?, self.method?);
        options
            .check(
                &action(method, self.expected_head_sha.clone()),
                self.unpushed.as_ref(),
                self.unpushed_confirmed,
            )
            .ok()?;
        Some((options, method))
    }

    fn merge(&mut self, cx: &mut Context<Self>) {
        let Some((_, method)) = self.allowed_action(merge_action) else {
            return;
        };
        let key = self.key.clone();
        let expected_head_sha = self.expected_head_sha.clone();
        self.run(
            move |store, cx| store.merge_pull_request(&key, method, &expected_head_sha, cx),
            |this, _| {
                this.stage = Stage::Merged {
                    branch_deleted: false,
                }
            },
            cx,
        );
    }

    fn enable_auto_merge(&mut self, cx: &mut Context<Self>) {
        let Some((options, method)) = self.allowed_action(enable_auto_merge_action) else {
            return;
        };
        let expected_head_sha = self.expected_head_sha.clone();
        self.run(
            move |store, cx| store.enable_auto_merge(&options, method, &expected_head_sha, cx),
            |_, cx| cx.emit(DismissEvent),
            cx,
        );
    }

    fn disable_auto_merge(&mut self, cx: &mut Context<Self>) {
        let Some(options) = self.options.clone() else {
            return;
        };
        self.run(
            move |store, cx| store.disable_auto_merge(&options, cx),
            |_, cx| cx.emit(DismissEvent),
            cx,
        );
    }

    fn delete_remote_branch(&mut self, cx: &mut Context<Self>) {
        let Some(options) = self.options.clone() else {
            return;
        };
        self.run(
            move |store, cx| store.delete_remote_branch(&options, cx),
            |this, _| {
                this.stage = Stage::Merged {
                    branch_deleted: true,
                }
            },
            cx,
        );
    }

    fn cancel(&mut self, _: &menu::Cancel, _window: &mut Window, cx: &mut Context<Self>) {
        cx.emit(DismissEvent);
    }

    fn confirm(&mut self, _: &menu::Confirm, _window: &mut Window, cx: &mut Context<Self>) {
        match self.stage {
            Stage::Ready => self.merge(cx),
            Stage::Merged { .. } | Stage::LoadFailed(_) => cx.emit(DismissEvent),
            Stage::Loading => {}
        }
    }

    fn render_methods(&self, options: &MergeOptions, cx: &mut Context<Self>) -> AnyElement {
        if options.allowed_methods.is_empty() {
            return Label::new("The repository allows no merge method.")
                .size(LabelSize::Small)
                .color(Color::Error)
                .into_any_element();
        }
        v_flex()
            .gap_0p5()
            .children(options.allowed_methods.iter().map(|method| {
                let method = *method;
                Button::new(
                    SharedString::from(format!("merge-method-{}", method.label())),
                    method.label(),
                )
                .full_width()
                .start_icon(
                    Icon::new(if self.method == Some(method) {
                        IconName::Check
                    } else {
                        IconName::Circle
                    })
                    .size(IconSize::Small)
                    .color(if self.method == Some(method) {
                        Color::Accent
                    } else {
                        Color::Muted
                    }),
                )
                .toggle_state(self.method == Some(method))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.method = Some(method);
                    cx.notify();
                }))
            }))
            .into_any_element()
    }

    fn render_ready(&self, options: &MergeOptions, cx: &mut Context<Self>) -> AnyElement {
        let auto_merge_label = match options.auto_merge {
            AutoMerge::Enabled { method, .. } => Some(match method {
                Some(method) => format!(
                    "Auto-merge is on: GitHub merges once the checks pass ({}).",
                    method.label().to_lowercase()
                ),
                None => "Auto-merge is on: GitHub merges once the checks pass.".to_string(),
            }),
            _ => None,
        };
        v_flex()
            .gap_2()
            .child(self.render_methods(options, cx))
            .when_some(options.blocker, |this, blocker| {
                this.child(
                    Label::new(blocker.description())
                        .size(LabelSize::Small)
                        .color(Color::Warning),
                )
            })
            .when_some(auto_merge_label, |this, label| {
                this.child(Label::new(label).size(LabelSize::Small).color(Color::Muted))
            })
            .when_some(self.unpushed.clone(), |this, unpushed| {
                this.child(
                    v_flex()
                        .gap_1()
                        .child(
                            h_flex()
                                .gap_1()
                                .child(
                                    Icon::new(IconName::Warning)
                                        .size(IconSize::Small)
                                        .color(Color::Warning),
                                )
                                .child(
                                    Label::new(format!(
                                        "{} on {}. The pull request doesn't have them.",
                                        unpushed.label(),
                                        unpushed.branch
                                    ))
                                    .size(LabelSize::Small),
                                ),
                        )
                        .child(
                            Checkbox::new("merge-unpushed-confirm", self.unpushed_confirmed.into())
                                .label("Merge without them")
                                .on_click(cx.listener(|this, state: &ToggleState, _, cx| {
                                    this.unpushed_confirmed = state.selected();
                                    cx.notify();
                                })),
                        ),
                )
            })
            .into_any_element()
    }

    fn render_merged(&self, branch_deleted: bool, options: &MergeOptions) -> AnyElement {
        let branch = options
            .head_branch
            .as_ref()
            .map(|(_, branch)| branch.clone());
        let message = match (&branch, branch_deleted, options.deletes_branch_on_merge) {
            (Some(branch), true, _) => format!("Merged. Deleted {branch} on GitHub."),
            (Some(branch), false, true) => {
                format!("Merged. GitHub deletes {branch} for this repository.")
            }
            (Some(branch), false, false) => {
                format!("Merged. Delete {branch} on GitHub too? Local branches and worktrees stay.")
            }
            (None, _, _) => "Merged.".to_string(),
        };
        Label::new(message)
            .size(LabelSize::Small)
            .into_any_element()
    }

    fn render_footer(&self, cx: &mut Context<Self>) -> ModalFooter {
        let is_pending = self.pending.is_some();
        let options = self.options.as_ref();
        let can_merge = self.allowed_action(merge_action).is_some();
        let can_enable_auto_merge = self.allowed_action(enable_auto_merge_action).is_some();
        let end_slot = match (&self.stage, options) {
            (Stage::Ready, Some(options)) => {
                let auto_merge = match options.auto_merge {
                    AutoMerge::Available => Some(
                        Button::new("enable-auto-merge", "Enable Auto-Merge")
                            .disabled(is_pending || !can_enable_auto_merge)
                            .on_click(cx.listener(|this, _, _, cx| this.enable_auto_merge(cx))),
                    ),
                    AutoMerge::Enabled {
                        can_disable: true, ..
                    } => Some(
                        Button::new("disable-auto-merge", "Disable Auto-Merge")
                            .disabled(is_pending)
                            .on_click(cx.listener(|this, _, _, cx| this.disable_auto_merge(cx))),
                    ),
                    _ => None,
                };
                h_flex()
                    .gap_1()
                    .children(auto_merge)
                    .child(
                        Button::new("merge-pull-request", "Merge")
                            .style(ButtonStyle::Filled)
                            .disabled(is_pending || !can_merge)
                            .on_click(cx.listener(|this, _, _, cx| this.merge(cx))),
                    )
                    .into_any_element()
            }
            (Stage::Merged { branch_deleted }, Some(options)) => h_flex()
                .gap_1()
                .when(
                    !branch_deleted
                        && !options.deletes_branch_on_merge
                        && options.head_branch.is_some(),
                    |this| {
                        this.child(
                            Button::new("delete-remote-branch", "Delete Remote Branch")
                                .disabled(is_pending)
                                .on_click(
                                    cx.listener(|this, _, _, cx| this.delete_remote_branch(cx)),
                                ),
                        )
                    },
                )
                .child(
                    Button::new("merge-done", "Done")
                        .style(ButtonStyle::Filled)
                        .on_click(cx.listener(|_, _, _, cx| cx.emit(DismissEvent))),
                )
                .into_any_element(),
            _ => Button::new("merge-close", "Close")
                .on_click(cx.listener(|_, _, _, cx| cx.emit(DismissEvent)))
                .into_any_element(),
        };
        ModalFooter::new().end_slot(end_slot)
    }
}

impl Render for MergePullRequestModal {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let body = match (&self.stage, self.options.clone()) {
            (Stage::Loading, _) => Label::new("Reading the pull request from GitHub…")
                .size(LabelSize::Small)
                .color(Color::Muted)
                .into_any_element(),
            (Stage::LoadFailed(error), _) => Label::new(error.clone())
                .size(LabelSize::Small)
                .color(Color::Error)
                .into_any_element(),
            (Stage::Ready, Some(options)) => self.render_ready(&options, cx),
            (Stage::Merged { branch_deleted }, Some(options)) => {
                self.render_merged(*branch_deleted, &options)
            }
            (_, None) => div().into_any_element(),
        };
        let headline = format!(
            "Merge {}/{}#{}",
            self.key.repository.owner, self.key.repository.name, self.key.number
        );
        let footer = self.render_footer(cx);

        v_flex()
            .key_context("MergePullRequestModal")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::confirm))
            .on_action(cx.listener(Self::cancel))
            .elevation_3(cx)
            .w(rems(30.))
            .child(
                Modal::new("merge-pull-request", None)
                    .header(
                        ModalHeader::new()
                            .headline(headline)
                            .description(self.title.clone())
                            .show_dismiss_button(true),
                    )
                    .section(Section::new().child(v_flex().gap_2().child(body).when_some(
                        self.error.clone(),
                        |this, error| {
                            this.child(Label::new(error).size(LabelSize::Small).color(Color::Error))
                        },
                    )))
                    .footer(footer),
            )
    }
}
