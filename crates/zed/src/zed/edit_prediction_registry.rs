use collections::HashMap;
use copilot::CopilotEditPredictionDelegate;
use editor::{EditPredictionRequestTrigger, Editor};
use gpui::{AnyWindowHandle, App, AppContext as _, Context, WeakEntity};
use language::language_settings::{EditPredictionProvider, all_language_settings};

use settings::SettingsStore;
use std::{cell::RefCell, rc::Rc};
use ui::Window;

pub fn init(cx: &mut App) {
    edit_prediction::EditPredictionStore::global(cx);

    let editors: Rc<RefCell<HashMap<WeakEntity<Editor>, AnyWindowHandle>>> = Rc::default();
    cx.observe_new({
        let editors = editors.clone();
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
            let provider = edit_prediction_provider_for_settings(cx);
            assign_edit_prediction_provider(
                editor,
                provider,
                EditPredictionRequestTrigger::EditorCreated,
                window,
                cx,
            );
        }
    })
    .detach();

    cx.observe_global::<SettingsStore>({
        let mut previous_provider = edit_prediction_provider_for_settings(cx);
        move |cx| {
            let new_provider = edit_prediction_provider_for_settings(cx);

            if new_provider != previous_provider {
                previous_provider = new_provider;
                assign_edit_prediction_providers(
                    &editors,
                    new_provider,
                    EditPredictionRequestTrigger::ProviderChanged,
                    cx,
                );
            }
        }
    })
    .detach();
}

fn edit_prediction_provider_for_settings(cx: &App) -> EditPredictionProvider {
    all_language_settings(None, cx).edit_predictions.provider
}

fn assign_edit_prediction_providers(
    editors: &Rc<RefCell<HashMap<WeakEntity<Editor>, AnyWindowHandle>>>,
    provider: EditPredictionProvider,
    trigger: EditPredictionRequestTrigger,
    cx: &mut App,
) {
    for (editor, window) in editors.borrow().iter() {
        _ = window.update(cx, |_window, window, cx| {
            _ = editor.update(cx, |editor, cx| {
                assign_edit_prediction_provider(editor, provider, trigger, window, cx);
            })
        });
    }
}

fn assign_edit_prediction_provider(
    editor: &mut Editor,
    provider: EditPredictionProvider,
    trigger: EditPredictionRequestTrigger,
    window: &mut Window,
    cx: &mut Context<Editor>,
) {
    // TODO: Do we really want to collect data only for singleton buffers?
    let singleton_buffer = editor.buffer().read(cx).as_singleton();

    match provider {
        EditPredictionProvider::None => {
            editor.set_edit_prediction_provider::<CopilotEditPredictionDelegate>(
                None, trigger, window, cx,
            );
        }
        EditPredictionProvider::Copilot => {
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
    }
}
