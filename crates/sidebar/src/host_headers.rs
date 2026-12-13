//! Host headers: with projects on more than one Host, the sidebar shows its
//! project groups under a header per Host (ADR 0012). It's a thin layer over
//! the project groups: they're sorted by Host, and a header row goes before
//! each Host's first group.

use crate::{ListEntry, Sidebar};
use agent_client_protocol::v2::schema as acp;
use agent_ui::host_thread_list::{
    HostConnection, HostId, HostNotice, HostSummary, HostThreadList, HostThreadStatus,
    LOGIND_KILLS_HOST_WARNING, RemoteKey,
};
use agent_ui::thread_metadata_store::ThreadMetadataStore;
use gpui::{AnyElement, App, Context, FontWeight, SharedString};
use remote::RemoteConnectionOptions;
use std::collections::HashSet;
use ui::{Tab, Tooltip, prelude::*};
use workspace::{ProjectGroup, ProjectGroupKey, notifications::DetachAndPromptErr as _};

/// Which Host a project group's projects are on.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum HostKey {
    ThisComputer,
    /// The id the Host reported, so one machine reached through several
    /// connections is one Host.
    Id(HostId),
    /// A remote whose Host Zed hasn't heard from, by its connection settings.
    Remote(RemoteKey),
}

#[derive(Clone, Debug)]
pub(crate) struct HostHeader {
    pub(crate) label: SharedString,
    pub(crate) icon: IconName,
    /// The remote to send the Host's actions through.
    remote: Option<RemoteConnectionOptions>,
    pub(crate) summary: Option<HostSummary>,
}

impl HostHeader {
    pub(crate) fn connection_label(&self) -> Option<&'static str> {
        Some(match self.summary.as_ref()?.connection {
            HostConnection::Connected => "Connected",
            HostConnection::Connecting => "Connecting…",
            HostConnection::Unreachable => "Unreachable · last known",
            HostConnection::NotConnected => "Not connected · last known",
        })
    }

    pub(crate) fn warns_about_logind(&self) -> bool {
        self.summary
            .as_ref()
            .is_some_and(|summary| summary.notices.contains(&HostNotice::LogindKillsHost))
    }

    /// The newer version a restart would bring, while Zed can still ask for
    /// it.
    pub(crate) fn offers_restart(&self) -> Option<&str> {
        let summary = self.summary.as_ref()?;
        if summary.restart_requested || summary.connection != HostConnection::Connected {
            return None;
        }
        summary.version.as_ref()?.newer_installed_version.as_deref()
    }

    pub(crate) fn restart_requested(&self) -> bool {
        self.summary
            .as_ref()
            .is_some_and(|summary| summary.restart_requested)
    }
}

fn host_key(remote: Option<&RemoteConnectionOptions>, list: &HostThreadList) -> HostKey {
    match remote {
        None => HostKey::ThisComputer,
        Some(remote) => match list.host_id(remote) {
            Some(host_id) => HostKey::Id(host_id.clone()),
            None => HostKey::Remote(RemoteKey::of(Some(remote))),
        },
    }
}

/// Sorts project groups by Host: this computer's first, then each other
/// Host's in the order its first group had. Within a Host, groups keep their
/// order.
pub(crate) fn sort_groups_by_host(groups: &mut [ProjectGroup], cx: &App) {
    let Some(list) = HostThreadList::global(cx) else {
        return;
    };
    let list = list.read(cx);
    let mut hosts = vec![HostKey::ThisComputer];
    for group in groups.iter() {
        let key = host_key(group.key.host(), list);
        if !hosts.contains(&key) {
            hosts.push(key);
        }
    }
    groups.sort_by_cached_key(|group| {
        let key = host_key(group.key.host(), list);
        hosts.iter().position(|host| *host == key)
    });
}

/// Puts a header row before each Host's first project group, when the
/// groups shown are on more than one Host.
pub(crate) fn insert_host_headers(
    entries: &mut Vec<ListEntry>,
    project_header_indices: &mut Vec<usize>,
    cx: &App,
) {
    let Some(list) = HostThreadList::global(cx) else {
        return;
    };
    let list = list.read(cx);
    let group_hosts = entries
        .iter()
        .filter_map(|entry| match entry {
            ListEntry::ProjectHeader { key, .. } => Some((host_key(key.host(), list), key)),
            _ => None,
        })
        .collect::<Vec<_>>();
    let mut hosts = Vec::<&HostKey>::new();
    for (host, _) in &group_hosts {
        if !hosts.contains(&host) {
            hosts.push(host);
        }
    }
    if hosts.len() < 2 {
        return;
    }
    let headers = hosts
        .into_iter()
        .map(|host| {
            let remotes = group_hosts
                .iter()
                .filter(|(group_host, _)| group_host == host)
                .filter_map(|(_, key)| key.host())
                .collect::<Vec<_>>();
            (host.clone(), host_header(&remotes, list))
        })
        .collect::<Vec<_>>();

    let mut current_host = None;
    let mut with_headers = Vec::with_capacity(entries.len() + headers.len());
    project_header_indices.clear();
    for entry in entries.drain(..) {
        if let ListEntry::ProjectHeader { key, .. } = &entry {
            let host = host_key(key.host(), list);
            if current_host.as_ref() != Some(&host) {
                if let Some((_, header)) = headers.iter().find(|(header, _)| *header == host) {
                    with_headers.push(ListEntry::HostHeader(header.clone()));
                }
                current_host = Some(host);
            }
            project_header_indices.push(with_headers.len());
        }
        with_headers.push(entry);
    }
    *entries = with_headers;
}

/// The header of a Host reached through `remotes`, none for this computer.
fn host_header(remotes: &[&RemoteConnectionOptions], list: &HostThreadList) -> HostHeader {
    let Some(first_remote) = remotes.first() else {
        return HostHeader {
            label: "This computer".into(),
            icon: IconName::Screen,
            remote: None,
            summary: None,
        };
    };
    // Of several connections to one Host, the best connected one speaks for
    // it.
    let (remote, summary) = remotes
        .iter()
        .filter_map(|remote| Some((*remote, list.host_summary(remote)?)))
        .min_by_key(|(_, summary)| match summary.connection {
            HostConnection::Connected => 0,
            HostConnection::Connecting => 1,
            HostConnection::Unreachable => 2,
            HostConnection::NotConnected => 3,
        })
        .map_or((*first_remote, None), |(remote, summary)| {
            (remote, Some(summary))
        });
    let (label, icon) = match first_remote {
        RemoteConnectionOptions::Wsl(options) => {
            (format!("WSL {}", options.distro_name), IconName::Linux)
        }
        RemoteConnectionOptions::Docker(_) => (first_remote.display_name(), IconName::Box),
        _ => (first_remote.display_name(), IconName::Server),
    };
    HostHeader {
        label: label.into(),
        icon,
        remote: Some(remote.clone()),
        summary,
    }
}

/// Whether any of the group's Threads listed from a Host, and open in no
/// view, runs, and how many wait for you. Open ones count through their
/// views.
pub(crate) fn listed_thread_counts(
    group_key: &ProjectGroupKey,
    live_sessions: &HashSet<acp::SessionId>,
    cx: &App,
) -> (bool, usize) {
    let Some(list) = HostThreadList::global(cx) else {
        return (false, 0);
    };
    let list = list.read(cx);
    let store = ThreadMetadataStore::global(cx).read(cx);
    let mut seen = HashSet::new();
    let mut running = false;
    let mut waiting = 0;
    for row in store
        .entries_for_main_worktree_path(group_key.path_list(), group_key.host())
        .chain(store.entries_for_path(group_key.path_list(), group_key.host()))
    {
        if !seen.insert(row.thread_id)
            || row
                .session_id
                .as_ref()
                .is_some_and(|session_id| live_sessions.contains(session_id))
        {
            continue;
        }
        match list.status(row).map(|status| status.status) {
            Some(HostThreadStatus::Running) => running = true,
            Some(HostThreadStatus::WaitingForYou) => waiting += 1,
            _ => {}
        }
    }
    (running, waiting)
}

impl Sidebar {
    pub(crate) fn render_host_header(
        &self,
        ix: usize,
        header: &HostHeader,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let restart_offer = header.offers_restart().map(|newer_version| {
            let remote = header.remote.clone();
            let tooltip = format!(
                "Version {newer_version} is installed. Restart the Host once no Thread is \
                 running or waiting to update it."
            );
            Button::new(("restart-host", ix), "Restart Host when idle")
                .label_size(LabelSize::Small)
                .tooltip(Tooltip::text(tooltip))
                .on_click(cx.listener(move |_, _, window, cx| {
                    let (Some(remote), Some(list)) = (remote.clone(), HostThreadList::global(cx))
                    else {
                        return;
                    };
                    list.update(cx, |list, cx| list.restart_host_when_idle(&remote, cx))
                        .detach_and_prompt_err(
                            "Couldn't ask the Host to restart",
                            window,
                            cx,
                            |_, _, _| None,
                        );
                }))
        });
        h_flex()
            .id(("host-header", ix))
            .w_full()
            .h(Tab::content_height(cx))
            .px_2()
            .gap_1p5()
            .border_b_1()
            .border_color(cx.theme().colors().border_variant)
            .child(
                Icon::new(header.icon)
                    .size(IconSize::Small)
                    .color(Color::Muted),
            )
            .child(
                Label::new(header.label.clone())
                    .size(LabelSize::Small)
                    .weight(FontWeight::SEMIBOLD)
                    .truncate(),
            )
            .when_some(header.connection_label(), |this, connection| {
                this.child(
                    Label::new(connection)
                        .size(LabelSize::Small)
                        .color(Color::Muted)
                        .truncate(),
                )
            })
            .when(header.warns_about_logind(), |this| {
                this.child(
                    div()
                        .id(("host-logind-warning", ix))
                        .child(
                            Icon::new(IconName::Warning)
                                .size(IconSize::Small)
                                .color(Color::Warning),
                        )
                        .tooltip(Tooltip::text(LOGIND_KILLS_HOST_WARNING)),
                )
            })
            .child(div().flex_1())
            .when(header.restart_requested(), |this| {
                this.child(
                    Label::new("Restarting when idle")
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
            })
            .children(restart_offer)
            .into_any_element()
    }
}
