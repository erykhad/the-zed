//! Seam 2: the store's Host Threads against an in-process Host, standing in
//! for a remote's Host. A scripted ACP v2 agent sits behind the Host, the
//! Host reads a real git repository, and a second client of the Host plays
//! another Zed app.

use std::path::Path;
use std::process::Command;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use acp_thread::AgentConnection;
use agent_client_protocol::{
    Agent, Channel, Client, Dispatch, DynConnectTo, Error, Handled, UntypedMessage,
    schema::ProtocolVersion,
    v2::{self, InitializeOutcome, Responder, schema as acp},
};
use agent_servers::{AgentServer as _, AgentServerDelegate, CustomAgentServer, HostConnector};
use agent_ui::ThreadId;
use agent_ui::thread_metadata_store::{ThreadMetadata, ThreadMetadataStore, WorktreePaths};
use anyhow::anyhow;
use fs::FakeFs;
use futures::{channel::oneshot, future::BoxFuture};
use gpui::{AppContext as _, Entity, Task, TestAppContext};
use parking_lot::Mutex;
use pretty_assertions::assert_eq;
use project::{AgentId, Project};
use serde_json::{Value, json};
use std::collections::VecDeque;
use tempfile::TempDir;
use util::path_list::PathList;

use crate::linked_pull_request_tests::{
    add_pull_request, add_repository, checkout, init_thread_test, pull_request_key, time,
};
use crate::pull_request_store_tests::{add_github_repository, start_store};
use crate::test_support::{FakeComment, FakeGitHubDependencies, FakeReviewConversation};
use crate::{LinkSource, PullRequestStore, WatchStopReason};

const AGENT_ID: &str = "fake-agent";
const SESSION_ID: &str = "session-1";

#[gpui::test]
async fn test_host_thread_pull_requests_and_watch_come_from_the_host(cx: &mut TestAppContext) {
    let setup = HostThreadSetup::new(cx).await;
    let HostThreadSetup {
        store,
        thread,
        other_app,
        repository,
        ..
    } = &setup;

    // The store finds the Thread Branch's pull request and links it on the
    // Host, so the other app sees it.
    wait_until(cx, |cx| linked(store, *thread, cx) == ["#12 discovered"]).await;
    assert_eq!(
        other_app.thread_github(cx).await["folders"][0],
        json!({
            "path": repository.root(),
            "threadBranch": "feature",
            "link": {"pullRequest": pull_request(12), "source": "discovered"},
            "unlinked": [],
        })
    );

    // A link set by hand and a Watch in the other app show here.
    other_app
        .request(
            "_zed/link_pull_request",
            json!({
                "sessionId": SESSION_ID,
                "folder": repository.root(),
                "pullRequest": pull_request(30),
                "source": "set_by_hand",
            }),
            cx,
        )
        .await
        .expect("link by hand");
    other_app
        .request(
            "_zed/set_watch",
            json!({"sessionId": SESSION_ID, "pullRequest": pull_request(30), "watching": true}),
            cx,
        )
        .await
        .expect("watch");
    wait_until(cx, |cx| linked(store, *thread, cx) == ["#30 set by hand"]).await;
    let key = pull_request_key("app", 30);
    let watch = store.read_with(cx, |store, _| store.watch_status(&key));
    let watch = watch.expect("the Host's Watch shows here");
    assert_eq!(
        (watch.thread_id, watch.stop_reason),
        (*thread, None),
        "the other app's Watch is this Thread's"
    );

    // Unlinking by hand here unlinks on the Host, which stops the Watch.
    store.update(cx, |store, cx| {
        store.unlink_pull_request(*thread, Path::new(&repository.root()), &key, cx)
    });
    cx.run_until_parked();
    let github = other_app.thread_github(cx).await;
    assert_ne!(
        github["folders"][0]["link"]["pullRequest"],
        pull_request(30),
        "unlinked on the Host"
    );
    assert_eq!(github["folders"][0]["unlinked"], json!([pull_request(30)]));
    assert_eq!(github["watches"][0]["stopReason"], json!("unlinked"));
    let watch = store.read_with(cx, |store, _| store.watch_status(&key));
    assert_eq!(
        watch.and_then(|watch| watch.stop_reason),
        Some(WatchStopReason::Unlinked)
    );

    // Linking by hand here links on the Host.
    store
        .update(cx, |store, cx| {
            store.link_pull_request_by_hand(
                *thread,
                repository.path().to_path_buf(),
                pull_request_key("app", 12),
                cx,
            )
        })
        .await
        .expect("link by hand");
    assert_eq!(
        other_app.thread_github(cx).await["folders"][0]["link"],
        json!({"pullRequest": pull_request(12), "source": "set_by_hand"})
    );
    assert_eq!(linked(store, *thread, cx), ["#12 set by hand"]);
}

#[gpui::test]
async fn test_host_thread_branch_comes_from_the_host(cx: &mut TestAppContext) {
    let setup = HostThreadSetup::new(cx).await;
    let HostThreadSetup {
        store,
        thread,
        other_app,
        repository,
        fs,
        agent,
        ..
    } = &setup;
    let folder = repository.root();
    wait_until(cx, |cx| {
        thread_branch(store, *thread, &folder, cx).is_some()
    })
    .await;
    assert_eq!(
        thread_branch(store, *thread, &folder, cx).as_deref(),
        Some("feature")
    );

    // What Zed sees checked out doesn't change a Host Thread's branch.
    checkout(fs, &folder, "elsewhere", "tip");
    cx.run_until_parked();
    send_message(*thread, cx);
    assert_eq!(
        thread_branch(store, *thread, &folder, cx).as_deref(),
        Some("feature")
    );

    // A message sent in the other app, on another branch, changes it here.
    repository.git(&["checkout", "-b", "next"]);
    other_app
        .request(
            "session/resume",
            json!({"sessionId": SESSION_ID, "cwd": folder, "replayFrom": null}),
            cx,
        )
        .await
        .expect("resume");
    let prompt = other_app.request(
        "session/prompt",
        json!({"sessionId": SESSION_ID, "prompt": [{"type": "text", "text": "Go on"}]}),
        cx,
    );
    agent
        .answer("session/prompt", json!({"messageId": "message-1"}))
        .await;
    prompt.await.expect("prompt");
    wait_until(cx, |cx| {
        thread_branch(store, *thread, &folder, cx).as_deref() == Some("next")
    })
    .await;
}

#[gpui::test]
async fn test_watch_wakes_a_host_thread_through_the_host_once_per_event(cx: &mut TestAppContext) {
    let setup = HostThreadSetup::new(cx).await;
    let HostThreadSetup {
        store,
        thread,
        other_app,
        agent,
        fakes,
        acp_thread,
        ..
    } = setup;
    wait_until(cx, |cx| linked(&store, thread, cx) == ["#12 discovered"]).await;
    let key = pull_request_key("app", 12);
    let watch = store.update(cx, |store, cx| store.watch_pull_request(thread, &key, cx));
    cx.run_until_parked();
    watch.await.expect("watch");
    // The Thread isn't open anywhere, only the project's window is.
    drop(acp_thread);
    cx.run_until_parked();

    // Another app polled first and woke the Thread about alice's comment.
    add_review_conversation(&fakes, "rc-1", "c1", "alice", "Rename this");
    other_app
        .request(
            "_zed/watch_wake_up",
            json!({
                "sessionId": SESSION_ID,
                "pullRequest": pull_request(12),
                "events": [{"type": "review_comment", "id": "c1"}],
                "prompt": [{"type": "text", "text": "Rename this, from the other app"}],
            }),
            cx,
        )
        .await
        .expect("the other app's wake-up");
    assert_eq!(agent.next_prompt().await, "Rename this, from the other app");

    // This app sees both comments and wakes the Thread about bob's alone.
    add_review_conversation(&fakes, "rc-2", "c2", "bob", "Also here");
    cx.executor().advance_clock(Duration::from_secs(2 * 60));
    let prompt = agent.next_prompt().await;
    assert!(
        prompt.starts_with("Sent automatically by the Watch for octo/app#12"),
        "{prompt}"
    );
    assert!(prompt.contains("Also here"), "{prompt}");
    assert!(
        !prompt.contains("Rename this"),
        "the other app already woke the Thread about alice's comment: {prompt}"
    );

    cx.executor().advance_clock(Duration::from_secs(2 * 60));
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_secs(2 * 60));
    cx.run_until_parked();
    assert!(agent.has_no_requests(), "each event wakes the Thread once");
    assert_eq!(store.read_with(cx, |store, _| store.watch_wakes(thread)), 1);
}

/// Adds a Review Conversation with one comment to pull request #12.
fn add_review_conversation(
    fakes: &FakeGitHubDependencies,
    conversation_id: &str,
    comment_id: &str,
    author: &str,
    body: &str,
) {
    fakes
        .github
        .update_pull_request("github.com", "octo", "app", 12, |pull_request| {
            pull_request
                .review_conversations
                .push(FakeReviewConversation {
                    comments: vec![FakeComment {
                        published_at: Some("2026-01-01T11:00:00Z".to_string()),
                        ..FakeComment::new(comment_id, author, body)
                    }],
                    ..FakeReviewConversation::on(conversation_id, "src/main.rs", 3)
                })
        });
}

/// A Thread created through the Host in a project on a real git repository
/// on `feature`, which Zed's fake git shows on `feature` too, with pull
/// request #12 open from `feature`.
struct HostThreadSetup {
    store: Entity<PullRequestStore>,
    thread: ThreadId,
    other_app: OtherApp,
    repository: TestRepository,
    fs: Arc<FakeFs>,
    agent: FakeAgent,
    fakes: FakeGitHubDependencies,
    /// Kept as the agent panel's connection store keeps it while the
    /// project's window is open, with or without the Thread loaded.
    _connection: Rc<dyn AgentConnection>,
    acp_thread: Entity<acp_thread::AcpThread>,
    _host: TestHost,
    _project: Entity<Project>,
}

impl HostThreadSetup {
    async fn new(cx: &mut TestAppContext) -> Self {
        let fakes = init_thread_test(cx);
        cx.update(|cx| release_channel::init("0.0.0".parse().expect("version"), cx));
        // The Host runs `git`, whose output arrives from outside the test.
        cx.executor().allow_parking();
        add_github_repository(&fakes, "octo", "app");
        add_pull_request(&fakes, "app", 12, "feature", "tip");
        add_pull_request(&fakes, "app", 30, "elsewhere", "their-head");
        let store = start_store(&fakes, cx);

        let repository = TestRepository::new("feature");
        let root = repository.root();
        let fs = FakeFs::new(cx.executor());
        add_repository(&fs, &root, "app", "feature", "tip").await;
        let project = Project::test(fs.clone(), [repository.path()], cx).await;
        cx.run_until_parked();

        let host = TestHost::install(cx);
        let agent = FakeAgent::launch(&host.launcher, cx).await;
        let connection = cx
            .update(|cx| {
                let delegate = AgentServerDelegate::new(
                    project.read(cx).agent_server_store().clone(),
                    None,
                    None,
                );
                Rc::new(CustomAgentServer::new(AGENT_ID.into())).connect(
                    delegate,
                    project.clone(),
                    cx,
                )
            })
            .await
            .expect("connect through the Host");
        let new_session = cx.update(|cx| {
            connection
                .clone()
                .new_session(project.clone(), PathList::new(&[repository.path()]), cx)
        });
        agent
            .answer("session/new", json!({"sessionId": SESSION_ID}))
            .await;
        let acp_thread = new_session.await.expect("new session");
        let thread = save_thread(&root, cx);

        let other_app = OtherApp::connect(&host.host, cx).await;
        Self {
            store,
            thread,
            other_app,
            repository,
            fs,
            agent,
            fakes,
            _connection: connection,
            acp_thread,
            _host: host,
            _project: project,
        }
    }
}

/// Saves the Thread's metadata, as the agent panel does once its session
/// exists.
fn save_thread(root: &str, cx: &mut TestAppContext) -> ThreadId {
    let thread_id = ThreadId::new();
    let metadata = ThreadMetadata {
        thread_id,
        session_id: Some(SESSION_ID.into()),
        agent_id: AgentId::new(AGENT_ID),
        title: Some("Thread".into()),
        title_override: None,
        updated_at: time(0),
        created_at: Some(time(0)),
        interacted_at: Some(time(0)),
        worktree_paths: WorktreePaths::from_folder_paths(&PathList::new(&[root])),
        remote_connection: None,
        archived: false,
    };
    cx.update(|cx| {
        ThreadMetadataStore::global(cx).update(cx, |store, cx| store.save(metadata, cx))
    });
    cx.run_until_parked();
    thread_id
}

/// Records that the user sent a message in the Thread, as the agent panel does.
fn send_message(thread_id: ThreadId, cx: &mut TestAppContext) {
    cx.update(|cx| {
        ThreadMetadataStore::global(cx).update(cx, |store, cx| {
            let mut metadata = store.entry(thread_id).cloned().expect("thread metadata");
            metadata.interacted_at = Some(time(1));
            store.save(metadata, cx);
        })
    });
    cx.run_until_parked();
}

/// Runs the app until `condition` holds, letting the Host's `git` finish.
async fn wait_until(
    cx: &mut TestAppContext,
    mut condition: impl FnMut(&mut TestAppContext) -> bool,
) {
    for _ in 0..500 {
        cx.run_until_parked();
        if condition(cx) {
            return;
        }
        cx.executor().timer(Duration::from_millis(10)).await;
    }
    panic!("the condition never held");
}

fn linked(
    store: &Entity<PullRequestStore>,
    thread_id: ThreadId,
    cx: &mut TestAppContext,
) -> Vec<String> {
    store.read_with(cx, |store, cx| {
        store
            .linked_pull_requests(thread_id, cx)
            .iter()
            .map(|linked| {
                let source = match linked.link_source {
                    Some(LinkSource::CreatedInZed) => "created in Zed",
                    Some(LinkSource::Discovered) => "discovered",
                    Some(LinkSource::SetByHand) => "set by hand",
                    None => "not linked",
                };
                format!("#{} {source}", linked.pull_request.key.number)
            })
            .collect()
    })
}

fn thread_branch(
    store: &Entity<PullRequestStore>,
    thread_id: ThreadId,
    folder: &str,
    cx: &mut TestAppContext,
) -> Option<String> {
    store.read_with(cx, |store, _| {
        store
            .thread_branch(thread_id, Path::new(folder))
            .map(|branch| branch.to_string())
    })
}

fn pull_request(number: u64) -> Value {
    json!({"host": "github.com", "owner": "octo", "name": "app", "number": number})
}

/// A git repository in a temporary folder, with one commit on `branch`.
struct TestRepository {
    folder: TempDir,
}

impl TestRepository {
    fn new(branch: &str) -> Self {
        let repository = Self {
            folder: tempfile::tempdir().expect("temporary folder"),
        };
        repository.git(&["init", "--quiet"]);
        repository.git(&["symbolic-ref", "HEAD", &format!("refs/heads/{branch}")]);
        repository.git(&["commit", "--quiet", "--allow-empty", "-m", "Start"]);
        repository
    }

    fn path(&self) -> &Path {
        self.folder.path()
    }

    fn root(&self) -> String {
        self.path().to_string_lossy().into_owned()
    }

    // The test's next step needs the repository as this leaves it.
    #[allow(clippy::disallowed_methods)]
    fn git(&self, args: &[&str]) {
        let output = Command::new("git")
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
            .current_dir(self.path())
            .output()
            .expect("run git");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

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

/// The remote's Host, in-process. Every connection Zed makes to it is
/// served here.
struct TestHost {
    host: host::Host,
    launcher: Arc<TestLauncher>,
    _connections: Rc<std::cell::RefCell<Vec<Task<()>>>>,
}

impl TestHost {
    fn install(cx: &mut TestAppContext) -> Self {
        let launcher = Arc::new(TestLauncher::default());
        let host = host::Host::new(
            cx.background_executor.scheduler_executor(),
            launcher.clone(),
        );
        let connections = Rc::new(std::cell::RefCell::new(Vec::new()));
        cx.update(|cx| {
            HostConnector::set_global(
                {
                    let host = host.clone();
                    let connections = connections.clone();
                    move |_project, _cx| {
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
            _connections: connections,
        }
    }
}

/// A scripted ACP v2 agent behind the Host. The test answers its requests.
struct FakeAgent {
    requests: async_channel::Receiver<(UntypedMessage, Responder)>,
    _task: Task<()>,
}

impl FakeAgent {
    /// Creates the agent and queues it as the next one the Host starts.
    async fn launch(launcher: &TestLauncher, cx: &mut TestAppContext) -> Self {
        let (host_end, agent_end) = Channel::duplex();
        let (request_sender, requests) = async_channel::unbounded();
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
            requests,
            _task: task,
        }
    }

    /// The text of the next message, which the agent accepts.
    async fn next_prompt(&self) -> String {
        let (request, responder) = self.requests.recv().await.expect("agent request");
        assert_eq!(request.method(), "session/prompt");
        responder
            .respond(json!({"messageId": "message"}))
            .expect("answer");
        request.params()["prompt"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    }

    fn has_no_requests(&self) -> bool {
        self.requests.is_empty()
    }

    /// Answers the next request, which must be `method`.
    async fn answer(&self, method: &str, response: Value) {
        let (request, responder) = self.requests.recv().await.expect("agent request");
        assert_eq!(request.method(), method);
        responder.respond(response).expect("answer");
    }
}

/// Another Zed app, as a bare client of the same Host.
struct OtherApp {
    connection: v2::ConnectionTo<Agent>,
    _task: Task<()>,
    _serve: Task<()>,
}

impl OtherApp {
    async fn connect(host: &host::Host, cx: &mut TestAppContext) -> Self {
        let (app_end, host_end) = Channel::duplex();
        let serve = host.serve_client(host_end);
        let (connection_sender, connection) = oneshot::channel();
        let task = cx.background_spawn(async move {
            let result = Client
                .v2()
                .on_receive_dispatch(
                    async move |dispatch: v2::Dispatch, _: v2::ConnectionTo<Agent>| match dispatch {
                        Dispatch::Notification(_) => Ok(Handled::Yes),
                        message => Ok(Handled::No {
                            message,
                            retry: false,
                        }),
                    },
                    agent_client_protocol::on_receive_dispatch!(),
                )
                .connect_with(app_end, async move |connection| {
                    connection_sender
                        .send(connection.clone())
                        .map_err(|_| Error::internal_error())?;
                    connection.incoming_closed().await;
                    Ok(())
                })
                .await;
            if let Err(error) = result {
                log::info!("the other app stopped: {error}");
            }
        });
        let connection = connection.await.expect("the other app's connection");
        let mut meta = acp::Meta::new();
        meta.insert("zed".into(), json!({"agent": AGENT_ID}));
        let initialize = acp::InitializeRequest::new(
            ProtocolVersion::V2,
            acp::Implementation::new("other-zed", "1"),
        )
        .meta(meta);
        let outcome = connection
            .send_initialize(initialize)
            .block_task()
            .await
            .expect("initialize");
        assert!(matches!(outcome, InitializeOutcome::Initialized(_)));
        Self {
            connection,
            _task: task,
            _serve: serve,
        }
    }

    fn request(
        &self,
        method: &str,
        params: Value,
        cx: &mut TestAppContext,
    ) -> Task<Result<Value, Error>> {
        let request = self
            .connection
            .send_request(UntypedMessage::new(method, params).expect("message"));
        cx.background_spawn(request.block_task())
    }

    async fn thread_github(&self, cx: &mut TestAppContext) -> Value {
        self.request("_zed/thread_github", json!({"sessionId": SESSION_ID}), cx)
            .await
            .expect("the Thread's GitHub fields")
    }
}
