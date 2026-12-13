//! Seam 2: Zed's real ACP client, conversation view and agent panel against
//! an in-process Host, standing in for `remote_server attach` over ssh. A
//! scripted ACP v2 agent sits behind the Host.

use crate::AgentPanel;
use crate::conversation_view::ConversationView;
use crate::test_support::{add_agent_panel, init_test};
use acp_thread::{AcpThread, AgentThreadEntry};
use agent_client_protocol::{
    Agent, Channel, Client, Dispatch, DynConnectTo, Error, Handled, UntypedMessage,
    schema::ProtocolVersion,
    v2::{self, Responder, schema as acp},
};
use agent_servers::{CustomAgentServer, HostConnector, HostThreadStatus, ReplayPage};
use anyhow::anyhow;
use fs::FakeFs;
use futures::{channel::oneshot, future::BoxFuture};
use gpui::{AppContext as _, Entity, Task, TestAppContext, VisualTestContext};
use parking_lot::Mutex;
use project::Project;
use serde_json::{Value, json};
use std::{
    cell::RefCell,
    collections::VecDeque,
    path::Path,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use util::path;
use workspace::{MultiWorkspace, notifications::simple_message_notification::MessageNotification};

mod thread_list_tests;

const AGENT_ID: &str = "fake-agent";
const SESSION_ID: &str = "session-1";

#[derive(Default)]
struct TestLauncher {
    agents: Mutex<VecDeque<host::AgentProcess>>,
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
            .ok_or_else(|| anyhow!("no fake agent left to start"))
    }
}

/// A scripted ACP v2 agent behind the Host. The test answers its requests.
struct FakeAgent {
    connection: v2::ConnectionTo<Client>,
    requests: async_channel::Receiver<(UntypedMessage, Responder)>,
    notifications: async_channel::Receiver<UntypedMessage>,
    _task: Task<()>,
}

impl FakeAgent {
    /// Creates the agent and queues it as the next one the Host starts.
    async fn launch(launcher: &TestLauncher, cx: &mut TestAppContext) -> Self {
        let (host_end, agent_end) = Channel::duplex();
        let (request_sender, requests) = async_channel::unbounded();
        let (notification_sender, notifications) = async_channel::unbounded();
        let (connection_sender, connection) = oneshot::channel();
        let task = cx.background_spawn(async move {
            let result = Agent
                .v2()
                .on_receive_request(
                    async move |_: acp::InitializeRequest,
                                responder: Responder<acp::InitializeResponse>,
                                _| {
                        responder.respond(
                            acp::InitializeResponse::new(
                                ProtocolVersion::V2,
                                acp::Implementation::new("fake-agent", "1"),
                            )
                            .capabilities(
                                acp::AgentCapabilities::new()
                                    .session(acp::SessionCapabilities::new()),
                            ),
                        )
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_dispatch(
                    async move |dispatch: v2::Dispatch, _: v2::ConnectionTo<Client>| {
                        match dispatch {
                            Dispatch::Request(request, responder) => {
                                request_sender.try_send((request, responder)).ok();
                            }
                            Dispatch::Notification(notification) => {
                                notification_sender.try_send(notification).ok();
                            }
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
            notifications,
            _task: task,
        }
    }

    async fn next_request(&self) -> (UntypedMessage, Responder) {
        self.requests.recv().await.expect("agent request")
    }

    /// Answers the next request, which must be `method`.
    async fn answer(&self, method: &str, response: Value) -> Value {
        let (request, responder) = self.next_request().await;
        assert_eq!(request.method(), method);
        responder.respond(response).expect("answer");
        request.params
    }

    fn send_update(&self, update: acp::SessionUpdate) {
        self.connection
            .send_notification(acp::UpdateSessionNotification::new(SESSION_ID, update))
            .expect("send update");
    }

    fn requests_so_far(&self) -> Vec<String> {
        std::iter::from_fn(|| self.requests.try_recv().ok())
            .map(|(request, _)| request.method)
            .collect()
    }

    fn notifications_so_far(&self) -> Vec<String> {
        std::iter::from_fn(|| self.notifications.try_recv().ok())
            .map(|notification| notification.method)
            .collect()
    }
}

/// The remote's Host, in-process. Every connection Zed makes to it is
/// served here.
struct TestHost {
    host: host::Host,
    launcher: Arc<TestLauncher>,
    connections: Rc<RefCell<Vec<Task<()>>>>,
    attaches: Rc<std::cell::Cell<usize>>,
    reachable: Rc<std::cell::Cell<bool>>,
}

impl TestHost {
    fn install(cx: &mut TestAppContext) -> Self {
        let launcher = Arc::new(TestLauncher::default());
        let host = host::Host::new(
            cx.background_executor.scheduler_executor(),
            launcher.clone(),
        );
        let connections = Rc::new(RefCell::new(Vec::new()));
        let attaches = Rc::new(std::cell::Cell::new(0));
        let reachable = Rc::new(std::cell::Cell::new(true));
        cx.update(|cx| {
            HostConnector::set_global(
                {
                    let host = host.clone();
                    let connections = connections.clone();
                    let attaches = attaches.clone();
                    let reachable = reachable.clone();
                    move |_project, _cx| {
                        if !reachable.get() {
                            return Some(Err(anyhow!("the remote is unreachable")));
                        }
                        attaches.set(attaches.get() + 1);
                        let (zed_end, host_end) = Channel::duplex();
                        connections.borrow_mut().push(host.serve_client(host_end));
                        Some(Ok(DynConnectTo::new(zed_end)))
                    }
                },
                cx,
            )
        });
        Self {
            host,
            launcher,
            connections,
            attaches,
            reachable,
        }
    }

    fn attach_count(&self) -> usize {
        self.attaches.get()
    }

    /// Ends every connection to the Host, as a dropped ssh connection does.
    fn drop_connections(&self) {
        self.connections.borrow_mut().clear();
    }

    /// Whether Zed can reach the Host. An unreachable one also loses every
    /// connection Zed had.
    fn set_reachable(&self, reachable: bool) {
        self.reachable.set(reachable);
        if !reachable {
            self.drop_connections();
        }
    }
}

fn init(cx: &mut TestAppContext) {
    init_test(cx);
    cx.update(crate::thread_metadata_store::ThreadMetadataStore::init_global);
}

async fn test_project(cx: &mut TestAppContext) -> Entity<Project> {
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/project"), json!({ "file.txt": "" }))
        .await;
    Project::test(fs, [Path::new(path!("/project"))], cx).await
}

fn open_window(project: &Entity<Project>, cx: &mut TestAppContext) -> VisualTestContext {
    let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    VisualTestContext::from_window(window.into(), cx)
}

fn workspace_of(cx: &mut VisualTestContext) -> Entity<workspace::Workspace> {
    cx.update(|window, cx| {
        window
            .root::<MultiWorkspace>()
            .flatten()
            .expect("multi workspace")
            .read(cx)
            .workspace()
            .clone()
    })
}

fn conversation(
    panel: &Entity<AgentPanel>,
    cx: &mut VisualTestContext,
) -> Entity<ConversationView> {
    panel.read_with(cx, |panel, _| {
        panel
            .active_thread_view_for_tests()
            .cloned()
            .expect("conversation view")
    })
}

fn shown_thread(panel: &Entity<AgentPanel>, cx: &mut VisualTestContext) -> Entity<AcpThread> {
    panel.read_with(cx, |panel, cx| {
        panel.active_agent_thread(cx).unwrap_or_else(|| {
            let error = panel
                .active_thread_view_for_tests()
                .and_then(|view| view.read(cx).load_error_message());
            panic!("no thread is shown; load error: {error:?}")
        })
    })
}

/// The text of each entry the Thread shows.
fn transcript(thread: &Entity<AcpThread>, cx: &mut VisualTestContext) -> Vec<String> {
    // Streamed text reaches the Thread's entries a little later.
    cx.executor()
        .advance_clock(std::time::Duration::from_secs(1));
    cx.run_until_parked();
    thread.read_with(cx, |thread, cx| {
        thread
            .entries()
            .iter()
            .map(|entry| match entry {
                AgentThreadEntry::UserMessage(message) => {
                    format!("user: {}", message.content.to_markdown(cx).trim())
                }
                AgentThreadEntry::AssistantMessage(message) => {
                    let markdown = message.to_markdown(cx);
                    let text = markdown.trim().trim_start_matches("## Assistant").trim();
                    format!("agent: {text}")
                }
                _ => "other".to_owned(),
            })
            .collect()
    })
}

fn user_message(message_id: &str, text: &str) -> acp::SessionUpdate {
    acp::SessionUpdate::UserMessage(acp::UserMessage::new(message_id).content(vec![text.into()]))
}

fn agent_text(text: &str) -> acp::SessionUpdate {
    acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new(text.into(), "reply-1"))
}

fn running() -> acp::SessionUpdate {
    acp::SessionUpdate::StateUpdate(acp::StateUpdate::Running(acp::RunningStateUpdate::new()))
}

fn idle(stop_reason: acp::StopReason) -> acp::SessionUpdate {
    acp::SessionUpdate::StateUpdate(acp::StateUpdate::Idle(
        acp::IdleStateUpdate::new().stop_reason(stop_reason),
    ))
}

/// Opens a new Thread with the agent in `panel`, and sends one message whose
/// turn the agent starts but doesn't finish.
async fn start_running_thread(
    panel: &Entity<AgentPanel>,
    agent: &FakeAgent,
    cx: &mut VisualTestContext,
) {
    start_running_thread_with(AGENT_ID, panel, agent, cx).await
}

async fn start_running_thread_with(
    agent_id: &'static str,
    panel: &Entity<AgentPanel>,
    agent: &FakeAgent,
    cx: &mut VisualTestContext,
) {
    panel.update_in(cx, |panel, window, cx| {
        panel.open_external_thread_with_server(
            Rc::new(CustomAgentServer::new(agent_id.into())),
            window,
            cx,
        );
    });
    agent
        .answer("session/new", json!({ "sessionId": SESSION_ID }))
        .await;
    cx.run_until_parked();

    let view = panel.read_with(cx, |panel, cx| panel.active_thread_view(cx).unwrap());
    let message_editor = view.read_with(cx, |view, _| view.message_editor.clone());
    message_editor.update_in(cx, |editor, window, cx| {
        editor.set_text("Hello", window, cx)
    });
    view.update_in(cx, |view, window, cx| view.send(window, cx));
    agent
        .answer("session/prompt", json!({ "messageId": "message-1" }))
        .await;
    agent.send_update(user_message("message-1", "Hello"));
    agent.send_update(running());
    agent.send_update(agent_text("Hi"));
    cx.run_until_parked();
}

#[gpui::test]
async fn test_host_thread_keeps_running_after_its_window_closes(cx: &mut TestAppContext) {
    init(cx);
    let host = TestHost::install(cx);
    let agent = FakeAgent::launch(&host.launcher, cx).await;
    let project = test_project(cx).await;

    let mut window_cx = open_window(&project, cx);
    let panel = add_agent_panel(&workspace_of(&mut window_cx), &mut window_cx);
    start_running_thread(&panel, &agent, &mut window_cx).await;
    let thread = shown_thread(&panel, &mut window_cx);
    assert_eq!(
        transcript(&thread, &mut window_cx),
        ["user: Hello", "agent: Hi"]
    );

    // Closing the window only Detaches: the turn goes on in the Host.
    window_cx.update(|window, _| window.remove_window());
    drop((panel, thread));
    cx.run_until_parked();
    assert_eq!(agent.notifications_so_far(), Vec::<String>::new());
    assert_eq!(agent.requests_so_far(), Vec::<String>::new());

    agent.send_update(agent_text(" there"));
    agent.send_update(idle(acp::StopReason::EndTurn));
    cx.run_until_parked();

    // Reopening replays the Thread's last page, then shows live updates.
    let mut window_cx = open_window(&project, cx);
    let panel = add_agent_panel(&workspace_of(&mut window_cx), &mut window_cx);
    panel.update_in(&mut window_cx, |panel, window, cx| {
        panel.open_restored_thread_with_server(
            Rc::new(CustomAgentServer::new(AGENT_ID.into())),
            SESSION_ID.into(),
            window,
            cx,
        );
    });
    window_cx.run_until_parked();
    let thread = shown_thread(&panel, &mut window_cx);
    assert_eq!(
        transcript(&thread, &mut window_cx),
        ["user: Hello", "agent: Hi there"]
    );
    let replay = conversation(&panel, &mut window_cx).read_with(&window_cx, |view, cx| {
        let host = view.host_connection_state().expect("Host connection");
        host.read(cx)
            .thread(&SESSION_ID.into())
            .and_then(|thread| thread.replay)
    });
    assert_eq!(
        replay,
        Some(ReplayPage {
            from_turn: 0,
            turn_count: 1
        })
    );

    agent.send_update(user_message("message-2", "Next"));
    window_cx.run_until_parked();
    assert_eq!(
        transcript(&thread, &mut window_cx),
        ["user: Hello", "agent: Hi there", "user: Next"]
    );
    // Attaching never reached the agent: the Host answered the resume.
    assert_eq!(agent.requests_so_far(), Vec::<String>::new());
}

#[gpui::test]
async fn test_quitting_never_cancels_a_host_thread(cx: &mut TestAppContext) {
    init(cx);
    let host = TestHost::install(cx);
    let agent = FakeAgent::launch(&host.launcher, cx).await;
    let project = test_project(cx).await;

    let mut window_cx = open_window(&project, cx);
    let panel = add_agent_panel(&workspace_of(&mut window_cx), &mut window_cx);
    start_running_thread(&panel, &agent, &mut window_cx).await;

    // Closing the Thread's view releases its session without closing it.
    panel.update_in(&mut window_cx, |panel, window, cx| {
        panel.open_external_thread_with_server(
            Rc::new(CustomAgentServer::new(AGENT_ID.into())),
            window,
            cx,
        );
    });
    agent
        .answer("session/new", json!({ "sessionId": "session-2" }))
        .await;
    window_cx.run_until_parked();

    cx.update(|cx| cx.quit());
    cx.run_until_parked();
    assert_eq!(agent.notifications_so_far(), Vec::<String>::new());
    assert_eq!(agent.requests_so_far(), Vec::<String>::new());
}

#[gpui::test]
async fn test_v1_only_agent_is_launched_directly(cx: &mut TestAppContext) {
    init(cx);
    // A Host refuses an agent that only speaks ACP v1, the way the real Host
    // does after the agent answers `initialize` with v1.
    let attaches = Rc::new(RefCell::new(Vec::new()));
    cx.update(|cx| {
        HostConnector::set_global(
            {
                let attaches = attaches.clone();
                move |_project, cx| {
                    let (zed_end, host_end) = Channel::duplex();
                    attaches.borrow_mut().push(cx.background_spawn(async move {
                        Agent
                            .v2()
                            .on_receive_request(
                                async move |_: acp::InitializeRequest,
                                            responder: Responder<acp::InitializeResponse>,
                                            _| {
                                    responder.respond_with_error(Error::from(
                                        acp::Error::unsupported_protocol_version(
                                            ProtocolVersion::V2,
                                            &[ProtocolVersion::V1],
                                        ),
                                    ))
                                },
                                agent_client_protocol::on_receive_request!(),
                            )
                            .connect_to(host_end)
                            .await
                            .ok();
                    }));
                    Some(Ok(DynConnectTo::new(zed_end)))
                }
            },
            cx,
        )
    });
    let project = test_project(cx).await;
    let mut window_cx = open_window(&project, cx);
    let panel = add_agent_panel(&workspace_of(&mut window_cx), &mut window_cx);
    panel.update_in(&mut window_cx, |panel, window, cx| {
        panel.open_external_thread_with_server(
            Rc::new(CustomAgentServer::new(AGENT_ID.into())),
            window,
            cx,
        );
    });
    window_cx.run_until_parked();

    assert_eq!(attaches.borrow().len(), 1);
    // Launching directly resolves the agent's command from Zed's own agent
    // servers, which don't know this one.
    let error = conversation(&panel, &mut window_cx)
        .read_with(&window_cx, |view, _| view.load_error_message())
        .expect("load error");
    assert!(
        error.contains("is not registered"),
        "expected the direct launch to run, got: {error}"
    );
}

#[gpui::test]
async fn test_dropped_connection_attaches_again(cx: &mut TestAppContext) {
    init(cx);
    let host = TestHost::install(cx);
    let agent = FakeAgent::launch(&host.launcher, cx).await;
    let project = test_project(cx).await;
    let mut window_cx = open_window(&project, cx);
    let panel = add_agent_panel(&workspace_of(&mut window_cx), &mut window_cx);
    start_running_thread(&panel, &agent, &mut window_cx).await;
    assert_eq!(host.attach_count(), 1);

    host.drop_connections();
    window_cx.run_until_parked();
    assert_eq!(host.attach_count(), 2);
    let thread = shown_thread(&panel, &mut window_cx);
    assert_eq!(
        transcript(&thread, &mut window_cx),
        ["user: Hello", "agent: Hi"]
    );
    agent.send_update(agent_text(" again"));
    window_cx.run_until_parked();

    let thread = shown_thread(&panel, &mut window_cx);
    assert_eq!(
        transcript(&thread, &mut window_cx),
        ["user: Hello", "agent: Hi again"]
    );
    assert_eq!(agent.notifications_so_far(), Vec::<String>::new());
}

#[gpui::test]
async fn test_zed_never_continues_a_host_thread_after_a_usage_limit(cx: &mut TestAppContext) {
    init(cx);
    let host = TestHost::install(cx);
    // Only Zed could send a continue message here.
    host.host.set_continue_after_usage_limit(false);
    let agent = FakeAgent::launch(&host.launcher, cx).await;
    let project = test_project(cx).await;
    let mut window_cx = open_window(&project, cx);
    let panel = add_agent_panel(&workspace_of(&mut window_cx), &mut window_cx);
    start_running_thread_with(
        agent_servers::CLAUDE_AGENT_ID,
        &panel,
        &agent,
        &mut window_cx,
    )
    .await;

    let mut limit = acp::Error::internal_error();
    limit.message = "Internal error: You've hit your limit · resets 3pm (Europe/Warsaw)".into();
    agent.send_update(idle(acp::StopReason::Error(
        acp::ErrorStopReason::new().error(limit),
    )));
    window_cx.run_until_parked();
    let view = panel.read_with(&window_cx, |panel, cx| {
        panel.active_thread_view(cx).unwrap()
    });
    view.read_with(&window_cx, |view, _| {
        assert!(view.hit_usage_limit());
        assert!(!view.is_waiting_for_usage_limit());
    });

    window_cx
        .executor()
        .advance_clock(std::time::Duration::from_secs(6 * 60 * 60));
    window_cx.run_until_parked();
    assert_eq!(agent.requests_so_far(), Vec::<String>::new());
}

#[gpui::test]
async fn test_a_host_thread_shows_when_it_continues_after_a_usage_limit_and_can_be_stopped(
    cx: &mut TestAppContext,
) {
    init(cx);
    let host = TestHost::install(cx);
    let agent = FakeAgent::launch(&host.launcher, cx).await;
    let project = test_project(cx).await;
    let mut window_cx = open_window(&project, cx);
    let panel = add_agent_panel(&workspace_of(&mut window_cx), &mut window_cx);
    start_running_thread_with(
        agent_servers::CLAUDE_AGENT_ID,
        &panel,
        &agent,
        &mut window_cx,
    )
    .await;

    let mut limit = acp::Error::new(-32003, "You've hit your limit · resets 3pm (Europe/Warsaw)");
    limit.data = Some(json!({
        "errorKind": "rate_limit",
        "rateLimit": {"status": "rejected", "resetsAt": 4102444800u64},
    }));
    agent.send_update(idle(acp::StopReason::Error(
        acp::ErrorStopReason::new().error(limit),
    )));
    window_cx.run_until_parked();
    let view = panel.read_with(&window_cx, |panel, cx| {
        panel.active_thread_view(cx).unwrap()
    });
    let status = view.read_with(&window_cx, |view, cx| view.usage_limit_status(cx));
    assert!(
        status
            .as_deref()
            .is_some_and(|status| status.starts_with("This thread continues on its own")),
        "{status:?}"
    );
    assert!(view.read_with(&window_cx, |view, cx| view.can_stop_usage_limit_wait(cx)));

    view.update(&mut window_cx, |view, cx| {
        view.dont_continue_after_usage_limit(cx)
    });
    window_cx.run_until_parked();
    let host_state = conversation(&panel, &mut window_cx)
        .read_with(&window_cx, |view, _| view.host_connection_state())
        .expect("Host connection");
    assert_eq!(
        host_state.read_with(&window_cx, |host, _| host.status(&SESSION_ID.into())),
        Some(HostThreadStatus::Stopped),
        "Don't Continue reaches the Host as Stop"
    );
    assert_eq!(
        view.read_with(&window_cx, |view, cx| view.usage_limit_status(cx)),
        None
    );
}

#[gpui::test]
async fn test_a_host_thread_says_when_it_wont_continue_after_a_usage_limit(
    cx: &mut TestAppContext,
) {
    init(cx);
    let host = TestHost::install(cx);
    let agent = FakeAgent::launch(&host.launcher, cx).await;
    let project = test_project(cx).await;
    let mut window_cx = open_window(&project, cx);
    let panel = add_agent_panel(&workspace_of(&mut window_cx), &mut window_cx);
    start_running_thread_with(
        agent_servers::CLAUDE_AGENT_ID,
        &panel,
        &agent,
        &mut window_cx,
    )
    .await;

    let mut limit = acp::Error::internal_error();
    limit.message = "Internal error: You've hit your limit · resets 3pm (Europe/Warsaw)".into();
    agent.send_update(idle(acp::StopReason::Error(
        acp::ErrorStopReason::new().error(limit),
    )));
    window_cx.run_until_parked();
    let view = panel.read_with(&window_cx, |panel, cx| {
        panel.active_thread_view(cx).unwrap()
    });
    // Neither the error nor a usage endpoint gives this Host the reset time.
    assert_eq!(
        view.read_with(&window_cx, |view, cx| view.usage_limit_status(cx))
            .as_deref(),
        Some("The reset time is unknown, so this thread won't continue on its own.")
    );
    assert!(!view.read_with(&window_cx, |view, cx| view.can_stop_usage_limit_wait(cx)));
}

#[gpui::test]
async fn test_logind_notice_shows_once_per_remote(cx: &mut TestAppContext) {
    init(cx);
    let host = TestHost::install(cx);
    host.host.add_notice(host::HostNotice::LogindKillsHost);
    let agent = FakeAgent::launch(&host.launcher, cx).await;
    let project = test_project(cx).await;
    let mut window_cx = open_window(&project, cx);
    let workspace = workspace_of(&mut window_cx);
    let panel = add_agent_panel(&workspace, &mut window_cx);
    start_running_thread(&panel, &agent, &mut window_cx).await;
    let notices = |workspace: &Entity<workspace::Workspace>, cx: &mut VisualTestContext| {
        workspace.read_with(cx, |workspace, _| workspace.notification_ids().len())
    };
    assert_eq!(notices(&workspace, &mut window_cx), 1);

    // Another Thread, and the Host telling every client again, don't repeat it.
    workspace.update_in(&mut window_cx, |workspace, _, cx| {
        workspace.clear_all_notifications(cx)
    });
    panel.update_in(&mut window_cx, |panel, window, cx| {
        panel.open_external_thread_with_server(
            Rc::new(CustomAgentServer::new(AGENT_ID.into())),
            window,
            cx,
        );
    });
    agent
        .answer("session/new", json!({ "sessionId": "session-2" }))
        .await;
    host.host.add_notice(host::HostNotice::LogindKillsHost);
    window_cx.run_until_parked();
    assert_eq!(notices(&workspace, &mut window_cx), 0);
}

#[gpui::test]
async fn test_terminal_sign_in_resumes_a_host_thread_that_needs_it(cx: &mut TestAppContext) {
    init(cx);
    let host = TestHost::install(cx);
    let agent = FakeAgent::launch(&host.launcher, cx).await;
    let project = test_project(cx).await;
    let mut window_cx = open_window(&project, cx);
    let panel = add_agent_panel(&workspace_of(&mut window_cx), &mut window_cx);
    start_running_thread(&panel, &agent, &mut window_cx).await;
    agent.send_update(idle(acp::StopReason::EndTurn));
    window_cx.run_until_parked();

    // The agent refuses the next message until someone signs in.
    let view = panel.read_with(&window_cx, |panel, cx| {
        panel.active_thread_view(cx).unwrap()
    });
    let message_editor = view.read_with(&window_cx, |view, _| view.message_editor.clone());
    message_editor.update_in(&mut window_cx, |editor, window, cx| {
        editor.set_text("Again", window, cx)
    });
    view.update_in(&mut window_cx, |view, window, cx| view.send(window, cx));
    let (request, responder) = agent.next_request().await;
    assert_eq!(request.method(), "session/prompt");
    responder
        .respond_with_error(Error::auth_required())
        .expect("refuse");
    window_cx.run_until_parked();
    let conversation = conversation(&panel, &mut window_cx);
    assert!(conversation.read_with(&window_cx, |view, _| view.shows_sign_in()));

    conversation.update_in(&mut window_cx, |view, window, cx| {
        view.finish_terminal_sign_in_for_tests(window, cx)
    });
    let (request, _responder) = agent.next_request().await;
    assert_eq!(request.method(), "session/prompt");
    assert_eq!(
        request.params["prompt"],
        json!([{"type": "text", "text": "Again"}])
    );
}

#[gpui::test]
async fn test_unknown_host_extensions_are_ignored(cx: &mut TestAppContext) {
    init(cx);
    // A newer Host than this Zed: it sends `_zed` methods, fields and a
    // status this Zed doesn't know.
    let host_connection = Rc::new(RefCell::new(None));
    let serving = Rc::new(RefCell::new(Vec::new()));
    cx.update(|cx| {
        HostConnector::set_global(
            {
                let host_connection = host_connection.clone();
                let serving = serving.clone();
                move |_project, cx| {
                    let (zed_end, host_end) = Channel::duplex();
                    let (sender, received) = oneshot::channel();
                    serving.borrow_mut().push(cx.background_spawn(async move {
                        newer_host(host_end, sender).await;
                    }));
                    *host_connection.borrow_mut() = Some(received);
                    Some(Ok(DynConnectTo::new(zed_end)))
                }
            },
            cx,
        )
    });
    let project = test_project(cx).await;
    let mut window_cx = open_window(&project, cx);
    let panel = add_agent_panel(&workspace_of(&mut window_cx), &mut window_cx);
    panel.update_in(&mut window_cx, |panel, window, cx| {
        panel.open_external_thread_with_server(
            Rc::new(CustomAgentServer::new(AGENT_ID.into())),
            window,
            cx,
        );
    });
    window_cx.run_until_parked();
    let received = host_connection.borrow_mut().take().expect("attached");
    let host = received.await.expect("host connection");

    let notify = |method: &str, params: Value| {
        host.send_notification(UntypedMessage::new(method, params).expect("message"))
            .expect("notify");
    };
    notify(
        "_zed/thread_status",
        json!({"sessionId": SESSION_ID, "status": "dreaming", "since": "later"}),
    );
    notify("_zed/something_new", json!({"sessionId": SESSION_ID}));
    notify("_zed/host_notice", json!({"type": "brand_new_notice"}));
    notify(
        "_zed/message_queue",
        json!({"sessionId": SESSION_ID, "messages": [], "paused": false, "priority": 3}),
    );
    let unknown_request = host
        .send_request(UntypedMessage::new("_zed/ask_something_new", json!({})).expect("message"));
    notify(
        "session/update",
        json!({
            "sessionId": SESSION_ID,
            "update": {
                "sessionUpdate": "agent_message_chunk",
                "messageId": "reply-1",
                "content": {"type": "text", "text": "Still here"},
                "_meta": {"zed": {"somethingNew": true}},
            },
        }),
    );
    window_cx.run_until_parked();
    assert!(unknown_request.block_task().await.is_err());

    let thread = shown_thread(&panel, &mut window_cx);
    assert_eq!(transcript(&thread, &mut window_cx), ["agent: Still here"]);
    let status = conversation(&panel, &mut window_cx).read_with(&window_cx, |view, cx| {
        let host = view.host_connection_state().expect("Host connection");
        host.read(cx).status(&SESSION_ID.into())
    });
    assert_eq!(status, Some(agent_servers::HostThreadStatus::Unknown));
}

/// A Host that answers `initialize` and `session/new`, and lets the test
/// send it anything else.
async fn newer_host(transport: Channel, connection: oneshot::Sender<v2::ConnectionTo<Client>>) {
    let result = Agent
        .v2()
        .on_receive_request(
            async move |_: acp::InitializeRequest,
                        responder: Responder<acp::InitializeResponse>,
                        _| {
                responder.respond(
                    acp::InitializeResponse::new(
                        ProtocolVersion::V2,
                        acp::Implementation::new("fake-agent", "1"),
                    )
                    .capabilities(
                        acp::AgentCapabilities::new().session(acp::SessionCapabilities::new()),
                    )
                    .meta(acp::Meta::from_iter([(
                        "zed".to_owned(),
                        json!({"hostVersion": "99.0.0"}),
                    )])),
                )
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |_: acp::NewSessionRequest,
                        responder: Responder<acp::NewSessionResponse>,
                        _| {
                responder.respond(acp::NewSessionResponse::new(SESSION_ID))
            },
            agent_client_protocol::on_receive_request!(),
        )
        .connect_with(transport, async move |host| {
            connection.send(host.clone()).ok();
            host.incoming_closed().await;
            Ok(())
        })
        .await;
    if let Err(error) = result {
        log::info!("newer Host stopped: {error}");
    }
}

#[gpui::test]
async fn test_scrolling_up_loads_earlier_pages_of_a_long_host_thread(cx: &mut TestAppContext) {
    init(cx);
    let host = TestHost::install(cx);
    let agent = FakeAgent::launch(&host.launcher, cx).await;
    let project = test_project(cx).await;
    let mut window_cx = open_window(&project, cx);
    let panel = add_agent_panel(&workspace_of(&mut window_cx), &mut window_cx);
    start_running_thread(&panel, &agent, &mut window_cx).await;
    agent.send_update(idle(acp::StopReason::EndTurn));
    for turn in 1..25 {
        agent.send_update(user_message(&format!("turn-{turn}"), &format!("Q{turn}")));
        agent.send_update(running());
        agent.send_update(agent_text(&format!("A{turn}")));
        agent.send_update(idle(acp::StopReason::EndTurn));
    }
    window_cx.run_until_parked();
    window_cx.update(|window, _| window.remove_window());
    drop(panel);
    cx.run_until_parked();

    let mut window_cx = open_window(&project, cx);
    let panel = add_agent_panel(&workspace_of(&mut window_cx), &mut window_cx);
    panel.update_in(&mut window_cx, |panel, window, cx| {
        panel.open_restored_thread_with_server(
            Rc::new(CustomAgentServer::new(AGENT_ID.into())),
            SESSION_ID.into(),
            window,
            cx,
        );
    });
    window_cx.run_until_parked();
    let user_messages = |panel: &Entity<AgentPanel>, cx: &mut VisualTestContext| {
        let thread = shown_thread(panel, cx);
        transcript(&thread, cx)
            .into_iter()
            .filter(|entry| entry.starts_with("user: "))
            .collect::<Vec<_>>()
    };
    let shown = user_messages(&panel, &mut window_cx);
    assert_eq!(shown.len(), 20);
    assert_eq!(shown.first().map(String::as_str), Some("user: Q5"));

    conversation(&panel, &mut window_cx).update_in(&mut window_cx, |view, window, cx| {
        view.load_earlier_host_page(window, cx)
    });
    window_cx.run_until_parked();
    let shown = user_messages(&panel, &mut window_cx);
    assert_eq!(shown.len(), 25);
    assert_eq!(shown.first().map(String::as_str), Some("user: Hello"));
    // Q5 (entry 10), the turn that was at the top, stays in view. The list
    // stops scrolling where its end reaches the bottom of the window.
    let top = panel.read_with(&window_cx, |panel, cx| {
        let view = panel.active_thread_view(cx).unwrap();
        view.read(cx).list_state.logical_scroll_top().item_ix
    });
    assert!((1..=10).contains(&top), "the top entry is {top}");
    let replay = conversation(&panel, &mut window_cx).read_with(&window_cx, |view, cx| {
        let host = view.host_connection_state().expect("Host connection");
        host.read(cx)
            .thread(&SESSION_ID.into())
            .and_then(|thread| thread.replay)
    });
    assert_eq!(
        replay,
        Some(ReplayPage {
            from_turn: 0,
            turn_count: 25
        })
    );
    assert_eq!(replay.and_then(|page| page.previous_page_start()), None);
}

fn queued_texts(panel: &Entity<AgentPanel>, cx: &mut VisualTestContext) -> Vec<String> {
    let view = panel.read_with(cx, |panel, cx| panel.active_thread_view(cx).unwrap());
    view.read_with(cx, |view, cx| {
        let queue = view.message_queue(cx);
        assert!(queue.is_kept_remotely());
        queue
            .iter()
            .map(|entry| {
                entry
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        acp::ContentBlock::Text(text) => Some(text.text.clone()),
                        _ => None,
                    })
                    .collect::<String>()
            })
            .collect()
    })
}

#[gpui::test]
async fn test_messages_sent_while_busy_wait_in_the_hosts_queue(cx: &mut TestAppContext) {
    init(cx);
    let host = TestHost::install(cx);
    let agent = FakeAgent::launch(&host.launcher, cx).await;
    let project = test_project(cx).await;
    let mut window_cx = open_window(&project, cx);
    let panel = add_agent_panel(&workspace_of(&mut window_cx), &mut window_cx);
    start_running_thread(&panel, &agent, &mut window_cx).await;

    let view = panel.read_with(&window_cx, |panel, cx| {
        panel.active_thread_view(cx).unwrap()
    });
    let message_editor = view.read_with(&window_cx, |view, _| view.message_editor.clone());
    for text in ["Next", "Later"] {
        message_editor.update_in(&mut window_cx, |editor, window, cx| {
            editor.set_text(text, window, cx)
        });
        view.update_in(&mut window_cx, |view, window, cx| view.send(window, cx));
        window_cx.run_until_parked();
    }
    assert_eq!(agent.requests_so_far(), Vec::<String>::new());
    assert_eq!(queued_texts(&panel, &mut window_cx), ["Next", "Later"]);

    let later = view.read_with(&window_cx, |view, cx| {
        view.message_queue(cx).last_id().expect("queued")
    });
    view.update(&mut window_cx, |view, cx| view.remove_from_queue(later, cx));
    window_cx.run_until_parked();
    assert_eq!(queued_texts(&panel, &mut window_cx), ["Next"]);

    // The Host, not Zed, sends the queued message when the turn ends.
    agent.send_update(idle(acp::StopReason::EndTurn));
    let (request, responder) = agent.next_request().await;
    assert_eq!(request.method(), "session/prompt");
    assert_eq!(
        request.params["prompt"],
        json!([{"type": "text", "text": "Next"}])
    );
    responder
        .respond(json!({ "messageId": "message-2" }))
        .expect("answer");
    window_cx.run_until_parked();
    assert_eq!(queued_texts(&panel, &mut window_cx), Vec::<String>::new());

    // The message removed in Zed left the Host's queue too.
    agent.send_update(user_message("message-2", "Next"));
    agent.send_update(running());
    agent.send_update(idle(acp::StopReason::EndTurn));
    window_cx.run_until_parked();
    assert_eq!(agent.requests_so_far(), Vec::<String>::new());
}

fn notification_views(
    workspace: &Entity<workspace::Workspace>,
    cx: &mut VisualTestContext,
) -> Vec<Entity<MessageNotification>> {
    workspace.read_with(cx, |workspace, _| {
        workspace
            .notification_views()
            .into_iter()
            .filter_map(|view| view.downcast::<MessageNotification>().ok())
            .collect()
    })
}

/// Starts a Host that runs version 0.215.0, whose channel has 0.216.0
/// installed while `newer_installed` is set.
fn install_outdated_host(cx: &mut TestAppContext) -> (TestHost, Arc<AtomicBool>) {
    let host = TestHost::install(cx);
    let newer_installed = Arc::new(AtomicBool::new(true));
    host.host.set_version_source({
        let newer_installed = newer_installed.clone();
        move || host::HostVersion {
            version: "0.215.0".into(),
            newer_installed_version: newer_installed
                .load(Ordering::SeqCst)
                .then(|| "0.216.0".into()),
        }
    });
    (host, newer_installed)
}

#[gpui::test]
async fn test_outdated_host_offers_to_restart_when_idle(cx: &mut TestAppContext) {
    init(cx);
    let (host, _) = install_outdated_host(cx);
    let exit = host.host.wait_for_exit(host::ExitRules::default());
    let agent = FakeAgent::launch(&host.launcher, cx).await;
    let project = test_project(cx).await;
    let mut window_cx = open_window(&project, cx);
    let workspace = workspace_of(&mut window_cx);
    let panel = add_agent_panel(&workspace, &mut window_cx);
    start_running_thread(&panel, &agent, &mut window_cx).await;

    let notices = notification_views(&workspace, &mut window_cx);
    let [notice] = notices.as_slice() else {
        panic!("one notice about the outdated Host");
    };
    notice.update_in(&mut window_cx, |notice, window, cx| {
        notice.click_primary(window, cx)
    });
    window_cx.run_until_parked();
    assert!(
        !exit.is_ready(),
        "the running Thread holds the restart back"
    );

    agent.send_update(idle(acp::StopReason::EndTurn));
    window_cx.run_until_parked();
    assert!(exit.is_ready(), "the Host exits once nothing is running");
    assert_eq!(exit.await, host::ExitReason::Restart);
}

#[gpui::test]
async fn test_after_a_host_restarts_zed_attaches_again_and_the_notice_goes(
    cx: &mut TestAppContext,
) {
    init(cx);
    let (host, newer_installed) = install_outdated_host(cx);
    let exit = host.host.wait_for_exit(host::ExitRules::default());
    let agent = FakeAgent::launch(&host.launcher, cx).await;
    let project = test_project(cx).await;
    let mut window_cx = open_window(&project, cx);
    let workspace = workspace_of(&mut window_cx);
    let panel = add_agent_panel(&workspace, &mut window_cx);
    start_running_thread(&panel, &agent, &mut window_cx).await;
    agent.send_update(idle(acp::StopReason::EndTurn));
    window_cx.run_until_parked();
    assert_eq!(notification_views(&workspace, &mut window_cx).len(), 1);

    // Another window's restart request, say. The Host exits, and the next
    // one runs the newest version.
    host.host.restart_when_idle();
    window_cx.run_until_parked();
    assert_eq!(exit.await, host::ExitReason::Restart);
    newer_installed.store(false, Ordering::SeqCst);
    host.drop_connections();
    window_cx.run_until_parked();

    assert_eq!(host.attach_count(), 2);
    assert_eq!(notification_views(&workspace, &mut window_cx).len(), 0);
    let thread = shown_thread(&panel, &mut window_cx);
    assert_eq!(
        transcript(&thread, &mut window_cx),
        ["user: Hello", "agent: Hi"]
    );
    let sessions = window_cx
        .update(|_, cx| {
            let connection = thread.read(cx).connection().clone();
            connection
                .session_list(cx)
                .expect("the Host lists Threads")
                .list_sessions(acp_thread::AgentSessionListRequest::default(), cx)
        })
        .await
        .expect("session list");
    assert_eq!(
        sessions
            .sessions
            .iter()
            .map(|session| session.session_id.to_string())
            .collect::<Vec<_>>(),
        [SESSION_ID]
    );
}
