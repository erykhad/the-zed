//! Permission prompts as a Paired Device sees them, and its answers applied to the Thread the
//! way the agent panel applies the user's.

use acp_thread::{
    AcpThread, PermissionOptions, PermissionRequest, PermissionRequestId, SelectedPermissionOutcome,
};
use agent_client_protocol::{v1::schema as acp, v2::schema as acp_v2};
use gpui::{App, Context};
use serde_json::json;

/// One option the device can pick, and what picking it does.
struct DeviceOption {
    option: acp::PermissionOption,
    answer: Answer,
}

enum Answer {
    /// Requests from Zed's agent and from v1 agents.
    Legacy(SelectedPermissionOutcome),
    /// Requests from v2 agents.
    Generic(acp_v2::PermissionOptionId),
}

/// The `session/request_permission` the device receives for one of the Thread's requests.
pub(crate) fn device_request(
    session_id: acp::SessionId,
    thread: &AcpThread,
    request: &PermissionRequest,
    cx: &App,
) -> Option<acp::RequestPermissionRequest> {
    let options = device_options(request)
        .into_iter()
        .map(|option| option.option)
        .collect::<Vec<_>>();
    if options.is_empty() {
        return None;
    }
    let request_id = request_id_string(request.id);
    let mut zed = json!({ "requestId": request_id });

    let tool_call = if let Some(tool_call_id) = request.legacy_tool_call_id() {
        let mut fields = acp::ToolCallUpdateFields::new();
        if let Some((_, call)) = thread.tool_call(tool_call_id) {
            fields = fields.title(call.label.read(cx).source().to_string());
        }
        acp::ToolCallUpdate::new(acp::ToolCallId::new(tool_call_id.0.clone()), fields)
    } else {
        let generic = request.generic_request()?;
        let tool_call_id = match &generic.subject {
            Some(acp_v2::RequestPermissionSubject::ToolCall(subject)) => {
                Some(subject.tool_call.tool_call_id.0.clone())
            }
            Some(acp_v2::RequestPermissionSubject::Command(subject)) => subject
                .tool_call_id
                .as_ref()
                .map(|tool_call_id| tool_call_id.0.clone()),
            _ => None,
        }
        // ACP v1 ties every permission request to a tool call, so a request about something
        // else gets an ID of its own.
        .unwrap_or_else(|| format!("permission-{request_id}").into());
        if let Some(description) = &generic.description {
            zed["description"] = json!(description);
        }
        acp::ToolCallUpdate::new(
            acp::ToolCallId::new(tool_call_id),
            acp::ToolCallUpdateFields::new().title(generic.title.clone()),
        )
    };

    let mut meta = acp::Meta::new();
    meta.insert("zed".into(), zed);
    Some(acp::RequestPermissionRequest::new(session_id, tool_call, options).meta(meta))
}

/// Answers the Thread's request with the option the device picked. Does nothing if the request
/// was already answered, since the first answer from any screen wins.
pub(crate) fn answer(
    thread: &mut AcpThread,
    request_id: PermissionRequestId,
    option_id: &acp::PermissionOptionId,
    cx: &mut Context<AcpThread>,
) {
    let Some(request) = thread.permission_request(request_id) else {
        return;
    };
    let Some(option) = device_options(request)
        .into_iter()
        .find(|option| &option.option.option_id == option_id)
    else {
        log::warn!("A Paired Device picked a permission option the Host didn't offer: {option_id}");
        return;
    };
    match option.answer {
        Answer::Legacy(outcome) => thread.authorize_permission_request(request_id, outcome, cx),
        Answer::Generic(option_id) => thread.select_permission_option(request_id, option_id, cx),
    }
}

pub(crate) fn request_id_string(request_id: PermissionRequestId) -> String {
    match serde_json::to_value(request_id) {
        Ok(serde_json::Value::String(request_id)) => request_id,
        Ok(other) => {
            log::error!("A permission request ID didn't serialize as a string: {other}");
            other.to_string()
        }
        Err(error) => {
            log::error!("Couldn't serialize a permission request ID: {error}");
            String::new()
        }
    }
}

fn device_options(request: &PermissionRequest) -> Vec<DeviceOption> {
    let mut options = Vec::new();
    if let Some(request) = request.generic_request() {
        for option in &request.options {
            push_option(
                &mut options,
                option,
                option.name.clone(),
                Answer::Generic(option.option_id.clone()),
            );
        }
        return options;
    }

    match request.legacy_options() {
        Some(PermissionOptions::Flat(flat)) => {
            for option in flat {
                push_option(
                    &mut options,
                    option,
                    option.name.clone(),
                    Answer::Legacy(SelectedPermissionOutcome::new(
                        option.option_id.clone(),
                        option.kind.clone(),
                    )),
                );
            }
        }
        Some(
            PermissionOptions::Dropdown(choices)
            | PermissionOptions::DropdownWithPatterns { choices, .. },
        ) => {
            // The panel's Allow and Deny buttons answer for the last choice, "Only this time",
            // unless the user picks another, and its "always allow" for the first. The device
            // gets those three; choosing command patterns needs the computer.
            if let Some(once) = choices.last() {
                push_option(
                    &mut options,
                    &once.allow,
                    "Allow once".into(),
                    Answer::Legacy(once.build_outcome(true)),
                );
            }
            if let Some(always) = choices.first()
                && always.allow.kind == acp_v2::PermissionOptionKind::AllowAlways
            {
                push_option(
                    &mut options,
                    &always.allow,
                    always.allow.name.clone(),
                    Answer::Legacy(always.build_outcome(true)),
                );
            }
            if let Some(once) = choices.last() {
                push_option(
                    &mut options,
                    &once.deny,
                    "Deny".into(),
                    Answer::Legacy(once.build_outcome(false)),
                );
            }
        }
        None => {}
    }
    options
}

fn push_option(
    options: &mut Vec<DeviceOption>,
    option: &acp_v2::PermissionOption,
    name: String,
    answer: Answer,
) {
    let kind = match option.kind {
        acp_v2::PermissionOptionKind::AllowOnce => acp::PermissionOptionKind::AllowOnce,
        acp_v2::PermissionOptionKind::AllowAlways => acp::PermissionOptionKind::AllowAlways,
        acp_v2::PermissionOptionKind::RejectOnce => acp::PermissionOptionKind::RejectOnce,
        acp_v2::PermissionOptionKind::RejectAlways => acp::PermissionOptionKind::RejectAlways,
        _ => return,
    };
    let option_id = acp::PermissionOptionId::new(option.option_id.0.clone());
    if options
        .iter()
        .any(|existing| existing.option.option_id == option_id)
    {
        return;
    }
    options.push(DeviceOption {
        option: acp::PermissionOption::new(option_id, name, kind),
        answer,
    });
}
