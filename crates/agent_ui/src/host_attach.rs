//! Zed's side of Threads that run in a remote's Host (ADR 0012). Zed
//! Attaches to them through an ACP v2 connection, and closing a view or
//! quitting only Detaches.

use acp_thread::AgentConnection;
use agent_servers::{AcpV2Connection, HostNotice};
use gpui::{App, AppContext as _, Entity, Global, SharedString};
use project::Project;
use remote::RemoteConnectionIdentity;
use std::rc::Rc;
use workspace::{
    Workspace,
    notifications::{NotificationId, simple_message_notification::MessageNotification},
};

/// The connection, when its agent runs in a Host.
pub(crate) fn host_connection(
    connection: &Rc<dyn AgentConnection>,
) -> Option<Rc<AcpV2Connection>> {
    connection
        .clone()
        .downcast::<AcpV2Connection>()
        .filter(|connection| connection.host().is_some())
}

pub(crate) fn is_host_connection(connection: &Rc<dyn AgentConnection>) -> bool {
    host_connection(connection).is_some()
}

/// Host notices already shown, by the remote they're about. Each shows once
/// per remote, however many connections report it.
#[derive(Default)]
struct ShownHostNotices(Vec<(Option<RemoteConnectionIdentity<'static>>, HostNotice)>);

impl Global for ShownHostNotices {}

pub(crate) fn show_host_notice(
    notice: &HostNotice,
    project: &Entity<Project>,
    workspace: &Entity<Workspace>,
    cx: &mut App,
) {
    let message: SharedString = match notice {
        HostNotice::LogindKillsHost => "Agent Threads on this remote stop when you disconnect: \
            systemd-logind ends your processes when your last session ends. Run \
            `loginctl enable-linger` on the remote to keep them running."
            .into(),
        HostNotice::Unknown => return,
    };
    let remote = project
        .read(cx)
        .remote_connection_identity(cx)
        .map(RemoteConnectionIdentity::into_owned);
    let shown = &mut cx.default_global::<ShownHostNotices>().0;
    let key = (remote, notice.clone());
    if shown.contains(&key) {
        return;
    }
    let (remote, _) = &key;
    let id = NotificationId::composite::<ShownHostNotices>(SharedString::from(format!(
        "{remote:?}-{notice:?}"
    )));
    shown.push(key);
    workspace.update(cx, |workspace, cx| {
        workspace.show_notification(id, cx, |cx| {
            cx.new(|cx| MessageNotification::new(message.clone(), cx))
        });
    });
}
