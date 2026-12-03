use agent_client_protocol::{v1::schema as acp_v1, v2::schema as acp_v2};
use anyhow::{Result, bail};
use gpui::Context;

use crate::{AcpThread, MessageQueue, Submission};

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

/// Removes a leading `/command_name` token from `text`, returning the trimmed
/// remainder. Falls back to the trimmed input if the prefix isn't present.
pub fn strip_leading_command(text: &str, command_name: &str) -> String {
    let trimmed = text.trim_start();
    trimmed
        .strip_prefix('/')
        .and_then(|rest| rest.strip_prefix(command_name))
        .map(|rest| rest.trim_start().to_string())
        .unwrap_or_else(|| trimmed.to_string())
}

impl AcpThread {
    /// Sends a message the user wrote, from any screen. A message that starts with a built-in
    /// command, such as `/compact do X`, runs the bare command without echoing it, and the rest
    /// of the message goes to the front of the queue, which sends it when the command's turn
    /// ends. Built-in commands ignore trailing text, so it would otherwise be lost.
    pub fn send_message(
        &mut self,
        mut content: Vec<acp_v2::ContentBlock>,
        cx: &mut Context<Self>,
    ) -> Submission {
        let command_name = match content.first() {
            Some(acp_v2::ContentBlock::Text(text)) => {
                leading_native_command(&text.text, self.available_commands())
            }
            _ => None,
        };
        let Some(command_name) = command_name else {
            return self.send(content, cx);
        };
        if let Some(acp_v2::ContentBlock::Text(text)) = content.first_mut() {
            text.text = strip_leading_command(&text.text, &command_name);
        }
        if matches!(
            content.first(),
            Some(acp_v2::ContentBlock::Text(text)) if text.text.trim().is_empty()
        ) {
            content.remove(0);
        }
        if !content.is_empty() {
            self.update_message_queue(cx, |queue: &mut MessageQueue| {
                queue.enqueue_next(content, Vec::new())
            });
        }
        let command =
            acp_v2::ContentBlock::Text(acp_v2::TextContent::new(format!("/{command_name}")));
        self.send_command(vec![command], cx)
    }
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

    fn native_command(name: &str) -> acp_v2::AvailableCommand {
        acp_v2::AvailableCommand::Command(acp_v2::Command::new(name, "").meta(
            crate::meta_with_command_category(crate::CommandCategory::Native),
        ))
    }

    fn mcp_command(name: &str) -> acp_v2::AvailableCommand {
        acp_v2::AvailableCommand::Command(acp_v2::Command::new(name, "").meta(
            crate::meta_with_command_category(crate::CommandCategory::Mcp),
        ))
    }

    #[test]
    fn test_leading_native_command_matches_bare_and_with_remainder() {
        let commands = [native_command("compact"), mcp_command("deploy")];

        // Native command with trailing text.
        assert_eq!(
            leading_native_command("/compact summarize the API work", &commands),
            Some("compact".to_string())
        );
        // Leading/trailing whitespace is tolerated.
        assert_eq!(
            leading_native_command("  /compact   do x  ", &commands),
            Some("compact".to_string())
        );

        // Bare native command (no remainder) is still recognized, so it runs as
        // a command turn (without echoing a user message) rather than being sent
        // to the model as a normal prompt.
        assert_eq!(
            leading_native_command("/compact", &commands),
            Some("compact".to_string())
        );
        assert_eq!(
            leading_native_command("/compact   ", &commands),
            Some("compact".to_string())
        );

        // MCP/ACP commands are not native: their trailing text is a real
        // argument the agent consumes, and they echo as normal user messages.
        assert_eq!(leading_native_command("/deploy prod", &commands), None);
        assert_eq!(leading_native_command("/deploy", &commands), None);

        // Unknown command, or not a slash command at all.
        assert_eq!(leading_native_command("/unknown foo", &commands), None);
        assert_eq!(leading_native_command("just a message", &commands), None);
    }

    #[test]
    fn test_strip_leading_command() {
        assert_eq!(strip_leading_command("/compact do x", "compact"), "do x");
        assert_eq!(
            strip_leading_command("  /compact  do x ", "compact"),
            "do x "
        );
        // No matching prefix: returns the trimmed input unchanged.
        assert_eq!(strip_leading_command("hello", "compact"), "hello");
    }
}
