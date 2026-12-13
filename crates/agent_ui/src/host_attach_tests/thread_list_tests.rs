//! Seam 2 for the sidebar's Thread list: what Zed keeps of a remote Host's
//! Threads, listed without replaying any, while the Host is reachable and
//! while it isn't.

use super::*;
use crate::host_thread_list::{HostThreadList, ListedThreadStatus};
use crate::thread_metadata_store::{ThreadId, ThreadMetadata, ThreadMetadataStore};
use agent_client_protocol::v2::InitializeOutcome;
use agent_servers::HostThreadStatus;
use project::{AgentId, WorktreePaths};
use std::{path::PathBuf, time::Duration};
use util::path_list::PathList;

/// Another Zed app, on another machine, Attached to the same Host.
struct OtherMachine {
    connection: v2::ConnectionTo<Agent>,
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
                .on_receive_dispatch(
                    // Prompts the Host asks this machine stay unanswered.
                    async move |dispatch: v2::Dispatch, _: v2::ConnectionTo<Agent>| match dispatch {
                        response @ Dispatch::Response(..) => Ok(Handled::No {
                            message: response,
                            retry: false,
                        }),
                        Dispatch::Request(_, responder) => {
                            std::mem::forget(responder);
                            Ok(Handled::Yes)
                        }
                        Dispatch::Notification(_) => Ok(Handled::Yes),
                    },
                    agent_client_protocol::on_receive_dispatch!(),
                )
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

    fn request(&self, method: &str, params: Value, cx: &TestAppContext) -> Task<Value> {
        let response = self
            .connection
            .send_request(UntypedMessage::new(method, params).expect("message"))
            .block_task();
        cx.background_spawn(async move { response.await.expect("response") })
    }

    /// Starts a Thread in the project, whose turn the agent starts.
    async fn start_running_thread(&self, agent: &FakeAgent, cx: &mut TestAppContext) {
        let created = self.request(
            "session/new",
            json!({ "cwd": path!("/project"), "mcpServers": [] }),
            cx,
        );
        agent
            .answer("session/new", json!({ "sessionId": SESSION_ID }))
            .await;
        created.await;
        agent.send_update(user_message("message-1", "Hello"));
        agent.send_update(running());
        cx.run_until_parked();
    }
}

fn init_thread_list(cx: &mut TestAppContext) {
    init(cx);
    cx.update(|cx| {
        cx.set_app_identity("dev.zed.Zed", "Zed");
        crate::host_thread_list::init(cx);
    });
}

fn listed_row(cx: &mut TestAppContext) -> Option<ThreadMetadata> {
    row_of(SESSION_ID, cx)
}

fn row_of(session_id: &str, cx: &mut TestAppContext) -> Option<ThreadMetadata> {
    cx.update(|cx| {
        ThreadMetadataStore::global(cx)
            .read(cx)
            .entry_by_session(&session_id.into())
            .cloned()
    })
}

fn thread_list(cx: &mut TestAppContext) -> Entity<HostThreadList> {
    cx.update(|cx| HostThreadList::global(cx).expect("Thread list"))
}

fn host_status(cx: &mut TestAppContext) -> Option<ListedThreadStatus> {
    let row = listed_row(cx)?;
    cx.update(|cx| {
        HostThreadList::global(cx)
            .expect("Thread list")
            .read(cx)
            .status(&row)
    })
}

fn can_change(cx: &mut TestAppContext) -> bool {
    let row = listed_row(cx).expect("listed Thread");
    cx.update(|cx| {
        HostThreadList::global(cx)
            .expect("Thread list")
            .read(cx)
            .can_change(&row)
    })
}

#[gpui::test]
async fn test_sidebar_lists_host_threads_with_statuses_without_a_replay(cx: &mut TestAppContext) {
    init_thread_list(cx);
    let host = TestHost::install(cx);
    let agent = FakeAgent::launch(&host.launcher, cx).await;
    let elsewhere = OtherMachine::attach(&host, cx).await;
    elsewhere.start_running_thread(&agent, cx).await;
    let project = test_project(cx).await;

    let _window_cx = open_window(&project, cx);
    cx.run_until_parked();
    let row = listed_row(cx).expect("the Thread from the other machine is listed");
    assert_eq!(row.agent_id.0.as_ref(), AGENT_ID);
    assert_eq!(row.folder_paths().paths(), [Path::new(path!("/project"))]);
    assert_eq!(
        host_status(cx),
        Some(ListedThreadStatus {
            status: HostThreadStatus::Running,
            resets_at: None,
            reset_time_unknown: false,
            last_known: false,
        })
    );
    // Only the Thread list connected, which never resumes a Thread.
    assert_eq!(host.attach_count(), 1);
    assert_eq!(agent.requests_so_far(), Vec::<String>::new());

    // A Thread created elsewhere while connected shows up, and so do status
    // changes.
    agent.send_update(idle(acp::StopReason::EndTurn));
    let created = elsewhere.request(
        "session/new",
        json!({ "cwd": path!("/project"), "mcpServers": [] }),
        cx,
    );
    agent
        .answer("session/new", json!({ "sessionId": "session-2" }))
        .await;
    created.await;
    cx.run_until_parked();
    assert_eq!(
        host_status(cx).map(|status| status.status),
        Some(HostThreadStatus::Stopped)
    );
    let second = cx.update(|cx| {
        ThreadMetadataStore::global(cx)
            .read(cx)
            .entry_by_session(&"session-2".into())
            .cloned()
    });
    assert!(second.is_some(), "a new Thread shows without reconnecting");

    elsewhere
        .request("session/delete", json!({ "sessionId": "session-2" }), cx)
        .await;
    cx.run_until_parked();
    assert_eq!(
        row_of("session-2", cx),
        None,
        "a Thread deleted elsewhere disappears without reconnecting"
    );
    assert!(listed_row(cx).is_some());
}

#[gpui::test]
async fn test_unreachable_host_threads_show_as_last_known_and_cannot_change(
    cx: &mut TestAppContext,
) {
    init_thread_list(cx);
    let host = TestHost::install(cx);
    let agent = FakeAgent::launch(&host.launcher, cx).await;
    let elsewhere = OtherMachine::attach(&host, cx).await;
    elsewhere.start_running_thread(&agent, cx).await;
    let project = test_project(cx).await;
    let _window_cx = open_window(&project, cx);
    cx.run_until_parked();
    assert!(can_change(cx));

    host.set_reachable(false);
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_secs(120));
    cx.run_until_parked();
    assert!(listed_row(cx).is_some(), "the cached Thread still lists");
    assert_eq!(
        host_status(cx),
        Some(ListedThreadStatus {
            status: HostThreadStatus::Running,
            resets_at: None,
            reset_time_unknown: false,
            last_known: true,
        })
    );
    assert!(!can_change(cx), "rename and archive wait for the Host");
    let row = listed_row(cx).expect("listed Thread");
    cx.update(|cx| {
        let list = HostThreadList::global(cx).expect("Thread list");
        assert!(matches!(
            list.read(cx).rename(&row, Some("Offline".into())),
            Some(Err(_))
        ));
        assert!(matches!(
            list.read(cx).set_archived(&row, true),
            Some(Err(_))
        ));
    });
}

#[gpui::test]
async fn test_rename_on_another_machine_shows_after_reconnecting(cx: &mut TestAppContext) {
    init_thread_list(cx);
    let host = TestHost::install(cx);
    let agent = FakeAgent::launch(&host.launcher, cx).await;
    let elsewhere = OtherMachine::attach(&host, cx).await;
    elsewhere.start_running_thread(&agent, cx).await;
    let project = test_project(cx).await;
    let _window_cx = open_window(&project, cx);
    cx.run_until_parked();

    host.set_reachable(false);
    cx.run_until_parked();
    elsewhere
        .request(
            host::RENAME_THREAD_METHOD,
            json!({ "sessionId": SESSION_ID, "title": "Renamed elsewhere" }),
            cx,
        )
        .await;
    cx.run_until_parked();
    assert_eq!(listed_row(cx).and_then(|row| row.title), None);

    host.set_reachable(true);
    cx.executor().advance_clock(Duration::from_secs(120));
    cx.run_until_parked();
    assert_eq!(
        listed_row(cx).and_then(|row| row.title).as_deref(),
        Some("Renamed elsewhere")
    );
    assert_eq!(host_status(cx).map(|status| status.last_known), Some(false));
}

#[gpui::test]
async fn test_rename_and_archive_go_to_the_host(cx: &mut TestAppContext) {
    init_thread_list(cx);
    let host = TestHost::install(cx);
    let agent = FakeAgent::launch(&host.launcher, cx).await;
    let elsewhere = OtherMachine::attach(&host, cx).await;
    elsewhere.start_running_thread(&agent, cx).await;
    let project = test_project(cx).await;
    let _window_cx = open_window(&project, cx);
    cx.run_until_parked();
    let thread_id = listed_row(cx).expect("listed Thread").thread_id;

    let renamed = cx.update(|cx| {
        ThreadMetadataStore::global(cx).update(cx, |store, cx| {
            store.set_title_override(thread_id, "Renamed here".into(), cx);
            // A listed Thread is renamed on its Host, never through its agent.
            store.sync_session_title(
                thread_id,
                SESSION_ID.into(),
                "Renamed here".into(),
                futures::future::pending(),
                cx,
            )
        })
    });
    cx.run_until_parked();
    renamed.await.expect("rename");
    cx.update(|cx| {
        ThreadMetadataStore::global(cx).update(cx, |store, cx| store.archive(thread_id, None, cx))
    });
    cx.run_until_parked();

    let sessions = elsewhere.request("session/list", json!({}), cx).await;
    assert_eq!(sessions["sessions"][0]["title"], json!("Renamed here"));
    assert_eq!(sessions["sessions"][0]["archived"], json!(true));
    let row = listed_row(cx).expect("listed Thread");
    assert_eq!(row.title.as_deref(), Some("Renamed here"));
    assert_eq!(row.title_override, None);
    assert!(row.archived);
    assert_eq!(agent.requests_so_far(), Vec::<String>::new());
}

#[gpui::test]
async fn test_waiting_host_thread_raises_the_thread_needs_you_notification(
    cx: &mut TestAppContext,
) {
    init_thread_list(cx);
    let host = TestHost::install(cx);
    let agent = FakeAgent::launch(&host.launcher, cx).await;
    let elsewhere = OtherMachine::attach(&host, cx).await;
    elsewhere.start_running_thread(&agent, cx).await;
    let project = test_project(cx).await;
    let _window_cx = open_window(&project, cx);
    cx.run_until_parked();
    assert_eq!(cx.delivered_system_notifications(), Vec::new());

    // No window shows the Thread when its agent asks for permission.
    let _permission = agent.connection.send_request(
        UntypedMessage::new(
            "session/request_permission",
            json!({
                "sessionId": SESSION_ID,
                "toolCall": { "toolCallId": "call-1", "title": "Run tests" },
                "options": [
                    { "optionId": "allow", "name": "Allow", "kind": "allow_once" },
                    { "optionId": "reject", "name": "Reject", "kind": "reject_once" },
                ],
            }),
        )
        .expect("message"),
    );
    cx.run_until_parked();
    assert_eq!(
        host_status(cx).map(|status| status.status),
        Some(HostThreadStatus::WaitingForYou)
    );
    let notifications = cx.delivered_system_notifications();
    assert_eq!(notifications.len(), 1, "{notifications:?}");
    assert_eq!(notifications[0].body.as_ref(), "Waiting for you · project");
}

#[gpui::test]
async fn test_closing_the_last_window_on_a_remote_detaches_its_thread_list(
    cx: &mut TestAppContext,
) {
    init_thread_list(cx);
    let host = TestHost::install(cx);
    let agent = FakeAgent::launch(&host.launcher, cx).await;
    let elsewhere = OtherMachine::attach(&host, cx).await;
    elsewhere.start_running_thread(&agent, cx).await;
    let project = test_project(cx).await;
    let mut window_cx = open_window(&project, cx);
    cx.run_until_parked();
    let is_connected = |cx: &mut TestAppContext| {
        cx.update(|cx| {
            HostThreadList::global(cx)
                .expect("Thread list")
                .read(cx)
                .is_connected(None)
        })
    };
    assert!(is_connected(cx));

    window_cx.update(|window, _| window.remove_window());
    drop(window_cx);
    cx.run_until_parked();
    assert!(!is_connected(cx));
    assert_eq!(host_status(cx).map(|status| status.last_known), Some(true));
}

#[gpui::test]
async fn test_threads_from_before_the_host_are_read_only_until_resumed(cx: &mut TestAppContext) {
    init_thread_list(cx);
    let host = TestHost::install(cx);
    let agent = FakeAgent::launch(&host.launcher, cx).await;
    let project = test_project(cx).await;
    let mut window_cx = open_window(&project, cx);
    let panel = add_agent_panel(&workspace_of(&mut window_cx), &mut window_cx);
    cx.run_until_parked();

    // A row this Zed app saved when the agent ran without a Host.
    let thread_id = ThreadId::new();
    let work_dirs = PathList::new(&[Path::new(path!("/project"))]);
    cx.update(|cx| {
        ThreadMetadataStore::global(cx).update(cx, |store, cx| {
            store.save(
                ThreadMetadata {
                    thread_id,
                    session_id: Some("before-the-host".into()),
                    agent_id: AgentId::new(AGENT_ID),
                    title: Some("Before the Host".into()),
                    title_override: None,
                    updated_at: chrono::Utc::now(),
                    created_at: None,
                    interacted_at: None,
                    worktree_paths: WorktreePaths::from_folder_paths(&work_dirs),
                    remote_connection: None,
                    archived: false,
                },
                cx,
            )
        })
    });
    cx.run_until_parked();
    let row = row_of("before-the-host", cx).expect("the old row stays listed");
    thread_list(cx).read_with(cx, |list, _| {
        assert!(list.is_from_before_the_host(&row));
        assert!(!list.can_change(&row), "it's read-only until resumed");
    });

    panel.update_in(&mut window_cx, |panel, window, cx| {
        panel.load_agent_thread(
            AgentId::new(AGENT_ID).into(),
            thread_id,
            Some(work_dirs.clone()),
            Some("Before the Host".into()),
            true,
            window,
            cx,
        );
    });
    let resume = agent.answer("session/resume", json!({})).await;
    assert_eq!(
        resume["_meta"]["zed"]["threadId"],
        json!(thread_id.to_key_string())
    );
    window_cx.run_until_parked();

    let row = row_of("before-the-host", cx).expect("the resumed Thread is listed");
    assert_eq!(row.thread_id, thread_id);
    thread_list(cx).read_with(cx, |list, _| {
        assert!(list.is_listed(thread_id));
        assert!(!list.is_from_before_the_host(&row));
        assert!(list.can_change(&row));
    });
    let elsewhere = OtherMachine::attach(&host, cx).await;
    let sessions = elsewhere.request("session/list", json!({}), cx).await;
    assert_eq!(
        sessions["sessions"][0]["_meta"]["zed"]["threadId"],
        json!(thread_id.to_key_string()),
        "the Host's record keeps the old Thread id"
    );
}

#[gpui::test]
async fn test_threads_of_an_agent_launched_directly_are_not_marked_as_from_before_the_host(
    cx: &mut TestAppContext,
) {
    init_thread_list(cx);
    let _host = TestHost::install(cx);
    let project = test_project(cx).await;
    let mut window_cx = open_window(&project, cx);
    let panel = add_agent_panel(&workspace_of(&mut window_cx), &mut window_cx);
    cx.run_until_parked();

    // A Thread of an agent that only speaks ACP v1, which Zed launches
    // directly rather than through the Host.
    let connection = acp_thread::StubAgentConnection::new();
    let direct_agent = acp_thread::AgentConnection::agent_id(&connection);
    let work_dirs = PathList::new(&[Path::new(path!("/project"))]);
    cx.update(|cx| {
        ThreadMetadataStore::global(cx).update(cx, |store, cx| {
            store.save(
                ThreadMetadata {
                    thread_id: ThreadId::new(),
                    session_id: Some("launched-directly".into()),
                    agent_id: direct_agent.clone(),
                    title: Some("Launched directly".into()),
                    title_override: None,
                    updated_at: chrono::Utc::now(),
                    created_at: None,
                    interacted_at: None,
                    worktree_paths: WorktreePaths::from_folder_paths(&work_dirs),
                    remote_connection: None,
                    archived: false,
                },
                cx,
            )
        })
    });
    cx.run_until_parked();
    let row = row_of("launched-directly", cx).expect("the row is listed");
    thread_list(cx).read_with(cx, |list, _| {
        assert!(
            list.is_from_before_the_host(&row),
            "Zed can't tell the agent apart until it connects to it once"
        );
    });

    crate::test_support::open_thread_with_connection(&panel, connection, &mut window_cx);
    let row = row_of("launched-directly", cx).expect("the row stays listed");
    thread_list(cx).read_with(cx, |list, _| {
        assert!(!list.is_from_before_the_host(&row));
        assert!(list.can_change(&row));
    });
}

#[gpui::test]
async fn test_a_session_list_that_fails_partway_leaves_the_cache_unchanged(
    cx: &mut TestAppContext,
) {
    init_thread_list(cx);
    let serving = Rc::new(RefCell::new(Vec::new()));
    let connects = Rc::new(std::cell::Cell::new(0));
    cx.update(|cx| {
        HostConnector::set_global(
            {
                let serving = serving.clone();
                let connects = connects.clone();
                move |_project, cx| {
                    let (zed_end, host_end) = Channel::duplex();
                    // The first connect lists every page; later ones fail on
                    // the second page.
                    let list = if connects.get() == 0 {
                        PagedList::Complete
                    } else {
                        PagedList::FailsOnSecondPage
                    };
                    connects.set(connects.get() + 1);
                    serving
                        .borrow_mut()
                        .push(cx.background_spawn(paged_host(host_end, list)));
                    Some(Ok(DynConnectTo::new(zed_end)))
                }
            },
            cx,
        )
    });
    let project = test_project(cx).await;
    let _window_cx = open_window(&project, cx);
    cx.run_until_parked();
    assert!(row_of("session-2", cx).is_some(), "both pages were listed");
    assert_eq!(
        host_status(cx).map(|status| status.status),
        Some(HostThreadStatus::Running)
    );

    serving.borrow_mut().clear();
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_secs(10));
    cx.run_until_parked();
    assert_eq!(connects.get(), 2, "Zed connected again");
    assert!(
        row_of("session-2", cx).is_some(),
        "a partial list doesn't replace the cache"
    );
    assert_eq!(
        host_status(cx),
        Some(ListedThreadStatus {
            status: HostThreadStatus::Running,
            resets_at: None,
            reset_time_unknown: false,
            last_known: true,
        })
    );
}

fn listed_session(session_id: &str, status: &str) -> Value {
    json!({
        "sessionId": session_id,
        "cwd": path!("/project"),
        "archived": false,
        "_meta": {"zed": {"agent": AGENT_ID, "status": status}},
    })
}

#[gpui::test]
async fn test_a_session_list_with_a_thread_zed_cannot_read_keeps_the_cached_rows(
    cx: &mut TestAppContext,
) {
    init_thread_list(cx);
    let serving = Rc::new(RefCell::new(Vec::new()));
    let connects = Rc::new(std::cell::Cell::new(0));
    cx.update(|cx| {
        HostConnector::set_global(
            {
                let serving = serving.clone();
                let connects = connects.clone();
                move |_project, cx| {
                    let (zed_end, host_end) = Channel::duplex();
                    // The first connect lists every page; later ones list
                    // session-2 in a form Zed can't read.
                    let list = if connects.get() == 0 {
                        PagedList::Complete
                    } else {
                        PagedList::Unreadable
                    };
                    connects.set(connects.get() + 1);
                    serving
                        .borrow_mut()
                        .push(cx.background_spawn(paged_host(host_end, list)));
                    Some(Ok(DynConnectTo::new(zed_end)))
                }
            },
            cx,
        )
    });
    let project = test_project(cx).await;
    let _window_cx = open_window(&project, cx);
    cx.run_until_parked();
    assert!(row_of("session-2", cx).is_some(), "both pages were listed");

    serving.borrow_mut().clear();
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_secs(10));
    cx.run_until_parked();
    assert_eq!(connects.get(), 2, "Zed connected again");
    assert!(
        row_of("session-2", cx).is_some(),
        "a list with a Thread Zed can't read doesn't delete its row"
    );
    assert_eq!(
        host_status(cx).map(|status| (status.status, status.last_known)),
        Some((HostThreadStatus::Stopped, false)),
        "the Threads Zed could read are updated"
    );
}

#[gpui::test]
async fn test_an_archive_the_host_refuses_is_undone(cx: &mut TestAppContext) {
    init_thread_list(cx);
    let serving = Rc::new(RefCell::new(Vec::new()));
    cx.update(|cx| {
        HostConnector::set_global(
            {
                let serving = serving.clone();
                move |_project, cx| {
                    let (zed_end, host_end) = Channel::duplex();
                    serving
                        .borrow_mut()
                        .push(cx.background_spawn(paged_host(host_end, PagedList::Complete)));
                    Some(Ok(DynConnectTo::new(zed_end)))
                }
            },
            cx,
        )
    });
    let project = test_project(cx).await;
    let _window_cx = open_window(&project, cx);
    cx.run_until_parked();
    let thread_id = listed_row(cx).expect("listed Thread").thread_id;

    // The paged Host answers nothing but its list.
    cx.update(|cx| {
        ThreadMetadataStore::global(cx).update(cx, |store, cx| store.archive(thread_id, None, cx))
    });
    cx.run_until_parked();
    assert!(!listed_row(cx).expect("listed Thread").archived);
}

#[derive(Clone, Copy)]
enum PagedList {
    Complete,
    /// The first page shows other statuses and the second page fails.
    FailsOnSecondPage,
    /// The first page shows other statuses and the second lists session-2
    /// without its folder.
    Unreadable,
}

/// A Host whose Thread list comes in two pages.
async fn paged_host(transport: Channel, list: PagedList) {
    let result = Agent
        .v2()
        .on_receive_request(
            async move |_: acp::InitializeRequest,
                        responder: Responder<acp::InitializeResponse>,
                        _| {
                responder.respond(acp::InitializeResponse::new(
                    ProtocolVersion::V2,
                    acp::Implementation::new("zed-host", "1"),
                ))
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_dispatch(
            async move |dispatch: v2::Dispatch, _: v2::ConnectionTo<Client>| match dispatch {
                Dispatch::Request(request, responder) => {
                    let first_page = request.params().get("cursor").is_none();
                    let result = match (request.method(), first_page, list) {
                        ("session/list", true, PagedList::Complete) => Ok(json!({
                            "sessions": [listed_session(SESSION_ID, "running")],
                            "nextCursor": "1",
                        })),
                        ("session/list", false, PagedList::Complete) => Ok(json!({
                            "sessions": [listed_session("session-2", "stopped")],
                        })),
                        (
                            "session/list",
                            true,
                            PagedList::FailsOnSecondPage | PagedList::Unreadable,
                        ) => Ok(json!({
                            "sessions": [listed_session(SESSION_ID, "stopped")],
                            "nextCursor": "1",
                        })),
                        ("session/list", false, PagedList::Unreadable) => Ok(json!({
                            "sessions": [{
                                "sessionId": "session-2",
                                "_meta": {"zed": {"agent": AGENT_ID, "status": "stopped"}},
                            }],
                        })),
                        _ => Err(Error::internal_error()),
                    };
                    responder.respond_with_result(result)?;
                    Ok(Handled::Yes)
                }
                Dispatch::Notification(_) => Ok(Handled::Yes),
                response @ Dispatch::Response(..) => Ok(Handled::No {
                    message: response,
                    retry: false,
                }),
            },
            agent_client_protocol::on_receive_dispatch!(),
        )
        .connect_with(transport, async move |host| {
            host.incoming_closed().await;
            Ok(())
        })
        .await;
    if let Err(error) = result {
        log::info!("paged Host stopped: {error}");
    }
}

// The test's next step needs the repository as this leaves it.
#[allow(clippy::disallowed_methods)]
fn git(folder: &Path, args: &[&str]) {
    let output = std::process::Command::new("git")
        .env("GIT_CONFIG_GLOBAL", "")
        .env("GIT_CONFIG_SYSTEM", "")
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .current_dir(folder)
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn canonical(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).expect("canonical path")
}

#[gpui::test]
async fn test_a_thread_in_a_worktree_lists_under_its_main_checkout(cx: &mut TestAppContext) {
    let repository = tempfile::tempdir().expect("temporary folder");
    git(repository.path(), &["init", "--quiet"]);
    git(
        repository.path(),
        &["commit", "--quiet", "--allow-empty", "-m", "Start"],
    );
    let worktrees = tempfile::tempdir().expect("temporary folder");
    let worktree = worktrees.path().join("feature");
    git(
        repository.path(),
        &[
            "worktree",
            "add",
            "--quiet",
            "-b",
            "feature",
            &worktree.to_string_lossy(),
        ],
    );

    init_thread_list(cx);
    // The Host runs `git`, whose output arrives from outside the test.
    cx.executor().allow_parking();
    let host = TestHost::install(cx);
    let agent = FakeAgent::launch(&host.launcher, cx).await;
    let project = test_project(cx).await;
    let _window_cx = open_window(&project, cx);
    cx.run_until_parked();
    let elsewhere = OtherMachine::attach(&host, cx).await;
    let created = elsewhere.request(
        "session/new",
        json!({ "cwd": worktree.to_string_lossy(), "mcpServers": [] }),
        cx,
    );
    agent
        .answer("session/new", json!({ "sessionId": SESSION_ID }))
        .await;
    created.await;

    let mut main_checkout = None;
    for _ in 0..200 {
        cx.run_until_parked();
        main_checkout = listed_row(cx).and_then(|row| {
            let main_paths = row
                .worktree_paths
                .main_worktree_path_list()
                .paths()
                .to_vec();
            (main_paths != row.folder_paths().paths()).then(|| main_paths)
        });
        if main_checkout.is_some() {
            break;
        }
        cx.executor().timer(Duration::from_millis(50)).await;
    }
    let main_checkout = main_checkout.expect("the Host read the main checkout");
    assert_eq!(main_checkout.len(), 1);
    assert_eq!(canonical(&main_checkout[0]), canonical(repository.path()));
    let row = listed_row(cx).expect("listed Thread");
    assert_eq!(
        row.folder_paths()
            .paths()
            .iter()
            .map(|path| canonical(path))
            .collect::<Vec<_>>(),
        [canonical(&worktree)],
        "the Thread keeps its worktree folder"
    );
}
