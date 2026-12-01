use client::Client;
use codestral::{CodestralEditPredictionDelegate, load_codestral_api_key};
use collections::HashMap;
use copilot::CopilotEditPredictionDelegate;
use edit_prediction::{EditPredictionModel, ZedEditPredictionDelegate, fim};
use editor::{EditPredictionRequestTrigger, Editor};
use gpui::{AnyWindowHandle, App, AppContext as _, Context, WeakEntity};
use language::language_settings::{
    EditPredictionPromptFormat, EditPredictionProvider, all_language_settings,
};

use settings::SettingsStore;
use std::{cell::RefCell, rc::Rc, sync::Arc};
use ui::Window;

pub fn init(client: Arc<Client>, cx: &mut App) {
    edit_prediction::EditPredictionStore::global(cx);

    let editors: Rc<RefCell<HashMap<WeakEntity<Editor>, AnyWindowHandle>>> = Rc::default();
    cx.observe_new({
        let editors = editors.clone();
        let client = client.clone();
        move |editor: &mut Editor, window, cx: &mut Context<Editor>| {
            if !editor.mode().is_full() {
                return;
            }

            let Some(window) = window else {
                return;
            };

            let editor_handle = cx.entity().downgrade();
            cx.on_release({
                let editor_handle = editor_handle.clone();
                let editors = editors.clone();
                move |_, _| {
                    editors.borrow_mut().remove(&editor_handle);
                }
            })
            .detach();

            editors
                .borrow_mut()
                .insert(editor_handle, window.window_handle());
            let provider_config = edit_prediction_provider_config_for_settings(cx);
            assign_edit_prediction_provider(
                editor,
                provider_config,
                EditPredictionRequestTrigger::EditorCreated,
                &client,
                window,
                cx,
            );
        }
    })
    .detach();

    cx.on_action(clear_edit_prediction_store_edit_history);

    cx.observe_global::<SettingsStore>({
        let mut previous_config = edit_prediction_provider_config_for_settings(cx);
        move |cx| {
            let new_provider_config = edit_prediction_provider_config_for_settings(cx);

            if new_provider_config != previous_config {
                previous_config = new_provider_config;
                assign_edit_prediction_providers(
                    &editors,
                    new_provider_config,
                    EditPredictionRequestTrigger::ProviderChanged,
                    &client,
                    cx,
                );
            }
        }
    })
    .detach();
}

fn edit_prediction_provider_config_for_settings(cx: &App) -> Option<EditPredictionProviderConfig> {
    let settings = &all_language_settings(None, cx).edit_predictions;
    let provider = settings.provider;
    match provider {
        EditPredictionProvider::None => None,
        EditPredictionProvider::Copilot => Some(EditPredictionProviderConfig::Copilot),
        EditPredictionProvider::Codestral => Some(EditPredictionProviderConfig::Codestral),
        EditPredictionProvider::OpenAiCompatibleApi => {
            let custom_settings = settings.open_ai_compatible_api.as_ref()?;

            let mut format = custom_settings.prompt_format;
            if format == EditPredictionPromptFormat::Infer {
                if let Some(inferred_format) = fim::infer_prompt_format(&custom_settings.model) {
                    format = inferred_format;
                } else {
                    // todo: notify user that prompt format inference failed
                    return None;
                }
            }

            if format == EditPredictionPromptFormat::Sweep {
                Some(EditPredictionProviderConfig::Store(
                    EditPredictionModel::SweepPrompt,
                ))
            } else {
                Some(EditPredictionProviderConfig::Store(
                    EditPredictionModel::Fim { format },
                ))
            }
        }

        EditPredictionProvider::Mercury => Some(EditPredictionProviderConfig::Store(
            EditPredictionModel::Mercury,
        )),
    }
}

#[derive(Copy, Clone, PartialEq, Eq)]
enum EditPredictionProviderConfig {
    Copilot,
    Codestral,
    /// A provider served by the shared `EditPredictionStore`.
    Store(EditPredictionModel),
}

fn clear_edit_prediction_store_edit_history(_: &edit_prediction::ClearHistory, cx: &mut App) {
    if let Some(ep_store) = edit_prediction::EditPredictionStore::try_global(cx) {
        ep_store.update(cx, |ep_store, _| ep_store.clear_history());
    }
}

fn assign_edit_prediction_providers(
    editors: &Rc<RefCell<HashMap<WeakEntity<Editor>, AnyWindowHandle>>>,
    provider_config: Option<EditPredictionProviderConfig>,
    trigger: EditPredictionRequestTrigger,
    client: &Arc<Client>,
    cx: &mut App,
) {
    if provider_config == Some(EditPredictionProviderConfig::Codestral) {
        load_codestral_api_key(cx).detach();
    }
    for (editor, window) in editors.borrow().iter() {
        _ = window.update(cx, |_window, window, cx| {
            _ = editor.update(cx, |editor, cx| {
                assign_edit_prediction_provider(
                    editor,
                    provider_config,
                    trigger,
                    client,
                    window,
                    cx,
                );
            })
        });
    }
}

fn assign_edit_prediction_provider(
    editor: &mut Editor,
    provider_config: Option<EditPredictionProviderConfig>,
    trigger: EditPredictionRequestTrigger,
    client: &Arc<Client>,
    window: &mut Window,
    cx: &mut Context<Editor>,
) {
    // TODO: Do we really want to collect data only for singleton buffers?
    let singleton_buffer = editor.buffer().read(cx).as_singleton();

    match provider_config {
        None => {
            editor.set_edit_prediction_provider::<ZedEditPredictionDelegate>(
                None, trigger, window, cx,
            );
        }
        Some(EditPredictionProviderConfig::Copilot) => {
            let ep_store = edit_prediction::EditPredictionStore::global(cx);
            let Some(project) = editor.project().cloned() else {
                return;
            };
            let copilot =
                ep_store.update(cx, |this, cx| this.start_copilot_for_project(&project, cx));

            if let Some(copilot) = copilot {
                if let Some(buffer) = singleton_buffer {
                    copilot.update(cx, |copilot, cx| {
                        copilot.register_buffer(&buffer, cx);
                    });
                }
                let provider = cx.new(|_| CopilotEditPredictionDelegate::new(copilot));
                editor.set_edit_prediction_provider(Some(provider), trigger, window, cx);
            }
        }
        Some(EditPredictionProviderConfig::Codestral) => {
            let http_client = client.http_client();
            let provider = cx.new(|_| CodestralEditPredictionDelegate::new(http_client));
            editor.set_edit_prediction_provider(Some(provider), trigger, window, cx);
        }
        Some(EditPredictionProviderConfig::Store(model)) => {
            let ep_store = edit_prediction::EditPredictionStore::global(cx);

            if let Some(project) = editor.project() {
                ep_store.update(cx, |ep_store, cx| {
                    ep_store.set_edit_prediction_model(model);
                    if let Some(buffer) = &singleton_buffer {
                        ep_store.register_buffer(buffer, project, cx);
                    }
                });

                let provider = cx.new(|cx| ZedEditPredictionDelegate::new(project.clone(), cx));
                editor.set_edit_prediction_provider(Some(provider), trigger, window, cx);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{BorrowAppContext, TestAppContext};
    use settings::{EditPredictionPromptFormatContent, EditPredictionProvider, SettingsStore};
    use workspace::AppState;

    #[gpui::test]
    async fn test_sweep_prompt_format_routes_to_sweep_prompt_model(cx: &mut TestAppContext) {
        let app_state = cx.update(|cx| {
            let app_state = AppState::test(cx);
            client::init(&app_state.client, cx);
            language_model::init(cx);
            app_state
        });

        cx.update(|cx| {
            cx.update_global::<SettingsStore, _>(|store: &mut SettingsStore, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.project.all_languages.edit_predictions =
                        Some(settings::EditPredictionSettingsContent {
                            provider: Some(EditPredictionProvider::OpenAiCompatibleApi),
                            open_ai_compatible_api: Some(
                                settings::CustomEditPredictionProviderSettingsContent {
                                    api_url: Some(
                                        "http://localhost:8080/v1/completions".to_string(),
                                    ),
                                    model: Some("sweep-next-edit-1.5b".to_string()),
                                    prompt_format: Some(EditPredictionPromptFormatContent::Sweep),
                                    ..Default::default()
                                },
                            ),
                            ..Default::default()
                        });
                });
            });
        });

        let config = cx.update(|cx| edit_prediction_provider_config_for_settings(cx));
        assert!(
            matches!(
                config,
                Some(EditPredictionProviderConfig::Store(
                    EditPredictionModel::SweepPrompt,
                ))
            ),
            "expected self-hosted sweep prompt format to route to SweepPrompt"
        );

        drop(app_state);
    }

    #[gpui::test]
    async fn test_fim_format_is_inferred_from_model_name(cx: &mut TestAppContext) {
        let app_state = cx.update(|cx| {
            let app_state = AppState::test(cx);
            client::init(&app_state.client, cx);
            language_model::init(cx);
            app_state
        });

        cx.update(|cx| {
            cx.update_global::<SettingsStore, _>(|store: &mut SettingsStore, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.project.all_languages.edit_predictions =
                        Some(settings::EditPredictionSettingsContent {
                            provider: Some(EditPredictionProvider::OpenAiCompatibleApi),
                            open_ai_compatible_api: Some(
                                settings::CustomEditPredictionProviderSettingsContent {
                                    api_url: Some(
                                        "http://localhost:8080/v1/completions".to_string(),
                                    ),
                                    model: Some("qwen2.5-coder:3b".to_string()),
                                    prompt_format: Some(EditPredictionPromptFormatContent::Infer),
                                    ..Default::default()
                                },
                            ),
                            ..Default::default()
                        });
                });
            });
        });

        let config = cx.update(|cx| edit_prediction_provider_config_for_settings(cx));
        assert!(
            matches!(
                config,
                Some(EditPredictionProviderConfig::Store(
                    EditPredictionModel::Fim {
                        format: EditPredictionPromptFormat::Qwen,
                    }
                ))
            ),
            "expected qwen2.5-coder model to infer the Qwen FIM prompt format"
        );

        drop(app_state);
    }
}
