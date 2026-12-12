use std::rc::Rc;

use agent_ui::ThreadId;
use agent_ui::archive_offer::ThreadArchiveOffer;
use agent_ui::thread_metadata_store::ThreadMetadataStore;
use github::{ArchiveOffer, PullRequestStore};
use gpui::{AnyElement, App, Entity, Subscription, WeakEntity, Window};
use ui::{AgentThreadStatus, Callout, ContextMenu, IconButton, PopoverMenu, Tooltip, prelude::*};
use workspace::MultiWorkspace;

use crate::{ListEntry, Sidebar};

/// Lets Thread views offer to archive their Thread through the sidebar.
pub(crate) fn init(cx: &mut App) {
    cx.set_global(ThreadArchiveOffer(Rc::new(|thread_id, _, cx| {
        cx.new(|cx| ArchiveOfferCallout::new(thread_id, cx)).into()
    })));
}

fn offer_title(offer: &ArchiveOffer) -> &'static str {
    if offer.pull_requests.len() == 1 {
        "This Thread's pull request has finished"
    } else {
        "Every pull request of this Thread has finished"
    }
}

fn offer_description(offer: &ArchiveOffer) -> String {
    if offer.warnings.is_empty() {
        return "Archive the Thread to move it out of the sidebar.".to_string();
    }
    let warnings = offer
        .warnings
        .iter()
        .map(|warning| warning.label())
        .collect::<Vec<_>>()
        .join("; ");
    format!("Not everything is on GitHub ({warnings}). You can archive the Thread anyway.")
}

fn decline(thread_id: ThreadId, cx: &mut App) {
    if let Some(store) = PullRequestStore::global(cx) {
        store.update(cx, |store, cx| store.dismiss_archive_offer(thread_id, cx));
    }
}

/// Archives the Thread with the sidebar of the window, as its Archive
/// button does.
fn archive(thread_id: ThreadId, window: &mut Window, cx: &mut App) {
    let sidebar = window
        .root::<MultiWorkspace>()
        .flatten()
        .and_then(|multi_workspace| {
            multi_workspace
                .read(cx)
                .sidebar()?
                .to_any()
                .downcast::<Sidebar>()
                .ok()
        });
    let Some(sidebar) = sidebar else {
        log::error!("no sidebar in this window to archive the Thread with");
        return;
    };
    // The archive may close the view that asked for it.
    window.defer(cx, move |window, cx| {
        sidebar.update(cx, |sidebar, cx| {
            sidebar.archive_offered_thread(thread_id, window, cx)
        });
    });
}

impl Sidebar {
    fn archive_offered_thread(
        &mut self,
        thread_id: ThreadId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let is_busy = self.contents.entries.iter().any(|entry| match entry {
            ListEntry::Thread(thread) => {
                thread.metadata.thread_id == thread_id
                    && matches!(
                        thread.status,
                        AgentThreadStatus::Running
                            | AgentThreadStatus::WaitingForConfirmation
                            | AgentThreadStatus::Unconfirmed
                    )
            }
            _ => false,
        });
        if is_busy {
            return;
        }
        let session_id = ThreadMetadataStore::global(cx)
            .read(cx)
            .entry(thread_id)
            .and_then(|metadata| metadata.session_id.clone());
        if let Some(session_id) = session_id {
            self.archive_thread(&session_id, window, cx);
        }
    }

    /// The archive offer on a Thread row: a button whose menu lists what
    /// archiving leaves behind, with Archive Thread and Not Now.
    pub(crate) fn render_archive_offer(
        &self,
        ix: usize,
        thread_id: ThreadId,
        status: AgentThreadStatus,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if !matches!(
            status,
            AgentThreadStatus::Completed | AgentThreadStatus::Error
        ) {
            return None;
        }
        let offer = PullRequestStore::global(cx)?
            .read(cx)
            .archive_offer(thread_id, cx)?;
        let sidebar = cx.entity().downgrade();
        let title = offer_title(&offer);
        Some(
            PopoverMenu::new(("thread-archive-offer-menu", ix))
                .trigger_with_tooltip(
                    IconButton::new(("thread-archive-offer", ix), IconName::Archive)
                        .icon_size(IconSize::XSmall)
                        .icon_color(Color::Accent),
                    Tooltip::text(format!("{title}. Archive it?")),
                )
                .menu(move |window, cx| {
                    let offer = offer.clone();
                    let sidebar = sidebar.clone();
                    Some(ContextMenu::build(window, cx, move |mut menu, _, _| {
                        menu = menu.header(offer_title(&offer));
                        for warning in &offer.warnings {
                            menu = menu.label(warning.label());
                        }
                        menu.separator()
                            .entry("Archive Thread", None, {
                                let sidebar = sidebar.clone();
                                move |window, cx| archive_from_row(&sidebar, thread_id, window, cx)
                            })
                            .entry("Not Now", None, move |_, cx| decline(thread_id, cx))
                    }))
                })
                .into_any_element(),
        )
    }
}

fn archive_from_row(
    sidebar: &WeakEntity<Sidebar>,
    thread_id: ThreadId,
    window: &mut Window,
    cx: &mut App,
) {
    let sidebar = sidebar.clone();
    window.defer(cx, move |window, cx| {
        sidebar
            .update(cx, |sidebar, cx| {
                sidebar.archive_offered_thread(thread_id, window, cx)
            })
            .ok();
    });
}

/// The archive offer in a Thread view.
struct ArchiveOfferCallout {
    thread_id: ThreadId,
    _subscription: Option<Subscription>,
}

impl ArchiveOfferCallout {
    fn new(thread_id: ThreadId, cx: &mut Context<Self>) -> Self {
        let subscription = PullRequestStore::global(cx)
            .map(|store: Entity<PullRequestStore>| cx.observe(&store, |_, _, cx| cx.notify()));
        Self {
            thread_id,
            _subscription: subscription,
        }
    }
}

impl Render for ArchiveOfferCallout {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let thread_id = self.thread_id;
        let offer = PullRequestStore::global(cx)
            .and_then(|store| store.read(cx).archive_offer(thread_id, cx));
        let Some(offer) = offer else {
            return div().into_any_element();
        };
        Callout::new()
            .severity(Severity::Info)
            .icon(IconName::Archive)
            .title(offer_title(&offer))
            .description(offer_description(&offer))
            .actions_slot(
                h_flex()
                    .gap_1()
                    .child(
                        Button::new("decline-archive-offer", "Not Now")
                            .label_size(LabelSize::Small)
                            .on_click(move |_, _, cx| decline(thread_id, cx)),
                    )
                    .child(
                        Button::new("accept-archive-offer", "Archive Thread")
                            .label_size(LabelSize::Small)
                            .style(ButtonStyle::Filled)
                            .on_click(move |_, window, cx| archive(thread_id, window, cx)),
                    ),
            )
            .into_any_element()
    }
}
