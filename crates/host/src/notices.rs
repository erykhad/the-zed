use crate::Host;
use agent_client_protocol::{Client, JsonRpcNotification, v2};
use serde::{Deserialize, Serialize};

/// Something about the Host itself that clients should tell the user. A
/// client must read a notice it doesn't know as `Unknown`, so that a newer
/// Host can add notices.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HostNotice {
    /// systemd-logind ends this user's processes, the Host among them, when
    /// their last session ends. `loginctl enable-linger` keeps the Host up.
    LogindKillsHost,
    #[serde(other)]
    Unknown,
}

/// `_zed/host_notice`: sent to each client after it initializes, and to
/// every client when the Host adds a notice.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonRpcNotification)]
#[notification(method = "_zed/host_notice")]
pub struct HostNoticeNotification {
    #[serde(flatten)]
    pub notice: HostNotice,
}

impl Host {
    pub fn add_notice(&self, notice: HostNotice) {
        let recipients = {
            let mut state = self.state();
            if state.notices.contains(&notice) {
                return;
            }
            state.notices.push(notice.clone());
            state
                .clients
                .values()
                .map(|client| client.connection.clone())
                .chain(state.thread_list.connections())
                .collect::<Vec<_>>()
        };
        for connection in recipients {
            send_notice(&connection, notice.clone());
        }
    }
}

pub(crate) fn send_notices(connection: &v2::ConnectionTo<Client>, notices: &[HostNotice]) {
    for notice in notices {
        send_notice(connection, notice.clone());
    }
}

fn send_notice(connection: &v2::ConnectionTo<Client>, notice: HostNotice) {
    if let Err(error) = connection.send_notification(HostNoticeNotification { notice }) {
        log::debug!("couldn't send a Host notice: {error}");
    }
}
