use std::path::PathBuf;

use agent_ui::ThreadId;
use anyhow::{Result, anyhow};
use chrono::{DateTime, Utc};
use db::sqlez::{
    bindable::Column, domain::Domain, statement::Statement,
    thread_safe_connection::ThreadSafeConnection,
};
use db::sqlez_macros::sql;
use gpui::SharedString;

use crate::hand_off::HandOffSubject;
use crate::merge::MergeMethod;
use crate::pull_request::{GitHubRepository, LinkSource, PullRequestKey, WatchStopReason};

/// The GitHub integration's own records, keyed by Thread ID. The database
/// file is shared with upstream Zed, so this domain and its table names are
/// unique to this fork, and migrations may only be appended.
pub(crate) struct GitHubDb(ThreadSafeConnection);

impl Domain for GitHubDb {
    const NAME: &str = stringify!(GitHubDb);
    const MIGRATIONS: &[&str] = &[
        sql!(
        CREATE TABLE IF NOT EXISTS github_thread_folders(
            thread_id BLOB NOT NULL,
            folder TEXT NOT NULL,
            thread_branch TEXT,
            link_host TEXT,
            link_owner TEXT,
            link_name TEXT,
            link_number INTEGER,
            link_source TEXT,
            PRIMARY KEY (thread_id, folder)
        ) STRICT;
        ),
        sql!(
            CREATE TABLE IF NOT EXISTS github_merge_methods(
                host TEXT NOT NULL,
                owner TEXT NOT NULL,
                name TEXT NOT NULL,
                method TEXT NOT NULL,
                PRIMARY KEY (host, owner, name)
            ) STRICT;
        ),
        sql!(
            CREATE TABLE IF NOT EXISTS github_unlinked_pull_requests(
                thread_id BLOB NOT NULL,
                folder TEXT NOT NULL,
                host TEXT NOT NULL,
                owner TEXT NOT NULL,
                name TEXT NOT NULL,
                number INTEGER NOT NULL,
                PRIMARY KEY (thread_id, folder, host, owner, name, number)
            ) STRICT;
        ),
        sql!(
            CREATE TABLE IF NOT EXISTS github_hand_off_threads(
                subject TEXT NOT NULL PRIMARY KEY,
                thread_id BLOB NOT NULL
            ) STRICT;
        ),
        sql!(
            CREATE TABLE IF NOT EXISTS github_watches(
                host TEXT NOT NULL,
                owner TEXT NOT NULL,
                name TEXT NOT NULL,
                number INTEGER NOT NULL,
                thread_id BLOB NOT NULL,
                started_at TEXT NOT NULL,
                seen_through TEXT,
                seen_comment_ids TEXT NOT NULL,
                stop_reason TEXT,
                PRIMARY KEY (host, owner, name, number)
            ) STRICT;
        ),
        sql!(
            CREATE TABLE IF NOT EXISTS github_watch_wakes(
                thread_id BLOB NOT NULL PRIMARY KEY,
                count INTEGER NOT NULL
            ) STRICT;
        ),
        sql!(
            ALTER TABLE github_watches ADD COLUMN wake_on_failed_checks INTEGER NOT NULL DEFAULT 0;
            ALTER TABLE github_watches ADD COLUMN reported_checks_head TEXT;
            ALTER TABLE github_watches ADD COLUMN reported_failed_checks TEXT;
        ),
    ];
}

db::static_connection!(GitHubDb, []);

/// A Thread's Thread Branch and Linked Pull Request in one repository folder.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ThreadFolder {
    pub path: PathBuf,
    /// `None` until a branch is seen checked out in the folder.
    pub thread_branch: Option<SharedString>,
    pub link: Option<Link>,
    /// Pull requests the user unlinked, which are never linked again
    /// automatically. Stored in their own table.
    pub unlinked: Vec<PullRequestKey>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Link {
    pub key: PullRequestKey,
    pub source: LinkSource,
}

pub(crate) struct StoredFolder {
    pub thread_id: ThreadId,
    pub folder: ThreadFolder,
}

fn link_source_name(source: LinkSource) -> &'static str {
    match source {
        LinkSource::CreatedInZed => "created_in_zed",
        LinkSource::Discovered => "discovered",
        LinkSource::SetByHand => "set_by_hand",
    }
}

fn link_source_from_name(name: &str) -> Result<LinkSource> {
    match name {
        "created_in_zed" => Ok(LinkSource::CreatedInZed),
        "discovered" => Ok(LinkSource::Discovered),
        "set_by_hand" => Ok(LinkSource::SetByHand),
        _ => Err(anyhow!("unknown link source {name:?}")),
    }
}

impl Column for StoredFolder {
    fn column(statement: &mut Statement, start_index: i32) -> Result<(Self, i32)> {
        let (thread_id, next_index): (ThreadId, i32) = Column::column(statement, start_index)?;
        let (folder, next_index): (String, i32) = Column::column(statement, next_index)?;
        let (thread_branch, next_index): (Option<String>, i32) =
            Column::column(statement, next_index)?;
        let (host, next_index): (Option<String>, i32) = Column::column(statement, next_index)?;
        let (owner, next_index): (Option<String>, i32) = Column::column(statement, next_index)?;
        let (name, next_index): (Option<String>, i32) = Column::column(statement, next_index)?;
        let (number, next_index): (Option<i64>, i32) = Column::column(statement, next_index)?;
        let (source, next_index): (Option<String>, i32) = Column::column(statement, next_index)?;

        let link = match (host, owner, name, number, source) {
            (Some(host), Some(owner), Some(name), Some(number), Some(source)) => Some(Link {
                key: PullRequestKey {
                    repository: GitHubRepository::new(host, owner, name),
                    number: u64::try_from(number)?,
                },
                source: link_source_from_name(&source)?,
            }),
            _ => None,
        };
        Ok((
            StoredFolder {
                thread_id,
                folder: ThreadFolder {
                    path: PathBuf::from(folder),
                    thread_branch: thread_branch.map(SharedString::from),
                    link,
                    unlinked: Vec::new(),
                },
            },
            next_index,
        ))
    }
}

pub(crate) struct UnlinkedPullRequest {
    pub thread_id: ThreadId,
    pub folder: PathBuf,
    pub key: PullRequestKey,
}

impl Column for UnlinkedPullRequest {
    fn column(statement: &mut Statement, start_index: i32) -> Result<(Self, i32)> {
        let (thread_id, next_index): (ThreadId, i32) = Column::column(statement, start_index)?;
        let (folder, next_index): (String, i32) = Column::column(statement, next_index)?;
        let (host, next_index): (String, i32) = Column::column(statement, next_index)?;
        let (owner, next_index): (String, i32) = Column::column(statement, next_index)?;
        let (name, next_index): (String, i32) = Column::column(statement, next_index)?;
        let (number, next_index): (i64, i32) = Column::column(statement, next_index)?;
        Ok((
            UnlinkedPullRequest {
                thread_id,
                folder: PathBuf::from(folder),
                key: PullRequestKey {
                    repository: GitHubRepository::new(host, owner, name),
                    number: u64::try_from(number)?,
                },
            },
            next_index,
        ))
    }
}

/// A Watch: the pull request, the Thread that holds it, and its cursor.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct WatchRecord {
    pub key: PullRequestKey,
    pub thread_id: ThreadId,
    pub started_at: DateTime<Utc>,
    /// The latest `publishedAt` of the comments seen. `None` when none were.
    pub seen_through: Option<DateTime<Utc>>,
    /// The comments published exactly at `seen_through`.
    pub seen_comment_ids: Vec<SharedString>,
    /// Why it stopped. A stopped Watch is kept so its Thread can show why.
    pub stop_reason: Option<WatchStopReason>,
    /// Also wakes the agent when checks fail.
    pub wake_on_failed_checks: bool,
    /// The failed checks already reported, with their head commit.
    pub reported_checks: Option<ReportedChecks>,
}

/// The names of the failed checks already reported on one head commit.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ReportedChecks {
    pub head_sha: SharedString,
    pub failed: Vec<SharedString>,
}

fn json_strings(json: &str) -> Result<Vec<SharedString>> {
    Ok(serde_json::from_str::<Vec<String>>(json)?
        .into_iter()
        .map(SharedString::from)
        .collect())
}

fn strings_json(strings: &[SharedString]) -> Result<String> {
    Ok(serde_json::to_string(
        &strings
            .iter()
            .map(|string| string.as_ref())
            .collect::<Vec<&str>>(),
    )?)
}

fn parse_time(time: &str) -> Result<DateTime<Utc>> {
    Ok(DateTime::parse_from_rfc3339(time)?.with_timezone(&Utc))
}

impl Column for WatchRecord {
    fn column(statement: &mut Statement, start_index: i32) -> Result<(Self, i32)> {
        let (host, next_index): (String, i32) = Column::column(statement, start_index)?;
        let (owner, next_index): (String, i32) = Column::column(statement, next_index)?;
        let (name, next_index): (String, i32) = Column::column(statement, next_index)?;
        let (number, next_index): (i64, i32) = Column::column(statement, next_index)?;
        let (thread_id, next_index): (ThreadId, i32) = Column::column(statement, next_index)?;
        let (started_at, next_index): (String, i32) = Column::column(statement, next_index)?;
        let (seen_through, next_index): (Option<String>, i32) =
            Column::column(statement, next_index)?;
        let (seen_comment_ids, next_index): (String, i32) = Column::column(statement, next_index)?;
        let (stop_reason, next_index): (Option<String>, i32) =
            Column::column(statement, next_index)?;
        let (wake_on_failed_checks, next_index): (bool, i32) =
            Column::column(statement, next_index)?;
        let (reported_checks_head, next_index): (Option<String>, i32) =
            Column::column(statement, next_index)?;
        let (reported_failed_checks, next_index): (Option<String>, i32) =
            Column::column(statement, next_index)?;
        let reported_failed_checks = reported_failed_checks
            .as_deref()
            .map(json_strings)
            .transpose()?
            .unwrap_or_default();
        Ok((
            WatchRecord {
                key: PullRequestKey {
                    repository: GitHubRepository::new(host, owner, name),
                    number: u64::try_from(number)?,
                },
                thread_id,
                started_at: parse_time(&started_at)?,
                seen_through: seen_through.as_deref().map(parse_time).transpose()?,
                seen_comment_ids: json_strings(&seen_comment_ids)?,
                stop_reason: stop_reason
                    .as_deref()
                    .map(|reason| {
                        WatchStopReason::from_name(reason)
                            .ok_or_else(|| anyhow!("unknown Watch stop reason {reason:?}"))
                    })
                    .transpose()?,
                wake_on_failed_checks,
                reported_checks: reported_checks_head.map(|head_sha| ReportedChecks {
                    head_sha: head_sha.into(),
                    failed: reported_failed_checks,
                }),
            },
            next_index,
        ))
    }
}

impl GitHubDb {
    pub fn list_watches(&self) -> Result<Vec<WatchRecord>> {
        self.select::<WatchRecord>(
            "SELECT host, owner, name, number, thread_id, started_at, seen_through, \
             seen_comment_ids, stop_reason, wake_on_failed_checks, reported_checks_head, \
             reported_failed_checks FROM github_watches",
        )?()
    }

    /// Saves the pull request's Watch, replacing the one it had.
    pub async fn save_watch(&self, record: WatchRecord) -> Result<()> {
        let host = record.key.repository.host.to_string();
        let owner = record.key.repository.owner.to_string();
        let name = record.key.repository.name.to_string();
        let number = i64::try_from(record.key.number)?;
        let started_at = record.started_at.to_rfc3339();
        let seen_through = record.seen_through.map(|time| time.to_rfc3339());
        let seen_comment_ids = strings_json(&record.seen_comment_ids)?;
        let stop_reason = record.stop_reason.map(|reason| reason.name().to_string());
        let wake_on_failed_checks = record.wake_on_failed_checks;
        let reported_checks_head = record
            .reported_checks
            .as_ref()
            .map(|reported| reported.head_sha.to_string());
        let reported_failed_checks = record
            .reported_checks
            .as_ref()
            .map(|reported| strings_json(&reported.failed))
            .transpose()?;
        let thread_id = record.thread_id;
        self.write(move |connection| {
            let mut statement = Statement::prepare(
                connection,
                "INSERT OR REPLACE INTO github_watches(host, owner, name, number, thread_id, \
                 started_at, seen_through, seen_comment_ids, stop_reason, wake_on_failed_checks, \
                 reported_checks_head, reported_failed_checks) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            )?;
            let mut index = statement.bind(&host, 1)?;
            index = statement.bind(&owner, index)?;
            index = statement.bind(&name, index)?;
            index = statement.bind(&number, index)?;
            index = statement.bind(&thread_id, index)?;
            index = statement.bind(&started_at, index)?;
            index = statement.bind(&seen_through, index)?;
            index = statement.bind(&seen_comment_ids, index)?;
            index = statement.bind(&stop_reason, index)?;
            index = statement.bind(&wake_on_failed_checks, index)?;
            index = statement.bind(&reported_checks_head, index)?;
            statement.bind(&reported_failed_checks, index)?;
            statement.exec()
        })
        .await
    }

    pub async fn delete_watch(&self, key: PullRequestKey) -> Result<()> {
        let host = key.repository.host.to_string();
        let owner = key.repository.owner.to_string();
        let name = key.repository.name.to_string();
        let number = i64::try_from(key.number)?;
        self.write(move |connection| {
            let mut statement = Statement::prepare(
                connection,
                "DELETE FROM github_watches WHERE host = ?1 AND owner = ?2 AND name = ?3 \
                 AND number = ?4",
            )?;
            let mut index = statement.bind(&host, 1)?;
            index = statement.bind(&owner, index)?;
            index = statement.bind(&name, index)?;
            statement.bind(&number, index)?;
            statement.exec()
        })
        .await
    }

    /// Automatic Watch messages sent in a row, per Thread.
    pub fn list_watch_wakes(&self) -> Result<Vec<(ThreadId, i64)>> {
        self.select::<(ThreadId, i64)>("SELECT thread_id, count FROM github_watch_wakes")?()
    }

    pub async fn save_watch_wakes(&self, thread_id: ThreadId, count: u32) -> Result<()> {
        let count = i64::from(count);
        self.write(move |connection| {
            let mut statement = Statement::prepare(
                connection,
                "INSERT OR REPLACE INTO github_watch_wakes(thread_id, count) VALUES (?1, ?2)",
            )?;
            let index = statement.bind(&thread_id, 1)?;
            statement.bind(&count, index)?;
            statement.exec()
        })
        .await
    }

    pub fn list_thread_folders(&self) -> Result<Vec<StoredFolder>> {
        self.select::<StoredFolder>(
            "SELECT thread_id, folder, thread_branch, link_host, link_owner, link_name, \
             link_number, link_source FROM github_thread_folders",
        )?()
    }

    pub async fn save_thread_folder(
        &self,
        thread_id: ThreadId,
        folder: ThreadFolder,
    ) -> Result<()> {
        let path = folder.path.to_string_lossy().into_owned();
        let thread_branch = folder.thread_branch.map(|branch| branch.to_string());
        let link = folder.link.as_ref();
        let host = link.map(|link| link.key.repository.host.to_string());
        let owner = link.map(|link| link.key.repository.owner.to_string());
        let name = link.map(|link| link.key.repository.name.to_string());
        let number = link
            .map(|link| i64::try_from(link.key.number))
            .transpose()?;
        let source = link.map(|link| link_source_name(link.source).to_string());
        self.write(move |connection| {
            let mut statement = Statement::prepare(
                connection,
                "INSERT OR REPLACE INTO github_thread_folders(thread_id, folder, thread_branch, \
                 link_host, link_owner, link_name, link_number, link_source) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            )?;
            let mut index = statement.bind(&thread_id, 1)?;
            index = statement.bind(&path, index)?;
            index = statement.bind(&thread_branch, index)?;
            index = statement.bind(&host, index)?;
            index = statement.bind(&owner, index)?;
            index = statement.bind(&name, index)?;
            index = statement.bind(&number, index)?;
            statement.bind(&source, index)?;
            statement.exec()
        })
        .await
    }

    pub fn list_unlinked_pull_requests(&self) -> Result<Vec<UnlinkedPullRequest>> {
        self.select::<UnlinkedPullRequest>(
            "SELECT thread_id, folder, host, owner, name, number FROM github_unlinked_pull_requests",
        )?()
    }

    /// Replaces the unlinked pull requests of a Thread folder.
    pub async fn save_unlinked_pull_requests(
        &self,
        thread_id: ThreadId,
        folder: PathBuf,
        unlinked: Vec<PullRequestKey>,
    ) -> Result<()> {
        let path = folder.to_string_lossy().into_owned();
        let unlinked = unlinked
            .into_iter()
            .map(|key| {
                Ok((
                    key.repository.host.to_string(),
                    key.repository.owner.to_string(),
                    key.repository.name.to_string(),
                    i64::try_from(key.number)?,
                ))
            })
            .collect::<Result<Vec<_>>>()?;
        self.write(move |connection| {
            let mut statement = Statement::prepare(
                connection,
                "DELETE FROM github_unlinked_pull_requests WHERE thread_id = ?1 AND folder = ?2",
            )?;
            let index = statement.bind(&thread_id, 1)?;
            statement.bind(&path, index)?;
            statement.exec()?;
            for (host, owner, name, number) in &unlinked {
                let mut statement = Statement::prepare(
                    connection,
                    "INSERT OR REPLACE INTO github_unlinked_pull_requests(thread_id, folder, \
                     host, owner, name, number) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                )?;
                let mut index = statement.bind(&thread_id, 1)?;
                index = statement.bind(&path, index)?;
                index = statement.bind(host, index)?;
                index = statement.bind(owner, index)?;
                index = statement.bind(name, index)?;
                statement.bind(number, index)?;
                statement.exec()?;
            }
            Ok(())
        })
        .await
    }

    pub async fn delete_thread_folder(&self, thread_id: ThreadId, folder: PathBuf) -> Result<()> {
        let path = folder.to_string_lossy().into_owned();
        self.write(move |connection| {
            let mut statement = Statement::prepare(
                connection,
                "DELETE FROM github_thread_folders WHERE thread_id = ?1 AND folder = ?2",
            )?;
            let index = statement.bind(&thread_id, 1)?;
            statement.bind(&path, index)?;
            statement.exec()?;
            let mut statement = Statement::prepare(
                connection,
                "DELETE FROM github_unlinked_pull_requests WHERE thread_id = ?1 AND folder = ?2",
            )?;
            let index = statement.bind(&thread_id, 1)?;
            statement.bind(&path, index)?;
            statement.exec()
        })
        .await
    }

    pub async fn delete_thread(&self, thread_id: ThreadId) -> Result<()> {
        self.write(move |connection| {
            let mut statement = Statement::prepare(
                connection,
                "DELETE FROM github_thread_folders WHERE thread_id = ?1",
            )?;
            statement.bind(&thread_id, 1)?;
            statement.exec()?;
            let mut statement = Statement::prepare(
                connection,
                "DELETE FROM github_unlinked_pull_requests WHERE thread_id = ?1",
            )?;
            statement.bind(&thread_id, 1)?;
            statement.exec()?;
            for table in ["github_watches", "github_watch_wakes"] {
                let mut statement = Statement::prepare(
                    connection,
                    &format!("DELETE FROM {table} WHERE thread_id = ?1"),
                )?;
                statement.bind(&thread_id, 1)?;
                statement.exec()?;
            }
            Ok(())
        })
        .await
    }

    /// The merge method last used in Zed for a repository.
    pub fn last_merge_method(&self, repository: &GitHubRepository) -> Result<Option<MergeMethod>> {
        let method = self.select_row_bound::<(String, String, String), String>(
            "SELECT method FROM github_merge_methods WHERE host = ?1 AND owner = ?2 AND name = ?3",
        )?(merge_method_key(repository))?;
        Ok(method.as_deref().and_then(MergeMethod::from_name))
    }

    pub async fn save_merge_method(
        &self,
        repository: &GitHubRepository,
        method: MergeMethod,
    ) -> Result<()> {
        let (host, owner, name) = merge_method_key(repository);
        let method = method.name().to_string();
        self.write(move |connection| {
            let mut statement = Statement::prepare(
                connection,
                "INSERT OR REPLACE INTO github_merge_methods(host, owner, name, method) \
                 VALUES (?1, ?2, ?3, ?4)",
            )?;
            let mut index = statement.bind(&host, 1)?;
            index = statement.bind(&owner, index)?;
            index = statement.bind(&name, index)?;
            statement.bind(&method, index)?;
            statement.exec()
        })
        .await
    }

    /// The Thread last chosen for each hand-off subject, by subject key.
    pub fn list_hand_off_threads(&self) -> Result<Vec<(String, ThreadId)>> {
        self.select::<(String, ThreadId)>("SELECT subject, thread_id FROM github_hand_off_threads")?(
        )
    }

    pub async fn save_hand_off_thread(
        &self,
        subject: &HandOffSubject,
        thread_id: ThreadId,
    ) -> Result<()> {
        let subject = subject.storage_key();
        self.write(move |connection| {
            let mut statement = Statement::prepare(
                connection,
                "INSERT OR REPLACE INTO github_hand_off_threads(subject, thread_id) VALUES (?1, ?2)",
            )?;
            let index = statement.bind(&subject, 1)?;
            statement.bind(&thread_id, index)?;
            statement.exec()
        })
        .await
    }
}

/// GitHub compares repository names case-insensitively.
fn merge_method_key(repository: &GitHubRepository) -> (String, String, String) {
    (
        repository.host.to_lowercase(),
        repository.owner.to_lowercase(),
        repository.name.to_lowercase(),
    )
}
