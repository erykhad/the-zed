use github::{
    ChecksStatus, Mergeability, PullRequest, PullRequestState, ReviewDecision, UnpushedCommits,
};
use gpui::{Action as _, AnyElement, Entity};
use project::git_store::Repository;
use ui::{ButtonLike, ContextMenu, Tooltip, prelude::*, right_click_menu};

pub fn state_style(state: PullRequestState) -> (&'static str, Color) {
    match state {
        PullRequestState::Draft => ("Draft", Color::Muted),
        PullRequestState::Open => ("Open", Color::Success),
        PullRequestState::Merged => ("Merged", Color::Accent),
        PullRequestState::Closed => ("Closed", Color::Error),
    }
}

pub fn checks_style(checks: ChecksStatus) -> (IconName, Color, &'static str) {
    match checks {
        ChecksStatus::Pending => (IconName::Circle, Color::Warning, "Checks pending"),
        ChecksStatus::Passing => (IconName::Check, Color::Success, "Checks passing"),
        ChecksStatus::Failing => (IconName::XCircle, Color::Error, "Checks failing"),
    }
}

pub(crate) fn review_label(decision: ReviewDecision) -> &'static str {
    match decision {
        ReviewDecision::Approved => "Approved",
        ReviewDecision::ChangesRequested => "Changes requested",
        ReviewDecision::ReviewRequired => "Review required",
    }
}

pub(crate) fn mergeability_label(pull_request: &PullRequest) -> Option<&'static str> {
    match pull_request.mergeability {
        Mergeability::Mergeable if pull_request.state.is_open() => Some("Mergeable"),
        Mergeability::Conflicting => Some("Has conflicts"),
        _ => None,
    }
}

pub(crate) fn unresolved_label(count: usize) -> String {
    match count {
        1 => "1 unresolved Review Conversation".to_string(),
        count => format!("{count} unresolved Review Conversations"),
    }
}

fn open_pull_request_tab(pull_request: &PullRequest, window: &mut Window, cx: &mut App) {
    window.dispatch_action(pull_request.key.open_action().boxed_clone(), cx);
}

/// The badge for the checked-out branch's pull request. Clicking it opens the
/// pull request's tab; its right-click menu also opens it on GitHub.
pub(crate) fn render_pull_request_badge(pull_request: &PullRequest) -> AnyElement {
    let (state_label, state_color) = state_style(pull_request.state);
    let checks = pull_request.checks.map(checks_style);
    let details = [Some(state_label)]
        .into_iter()
        .chain([
            checks.map(|(_, _, label)| label),
            pull_request.review_decision.map(review_label),
            mergeability_label(pull_request),
        ])
        .flatten()
        .collect::<Vec<_>>()
        .join(" · ");

    let title = SharedString::from(format!(
        "#{} {}",
        pull_request.key.number, pull_request.title
    ));
    let badge = ButtonLike::new("pull-request-badge")
        .size(ButtonSize::None)
        .child(
            h_flex()
                .gap_0p5()
                .child(
                    Icon::new(IconName::PullRequest)
                        .size(IconSize::Small)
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
            let pull_request = pull_request.clone();
            move |_, window, cx| open_pull_request_tab(&pull_request, window, cx)
        });
    let pull_request = pull_request.clone();
    right_click_menu("pull-request-badge-menu")
        .trigger(move |_, _, _| badge)
        .menu(move |window, cx| {
            let pull_request = pull_request.clone();
            ContextMenu::build(window, cx, move |menu, _, _| {
                let url = pull_request.url.clone();
                menu.entry("Open PR", None, move |window, cx| {
                    open_pull_request_tab(&pull_request, window, cx)
                })
                .entry("Open on GitHub", None, move |_, cx| cx.open_url(&url))
            })
        })
        .into_any_element()
}

/// The PR section at the top of the git panel, for the checked-out branch's
/// pull request: what it is, its state, checks and unresolved Review
/// Conversations, and Merge while it is open. Clicking it opens the pull
/// request's tab.
pub(crate) fn render_pull_request_section(
    pull_request: &PullRequest,
    unpushed: Option<&UnpushedCommits>,
    repository: &Entity<Repository>,
    cx: &App,
) -> AnyElement {
    let fix_button = (pull_request.checks == Some(ChecksStatus::Failing)).then(|| {
        crate::pull_request_checks::render_fix_with_agent_button(
            "pull-request-section-fix",
            &pull_request.key,
            Some(crate::pull_request_checks::HandOffFolder::of_repository(
                repository, cx,
            )),
        )
    });
    let merge_button = (pull_request.state == PullRequestState::Open).then(|| {
        crate::merge_pull_request_modal::render_merge_button(
            "pull-request-section-merge",
            pull_request,
            unpushed,
        )
    });
    let (state_label, state_color) = state_style(pull_request.state);
    let checks = pull_request.checks.map(checks_style);
    let unresolved = pull_request.unresolved_review_conversations;
    let title = SharedString::from(format!(
        "#{} {}",
        pull_request.key.number, pull_request.title
    ));
    let repository = SharedString::from(format!(
        "{}/{}#{}",
        pull_request.key.repository.owner,
        pull_request.key.repository.name,
        pull_request.key.number
    ));
    let pull_request = pull_request.clone();
    v_flex()
        .id("pull-request-section")
        .w_full()
        .px_2()
        .py_1()
        .gap_0p5()
        .border_b_1()
        .border_color(cx.theme().colors().border_variant)
        .cursor_pointer()
        .hover(|style| style.bg(cx.theme().colors().ghost_element_hover))
        .tooltip(Tooltip::text(format!("Open {repository}")))
        .on_click(move |_, window, cx| open_pull_request_tab(&pull_request, window, cx))
        .child(
            h_flex()
                .gap_1()
                .min_w_0()
                .child(
                    Icon::new(IconName::PullRequest)
                        .size(IconSize::Small)
                        .color(state_color),
                )
                .child(Label::new(title).size(LabelSize::Small).truncate()),
        )
        .child(
            h_flex()
                .gap_2()
                .flex_wrap()
                .child(
                    Label::new(state_label)
                        .size(LabelSize::XSmall)
                        .color(state_color),
                )
                .when_some(checks, |this, (icon, color, label)| {
                    this.child(
                        h_flex()
                            .gap_0p5()
                            .child(Icon::new(icon).size(IconSize::XSmall).color(color))
                            .child(
                                Label::new(label)
                                    .size(LabelSize::XSmall)
                                    .color(Color::Muted),
                            ),
                    )
                })
                .child(
                    h_flex()
                        .gap_0p5()
                        .child(Icon::new(IconName::Chat).size(IconSize::XSmall).color(
                            if unresolved > 0 {
                                Color::Warning
                            } else {
                                Color::Muted
                            },
                        ))
                        .child(
                            Label::new(format!("{unresolved} unresolved"))
                                .size(LabelSize::XSmall)
                                .color(Color::Muted),
                        ),
                ),
        )
        .when(merge_button.is_some() || fix_button.is_some(), |this| {
            this.child(
                h_flex()
                    .gap_1()
                    .flex_wrap()
                    .children(merge_button)
                    .children(fix_button),
            )
        })
        .into_any_element()
}

/// The PR section when the checked-out branch has no pull request on
/// GitHub yet, with Create PR, which opens the Create PR dialog.
pub(crate) fn render_create_pull_request_section(cx: &App) -> AnyElement {
    h_flex()
        .w_full()
        .px_2()
        .py_1()
        .gap_1()
        .border_b_1()
        .border_color(cx.theme().colors().border_variant)
        .child(
            Icon::new(IconName::PullRequest)
                .size(IconSize::Small)
                .color(Color::Muted),
        )
        .child(
            Label::new("No pull request for this branch")
                .size(LabelSize::Small)
                .color(Color::Muted)
                .truncate(),
        )
        .child(div().flex_1())
        .child(
            Button::new("pull-request-section-create", "Create PR")
                .size(ButtonSize::Compact)
                .label_size(LabelSize::Small)
                .on_click(|_, window, cx| {
                    window.dispatch_action(zed_actions::git::CreatePullRequest.boxed_clone(), cx)
                }),
        )
        .into_any_element()
}

/// The docs section on how Zed finds a GitHub token.
pub(crate) fn connect_docs_url() -> String {
    release_channel::docs_url("github-pull-requests#connect-github")
}

/// Shown instead of a badge when the push remote is on GitHub but no token
/// was found. Tokens are read on this computer even for remote projects.
pub(crate) fn render_missing_token_line(is_remote_project: bool, cx: &App) -> AnyElement {
    let label = if is_remote_project {
        "Sign in to GitHub on this computer to see pull requests"
    } else {
        "Sign in to GitHub to see pull requests"
    };
    h_flex()
        .w_full()
        .px_2()
        .py_1()
        .gap_1()
        .border_t_1()
        .border_color(cx.theme().colors().border_variant)
        .child(
            Icon::new(IconName::Github)
                .size(IconSize::XSmall)
                .color(Color::Muted),
        )
        .child(
            Label::new(label)
                .size(LabelSize::Small)
                .color(Color::Muted)
                .truncate(),
        )
        .child(div().flex_1())
        .child(
            Button::new("github-sign-in", "Sign In")
                .size(ButtonSize::Compact)
                .label_size(LabelSize::Small)
                .on_click(|_, window, cx| window.dispatch_action(github::SignIn.boxed_clone(), cx)),
        )
        .into_any_element()
}
