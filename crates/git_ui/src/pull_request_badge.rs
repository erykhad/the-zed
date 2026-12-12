use github::{ChecksStatus, Mergeability, PullRequest, PullRequestState, ReviewDecision};
use gpui::{Action as _, AnyElement};
use ui::{ButtonLike, Tooltip, prelude::*};

/// The badge for the checked-out branch's pull request. Clicking it opens the
/// pull request on GitHub.
pub(crate) fn render_pull_request_badge(pull_request: &PullRequest) -> AnyElement {
    let (state_label, state_color) = match pull_request.state {
        PullRequestState::Draft => ("Draft", Color::Muted),
        PullRequestState::Open => ("Open", Color::Success),
        PullRequestState::Merged => ("Merged", Color::Accent),
        PullRequestState::Closed => ("Closed", Color::Error),
    };
    let checks = pull_request.checks.map(|checks| match checks {
        ChecksStatus::Pending => (IconName::Circle, Color::Warning, "Checks pending"),
        ChecksStatus::Passing => (IconName::Check, Color::Success, "Checks passing"),
        ChecksStatus::Failing => (IconName::XCircle, Color::Error, "Checks failing"),
    });
    let review = pull_request.review_decision.map(|decision| match decision {
        ReviewDecision::Approved => "Approved",
        ReviewDecision::ChangesRequested => "Changes requested",
        ReviewDecision::ReviewRequired => "Review required",
    });
    let mergeability = match pull_request.mergeability {
        Mergeability::Mergeable if pull_request.state.is_open() => Some("Mergeable"),
        Mergeability::Conflicting => Some("Has conflicts"),
        _ => None,
    };
    let details = [Some(state_label)]
        .into_iter()
        .chain([checks.map(|(_, _, label)| label), review, mergeability])
        .flatten()
        .collect::<Vec<_>>()
        .join(" · ");

    let title = SharedString::from(format!(
        "#{} {}",
        pull_request.key.number, pull_request.title
    ));
    let url = pull_request.url.clone();
    ButtonLike::new("pull-request-badge")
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
        .on_click(move |_, _, cx| cx.open_url(&url))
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
                .on_click(|_, window, cx| {
                    window.dispatch_action(github::SignIn.boxed_clone(), cx)
                }),
        )
        .into_any_element()
}
