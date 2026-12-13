use crate::{Host, zed_meta};
use agent_client_protocol::v2::schema as acp;
use serde_json::Value;

/// Which Host a client reached. Clients group by it, so one machine reached
/// through several connections is one Host.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HostId(String);

impl HostId {
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A new random Host id. A Host makes one when it first opens its records
/// and keeps it there, in its user-only folder, so it stays the same across
/// restarts and differs per user and release channel.
pub(crate) fn new_host_id() -> HostId {
    HostId(format!("{:032x}", rand::random::<u128>()))
}

/// The id of the Host that answered `initialize`, under `_meta.zed.hostId`.
/// Clients group by it, so one machine reached through several connections
/// is one Host. `None` for a Host from before it was reported.
pub fn host_id_from_initialize_response(response: &acp::InitializeResponse) -> Option<HostId> {
    let host_id = zed_meta::field(response.meta.as_ref(), zed_meta::HOST_ID)?;
    host_id.as_str().map(HostId::new)
}

impl Host {
    pub(crate) fn id(&self) -> &HostId {
        &self.0.records.host_id
    }
}

/// Adds the Host's id to an `initialize` response for a client.
pub(crate) fn with_host_id(mut response: Value, host_id: &HostId) -> Value {
    zed_meta::insert(&mut response, zed_meta::HOST_ID, host_id.as_str().into());
    response
}
