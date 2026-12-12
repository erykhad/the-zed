use crate::{Host, respond};
use agent_client_protocol::{
    JsonRpcRequest, JsonRpcResponse, UntypedMessage,
    v2::{Responder, schema as acp},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::Arc;

/// `_zed/restart_when_idle`: the Host exits as soon as no Thread is running
/// or waiting, even with clients Attached. They Attach again through
/// `remote_server attach`, which starts the newest installed binary.
pub const RESTART_WHEN_IDLE_METHOD: &str = "_zed/restart_when_idle";

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonRpcRequest)]
#[request(method = "_zed/restart_when_idle", response = RestartWhenIdleResponse)]
pub struct RestartWhenIdleRequest {}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonRpcResponse)]
pub struct RestartWhenIdleResponse {}

/// Which version the Host runs, sent to each client in its `initialize`
/// response under `_meta.zed.host`. A Host that sends none predates it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostVersion {
    pub version: String,
    /// The newest version installed for the Host's channel, when it's newer
    /// than the Host's own: a Host restarted now would run it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub newer_installed_version: Option<String>,
}

impl HostVersion {
    pub fn from_initialize_response(response: &acp::InitializeResponse) -> Option<Self> {
        let host = response.meta.as_ref()?.get("zed")?.get("host")?;
        serde_json::from_value(host.clone()).ok()
    }
}

pub(crate) type VersionSource = Arc<dyn Fn() -> HostVersion + Send + Sync>;

impl Host {
    /// Sets how the Host finds its version for each client that initializes.
    /// It's asked again each time, since newer versions can be installed
    /// while the Host runs.
    pub fn set_version_source(&self, source: impl Fn() -> HostVersion + Send + Sync + 'static) {
        self.state().version_source = Some(Arc::new(source));
    }

    pub(crate) fn version(&self) -> Option<HostVersion> {
        let source = self.state().version_source.clone()?;
        Some(source())
    }

    /// Makes the Host exit as soon as no Thread is running or waiting, even
    /// with clients Attached. Until then it keeps working normally.
    pub fn restart_when_idle(&self) {
        let mut state = self.state();
        if !state.restart_requested {
            log::info!("restarting the Host once no Thread is running or waiting");
        }
        state.restart_requested = true;
        state.lifecycle_changed();
    }

    /// Gives the responder back for a request that isn't
    /// `_zed/restart_when_idle`.
    pub(crate) fn handle_restart_request(
        &self,
        request: &UntypedMessage,
        responder: Responder,
    ) -> Option<Responder> {
        if request.method() != RESTART_WHEN_IDLE_METHOD {
            return Some(responder);
        }
        self.restart_when_idle();
        respond(responder, Ok(json!({})));
        None
    }
}

/// Adds the Host's version to an `initialize` response for a client.
pub(crate) fn with_version(mut response: Value, version: Option<&HostVersion>) -> Value {
    let Some(version) = version else {
        return response;
    };
    let version = match serde_json::to_value(version) {
        Ok(version) => version,
        Err(error) => {
            log::warn!("couldn't report the Host's version: {error}");
            return response;
        }
    };
    // An agent's `_meta` that isn't an object breaks ACP; leave it alone.
    if let Some(response_fields) = response.as_object_mut()
        && let Some(meta) = response_fields
            .entry("_meta")
            .or_insert_with(|| json!({}))
            .as_object_mut()
        && let Some(zed) = meta
            .entry("zed")
            .or_insert_with(|| json!({}))
            .as_object_mut()
    {
        zed.insert("host".into(), version);
    }
    response
}
