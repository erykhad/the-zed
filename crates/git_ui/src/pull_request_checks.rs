//! The PR tab's Checks section and the "Fix with agent" hand-off.

use std::path::PathBuf;

use collections::HashSet;
use github::{Check, CheckLog, CheckState, PullRequestKey, PullRequestStore};
use gpui::{AnyElement, Entity, WeakEntity};
use notifications::status_toast::StatusToast;
use project::git_store::Repository;
use ui::{Headline, HeadlineSize, Tooltip, prelude::*};
use util::ResultExt as _;
use workspace::Workspace;

/// The local repository a hand-off about a pull request names, and where a
/// New Thread starts.
#[derive(Clone)]
pub(crate) struct HandOffFolder {
    pub repository_name: SharedString,
    pub folder: PathBuf,
}

impl HandOffFolder {
    pub(crate) fn of_repository(repository: &Entity<Repository>, cx: &App) -> Self {
        let snapshot = repository.read(cx);
        Self {
            repository_name: snapshot.display_name(),
            folder: snapshot.work_directory_abs_path.to_path_buf(),
        }
    }

    /// A repository of the pull request open in the workspace, else the
    /// folder of a Thread it is linked to.
    pub(crate) fn for_pull_request(
        key: &PullRequestKey,
        workspace: &Entity<Workspace>,
        cx: &App,
    ) -> Option<Self> {
        let store = PullRequestStore::global(cx)?;
        let store = store.read(cx);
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
        if let Some(repository) = store
            .repositories_for(key, cx)
            .into_iter()
            .find(|repository| project_repositories.contains(&repository.entity_id()))
        {
            return Some(Self::of_repository(&repository, cx));
        }
        let linked = store.linked_threads(key, cx).into_iter().next()?;
        Some(Self {
            repository_name: linked
                .folder
                .file_name()
                .map(|name| name.to_string_lossy().to_string())
                .unwrap_or_else(|| key.repository.name.to_string())
                .into(),
            folder: linked.folder,
        })
    }
}

/// Reads the pull request's failed checks with their log tails, then puts
/// the "Fix with agent" message into a Thread, or a New Thread when
/// `new_thread` is set. Errors show as a toast.
pub(crate) fn fix_with_agent(
    key: PullRequestKey,
    folder: HandOffFolder,
    new_thread: bool,
    workspace: Entity<Workspace>,
    window: &mut Window,
    cx: &mut App,
) {
    let Some(store) = PullRequestStore::global(cx) else {
        return;
    };
    let task = store.update(cx, |store, cx| {
        store.fix_checks_hand_off(&key, folder.repository_name, folder.folder, cx)
    });
    let workspace_handle = workspace.downgrade();
    window
        .spawn(cx, async move |cx| {
            let result = task.await;
            cx.update(|window, cx| {
                let Some(workspace) = workspace_handle.upgrade() else {
                    return;
                };
                match result {
                    Ok(hand_off) if new_thread => {
                        crate::hand_off::deliver_to_new_thread(workspace, hand_off, window, cx)
                    }
                    Ok(hand_off) => crate::hand_off::deliver(workspace, hand_off, None, window, cx),
                    Err(error) => show_failed_toast(&workspace_handle, format!("{error:#}"), cx),
                }
            })
            .log_err();
        })
        .detach();
}

fn show_failed_toast(workspace: &WeakEntity<Workspace>, message: String, cx: &mut App) {
    workspace
        .update(cx, |workspace, cx| {
            let toast = StatusToast::new(message, cx, |this, _| {
                this.icon(
                    Icon::new(IconName::XCircle)
                        .size(IconSize::Small)
                        .color(Color::Error),
                )
                .dismiss_button(true)
            });
            workspace.toggle_status_toast(toast, cx);
        })
        .log_err();
}

/// The "Fix with agent" button. `folder` is `None` when no repository of
/// the pull request is open, which disables it.
pub(crate) fn render_fix_with_agent_button(
    id: &'static str,
    key: &PullRequestKey,
    folder: Option<HandOffFolder>,
) -> AnyElement {
    let disabled = folder.is_none();
    let key = key.clone();
    div()
        .id(id)
        // Keeps clicks from reaching the git panel's PR section behind it.
        .on_click(|_, _, cx| cx.stop_propagation())
        .when(disabled, |this| {
            this.tooltip(Tooltip::text(
                "No repository of this pull request is open in this window",
            ))
        })
        .child(crate::hand_off::render_hand_off_button(
            id,
            "Fix with Agent",
            disabled,
            move |new_thread, window, cx| {
                let Some(folder) = folder.clone() else {
                    return;
                };
                let Some(workspace) = Workspace::for_window(window, cx) else {
                    return;
                };
                fix_with_agent(key.clone(), folder, new_thread, workspace, window, cx);
            },
        ))
        .into_any_element()
}

fn state_style(state: CheckState) -> (IconName, Color, &'static str) {
    match state {
        CheckState::Failed => (IconName::XCircle, Color::Error, "Failed"),
        CheckState::Pending => (IconName::Circle, Color::Warning, "Pending"),
        CheckState::Neutral => (IconName::Dash, Color::Muted, "Neutral"),
        CheckState::Skipped => (IconName::Dash, Color::Muted, "Skipped"),
        CheckState::Passed => (IconName::Check, Color::Success, "Passed"),
    }
}

/// The PR tab's Checks section: every check with its state and a link, the
/// log tails of failed GitHub Actions jobs, and Fix with agent.
pub(crate) fn render_checks_section(
    key: &PullRequestKey,
    workspace: Option<Entity<Workspace>>,
    cx: &App,
) -> AnyElement {
    let header = |detail: Option<String>| {
        h_flex()
            .gap_2()
            .pt_2()
            .child(Headline::new("Checks").size(HeadlineSize::Small))
            .when_some(detail, |this, detail| {
                this.child(Label::new(detail).color(Color::Muted))
            })
    };
    let checks = PullRequestStore::global(cx).and_then(|store| store.read(cx).checks(key).cloned());
    let Some(checks) = checks else {
        return v_flex()
            .gap_2()
            .child(header(None))
            .child(
                Label::new("Loading checks…")
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
            .into_any_element();
    };
    let failed = checks.failed().count();
    let folder = workspace
        .as_ref()
        .and_then(|workspace| HandOffFolder::for_pull_request(key, workspace, cx));
    v_flex()
        .gap_2()
        .child(
            header((!checks.checks.is_empty()).then(|| match failed {
                0 => format!("{} checks", checks.checks.len()),
                failed => format!("{failed} of {} failed", checks.checks.len()),
            }))
            .when(failed > 0, |this| {
                this.child(div().flex_1())
                    .child(render_fix_with_agent_button(
                        "pull-request-checks-fix",
                        key,
                        folder,
                    ))
            }),
        )
        .when(checks.checks.is_empty(), |this| {
            this.child(
                Label::new("No checks on the latest commit.")
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
        })
        .children(
            checks
                .checks
                .iter()
                .enumerate()
                .map(|(index, check)| render_check(index, check, cx)),
        )
        .into_any_element()
}

fn render_check(index: usize, check: &Check, cx: &App) -> AnyElement {
    let (icon, color, state_label) = state_style(check.state);
    let colors = cx.theme().colors();
    let log = match &check.log {
        Some(CheckLog::Tail(tail)) => Some(
            v_flex()
                .id(("pull-request-check-log", index))
                .max_h(rems(24.))
                .overflow_y_scroll()
                .p_2()
                .rounded_sm()
                .bg(colors.editor_background)
                .border_1()
                .border_color(colors.border_variant)
                .font_buffer(cx)
                .text_buffer(cx)
                .when(tail.truncated, |this| {
                    this.child(
                        Label::new("… earlier lines left out")
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    )
                })
                .child(SharedString::from(tail.text.clone()))
                .into_any_element(),
        ),
        Some(CheckLog::Missing) => Some(
            Label::new("GitHub has no log for this job.")
                .size(LabelSize::Small)
                .color(Color::Muted)
                .into_any_element(),
        ),
        Some(CheckLog::Unreadable(error)) => Some(
            Label::new(format!("Couldn't read the log: {error}"))
                .size(LabelSize::Small)
                .color(Color::Error)
                .into_any_element(),
        ),
        None => None,
    };
    v_flex()
        .gap_1()
        .child(
            h_flex()
                .gap_2()
                .child(
                    div()
                        .id(("pull-request-check-state", index))
                        .tooltip(Tooltip::text(state_label))
                        .child(Icon::new(icon).size(IconSize::Small).color(color)),
                )
                .child(
                    Label::new(check.name.clone())
                        .size(LabelSize::Small)
                        .truncate(),
                )
                .child(div().flex_1())
                .when_some(check.url.clone(), |this, url| {
                    this.child(
                        Button::new(("pull-request-check-link", index), "Details")
                            .size(ButtonSize::Compact)
                            .label_size(LabelSize::Small)
                            .end_icon(
                                Icon::new(IconName::ArrowUpRight)
                                    .size(IconSize::XSmall)
                                    .color(Color::Muted),
                            )
                            .tooltip(Tooltip::text(if check.actions_job.is_some() {
                                "Open the job on GitHub"
                            } else {
                                "Open where this check ran"
                            }))
                            .on_click(move |_, _, cx| cx.open_url(&url)),
                    )
                }),
        )
        .children(log.map(|log| div().pl_6().child(log)))
        .into_any_element()
}
