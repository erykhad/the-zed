use github::PullRequestStore;
use gpui::{DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, Task};
use ui::{Modal, ModalFooter, ModalHeader, Section, prelude::*};
use ui_input::InputField;
use workspace::{ModalView, Workspace};

const DEFAULT_HOST: &str = "github.com";

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum GitHubTokenAction {
    SignIn,
    SignOut,
}

/// Saves a GitHub token for a host in the keychain, or deletes it.
pub(crate) struct GitHubTokenModal {
    action: GitHubTokenAction,
    host_input: Entity<InputField>,
    token_input: Option<Entity<InputField>>,
    error: Option<SharedString>,
    pending: Option<Task<()>>,
}

impl EventEmitter<DismissEvent> for GitHubTokenModal {}

impl ModalView for GitHubTokenModal {}

impl Focusable for GitHubTokenModal {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.token_input
            .as_ref()
            .unwrap_or(&self.host_input)
            .focus_handle(cx)
    }
}

impl GitHubTokenModal {
    pub(crate) fn toggle(
        workspace: &mut Workspace,
        action: GitHubTokenAction,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        if PullRequestStore::global(cx).is_none() {
            return;
        }
        let host = workspace
            .project()
            .read(cx)
            .active_repository(cx)
            .zip(PullRequestStore::global(cx))
            .and_then(|(repository, store)| store.read(cx).github_host(&repository))
            .unwrap_or_else(|| DEFAULT_HOST.into());
        workspace.toggle_modal(window, cx, |window, cx| {
            Self::new(action, &host, window, cx)
        });
    }

    fn new(
        action: GitHubTokenAction,
        host: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let host_input = cx.new(|cx| {
            let input = InputField::new(window, cx, DEFAULT_HOST)
                .label("Host")
                .tab_index(0);
            input.set_text(host, window, cx);
            input
        });
        let token_input = (action == GitHubTokenAction::SignIn).then(|| {
            cx.new(|cx| {
                InputField::new(window, cx, "ghp_… or github_pat_…")
                    .label("Token")
                    .masked(true)
                    .tab_index(1)
            })
        });
        Self {
            action,
            host_input,
            token_input,
            error: None,
            pending: None,
        }
    }

    fn confirm(&mut self, _: &menu::Confirm, _window: &mut Window, cx: &mut Context<Self>) {
        if self.pending.is_some() {
            return;
        }
        let Some(store) = PullRequestStore::global(cx) else {
            return;
        };
        let host = self.host_input.read(cx).text(cx);
        let task = match &self.token_input {
            Some(token_input) => {
                let token = token_input.read(cx).text(cx);
                store.update(cx, |store, cx| store.sign_in(&host, &token, cx))
            }
            None => store.update(cx, |store, cx| store.sign_out(&host, cx)),
        };
        self.error = None;
        self.pending = Some(cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.pending = None;
                match result {
                    Ok(()) => cx.emit(DismissEvent),
                    Err(error) => {
                        this.error = Some(format!("{error:#}").into());
                        cx.notify();
                    }
                }
            })
            .ok();
        }));
        cx.notify();
    }

    fn cancel(&mut self, _: &menu::Cancel, _window: &mut Window, cx: &mut Context<Self>) {
        cx.emit(DismissEvent);
    }
}

impl Render for GitHubTokenModal {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (headline, description, button_label) = match self.action {
            GitHubTokenAction::SignIn => (
                "Sign In to GitHub With a Token",
                "Zed saves the token in your system keychain and uses it for this host \
                 before GH_TOKEN, GITHUB_TOKEN and the GitHub CLI.",
                "Sign In",
            ),
            GitHubTokenAction::SignOut => (
                "Sign Out of GitHub",
                "Deletes the token saved in Zed for this host. Zed then uses GH_TOKEN, \
                 GITHUB_TOKEN or the GitHub CLI, if they have a token.",
                "Sign Out",
            ),
        };
        let is_pending = self.pending.is_some();

        v_flex()
            .key_context("GitHubTokenModal")
            .on_action(cx.listener(Self::confirm))
            .on_action(cx.listener(Self::cancel))
            .elevation_3(cx)
            .w(rems(28.))
            .child(
                Modal::new("github-token", None)
                    .header(
                        ModalHeader::new()
                            .headline(headline)
                            .show_dismiss_button(true),
                    )
                    .section(
                        Section::new().child(
                            v_flex()
                                .gap_2()
                                .child(
                                    Label::new(description)
                                        .size(LabelSize::Small)
                                        .color(Color::Muted),
                                )
                                .child(self.host_input.clone())
                                .children(self.token_input.clone())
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
                                Button::new("github-token-docs", "Help")
                                    .end_icon(
                                        Icon::new(IconName::ArrowUpRight)
                                            .size(IconSize::XSmall)
                                            .color(Color::Muted),
                                    )
                                    .on_click(|_, _, cx| {
                                        cx.open_url(&crate::pull_request_badge::connect_docs_url())
                                    }),
                            )
                            .end_slot(
                                Button::new("github-token-confirm", button_label)
                                    .style(ButtonStyle::Filled)
                                    .disabled(is_pending)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.confirm(&menu::Confirm, window, cx)
                                    })),
                            ),
                    ),
            )
    }
}
