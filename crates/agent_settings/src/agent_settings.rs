
use std::sync::Arc;

use fs::Fs;
use futures::channel::oneshot;
use gpui::{App, Pixels, px};
use project::DisableAiSettings;
use settings::{
    AgentThreadWorktreeLabel, DockPosition, DockSide, IntoGpui, NotifyWhenAgentWaiting,
    PlaySoundWhenAgentDone, RegisterSetting, Settings, SettingsContent, SettingsStore,
    SidebarDockPosition, SidebarSide, ThinkingBlockDisplay, update_settings_file,
    update_settings_file_with_completion,
};


/// Bounds on the width of the threads list. They constrain the configured
/// default as well as the width the user drags to, so that no width the sidebar
/// can hold is able to crowd out the editor or collapse the list.
pub const THREADS_LIST_MIN_WIDTH: Pixels = px(200.0);
pub const THREADS_LIST_MAX_WIDTH: Pixels = px(800.0);

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PanelLayout {
    pub(crate) agent_dock: Option<DockPosition>,
    pub(crate) project_panel_dock: Option<DockSide>,
    pub(crate) outline_panel_dock: Option<DockSide>,
    pub(crate) git_panel_dock: Option<DockPosition>,
}

impl PanelLayout {
    const AGENT: Self = Self {
        agent_dock: Some(DockPosition::Left),
        project_panel_dock: Some(DockSide::Right),
        outline_panel_dock: Some(DockSide::Right),
        git_panel_dock: Some(DockPosition::Right),
    };

    const EDITOR: Self = Self {
        agent_dock: Some(DockPosition::Right),
        project_panel_dock: Some(DockSide::Left),
        outline_panel_dock: Some(DockSide::Left),
        git_panel_dock: Some(DockPosition::Left),
    };

    pub fn is_agent_layout(&self) -> bool {
        *self == Self::AGENT
    }

    pub fn is_editor_layout(&self) -> bool {
        *self == Self::EDITOR
    }

    fn read_from(content: &SettingsContent) -> Self {
        Self {
            agent_dock: content.agent.as_ref().and_then(|a| a.dock),
            project_panel_dock: content.project_panel.as_ref().and_then(|p| p.dock),
            outline_panel_dock: content.outline_panel.as_ref().and_then(|p| p.dock),
            git_panel_dock: content.git_panel.as_ref().and_then(|p| p.dock),
        }
    }

    fn write_to(&self, settings: &mut SettingsContent) {
        settings.agent.get_or_insert_default().dock = self.agent_dock;
        settings.project_panel.get_or_insert_default().dock = self.project_panel_dock;
        settings.outline_panel.get_or_insert_default().dock = self.outline_panel_dock;
        settings.git_panel.get_or_insert_default().dock = self.git_panel_dock;
    }

    fn write_diff_to(&self, current_merged: &PanelLayout, settings: &mut SettingsContent) {
        if self.agent_dock != current_merged.agent_dock {
            settings.agent.get_or_insert_default().dock = self.agent_dock;
        }
        if self.project_panel_dock != current_merged.project_panel_dock {
            settings.project_panel.get_or_insert_default().dock = self.project_panel_dock;
        }
        if self.outline_panel_dock != current_merged.outline_panel_dock {
            settings.outline_panel.get_or_insert_default().dock = self.outline_panel_dock;
        }
        if self.git_panel_dock != current_merged.git_panel_dock {
            settings.git_panel.get_or_insert_default().dock = self.git_panel_dock;
        }
    }

    fn backfill_to(&self, user_layout: &PanelLayout, settings: &mut SettingsContent) {
        if user_layout.agent_dock.is_none() {
            settings.agent.get_or_insert_default().dock = self.agent_dock;
        }
        if user_layout.project_panel_dock.is_none() {
            settings.project_panel.get_or_insert_default().dock = self.project_panel_dock;
        }
        if user_layout.outline_panel_dock.is_none() {
            settings.outline_panel.get_or_insert_default().dock = self.outline_panel_dock;
        }
        if user_layout.git_panel_dock.is_none() {
            settings.git_panel.get_or_insert_default().dock = self.git_panel_dock;
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WindowLayout {
    Editor(Option<PanelLayout>),
    Agent(Option<PanelLayout>),
    Custom(PanelLayout),
}

impl WindowLayout {
    pub fn agent() -> Self {
        Self::Agent(None)
    }

    pub fn editor() -> Self {
        Self::Editor(None)
    }
}

#[derive(Clone, Debug, RegisterSetting)]
pub struct AgentSettings {
    pub enabled: bool,
    pub button: bool,
    pub dock: DockPosition,
    pub flexible: bool,
    pub max_idle_retained_threads: usize,
    pub threads_sidebar: ThreadsSidebarSettings,
    pub default_width: Pixels,
    pub default_height: Pixels,
    pub max_content_width: Option<Pixels>,
    pub notify_when_agent_waiting: NotifyWhenAgentWaiting,
    pub play_sound_when_agent_done: PlaySoundWhenAgentDone,
    pub prevent_idle_sleep: bool,
    pub single_file_review: bool,
    pub expand_edit_card: bool,
    pub expand_terminal_card: bool,
    pub terminal_init_command: Option<String>,
    pub thinking_display: ThinkingBlockDisplay,
    pub cancel_generation_on_terminal_stop: bool,
    pub use_modifier_to_send: bool,
    pub message_editor_min_lines: usize,
    pub show_turn_stats: bool,
    pub show_merge_conflict_indicator: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct ThreadsSidebarSettings {
    pub auto_open: bool,
    pub position: SidebarDockPosition,
    pub default_width: Pixels,
    pub worktree_label: AgentThreadWorktreeLabel,
}

impl AgentSettings {
    pub fn enabled(&self, cx: &App) -> bool {
        self.enabled && !DisableAiSettings::get_global(cx).disable_ai
    }

    pub fn sidebar_side(&self) -> SidebarSide {
        match self.threads_sidebar.position {
            SidebarDockPosition::Left => SidebarSide::Left,
            SidebarDockPosition::Right => SidebarSide::Right,
        }
    }

    pub fn set_message_editor_max_lines(&self) -> usize {
        self.message_editor_min_lines * 2
    }
}

impl AgentSettings {
    pub fn get_layout(cx: &App) -> WindowLayout {
        let store = cx.global::<SettingsStore>();
        let merged = store.merged_settings();
        let user_layout = store
            .raw_user_settings()
            .map(|u| PanelLayout::read_from(u.content.as_ref()))
            .unwrap_or_default();
        let merged_layout = PanelLayout::read_from(merged);

        if merged_layout.is_agent_layout() {
            return WindowLayout::Agent(Some(user_layout));
        }

        if merged_layout.is_editor_layout() {
            return WindowLayout::Editor(Some(user_layout));
        }

        WindowLayout::Custom(user_layout)
    }

    pub fn backfill_editor_layout(fs: Arc<dyn Fs>, cx: &App) {
        let user_layout = cx
            .global::<SettingsStore>()
            .raw_user_settings()
            .map(|u| PanelLayout::read_from(u.content.as_ref()))
            .unwrap_or_default();

        update_settings_file(fs, cx, move |settings, _cx| {
            PanelLayout::EDITOR.backfill_to(&user_layout, settings);
        });
    }

    pub fn set_layout(
        layout: WindowLayout,
        fs: Arc<dyn Fs>,
        cx: &App,
    ) -> oneshot::Receiver<anyhow::Result<()>> {
        let merged = PanelLayout::read_from(cx.global::<SettingsStore>().merged_settings());

        match layout {
            WindowLayout::Agent(None) => {
                update_settings_file_with_completion(fs, cx, move |settings, _cx| {
                    PanelLayout::AGENT.write_diff_to(&merged, settings);
                })
            }
            WindowLayout::Editor(None) => {
                update_settings_file_with_completion(fs, cx, move |settings, _cx| {
                    PanelLayout::EDITOR.write_diff_to(&merged, settings);
                })
            }
            WindowLayout::Agent(Some(saved))
            | WindowLayout::Editor(Some(saved))
            | WindowLayout::Custom(saved) => {
                update_settings_file_with_completion(fs, cx, move |settings, _cx| {
                    saved.write_to(settings);
                })
            }
        }
    }
}

impl Settings for AgentSettings {
    fn from_settings(content: &settings::SettingsContent) -> Self {
        let agent = content.agent.clone().unwrap();
        let threads_sidebar = agent.threads_sidebar.unwrap();
        Self {
            enabled: agent.enabled.unwrap(),
            button: agent.button.unwrap(),
            dock: agent.dock.unwrap(),
            max_idle_retained_threads: agent.max_idle_retained_threads.unwrap(),
            threads_sidebar: ThreadsSidebarSettings {
                auto_open: threads_sidebar.auto_open.unwrap(),
                position: threads_sidebar.position.unwrap(),
                // Clamped once here so that every reader gets a width the sidebar can
                // actually hold, rather than each call site having to remember to.
                default_width: threads_sidebar
                    .default_width
                    .unwrap()
                    .into_gpui()
                    .clamp(THREADS_LIST_MIN_WIDTH, THREADS_LIST_MAX_WIDTH),
                worktree_label: threads_sidebar.worktree_label.unwrap(),
            },
            default_width: agent.default_width.unwrap().into_gpui(),
            default_height: agent.default_height.unwrap().into_gpui(),
            max_content_width: if agent.limit_content_width.unwrap() {
                Some(agent.max_content_width.unwrap().into_gpui())
            } else {
                None
            },
            flexible: agent.flexible.unwrap(),
            notify_when_agent_waiting: agent.notify_when_agent_waiting.unwrap(),
            play_sound_when_agent_done: agent.play_sound_when_agent_done.unwrap_or_default(),
            prevent_idle_sleep: agent.prevent_idle_sleep.unwrap(),
            single_file_review: agent.single_file_review.unwrap(),
            expand_edit_card: agent.expand_edit_card.unwrap(),
            expand_terminal_card: agent.expand_terminal_card.unwrap(),
            terminal_init_command: agent
                .terminal_init_command
                .filter(|command| !command.trim().is_empty()),
            thinking_display: agent.thinking_display.unwrap(),
            cancel_generation_on_terminal_stop: agent.cancel_generation_on_terminal_stop.unwrap(),
            use_modifier_to_send: agent.use_modifier_to_send.unwrap(),
            message_editor_min_lines: agent.message_editor_min_lines.unwrap(),
            show_turn_stats: agent.show_turn_stats.unwrap(),
            show_merge_conflict_indicator: agent.show_merge_conflict_indicator.unwrap(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{TestAppContext, UpdateGlobal, px};

    #[gpui::test]
    fn test_prevent_idle_sleep_defaults_to_true_and_follows_user_settings(cx: &mut gpui::App) {
        let store = SettingsStore::test(cx);
        cx.set_global(store);
        project::DisableAiSettings::register(cx);
        AgentSettings::register(cx);
        assert!(AgentSettings::get_global(cx).prevent_idle_sleep);

        for (content, expected) in [
            (r#"{"agent": {"prevent_idle_sleep": false}}"#, false),
            (r#"{"agent": {"prevent_idle_sleep": true}}"#, true),
            (r#"{"agent": {"prevent_idle_sleep": null}}"#, true),
            (r#"{"agent": {}}"#, true),
        ] {
            SettingsStore::update_global(cx, |store, cx| {
                store
                    .set_user_settings(content, cx)
                    .expect("user settings should load");
            });
            assert_eq!(
                AgentSettings::get_global(cx).prevent_idle_sleep,
                expected,
                "{content}"
            );
        }
    }

    #[gpui::test]
    fn test_threads_sidebar_settings(cx: &mut gpui::App) {
        let store = SettingsStore::test(cx);
        cx.set_global(store);
        project::DisableAiSettings::register(cx);
        AgentSettings::register(cx);

        for (content, expected_position, expected_width) in [
            (r#"{}"#, SidebarDockPosition::Left, px(300.)),
            (
                r#"{ "agent": { "threads_sidebar": { "position": "right", "default_width": 360 } } }"#,
                SidebarDockPosition::Right,
                px(360.),
            ),
            (
                r#"{ "agent": { "threads_sidebar": { "position": "right" } } }"#,
                SidebarDockPosition::Right,
                px(300.),
            ),
            (
                r#"{ "agent": { "threads_sidebar": { "default_width": 360 } } }"#,
                SidebarDockPosition::Left,
                px(360.),
            ),
            (
                r#"{ "agent": { "threads_sidebar": { "position": null, "default_width": null } } }"#,
                SidebarDockPosition::Left,
                px(300.),
            ),
            (
                r#"{ "agent": { "threads_sidebar": null } }"#,
                SidebarDockPosition::Left,
                px(300.),
            ),
            (
                r#"{ "agent": { "threads_sidebar": { "default_width": 5 } } }"#,
                SidebarDockPosition::Left,
                THREADS_LIST_MIN_WIDTH,
            ),
            (
                r#"{ "agent": { "threads_sidebar": { "default_width": 5000 } } }"#,
                SidebarDockPosition::Left,
                THREADS_LIST_MAX_WIDTH,
            ),
        ] {
            SettingsStore::update_global(cx, |store, cx| {
                store
                    .set_user_settings(content, cx)
                    .expect("user settings load");
            });
            let settings = AgentSettings::get_global(cx);
            assert_eq!(
                settings.threads_sidebar.position, expected_position,
                "{content}"
            );
            assert_eq!(
                settings.threads_sidebar.default_width, expected_width,
                "{content}"
            );
            assert_eq!(
                settings.sidebar_side(),
                match expected_position {
                    SidebarDockPosition::Left => SidebarSide::Left,
                    SidebarDockPosition::Right => SidebarSide::Right,
                },
                "{content}"
            );
            assert_eq!(settings.default_width, px(640.), "{content}");
            assert!(settings.threads_sidebar.auto_open, "{content}");
        }

        for (value, expected) in [("false", false), ("true", true), ("null", true)] {
            SettingsStore::update_global(cx, |store, cx| {
                store
                    .set_user_settings(
                        &format!(r#"{{"agent":{{"threads_sidebar":{{"auto_open":{value}}}}}}}"#),
                        cx,
                    )
                    .expect("user settings load");
            });
            assert_eq!(
                AgentSettings::get_global(cx).threads_sidebar.auto_open,
                expected
            );
        }
    }

    #[gpui::test]
    fn test_threads_sidebar_settings_edit_and_reset_clears_legacy_keys(cx: &mut gpui::App) {
        let store = SettingsStore::test(cx);
        cx.set_global(store);
        project::DisableAiSettings::register(cx);
        AgentSettings::register(cx);

        #[derive(Clone, Copy)]
        enum Field {
            Position,
            DefaultWidth,
            AutoOpen,
        }

        let cases = [
            (Field::Position, "sidebar_side"),
            (Field::DefaultWidth, "threads_sidebar_default_width"),
            (Field::AutoOpen, "threads_sidebar_auto_open"),
        ];

        let content = r#"
            {
                // This comment and the unrelated setting should survive edits.
                "agent": {
                    "sidebar_side": "right",
                    "threads_sidebar_default_width": 420,
                    "threads_sidebar_auto_open": true,
                    "threads_sidebar": {
                        "position": "left",
                        "default_width": 360,
                        "auto_open": false
                    }
                },
                "unrelated": { "keep": true }
            }
        "#;

        for (field, legacy_key) in cases {
            let mut rewrite = |old_text: String, set_value: bool| {
                SettingsStore::update_global(cx, |store, _| {
                    store
                        .new_text_for_update(old_text, |settings| {
                            let agent = settings.agent.get_or_insert_default();
                            match field {
                                Field::Position => agent.set_threads_sidebar_position(
                                    set_value.then_some(SidebarDockPosition::Right),
                                ),
                                Field::DefaultWidth => agent.set_threads_sidebar_default_width(
                                    set_value.then_some(500.0.into()),
                                ),
                                Field::AutoOpen => {
                                    agent.set_threads_sidebar_auto_open(set_value.then_some(true))
                                }
                            }
                        })
                        .expect("settings update should succeed")
                })
            };
            let assert_legacy_edit = |text: &str| {
                let value: serde_json_lenient::Value =
                    serde_json_lenient::from_str(text).expect("rewritten settings are valid");
                let agent = value
                    .get("agent")
                    .and_then(serde_json_lenient::Value::as_object)
                    .expect("agent settings should remain an object");
                assert!(
                    !agent.contains_key(legacy_key),
                    "{legacy_key} was not removed"
                );
                for sibling in [
                    "sidebar_side",
                    "threads_sidebar_default_width",
                    "threads_sidebar_auto_open",
                ] {
                    if sibling != legacy_key {
                        assert!(agent.contains_key(sibling), "{sibling} was not preserved");
                    }
                }
                assert_eq!(
                    value
                        .get("unrelated")
                        .and_then(serde_json_lenient::Value::as_object)
                        .and_then(|object| object.get("keep"))
                        .and_then(serde_json_lenient::Value::as_bool),
                    Some(true)
                );
                assert!(text.contains("This comment and the unrelated setting"));
            };

            let reset_text = rewrite(content.to_string(), false);
            assert_legacy_edit(&reset_text);
            let set_text = rewrite(content.to_string(), true);
            assert_legacy_edit(&set_text);
            let reset_after_set_text = rewrite(set_text, false);
            assert_legacy_edit(&reset_after_set_text);

            let expected_width = match field {
                Field::DefaultWidth => px(300.),
                Field::Position | Field::AutoOpen => px(360.),
            };
            let expected_auto_open = matches!(field, Field::AutoOpen);
            for rewritten in [reset_text, reset_after_set_text] {
                SettingsStore::update_global(cx, |store, cx| {
                    let result = store.set_user_settings(&rewritten, cx);
                    assert!(result.parse_error().is_none(), "settings should parse");
                });
                let settings = AgentSettings::get_global(cx);
                assert_eq!(settings.threads_sidebar.position, SidebarDockPosition::Left);
                assert_eq!(settings.threads_sidebar.default_width, expected_width);
                assert_eq!(settings.threads_sidebar.auto_open, expected_auto_open);
            }
        }
    }

    #[gpui::test]
    fn test_max_idle_retained_threads_defaults_to_five_and_follows_user_settings(
        cx: &mut gpui::App,
    ) {
        let store = SettingsStore::test(cx);
        cx.set_global(store);
        project::DisableAiSettings::register(cx);
        AgentSettings::register(cx);

        assert_eq!(
            AgentSettings::get_global(cx).max_idle_retained_threads,
            5,
            "default.json supplies the retained thread limit"
        );

        for (content, expected) in [
            (r#"{ "agent": { "max_idle_retained_threads": 0 } }"#, 0),
            (r#"{ "agent": { "max_idle_retained_threads": 12 } }"#, 12),
            (r#"{ "agent": { "max_idle_retained_threads": null } }"#, 5),
            (r#"{ "agent": {} }"#, 5),
        ] {
            SettingsStore::update_global(cx, |store, cx| {
                store
                    .set_user_settings(content, cx)
                    .expect("user settings should load");
            });
            assert_eq!(
                AgentSettings::get_global(cx).max_idle_retained_threads,
                expected,
                "{content}"
            );
        }
    }

    #[gpui::test]
    fn test_terminal_init_command_filters_empty_without_trimming(cx: &mut gpui::App) {
        let store = SettingsStore::test(cx);
        cx.set_global(store);
        project::DisableAiSettings::register(cx);
        AgentSettings::register(cx);

        SettingsStore::update_global(cx, |store, cx| {
            let new_text = store
                .new_text_for_update("{}".to_string(), |settings| {
                    settings.agent.get_or_insert_default().terminal_init_command =
                        Some(" claude --resume ".to_string());
                })
                .unwrap();
            assert!(
                new_text.contains(r#""terminal_init_command": " claude --resume ""#),
                "updated settings JSON should include terminal_init_command, got {new_text}"
            );
            store.set_user_settings(&new_text, cx).unwrap();
        });
        assert_eq!(
            AgentSettings::get_global(cx)
                .terminal_init_command
                .as_deref(),
            Some(" claude --resume ")
        );

        SettingsStore::update_global(cx, |store, cx| {
            store
                .set_user_settings(r#"{ "agent": { "terminal_init_command": "   " } }"#, cx)
                .unwrap();
        });
        assert!(
            AgentSettings::get_global(cx)
                .terminal_init_command
                .is_none()
        );

        SettingsStore::update_global(cx, |store, cx| {
            store
                .set_user_settings(r#"{ "agent": { "terminal_init_command": null } }"#, cx)
                .unwrap();
        });
        assert!(
            AgentSettings::get_global(cx)
                .terminal_init_command
                .is_none()
        );
    }

    #[gpui::test]
    fn test_get_layout(cx: &mut gpui::App) {
        let store = SettingsStore::test(cx);
        cx.set_global(store);
        project::DisableAiSettings::register(cx);
        AgentSettings::register(cx);

        // Should be Agent with an empty user layout (user hasn't customized).
        let layout = AgentSettings::get_layout(cx);
        let WindowLayout::Agent(Some(user_layout)) = layout else {
            panic!("expected Agent(Some), got {:?}", layout);
        };
        assert_eq!(user_layout, PanelLayout::default());

        // User explicitly sets agent dock to left (matching the default).
        // The merged result is still agent, but the user layout captures
        // only what the user wrote.
        SettingsStore::update_global(cx, |store, cx| {
            store
                .set_user_settings(r#"{ "agent": { "dock": "left" } }"#, cx)
                .unwrap();
        });

        let layout = AgentSettings::get_layout(cx);
        let WindowLayout::Agent(Some(user_layout)) = layout else {
            panic!("expected Agent(Some), got {:?}", layout);
        };
        assert_eq!(user_layout.agent_dock, Some(DockPosition::Left));
        assert_eq!(user_layout.project_panel_dock, None);
        assert_eq!(user_layout.outline_panel_dock, None);
        assert_eq!(user_layout.git_panel_dock, None);

        // User sets a combination that doesn't match either preset:
        // agent on the left but project panel also on the left.
        SettingsStore::update_global(cx, |store, cx| {
            store
                .set_user_settings(
                    r#"{
                        "agent": { "dock": "left" },
                        "project_panel": { "dock": "left" }
                    }"#,
                    cx,
                )
                .unwrap();
        });

        let layout = AgentSettings::get_layout(cx);
        let WindowLayout::Custom(user_layout) = layout else {
            panic!("expected Custom, got {:?}", layout);
        };
        assert_eq!(user_layout.agent_dock, Some(DockPosition::Left));
        assert_eq!(user_layout.project_panel_dock, Some(DockSide::Left));
    }

    #[gpui::test]
    fn test_set_layout_round_trip(cx: &mut gpui::App) {
        let store = SettingsStore::test(cx);
        cx.set_global(store);
        project::DisableAiSettings::register(cx);
        AgentSettings::register(cx);

        // User has a custom layout: agent on the right with project panel
        // also on the right. This doesn't match either preset.
        SettingsStore::update_global(cx, |store, cx| {
            store
                .set_user_settings(
                    r#"{
                        "agent": { "dock": "right" },
                        "project_panel": { "dock": "right" }
                    }"#,
                    cx,
                )
                .unwrap();
        });

        let original = AgentSettings::get_layout(cx);
        let WindowLayout::Custom(ref original_user_layout) = original else {
            panic!("expected Custom, got {:?}", original);
        };
        assert_eq!(original_user_layout.agent_dock, Some(DockPosition::Right));
        assert_eq!(
            original_user_layout.project_panel_dock,
            Some(DockSide::Right)
        );
        assert_eq!(original_user_layout.outline_panel_dock, None);

        // Switch to the agent layout. This overwrites the user settings.
        SettingsStore::update_global(cx, |store, cx| {
            store.update_user_settings(cx, |settings| {
                PanelLayout::AGENT.write_to(settings);
            });
        });

        let layout = AgentSettings::get_layout(cx);
        assert!(matches!(layout, WindowLayout::Agent(_)));

        // Restore the original custom layout.
        SettingsStore::update_global(cx, |store, cx| {
            store.update_user_settings(cx, |settings| {
                original_user_layout.write_to(settings);
            });
        });

        // Should be back to the same custom layout.
        let restored = AgentSettings::get_layout(cx);
        let WindowLayout::Custom(restored_user_layout) = restored else {
            panic!("expected Custom, got {:?}", restored);
        };
        assert_eq!(restored_user_layout.agent_dock, Some(DockPosition::Right));
        assert_eq!(
            restored_user_layout.project_panel_dock,
            Some(DockSide::Right)
        );
        assert_eq!(restored_user_layout.outline_panel_dock, None);
    }

    #[gpui::test]
    async fn test_set_layout_minimal_diff(cx: &mut TestAppContext) {
        let fs = fs::FakeFs::new(cx.background_executor.clone());
        fs.save(
            paths::settings_file().as_path(),
            &serde_json::json!({
                "agent": { "dock": "left" },
                "project_panel": { "dock": "left" }
            })
            .to_string()
            .into(),
            Default::default(),
        )
        .await
        .unwrap();

        cx.update(|cx| {
            let store = SettingsStore::test(cx);
            cx.set_global(store);
            project::DisableAiSettings::register(cx);
            AgentSettings::register(cx);

            // User has agent=left (matches preset) and project_panel=left (does not)
            SettingsStore::update_global(cx, |store, cx| {
                store
                    .set_user_settings(
                        r#"{
                            "agent": { "dock": "left" },
                            "project_panel": { "dock": "left" }
                        }"#,
                        cx,
                    )
                    .unwrap();
            });

            let layout = AgentSettings::get_layout(cx);
            assert!(matches!(layout, WindowLayout::Custom(_)));

            AgentSettings::set_layout(WindowLayout::agent(), fs.clone(), cx)
        })
        .await
        .ok();

        cx.run_until_parked();

        let written = fs.load(paths::settings_file().as_path()).await.unwrap();
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.set_user_settings(&written, cx).unwrap();
            });

            // The user settings should still have agent=left (preserved)
            // and now project_panel=right (changed to match preset).
            let store = cx.global::<SettingsStore>();
            let user_layout = store
                .raw_user_settings()
                .map(|u| PanelLayout::read_from(u.content.as_ref()))
                .unwrap_or_default();

            assert_eq!(user_layout.agent_dock, Some(DockPosition::Left));
            assert_eq!(user_layout.project_panel_dock, Some(DockSide::Right));
            // Other fields weren't in user settings and didn't need changing.
            assert_eq!(user_layout.outline_panel_dock, None);

            // And the merged result should now match agent.
            let layout = AgentSettings::get_layout(cx);
            assert!(matches!(layout, WindowLayout::Agent(_)));
        });
    }

    #[gpui::test]
    async fn test_backfill_editor_layout(cx: &mut TestAppContext) {
        let fs = fs::FakeFs::new(cx.background_executor.clone());
        // User has only customized project_panel to "right".
        fs.save(
            paths::settings_file().as_path(),
            &serde_json::json!({
                "project_panel": { "dock": "right" }
            })
            .to_string()
            .into(),
            Default::default(),
        )
        .await
        .unwrap();

        cx.update(|cx| {
            let store = SettingsStore::test(cx);
            cx.set_global(store);
            project::DisableAiSettings::register(cx);
            AgentSettings::register(cx);

            // Simulate pre-migration state: editor defaults (the old world).
            SettingsStore::update_global(cx, |store, cx| {
                store.update_default_settings(cx, |defaults| {
                    PanelLayout::EDITOR.write_to(defaults);
                });
            });

            // User has only customized project_panel to "right".
            SettingsStore::update_global(cx, |store, cx| {
                store
                    .set_user_settings(r#"{ "project_panel": { "dock": "right" } }"#, cx)
                    .unwrap();
            });

            // Run the one-time backfill while still on old defaults.
            AgentSettings::backfill_editor_layout(fs.clone(), cx);
        });

        cx.run_until_parked();

        // Read back the file and apply it.
        let written = fs.load(paths::settings_file().as_path()).await.unwrap();
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.set_user_settings(&written, cx).unwrap();
            });

            // The user's project_panel=right should be preserved (they set it).
            // All other fields should now have the editor preset values
            // written into user settings.
            let store = cx.global::<SettingsStore>();
            let user_layout = store
                .raw_user_settings()
                .map(|u| PanelLayout::read_from(u.content.as_ref()))
                .unwrap_or_default();

            assert_eq!(user_layout.agent_dock, Some(DockPosition::Right));
            assert_eq!(user_layout.project_panel_dock, Some(DockSide::Right));
            assert_eq!(user_layout.outline_panel_dock, Some(DockSide::Left));
            assert_eq!(user_layout.git_panel_dock, Some(DockPosition::Left));

            // Even though defaults are now agent, the backfilled user settings
            // keep everything in the editor layout. The user's experience
            // hasn't changed.
            let layout = AgentSettings::get_layout(cx);
            let WindowLayout::Custom(user_layout) = layout else {
                panic!(
                    "expected Custom (editor values override agent defaults), got {:?}",
                    layout
                );
            };
            assert_eq!(user_layout.agent_dock, Some(DockPosition::Right));
            assert_eq!(user_layout.project_panel_dock, Some(DockSide::Right));
        });
    }
}
