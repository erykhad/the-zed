use crate::Host;
use agent_client_protocol::v2::schema as acp;
use serde_json::{Value, json};

/// A new random Host id. A Host makes one when it first opens its records
/// and keeps it there, in its user-only folder, so it stays the same across
/// restarts and differs per user and release channel.
pub(crate) fn new_host_id() -> String {
    format!("{:032x}", rand::random::<u128>())
}

/// The id of the Host that answered `initialize`, under `_meta.zed.hostId`.
/// Clients group by it, so one machine reached through several connections
/// is one Host. `None` for a Host from before it was reported.
pub fn host_id_from_initialize_response(response: &acp::InitializeResponse) -> Option<String> {
    let host_id = response.meta.as_ref()?.get("zed")?.get("hostId")?;
    host_id.as_str().map(str::to_owned)
}

impl Host {
    pub(crate) fn id(&self) -> &str {
        &self.0.records.host_id
    }
}

/// Adds the Host's id to an `initialize` response for a client.
pub(crate) fn with_host_id(mut response: Value, host_id: &str) -> Value {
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
        zed.insert("hostId".into(), host_id.into());
    }
    response
}
