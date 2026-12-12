//! Lets Paired Devices, such as a phone running the mobile app, control this
//! Host's agent Threads over the user's tailnet.

mod acp_endpoint;
mod device_sessions;
mod host;
mod listener;
mod pair_device_modal;
mod pairing;
mod permissions;
mod persistence;
mod projects;
mod pull_requests;
mod session_config;
mod tailscale;
mod tailscale_admin;
mod thread_mirror;
mod threads;

#[cfg(test)]
mod paired_devices_tests;

use gpui::{App, AppContext as _, actions};
use settings::{RegisterSetting, Settings, SettingsContent};
use std::sync::Arc;
use workspace::Workspace;

pub use acp_endpoint::{
    AgentMessageResponse, AgentsRequest, AgentsResponse, AutoMergeState, AvailableAgent,
    ChangedFile, ChangedFilesRequest, ChangedFilesResponse, CheckLog, CheckState, ChecksRollup,
    DisableAutoMergeRequest, DiscussionMessageRequest, EnableAutoMergeRequest,
    FixChecksMessageRequest, KnownProject, MergeBlockReason, MergeBlocker, MergeMethod,
    MergeOptionsRequest, MergeOptionsResponse, MergePullRequestRequest, MessageQueueNotification,
    PermissionWithdrawnNotification, ProjectsRequest, ProjectsResponse, PullRequestActionResponse,
    PullRequestCheck, PullRequestChecksRequest, PullRequestChecksResponse, PullRequestComment,
    PullRequestDiscussionRequest, PullRequestDiscussionResponse, PullRequestRef, PullRequestState,
    PullRequestsRequest, PullRequestsResponse, QueuedMessage, RemoteHost, RemoteKind,
    ReplyToReviewConversationRequest, ResolveReviewConversationRequest, ReviewConversation,
    SetWakeOnFailedChecksRequest, SetWatchRequest, SetWatchResponse, ThreadPullRequest,
    ThreadPullRequestsNotification, ThreadStatusNotification, UnavailableProject,
    UnavailableReason, UnpushedCommits,
};
pub use host::{
    ConnectionRejected, DeviceId, Event, Host, ListenerState, PairedDevice, TailscaleSetup,
};
pub use listener::{CONNECT_PATH, PAIR_PATH};
pub use pair_device_modal::PairDeviceModal;
pub use pairing::{
    AuthKeyState, PAIRING_CODE_LIFETIME, PAIRING_PAYLOAD_VERSION, PairingError, PairingEvent,
    PairingPayload, PairingRequest, PairingResponse, PairingSession, PairingState,
};
pub use persistence::PairedDevicesDb;
#[cfg(any(test, feature = "test-support"))]
pub use tailscale::FakeTailscale;
pub use tailscale::{SystemTailscale, TailnetDevice, TailnetIdentity, Tailscale, TailscaleStatus};
pub use tailscale_admin::{
    ACCESS_CONTROLS_URL, AuthKey, OAUTH_CLIENT_SCOPES, OAuthClient, PAIRED_DEVICE_TAG,
    TRUST_CREDENTIALS_URL, tailnet_policy_snippet,
};
pub use threads::{REMOTE_PROJECT_UNAVAILABLE, ThreadStatus};

actions!(
    paired_devices,
    [
        /// Shows a QR code that the mobile app scans to pair a phone with this computer.
        PairDevice
    ]
);

#[derive(Clone, Copy, Debug, RegisterSetting)]
pub struct PairedDevicesSettings {
    pub port: u16,
}

impl Settings for PairedDevicesSettings {
    fn from_settings(content: &SettingsContent) -> Self {
        let paired_devices = content.paired_devices.as_ref().unwrap();
        Self {
            port: paired_devices.port.unwrap(),
        }
    }
}

pub fn init(cx: &mut App) {
    let host = cx.new(|cx| Host::new(Arc::new(SystemTailscale), PairedDevicesDb::global(cx), cx));
    Host::set_global(host, cx);

    cx.observe_new(|workspace: &mut Workspace, _window, _cx| {
        workspace.register_action(|workspace, _: &PairDevice, window, cx| {
            PairDeviceModal::toggle(workspace, window, cx);
        });
    })
    .detach();
}
