//! Thread records: what the Host keeps about each of its Threads, saved in a
//! SQLite file so they outlive the Host process. Every session update is
//! saved as it's recorded, so a restarted Host replays a Thread without the
//! agent.

use crate::{
    AgentId, Host, InitializedAgent, LaunchDescription, LiveSession, RunningAgent, Thread,
    ThreadKey,
    host_id::{HostId, new_host_id},
    respond,
    thread_log::ThreadLog,
    zed_meta,
};
use agent_client_protocol::{
    Error, ErrorCode, JsonRpcNotification, JsonRpcRequest, JsonRpcResponse, UntypedMessage,
    v2::{Responder, schema as acp},
};
use anyhow::{Context as _, Result};
use chrono::{DateTime, Utc};
use futures::FutureExt as _;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sqlez::{
    connection::Connection,
    domain::Domain,
    thread_safe_connection::{ThreadSafeConnection, ThreadSafeConnectionBuilder},
};
use std::{collections::BTreeMap, path::Path, sync::Arc};
use util::ResultExt as _;

pub const RENAME_THREAD_METHOD: &str = "_zed/rename_thread";
pub const ARCHIVE_THREAD_METHOD: &str = "_zed/archive_thread";

/// `_zed/rename_thread`: renames a Thread for every client. Sent to every
/// client of the agent as a `_zed/thread_record`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonRpcRequest)]
#[request(method = "_zed/rename_thread", response = ThreadRecordResponse)]
#[serde(rename_all = "camelCase")]
pub struct RenameThreadRequest {
    pub session_id: acp::SessionId,
    /// `None` drops the rename, so the agent's own title shows again.
    #[serde(default)]
    pub title: Option<String>,
}

/// `_zed/archive_thread`: archives or unarchives a Thread for every client.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonRpcRequest)]
#[request(method = "_zed/archive_thread", response = ThreadRecordResponse)]
#[serde(rename_all = "camelCase")]
pub struct ArchiveThreadRequest {
    pub session_id: acp::SessionId,
    pub archived: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonRpcResponse)]
pub struct ThreadRecordResponse {}

/// `_zed/thread_record`: a Thread's record changed. `session` has the shape
/// of a `session/list` entry.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonRpcNotification)]
#[notification(method = "_zed/thread_record")]
pub struct ThreadRecordNotification {
    pub session: Value,
}

/// What the Host keeps about a Thread besides its session updates.
#[derive(Clone, Debug)]
pub(crate) struct ThreadRecord {
    /// The id the creating Zed app gave the Thread, so that every Zed app
    /// uses the same one.
    pub(crate) zed_thread_id: Option<String>,
    /// The session's `cwd` and `additionalDirectories`.
    pub(crate) location: Map<String, Value>,
    /// The launch the agent ran with when the Thread started, reused
    /// whenever the Host relaunches it for this Thread.
    pub(crate) launch: LaunchDescription,
    pub(crate) rename: Option<String>,
    pub(crate) archived: bool,
    pub(crate) created_at: DateTime<Utc>,
    pub(crate) updated_at: DateTime<Utc>,
    /// When a client last sent a message.
    pub(crate) interacted_at: Option<DateTime<Utc>>,
    /// For each folder inside a git repository, the same folder in the
    /// repository's main checkout, read when the Thread was created. A
    /// Thread started in a linked worktree lists under the main checkout's
    /// project.
    pub(crate) main_checkouts: BTreeMap<String, String>,
}

/// What a saved log entry is, so a restarted Host rebuilds the log the way
/// it was recorded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LogEntry {
    /// The params of a `session/update`.
    SessionUpdate,
    /// A `session/new` or `session/resume` response.
    SessionResponse,
}

impl LogEntry {
    fn as_str(self) -> &'static str {
        match self {
            Self::SessionUpdate => "session_update",
            Self::SessionResponse => "session_response",
        }
    }
}

pub(crate) struct SavedAgent {
    pub(crate) agent_id: AgentId,
    pub(crate) initialize_request: acp::InitializeRequest,
    pub(crate) initialize_response: Value,
}

pub(crate) struct SavedThread {
    pub(crate) number: u64,
    pub(crate) thread_key: ThreadKey,
    pub(crate) record: ThreadRecord,
    pub(crate) log: ThreadLog,
}

/// The Host's database. The settings and data folders are shared with
/// upstream Zed, so migration steps are append-only: add new steps at the
/// end, and never edit, reorder or remove one.
pub(crate) struct HostDb;

impl Domain for HostDb {
    const NAME: &str = "HostDb";
    const MIGRATIONS: &[&str] = &[
        "
        CREATE TABLE host_agents(
            agent_id TEXT PRIMARY KEY NOT NULL,
            initialize_request TEXT NOT NULL,
            initialize_response TEXT NOT NULL
        ) STRICT;
        CREATE TABLE host_threads(
            number INTEGER PRIMARY KEY NOT NULL,
            agent_id TEXT NOT NULL,
            session_id TEXT NOT NULL,
            zed_thread_id TEXT,
            location TEXT NOT NULL,
            launch TEXT NOT NULL,
            rename TEXT,
            archived INTEGER NOT NULL,
            created_at TEXT NOT NULL,
            interacted_at TEXT,
            UNIQUE(agent_id, session_id)
        ) STRICT;
        CREATE TABLE host_session_log(
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            agent_id TEXT NOT NULL,
            session_id TEXT NOT NULL,
            kind TEXT NOT NULL,
            params TEXT NOT NULL,
            recorded_at TEXT NOT NULL
        ) STRICT;
        CREATE INDEX host_session_log_by_session ON host_session_log(agent_id, session_id);
    ",
        "
        CREATE TABLE host_message_queues(
            agent_id TEXT NOT NULL,
            session_id TEXT NOT NULL,
            paused INTEGER NOT NULL,
            next_id INTEGER NOT NULL,
            messages TEXT NOT NULL,
            needs_sign_in INTEGER NOT NULL,
            PRIMARY KEY(agent_id, session_id)
        ) STRICT;
    ",
        "
        CREATE TABLE host_thread_github(
            agent_id TEXT NOT NULL,
            session_id TEXT NOT NULL,
            github TEXT NOT NULL,
            PRIMARY KEY(agent_id, session_id)
        ) STRICT;
    ",
        "
        CREATE TABLE host_watch_events(
            agent_id TEXT NOT NULL,
            session_id TEXT NOT NULL,
            pull_request TEXT NOT NULL,
            event TEXT NOT NULL,
            PRIMARY KEY(agent_id, session_id, pull_request, event)
        ) STRICT;
    ",
        "ALTER TABLE host_threads ADD COLUMN main_checkouts TEXT;",
        "CREATE TABLE host_identity(id TEXT NOT NULL) STRICT;",
    ];
}

const DATABASE_INITIALIZE_QUERY: &str = "
    PRAGMA journal_mode=WAL;
    PRAGMA busy_timeout=500;
    PRAGMA case_sensitive_like=TRUE;
    PRAGMA synchronous=NORMAL;
";
const CONNECTION_INITIALIZE_QUERY: &str = "PRAGMA foreign_keys=TRUE;";

/// Where records are saved. Writes are queued in order and never block the
/// Host; a failed write is logged.
/// A write that resolves once it ran, to whether it was saved. Dropping it
/// doesn't cancel the write.
pub(crate) type Saved = futures::future::BoxFuture<'static, Result<()>>;

/// A change a client asks for to a Thread's record.
#[derive(Clone, Debug, PartialEq)]
enum RecordChange {
    Rename(Option<String>),
    Archive(bool),
}

impl RecordChange {
    /// Applies the change, returning the change that undoes it.
    fn apply(&self, record: &mut ThreadRecord) -> RecordChange {
        match self {
            RecordChange::Rename(title) => {
                RecordChange::Rename(std::mem::replace(&mut record.rename, title.clone()))
            }
            RecordChange::Archive(archived) => {
                RecordChange::Archive(std::mem::replace(&mut record.archived, *archived))
            }
        }
    }

    fn is_applied(&self, record: &ThreadRecord) -> bool {
        match self {
            RecordChange::Rename(title) => &record.rename == title,
            RecordChange::Archive(archived) => record.archived == *archived,
        }
    }
}

/// A record change on its way to the database.
struct PendingRecordChange {
    thread_key: ThreadKey,
    change: RecordChange,
    undo: RecordChange,
    saved: Saved,
}

pub(crate) struct Records {
    pub(crate) database: Option<ThreadSafeConnection>,
    /// The Host's id, kept with its records.
    pub(crate) host_id: HostId,
}

impl Records {
    /// Records kept only in memory, gone when the Host exits.
    pub(crate) fn in_memory() -> Self {
        Self {
            database: None,
            host_id: new_host_id(),
        }
    }

    pub(crate) async fn open(path: &Path) -> Result<Self> {
        Self::open_with(path, |builder| builder).await
    }

    /// Writes run synchronously, so tests on the test scheduler never wait
    /// for another thread.
    #[cfg(test)]
    pub(crate) async fn open_for_tests(path: &Path) -> Result<Self> {
        Self::open_with(path, |builder| {
            builder.with_write_queue_constructor(sqlez::thread_safe_connection::locking_queue())
        })
        .await
    }

    async fn open_with(
        path: &Path,
        configure: impl FnOnce(
            ThreadSafeConnectionBuilder<HostDb>,
        ) -> ThreadSafeConnectionBuilder<HostDb>,
    ) -> Result<Self> {
        if let Some(folder) = path.parent() {
            std::fs::create_dir_all(folder)
                .with_context(|| format!("creating {}", folder.display()))?;
        }
        let uri = path
            .to_str()
            .with_context(|| format!("{} isn't valid UTF-8", path.display()))?;
        let builder = ThreadSafeConnection::builder::<HostDb>(uri, true)
            .with_db_initialization_query(DATABASE_INITIALIZE_QUERY)
            .with_connection_initialize_query(CONNECTION_INITIALIZE_QUERY);
        let database = configure(builder)
            .build()
            .await
            .with_context(|| format!("opening the Host's records at {}", path.display()))?;
        // sqlez falls back to an in-memory database when it can't open the
        // file, which would silently lose every record.
        anyhow::ensure!(
            database.persistent(),
            "couldn't open the Host's records at {}",
            path.display()
        );
        let host_id = database.select_row::<String>("SELECT id FROM host_identity LIMIT 1")?()?;
        let host_id = match host_id {
            Some(host_id) => HostId::new(host_id),
            None => {
                let host_id = new_host_id();
                database
                    .write({
                        let host_id = host_id.as_str().to_owned();
                        move |connection| {
                            connection
                                .exec_bound::<String>("INSERT INTO host_identity(id) VALUES (?)")?(
                                host_id,
                            )
                        }
                    })
                    .await
                    .context("saving the Host's id")?;
                host_id
            }
        };
        Ok(Self {
            database: Some(database),
            host_id,
        })
    }

    pub(crate) fn load(&self) -> Result<(Vec<SavedAgent>, Vec<SavedThread>)> {
        let Some(database) = &self.database else {
            return Ok((Vec::new(), Vec::new()));
        };
        let agents = database.select::<(String, String, String)>(
            "SELECT agent_id, initialize_request, initialize_response FROM host_agents",
        )?()?
        .into_iter()
        .map(|(agent_id, request, response)| {
            Ok(SavedAgent {
                agent_id: AgentId::from(agent_id.as_str()),
                initialize_request: serde_json::from_str(&request)?,
                initialize_response: serde_json::from_str(&response)?,
            })
        })
        .collect::<Result<Vec<_>>>()?;

        // Rows bind as tuples of at most 10 columns, so the last one is apart.
        let mut threads = database.select::<(
            (
                u64,
                String,
                String,
                Option<String>,
                String,
                String,
                Option<String>,
                bool,
                String,
                Option<String>,
            ),
            Option<String>,
        )>(
            "SELECT number, agent_id, session_id, zed_thread_id, location, launch, rename,
                    archived, created_at, interacted_at, main_checkouts
                FROM host_threads ORDER BY number",
        )?()?
        .into_iter()
        .map(
            |(
                (
                    number,
                    agent_id,
                    session_id,
                    zed_thread_id,
                    location,
                    launch,
                    rename,
                    archived,
                    created_at,
                    interacted_at,
                ),
                main_checkouts,
            )| {
                let created_at = parse_time(&created_at)?;
                Ok(SavedThread {
                    number,
                    thread_key: ThreadKey {
                        agent_id: AgentId::from(agent_id.as_str()),
                        session_id: acp::SessionId::new(session_id),
                    },
                    record: ThreadRecord {
                        zed_thread_id,
                        location: serde_json::from_str(&location)?,
                        launch: serde_json::from_str(&launch)?,
                        rename,
                        archived,
                        created_at,
                        updated_at: created_at,
                        interacted_at: interacted_at.as_deref().map(parse_time).transpose()?,
                        main_checkouts: main_checkouts
                            .as_deref()
                            .map(serde_json::from_str)
                            .transpose()?
                            .unwrap_or_default(),
                    },
                    log: ThreadLog::default(),
                })
            },
        )
        .collect::<Result<Vec<_>>>()?;

        let entries = database.select::<(String, String, String, String, String)>(
            "SELECT log.agent_id, log.session_id, log.kind, log.params, log.recorded_at
            FROM host_session_log log
            JOIN host_threads thread
                ON thread.agent_id = log.agent_id AND thread.session_id = log.session_id
            ORDER BY log.id",
        )?()?;
        let thread_indices = threads
            .iter()
            .enumerate()
            .map(|(index, thread)| {
                (
                    (
                        thread.thread_key.agent_id.as_str().to_string(),
                        thread.thread_key.session_id.to_string(),
                    ),
                    index,
                )
            })
            .collect::<collections::HashMap<_, _>>();
        for (agent_id, session_id, kind, params, recorded_at) in entries {
            let Some(index) = thread_indices.get(&(agent_id, session_id)).copied() else {
                continue;
            };
            let Some(thread) = threads.get_mut(index) else {
                continue;
            };
            let params = serde_json::from_str::<Value>(&params)?;
            if kind == LogEntry::SessionResponse.as_str() {
                thread.log.record_session_response(&params);
            } else {
                // A subagent's updates are saved with its root Thread's.
                if crate::session_id(&params).as_ref() == Some(&thread.thread_key.session_id) {
                    thread.log.record(&params);
                } else {
                    thread.log.record_subagent(&params);
                }
                let recorded_at = parse_time(&recorded_at)?;
                thread.record.updated_at = thread.record.updated_at.max(recorded_at);
            }
        }
        Ok((agents, threads))
    }

    pub(crate) fn save_agent(
        &self,
        agent_id: &AgentId,
        initialize_request: &acp::InitializeRequest,
        initialize_response: &Value,
    ) {
        let row = (|| {
            Ok::<_, serde_json::Error>((
                agent_id.as_str().to_string(),
                serde_json::to_string(initialize_request)?,
                serde_json::to_string(initialize_response)?,
            ))
        })();
        let Some(row) = row.log_err() else {
            return;
        };
        self.write("an agent's initialize", move |connection| {
            connection.exec_bound::<(String, String, String)>(
                "INSERT INTO host_agents(agent_id, initialize_request, initialize_response)
                VALUES (?1, ?2, ?3)
                ON CONFLICT(agent_id) DO UPDATE SET
                    initialize_request = excluded.initialize_request,
                    initialize_response = excluded.initialize_response",
            )?(row)
        });
    }

    pub(crate) fn save_thread(&self, number: u64, thread_key: &ThreadKey, record: &ThreadRecord) {
        drop(self.save_thread_and_confirm(number, thread_key, record));
    }

    /// Saves a Thread's record like [`Records::save_thread`], resolving once
    /// the write ran.
    pub(crate) fn save_thread_and_confirm(
        &self,
        number: u64,
        thread_key: &ThreadKey,
        record: &ThreadRecord,
    ) -> Saved {
        let row = (|| {
            Ok::<_, serde_json::Error>((
                (
                    number,
                    thread_key.agent_id.as_str().to_string(),
                    thread_key.session_id.to_string(),
                    record.zed_thread_id.clone(),
                    serde_json::to_string(&record.location)?,
                    serde_json::to_string(&record.launch)?,
                    record.rename.clone(),
                    record.archived,
                    format_time(record.created_at),
                    record.interacted_at.map(format_time),
                ),
                serde_json::to_string(&record.main_checkouts)?,
            ))
        })();
        let row = match row {
            Ok(row) => row,
            Err(error) => return futures::future::ready(Err(error.into())).boxed(),
        };
        self.write_and_confirm("a Thread's record", move |connection| {
            connection.exec_bound(
                "INSERT INTO host_threads(number, agent_id, session_id, zed_thread_id, location,
                    launch, rename, archived, created_at, interacted_at, main_checkouts)
                VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
                ON CONFLICT(number) DO UPDATE SET
                    zed_thread_id = excluded.zed_thread_id,
                    location = excluded.location,
                    launch = excluded.launch,
                    rename = excluded.rename,
                    archived = excluded.archived,
                    interacted_at = excluded.interacted_at,
                    main_checkouts = excluded.main_checkouts",
            )?(row)
        })
    }

    /// Deletes everything saved about a Thread.
    pub(crate) fn delete_thread(&self, number: u64, thread_key: &ThreadKey) {
        let session = (
            thread_key.agent_id.as_str().to_string(),
            thread_key.session_id.to_string(),
        );
        self.write("a deleted Thread", move |connection| {
            connection.exec_bound::<u64>("DELETE FROM host_threads WHERE number = ?")?(number)?;
            for table in [
                "host_session_log",
                "host_message_queues",
                "host_thread_github",
                "host_watch_events",
            ] {
                connection.exec_bound::<(String, String)>(&format!(
                    "DELETE FROM {table} WHERE agent_id = ?1 AND session_id = ?2"
                ))?(session.clone())?;
            }
            Ok(())
        });
    }

    /// Deletes a session's saved log.
    pub(crate) fn delete_session_log(&self, thread_key: &ThreadKey) {
        let session = (
            thread_key.agent_id.as_str().to_string(),
            thread_key.session_id.to_string(),
        );
        self.write("a session's log", move |connection| {
            connection.exec_bound::<(String, String)>(
                "DELETE FROM host_session_log WHERE agent_id = ?1 AND session_id = ?2",
            )?(session)
        });
    }

    /// Saves one entry of a session's log, whether or not the Host knows
    /// the Thread yet: a session from before the Host is replayed by its
    /// agent before the Host has its record.
    pub(crate) fn append(
        &self,
        thread_key: &ThreadKey,
        kind: LogEntry,
        params: &Value,
        recorded_at: DateTime<Utc>,
    ) {
        if self.database.is_none() {
            return;
        }
        let Some(params) = serde_json::to_string(params).log_err() else {
            return;
        };
        let row = (
            thread_key.agent_id.as_str().to_string(),
            thread_key.session_id.to_string(),
            kind.as_str(),
            params,
            format_time(recorded_at),
        );
        self.write("a session update", move |connection| {
            connection.exec_bound(
                "INSERT INTO host_session_log(agent_id, session_id, kind, params, recorded_at)
                VALUES (?1, ?2, ?3, ?4, ?5)",
            )?(row)
        });
    }

    pub(crate) fn write(
        &self,
        what: &'static str,
        write: impl FnOnce(&Connection) -> Result<()> + Send + 'static,
    ) {
        // The write is queued when `write_and_confirm` is called, so dropping
        // the future only drops its result.
        drop(self.write_and_confirm(what, write));
    }

    /// Queues a write like [`Records::write`], resolving once it ran, to
    /// whether it was saved.
    pub(crate) fn write_and_confirm(
        &self,
        what: &'static str,
        write: impl FnOnce(&Connection) -> Result<()> + Send + 'static,
    ) -> Saved {
        let Some(database) = &self.database else {
            return futures::future::ready(Ok(())).boxed();
        };
        let (saved_tx, saved_rx) = futures::channel::oneshot::channel();
        // `ThreadSafeConnection::write` queues the write before returning, and
        // its future borrows the connection, so the result comes back through
        // a channel instead.
        drop(database.write(move |connection| {
            let result = write(connection);
            if let Err(error) = &result {
                log::error!("couldn't save {what}: {error:#}");
            }
            // Nobody waits for the writes made through `Records::write`.
            saved_tx.send(result).ok();
        }));
        async move {
            saved_rx
                .await
                .unwrap_or_else(|_| Err(anyhow::anyhow!("the write queue closed")))
        }
        .boxed()
    }

    /// Makes every later write of `table` fail.
    #[cfg(test)]
    pub(crate) async fn break_table_for_tests(&self, table: &'static str) {
        if let Some(database) = &self.database {
            database
                .write(move |connection| connection.exec(&format!("DROP TABLE {table}"))?())
                .await
                .expect("drop table");
        }
    }
}

fn format_time(time: DateTime<Utc>) -> String {
    time.to_rfc3339()
}

fn parse_time(time: &str) -> Result<DateTime<Utc>> {
    Ok(DateTime::parse_from_rfc3339(time)
        .with_context(|| format!("reading time {time:?}"))?
        .with_timezone(&Utc))
}

/// A Thread as `session/list` reports it, or `None` for a session the Host
/// has no record of.
pub(crate) fn session_entry(thread_key: &ThreadKey, thread: &Thread) -> Option<Value> {
    let record = thread.record.as_ref()?;
    let mut session = record.location.clone();
    session.insert("sessionId".into(), json!(thread_key.session_id));
    let title = record
        .rename
        .clone()
        .map(Value::String)
        .or_else(|| thread.log.session_info("title").cloned());
    if let Some(title) = title {
        session.insert("title".into(), title);
    }
    session.insert("updatedAt".into(), json!(format_time(record.updated_at)));
    session.insert("archived".into(), json!(record.archived));
    let mut zed = Map::new();
    let status = thread.status_notification(&thread_key.session_id);
    zed.insert("status".into(), json!(status.status));
    if let Some(resets_at) = status.resets_at {
        zed.insert("resetsAt".into(), json!(resets_at));
    }
    if status.reset_time_unknown {
        zed.insert("resetTimeUnknown".into(), json!(true));
    }
    if !thread.pull_requests.github.is_empty() {
        zed.insert(zed_meta::GITHUB.into(), json!(thread.pull_requests.github));
    }
    if let Some(zed_thread_id) = &record.zed_thread_id {
        zed.insert(zed_meta::THREAD_ID.into(), json!(zed_thread_id));
    }
    if !record.main_checkouts.is_empty() {
        zed.insert("mainCheckouts".into(), json!(record.main_checkouts));
    }
    zed.insert("createdAt".into(), json!(format_time(record.created_at)));
    if let Some(interacted_at) = record.interacted_at {
        zed.insert("interactedAt".into(), json!(format_time(interacted_at)));
    }
    session.insert("_meta".into(), json!({ zed_meta::ZED: zed }));
    Some(Value::Object(session))
}

/// The Thread id the creating Zed app sends under `_meta.zed.threadId`.
pub(crate) fn zed_thread_id(params: &Value) -> Option<String> {
    zed_meta::param(params, zed_meta::THREAD_ID)
        .and_then(Value::as_str)
        .map(str::to_string)
}

impl Host {
    pub(crate) fn now_utc(&self) -> DateTime<Utc> {
        self.0.executor.scheduler().clock().utc_now()
    }

    pub(crate) fn restore(&self, agents: Vec<SavedAgent>, threads: Vec<SavedThread>) {
        let mut state = self.state();
        for agent in agents {
            state.initialized_agents.insert(
                agent.agent_id,
                InitializedAgent {
                    request: agent.initialize_request,
                    response: agent.initialize_response,
                },
            );
        }
        for saved in threads {
            for subagent in saved.log.subagents() {
                state.subagent_roots.insert(
                    ThreadKey {
                        agent_id: saved.thread_key.agent_id.clone(),
                        session_id: subagent,
                    },
                    saved.thread_key.clone(),
                );
            }
            let mut log = saved.log;
            // No agent runs the session after a restart.
            log.stop();
            state.next_thread_number = state.next_thread_number.max(saved.number);
            state.threads.insert(
                saved.thread_key,
                Thread {
                    number: saved.number,
                    attached: Vec::new(),
                    record: Some(saved.record),
                    log,
                    session: None,
                    prompts: Vec::new(),
                    sign_in: Default::default(),
                    usage_limit: Default::default(),
                    pull_requests: Default::default(),
                },
            );
        }
    }

    pub(crate) fn list_threads(&self, agent_id: &AgentId, params: &Value) -> Value {
        let cwd = params.get("cwd").filter(|cwd| !cwd.is_null());
        let state = self.state();
        let mut threads = state
            .threads
            .iter()
            .filter(|(key, _)| &key.agent_id == agent_id)
            .filter(|(_, thread)| {
                thread.record.as_ref().is_some_and(|record| {
                    cwd.is_none_or(|cwd| record.location.get("cwd") == Some(cwd))
                })
            })
            .collect::<Vec<_>>();
        threads.sort_by_key(|(_, thread)| thread.number);
        let sessions = threads
            .into_iter()
            .filter_map(|(key, thread)| session_entry(key, thread))
            .collect::<Vec<_>>();
        json!({"sessions": sessions})
    }

    /// Creates the record of a Thread whose session an agent just created or
    /// resumed, and remembers which agent process the session is live in.
    pub(crate) fn record_live_session(
        &self,
        thread_key: ThreadKey,
        location: Map<String, Value>,
        zed_thread_id: Option<String>,
        agent: &std::sync::Arc<RunningAgent>,
        response: &Value,
        creator: crate::ClientId,
    ) {
        let now = self.now_utc();
        let mut state = self.state();
        let thread = state.thread_mut(thread_key.clone());
        thread.log.record_session_response(response);
        self.0
            .records
            .append(&thread_key, LogEntry::SessionResponse, response, now);
        let created = thread.record.is_none();
        if created {
            let record = ThreadRecord {
                zed_thread_id,
                location,
                launch: agent.launch.clone(),
                rename: None,
                archived: false,
                created_at: now,
                updated_at: now,
                interacted_at: None,
                main_checkouts: BTreeMap::new(),
            };
            self.0
                .records
                .save_thread(thread.number, &thread_key, &record);
            thread.record = Some(record);
        }
        thread.session = Some(LiveSession::running(agent.clone()));
        if created {
            self.read_thread_branches(&mut state, &thread_key);
            self.read_main_checkouts(&mut state, &thread_key);
            state.announce_new_thread(&thread_key, creator);
        }
    }

    /// Notes that a client sent a message to the Thread.
    pub(crate) fn record_interaction(&self, thread_key: &ThreadKey) {
        let now = self.now_utc();
        let mut state = self.state();
        let Some(thread) = state.threads.get_mut(thread_key) else {
            return;
        };
        let number = thread.number;
        if let Some(record) = &mut thread.record {
            record.interacted_at = Some(now);
            self.0.records.save_thread(number, thread_key, record);
        }
    }

    /// Answers the Host's own requests about records. Gives the responder
    /// back for any other method.
    pub(crate) fn handle_record_request(
        &self,
        agent_id: &AgentId,
        request: &UntypedMessage,
        responder: Responder,
    ) -> Option<Responder> {
        let change = match request.method() {
            RENAME_THREAD_METHOD => crate::parse::<RenameThreadRequest>(request).map(|rename| {
                (
                    rename.session_id,
                    RecordChange::Rename(rename.title.filter(|title| !title.is_empty())),
                )
            }),
            ARCHIVE_THREAD_METHOD => crate::parse::<ArchiveThreadRequest>(request)
                .map(|archive| (archive.session_id, RecordChange::Archive(archive.archived))),
            _ => return Some(responder),
        };
        let thread_key = |session_id| ThreadKey {
            agent_id: agent_id.clone(),
            session_id,
        };
        match change
            .and_then(|(session_id, change)| self.change_record(thread_key(session_id), change))
        {
            Ok(pending) => self.answer_when_saved(pending, responder),
            Err(error) => respond(responder, Err(error)),
        }
        None
    }

    /// Changes a Thread's record and saves it. Clients hear of the change
    /// once it's saved.
    fn change_record(
        &self,
        thread_key: ThreadKey,
        change: RecordChange,
    ) -> Result<PendingRecordChange, Error> {
        let mut state = self.state();
        let thread = state
            .threads
            .get_mut(&thread_key)
            .filter(|thread| thread.record.is_some())
            .ok_or_else(|| {
                Error::new(
                    ErrorCode::RESOURCE_NOT_FOUND,
                    format!("There's no Thread with session {}", thread_key.session_id),
                )
            })?;
        let number = thread.number;
        let Some(record) = &mut thread.record else {
            return Err(Error::internal_error());
        };
        let undo = change.apply(record);
        let saved = self
            .0
            .records
            .save_thread_and_confirm(number, &thread_key, record);
        Ok(PendingRecordChange {
            thread_key,
            change,
            undo,
            saved,
        })
    }

    /// Answers a record change once it's saved: on success after telling
    /// every client of the agent, and otherwise with an error, undoing the
    /// change unless something changed it again meanwhile.
    fn answer_when_saved(&self, pending: PendingRecordChange, responder: Responder) {
        let weak_host = Arc::downgrade(&self.0);
        self.0
            .executor
            .spawn(async move {
                let PendingRecordChange {
                    thread_key,
                    change,
                    undo,
                    saved,
                } = pending;
                let saved = saved.await;
                let Some(host) = Host::upgrade(&weak_host) else {
                    respond(responder, Err(Error::internal_error()));
                    return;
                };
                let result = match saved {
                    Ok(()) => {
                        host.record_changed(&thread_key, &change);
                        serde_json::to_value(ThreadRecordResponse::default()).map_err(Error::from)
                    }
                    Err(error) => {
                        host.undo_record_change(&thread_key, &change, &undo);
                        Err(Error::internal_error()
                            .data(format!("couldn't save the change: {error:#}")))
                    }
                };
                respond(responder, result);
            })
            .detach();
    }

    /// Sends a Thread's saved record to every client of its agent.
    fn record_changed(&self, thread_key: &ThreadKey, change: &RecordChange) {
        let (session, recipients) = {
            let mut state = self.state();
            let Some(thread) = state.threads.get_mut(thread_key) else {
                return;
            };
            if *change == RecordChange::Archive(true)
                && thread
                    .pull_requests
                    .github
                    .stop_watches_of_archived_thread()
            {
                self.0
                    .records
                    .save_thread_github(thread_key, &thread.pull_requests.github);
            }
            let session = session_entry(thread_key, thread);
            (session, state.clients_of(&thread_key.agent_id))
        };
        if let Some(session) = session {
            let notification = ThreadRecordNotification { session };
            for connection in recipients {
                if let Err(error) = connection.send_notification(notification.clone()) {
                    log::debug!("couldn't send a Thread's record: {error}");
                }
            }
        }
    }

    fn undo_record_change(
        &self,
        thread_key: &ThreadKey,
        change: &RecordChange,
        undo: &RecordChange,
    ) {
        let mut state = self.state();
        let Some(thread) = state.threads.get_mut(thread_key) else {
            return;
        };
        let number = thread.number;
        if let Some(record) = &mut thread.record
            && change.is_applied(record)
        {
            undo.apply(record);
            self.0.records.save_thread(number, thread_key, record);
        }
    }
}
