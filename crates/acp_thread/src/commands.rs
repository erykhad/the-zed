use agent_client_protocol::{v1::schema as acp_v1, v2::schema as acp_v2};
use anyhow::{Result, bail};

pub fn from_v1(commands: Vec<acp_v1::AvailableCommand>) -> Result<Vec<acp_v2::AvailableCommand>> {
    commands
        .into_iter()
        .map(|command| {
            let input = command
                .input
                .map(|input| {
                    Ok(match input {
                        acp_v1::AvailableCommandInput::Unstructured(input) => {
                            acp_v2::AvailableCommandInput::Text(
                                acp_v2::TextCommandInput::new(input.hint).meta(input.meta),
                            )
                        }
                        _ => bail!("Unsupported legacy command input"),
                    })
                })
                .transpose()?;
            Ok(acp_v2::AvailableCommand::Command(
                acp_v2::Command::new(command.name, command.description)
                    .input(input)
                    .meta(command.meta),
            ))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn legacy_definitions_preserve_input_and_metadata() -> Result<()> {
        let commands = vec![
            acp_v1::AvailableCommand::new("/opaque.name", ""),
            acp_v1::AvailableCommand::new("empty", "").meta(acp_v1::Meta::new()),
            acp_v1::AvailableCommand::new("deploy", "Deploy code")
                .input(acp_v1::AvailableCommandInput::Unstructured(
                    acp_v1::UnstructuredCommandInput::new("").meta(acp_v1::Meta::from_iter([(
                        "input".into(),
                        json!([null, true]),
                    )])),
                ))
                .meta(acp_v1::Meta::from_iter([
                    ("command_category".into(), json!("mcp")),
                    ("command".into(), json!({"nested": [1, "value"]})),
                ])),
        ];
        assert_eq!(
            serde_json::to_value(from_v1(commands)?)?,
            json!([
                {"type": "command", "name": "/opaque.name", "description": ""},
                {"type": "command", "name": "empty", "description": "", "_meta": {}},
                {
                    "type": "command", "name": "deploy", "description": "Deploy code",
                    "input": {"type": "text", "hint": "", "_meta": {"input": [null, true]}},
                    "_meta": {"command_category": "mcp", "command": {"nested": [1, "value"]}}
                }
            ])
        );
        Ok(())
    }
}

/// Returns the name of the leading built-in (native-category) slash command —
/// e.g. `compact` for `/compact` or `/compact summarize the API work` — whether
/// or not the user typed any trailing text after it. Built-in commands ignore
/// trailing arguments, so the caller sends the bare command and queues any
/// remainder rather than discarding it. Commands from MCP servers and ACP
/// agents are excluded: their trailing text is a real argument the agent
/// consumes.
///
/// Native commands run a turn that produces its own thread entry, so the typed
/// command is never echoed as a user message.
pub fn leading_native_command(
    text: &str,
    available_commands: &[acp_v2::AvailableCommand],
) -> Option<String> {
    let rest = text.trim_start().strip_prefix('/')?;
    let name_end = rest.find(char::is_whitespace).unwrap_or(rest.len());
    let name = &rest[..name_end];
    let is_native = available_commands.iter().any(|command| {
        command.name() == name
            && crate::command_category_from_meta(command.meta())
                == Some(crate::CommandCategory::Native)
    });
    is_native.then(|| name.to_string())
}
