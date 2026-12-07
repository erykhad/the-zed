use edit_prediction_ui::{get_available_providers, set_completion_provider};
use gpui::{App, ScrollHandle, prelude::*};
use language::language_settings::AllLanguageSettings;

use settings::Settings as _;
use ui::{ContextMenu, DropdownMenu, DropdownStyle, prelude::*};
use workspace::AppState;

use crate::{
    SettingField, SettingItem, SettingsPageItem, SettingsWindow, USER,
    components::SettingsSectionHeader,
};

pub(crate) fn render_edit_prediction_setup_page(
    settings_window: &SettingsWindow,
    scroll_handle: &ScrollHandle,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let providers = [
        Some(render_provider_dropdown(window, cx)),
        render_github_copilot_provider(settings_window, window, cx)
            .map(IntoElement::into_any_element),
    ];

    div()
        .size_full()
        .child(
            v_flex()
                .id("ep-setup-page")
                .min_w_0()
                .size_full()
                .px_8()
                .pb_16()
                .overflow_y_scroll()
                .track_scroll(&scroll_handle)
                .children(providers.into_iter().flatten()),
        )
        .into_any_element()
}

fn render_provider_dropdown(window: &mut Window, cx: &mut App) -> AnyElement {
    let current_provider = AllLanguageSettings::get_global(cx)
        .edit_predictions
        .provider;
    let current_provider_name = current_provider.display_name().unwrap_or("No provider set");

    let menu = ContextMenu::build(window, cx, move |mut menu, _, cx| {
        let available_providers = get_available_providers(cx);
        let fs = <dyn fs::Fs>::global(cx);

        for provider in available_providers {
            let Some(name) = provider.display_name() else {
                continue;
            };
            let is_current = provider == current_provider;

            menu = menu.toggleable_entry(name, is_current, IconPosition::Start, None, {
                let fs = fs.clone();
                move |_, cx| {
                    set_completion_provider(fs.clone(), cx, provider);
                }
            });
        }
        menu
    });

    v_flex()
        .id("provider-selector")
        .min_w_0()
        .gap_1p5()
        .child(SettingsSectionHeader::new("Active Provider").no_padding(true))
        .child(
            h_flex()
                .pt_2p5()
                .w_full()
                .min_w_0()
                .justify_between()
                .child(
                    v_flex()
                        .w_full()
                        .min_w_0()
                        .max_w_1_2()
                        .child(Label::new("Provider"))
                        .child(
                            Label::new("Select which provider to use for edit predictions.")
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        ),
                )
                .child(
                    DropdownMenu::new("provider-dropdown", current_provider_name, menu)
                        .tab_index(0)
                        .style(DropdownStyle::Outlined)
                        .attach(gpui::Anchor::BottomRight),
                ),
        )
        .into_any_element()
}

fn copilot_settings() -> Box<[SettingsPageItem]> {
    Box::new([SettingsPageItem::SettingItem(SettingItem {
        title: "Prediction Debounce",
        description: "Delay in milliseconds before automatically requesting a prediction after typing stops. Set to 0 to request predictions immediately.",
        field: Box::new(SettingField {
            pick: |settings| {
                settings
                    .project
                    .all_languages
                    .edit_predictions
                    .as_ref()?
                    .copilot
                    .as_ref()?
                    .prediction_debounce
                    .as_ref()
            },
            write: |settings, value, _app: &App| {
                settings
                    .project
                    .all_languages
                    .edit_predictions
                    .get_or_insert_default()
                    .copilot
                    .get_or_insert_default()
                    .prediction_debounce = value;
            },
            json_path: Some("edit_predictions.copilot.prediction_debounce"),
        }),
        metadata: None,
        files: USER,
    })])
}

fn render_github_copilot_provider(
    settings_window: &SettingsWindow,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> Option<impl IntoElement> {
    let configuration_view = window.use_state(cx, |_, cx| {
        copilot_ui::ConfigurationView::new(
            move |cx| {
                let app_state = AppState::global(cx);
                copilot::GlobalCopilotAuth::try_get_or_init(app_state, cx)
                    .is_some_and(|copilot| copilot.0.read(cx).is_authenticated())
            },
            cx,
        )
    });

    let additional_fields = settings_window
        .render_sub_page_items_section(copilot_settings().iter().enumerate(), true, window, cx)
        .into_any_element();

    Some(
        v_flex()
            .id("github-copilot")
            .min_w_0()
            .pt_8()
            .gap_1p5()
            .child(
                SettingsSectionHeader::new("GitHub Copilot")
                    .icon(IconName::Copilot)
                    .no_padding(true),
            )
            .child(configuration_view)
            .child(div().px_neg_8().child(additional_fields)),
    )
}
