//! Translation between Margaret's provider-neutral `llm/*` protocol types and
//! the `llm` crate's chat types. Pure functions, unit-tested without a network.

use llm::FunctionCall;
use llm::ToolCall as LlmToolCall;
use llm::chat::{ChatMessage, FunctionTool, Tool};
use margaret_protocol::llm::{Message, Role, ToolCall, ToolDef};

/// Split protocol messages into the system prompt (joined) and the chat turns.
///
/// `margaret-llm` passes the system text to `LLMBuilder::system`; the `llm`
/// crate has no system *role* (only User/Assistant), so system messages are
/// pulled out here. Tool-call and tool-result turns map onto the crate's
/// `MessageType::ToolUse` / `MessageType::ToolResult`.
pub fn to_chat(messages: &[Message]) -> (Option<String>, Vec<ChatMessage>) {
    let mut system = String::new();
    let mut chat = Vec::new();

    for message in messages {
        match message.role {
            Role::System => {
                if !system.is_empty() {
                    system.push('\n');
                }
                system.push_str(&message.content);
            }
            Role::User => {
                chat.push(ChatMessage::user().content(message.content.clone()).build());
            }
            Role::Assistant if !message.tool_calls.is_empty() => {
                chat.push(
                    ChatMessage::assistant()
                        .tool_use(message.tool_calls.iter().map(to_llm_tool_call).collect())
                        .build(),
                );
            }
            Role::Assistant => {
                chat.push(
                    ChatMessage::assistant()
                        .content(message.content.clone())
                        .build(),
                );
            }
            Role::Tool => {
                // The crate keys tool results by call id and ignores the role;
                // the result text rides in the `arguments` field.
                let id = message.tool_call_id.clone().unwrap_or_default();
                chat.push(
                    ChatMessage::user()
                        .tool_result(vec![LlmToolCall {
                            id,
                            call_type: "function".to_string(),
                            function: FunctionCall {
                                name: String::new(),
                                arguments: message.content.clone(),
                            },
                        }])
                        .build(),
                );
            }
        }
    }

    let system = (!system.is_empty()).then_some(system);
    (system, chat)
}

/// Convert one protocol tool call into the `llm` crate's representation.
fn to_llm_tool_call(call: &ToolCall) -> LlmToolCall {
    LlmToolCall {
        id: call.id.clone(),
        call_type: "function".to_string(),
        function: FunctionCall {
            name: call.name.clone(),
            arguments: call.arguments.clone(),
        },
    }
}

/// Convert advertised tool definitions into the `llm` crate's `Tool` list.
pub fn to_tools(defs: &[ToolDef]) -> Vec<Tool> {
    defs.iter()
        .map(|def| Tool {
            tool_type: "function".to_string(),
            function: FunctionTool {
                name: def.name.clone(),
                description: def.description.clone(),
                parameters: def.input_schema.clone(),
            },
            cache_control: None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use llm::chat::{ChatRole, MessageType};
    use serde_json::json;

    #[test]
    fn system_messages_are_extracted_and_joined() {
        let messages = vec![
            Message {
                role: Role::System,
                content: "be terse".to_string(),
                tool_calls: vec![],
                tool_call_id: None,
            },
            Message {
                role: Role::User,
                content: "hi".to_string(),
                tool_calls: vec![],
                tool_call_id: None,
            },
        ];
        let (system, chat) = to_chat(&messages);
        assert_eq!(system.as_deref(), Some("be terse"));
        assert_eq!(chat.len(), 1);
        assert_eq!(chat[0].role, ChatRole::User);
    }

    #[test]
    fn assistant_tool_call_maps_to_tool_use() {
        let messages = vec![Message {
            role: Role::Assistant,
            content: String::new(),
            tool_calls: vec![ToolCall {
                id: "call_1".to_string(),
                name: "read_file".to_string(),
                arguments: r#"{"path":"x"}"#.to_string(),
            }],
            tool_call_id: None,
        }];
        let (_, chat) = to_chat(&messages);
        match &chat[0].message_type {
            MessageType::ToolUse(calls) => {
                assert_eq!(calls[0].id, "call_1");
                assert_eq!(calls[0].function.name, "read_file");
            }
            other => panic!("expected ToolUse, got {other:?}"),
        }
    }

    #[test]
    fn tool_result_maps_to_tool_result_with_id() {
        let messages = vec![Message {
            role: Role::Tool,
            content: "file contents".to_string(),
            tool_calls: vec![],
            tool_call_id: Some("call_1".to_string()),
        }];
        let (_, chat) = to_chat(&messages);
        match &chat[0].message_type {
            MessageType::ToolResult(results) => {
                assert_eq!(results[0].id, "call_1");
                assert_eq!(results[0].function.arguments, "file contents");
            }
            other => panic!("expected ToolResult, got {other:?}"),
        }
    }

    #[test]
    fn tool_defs_carry_their_schema() {
        let defs = vec![ToolDef {
            name: "read_file".to_string(),
            description: "read a file".to_string(),
            input_schema: json!({"type": "object"}),
        }];
        let tools = to_tools(&defs);
        assert_eq!(tools[0].function.name, "read_file");
        assert_eq!(tools[0].function.parameters, json!({"type": "object"}));
    }
}
