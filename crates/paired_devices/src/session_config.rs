//! A Thread's model and mode, offered to Paired Devices as ACP session configuration options.
//!
//! Agents that report configuration options have them passed through. For the others, the
//! Host builds a `mode` option from the agent's modes and a `model` option from its models,
//! the same choices the agent panel offers.

use acp_thread::{AcpThread, AgentModelId, AgentModelInfo, AgentModelList};
use agent_client_protocol::{
    Error as RpcError, ErrorCode, v1::schema as acp, v2::schema as acp_v2,
};
use anyhow::{Result, anyhow};
use gpui::{App, Entity, Task};
use util::ResultExt as _;

pub(crate) const MODE_OPTION_ID: &str = "mode";
pub(crate) const MODEL_OPTION_ID: &str = "model";

/// The options a device can set on `thread`, with their current values.
pub(crate) fn config_options(
    thread: &Entity<AcpThread>,
    cx: &mut App,
) -> Task<Vec<acp::SessionConfigOption>> {
    let thread = thread.read(cx);
    let connection = thread.connection().clone();
    let session_id = thread.session_id().clone();

    if let Some(options) = connection.session_config_options(&session_id, cx) {
        let options = options
            .config_options()
            .into_iter()
            .filter_map(|option| option_to_v1(option).log_err())
            .collect();
        return Task::ready(options);
    }

    let mode = connection.session_modes(&session_id, cx).map(|modes| {
        acp::SessionConfigOption::select(
            MODE_OPTION_ID,
            "Mode",
            modes.current_mode().0.to_string(),
            modes
                .all_modes()
                .into_iter()
                .map(select_option_to_v1)
                .collect::<Vec<_>>(),
        )
        .category(acp::SessionConfigOptionCategory::Mode)
    });
    let Some(model_selector) = connection.model_selector(&session_id) else {
        return Task::ready(mode.into_iter().collect());
    };
    let models = model_selector.list_models(cx);
    let selected = model_selector.selected_model(cx);
    cx.spawn(async move |_| {
        let mut options = mode.into_iter().collect::<Vec<_>>();
        if let (Some(models), Some(selected)) = (models.await.log_err(), selected.await.log_err()) {
            options.push(model_option(models, &selected));
        }
        options
    })
}

/// Sets one of [`config_options`] and returns them all again.
pub(crate) fn set_config_option(
    thread: &Entity<AcpThread>,
    config_id: &acp::SessionConfigId,
    value: acp::SessionConfigOptionValue,
    cx: &mut App,
) -> Task<Result<Vec<acp::SessionConfigOption>, RpcError>> {
    let thread_ref = thread.read(cx);
    let connection = thread_ref.connection().clone();
    let session_id = thread_ref.session_id().clone();

    let set = if let Some(options) = connection.session_config_options(&session_id, cx) {
        let value = match value {
            acp::SessionConfigOptionValue::ValueId { value } => {
                acp_v2::SessionConfigOptionValue::id(value.0.to_string())
            }
            acp::SessionConfigOptionValue::Boolean { value } => {
                acp_v2::SessionConfigOptionValue::boolean(value)
            }
            _ => return Task::ready(Err(invalid_value())),
        };
        let set = options.set_config_option(
            acp_v2::SessionConfigId::new(config_id.0.to_string()),
            value,
            cx,
        );
        cx.spawn(async move |_| set.await.map(drop))
    } else {
        let Some(value) = value.as_value_id() else {
            return Task::ready(Err(invalid_value()));
        };
        match config_id.0.as_ref() {
            MODE_OPTION_ID => match connection.session_modes(&session_id, cx) {
                Some(modes) => {
                    modes.set_mode(acp_v2::SessionConfigValueId::new(value.0.to_string()), cx)
                }
                None => return Task::ready(Err(unknown_option(config_id))),
            },
            MODEL_OPTION_ID => match connection.model_selector(&session_id) {
                Some(model_selector) => {
                    model_selector.select_model(AgentModelId::new(value.0.to_string()), cx)
                }
                None => return Task::ready(Err(unknown_option(config_id))),
            },
            _ => return Task::ready(Err(unknown_option(config_id))),
        }
    };

    let thread = thread.clone();
    cx.spawn(async move |cx| {
        set.await.map_err(|error| {
            RpcError::new(
                ErrorCode::INTERNAL_ERROR,
                format!("The agent didn't change the option: {error:#}"),
            )
        })?;
        let options = cx.update(|cx| config_options(&thread, cx));
        Ok(options.await)
    })
}

fn invalid_value() -> RpcError {
    RpcError::invalid_params().data("this kind of value isn't supported")
}

fn unknown_option(config_id: &acp::SessionConfigId) -> RpcError {
    RpcError::invalid_params().data(format!("this Thread has no option {:?}", config_id.0))
}

fn model_option(models: AgentModelList, selected: &AgentModelInfo) -> acp::SessionConfigOption {
    let model_choice = |model: AgentModelInfo| {
        acp::SessionConfigSelectOption::new(model.id.to_string(), model.name.to_string())
            .description(model.description.map(|description| description.to_string()))
    };
    let options = match models {
        AgentModelList::Flat(models) => acp::SessionConfigSelectOptions::Ungrouped(
            models.into_iter().map(model_choice).collect(),
        ),
        AgentModelList::Grouped(groups) => acp::SessionConfigSelectOptions::Grouped(
            groups
                .into_iter()
                .map(|(group, models)| {
                    acp::SessionConfigSelectGroup::new(
                        group.0.to_string(),
                        group.0.to_string(),
                        models.into_iter().map(model_choice).collect(),
                    )
                })
                .collect(),
        ),
    };
    acp::SessionConfigOption::select(MODEL_OPTION_ID, "Model", selected.id.to_string(), options)
        .category(acp::SessionConfigOptionCategory::Model)
}

fn option_to_v1(option: acp_v2::SessionConfigOption) -> Result<acp::SessionConfigOption> {
    let kind = match option.kind {
        acp_v2::SessionConfigKind::Select(select) => {
            let options = match select.options {
                acp_v2::SessionConfigSelectOptions::Ungrouped(options) => {
                    acp::SessionConfigSelectOptions::Ungrouped(
                        options.into_iter().map(select_option_to_v1).collect(),
                    )
                }
                acp_v2::SessionConfigSelectOptions::Grouped(groups) => {
                    acp::SessionConfigSelectOptions::Grouped(
                        groups
                            .into_iter()
                            .map(|group| {
                                acp::SessionConfigSelectGroup::new(
                                    group.group_id.0.to_string(),
                                    group.name,
                                    group.options.into_iter().map(select_option_to_v1).collect(),
                                )
                                .meta(group.meta)
                            })
                            .collect(),
                    )
                }
                _ => return Err(anyhow!("unsupported configuration choices")),
            };
            acp::SessionConfigKind::Select(acp::SessionConfigSelect::new(
                select.current_value.0.to_string(),
                options,
            ))
        }
        acp_v2::SessionConfigKind::Boolean(boolean) => {
            acp::SessionConfigKind::Boolean(acp::SessionConfigBoolean::new(boolean.current_value))
        }
        _ => return Err(anyhow!("unsupported configuration option")),
    };
    let category = option.category.map(|category| match category {
        acp_v2::SessionConfigOptionCategory::Mode => acp::SessionConfigOptionCategory::Mode,
        acp_v2::SessionConfigOptionCategory::Model => acp::SessionConfigOptionCategory::Model,
        acp_v2::SessionConfigOptionCategory::ModelConfig => {
            acp::SessionConfigOptionCategory::ModelConfig
        }
        acp_v2::SessionConfigOptionCategory::Speed => acp::SessionConfigOptionCategory::Speed,
        acp_v2::SessionConfigOptionCategory::ThoughtLevel => {
            acp::SessionConfigOptionCategory::ThoughtLevel
        }
        acp_v2::SessionConfigOptionCategory::Other(category) => {
            acp::SessionConfigOptionCategory::Other(category)
        }
        _ => acp::SessionConfigOptionCategory::Other("_unknown".into()),
    });
    Ok(
        acp::SessionConfigOption::new(option.config_id.0.to_string(), option.name, kind)
            .description(option.description)
            .category(category)
            .meta(option.meta),
    )
}

fn select_option_to_v1(
    option: acp_v2::SessionConfigSelectOption,
) -> acp::SessionConfigSelectOption {
    acp::SessionConfigSelectOption::new(option.value.0.to_string(), option.name)
        .description(option.description)
        .meta(option.meta)
}
