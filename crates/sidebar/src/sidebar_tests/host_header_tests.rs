//! Seam 2 for Host headers: the sidebar against in-process Hosts, each
//! standing in for a remote's `remote_server attach`.

use super::*;
use agent_client_protocol::{
    Agent as AcpAgent, Channel, Client, Dispatch, DynConnectTo, Error, Handled, UntypedMessage,
    schema::ProtocolVersion,
    v2::{self, InitializeOutcome, Responder},
};
use agent_servers::HostConnector;
use futures::{channel::oneshot, future::BoxFuture};
use gpui::Task;
use pretty_assertions::assert_eq;
use remote::{RemoteConnectionOptions, SshConnectionOptions};
use serde_json::{Value, json};
use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    rc::Rc,
};

const AGENT_ID: &str = "fake-agent";

#[derive(Default)]
struct TestLauncher {
    agents: parking_lot::Mutex<VecDeque<host::AgentProcess>>,
}

impl host::AgentLauncher for TestLauncher {
    fn resolve(
        &self,
        _agent_id: &host::AgentId,
    ) -> BoxFuture<'static, anyhow::Result<host::LaunchDescription>> {
        Box::pin(async {
            Ok(host::LaunchDescription {
                command: "fake-agent".into(),
                args: Vec::new(),
                env: Default::default(),
                mcp_servers: Vec::new(),
            })
        })
    }

    fn start(&self, _launch: &host::LaunchDescription) -> anyhow::Result<host::AgentProcess> {
        self.agents
            .lock()
            .pop_front()
            .ok_or_else(|| anyhow::anyhow!("no fake agent left to start"))
    }
}

/// A remote's Host, in-process.
#[derive(Clone)]
struct TestHost {
    host: host::Host,
    launcher: Arc<TestLauncher>,
    reachable: Rc<Cell<bool>>,
    connections: Rc<RefCell<Vec<Task<()>>>>,
}

impl TestHost {
    fn new(cx: &mut TestAppContext) -> Self {
        let launcher = Arc::new(TestLauncher::default());
        Self {
            host: host::Host::new(
                cx.background_executor.scheduler_executor(),
                launcher.clone(),
            ),
            launcher,
            reachable: Rc::new(Cell::new(true)),
            connections: Rc::default(),
        }
    }

    /// Whether Zed can reach the Host. An unreachable one also loses every
    /// connection Zed had.
    fn set_reachable(&self, reachable: bool) {
        self.reachable.set(reachable);
        if !reachable {
            self.connections.borrow_mut().clear();
        }
    }
}

/// Which in-process Host each remote reaches. Local projects reach none.
#[derive(Clone, Default)]
struct Remotes(Rc<RefCell<Vec<(String, TestHost)>>>);

impl Remotes {
    fn install(cx: &mut TestAppContext) -> Self {
        let remotes = Self::default();
        cx.update(|cx| {
            HostConnector::set_global(
                {
                    let remotes = remotes.clone();
                    move |project, cx| {
                        let remote = project.read(cx).remote_connection_options(cx)?.host_key();
                        let host = remotes
                            .0
                            .borrow()
                            .iter()
                            .find(|(assigned, _)| *assigned == remote)
                            .map(|(_, host)| host.clone())?;
                        if !host.reachable.get() {
                            return Some(Err(anyhow::anyhow!("the remote is unreachable")));
                        }
                        let (zed_end, host_end) = Channel::duplex();
                        host.connections
                            .borrow_mut()
                            .push(host.host.serve_client(host_end));
                        Some(Ok(DynConnectTo::new(zed_end)))
                    }
                },
                cx,
            )
        });
        remotes
    }

    fn assign(&self, remote: &RemoteConnectionOptions, host: &TestHost) {
        self.0.borrow_mut().push((remote.host_key(), host.clone()));
    }
}

fn init_host_test(cx: &mut TestAppContext) -> Arc<workspace::AppState> {
    init_test(cx);
    cx.update(|cx| {
        release_channel::init(semver::Version::new(0, 0, 0), cx);
        cx.set_app_identity("dev.zed.Zed", "Zed");
        agent_ui::host_thread_list::init(cx);
        let app_state = workspace::AppState::test(cx);
        workspace::init(app_state.clone(), cx);
        app_state
    })
}

async fn local_project(cx: &mut TestAppContext) -> Entity<project::Project> {
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/local", serde_json::json!({ "src": {} }))
        .await;
    project::Project::test(fs, ["/local".as_ref()], cx).await
}

async fn remote_project(
    folder: &str,
    app_state: &Arc<workspace::AppState>,
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) -> (
    Entity<project::Project>,
    Entity<remote_server::HeadlessProject>,
    RemoteConnectionOptions,
) {
    server_cx.update(|cx| release_channel::init(semver::Version::new(0, 0, 0), cx));
    let server_fs = FakeFs::new(server_cx.executor());
    server_fs
        .insert_tree(folder, serde_json::json!({ "src": {} }))
        .await;
    start_remote_project(
        &server_fs,
        Path::new(folder),
        app_state,
        None,
        cx,
        server_cx,
    )
    .await
}

fn thread_list_host_id(
    remote: &RemoteConnectionOptions,
    cx: &mut VisualTestContext,
) -> Option<agent_ui::host_thread_list::HostId> {
    cx.update(|_, cx| {
        agent_ui::host_thread_list::HostThreadList::global(cx)?
            .read(cx)
            .host_id(remote)
            .cloned()
    })
}

fn host_headers(sidebar: &Entity<Sidebar>, cx: &mut VisualTestContext) -> Vec<String> {
    visible_entries_as_strings(sidebar, cx)
        .into_iter()
        .filter(|entry| entry.starts_with('#'))
        .collect()
}

#[gpui::test]
async fn test_projects_on_one_host_show_no_host_headers(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let app_state = init_host_test(cx);
    let remotes = Remotes::install(cx);
    let host = TestHost::new(cx);
    let (project, _headless, remote) = remote_project("/project", &app_state, cx, server_cx).await;
    remotes.assign(&remote, &host);

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);
    cx.run_until_parked();

    assert!(
        thread_list_host_id(&remote, cx).is_some(),
        "Zed heard from the remote's Host"
    );
    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec!["v [project]"]
    );
}

#[gpui::test]
async fn test_project_groups_on_two_hosts_appear_under_their_host_headers(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let app_state = init_host_test(cx);
    let remotes = Remotes::install(cx);
    let host = TestHost::new(cx);
    let (remote_project, _headless, remote) =
        remote_project("/project", &app_state, cx, server_cx).await;
    remotes.assign(&remote, &host);
    let local_project = local_project(cx).await;

    let (multi_workspace, cx) = cx
        .add_window_view(|window, cx| MultiWorkspace::test_new(remote_project.clone(), window, cx));
    multi_workspace.update_in(cx, |multi_workspace, window, cx| {
        multi_workspace.test_add_workspace(local_project.clone(), window, cx);
    });
    let sidebar = setup_sidebar(&multi_workspace, cx);
    cx.run_until_parked();

    let remote_name = remote.display_name();
    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec![
            "# This computer".to_string(),
            "v [local]".to_string(),
            format!("# {remote_name} · Connected"),
            "v [project]".to_string(),
        ],
        "this computer's groups come first"
    );
}

#[gpui::test]
async fn test_two_connections_to_one_host_show_as_one_host_header(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
    other_server_cx: &mut TestAppContext,
) {
    let app_state = init_host_test(cx);
    let remotes = Remotes::install(cx);
    let host = TestHost::new(cx);
    let (first_project, _first_headless, first_remote) =
        remote_project("/project", &app_state, cx, server_cx).await;
    let (second_project, _second_headless, second_remote) =
        remote_project("/other", &app_state, cx, other_server_cx).await;
    // Two ssh aliases of one machine reach the same Host.
    remotes.assign(&first_remote, &host);
    remotes.assign(&second_remote, &host);
    let local_project = local_project(cx).await;

    let (multi_workspace, cx) = cx
        .add_window_view(|window, cx| MultiWorkspace::test_new(local_project.clone(), window, cx));
    multi_workspace.update_in(cx, |multi_workspace, window, cx| {
        multi_workspace.test_add_workspace(first_project.clone(), window, cx);
        multi_workspace.test_add_workspace(second_project.clone(), window, cx);
    });
    let sidebar = setup_sidebar(&multi_workspace, cx);
    cx.run_until_parked();

    assert_eq!(
        thread_list_host_id(&first_remote, cx),
        thread_list_host_id(&second_remote, cx)
    );
    let entries = visible_entries_as_strings(&sidebar, cx);
    assert_eq!(
        host_headers(&sidebar, cx).len(),
        2,
        "one header for the two connections: {entries:?}"
    );
    assert_eq!(entries[..2], ["# This computer", "v [local]"]);
    let remote_names = [first_remote.display_name(), second_remote.display_name()];
    assert!(
        remote_names
            .iter()
            .any(|name| entries[2] == format!("# {name} · Connected")),
        "{entries:?}"
    );
    let mut remote_groups = entries[3..].to_vec();
    remote_groups.sort();
    assert_eq!(remote_groups, ["v [other]", "v [project]"]);
}

#[gpui::test]
async fn test_an_unreachable_host_shows_last_known_and_its_header_stays_after_its_projects_close(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let app_state = init_host_test(cx);
    let remotes = Remotes::install(cx);
    let host = TestHost::new(cx);
    let (remote_project, _headless, remote) =
        remote_project("/project", &app_state, cx, server_cx).await;
    remotes.assign(&remote, &host);
    let local_project = local_project(cx).await;

    let (multi_workspace, cx) = cx
        .add_window_view(|window, cx| MultiWorkspace::test_new(local_project.clone(), window, cx));
    let remote_workspace = multi_workspace.update_in(cx, |multi_workspace, window, cx| {
        multi_workspace.test_add_workspace(remote_project.clone(), window, cx)
    });
    let sidebar = setup_sidebar(&multi_workspace, cx);
    cx.run_until_parked();
    let remote_name = remote.display_name();
    assert_eq!(
        host_headers(&sidebar, cx),
        vec![
            "# This computer".to_string(),
            format!("# {remote_name} · Connected"),
        ]
    );

    host.set_reachable(false);
    cx.run_until_parked();
    assert_eq!(
        host_headers(&sidebar, cx),
        vec![
            "# This computer".to_string(),
            format!("# {remote_name} · Unreachable · last known"),
        ]
    );

    // A dev container keeps running Threads after its projects close, so
    // its Host's header stays while any of its project groups is listed.
    multi_workspace
        .update_in(cx, |multi_workspace, window, cx| {
            multi_workspace.remove([remote_workspace], RemovalIntent::KeepProject, window, cx)
        })
        .await
        .expect("close the remote project");
    drop(remote_project);
    cx.run_until_parked();
    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec![
            "# This computer".to_string(),
            "v [local]".to_string(),
            format!("# {remote_name} · Not connected · last known"),
            "v [project]".to_string(),
        ]
    );
}

#[gpui::test]
async fn test_a_dev_container_is_its_own_host_with_its_container_name(cx: &mut TestAppContext) {
    init_host_test(cx);
    let local_project = local_project(cx).await;
    let (multi_workspace, cx) = cx
        .add_window_view(|window, cx| MultiWorkspace::test_new(local_project.clone(), window, cx));
    let container = RemoteConnectionOptions::Docker(remote::DockerConnectionOptions {
        name: "the-zed-dev".into(),
        container_id: "c0ffee".into(),
        remote_user: "dev".into(),
        ..Default::default()
    });
    let ssh_box = RemoteConnectionOptions::Ssh(SshConnectionOptions {
        host: "build-box".into(),
        ..Default::default()
    });
    multi_workspace.update(cx, |multi_workspace, _| {
        for remote in [container, ssh_box] {
            multi_workspace.test_add_project_group(workspace::ProjectGroup {
                key: ProjectGroupKey::new(
                    Some(remote),
                    PathList::new(&[PathBuf::from("/workspace")]),
                ),
                workspaces: Vec::new(),
                expanded: true,
            });
        }
    });
    let sidebar = setup_sidebar(&multi_workspace, cx);
    cx.run_until_parked();

    assert_eq!(
        host_headers(&sidebar, cx),
        vec!["# This computer", "# the-zed-dev", "# build-box"],
        "the container's Host isn't nested under this computer"
    );
    let container_icon = sidebar.read_with(cx, |sidebar, _| {
        sidebar
            .contents
            .entries
            .iter()
            .find_map(|entry| match entry {
                ListEntry::HostHeader(header) if header.label.as_ref() == "the-zed-dev" => {
                    Some(header.icon)
                }
                _ => None,
            })
    });
    assert_eq!(container_icon, Some(IconName::Box));
}

#[gpui::test]
async fn test_the_host_header_shows_its_logind_warning_and_offers_a_restart(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let app_state = init_host_test(cx);
    let remotes = Remotes::install(cx);
    let host = TestHost::new(cx);
    host.host.set_version_source(|| host::HostVersion {
        version: "0.230.0".into(),
        newer_installed_version: Some("0.231.0".into()),
    });
    host.host.add_notice(host::HostNotice::LogindKillsHost);
    let exit = host.host.wait_for_exit(host::ExitRules::default());
    let (remote_project, _headless, remote) =
        remote_project("/project", &app_state, cx, server_cx).await;
    remotes.assign(&remote, &host);
    let local_project = local_project(cx).await;

    let (multi_workspace, cx) = cx
        .add_window_view(|window, cx| MultiWorkspace::test_new(local_project.clone(), window, cx));
    multi_workspace.update_in(cx, |multi_workspace, window, cx| {
        multi_workspace.test_add_workspace(remote_project.clone(), window, cx);
    });
    let sidebar = setup_sidebar(&multi_workspace, cx);
    cx.run_until_parked();
    let remote_name = remote.display_name();
    assert_eq!(
        host_headers(&sidebar, cx),
        vec![
            "# This computer".to_string(),
            format!(
                "# {remote_name} · Connected [loginctl enable-linger] [Restart Host when idle]"
            ),
        ]
    );

    cx.update(|_, cx| {
        agent_ui::host_thread_list::HostThreadList::global(cx)
            .expect("Thread list")
            .update(cx, |list, cx| list.restart_host_when_idle(&remote, cx))
    })
    .await
    .expect("restart when idle");
    cx.run_until_parked();
    assert_eq!(exit.await, host::ExitReason::Restart);
    assert_eq!(
        host_headers(&sidebar, cx),
        vec![
            "# This computer".to_string(),
            format!("# {remote_name} · Connected [loginctl enable-linger] [Restarting when idle]"),
        ]
    );
}

/// A scripted ACP v2 agent behind a Host.
struct FakeAgent {
    connection: v2::ConnectionTo<Client>,
    requests: async_channel::Receiver<(UntypedMessage, Responder)>,
    _task: Task<()>,
}

impl FakeAgent {
    async fn launch(launcher: &TestLauncher, cx: &mut TestAppContext) -> Self {
        let (host_end, agent_end) = Channel::duplex();
        let (request_sender, requests) = async_channel::unbounded();
        let (connection_sender, connection) = oneshot::channel();
        let task = cx.background_spawn(async move {
            let result = AcpAgent
                .v2()
                .on_receive_request(
                    async move |_: acp::InitializeRequest,
                                responder: Responder<acp::InitializeResponse>,
                                _| {
                        responder.respond(acp::InitializeResponse::new(
                            ProtocolVersion::V2,
                            acp::Implementation::new("fake-agent", "1"),
                        ))
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_dispatch(
                    async move |dispatch: v2::Dispatch, _: v2::ConnectionTo<Client>| {
                        match dispatch {
                            Dispatch::Request(request, responder) => {
                                request_sender.try_send((request, responder)).ok();
                            }
                            Dispatch::Notification(_) => {}
                            response @ Dispatch::Response(..) => {
                                return Ok(Handled::No {
                                    message: response,
                                    retry: false,
                                });
                            }
                        }
                        Ok(Handled::Yes)
                    },
                    agent_client_protocol::on_receive_dispatch!(),
                )
                .connect_with(agent_end, async move |connection| {
                    connection_sender
                        .send(connection.clone())
                        .map_err(|_| Error::internal_error())?;
                    connection.incoming_closed().await;
                    Ok(())
                })
                .await;
            if let Err(error) = result {
                log::info!("fake agent stopped: {error}");
            }
        });
        launcher
            .agents
            .lock()
            .push_back(host::AgentProcess::new(host_end, ()));
        Self {
            connection: connection.await.expect("fake agent connection"),
            requests,
            _task: task,
        }
    }

    async fn answer(&self, method: &str, response: Value) {
        let (request, responder) = self.requests.recv().await.expect("agent request");
        assert_eq!(request.method(), method);
        responder.respond(response).expect("answer");
    }

    fn send_update(&self, session_id: &str, update: acp::SessionUpdate) {
        self.connection
            .send_notification(acp::UpdateSessionNotification::new(
                session_id.to_string(),
                update,
            ))
            .expect("send update");
    }
}

/// Another Zed app, Attached to the same Host.
struct OtherMachine {
    connection: v2::ConnectionTo<AcpAgent>,
    _task: Task<()>,
    _host_task: Task<()>,
}

impl OtherMachine {
    async fn attach(host: &TestHost, cx: &mut TestAppContext) -> Self {
        let (host_end, client_end) = Channel::duplex();
        let host_task = host.host.serve_client(host_end);
        let (connection_sender, connection) = oneshot::channel();
        let task = cx.background_spawn(async move {
            let result = Client
                .v2()
                .connect_with(client_end, async move |connection| {
                    connection_sender
                        .send(connection.clone())
                        .map_err(|_| Error::internal_error())?;
                    connection.incoming_closed().await;
                    Ok(())
                })
                .await;
            if let Err(error) = result {
                log::info!("other machine stopped: {error}");
            }
        });
        let connection = connection.await.expect("other machine's connection");
        let request = acp::InitializeRequest::new(
            ProtocolVersion::V2,
            acp::Implementation::new("zed-elsewhere", "1"),
        )
        .meta(acp::Meta::from_iter([(
            "zed".to_owned(),
            json!({ "agent": AGENT_ID }),
        )]));
        match connection
            .send_initialize(request)
            .block_task()
            .await
            .expect("initialize")
        {
            InitializeOutcome::Initialized(_) => {}
            outcome => panic!("unexpected initialize outcome: {outcome:?}"),
        }
        Self {
            connection,
            _task: task,
            _host_task: host_task,
        }
    }

    /// Starts a Thread in `folder`, whose turn the agent starts.
    async fn start_running_thread(
        &self,
        agent: &FakeAgent,
        folder: &str,
        session_id: &str,
        cx: &mut TestAppContext,
    ) {
        let created = self.connection.send_request(
            UntypedMessage::new("session/new", json!({ "cwd": folder, "mcpServers": [] }))
                .expect("message"),
        );
        let created = cx.background_spawn(created.block_task());
        agent
            .answer("session/new", json!({ "sessionId": session_id }))
            .await;
        created.await.expect("new session");
        agent.send_update(
            session_id,
            acp::SessionUpdate::UserMessage(
                acp::UserMessage::new("message-1").content(vec!["Hello".into()]),
            ),
        );
        agent.send_update(
            session_id,
            acp::SessionUpdate::StateUpdate(acp::StateUpdate::Running(
                acp::RunningStateUpdate::new(),
            )),
        );
        cx.run_until_parked();
    }
}

fn header_counts(
    sidebar: &Entity<Sidebar>,
    label: &str,
    cx: &mut VisualTestContext,
) -> (bool, usize) {
    sidebar.read_with(cx, |sidebar, _| {
        sidebar
            .contents
            .entries
            .iter()
            .find_map(|entry| match entry {
                ListEntry::ProjectHeader {
                    label: header_label,
                    has_running_threads,
                    waiting_thread_count,
                    ..
                } if header_label.as_ref() == label => {
                    Some((*has_running_threads, *waiting_thread_count))
                }
                _ => None,
            })
            .expect("project header")
    })
}

#[gpui::test]
async fn test_project_header_counts_threads_listed_only_from_the_host(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let app_state = init_host_test(cx);
    let remotes = Remotes::install(cx);
    let host = TestHost::new(cx);
    let agent = FakeAgent::launch(&host.launcher, cx).await;
    let elsewhere = OtherMachine::attach(&host, cx).await;
    elsewhere
        .start_running_thread(&agent, "/project", "session-1", cx)
        .await;
    let (remote_project, _headless, remote) =
        remote_project("/project", &app_state, cx, server_cx).await;
    remotes.assign(&remote, &host);

    let (multi_workspace, cx) = cx
        .add_window_view(|window, cx| MultiWorkspace::test_new(remote_project.clone(), window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);
    cx.run_until_parked();
    let entries = visible_entries_as_strings(&sidebar, cx);
    assert_eq!(entries.len(), 2, "{entries:?}");
    assert!(entries[1].ends_with("(running)"), "{entries:?}");
    assert_eq!(header_counts(&sidebar, "project", cx), (true, 0));

    let key = sidebar.read_with(cx, |sidebar, _| {
        sidebar
            .contents
            .entries
            .iter()
            .find_map(|entry| match entry {
                ListEntry::ProjectHeader { key, .. } => Some(key.clone()),
                _ => None,
            })
            .expect("project header")
    });
    sidebar.update(cx, |sidebar, cx| {
        sidebar.set_group_expanded(&key, false, cx);
        sidebar.update_entries(cx);
    });
    cx.run_until_parked();
    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec!["> [project]"]
    );
    assert_eq!(
        header_counts(&sidebar, "project", cx),
        (true, 0),
        "a collapsed group still shows the running Thread"
    );
}
