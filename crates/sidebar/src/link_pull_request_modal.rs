use std::sync::Arc;

use agent_ui::ThreadId;
use collections::HashSet;
use github::{LinkFolder, PullRequestChoice, PullRequestKey, PullRequestStore};
use gpui::{DismissEvent, Task, WeakEntity, rems};
use picker::{Picker, PickerDelegate};
use ui::{ListItem, ListItemSpacing, prelude::*};
use util::ResultExt as _;
use workspace::Workspace;

const DEFAULT_HOST: &str = "github.com";

/// Opens Link PR… for a Thread: pick one of the open pull requests of its
/// repositories, or enter one as a URL or `owner/repo#N`.
pub(crate) fn open_link_pull_request(thread_id: ThreadId, window: &mut Window, cx: &mut App) {
    let Some(store) = PullRequestStore::global(cx) else {
        return;
    };
    let folders = store.read(cx).link_folders(thread_id, cx);
    if folders.is_empty() {
        return;
    }
    let Some(workspace) = Workspace::for_window(window, cx) else {
        return;
    };
    workspace.update(cx, |workspace, cx| {
        workspace.toggle_modal(window, cx, |window, cx| {
            let delegate = LinkPullRequestDelegate::new(thread_id, folders, store.downgrade());
            let mut picker = Picker::uniform_list(delegate, window, cx).initial_width(rems(34.));
            picker.delegate.load_choices(window, cx);
            picker
        });
    });
}

enum Entry {
    /// A pull request the user typed.
    Typed { folder: usize, key: PullRequestKey },
    Choice {
        folder: usize,
        choice: PullRequestChoice,
    },
}

pub(crate) struct LinkPullRequestDelegate {
    thread_id: ThreadId,
    folders: Vec<LinkFolder>,
    store: WeakEntity<PullRequestStore>,
    /// Open pull requests, with the index of the folder they are for.
    choices: Vec<(usize, PullRequestChoice)>,
    loading: bool,
    query: String,
    entries: Vec<Entry>,
    selected_index: usize,
    error: Option<SharedString>,
    pending: Option<Task<()>>,
    _load: Option<Task<()>>,
}

impl LinkPullRequestDelegate {
    fn new(
        thread_id: ThreadId,
        folders: Vec<LinkFolder>,
        store: WeakEntity<PullRequestStore>,
    ) -> Self {
        Self {
            thread_id,
            folders,
            store,
            choices: Vec::new(),
            loading: true,
            query: String::new(),
            entries: Vec::new(),
            selected_index: 0,
            error: None,
            pending: None,
            _load: None,
        }
    }

    fn folder_name(&self, folder: usize) -> String {
        self.folders
            .get(folder)
            .and_then(|folder| folder.folder.file_name())
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    fn rebuild_entries(&mut self) {
        let query = self.query.trim();
        self.entries.clear();
        if query.is_empty() {
            self.entries
                .extend(self.choices.iter().map(|(folder, choice)| Entry::Choice {
                    folder: *folder,
                    choice: choice.clone(),
                }));
        } else if let Some(entries) = self.typed_entries(query) {
            self.entries = entries;
        } else {
            let query = query.to_lowercase();
            self.entries.extend(
                self.choices
                    .iter()
                    .filter(|(_, choice)| {
                        format!(
                            "#{} {} {} {}/{}",
                            choice.key.number,
                            choice.title,
                            choice.head_ref_name,
                            choice.key.repository.owner,
                            choice.key.repository.name
                        )
                        .to_lowercase()
                        .contains(&query)
                    })
                    .map(|(folder, choice)| Entry::Choice {
                        folder: *folder,
                        choice: choice.clone(),
                    }),
            );
        }
        self.selected_index = self
            .selected_index
            .min(self.entries.len().saturating_sub(1));
    }

    /// One entry per folder the typed pull request could be linked to: the
    /// folders in its repository, else every folder. `None` if it doesn't
    /// read as a pull request.
    fn typed_entries(&self, query: &str) -> Option<Vec<Entry>> {
        let mut parsed = Vec::new();
        for (index, folder) in self.folders.iter().enumerate() {
            let host = folder
                .repository
                .as_ref()
                .map_or(DEFAULT_HOST, |repository| repository.host.as_ref());
            if let Ok(key) = PullRequestKey::parse(query, host) {
                parsed.push((index, folder, key));
            }
        }
        if parsed.is_empty() {
            return None;
        }
        let in_repository = parsed
            .iter()
            .filter(|(_, folder, key)| {
                folder
                    .repository
                    .as_ref()
                    .is_some_and(|repository| repository.same_as(&key.repository))
            })
            .map(|(index, _, key)| Entry::Typed {
                folder: *index,
                key: key.clone(),
            })
            .collect::<Vec<_>>();
        if !in_repository.is_empty() {
            return Some(in_repository);
        }
        Some(
            parsed
                .into_iter()
                .map(|(index, _, key)| Entry::Typed { folder: index, key })
                .collect(),
        )
    }

    fn load_choices(&mut self, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        let Some(store) = self.store.upgrade() else {
            self.loading = false;
            return;
        };
        let mut seen = HashSet::default();
        let tasks = self
            .folders
            .iter()
            .enumerate()
            .filter_map(|(index, folder)| {
                let repository = folder.repository.clone()?;
                seen.insert(repository.clone()).then(|| {
                    let task = store.update(cx, |store, cx| store.open_pull_requests(&repository, cx));
                    (index, task)
                })
            })
            .collect::<Vec<_>>();
        self._load = Some(cx.spawn_in(window, async move |picker, cx| {
            let mut choices = Vec::new();
            for (folder, task) in tasks {
                if let Some(found) = task.await.log_err() {
                    choices.extend(found.into_iter().map(|choice| (folder, choice)));
                }
            }
            picker
                .update(cx, |picker, cx| {
                    picker.delegate.choices = choices;
                    picker.delegate.loading = false;
                    picker.delegate.rebuild_entries();
                    cx.notify();
                })
                .ok();
        }));
    }
}

impl PickerDelegate for LinkPullRequestDelegate {
    type ListItem = ListItem;

    fn name() -> &'static str {
        "link pull request"
    }

    fn placeholder_text(&self, _window: &mut Window, _cx: &mut App) -> Arc<str> {
        "Pick a pull request, or enter its URL or owner/repo#number".into()
    }

    fn no_matches_text(&self, _window: &mut Window, _cx: &mut App) -> Option<SharedString> {
        Some(if self.loading && self.query.trim().is_empty() {
            "Loading open pull requests…".into()
        } else {
            "Enter a pull request URL or owner/repo#number".into()
        })
    }

    fn match_count(&self) -> usize {
        self.entries.len()
    }

    fn selected_index(&self) -> usize {
        self.selected_index
    }

    fn set_selected_index(&mut self, ix: usize, _: &mut Window, _: &mut Context<Picker<Self>>) {
        self.selected_index = ix;
    }

    fn update_matches(
        &mut self,
        query: String,
        _window: &mut Window,
        _cx: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        self.query = query;
        self.error = None;
        self.rebuild_entries();
        Task::ready(())
    }

    fn confirm(&mut self, _secondary: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        let Some(entry) = self.entries.get(self.selected_index) else {
            return;
        };
        let (folder, key) = match entry {
            Entry::Typed { folder, key } => (*folder, key.clone()),
            Entry::Choice { folder, choice } => (*folder, choice.key.clone()),
        };
        let Some(folder) = self.folders.get(folder).map(|folder| folder.folder.clone()) else {
            return;
        };
        let Some(store) = self.store.upgrade() else {
            return;
        };
        let thread_id = self.thread_id;
        let task = store.update(cx, |store, cx| {
            store.link_pull_request_by_hand(thread_id, folder, key, cx)
        });
        self.error = None;
        self.pending = Some(cx.spawn_in(window, async move |picker, cx| {
            let result = task.await;
            picker
                .update(cx, |picker, cx| {
                    picker.delegate.pending = None;
                    match result {
                        Ok(()) => cx.emit(DismissEvent),
                        Err(error) => {
                            picker.delegate.error = Some(error.to_string().into());
                            cx.notify();
                        }
                    }
                })
                .ok();
        }));
        cx.notify();
    }

    fn dismissed(&mut self, _: &mut Window, cx: &mut Context<Picker<Self>>) {
        cx.emit(DismissEvent);
    }

    fn render_match(
        &self,
        ix: usize,
        selected: bool,
        _window: &mut Window,
        _cx: &mut Context<Picker<Self>>,
    ) -> Option<Self::ListItem> {
        let (folder, title, details) = match self.entries.get(ix)? {
            Entry::Typed { folder, key } => (
                *folder,
                format!(
                    "Link {}/{}#{}",
                    key.repository.owner, key.repository.name, key.number
                ),
                key.repository.host.to_string(),
            ),
            Entry::Choice { folder, choice } => (
                *folder,
                format!("#{} {}", choice.key.number, choice.title),
                format!(
                    "{}/{} · {}",
                    choice.key.repository.owner,
                    choice.key.repository.name,
                    choice.head_ref_name
                ),
            ),
        };
        let details = if self.folders.len() > 1 {
            format!("{}: {details}", self.folder_name(folder))
        } else {
            details
        };
        Some(
            ListItem::new(("link-pull-request", ix))
                .inset(true)
                .spacing(ListItemSpacing::Sparse)
                .toggle_state(selected)
                .child(
                    h_flex()
                        .gap_2()
                        .justify_between()
                        .child(Label::new(title).truncate())
                        .child(
                            Label::new(details)
                                .size(LabelSize::Small)
                                .color(Color::Muted)
                                .truncate(),
                        ),
                ),
        )
    }

    fn render_footer(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Picker<Self>>,
    ) -> Option<AnyElement> {
        let (message, color) = if let Some(error) = &self.error {
            (error.clone(), Color::Error)
        } else if self.pending.is_some() {
            ("Reading the pull request from GitHub…".into(), Color::Muted)
        } else {
            return None;
        };
        Some(
            h_flex()
                .p_2()
                .child(Label::new(message).size(LabelSize::Small).color(color))
                .into_any_element(),
        )
    }
}
