use std::path::{Path, PathBuf};
use std::rc::Rc;

use agent_ui::hand_off::{HandOffDestination, hand_off};
use agent_ui::{AgentPanel, ThreadId, ThreadPullRequestBadge};
use github::{
    ChecksStatus, LinkedPullRequest, PullRequest, PullRequestKey, PullRequestState,
    PullRequestStore, WatchStatus,
};
use gpui::{AnyElement, Focusable as _};
use ui::{ButtonLike, ContextMenu, PopoverMenu, Tooltip, prelude::*, right_click_menu};
use workspace::notifications::NotificationId;
use workspace::{Toast, Workspace};
use zed_actions::git::CreatePullRequestInFolder;

use crate::link_pull_request_modal::open_link_pull_request;

/// Shows the badge in the Thread view header too, which `agent_ui` can't
/// render itself because the GitHub integration depends on it.
pub(crate) fn init(cx: &mut App) {
    cx.set_global(ThreadPullRequestBadge(Rc::new(|thread_id, _window, cx| {
        render_thread_badge(0, thread_id, cx)
    })));
    cx.set_global(github::WatchThreadLoader(Rc::new(|thread_id, cx| {
        if !agent_ui::hand_off::load_thread_without_focus(thread_id, cx) {
            log::info!("no window shows the project of watched Thread {thread_id:?}");
        }
    })));
    cx.observe_new::<AgentPanel>(|_, _, cx| {
        if let Some(store) = PullRequestStore::global(cx) {
            cx.observe(&store, |_, _, cx| cx.notify()).detach();
        }
    })
    .detach();
}

/// The badge for a Thread's Linked Pull Requests, the same on its sidebar
/// row and in the Thread view header.
pub(crate) fn render_thread_badge(ix: usize, thread_id: ThreadId, cx: &App) -> Option<AnyElement> {
    let store = PullRequestStore::global(cx)?;
    let store = store.read(cx);
    render_linked_pull_requests(
        ix,
        thread_id,
        store.linked_pull_requests(thread_id, cx),
        store.folders_without_pull_request(thread_id, cx),
        store.thread_watches(thread_id),
    )
}

/// The pull request itself when there is one, which opens its tab, or a
/// rollup colored by the worst check state, which lists each repository's
/// pull request and offers Create PR for the Thread's repositories without
/// one. Both menus offer Link PR… and Unlink.
fn render_linked_pull_requests(
    ix: usize,
    thread_id: ThreadId,
    linked: Vec<LinkedPullRequest>,
    folders_without_pull_request: Vec<PathBuf>,
    watches: Vec<WatchStatus>,
) -> Option<AnyElement> {
    let badge = match linked.as_slice() {
        [] => return None,
        [linked] if folders_without_pull_request.is_empty() => {
            render_single(ix, thread_id, linked, &watches)
        }
        _ => render_rollup(
            ix,
            thread_id,
            linked,
            folders_without_pull_request,
            watches.clone(),
        ),
    };
    Some(
        h_flex()
            .gap_1()
            .children(render_watch_marker(ix, &watches))
            .child(badge)
            .into_any_element(),
    )
}

/// An eye while the Thread watches a pull request. A Watch that stopped
/// shows a crossed-out eye, with the reason in its tooltip.
fn render_watch_marker(ix: usize, watches: &[WatchStatus]) -> Option<AnyElement> {
    let watching = watches
        .iter()
        .filter(|watch| watch.stop_reason.is_none())
        .map(|watch| reference(&watch.key))
        .collect::<Vec<_>>();
    let stopped = watches
        .iter()
        .filter_map(|watch| {
            let reason = watch.stop_reason?;
            Some(format!(
                "{}: {}",
                reference(&watch.key),
                reason.description()
            ))
        })
        .collect::<Vec<_>>();
    let (icon, color, title) = if !watching.is_empty() {
        (
            IconName::Eye,
            Color::Accent,
            format!("Watching {}", watching.join(", ")),
        )
    } else if !stopped.is_empty() {
        (
            IconName::EyeOff,
            Color::Warning,
            "Watch stopped".to_string(),
        )
    } else {
        return None;
    };
    let details = SharedString::from(stopped.join("\n"));
    let title = SharedString::from(title);
    Some(
        div()
            .id(("thread-watch-marker", ix))
            .child(Icon::new(icon).size(IconSize::XSmall).color(color))
            .tooltip(move |_, cx| {
                if details.is_empty() {
                    Tooltip::simple(title.clone(), cx)
                } else {
                    Tooltip::with_meta(title.clone(), None, details.clone(), cx)
                }
            })
            .into_any_element(),
    )
}

/// Whether the Thread watches the pull request now.
fn is_watching(watches: &[WatchStatus], key: &PullRequestKey) -> bool {
    watches
        .iter()
        .any(|watch| watch.key == *key && watch.stop_reason.is_none())
}

/// Whether the Thread's Watch of the pull request wakes on failed checks too.
fn wakes_on_failed_checks(watches: &[WatchStatus], key: &PullRequestKey) -> bool {
    watches.iter().any(|watch| {
        watch.key == *key && watch.stop_reason.is_none() && watch.wakes_on_failed_checks
    })
}

fn set_wake_on_failed_checks(key: &PullRequestKey, wake: bool, window: &mut Window, cx: &mut App) {
    let Some(store) = PullRequestStore::global(cx) else {
        return;
    };
    let Some(workspace) = Workspace::for_window(window, cx) else {
        return;
    };
    let changed = store.update(cx, |store, cx| {
        store.set_wake_on_failed_checks(key, wake, cx)
    });
    window
        .spawn(cx, async move |cx| {
            if let Err(error) = changed.await {
                cx.update(|_, cx| {
                    workspace.update(cx, |workspace, cx| workspace.show_error(error, cx))
                })?;
            }
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
}

/// Turns the Thread's Watch of a pull request off, or on, moving it from
/// another Thread with a notice.
fn toggle_watch(
    thread_id: ThreadId,
    key: &PullRequestKey,
    watching: bool,
    window: &mut Window,
    cx: &mut App,
) {
    let Some(store) = PullRequestStore::global(cx) else {
        return;
    };
    if watching {
        store.update(cx, |store, cx| store.stop_watching(key, cx));
        return;
    }
    let Some(workspace) = Workspace::for_window(window, cx) else {
        return;
    };
    let started = store.update(cx, |store, cx| store.watch_pull_request(thread_id, key, cx));
    window
        .spawn(cx, async move |cx| {
            let started = started.await;
            cx.update(|_, cx| {
                workspace.update(cx, |workspace, cx| match started {
                    Ok(started) => {
                        if let Some(notice) = started.notice() {
                            struct WatchMovedToast;
                            workspace.show_toast(
                                Toast::new(NotificationId::unique::<WatchMovedToast>(), notice)
                                    .autohide(),
                                cx,
                            );
                        }
                    }
                    Err(error) => workspace.show_error(error, cx),
                })
            })
        })
        .detach_and_log_err(cx);
}

/// Opens a pull request's tab in the window's active workspace. The action
/// is dispatched from the workspace, so it works from outside it, as from
/// the sidebar.
fn open_pull_request(key: &PullRequestKey, window: &mut Window, cx: &mut App) {
    if let Some(workspace) = Workspace::for_window(window, cx) {
        workspace
            .read(cx)
            .focus_handle(cx)
            .dispatch_action(&key.open_action(), window, cx);
    }
}

/// Puts the pull request's unresolved Review Conversations into the
/// Thread's message box: a hand-off from a Thread's own badge goes to that
/// Thread.
fn send_unresolved_to_agent(
    thread_id: ThreadId,
    key: &PullRequestKey,
    window: &mut Window,
    cx: &mut App,
) {
    let (Some(store), Some(workspace)) = (
        PullRequestStore::global(cx),
        Workspace::for_window(window, cx),
    ) else {
        return;
    };
    let message = store.update(cx, |store, cx| {
        store.unresolved_review_conversations_message(thread_id, key, cx)
    });
    window
        .spawn(cx, async move |cx| {
            let message = message.await;
            cx.update(|window, cx| match message {
                Ok(message) => hand_off(
                    &workspace,
                    HandOffDestination::Thread(thread_id),
                    message,
                    window,
                    cx,
                ),
                Err(error) => workspace.update(cx, |workspace, cx| workspace.show_error(error, cx)),
            })
        })
        .detach_and_log_err(cx);
}

fn unlink(thread_id: ThreadId, folder: &Path, key: &PullRequestKey, cx: &mut App) {
    if let Some(store) = PullRequestStore::global(cx) {
        store.update(cx, |store, cx| {
            store.unlink_pull_request(thread_id, folder, key, cx)
        });
    }
}

fn reference(key: &PullRequestKey) -> String {
    format!(
        "{}/{}#{}",
        key.repository.owner, key.repository.name, key.number
    )
}

fn folder_name(folder: &Path) -> String {
    folder
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn state_style(state: PullRequestState) -> (&'static str, Color) {
    match state {
        PullRequestState::Draft => ("Draft", Color::Muted),
        PullRequestState::Open => ("Open", Color::Success),
        PullRequestState::Merged => ("Merged", Color::Accent),
        PullRequestState::Closed => ("Closed", Color::Error),
    }
}

fn checks_style(checks: ChecksStatus) -> (IconName, Color, &'static str) {
    match checks {
        ChecksStatus::Pending => (IconName::Circle, Color::Warning, "Checks pending"),
        ChecksStatus::Passing => (IconName::Check, Color::Success, "Checks passing"),
        ChecksStatus::Failing => (IconName::XCircle, Color::Error, "Checks failing"),
    }
}

fn summary(pull_request: &PullRequest) -> String {
    let (state_label, _) = state_style(pull_request.state);
    let checks = pull_request.checks.map(|checks| checks_style(checks).2);
    [Some(state_label), checks]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" · ")
}

fn render_single(
    ix: usize,
    thread_id: ThreadId,
    linked: &LinkedPullRequest,
    watches: &[WatchStatus],
) -> AnyElement {
    let pull_request = &linked.pull_request;
    let (_, state_color) = state_style(pull_request.state);
    let checks = pull_request.checks.map(checks_style);
    let title = SharedString::from(format!(
        "{}/{}#{} {}",
        pull_request.key.repository.owner,
        pull_request.key.repository.name,
        pull_request.key.number,
        pull_request.title
    ));
    let details = SharedString::from(summary(pull_request));
    let badge = ButtonLike::new(("thread-pull-request", ix))
        .size(ButtonSize::None)
        .child(
            h_flex()
                .gap_0p5()
                .child(
                    Icon::new(IconName::PullRequest)
                        .size(IconSize::XSmall)
                        .color(state_color),
                )
                .child(
                    Label::new(format!("#{}", pull_request.key.number))
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
                .when_some(checks, |this, (icon, color, _)| {
                    this.child(Icon::new(icon).size(IconSize::XSmall).color(color))
                }),
        )
        .tooltip(move |_, cx| Tooltip::with_meta(title.clone(), None, details.clone(), cx))
        .on_click({
            let key = pull_request.key.clone();
            move |_, window, cx| open_pull_request(&key, window, cx)
        });
    let key = pull_request.key.clone();
    let url = pull_request.url.clone();
    let folder = linked.folder.clone();
    let has_unresolved = pull_request.unresolved_review_conversations > 0;
    let watching = is_watching(watches, &pull_request.key);
    let wakes_on_failed_checks = wakes_on_failed_checks(watches, &pull_request.key);
    right_click_menu(("thread-pull-request-menu", ix))
        .trigger(move |_, _, _| badge)
        .menu(move |window, cx| {
            let key = key.clone();
            let url = url.clone();
            let folder = folder.clone();
            ContextMenu::build(window, cx, move |menu, _, _| {
                menu.entry("Open PR", None, {
                    let key = key.clone();
                    move |window, cx| open_pull_request(&key, window, cx)
                })
                .entry("Open on GitHub", None, move |_, cx| cx.open_url(&url))
                .when(has_unresolved, |menu| {
                    let key = key.clone();
                    menu.entry(
                        "Send Review Conversations to Agent",
                        None,
                        move |window, cx| send_unresolved_to_agent(thread_id, &key, window, cx),
                    )
                })
                .toggleable_entry("Watch PR", watching, IconPosition::Start, None, {
                    let key = key.clone();
                    move |window, cx| toggle_watch(thread_id, &key, watching, window, cx)
                })
                .when(watching, |menu| {
                    let key = key.clone();
                    menu.toggleable_entry(
                        "Also Wake on Failed Checks",
                        wakes_on_failed_checks,
                        IconPosition::Start,
                        None,
                        move |window, cx| {
                            set_wake_on_failed_checks(&key, !wakes_on_failed_checks, window, cx)
                        },
                    )
                })
                .separator()
                .entry("Link PR…", None, move |window, cx| {
                    open_link_pull_request(thread_id, window, cx)
                })
                .entry("Unlink", None, move |_, cx| {
                    unlink(thread_id, &folder, &key, cx)
                })
            })
        })
        .into_any_element()
}

fn render_rollup(
    ix: usize,
    thread_id: ThreadId,
    linked: Vec<LinkedPullRequest>,
    folders_without_pull_request: Vec<PathBuf>,
    watches: Vec<WatchStatus>,
) -> AnyElement {
    let worst_checks = linked
        .iter()
        .filter_map(|linked| linked.pull_request.checks)
        .max_by_key(|checks| match checks {
            ChecksStatus::Passing => 0,
            ChecksStatus::Pending => 1,
            ChecksStatus::Failing => 2,
        });
    let color = worst_checks.map_or(Color::Muted, |checks| checks_style(checks).1);
    let count = linked.len();
    PopoverMenu::new(("thread-pull-requests-menu", ix))
        .trigger(
            ButtonLike::new(("thread-pull-requests", ix))
                .size(ButtonSize::None)
                .child(
                    h_flex()
                        .gap_0p5()
                        .child(
                            Icon::new(IconName::PullRequest)
                                .size(IconSize::XSmall)
                                .color(color),
                        )
                        .child(
                            Label::new(if count == 1 {
                                "1 PR".to_string()
                            } else {
                                format!("{count} PRs")
                            })
                            .size(LabelSize::Small)
                            .color(color),
                        ),
                ),
        )
        .menu(move |window, cx| {
            let linked = linked.clone();
            let folders_without_pull_request = folders_without_pull_request.clone();
            let watches = watches.clone();
            Some(ContextMenu::build(window, cx, move |mut menu, _, _| {
                for linked in &linked {
                    let pull_request = &linked.pull_request;
                    let folder = folder_name(&linked.folder);
                    let label = format!(
                        "{folder}: {}/{}#{} · {}",
                        pull_request.key.repository.owner,
                        pull_request.key.repository.name,
                        pull_request.key.number,
                        summary(pull_request)
                    );
                    let key = pull_request.key.clone();
                    menu = menu.entry(label, None, move |window, cx| {
                        open_pull_request(&key, window, cx)
                    });
                }
                menu = menu.separator().header("Open on GitHub");
                for linked in &linked {
                    let pull_request = &linked.pull_request;
                    let label = reference(&pull_request.key);
                    let url = pull_request.url.clone();
                    menu = menu.entry(label, None, move |_, cx| cx.open_url(&url));
                }
                let with_unresolved = linked
                    .iter()
                    .filter(|linked| linked.pull_request.unresolved_review_conversations > 0)
                    .collect::<Vec<_>>();
                if !with_unresolved.is_empty() {
                    menu = menu
                        .separator()
                        .header("Send Review Conversations to Agent");
                }
                for linked in with_unresolved {
                    let label = format!(
                        "{}: {}",
                        folder_name(&linked.folder),
                        reference(&linked.pull_request.key)
                    );
                    let key = linked.pull_request.key.clone();
                    menu = menu.entry(label, None, move |window, cx| {
                        send_unresolved_to_agent(thread_id, &key, window, cx)
                    });
                }
                menu = menu.separator().header("Watch PR");
                for linked in &linked {
                    let label = format!(
                        "{}: {}",
                        folder_name(&linked.folder),
                        reference(&linked.pull_request.key)
                    );
                    let key = linked.pull_request.key.clone();
                    let watching = is_watching(&watches, &key);
                    menu = menu.toggleable_entry(
                        label,
                        watching,
                        IconPosition::Start,
                        None,
                        move |window, cx| toggle_watch(thread_id, &key, watching, window, cx),
                    );
                }
                if !folders_without_pull_request.is_empty() {
                    menu = menu.separator();
                }
                for folder in &folders_without_pull_request {
                    let label = format!("{}: Create PR…", folder_name(folder));
                    let folder = folder.clone();
                    menu = menu.entry(label, None, move |window, cx| {
                        window.dispatch_action(
                            Box::new(CreatePullRequestInFolder {
                                folder: folder.clone(),
                            }),
                            cx,
                        );
                    });
                }
                menu = menu.separator().entry("Link PR…", None, move |window, cx| {
                    open_link_pull_request(thread_id, window, cx)
                });
                for linked in &linked {
                    let label = format!(
                        "Unlink {}: {}",
                        folder_name(&linked.folder),
                        reference(&linked.pull_request.key)
                    );
                    let folder = linked.folder.clone();
                    let key = linked.pull_request.key.clone();
                    menu = menu.entry(label, None, move |_, cx| {
                        unlink(thread_id, &folder, &key, cx)
                    });
                }
                menu
            }))
        })
        .into_any_element()
}
