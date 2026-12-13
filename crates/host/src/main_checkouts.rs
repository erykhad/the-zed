//! Each Thread's main checkouts: for every folder of the Thread inside a git
//! repository, the same folder in the repository's main checkout. A Thread
//! started in a linked worktree then lists under the project opened at the
//! main checkout. The Host reads them with `git` once, when the Thread is
//! created.

use crate::{
    Host, HostState, ThreadKey,
    pull_requests::{git, record_folders},
    records::{ThreadRecordNotification, session_entry},
};
use collections::HashMap;
use scheduler::Task;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
};

/// The main checkout reads in flight, by Thread.
#[derive(Default)]
pub(crate) struct MainCheckoutReads(HashMap<ThreadKey, Task<()>>);

impl MainCheckoutReads {
    pub(crate) fn remove(&mut self, thread_key: &ThreadKey) {
        self.0.remove(thread_key);
    }
}

impl Host {
    pub(crate) fn read_main_checkouts(&self, state: &mut HostState, thread_key: &ThreadKey) {
        let Some(record) = state
            .threads
            .get(thread_key)
            .and_then(|thread| thread.record.as_ref())
        else {
            return;
        };
        let folders = record_folders(record);
        let weak_host = Arc::downgrade(&self.0);
        let read = self.0.executor.spawn({
            let thread_key = thread_key.clone();
            async move {
                let mut main_checkouts = BTreeMap::new();
                for folder in folders {
                    if let Some(main_checkout) = read_main_checkout(&folder).await {
                        main_checkouts.insert(folder, main_checkout);
                    }
                }
                if let Some(host) = Host::upgrade(&weak_host) {
                    host.main_checkouts_read(&thread_key, main_checkouts);
                }
            }
        });
        state.main_checkout_reads.0.insert(thread_key.clone(), read);
    }

    fn main_checkouts_read(
        &self,
        thread_key: &ThreadKey,
        main_checkouts: BTreeMap<String, String>,
    ) {
        if main_checkouts.is_empty() {
            return;
        }
        let mut state = self.state();
        let Some(thread) = state.threads.get_mut(thread_key) else {
            return;
        };
        let number = thread.number;
        let Some(record) = &mut thread.record else {
            return;
        };
        record.main_checkouts = main_checkouts;
        self.0.records.save_thread(number, thread_key, record);
        if let Some(session) = state
            .threads
            .get(thread_key)
            .and_then(|thread| session_entry(thread_key, thread))
        {
            let notification = ThreadRecordNotification { session };
            for connection in state.clients_of(&thread_key.agent_id) {
                if let Err(error) = connection.send_notification(notification.clone()) {
                    log::debug!("couldn't send a Thread's record: {error}");
                }
            }
        }
        state.send_thread_list_changes();
    }

    /// The main checkout reads in flight, for tests to wait for.
    #[cfg(test)]
    pub(crate) fn take_main_checkout_reads(&self) -> Vec<Task<()>> {
        self.state()
            .main_checkout_reads
            .0
            .drain()
            .map(|(_, read)| read)
            .collect()
    }
}

/// `folder` in the main checkout of the repository it's in. `None` for a
/// folder in no repository, in a bare one, or when `git` can't tell.
async fn read_main_checkout(folder: &str) -> Option<String> {
    let path = Path::new(folder);
    // Saves running `git` for a folder that isn't on this computer.
    if !path.is_dir() {
        return None;
    }
    let output = git(
        path,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--git-common-dir",
            "--show-prefix",
        ],
    )
    .await?;
    let mut lines = output.lines();
    let common_dir = Path::new(lines.next()?.trim());
    let prefix = lines.next().unwrap_or_default().trim();
    // A linked worktree shares the main checkout's `.git` folder.
    if common_dir.file_name()? != ".git" {
        return None;
    }
    let main_checkout = common_dir
        .parent()?
        .join(prefix)
        .components()
        .collect::<PathBuf>();
    Some(main_checkout.to_string_lossy().into_owned())
}
