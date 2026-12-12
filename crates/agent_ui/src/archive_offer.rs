use std::rc::Rc;

use gpui::{AnyView, App, Global, Window};

use crate::ThreadId;

/// Builds the view in a Thread view that offers to archive the Thread once
/// its pull requests have finished. The sidebar sets it, because it owns
/// the Thread archive flow and agent_ui can't depend on it.
pub struct ThreadArchiveOffer(pub Rc<dyn Fn(ThreadId, &mut Window, &mut App) -> AnyView>);

impl Global for ThreadArchiveOffer {}

pub(crate) fn archive_offer_view(
    thread_id: ThreadId,
    window: &mut Window,
    cx: &mut App,
) -> Option<AnyView> {
    let build = cx.try_global::<ThreadArchiveOffer>()?.0.clone();
    Some(build(thread_id, window, cx))
}
