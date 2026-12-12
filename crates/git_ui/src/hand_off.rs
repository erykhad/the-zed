//! Hand-off buttons and the Thread picker, over the pull request store's
//! target rules and `agent_ui`'s delivery.

use agent_ui::ThreadId;
use agent_ui::hand_off::{HandOffDestination, focused_thread, hand_off};
use github::{HandOff, HandOffTarget, PullRequestStore};
use gpui::Entity;
use ui::{ButtonLike, ContextMenu, PopoverMenu, SplitButton, prelude::*};
use workspace::Workspace;

/// Delivers a hand-off to the Thread it started from, else the focused
/// Thread if it can take it, else the only one that can. With several, the
/// user picks; that choice is remembered for the subject.
pub(crate) fn deliver(
    workspace: Entity<Workspace>,
    hand_off_message: HandOff,
    started_from: Option<ThreadId>,
    window: &mut Window,
    cx: &mut App,
) {
    let focused = focused_thread(&workspace, cx);
    match hand_off_message.target(started_from, focused) {
        HandOffTarget::Thread(thread_id) => hand_off(
            &workspace,
            HandOffDestination::Thread(thread_id),
            hand_off_message.message_for(thread_id).to_string(),
            window,
            cx,
        ),
        HandOffTarget::NewThread => deliver_to_new_thread(workspace, hand_off_message, window, cx),
        HandOffTarget::Pick => pick_thread(workspace, hand_off_message, window, cx),
    }
}

/// Puts the hand-off into a New Thread in its folder.
pub(crate) fn deliver_to_new_thread(
    workspace: Entity<Workspace>,
    hand_off_message: HandOff,
    window: &mut Window,
    cx: &mut App,
) {
    hand_off(
        &workspace,
        HandOffDestination::NewThread {
            folder: hand_off_message.folder,
        },
        hand_off_message.message,
        window,
        cx,
    );
}

fn pick_thread(
    workspace: Entity<Workspace>,
    hand_off_message: HandOff,
    window: &mut Window,
    cx: &mut App,
) {
    let agent_server_store = workspace
        .read(cx)
        .project()
        .read(cx)
        .agent_server_store()
        .clone();
    let mut options = hand_off_message
        .threads
        .iter()
        .map(|thread| {
            let agent = agent_server_store
                .read(cx)
                .agent_display_name(&thread.agent_id)
                .unwrap_or_else(|| thread.agent_id.0.clone());
            SharedString::from(format!("{} · {agent}", thread.title))
        })
        .collect::<Vec<_>>();
    options.push("New Thread".into());

    let choice = crate::picker_prompt::prompt(
        "Hand off to which Thread?",
        options,
        workspace.downgrade(),
        window,
        cx,
    );
    let workspace_handle = workspace.downgrade();
    window
        .spawn(cx, async move |cx| {
            let Some(index) = choice.await else {
                return;
            };
            cx.update(|window, cx| {
                let Some(workspace) = workspace_handle.upgrade() else {
                    return;
                };
                match hand_off_message.threads.get(index) {
                    Some(thread) => {
                        let thread_id = thread.thread_id;
                        if let Some(store) = PullRequestStore::global(cx) {
                            store.update(cx, |store, cx| {
                                store.remember_hand_off_thread(
                                    &hand_off_message.subject,
                                    thread_id,
                                    cx,
                                )
                            });
                        }
                        hand_off(
                            &workspace,
                            HandOffDestination::Thread(thread_id),
                            hand_off_message.message_for(thread_id).to_string(),
                            window,
                            cx,
                        );
                    }
                    None => deliver_to_new_thread(workspace, hand_off_message, window, cx),
                }
            })
            .ok();
        })
        .detach();
}

/// A hand-off button with a dropdown that offers New Thread instead.
/// `on_hand_off` gets whether New Thread was chosen.
pub(crate) fn render_hand_off_button(
    id: impl Into<SharedString>,
    label: &'static str,
    disabled: bool,
    on_hand_off: impl Fn(bool, &mut Window, &mut App) + 'static,
) -> SplitButton {
    let id = id.into();
    let on_hand_off = std::rc::Rc::new(on_hand_off);
    let menu = PopoverMenu::new(SharedString::from(format!("{id}-menu")))
        .trigger(
            crate::render_split_button_chevron_trigger(
                SharedString::from(format!("{id}-chevron")),
                false,
            )
            .disabled(disabled),
        )
        .menu({
            let on_hand_off = on_hand_off.clone();
            move |window, cx| {
                let on_hand_off = on_hand_off.clone();
                Some(ContextMenu::build(window, cx, move |menu, _, _| {
                    menu.entry("New Thread", None, move |window, cx| {
                        on_hand_off(true, window, cx)
                    })
                }))
            }
        });
    SplitButton::new(
        ButtonLike::new_rounded_left(id)
            .size(ButtonSize::Compact)
            .disabled(disabled)
            .child(Label::new(label).size(LabelSize::Small).mx_0p5())
            .on_click(move |_, window, cx| on_hand_off(false, window, cx)),
        menu.into_any_element(),
    )
}
