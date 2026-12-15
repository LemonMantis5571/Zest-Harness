//! Translation between Zest's wire history and Rig's typed message model.
//!
//! Zest keeps conversation history in [`crate::anthropic::types::Message`],
//! which is Anthropic-*shaped* but is really this crate's internal normalized
//! form: every provider translates out of it. Rig models the same conversation
//! as a typed enum. This module is the seam.
//!
//! # Why the tool-call identifiers are provider ids
//!
//! Rig gives a call one identity, [`CallId`]: the id the provider issued, or a
//! local handle Rig minted when the provider issued none. Only a provider id
//! may travel back upstream. Zest's ids always come from a real provider round
//! trip, so they convert to [`CallId::Provider`]: the wire still sees the id the
//! provider minted. A minted handle would put a synthetic id on the wire and
//! the API would reject the `tool_result` as answering a call that does not
//! exist.
//!
//! # Where provider data rides
//!
//! Rig keeps signatures, redacted payloads and encrypted reasoning in a block's
//! provider item ([`AssistantContent::native_item`]) rather than in typed
//! fields. A Zest reasoning block is kept whole as that item, so it comes back
//! out of [`from_rig_content`] exactly as it went in.
//!
//! # What this module refuses to do
//!
//! It does not invent content. A block whose shape does not round-trip is
//! reported through [`ConvertError`] rather than dropped, because a silently
//! dropped block is the failure this seam exists to prevent: on Anthropic,
//! altering the middle of a history invalidates every later thinking block, and
//! the resulting 400 arrives turns later with nothing pointing back here.

use std::collections::HashMap;

use base64::Engine;
use rig_core::completion::message::{
    AssistantContent, AssistantMessage, CallId, DocumentSourceKind, Image, ImageMediaType,
    Message as RigMessage, ProviderCallId, Reasoning, Text, ToolCall, ToolFunction, ToolName,
    ToolResult, ToolResultContent, UserContent,
};
use serde_json::Value;

use crate::anthropic::types::{Message, ToolDef};
use crate::provider::SystemPrompt;

/// The name a tool result carries when no call in the same history names its
/// tool. Rig requires a name on every result, Zest's `tool_result` blocks do
/// not record one, and Rig drops a result that answers no call before the
/// request is encoded, so this name never reaches a provider.
const UNPAIRED_RESULT_NAME: &str = "unknown_tool";

/// A block that cannot be represented in Rig's model without losing something.
///
/// Carries the block type so a failure names what was unrepresentable rather
/// than only that something was.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConvertError {
    pub block_type: String,
    pub reason: String,
}

impl ConvertError {
    fn new(block_type: impl Into<String>, reason: impl Into<String>) -> Self {
        Self {
            block_type: block_type.into(),
            reason: reason.into(),
        }
    }
}

impl std::fmt::Display for ConvertError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "cannot convert `{}` block: {}",
            self.block_type, self.reason
        )
    }
}

impl std::error::Error for ConvertError {}

/// Split a Zest history into Rig's preamble plus chat history.
///
/// System content is returned separately rather than as a leading
/// [`RigMessage::System`]: the providers Zest targets hoist system content to a
/// single instruction field anyway, and keeping it out of `chat_history` means
/// the caller decides where it lands.
///
/// Messages that convert to zero blocks are dropped. Rig rejects an empty
/// content vector at the request boundary, and an empty message is not
/// information a provider can act on. Every drop is a message that carried
/// nothing convertible, never a message that carried something unrepresentable:
/// that case is an error instead.
///
/// A tool result takes the name of the call it answers, which Rig requires and
/// Zest's `tool_result` block does not repeat.
pub fn to_rig_history(
    system: Option<&SystemPrompt>,
    messages: &[Message],
) -> Result<(Option<String>, Vec<RigMessage>), ConvertError> {
    let mut instructions = system.map(SystemPrompt::text).unwrap_or_default();
    let mut history = Vec::with_capacity(messages.len());
    let mut names: HashMap<String, ToolName> = HashMap::new();

    for message in messages {
        match message.role.as_str() {
            "system" => {
                let text = text_of(&message.content);
                if !text.is_empty() {
                    if !instructions.is_empty() {
                        instructions.push_str("\n\n");
                    }
                    instructions.push_str(&text);
                }
            }
            "assistant" => {
                let content = assistant_content(&message.content)?;
                for block in &content {
                    if let AssistantContent::ToolCall(call) = block {
                        names.insert(call.id.wire().into_owned(), call.function.name.clone());
                    }
                }
                if !content.is_empty() {
                    history.push(RigMessage::Assistant(AssistantMessage::new(content)));
                }
            }
            // Anything not assistant or system is a user turn. Zest only ever
            // writes "user" here, and treating an unknown role as user is the
            // safe direction: it keeps the content in the conversation instead
            // of silently deleting a turn.
            _ => {
                let content = user_content(&message.content, &names)?;
                if !content.is_empty() {
                    history.push(RigMessage::User { content });
                }
            }
        }
    }

    let instructions = (!instructions.is_empty()).then_some(instructions);
    Ok((instructions, history))
}

fn assistant_content(blocks: &[Value]) -> Result<Vec<AssistantContent>, ConvertError> {
    let mut out = Vec::with_capacity(blocks.len());
    for block in blocks {
        let kind = block_type(block);
        match kind {
            "text" => {
                let text = block.get("text").and_then(Value::as_str).unwrap_or("");
                // An empty text block carries nothing and rig rejects empty
                // content, so it is skipped rather than emitted.
                if !text.is_empty() {
                    out.push(AssistantContent::Text(Text::new(text)));
                }
            }
            "thinking" => out.push(reasoning(block)),
            // The redacted payload has no typed field in Rig; it rides in the
            // block's provider item, which is the block itself.
            "redacted_thinking" => out.push(
                AssistantContent::Reasoning(Reasoning {
                    redacted: true,
                    ..Reasoning::default()
                })
                .with_native(block.clone()),
            ),
            // Written by `from_rig_content` for an OpenAI Responses encrypted
            // reasoning item. It exists only so that payload survives a round
            // trip through Zest's history, so it has to be read back here.
            "reasoning_encrypted" => {
                out.push(AssistantContent::Reasoning(Reasoning::new("")).with_native(block.clone()))
            }
            "tool_use" => out.push(AssistantContent::ToolCall(tool_call(block)?)),
            // Anthropic's marker for where a refusal fallback took over. It
            // carries no content, so a chat moved to another provider drops it.
            "fallback" => {}
            other => {
                return Err(ConvertError::new(
                    other,
                    "rig's AssistantContent has no variant for this block and no \
                     passthrough, so converting would drop it",
                ))
            }
        }
    }
    Ok(out)
}

fn user_content(
    blocks: &[Value],
    names: &HashMap<String, ToolName>,
) -> Result<Vec<UserContent>, ConvertError> {
    let mut out = Vec::with_capacity(blocks.len());
    for block in blocks {
        match block_type(block) {
            "text" => {
                let text = block.get("text").and_then(Value::as_str).unwrap_or("");
                if !text.is_empty() {
                    out.push(UserContent::Text(Text::new(text)));
                }
            }
            "image" => out.push(UserContent::Image(user_image(block)?)),
            "tool_result" => {
                let mut result = tool_result(block)?;
                if let Some(name) = names.get(result.call.wire().as_ref()) {
                    result.name = name.clone();
                }
                out.push(UserContent::ToolResult(result));
            }
            other => {
                return Err(ConvertError::new(
                    other,
                    "unsupported user block; documents need an explicit \
                     mapping before this provider can carry them",
                ))
            }
        }
    }
    Ok(out)
}

fn user_image(block: &Value) -> Result<Image, ConvertError> {
    let source = block
        .get("source")
        .and_then(Value::as_object)
        .ok_or_else(|| ConvertError::new("image", "user image source must be an object"))?;
    if source.get("type").and_then(Value::as_str) != Some("base64") {
        return Err(ConvertError::new(
            "image",
            "unsupported user image source; only base64 is supported",
        ));
    }
    let media_type = match source.get("media_type").and_then(Value::as_str) {
        Some("image/png") => ImageMediaType::PNG,
        Some("image/jpeg" | "image/jpg") => ImageMediaType::JPEG,
        Some("image/gif") => ImageMediaType::GIF,
        Some("image/webp") => ImageMediaType::WEBP,
        _ => {
            return Err(ConvertError::new(
                "image",
                "unsupported user image media type; expected png, jpeg, gif, or webp",
            ))
        }
    };
    let data = source
        .get("data")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            ConvertError::new("image", "base64 image data must be a non-empty string")
        })?;
    base64::engine::general_purpose::STANDARD
        .decode(data)
        .map_err(|_| ConvertError::new("image", "user image data is invalid base64"))?;
    Ok(Image {
        data: DocumentSourceKind::Base64(data.to_string()),
        media_type: Some(media_type),
        detail: None,
        native: None,
    })
}

/// A thinking block, with its signature preserved.
///
/// The signature is what the provider validates on replay, so the whole block
/// rides as the reasoning's provider item rather than being reduced to prose.
/// A block whose `thinking` text is empty is still emitted: on models where
/// `display` is `"omitted"` the text is empty by design and only the signature
/// is meaningful, and dropping the block there would remove it from the middle
/// of the history.
fn reasoning(block: &Value) -> AssistantContent {
    let text = block
        .get("thinking")
        .and_then(Value::as_str)
        .unwrap_or_default();
    AssistantContent::Reasoning(Reasoning::new(text)).with_native(block.clone())
}

fn tool_call(block: &Value) -> Result<ToolCall, ConvertError> {
    let id = block.get("id").and_then(Value::as_str).unwrap_or_default();
    let name = block
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let arguments = block.get("input").cloned().unwrap_or(Value::Null);

    // `ProviderCallId::new` rejects an empty string. An id-less tool call cannot
    // be answered, so this is a real error rather than something to paper over
    // with a minted handle that no `tool_result` will ever match.
    let call = ProviderCallId::new(id).ok_or_else(|| {
        ConvertError::new(
            "tool_use",
            "tool call has no id, so no result can answer it",
        )
    })?;
    // Rig names every call; a nameless one names no tool to run.
    let name =
        ToolName::new(name).map_err(|_| ConvertError::new("tool_use", "tool call has no name"))?;

    Ok(ToolCall::new(
        CallId::Provider(call),
        ToolFunction::new(name, arguments),
    ))
}

/// A `tool_result` block as Rig's tool result.
///
/// The result is named [`UNPAIRED_RESULT_NAME`]; [`to_rig_history`] gives it the
/// name of the call it answers.
pub(super) fn tool_result(block: &Value) -> Result<ToolResult, ConvertError> {
    let id = block
        .get("tool_use_id")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let call = ProviderCallId::new(id).ok_or_else(|| {
        ConvertError::new(
            "tool_result",
            "tool result has no tool_use_id, so it answers nothing",
        )
    })?;

    let content = match block.get("content") {
        Some(Value::String(body)) => vec![ToolResultContent::Text(Text::new(body.clone()))],
        Some(Value::Array(blocks)) => blocks
            .iter()
            .map(|block| match block_type(block) {
                "text" => block
                    .get("text")
                    .and_then(Value::as_str)
                    .map(|text| ToolResultContent::Text(Text::new(text)))
                    .ok_or_else(|| {
                        ConvertError::new(
                            "tool_result",
                            "nested text must have a string text field",
                        )
                    }),
                "image" => tool_result_image(block).map(ToolResultContent::Image),
                other => Err(ConvertError::new(
                    "tool_result",
                    format!("unsupported nested content block `{other}`"),
                )),
            })
            .collect::<Result<Vec<_>, _>>()?,
        None => vec![ToolResultContent::Text(Text::new(""))],
        Some(_) => {
            return Err(ConvertError::new(
                "tool_result",
                "content must be a string or an array of text and image blocks",
            ));
        }
    };

    Ok(ToolResult {
        call: CallId::Provider(call),
        name: ToolName::new(UNPAIRED_RESULT_NAME).expect("the placeholder name is not empty"),
        content,
        is_error: block.get("is_error").and_then(Value::as_bool) == Some(true),
    })
}

fn tool_result_image(block: &Value) -> Result<Image, ConvertError> {
    let source = block
        .get("source")
        .and_then(Value::as_object)
        .ok_or_else(|| ConvertError::new("image", "tool-result image source must be an object"))?;
    if source.get("type").and_then(Value::as_str) != Some("base64") {
        return Err(ConvertError::new(
            "image",
            "unsupported tool-result image source; only base64 is supported",
        ));
    }
    if source.get("media_type").and_then(Value::as_str) != Some("image/png") {
        return Err(ConvertError::new(
            "image",
            "unsupported tool-result image media type; only image/png is supported",
        ));
    }
    let data = source
        .get("data")
        .and_then(Value::as_str)
        .ok_or_else(|| ConvertError::new("image", "base64 image data must be a string"))?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data)
        .map_err(|_| ConvertError::new("image", "tool-result image data is invalid base64"))?;
    if bytes.len() < 24 || !bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Err(ConvertError::new(
            "image",
            "tool-result image data is not a PNG",
        ));
    }
    Ok(Image {
        data: DocumentSourceKind::Base64(data.to_string()),
        media_type: Some(ImageMediaType::PNG),
        detail: None,
        native: None,
    })
}

/// Zest's tool schemas as Rig tool definitions.
///
/// `cache_control` is deliberately not carried across. It is a placement
/// decision made against one provider's cache semantics, and re-deriving it on
/// the Rig side is that provider's job, not this seam's. A tool with no name
/// is an error: Rig cannot declare it and the model could not call it.
pub fn to_rig_tools(
    tools: &[ToolDef],
) -> Result<Vec<rig_core::completion::ToolDefinition>, ConvertError> {
    tools
        .iter()
        .map(|tool| {
            let name = ToolName::new(tool.name.clone())
                .map_err(|_| ConvertError::new("tool", "tool definition has no name"))?;
            Ok(rig_core::completion::ToolDefinition::new(
                name,
                tool.description.clone(),
                tool.input_schema.clone(),
            ))
        })
        .collect()
}

/// Rig's assistant content as Zest wire blocks.
///
/// The return direction of [`to_rig_history`], and it has to be its inverse:
/// `agent.rs` pushes this straight back into history with
/// `Message::assistant`, and the next turn converts it out again. Anything that
/// does not survive both directions would be dropped on the second trip, which
/// is the failure this seam exists to prevent.
///
/// Tool ids come back as the identifier the provider issued, never a handle
/// Rig minted for its own bookkeeping. `agent.rs` matches
/// `tool_result.tool_use_id` against these, and the provider matches them again
/// on the wire, so a synthetic id would break both.
pub fn from_rig_content(content: &[AssistantContent]) -> Vec<Value> {
    let mut out = Vec::with_capacity(content.len());
    for item in content {
        match item {
            AssistantContent::Text(text) => {
                out.push(serde_json::json!({ "type": "text", "text": text.text }))
            }
            AssistantContent::ToolCall(call) => {
                out.push(serde_json::json!({
                    "type": "tool_use",
                    "id": call.id.wire(),
                    "name": call.function.name.as_str(),
                    "input": tool_input(&call.function),
                }));
            }
            AssistantContent::Reasoning(reasoning) => {
                out.extend(reasoning_blocks(item, reasoning));
            }
            // Rig models assistant images and provider items with no meaning
            // of their own; Zest's history has no place for either and no
            // provider it targets emits them. Skipping keeps the block out of
            // a history that could not replay it anyway.
            _ => {}
        }
    }
    out
}

/// A call's arguments as the `input` Zest records. Arguments that were not a
/// JSON object come back as Rig kept them, rather than as an empty object.
fn tool_input(function: &ToolFunction) -> Value {
    match &function.invalid_arguments {
        Some(raw) => serde_json::from_str(raw).unwrap_or_else(|_| Value::String(raw.clone())),
        None => function.arguments_value(),
    }
}

/// The Zest blocks of one reasoning block.
fn reasoning_blocks(block: &AssistantContent, reasoning: &Reasoning) -> Vec<Value> {
    let thinking = |text: &str| serde_json::json!({ "type": "thinking", "thinking": text });
    match block.native_item() {
        // A block `assistant_content` wrote, or an Anthropic thinking item,
        // which has the same shape: it goes back exactly as it came.
        Some(item)
            if matches!(
                block_type(item),
                "thinking" | "redacted_thinking" | "reasoning_encrypted"
            ) =>
        {
            vec![item.clone()]
        }
        // An OpenAI Responses reasoning item. Its encrypted payload has no
        // Anthropic equivalent, so it gets its own block type rather than
        // being flattened into `thinking`: the payload is opaque and only
        // round-trips if it stays whole and distinguishable.
        Some(item) if block_type(item) == "reasoning" => {
            let mut out = Vec::new();
            if !reasoning.text.is_empty() {
                out.push(thinking(&reasoning.text));
            }
            if let Some(data) = item
                .get("encrypted_content")
                .and_then(Value::as_str)
                .filter(|data| !data.is_empty())
            {
                out.push(serde_json::json!({ "type": "reasoning_encrypted", "data": data }));
            }
            out
        }
        _ if reasoning.text.is_empty() => Vec::new(),
        _ => vec![thinking(&reasoning.text)],
    }
}

fn block_type(block: &Value) -> &str {
    block.get("type").and_then(Value::as_str).unwrap_or("")
}

fn text_of(blocks: &[Value]) -> String {
    blocks
        .iter()
        .filter(|block| block_type(block) == "text")
        .filter_map(|block| block.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::codex_rig::capture::Capture;
    use futures_util::StreamExt;
    use rig_core::completion::CompletionRequest;
    use serde_json::json;

    const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAusB9Y9ZpVYAAAAASUVORK5CYII=";

    fn screenshot() -> Value {
        json!({"type":"image", "source":{"type":"base64", "media_type":"image/png", "data":PNG}})
    }

    fn user(blocks: Vec<Value>) -> Message {
        Message::user_blocks(blocks)
    }

    fn assistant(blocks: Vec<Value>) -> Message {
        Message::assistant(blocks)
    }

    fn assistant_blocks(message: &RigMessage) -> &[AssistantContent] {
        let RigMessage::Assistant(turn) = message else {
            panic!("expected an assistant turn");
        };
        &turn.content
    }

    /// `history` as the request body Rig sends, through `capture`. The request
    /// is never answered; only what was sent matters.
    async fn sent_body(
        capture: &Capture,
        stream: Result<rig_core::streaming::CompletionStream, rig_core::ProviderError>,
    ) -> Value {
        let mut stream = stream.expect("the request encodes");
        while stream.next().await.is_some() {}
        let sent = capture.sent();
        assert_eq!(sent.len(), 1, "one request is sent");
        sent[0].body.clone()
    }

    /// A request for `history` that declares `tools`: without tools Rig
    /// sends calls and results as text.
    fn request(history: Vec<RigMessage>, tools: &[&str]) -> CompletionRequest {
        let mut history = history;
        let prompt = history.pop().expect("a request needs a message");
        let tools: Vec<ToolDef> = tools
            .iter()
            .map(|name| ToolDef {
                name: (*name).into(),
                description: String::new(),
                input_schema: json!({"type":"object"}),
                cache_control: None,
            })
            .collect();
        CompletionRequest::new(prompt)
            .messages(history)
            .tools(to_rig_tools(&tools).unwrap())
    }

    /// A chat moved here after Anthropic's refusal fallback served a turn
    /// still converts: the marker block carries nothing and is dropped.
    #[test]
    fn a_fallback_marker_is_dropped_not_rejected() {
        let messages = vec![
            user(vec![json!({"type":"text","text":"hola"})]),
            assistant(vec![
                json!({"type":"fallback","from":{"model":"claude-opus-5-5"},"to":{"model":"claude-opus-4-8"}}),
                json!({"type":"text","text":"qué tal"}),
            ]),
        ];
        let (_, history) = to_rig_history(None, &messages).unwrap();
        assert_eq!(history.len(), 2);
    }

    #[test]
    fn a_plain_exchange_keeps_its_order_and_roles() {
        let messages = vec![
            user(vec![json!({"type":"text","text":"hola"})]),
            assistant(vec![json!({"type":"text","text":"qué tal"})]),
        ];
        let (instructions, history) = to_rig_history(None, &messages).unwrap();
        assert!(instructions.is_none());
        assert_eq!(history.len(), 2);
        assert!(matches!(history[0], RigMessage::User { .. }));
        assert!(matches!(history[1], RigMessage::Assistant(_)));
    }

    #[test]
    fn the_system_prompt_and_system_turns_are_joined_into_instructions() {
        let system = SystemPrompt::new("base").with_volatile("entorno");
        let messages = vec![Message {
            role: "system".into(),
            content: vec![json!({"type":"text","text":"extra"})],
        }];
        let (instructions, history) = to_rig_history(Some(&system), &messages).unwrap();
        let instructions = instructions.expect("system content becomes instructions");
        assert!(instructions.contains("base"), "{instructions}");
        assert!(instructions.contains("entorno"), "{instructions}");
        assert!(instructions.contains("extra"), "{instructions}");
        assert!(history.is_empty(), "a system turn is not chat history");
    }

    /// The identifier the provider issued has to be the one that goes back on
    /// the wire, or the result answers a call the API never made.
    #[test]
    fn a_tool_round_trip_carries_the_provider_id_on_both_halves() {
        let messages = vec![
            assistant(vec![
                json!({"type":"text","text":"leyendo"}),
                json!({"type":"tool_use","id":"toolu_42","name":"read_file","input":{"path":"a.rs"}}),
            ]),
            user(vec![json!({
                "type":"tool_result","tool_use_id":"toolu_42","content":"fn main() {}"
            })]),
        ];
        let (_, history) = to_rig_history(None, &messages).unwrap();

        let content = assistant_blocks(&history[0]);
        assert_eq!(content.len(), 2, "text and tool call both survive");
        let AssistantContent::ToolCall(call) = &content[1] else {
            panic!("expected a tool call");
        };
        assert_eq!(call.id.wire(), "toolu_42");
        assert_eq!(
            call.id.provider().map(|provider| provider.as_str()),
            Some("toolu_42"),
            "the provider id must be set or a minted handle reaches the wire"
        );
        assert_eq!(call.function.name, "read_file");
        assert_eq!(call.function.arguments_value(), json!({"path":"a.rs"}));

        let RigMessage::User { content } = &history[1] else {
            panic!("expected a user turn");
        };
        let UserContent::ToolResult(result) = &content[0] else {
            panic!("expected a tool result");
        };
        assert_eq!(result.call.wire(), "toolu_42");
        assert_eq!(
            result.call.provider().map(|provider| provider.as_str()),
            Some("toolu_42")
        );
        assert_eq!(result.name, "read_file", "a result takes its call's name");
        assert_eq!(
            result.content,
            vec![ToolResultContent::Text(Text::new("fn main() {}"))]
        );
    }

    /// Rig requires a result's tool name, which Zest's block does not record.
    /// It comes from the call it answers, and a failed result says so.
    #[test]
    fn a_tool_result_takes_its_calls_name_and_error_flag() {
        let messages = vec![
            assistant(vec![
                json!({"type":"tool_use","id":"call_a","name":"read_file","input":{}}),
                json!({"type":"tool_use","id":"call_b","name":"bash","input":{}}),
            ]),
            user(vec![
                json!({"type":"tool_result","tool_use_id":"call_b","content":"boom","is_error":true}),
                json!({"type":"tool_result","tool_use_id":"call_a","content":"ok"}),
                json!({"type":"tool_result","tool_use_id":"call_gone","content":"late"}),
            ]),
        ];
        let (_, history) = to_rig_history(None, &messages).unwrap();
        let RigMessage::User { content } = &history[1] else {
            panic!("expected a user turn");
        };
        let results: Vec<_> = content
            .iter()
            .map(|part| match part {
                UserContent::ToolResult(result) => (
                    result.call.wire().into_owned(),
                    result.name.to_string(),
                    result.is_error,
                ),
                other => panic!("expected tool results, got {other:?}"),
            })
            .collect();
        assert_eq!(
            results,
            vec![
                ("call_b".into(), "bash".into(), true),
                ("call_a".into(), "read_file".into(), false),
                ("call_gone".into(), UNPAIRED_RESULT_NAME.into(), false),
            ]
        );
    }

    #[tokio::test]
    async fn png_tool_results_keep_parallel_ids_text_and_native_image_blocks() {
        let blocks = vec![
            json!({"type":"text", "text":"before\n"}),
            screenshot(),
            json!({"type":"text", "text":"after"}),
            screenshot(),
        ];
        let messages = vec![
            assistant(vec![
                json!({"type":"tool_use", "id":"call_read", "name":"read_file", "input":{}}),
                json!({"type":"tool_use", "id":"call_preview", "name":"html_preview", "input":{}}),
            ]),
            user(vec![
                json!({"type":"tool_result", "tool_use_id":"call_read", "content":"read text"}),
                json!({"type":"tool_result", "tool_use_id":"call_preview", "content":blocks}),
            ]),
            assistant(vec![json!({"type":"text", "text":"reviewed"})]),
        ];
        let (_, history) = to_rig_history(None, &messages).unwrap();
        assert_eq!(history.len(), 3);
        let RigMessage::User { content } = &history[1] else {
            panic!("expected tool results in a user turn");
        };
        let UserContent::ToolResult(read) = &content[0] else {
            panic!("expected the read result");
        };
        let UserContent::ToolResult(preview) = &content[1] else {
            panic!("expected the preview result");
        };
        assert_eq!(read.call.wire(), "call_read");
        assert_eq!(preview.call.wire(), "call_preview");
        assert_eq!(
            preview.call.provider().map(|provider| provider.as_str()),
            Some("call_preview")
        );
        assert_eq!(preview.content.len(), 4);
        assert_eq!(
            preview.content[0],
            ToolResultContent::Text(Text::new("before\n"))
        );
        assert_eq!(
            preview.content[2],
            ToolResultContent::Text(Text::new("after"))
        );
        for index in [1, 3] {
            let ToolResultContent::Image(image) = &preview.content[index] else {
                panic!("the PNG must remain typed image content");
            };
            assert_eq!(image.data, DocumentSourceKind::Base64(PNG.into()));
            assert_eq!(image.media_type, Some(ImageMediaType::PNG));
        }

        // Rig 0.46 encodes whole requests only, and a request opens with a
        // user turn, so the history goes out after one.
        let mut sent = vec![RigMessage::user("lee los archivos")];
        sent.extend(history);

        let capture = Capture::replying(&[]);
        let body = sent_body(
            &capture,
            rig_core::providers::openai::OpenAIConfig::new("test-key")
                .connect(capture.clone())
                .responses("gpt-5")
                .stream(request(sent.clone(), &["read_file", "html_preview"])),
        )
        .await;
        let outputs: Vec<&Value> = body["input"]
            .as_array()
            .expect("input items")
            .iter()
            .filter(|item| item["type"] == "function_call_output")
            .collect();
        assert_eq!(
            serde_json::to_value(outputs).unwrap(),
            json!([
                {"type":"function_call_output", "call_id":"call_read", "output":"read text", "status":"completed"},
                {"type":"function_call_output", "call_id":"call_preview", "status":"completed", "output":[
                    {"type":"input_text", "text":"before\n"},
                    {"type":"input_image", "image_url":format!("data:image/png;base64,{PNG}"), "detail":"auto"},
                    {"type":"input_text", "text":"after"},
                    {"type":"input_image", "image_url":format!("data:image/png;base64,{PNG}"), "detail":"auto"}
                ]}
            ])
        );

        let capture = Capture::replying(&[]);
        let wire = sent_body(
            &capture,
            rig_core::providers::anthropic::AnthropicConfig::new("test-key")
                .connect(capture.clone())
                .completion("claude-sonnet-4-5")
                .stream(request(sent, &["read_file", "html_preview"])),
        )
        .await;
        let results = &wire["messages"][2];
        assert_eq!(results["content"][0]["tool_use_id"], "call_read");
        assert_eq!(results["content"][1]["tool_use_id"], "call_preview");
        assert_eq!(results["content"][1]["content"], json!(blocks));
    }

    #[tokio::test]
    async fn text_only_tool_output_keeps_its_exact_responses_wire_shape() {
        // Rig 0.46 sends a result only after the call it answers.
        let messages = vec![
            user(vec![json!({"type":"text","text":"comprueba"})]),
            assistant(vec![
                json!({"type":"tool_use", "id":"call_text", "name":"check", "input":{}}),
            ]),
            user(vec![json!({
                "type":"tool_result", "tool_use_id":"call_text", "content":"{\"ok\":true}\n"
            })]),
        ];
        let (_, history) = to_rig_history(None, &messages).unwrap();
        let capture = Capture::replying(&[]);
        let body = sent_body(
            &capture,
            rig_core::providers::openai::OpenAIConfig::new("test-key")
                .connect(capture.clone())
                .responses("gpt-5")
                .stream(request(history, &["check"])),
        )
        .await;
        let items: Vec<&Value> = body["input"]
            .as_array()
            .expect("input items")
            .iter()
            .filter(|item| item["type"] == "function_call_output")
            .collect();
        let expected = json!([{
            "type":"function_call_output", "call_id":"call_text", "output":"{\"ok\":true}\n", "status":"completed"
        }]);
        assert_eq!(
            serde_json::to_vec(&items).unwrap(),
            serde_json::to_vec(&expected).unwrap()
        );
    }

    #[test]
    fn malformed_and_unsupported_nested_tool_content_is_an_explicit_error() {
        let invalid = vec![
            (json!(null), "content must be"),
            (json!(42), "content must be"),
            (json!({"text":"not an array"}), "content must be"),
            (json!([null]), "unsupported nested"),
            (json!([{"type":"document"}]), "unsupported nested"),
            (json!([{"type":"text"}]), "string text"),
            (json!([{"type":"text", "text":42}]), "string text"),
            (json!([{"type":"image"}]), "source must be an object"),
            (
                json!([{"type":"image", "source":[]}]),
                "source must be an object",
            ),
            (json!([{"type":"image", "source":{}}]), "only base64"),
            (
                json!([{"type":"image", "source":{"type":"url", "url":"https://example.invalid/image.png"}}]),
                "only base64",
            ),
            (
                json!([{"type":"image", "source":{"type":"base64", "data":PNG}}]),
                "only image/png",
            ),
            (
                json!([{"type":"image", "source":{"type":"base64", "media_type":"image/jpeg", "data":PNG}}]),
                "only image/png",
            ),
            (
                json!([{"type":"image", "source":{"type":"base64", "media_type":42, "data":PNG}}]),
                "only image/png",
            ),
            (
                json!([{"type":"image", "source":{"type":"base64", "media_type":"image/png"}}]),
                "data must be a string",
            ),
            (
                json!([{"type":"image", "source":{"type":"base64", "media_type":"image/png", "data":42}}]),
                "data must be a string",
            ),
            (
                json!([{"type":"image", "source":{"type":"base64", "media_type":"image/png", "data":"!!!"}}]),
                "invalid base64",
            ),
            (
                json!([{"type":"image", "source":{"type":"base64", "media_type":"image/png", "data":""}}]),
                "not a PNG",
            ),
            (
                json!([{"type":"image", "source":{"type":"base64", "media_type":"image/png", "data":"aW1hZ2U="}}]),
                "not a PNG",
            ),
        ];
        for (content, reason) in invalid {
            let messages = vec![user(vec![json!({
                "type":"tool_result", "tool_use_id":"call_preview", "content":content
            })])];
            let error = to_rig_history(None, &messages).unwrap_err();
            assert!(error.reason.contains(reason), "{content}: {error}");
        }
    }

    #[test]
    fn a_thinking_block_keeps_its_signature() {
        let messages = vec![assistant(vec![
            json!({"type":"thinking","thinking":"hmm","signature":"sig-abc"}),
            json!({"type":"text","text":"listo"}),
        ])];
        let (_, history) = to_rig_history(None, &messages).unwrap();
        let content = assistant_blocks(&history[0]);
        let AssistantContent::Reasoning(reasoning) = &content[0] else {
            panic!("expected reasoning");
        };
        assert_eq!(reasoning.text, "hmm");
        assert_eq!(
            content[0]
                .native_item()
                .and_then(|item| item.get("signature")),
            Some(&json!("sig-abc")),
            "the signature rides in the provider item"
        );
    }

    /// On models where `display` is `"omitted"` the text is empty by design and
    /// only the signature means anything. Dropping the block would remove it
    /// from the middle of the history, which invalidates every later one.
    #[test]
    fn a_thinking_block_with_no_text_still_survives() {
        let messages = vec![assistant(vec![
            json!({"type":"thinking","thinking":"","signature":"sig-only"}),
            json!({"type":"text","text":"listo"}),
        ])];
        let (_, history) = to_rig_history(None, &messages).unwrap();
        let content = assistant_blocks(&history[0]);
        assert_eq!(content.len(), 2, "the signature-only block was dropped");
    }

    /// This is the migration's load-bearing guarantee. A block type Rig's
    /// `AssistantContent` does not model must surface here rather than vanish.
    #[test]
    fn an_unmodelled_assistant_block_is_an_error_not_a_silent_drop() {
        let messages = vec![assistant(vec![
            json!({"type":"text","text":"buscando"}),
            json!({"type":"server_tool_use","id":"srvtoolu_1","name":"web_search","input":{}}),
        ])];
        let error = to_rig_history(None, &messages).unwrap_err();
        assert_eq!(error.block_type, "server_tool_use");
        assert!(error.to_string().contains("server_tool_use"), "{error}");
    }

    #[test]
    fn a_tool_call_without_an_id_is_refused() {
        let messages = vec![assistant(vec![
            json!({"type":"tool_use","id":"","name":"read_file","input":{}}),
        ])];
        let error = to_rig_history(None, &messages).unwrap_err();
        assert_eq!(error.block_type, "tool_use");
    }

    /// Rig names every call, so a nameless one is refused rather than sent
    /// under a made-up name.
    #[test]
    fn a_tool_call_without_a_name_is_refused() {
        let messages = vec![assistant(vec![
            json!({"type":"tool_use","id":"call_1","name":"","input":{}}),
        ])];
        let error = to_rig_history(None, &messages).unwrap_err();
        assert_eq!(error.block_type, "tool_use");
        assert!(error.reason.contains("no name"), "{error}");
    }

    #[test]
    fn an_empty_message_is_dropped_rather_than_sent() {
        // Rig rejects empty content at the request boundary, so a turn that
        // converts to nothing must not reach it.
        let messages = vec![
            assistant(vec![json!({"type":"text","text":""})]),
            user(vec![json!({"type":"text","text":"sigue"})]),
        ];
        let (_, history) = to_rig_history(None, &messages).unwrap();
        assert_eq!(history.len(), 1);
        assert!(matches!(history[0], RigMessage::User { .. }));
    }

    /// The seam has to be its own inverse. `agent.rs` pushes `from_rig_content`
    /// straight back into history and the next turn converts it out again, so
    /// anything that survives one direction but not the other is a block that
    /// disappears on the second trip.
    #[test]
    fn assistant_content_survives_a_full_round_trip() {
        let original = vec![
            json!({"type":"thinking","thinking":"pensando","signature":"sig-1"}),
            json!({"type":"redacted_thinking","data":"opaco"}),
            json!({"type":"reasoning_encrypted","data":"cifrado"}),
            json!({"type":"text","text":"aquí va"}),
            json!({"type":"tool_use","id":"call_7","name":"grep","input":{"pattern":"fn"}}),
        ];
        let (_, history) = to_rig_history(None, &[assistant(original.clone())]).unwrap();
        let back = from_rig_content(assistant_blocks(&history[0]));
        assert_eq!(back, original);

        // And a second trip changes nothing, which is what makes it safe to
        // replay a history that has already been through the seam once.
        let (_, again) = to_rig_history(None, &[assistant(back.clone())]).unwrap();
        assert_eq!(from_rig_content(assistant_blocks(&again[0])), original);
    }

    /// A Responses reasoning item from the decoder keeps its summary as
    /// thinking and its encrypted payload as Zest's own block.
    #[test]
    fn a_responses_reasoning_item_keeps_its_text_and_encrypted_payload() {
        let item = json!({"type":"reasoning","id":"rs_1","summary":[{"type":"summary_text","text":"pensando"}],"encrypted_content":"cifrado"});
        let decoded = AssistantContent::Reasoning(Reasoning::new("pensando")).with_native(item);
        assert_eq!(
            from_rig_content(&[decoded]),
            vec![
                json!({"type":"thinking","thinking":"pensando"}),
                json!({"type":"reasoning_encrypted","data":"cifrado"}),
            ]
        );
        assert!(
            from_rig_content(&[AssistantContent::Reasoning(Reasoning::new(""))]).is_empty(),
            "empty reasoning with no payload carries nothing"
        );
    }

    #[test]
    fn a_returned_tool_call_carries_the_provider_id_not_rigs_handle() {
        let (_, history) = to_rig_history(
            None,
            &[assistant(vec![
                json!({"type":"tool_use","id":"call_9","name":"read_file","input":{}}),
            ])],
        )
        .unwrap();
        let back = from_rig_content(assistant_blocks(&history[0]));
        assert_eq!(back[0]["id"], "call_9");
    }

    #[test]
    fn tool_schemas_carry_name_description_and_parameters() {
        let tools = vec![ToolDef {
            name: "read_file".into(),
            description: "Read a file".into(),
            input_schema: json!({"type":"object","properties":{"path":{"type":"string"}}}),
            cache_control: None,
        }];
        let converted = to_rig_tools(&tools).unwrap();
        assert_eq!(converted.len(), 1);
        assert_eq!(converted[0].name, "read_file");
        assert_eq!(converted[0].description, "Read a file");
        assert_eq!(converted[0].parameters["type"], "object");
    }

    #[test]
    fn user_image_attachments_convert_to_rig_image_content() {
        let messages = vec![user(vec![
            json!({"type": "text", "text": "What is in this screenshot?"}),
            screenshot(),
        ])];
        let (_, history) = to_rig_history(None, &messages).unwrap();
        let RigMessage::User { content } = &history[0] else {
            panic!("expected user message");
        };
        assert_eq!(content.len(), 2);
        let UserContent::Image(img) = &content[1] else {
            panic!("expected image block");
        };
        assert_eq!(img.media_type, Some(ImageMediaType::PNG));
        assert_eq!(img.data, DocumentSourceKind::Base64(PNG.into()));
    }
}
