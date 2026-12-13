//! The fields Zed and the Host exchange under ACP's `_meta.zed`. Both sides
//! use these names, so a writer and its reader can't drift apart.

use agent_client_protocol::v2::schema as acp;
use serde_json::{Value, json};

pub const ZED: &str = "zed";
/// `initialize`: the agent a client connection Attaches to.
pub const AGENT: &str = "agent";
/// `initialize`: the client is a Thread list client.
pub const THREAD_LIST: &str = "threadList";
/// `session/list`: asks for the agent's own sessions, not the Host's Threads.
pub const AGENT_SESSIONS: &str = "agentSessions";
/// `session/new` and `session/resume`, and session list entries: Zed's
/// Thread id.
pub const THREAD_ID: &str = "threadId";
/// Resume response: which turns the replay covered.
pub const REPLAY: &str = "replay";
/// `initialize` response: the Host's id.
pub const HOST_ID: &str = "hostId";
/// `initialize` response: the Host's version.
pub const HOST: &str = "host";
/// Session list entries and `_zed/thread_record`: the Thread's GitHub fields.
pub const GITHUB: &str = "github";

/// A `_meta` holding only `_meta.zed.<key>`.
pub fn meta(key: &str, value: impl Into<Value>) -> acp::Meta {
    acp::Meta::from_iter([(ZED.to_owned(), json!({ key: value.into() }))])
}

/// `_meta.zed.<key>` of a `_meta`.
pub fn field<'a>(meta: Option<&'a acp::Meta>, key: &str) -> Option<&'a Value> {
    meta?.get(ZED)?.get(key)
}

/// `_meta.zed.<key>` of a message's params.
pub fn param<'a>(params: &'a Value, key: &str) -> Option<&'a Value> {
    params.get("_meta")?.get(ZED)?.get(key)
}

/// Sets `_meta.zed.<key>` in a JSON message, such as an `initialize`
/// response the Host passes on.
pub(crate) fn insert(message: &mut Value, key: &str, value: Value) {
    // An agent's `_meta` that isn't an object breaks ACP; leave it alone.
    if let Some(fields) = message.as_object_mut()
        && let Some(meta) = fields
            .entry("_meta")
            .or_insert_with(|| json!({}))
            .as_object_mut()
        && let Some(zed) = meta.entry(ZED).or_insert_with(|| json!({})).as_object_mut()
    {
        zed.insert(key.into(), value);
    }
}
