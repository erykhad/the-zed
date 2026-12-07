use std::path::PathBuf;
use std::sync::{Arc, LazyLock};

use anyhow::Result;
use collections::HashMap;
use fs::Fs;
use gpui::{
    App, AppContext as _, AsyncApp, Context, Entity, EntityId, Global, SharedString, Subscription,
    Task, WeakEntity,
};
use project::{Project, Worktree, trusted_worktrees::TrustedWorktrees};
use util::ResultExt as _;
use util::rel_path::RelPath;

use crate::{
    AGENTS_DIR_NAME, MAX_SKILL_FILE_SIZE, ProjectSkillGroup, SKILL_FILE_NAME, Skill, SkillIndex,
    SkillLoadError, SkillScopeId, SkillSource, global_skills_dir, load_remote_global_skills,
    load_skills_from_directory, parse_skill_frontmatter, project_skills_relative_path,
    watch_skills_dir,
};

impl SkillIndex {
    /// Keeps this project's skills in the index until the project is released.
    pub fn track_project(project: &Entity<Project>, fs: Arc<dyn Fs>, cx: &mut App) {
        let tracker = SkillIndexTracker::global(fs, cx);
        tracker.update(cx, |tracker, cx| {
            tracker.track_project(project, cx);
            tracker.ensure_global_skills_watch(cx);
        });
    }

    /// Reloads every tracked project's skills, for changes the watchers can't
    /// see, such as a new `~/.agents/skills` directory.
    pub fn refresh(cx: &mut App) {
        let Some(tracker) = cx.try_global::<GlobalSkillIndexTracker>() else {
            return;
        };
        let tracker = tracker.0.clone();
        tracker.update(cx, |tracker, cx| {
            tracker.ensure_global_skills_watch(cx);
            let project_ids = tracker.projects.keys().copied().collect::<Vec<_>>();
            for project_id in project_ids {
                tracker.refresh_project(project_id, cx);
            }
        });
    }
}

struct GlobalSkillIndexTracker(Entity<SkillIndexTracker>);

impl Global for GlobalSkillIndexTracker {}

struct SkillIndexTracker {
    fs: Arc<dyn Fs>,
    projects: HashMap<EntityId, TrackedProject>,
    global_skills_watch: GlobalSkillsWatch,
}

struct TrackedProject {
    project: WeakEntity<Project>,
    skill_groups: Vec<ProjectSkillGroup>,
    refresh_task: Task<()>,
    _subscriptions: Vec<Subscription>,
}

#[derive(Default)]
enum GlobalSkillsWatch {
    /// `~/.agents/skills` didn't exist when last checked, so a refresh checks again.
    #[default]
    Idle,
    Scanning,
    Watching,
}

static AGENTS_PREFIX: LazyLock<Option<Arc<RelPath>>> = LazyLock::new(|| {
    RelPath::from_unix_str(AGENTS_DIR_NAME)
        .ok()
        .map(|path| path.into_arc())
});

static SKILLS_PREFIX: LazyLock<Option<Arc<RelPath>>> = LazyLock::new(|| {
    RelPath::from_unix_str(project_skills_relative_path())
        .ok()
        .map(|path| path.into_arc())
});

impl SkillIndexTracker {
    fn global(fs: Arc<dyn Fs>, cx: &mut App) -> Entity<Self> {
        if let Some(tracker) = cx.try_global::<GlobalSkillIndexTracker>() {
            return tracker.0.clone();
        }
        let tracker = cx.new(|_| Self {
            fs,
            projects: HashMap::default(),
            global_skills_watch: GlobalSkillsWatch::default(),
        });
        cx.set_global(GlobalSkillIndexTracker(tracker.clone()));
        cx.default_global::<SkillIndex>();
        tracker
    }

    fn track_project(&mut self, project: &Entity<Project>, cx: &mut Context<Self>) {
        let project_id = project.entity_id();
        if self.projects.contains_key(&project_id) {
            return;
        }

        let mut subscriptions = vec![
            cx.subscribe(
                project,
                move |this, _project, event: &project::Event, cx| {
                    if project_event_changes_skills(event) {
                        this.refresh_project(project_id, cx);
                    }
                },
            ),
            cx.observe_release(project, move |this, _project, cx| {
                this.projects.remove(&project_id);
                cx.default_global::<SkillIndex>()
                    .remote_global_skills
                    .remove(&project_id);
                this.publish_project_skills(cx);
            }),
        ];
        // Project skills only load from trusted worktrees.
        if let Some(trusted_worktrees) = TrustedWorktrees::try_get_global(cx) {
            subscriptions.push(
                cx.subscribe(&trusted_worktrees, move |this, _, _event, cx| {
                    this.refresh_project(project_id, cx)
                }),
            );
        }

        self.projects.insert(
            project_id,
            TrackedProject {
                project: project.downgrade(),
                skill_groups: Vec::new(),
                refresh_task: Task::ready(()),
                _subscriptions: subscriptions,
            },
        );
        self.refresh_project(project_id, cx);
    }

    fn ensure_global_skills_watch(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.global_skills_watch, GlobalSkillsWatch::Idle) {
            return;
        }
        self.global_skills_watch = GlobalSkillsWatch::Scanning;
        let fs = self.fs.clone();
        cx.spawn(async move |this, cx| {
            let skills_dir = global_skills_dir();
            if !fs.is_dir(&skills_dir).await {
                this.update(cx, |this, _| {
                    this.global_skills_watch = GlobalSkillsWatch::Idle;
                })
                .log_err();
                return;
            }
            this.update(cx, |this, cx| {
                this.global_skills_watch = GlobalSkillsWatch::Watching;
                this.refresh_projects_with_local_global_skills(cx);
            })
            .log_err();
            let watched_root_removed = watch_skills_dir(fs, skills_dir, || {
                this.update(cx, |this, cx| {
                    this.refresh_projects_with_local_global_skills(cx)
                })
                .is_ok()
            })
            .await;
            if watched_root_removed {
                this.update(cx, |this, _| {
                    this.global_skills_watch = GlobalSkillsWatch::Idle;
                })
                .log_err();
            }
        })
        .detach();
    }

    fn refresh_projects_with_local_global_skills(&mut self, cx: &mut Context<Self>) {
        let project_ids = self
            .projects
            .iter()
            .filter(|(_, tracked)| {
                tracked
                    .project
                    .upgrade()
                    .is_some_and(|project| !project.read(cx).is_via_remote_server())
            })
            .map(|(project_id, _)| *project_id)
            .collect::<Vec<_>>();
        for project_id in project_ids {
            self.refresh_project(project_id, cx);
        }
    }

    fn refresh_project(&mut self, project_id: EntityId, cx: &mut Context<Self>) {
        let Some(tracked) = self.projects.get_mut(&project_id) else {
            return;
        };
        let Some(project) = tracked.project.upgrade() else {
            return;
        };
        let is_remote = project.read(cx).is_via_remote_server();
        let global_skills = if is_remote {
            load_remote_global_skills(&project, cx)
        } else {
            let fs = self.fs.clone();
            cx.background_spawn(async move {
                load_skills_from_directory(&fs, &global_skills_dir(), SkillSource::Global).await
            })
        };
        let project_skills = load_project_skills(&project, cx);
        tracked.refresh_task = cx.spawn(async move |this, cx| {
            let global_skills = successful_skills(global_skills.await);
            let skill_groups = project_skills.await;
            this.update(cx, |this, cx| {
                let Some(tracked) = this.projects.get_mut(&project_id) else {
                    return;
                };
                tracked.skill_groups = skill_groups;
                let index = cx.default_global::<SkillIndex>();
                if is_remote {
                    index.remote_global_skills.insert(project_id, global_skills);
                } else {
                    index.global_skills = global_skills;
                }
                this.publish_project_skills(cx);
            })
            .log_err();
        });
    }

    fn publish_project_skills(&self, cx: &mut App) {
        let project_skills = self
            .projects
            .values()
            .flat_map(|tracked| tracked.skill_groups.iter().cloned())
            .collect();
        cx.default_global::<SkillIndex>().project_skills = project_skills;
    }
}

fn project_event_changes_skills(event: &project::Event) -> bool {
    match event {
        // Only visible worktrees have project skills.
        project::Event::WorktreePathsChanged { .. } | project::Event::GlobalSkillsChanged => true,
        project::Event::WorktreeUpdatedEntries(_, entries) => entries.iter().any(|(path, _, _)| {
            AGENTS_PREFIX
                .as_ref()
                .is_some_and(|prefix| path.as_ref().starts_with(prefix))
        }),
        _ => false,
    }
}

fn successful_skills(results: Vec<Result<Skill, SkillLoadError>>) -> Vec<Skill> {
    results
        .into_iter()
        .filter_map(|result| {
            result
                .map_err(|error| log::warn!("failed to load skill: {error}"))
                .ok()
        })
        .collect()
}

struct ProjectSkillFile {
    relative_path: Arc<RelPath>,
    display_path: PathBuf,
    size: u64,
}

/// Loads the skills in each trusted visible worktree's `.agents/skills`. A
/// freshly cloned untrusted repository can carry hostile skills, so those stay
/// out until the user trusts the worktree.
fn load_project_skills(project: &Entity<Project>, cx: &mut App) -> Task<Vec<ProjectSkillGroup>> {
    let trusted_worktrees = TrustedWorktrees::try_get_global(cx);
    let worktree_store = project.read(cx).worktree_store();
    let visible_worktrees = project.read(cx).visible_worktrees(cx).collect::<Vec<_>>();
    let worktrees = visible_worktrees
        .into_iter()
        .filter_map(|worktree| {
            let worktree_id = worktree.read(cx).id();
            let is_trusted = trusted_worktrees.as_ref().is_none_or(|trusted_worktrees| {
                trusted_worktrees.update(cx, |trusted_worktrees, cx| {
                    trusted_worktrees.can_trust(&worktree_store, worktree_id, cx)
                })
            });
            if !is_trusted {
                return None;
            }
            let snapshot = worktree.read(cx);
            let root_name: Arc<str> = snapshot.root_name_str().into();
            let scan_complete = snapshot.as_local().map(|local| local.scan_complete());
            Some((worktree, worktree_id, root_name, scan_complete))
        })
        .collect::<Vec<_>>();

    let project = project.clone();
    cx.spawn(async move |cx| {
        let mut groups = Vec::new();
        for (worktree, worktree_id, worktree_root_name, scan_complete) in worktrees {
            if let Some(scan_complete) = scan_complete {
                scan_complete.await;
            }
            if let Err(error) = expand_project_skills_directories(&worktree, cx).await {
                log::warn!("failed to scan project skills: {error:#}");
                continue;
            }
            let skill_files = worktree.update(cx, |worktree, _| {
                project_skill_files_from_worktree(worktree)
            });
            let source = SkillSource::ProjectLocal {
                worktree_id: SkillScopeId(worktree_id.to_usize()),
                worktree_root_name: worktree_root_name.clone(),
            };

            let mut skills = Vec::new();
            for skill_file in skill_files {
                if skill_file.size > MAX_SKILL_FILE_SIZE as u64 {
                    log::warn!(
                        "{} exceeds the maximum skill file size of {}KB",
                        skill_file.display_path.display(),
                        MAX_SKILL_FILE_SIZE / 1024
                    );
                    continue;
                }
                let buffer = project
                    .update(cx, |project, cx| {
                        project.open_buffer((worktree_id, skill_file.relative_path.clone()), cx)
                    })
                    .await;
                let buffer = match buffer {
                    Ok(buffer) => buffer,
                    Err(error) => {
                        log::warn!(
                            "failed to read {}: {error:#}",
                            skill_file.display_path.display()
                        );
                        continue;
                    }
                };
                let content = buffer.read_with(cx, |buffer, _| buffer.text());
                match parse_skill_frontmatter(&skill_file.display_path, &content, source.clone()) {
                    Ok(skill) => skills.push(skill),
                    Err(error) => log::warn!(
                        "failed to load skill {}: {error:#}",
                        skill_file.display_path.display()
                    ),
                }
            }
            if !skills.is_empty() {
                groups.push(ProjectSkillGroup {
                    worktree_id: SkillScopeId(worktree_id.to_usize()),
                    worktree_root_name: SharedString::from(worktree_root_name),
                    skills,
                });
            }
        }
        groups
    })
}

async fn expand_worktree_directory(
    worktree: &Entity<Worktree>,
    path: &RelPath,
    cx: &mut AsyncApp,
) -> Result<()> {
    let expand_task = worktree.update(cx, |worktree, cx| {
        let entry_id = worktree
            .entry_for_path(path)
            .filter(|entry| entry.is_dir())
            .map(|entry| entry.id);
        entry_id.and_then(|entry_id| worktree.expand_entry(entry_id, cx))
    });
    if let Some(expand_task) = expand_task {
        expand_task.await?;
    }
    Ok(())
}

async fn expand_project_skills_directories(
    worktree: &Entity<Worktree>,
    cx: &mut AsyncApp,
) -> Result<()> {
    let (Some(agents_prefix), Some(skills_prefix)) =
        (AGENTS_PREFIX.as_ref(), SKILLS_PREFIX.as_ref())
    else {
        return Ok(());
    };
    expand_worktree_directory(worktree, agents_prefix, cx).await?;
    expand_worktree_directory(worktree, skills_prefix, cx).await?;

    let skill_dirs = worktree.update(cx, |worktree, _| {
        worktree
            .child_entries(skills_prefix)
            .filter(|entry| entry.is_dir())
            .map(|entry| entry.path.clone())
            .collect::<Vec<_>>()
    });
    for skill_dir in skill_dirs {
        expand_worktree_directory(worktree, &skill_dir, cx).await?;
    }
    Ok(())
}

fn project_skill_files_from_worktree(worktree: &Worktree) -> Vec<ProjectSkillFile> {
    let Some(skills_prefix) = SKILLS_PREFIX.as_ref() else {
        return Vec::new();
    };
    let Ok(skill_file_name) = RelPath::from_unix_str(SKILL_FILE_NAME) else {
        return Vec::new();
    };

    let mut skill_files = Vec::new();
    for skill_dir in worktree.child_entries(skills_prefix) {
        if !skill_dir.is_dir() {
            continue;
        }
        let relative_path = skill_dir.path.join(skill_file_name);
        let Some(skill_file) = worktree.entry_for_path(&relative_path) else {
            continue;
        };
        if !skill_file.is_file() || skill_file.is_fifo {
            continue;
        }
        skill_files.push(ProjectSkillFile {
            display_path: worktree.absolutize(&relative_path),
            relative_path: relative_path.into(),
            size: skill_file.size,
        });
    }
    skill_files.sort_by(|left, right| {
        left.relative_path
            .as_unix_str()
            .cmp(right.relative_path.as_unix_str())
    });
    skill_files
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::global_skills_dir;
    use fs::FakeFs;
    use gpui::TestAppContext;
    use serde_json::json;
    use settings::SettingsStore;
    use std::path::Path;
    use util::path;

    fn skill_dir(name: &str) -> serde_json::Value {
        json!({ "SKILL.md": format!("---\nname: {name}\ndescription: test skill\n---\n{name} body") })
    }

    fn init_test(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
        });
    }

    fn global_skill_names(cx: &mut TestAppContext) -> Vec<String> {
        cx.update(|cx| {
            cx.try_global::<SkillIndex>()
                .map(|index| {
                    index
                        .global_skills
                        .iter()
                        .map(|skill| skill.name.clone())
                        .collect()
                })
                .unwrap_or_default()
        })
    }

    fn project_skill_names(cx: &mut TestAppContext) -> Vec<(String, Vec<String>)> {
        cx.update(|cx| {
            cx.try_global::<SkillIndex>()
                .map(|index| {
                    index
                        .project_skills
                        .iter()
                        .map(|group| {
                            (
                                group.worktree_root_name.to_string(),
                                group
                                    .skills
                                    .iter()
                                    .map(|skill| skill.name.clone())
                                    .collect(),
                            )
                        })
                        .collect()
                })
                .unwrap_or_default()
        })
    }

    #[gpui::test]
    async fn test_tracked_project_lists_global_and_project_skills(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        let skills_dir = global_skills_dir();
        fs.insert_tree(skills_dir.join("global-skill"), skill_dir("global-skill"))
            .await;
        fs.insert_tree(
            path!("/project"),
            json!({ ".agents": { "skills": { "project-skill": skill_dir("project-skill") } } }),
        )
        .await;
        let project = Project::test(fs.clone(), [Path::new(path!("/project"))], cx).await;

        cx.update(|cx| SkillIndex::track_project(&project, fs.clone(), cx));
        cx.run_until_parked();

        assert_eq!(global_skill_names(cx), ["global-skill"]);
        assert_eq!(
            project_skill_names(cx),
            [("project".to_string(), vec!["project-skill".to_string()])]
        );

        fs.insert_tree(skills_dir.join("added-skill"), skill_dir("added-skill"))
            .await;
        fs.insert_tree(
            path!("/project/.agents/skills/added-project-skill"),
            skill_dir("added-project-skill"),
        )
        .await;
        cx.run_until_parked();

        assert_eq!(global_skill_names(cx), ["added-skill", "global-skill"]);
        assert_eq!(
            project_skill_names(cx),
            [(
                "project".to_string(),
                vec![
                    "added-project-skill".to_string(),
                    "project-skill".to_string()
                ]
            )]
        );

        let weak_project = project.downgrade();
        drop(project);
        cx.update(|_| {});
        cx.run_until_parked();
        weak_project.assert_released();
        assert_eq!(project_skill_names(cx), []);
    }

    #[gpui::test]
    async fn test_refresh_picks_up_a_new_global_skills_directory(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/project"), json!({})).await;
        let project = Project::test(fs.clone(), [Path::new(path!("/project"))], cx).await;

        cx.update(|cx| SkillIndex::track_project(&project, fs.clone(), cx));
        cx.run_until_parked();
        assert_eq!(global_skill_names(cx), Vec::<String>::new());

        // Like the skill creator writing the first global skill.
        fs.insert_tree(
            global_skills_dir().join("new-skill"),
            skill_dir("new-skill"),
        )
        .await;
        cx.update(SkillIndex::refresh);
        cx.run_until_parked();
        assert_eq!(global_skill_names(cx), ["new-skill"]);

        // The directory is watched from now on.
        fs.insert_tree(
            global_skills_dir().join("another-skill"),
            skill_dir("another-skill"),
        )
        .await;
        cx.run_until_parked();
        assert_eq!(global_skill_names(cx), ["another-skill", "new-skill"]);
    }
}
