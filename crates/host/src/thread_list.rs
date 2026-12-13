//! The Thread list: what a Zed app's sidebar shows of a Host. A client that
//! initializes with `_meta.zed.threadList: true` Attaches to no agent: it
//! lists every Thread on the Host, of every agent, without a replay, and the
//! Host tells it whenever a Thread is created, removed, or its status,
//! title, archived state or GitHub fields change. It counts as Attached for
//! the Host's exit rules, so a Zed window open on the remote keeps the Host
//! up.

use crate::{
    AgentId, ClientId, Host, HostState, HostThreadStatus, ThreadKey, keeps_host_up,
    pull_requests::ThreadGitHub,
    records::{ThreadRecordNotification, session_entry},
    respond, zed_meta,
};
use agent_client_protocol::{
    Client, Error, ErrorCode, JsonRpcNotification, UntypedMessage,
    schema::ProtocolVersion,
    v2::{self, Responder, schema as acp},
};
use collections::HashMap;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::{collections::BTreeMap, path::PathBuf};

/// How many Threads one `session/list` page of a Thread list holds.
const PAGE_SIZE: usize = 200;

/// Sent when a Thread's record is removed, to Thread list clients and the
/// agent's other clients. `agent` names the Thread's agent for Thread list
/// clients.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonRpcNotification)]
#[notification(method = "_zed/thread_removed")]
#[serde(rename_all = "camelCase")]
pub struct ThreadRemovedNotification {
    pub session_id: acp::SessionId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
}

/// Whether an `initialize` request comes from a Thread list client.
pub(crate) fn is_thread_list_initialize(params: &Value) -> bool {
    zed_meta::param(params, zed_meta::THREAD_LIST) == Some(&Value::Bool(true))
}

/// Whether a `session/list` from a client of an agent asks for the agent's
/// own sessions (`_meta.zed.agentSessions: true`) rather than the Host's
/// Threads.
pub(crate) fn asks_for_agent_sessions(params: &Value) -> bool {
    zed_meta::param(params, zed_meta::AGENT_SESSIONS) == Some(&Value::Bool(true))
}

/// A Thread as a Thread list client gets it, in `session/list` and in
/// `_zed/thread_record`. It's a `session/list` entry that also names its
/// agent under `_meta.zed.agent`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListedThread {
    pub session_id: acp::SessionId,
    pub cwd: PathBuf,
    #[serde(default)]
    pub additional_directories: Vec<PathBuf>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub updated_at: Option<String>,
    #[serde(default)]
    pub archived: bool,
    #[serde(rename = "_meta")]
    pub meta: ListedThreadMeta,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ListedThreadMeta {
    pub zed: ListedThreadDetails,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListedThreadDetails {
    pub agent: String,
    pub status: HostThreadStatus,
    #[serde(default)]
    pub resets_at: Option<chrono::DateTime<chrono::Utc>>,
    #[serde(default)]
    pub reset_time_unknown: bool,
    /// The id the creating Zed app gave the Thread, if it sent one.
    #[serde(default)]
    pub thread_id: Option<String>,
    #[serde(default)]
    pub created_at: Option<String>,
    #[serde(default)]
    pub interacted_at: Option<String>,
    /// For each of the Thread's folders inside a git repository, the same
    /// folder in the repository's main checkout.
    #[serde(default)]
    pub main_checkouts: BTreeMap<PathBuf, PathBuf>,
    /// Fields this Zed may not know, such as `github`.
    #[serde(flatten)]
    pub other: Map<String, Value>,
}

impl ListedThread {
    pub fn from_value(value: Value) -> serde_json::Result<Self> {
        serde_json::from_value(value)
    }
}

#[derive(Default)]
pub(crate) struct ThreadList {
    clients: HashMap<ClientId, v2::ConnectionTo<Client>>,
    /// What Thread list clients were last told about each Thread.
    sent: HashMap<ThreadKey, ListedFields>,
    page_size: Option<usize>,
}

impl ThreadList {
    pub(crate) fn has_clients(&self) -> bool {
        !self.clients.is_empty()
    }

    pub(crate) fn connections(&self) -> impl Iterator<Item = v2::ConnectionTo<Client>> + '_ {
        self.clients.values().cloned()
    }

    pub(crate) fn remove_client(&mut self, client_id: ClientId) {
        self.clients.remove(&client_id);
    }
}

/// The parts of a listed Thread whose change Thread list clients hear
/// about. The update time changes with every update, so it's sent along
/// with these but doesn't cause a send by itself.
#[derive(PartialEq)]
struct ListedFields {
    status: crate::ThreadStatusNotification,
    title: Option<String>,
    archived: bool,
    interacted_at: Option<chrono::DateTime<chrono::Utc>>,
    github: ThreadGitHub,
    main_checkouts: BTreeMap<String, String>,
}

impl Host {
    pub(crate) fn is_thread_list_client(&self, client_id: ClientId) -> bool {
        self.state().thread_list.clients.contains_key(&client_id)
    }

    /// Makes a Thread list's `session/list` pages hold `page_size` Threads,
    /// so tests can list in several pages.
    pub fn set_thread_list_page_size(&self, page_size: usize) {
        self.state().thread_list.page_size = Some(page_size.max(1));
    }

    /// Whether `session/delete` from a client of the agent is about a Thread
    /// the Host has a record of, which the Host deletes itself.
    pub(crate) fn has_record(&self, thread_key: &ThreadKey) -> bool {
        self.state()
            .threads
            .get(thread_key)
            .is_some_and(|thread| thread.record.is_some())
    }

    /// Removes a Thread's record, log and queue, and tells every other client
    /// about it. The agent deletes its own session too when it can. A Thread
    /// that's running or waiting for an answer isn't deleted.
    pub(crate) fn delete_thread(
        &self,
        client_id: ClientId,
        thread_key: ThreadKey,
        request: UntypedMessage,
        responder: Responder,
    ) {
        let agent_deletes = {
            let mut state = self.state();
            let Some(thread) = state
                .threads
                .get(&thread_key)
                .filter(|thread| thread.record.is_some())
            else {
                respond(
                    responder,
                    Err(Error::new(
                        ErrorCode::RESOURCE_NOT_FOUND,
                        format!("There's no Thread with session {}", thread_key.session_id),
                    )),
                );
                return;
            };
            if keeps_host_up(thread.status_notification(&thread_key.session_id).status) {
                respond(
                    responder,
                    Err(Error::invalid_request()
                        .data("Stop the Thread and answer its prompts before deleting it")),
                );
                return;
            }
            let number = thread.number;
            state.threads.remove(&thread_key);
            state.message_queues.remove(&thread_key);
            state.main_checkout_reads.remove(&thread_key);
            self.0.records.delete_thread(number, &thread_key);
            let notification = ThreadRemovedNotification {
                session_id: thread_key.session_id.clone(),
                agent: None,
            };
            let recipients = state
                .clients
                .iter()
                .filter(|(other_id, client)| {
                    **other_id != client_id && client.agent_id == thread_key.agent_id
                })
                .map(|(_, client)| client.connection.clone());
            for connection in recipients {
                if let Err(error) = connection.send_notification(notification.clone()) {
                    log::debug!("couldn't tell a client a Thread was removed: {error}");
                }
            }
            state.send_thread_list_changes();
            state
                .initialized_agents
                .get(&thread_key.agent_id)
                .is_some_and(|agent| {
                    agent
                        .response
                        .pointer("/capabilities/session/delete")
                        .is_some_and(|delete| !delete.is_null())
                })
        };
        if agent_deletes {
            self.forward_client_request(client_id, &thread_key.agent_id, None, request, responder);
        } else {
            respond(responder, Ok(json!({})));
        }
    }

    pub(crate) fn initialize_thread_list_client(
        &self,
        client_id: ClientId,
        responder: Responder,
        connection: v2::ConnectionTo<Client>,
    ) {
        let version = self.version();
        let response = serde_json::to_value(acp::InitializeResponse::new(
            ProtocolVersion::V2,
            acp::Implementation::new("zed-host", env!("CARGO_PKG_VERSION")),
        ))
        .map(|response| crate::restart::with_version(response, version.as_ref()))
        .map(|response| crate::host_id::with_host_id(response, self.id()))
        .map_err(Error::from);
        let mut state = self.state();
        // Clients already listing hear about every change first, so that what
        // they were told is what every Thread is now. A new client gets that
        // from its `session/list`, not as changes.
        state.send_thread_list_changes();
        if !state.thread_list.has_clients() {
            let current = state
                .threads
                .keys()
                .filter_map(|thread_key| {
                    Some((thread_key.clone(), state.listed_fields(thread_key)?))
                })
                .collect();
            state.thread_list.sent = current;
        }
        state
            .thread_list
            .clients
            .insert(client_id, connection.clone());
        respond(responder, response);
        crate::notices::send_notices(&connection, &state.notices);
    }

    /// Answers a Thread list client. Its renames and archives name the
    /// Thread's agent under `agent`.
    pub(crate) fn handle_thread_list_request(&self, request: UntypedMessage, responder: Responder) {
        match request.method() {
            "session/list" => {
                let mut state = self.state();
                // Clients already listing hear about every change before the
                // new one gets the list, so all of them agree from here on.
                state.send_thread_list_changes();
                respond(responder, Ok(state.listed_threads(request.params())));
            }
            crate::RENAME_THREAD_METHOD | crate::ARCHIVE_THREAD_METHOD => {
                let Some(agent_id) = request
                    .params()
                    .get("agent")
                    .and_then(Value::as_str)
                    .map(AgentId::from)
                else {
                    respond(
                        responder,
                        Err(Error::invalid_params().data("Name the Thread's agent under agent")),
                    );
                    return;
                };
                if let Some(responder) = self.handle_record_request(&agent_id, &request, responder)
                {
                    respond(responder, Err(Error::method_not_found()));
                }
            }
            crate::RESTART_WHEN_IDLE_METHOD => {
                if let Some(responder) = self.handle_restart_request(&request, responder) {
                    respond(responder, Err(Error::method_not_found()));
                }
            }
            _ => respond(responder, Err(Error::method_not_found())),
        }
    }
}

impl HostState {
    /// One page of the Thread list. The cursor is the number of the last
    /// Thread on the page before.
    fn listed_threads(&self, params: &Value) -> Value {
        let cwd = params.get("cwd").filter(|cwd| !cwd.is_null());
        let after = params
            .get("cursor")
            .and_then(Value::as_str)
            .and_then(|cursor| cursor.parse::<u64>().ok());
        let mut threads = self
            .threads
            .iter()
            .filter(|(_, thread)| {
                after.is_none_or(|after| thread.number > after)
                    && thread.record.as_ref().is_some_and(|record| {
                        cwd.is_none_or(|cwd| record.location.get("cwd") == Some(cwd))
                    })
            })
            .collect::<Vec<_>>();
        threads.sort_by_key(|(_, thread)| thread.number);
        let page_size = self.thread_list.page_size.unwrap_or(PAGE_SIZE);
        let next_cursor = (threads.len() > page_size)
            .then(|| threads.get(page_size - 1))
            .flatten()
            .map(|(_, thread)| thread.number.to_string());
        let sessions = threads
            .into_iter()
            .take(page_size)
            .filter_map(|(thread_key, _)| self.listed_thread(thread_key))
            .collect::<Vec<_>>();
        match next_cursor {
            Some(next_cursor) => json!({ "sessions": sessions, "nextCursor": next_cursor }),
            None => json!({ "sessions": sessions }),
        }
    }

    fn listed_thread(&self, thread_key: &ThreadKey) -> Option<Value> {
        let mut session = session_entry(thread_key, self.threads.get(thread_key)?)?;
        if let Some(zed) = session
            .pointer_mut("/_meta/zed")
            .and_then(Value::as_object_mut)
        {
            zed.insert("agent".into(), json!(thread_key.agent_id.as_str()));
        }
        Some(session)
    }

    fn listed_fields(&self, thread_key: &ThreadKey) -> Option<ListedFields> {
        let thread = self.threads.get(thread_key)?;
        let record = thread.record.as_ref()?;
        let title = record.rename.clone().or_else(|| {
            thread
                .log
                .session_info("title")
                .and_then(Value::as_str)
                .map(str::to_string)
        });
        Some(ListedFields {
            status: thread.status_notification(&thread_key.session_id),
            title,
            archived: record.archived,
            interacted_at: record.interacted_at,
            github: thread.pull_requests.github.clone(),
            main_checkouts: record.main_checkouts.clone(),
        })
    }

    /// Tells Thread list clients about every Thread created or changed since
    /// they were last told. Runs whenever the Host's lifecycle may have
    /// changed, which every status change goes through.
    pub(crate) fn send_thread_list_changes(&mut self) {
        if !self.thread_list.has_clients() {
            self.thread_list.sent.clear();
            return;
        }
        let removed = self
            .thread_list
            .sent
            .keys()
            .filter(|thread_key| {
                self.threads
                    .get(thread_key)
                    .is_none_or(|thread| thread.record.is_none())
            })
            .cloned()
            .collect::<Vec<_>>();
        for thread_key in removed {
            self.thread_list.sent.remove(&thread_key);
            let notification = ThreadRemovedNotification {
                session_id: thread_key.session_id.clone(),
                agent: Some(thread_key.agent_id.as_str().to_string()),
            };
            for connection in self.thread_list.clients.values() {
                if let Err(error) = connection.send_notification(notification.clone()) {
                    log::debug!("couldn't tell a Thread list a Thread was removed: {error}");
                }
            }
        }
        let mut changed = Vec::new();
        for thread_key in self.threads.keys() {
            let Some(fields) = self.listed_fields(thread_key) else {
                continue;
            };
            if self.thread_list.sent.get(thread_key) != Some(&fields) {
                changed.push((thread_key.clone(), fields));
            }
        }
        for (thread_key, fields) in changed {
            if let Some(session) = self.listed_thread(&thread_key) {
                let notification = ThreadRecordNotification { session };
                for connection in self.thread_list.clients.values() {
                    if let Err(error) = connection.send_notification(notification.clone()) {
                        log::debug!("couldn't send a Thread to a Thread list: {error}");
                    }
                }
            }
            self.thread_list.sent.insert(thread_key, fields);
        }
    }

    /// Tells every other client of the agent about a Thread one of them just
    /// created, as a `_zed/thread_record`.
    pub(crate) fn announce_new_thread(&self, thread_key: &ThreadKey, creator: ClientId) {
        let Some(session) = self
            .threads
            .get(thread_key)
            .and_then(|thread| session_entry(thread_key, thread))
        else {
            return;
        };
        let notification = ThreadRecordNotification { session };
        let recipients = self
            .clients
            .iter()
            .filter(|(client_id, client)| {
                **client_id != creator && client.agent_id == thread_key.agent_id
            })
            .map(|(_, client)| client.connection.clone());
        for connection in recipients {
            if let Err(error) = connection.send_notification(notification.clone()) {
                log::debug!("couldn't announce a new Thread: {error}");
            }
        }
    }
}
