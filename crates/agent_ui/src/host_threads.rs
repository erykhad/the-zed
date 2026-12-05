use std::rc::Rc;

use acp_thread::{AcpThread, AcpThreadEvent, AgentConnection};
use agent_client_protocol::v2::schema as acp_v2;
use collections::HashMap;
use gpui::{App, AppContext as _, Context, Entity, EntityId, Global, Subscription, WeakEntity};
use project::Project;
use util::path_list::PathList;
use workspace::WindowlessProjects;

use crate::{Agent, AgentConnectionStore, ThreadId};

pub fn init(cx: &mut App) {
    cx.set_global(WindowlessProjects(Rc::new(|paths: &PathList, cx: &App| {
        HostThreads::try_global(cx)?
            .read(cx)
            .held_local_project(paths, cx)
    })));
}

/// The Host's owner of running Threads, and of the Projects and agent connections they need.
///
/// While keep-alive is on, Threads still running when their agent panel goes away (for example
/// because its window closed) are held here until they stop running, and the agent panel of a
/// window that shows their Project again attaches to them. A Thread a Paired Device has open is
/// held until no device has it open, and then for as long as it runs while keep-alive is on.
/// Otherwise nothing is held, so a Thread lives only as long as the agent panel that shows it.
pub struct HostThreads {
    keep_alive: bool,
    /// One per Project, shared by its agent panel and the Host, so that a Thread and every view of
    /// it use the same connection. Held weakly: whoever uses a store keeps it alive.
    connection_stores: HashMap<EntityId, WeakEntity<AgentConnectionStore>>,
    held_projects: HashMap<EntityId, HeldProject>,
    _quit_subscription: Subscription,
}

struct HeldProject {
    project: Entity<Project>,
    connection_store: Entity<AgentConnectionStore>,
    threads: HashMap<ThreadId, HeldThread>,
}

struct HeldThread {
    agent: Agent,
    thread: Entity<AcpThread>,
    /// How many Paired Device sessions have the Thread open.
    device_opens: usize,
    _subscription: Subscription,
}

impl HeldThread {
    fn can_release(&self, keep_alive: bool, cx: &App) -> bool {
        self.device_opens == 0 && (!keep_alive || self.thread.read(cx).is_idle_for_retention())
    }
}

struct GlobalHostThreads(Entity<HostThreads>);

impl Global for GlobalHostThreads {}

impl HostThreads {
    pub fn global(cx: &mut App) -> Entity<Self> {
        if let Some(host_threads) = Self::try_global(cx) {
            return host_threads;
        }
        let host_threads = cx.new(Self::new);
        cx.set_global(GlobalHostThreads(host_threads.clone()));
        host_threads
    }

    pub fn try_global(cx: &App) -> Option<Entity<Self>> {
        cx.try_global::<GlobalHostThreads>()
            .map(|global| global.0.clone())
    }

    fn new(cx: &mut Context<Self>) -> Self {
        // Quit stops every Thread, held or not.
        let quit_subscription = cx.on_app_quit(|this, cx| {
            this.set_keep_alive(false, cx);
            this.held_projects.clear();
            async {}
        });
        Self {
            keep_alive: false,
            connection_stores: HashMap::default(),
            held_projects: HashMap::default(),
            _quit_subscription: quit_subscription,
        }
    }

    pub fn keep_alive(&self) -> bool {
        self.keep_alive
    }

    /// Turning keep-alive off releases every Thread that only the Host holds, keeping those a
    /// Paired Device has open.
    pub fn set_keep_alive(&mut self, keep_alive: bool, cx: &mut Context<Self>) {
        self.keep_alive = keep_alive;
        if !keep_alive {
            self.held_projects.retain(|_, held_project| {
                held_project.threads.retain(|_, held| held.device_opens > 0);
                !held_project.threads.is_empty()
            });
        }
        cx.notify();
    }

    /// The agent connections of `project`. Every Thread in a Project uses this store, whether
    /// an agent panel or the Host started it.
    pub fn connection_store(
        &mut self,
        project: &Entity<Project>,
        cx: &mut Context<Self>,
    ) -> Entity<AgentConnectionStore> {
        self.connection_stores
            .retain(|_, store| store.upgrade().is_some());
        if let Some(store) = self
            .connection_stores
            .get(&project.entity_id())
            .and_then(WeakEntity::upgrade)
        {
            return store;
        }
        let store = cx.new(|cx| AgentConnectionStore::new(project.clone(), cx));
        self.connection_stores
            .insert(project.entity_id(), store.downgrade());
        store
    }

    /// Holds `thread`, with its Project and connections, until it stops running. Returns false,
    /// holding nothing, while keep-alive is off or when the Thread isn't running.
    pub fn hold_running_thread(
        &mut self,
        thread_id: ThreadId,
        agent: Agent,
        thread: Entity<AcpThread>,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.keep_alive || thread.read(cx).is_idle_for_retention() {
            return false;
        }
        self.hold(thread_id, agent, thread, cx).is_some()
    }

    /// Holds `thread`, with its Project and connections, while a Paired Device has it open. Call
    /// [`Self::close_for_device`] once for every call that returned true.
    pub fn open_for_device(
        &mut self,
        thread_id: ThreadId,
        agent: Agent,
        thread: Entity<AcpThread>,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(held) = self.hold(thread_id, agent, thread, cx) else {
            return false;
        };
        held.device_opens += 1;
        true
    }

    /// Ends one Paired Device's hold on a Thread. The Thread stays held while it runs if
    /// keep-alive is on.
    pub fn close_for_device(&mut self, thread_id: ThreadId, cx: &mut Context<Self>) {
        let keep_alive = self.keep_alive;
        let Some(held) = self
            .held_projects
            .values_mut()
            .find_map(|held_project| held_project.threads.get_mut(&thread_id))
        else {
            return;
        };
        held.device_opens = held.device_opens.saturating_sub(1);
        if held.can_release(keep_alive, cx) {
            self.release_thread(thread_id, cx);
        }
    }

    fn hold(
        &mut self,
        thread_id: ThreadId,
        agent: Agent,
        thread: Entity<AcpThread>,
        cx: &mut Context<Self>,
    ) -> Option<&mut HeldThread> {
        let project = thread.read(cx).project().clone();
        let Some(connection_store) = self
            .connection_stores
            .get(&project.entity_id())
            .and_then(WeakEntity::upgrade)
        else {
            log::error!("no agent connections for the Project of thread {thread_id:?}");
            return None;
        };
        cx.notify();
        let held_project = self
            .held_projects
            .entry(project.entity_id())
            .or_insert_with(|| HeldProject {
                project,
                connection_store,
                threads: HashMap::default(),
            });
        Some(
            held_project
                .threads
                .entry(thread_id)
                .or_insert_with(|| HeldThread {
                    agent,
                    _subscription: cx.subscribe(&thread, move |this, _, event, cx| {
                        // The events after which the agent panel checks whether a retained Thread
                        // went idle.
                        if matches!(
                            event,
                            AcpThreadEvent::StatusChanged
                                | AcpThreadEvent::SubmissionUpdated(_)
                                | AcpThreadEvent::ToolAuthorizationReceived(_)
                                | AcpThreadEvent::ElicitationResponded(_)
                        ) && this
                            .held_projects
                            .values()
                            .find_map(|held_project| held_project.threads.get(&thread_id))
                            .is_some_and(|held| held.can_release(this.keep_alive, cx))
                        {
                            this.release_thread(thread_id, cx);
                        }
                    }),
                    thread,
                    device_opens: 0,
                }),
        )
    }

    /// Stops holding a Thread. It keeps running only if something else, such as an agent panel,
    /// still holds it.
    pub fn release_thread(&mut self, thread_id: ThreadId, cx: &mut Context<Self>) {
        let mut released = false;
        self.held_projects.retain(|_, held_project| {
            released |= held_project.threads.remove(&thread_id).is_some();
            !held_project.threads.is_empty()
        });
        if released {
            cx.notify();
        }
    }

    pub fn held_thread(&self, thread_id: ThreadId) -> Option<&Entity<AcpThread>> {
        self.held_projects
            .values()
            .find_map(|held_project| held_project.threads.get(&thread_id))
            .map(|held| &held.thread)
    }

    /// The Threads held in `project`, with the agent each one runs.
    pub fn held_threads_in(&self, project: &Entity<Project>) -> Vec<(ThreadId, Agent)> {
        self.held_projects
            .get(&project.entity_id())
            .map(|held_project| {
                held_project
                    .threads
                    .iter()
                    .map(|(thread_id, held)| (*thread_id, held.agent.clone()))
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn held_projects(&self) -> impl Iterator<Item = &Entity<Project>> {
        self.held_projects
            .values()
            .map(|held_project| &held_project.project)
    }

    /// A held local Project whose visible worktrees are exactly `paths`.
    pub fn held_local_project(&self, paths: &PathList, cx: &App) -> Option<Entity<Project>> {
        self.held_projects
            .values()
            .map(|held_project| &held_project.project)
            .find(|project| {
                let project = project.read(cx);
                project.is_local()
                    && PathList::new(
                        &project
                            .visible_worktrees(cx)
                            .map(|worktree| worktree.read(cx).abs_path())
                            .collect::<Vec<_>>(),
                    ) == *paths
            })
            .cloned()
    }

    /// The held Thread with `thread_id`, and the connection store that owns its connection.
    pub(crate) fn held_thread_with_store(
        thread_id: ThreadId,
        cx: &App,
    ) -> Option<(Entity<AcpThread>, Entity<AgentConnectionStore>)> {
        let host_threads = Self::try_global(cx)?;
        host_threads
            .read(cx)
            .held_projects
            .values()
            .find_map(|held_project| {
                let held = held_project.threads.get(&thread_id)?;
                Some((held.thread.clone(), held_project.connection_store.clone()))
            })
    }

    /// The held Thread for `session_id` on `connection`, if the Host holds one.
    pub(crate) fn held_session(
        connection: &Rc<dyn AgentConnection>,
        session_id: &acp_v2::SessionId,
        cx: &App,
    ) -> Option<Entity<AcpThread>> {
        let host_threads = Self::try_global(cx)?;
        host_threads
            .read(cx)
            .held_projects
            .values()
            .flat_map(|held_project| held_project.threads.values())
            .map(|held| &held.thread)
            .find(|thread| {
                let thread = thread.read(cx);
                thread.session_id() == session_id && Rc::ptr_eq(thread.connection(), connection)
            })
            .cloned()
    }

    pub(crate) fn is_holding(thread: &Entity<AcpThread>, cx: &App) -> bool {
        Self::try_global(cx).is_some_and(|host_threads| {
            host_threads
                .read(cx)
                .held_projects
                .values()
                .flat_map(|held_project| held_project.threads.values())
                .any(|held| held.thread == *thread)
        })
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use acp_thread::{StubAgentConnection, ThreadStatus};
    use agent_client_protocol::v1::schema as acp_v1;
    use gpui::{TestAppContext, VisualTestContext, WindowHandle};
    use language_model::fake_provider::FakeLanguageModelProvider;
    use serde_json::json;
    use util::path;
    use workspace::{AppState, MultiWorkspace, OpenOptions, OpenResult, open_paths};

    use super::*;
    use crate::AgentPanel;
    use crate::conversation_view::tests::init_test;
    use crate::test_support::{active_thread_id, open_thread_with_connection, send_message};

    struct ProjectWindow {
        window: WindowHandle<MultiWorkspace>,
        project: Entity<Project>,
        panel: Entity<AgentPanel>,
        cx: VisualTestContext,
    }

    async fn init(cx: &mut TestAppContext) -> (Arc<AppState>, Arc<FakeLanguageModelProvider>) {
        init_test(cx);
        let (app_state, fake_provider) = cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            let fake_provider = language_model::LanguageModelRegistry::test(cx);
            super::init(cx);
            (AppState::test(cx), fake_provider)
        });
        app_state
            .fs
            .as_fake()
            .insert_tree(path!("/project"), json!({ "file.txt": "" }))
            .await;
        (app_state, fake_provider)
    }

    fn set_keep_alive(keep_alive: bool, cx: &mut TestAppContext) {
        cx.update(|cx| {
            HostThreads::global(cx).update(cx, |host_threads, cx| {
                host_threads.set_keep_alive(keep_alive, cx)
            })
        });
        cx.run_until_parked();
    }

    async fn open_project_window(
        app_state: &Arc<AppState>,
        cx: &mut TestAppContext,
    ) -> ProjectWindow {
        let OpenResult {
            window, workspace, ..
        } = cx
            .update(|cx| {
                open_paths(
                    &[PathBuf::from(path!("/project"))],
                    app_state.clone(),
                    OpenOptions::default(),
                    cx,
                )
            })
            .await
            .expect("the project should open");
        let mut window_cx = VisualTestContext::from_window(window.into(), cx);
        let panel = workspace.update_in(&mut window_cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });
        let project = workspace.read_with(&window_cx, |workspace, _| workspace.project().clone());
        window_cx.run_until_parked();
        ProjectWindow {
            window,
            project,
            panel,
            cx: window_cx,
        }
    }

    fn close_window(project_window: ProjectWindow, cx: &mut TestAppContext) {
        let ProjectWindow {
            window,
            project,
            panel,
            cx: window_cx,
        } = project_window;
        drop((project, panel, window_cx));
        cx.update(|cx| window.update(cx, |_, window, _| window.remove_window()))
            .expect("the window should be open");
        cx.run_until_parked();
    }

    fn start_external_agent_thread(
        project_window: &mut ProjectWindow,
        connection: &StubAgentConnection,
    ) -> (ThreadId, Entity<AcpThread>) {
        open_thread_with_connection(
            &project_window.panel,
            connection.clone(),
            &mut project_window.cx,
        );
        start_turn(project_window)
    }

    fn start_zed_agent_thread(project_window: &mut ProjectWindow) -> (ThreadId, Entity<AcpThread>) {
        project_window
            .panel
            .update_in(&mut project_window.cx, |panel, window, cx| {
                panel.test_select_agent(crate::Agent::NativeAgent);
                panel.new_agent_thread_with_external_source_prompt(None, window, cx)
            });
        project_window.cx.run_until_parked();
        start_turn(project_window)
    }

    fn start_turn(project_window: &mut ProjectWindow) -> (ThreadId, Entity<AcpThread>) {
        send_message(&project_window.panel, &mut project_window.cx);
        let thread_id = active_thread_id(&project_window.panel, &project_window.cx);
        let thread = project_window
            .panel
            .read_with(&project_window.cx, |panel, cx| {
                panel.active_agent_thread(cx)
            })
            .expect("the panel should show the Thread");
        thread.read_with(&project_window.cx, |thread, _| {
            assert_eq!(
                thread.status(),
                ThreadStatus::Generating,
                "the turn should be running"
            );
        });
        (thread_id, thread)
    }

    fn send_agent_message(
        connection: &StubAgentConnection,
        thread: &Entity<AcpThread>,
        text: &str,
        cx: &mut TestAppContext,
    ) {
        let session_id = thread.read_with(cx, |thread, _| thread.session_id().clone());
        cx.update(|cx| {
            connection.send_update(
                session_id,
                acp_v1::SessionUpdate::AgentMessageChunk(acp_v1::ContentChunk::new(text.into())),
                cx,
            )
        });
        cx.run_until_parked();
    }

    fn end_turn(
        connection: &StubAgentConnection,
        thread: &Entity<AcpThread>,
        cx: &mut TestAppContext,
    ) {
        let session_id = thread.read_with(cx, |thread, _| thread.session_id().clone());
        connection.end_turn(session_id, acp_v1::StopReason::EndTurn);
        cx.run_until_parked();
    }

    #[gpui::test]
    async fn test_closing_a_window_stops_its_threads_while_keep_alive_is_off(
        cx: &mut TestAppContext,
    ) {
        let (app_state, _) = init(cx).await;
        let mut project_window = open_project_window(&app_state, cx).await;
        let connection = StubAgentConnection::new();
        let (_, thread) = start_external_agent_thread(&mut project_window, &connection);
        let weak_thread = thread.downgrade();
        drop(thread);

        close_window(project_window, cx);

        assert!(
            !weak_thread.is_upgradable(),
            "the Thread should be released"
        );
        assert_eq!(
            connection.shutdown_calls(),
            1,
            "the agent's connection should be shut down"
        );
    }

    #[gpui::test]
    async fn test_running_thread_outlives_its_window_while_keep_alive_is_on(
        cx: &mut TestAppContext,
    ) {
        let (app_state, _) = init(cx).await;
        set_keep_alive(true, cx);
        let mut project_window = open_project_window(&app_state, cx).await;
        // An external agent whose sessions are closed when the view showing them goes away.
        let connection = StubAgentConnection::new().with_supports_close_session(true);
        let (_, thread) = start_external_agent_thread(&mut project_window, &connection);

        close_window(project_window, cx);

        assert_eq!(
            connection.shutdown_calls(),
            0,
            "the agent should keep running"
        );
        assert!(
            connection.take_close_session_calls().is_empty(),
            "the Thread's session should stay open"
        );
        send_agent_message(&connection, &thread, "Still working", cx);
        thread.read_with(cx, |thread, cx| {
            assert_eq!(thread.status(), ThreadStatus::Generating);
            assert!(thread.to_markdown(cx).contains("Still working"));
        });

        let weak_thread = thread.downgrade();
        end_turn(&connection, &thread, cx);
        drop(thread);
        cx.run_until_parked();
        assert!(
            !weak_thread.is_upgradable(),
            "the Host should release a Thread once it stops running"
        );
        assert_eq!(
            connection.shutdown_calls(),
            1,
            "the agent's connection should be shut down with its last Thread"
        );
    }

    #[gpui::test]
    async fn test_reopening_a_project_attaches_its_panel_to_the_running_thread(
        cx: &mut TestAppContext,
    ) {
        let (app_state, _) = init(cx).await;
        set_keep_alive(true, cx);
        let mut project_window = open_project_window(&app_state, cx).await;
        // This agent can't load sessions, so only attaching to the live Thread can show it.
        let connection = StubAgentConnection::new();
        let (thread_id, thread) = start_external_agent_thread(&mut project_window, &connection);
        close_window(project_window, cx);
        send_agent_message(&connection, &thread, "Done while the window was closed", cx);

        let reopened = open_project_window(&app_state, cx).await;

        let thread_project = thread.read_with(cx, |thread, _| thread.project().clone());
        assert_eq!(
            reopened.project, thread_project,
            "the window should show the Project the Thread runs in"
        );
        reopened.panel.read_with(&reopened.cx, |panel, cx| {
            let conversation_view = panel
                .conversation_view_for_id(&thread_id, cx)
                .expect("the panel should show the Thread");
            assert_eq!(
                conversation_view.read(cx).root_thread(cx).as_ref(),
                Some(&thread),
                "the panel should attach to the live Thread, not a reloaded copy"
            );
            assert!(conversation_view.read(cx).as_connected().is_some());
        });
        thread.read_with(cx, |thread, cx| {
            assert_eq!(thread.status(), ThreadStatus::Generating);
            assert!(
                thread
                    .to_markdown(cx)
                    .contains("Done while the window was closed")
            );
        });

        end_turn(&connection, &thread, cx);
        cx.update(|cx| {
            assert!(
                HostThreads::global(cx)
                    .read(cx)
                    .held_thread(thread_id)
                    .is_none(),
                "the Host should stop holding the Thread once it stops running"
            );
        });
        assert_eq!(
            connection.shutdown_calls(),
            0,
            "the reopened panel should keep the Thread and its agent"
        );
    }

    #[gpui::test]
    async fn test_turning_keep_alive_off_stops_held_threads(cx: &mut TestAppContext) {
        let (app_state, _) = init(cx).await;
        set_keep_alive(true, cx);
        let mut project_window = open_project_window(&app_state, cx).await;
        let connection = StubAgentConnection::new();
        let (_, thread) = start_external_agent_thread(&mut project_window, &connection);
        let weak_thread = thread.downgrade();
        drop(thread);
        close_window(project_window, cx);
        assert!(
            weak_thread.is_upgradable(),
            "the Host should hold the running Thread"
        );

        set_keep_alive(false, cx);

        assert!(
            !weak_thread.is_upgradable(),
            "the Thread should be released"
        );
        assert_eq!(connection.shutdown_calls(), 1);
    }

    #[gpui::test]
    async fn test_zed_agent_thread_outlives_its_window_and_reattaches(cx: &mut TestAppContext) {
        let (app_state, fake_provider) = init(cx).await;
        set_keep_alive(true, cx);
        let mut project_window = open_project_window(&app_state, cx).await;
        let (thread_id, thread) = start_zed_agent_thread(&mut project_window);

        close_window(project_window, cx);
        let model = fake_provider.model("fake");
        fake_provider.send_last_text(&model, "Still working");
        cx.run_until_parked();
        thread.read_with(cx, |thread, cx| {
            assert_eq!(thread.status(), ThreadStatus::Generating);
            assert!(thread.to_markdown(cx).contains("Still working"));
        });

        let reopened = open_project_window(&app_state, cx).await;
        reopened.panel.read_with(&reopened.cx, |panel, cx| {
            let conversation_view = panel
                .conversation_view_for_id(&thread_id, cx)
                .expect("the panel should show the Thread");
            assert_eq!(
                conversation_view.read(cx).root_thread(cx).as_ref(),
                Some(&thread),
                "the panel should attach to the live Thread, not a reloaded copy"
            );
        });

        fake_provider.end_last(&model);
        cx.run_until_parked();
        thread.read_with(cx, |thread, _| {
            assert_eq!(thread.status(), ThreadStatus::Idle);
        });
    }

    fn enqueue(thread: &Entity<AcpThread>, text: &str, cx: &mut TestAppContext) {
        thread.update(cx, |thread, cx| {
            thread.update_message_queue(cx, |queue| queue.enqueue(vec![text.into()], Vec::new()))
        });
        cx.run_until_parked();
    }

    fn sent_messages(thread: &Entity<AcpThread>, cx: &TestAppContext) -> Vec<String> {
        thread.read_with(cx, |thread, _| {
            thread
                .entries()
                .iter()
                .filter_map(|entry| match entry {
                    acp_thread::AgentThreadEntry::UserMessage(message) => Some(
                        message
                            .content
                            .source_blocks()
                            .iter()
                            .filter_map(|block| match block {
                                acp_v2::ContentBlock::Text(text) => Some(text.text.clone()),
                                _ => None,
                            })
                            .collect::<String>(),
                    ),
                    _ => None,
                })
                .collect()
        })
    }

    fn shown_queue(project_window: &ProjectWindow, thread_id: ThreadId) -> usize {
        project_window
            .panel
            .read_with(&project_window.cx, |panel, cx| {
                let thread_view = panel
                    .conversation_view_for_id(&thread_id, cx)
                    .and_then(|conversation_view| conversation_view.read(cx).root_thread_view())
                    .expect("the panel should show the Thread");
                let thread_view = thread_view.read(cx);
                thread_view
                    .message_queue(cx)
                    .iter()
                    .filter(|entry| thread_view.queued_message_editor(entry.id).is_some())
                    .count()
            })
    }

    #[gpui::test]
    async fn test_queued_messages_outlive_the_window_and_go_out_in_order(cx: &mut TestAppContext) {
        let (app_state, _) = init(cx).await;
        set_keep_alive(true, cx);
        let mut project_window = open_project_window(&app_state, cx).await;
        let connection = StubAgentConnection::new();
        let (thread_id, thread) = start_external_agent_thread(&mut project_window, &connection);
        enqueue(&thread, "second", cx);
        enqueue(&thread, "third", cx);
        assert_eq!(
            shown_queue(&project_window, thread_id),
            2,
            "the panel should show messages queued on the Thread"
        );

        close_window(project_window, cx);
        end_turn(&connection, &thread, cx);
        assert_eq!(
            sent_messages(&thread, cx),
            ["Hello", "second"],
            "the Thread should send the next queued message with no view"
        );
        thread.read_with(cx, |thread, _| {
            assert_eq!(thread.status(), ThreadStatus::Generating);
        });

        let reopened = open_project_window(&app_state, cx).await;
        assert_eq!(
            shown_queue(&reopened, thread_id),
            1,
            "the reopened panel should show the rest of the queue"
        );

        end_turn(&connection, &thread, cx);
        assert_eq!(sent_messages(&thread, cx), ["Hello", "second", "third"]);
        assert_eq!(shown_queue(&reopened, thread_id), 0);
    }

    #[gpui::test]
    async fn test_quit_stops_held_threads(cx: &mut TestAppContext) {
        let (app_state, _) = init(cx).await;
        set_keep_alive(true, cx);
        let mut project_window = open_project_window(&app_state, cx).await;
        let connection = StubAgentConnection::new();
        let (_, thread) = start_external_agent_thread(&mut project_window, &connection);
        let held_thread = thread.downgrade();
        drop(thread);
        close_window(project_window, cx);
        assert!(held_thread.is_upgradable());

        cx.update(|cx| cx.shutdown());
        cx.run_until_parked();

        assert_eq!(
            connection.shutdown_calls(),
            1,
            "Quit should stop the external agent"
        );
        assert!(
            !held_thread.is_upgradable(),
            "Quit should release the Thread"
        );
    }

    #[gpui::test]
    async fn test_quit_saves_held_zed_agent_threads(cx: &mut TestAppContext) {
        let (app_state, _) = init(cx).await;
        set_keep_alive(true, cx);
        let mut project_window = open_project_window(&app_state, cx).await;
        let (_, zed_agent_thread) = start_zed_agent_thread(&mut project_window);
        let session_id = zed_agent_thread.read_with(cx, |thread, _| thread.session_id().clone());
        drop(zed_agent_thread);
        close_window(project_window, cx);

        let thread_store = cx.update(|cx| agent::ThreadStore::global(cx));
        thread_store
            .update(cx, |thread_store, cx| {
                thread_store.delete_thread(session_id.clone(), cx)
            })
            .await
            .expect("the saved Thread should be deleted");

        cx.update(|cx| cx.shutdown());
        cx.run_until_parked();

        let saved = thread_store
            .update(cx, |thread_store, cx| {
                thread_store.load_thread(session_id, cx)
            })
            .await
            .expect("the database should be readable")
            .expect("Quit should save Zed's agent Thread");
        assert!(!saved.messages.is_empty());
    }
}
