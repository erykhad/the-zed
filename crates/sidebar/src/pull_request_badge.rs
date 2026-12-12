use std::path::{Path, PathBuf};
use std::rc::Rc;

use github::{ChecksStatus, LinkedPullRequest, PullRequest, PullRequestKey, PullRequestState};
use gpui::AnyElement;
use ui::{ButtonLike, ContextMenu, PopoverMenu, Tooltip, prelude::*, right_click_menu};
use zed_actions::git::CreatePullRequestInFolder;

/// Opens a pull request's tab.
pub(crate) type OpenPullRequest = Rc<dyn Fn(&PullRequestKey, &mut Window, &mut App)>;

/// The badge for a Thread row's Linked Pull Requests: the pull request itself
/// when there is one, which opens its tab, or a rollup colored by the worst
/// check state, which lists each repository's pull request and offers
/// Create PR for the Thread's repositories without one.
pub(crate) fn render_linked_pull_requests(
    ix: usize,
    linked: Vec<LinkedPullRequest>,
    folders_without_pull_request: Vec<PathBuf>,
    open: OpenPullRequest,
) -> Option<AnyElement> {
    match linked.as_slice() {
        [] => None,
        [linked] if folders_without_pull_request.is_empty() => {
            Some(render_single(ix, &linked.pull_request, open))
        }
        _ => Some(render_rollup(
            ix,
            linked,
            folders_without_pull_request,
            open,
        )),
    }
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

fn render_single(ix: usize, pull_request: &PullRequest, open: OpenPullRequest) -> AnyElement {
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
            let open = open.clone();
            let key = pull_request.key.clone();
            move |_, window, cx| open(&key, window, cx)
        });
    let key = pull_request.key.clone();
    let url = pull_request.url.clone();
    right_click_menu(("thread-pull-request-menu", ix))
        .trigger(move |_, _, _| badge)
        .menu(move |window, cx| {
            let open = open.clone();
            let key = key.clone();
            let url = url.clone();
            ContextMenu::build(window, cx, move |menu, _, _| {
                menu.entry("Open PR", None, move |window, cx| open(&key, window, cx))
                    .entry("Open on GitHub", None, move |_, cx| cx.open_url(&url))
            })
        })
        .into_any_element()
}

fn render_rollup(
    ix: usize,
    linked: Vec<LinkedPullRequest>,
    folders_without_pull_request: Vec<PathBuf>,
    open: OpenPullRequest,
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
            let open = open.clone();
            let folders_without_pull_request = folders_without_pull_request.clone();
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
                    let open = open.clone();
                    let key = pull_request.key.clone();
                    menu = menu.entry(label, None, move |window, cx| open(&key, window, cx));
                }
                menu = menu.separator().header("Open on GitHub");
                for linked in &linked {
                    let pull_request = &linked.pull_request;
                    let label = format!(
                        "{}/{}#{}",
                        pull_request.key.repository.owner,
                        pull_request.key.repository.name,
                        pull_request.key.number,
                    );
                    let url = pull_request.url.clone();
                    menu = menu.entry(label, None, move |_, cx| cx.open_url(&url));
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
                menu
            }))
        })
        .into_any_element()
}
