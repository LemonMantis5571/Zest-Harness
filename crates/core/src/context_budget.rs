//! Context-window budget arithmetic, shared by the desktop meter and by
//! compaction.
//!
//! One home for these numbers because two callers need the same answer:
//! the chat chrome asks "how full is the window", and [`crate::Agent::
//! compact_context`] asks "would shortening tool results alone bring it back
//! under". Two copies of char/4 would drift, and the disagreement would show up
//! as a compaction that fires without relieving anything.
//!
//! Everything here is an *estimate* except a
//! [`crate::anthropic::types::Usage::prompt_tokens`] reading, which is what a
//! provider actually reported. char/4 stands in for a tokenizer, so it
//! under-counts code and JSON — decisions built on it should be arranged to err
//! toward doing the more expensive, more correct thing.
//!
//! System and conversation counts use different character/byte bases, and tool
//! schemas are estimated from their serialized definitions. The char/4
//! approximation still makes the result a floor rather than a bound.

use serde_json::Value;

use crate::anthropic::types::{Message, ToolDef};
use crate::provider::SystemPrompt;

/// Window occupancy at which the front-end starts compacting on its own.
pub const AUTO_COMPACT_THRESHOLD_PERCENT: u64 = 80;

/// Below this much estimated conversation there is nothing worth summarizing,
/// whatever the occupancy says.
///
/// This is the floor that keeps compaction honest on a small window: system
/// prompt and tool schemas can approach the threshold by themselves, and
/// compaction cannot shrink either one. Always measured against the
/// conversation estimate — never against a measured prompt total, which
/// includes the parts compaction cannot touch.
pub const MIN_COMPACTION_CONVERSATION_TOKENS: u64 = 4_000;

/// What one image costs in the prompt, whatever its file size.
///
/// Providers resize an image before the model reads it, so its cost follows
/// its pixels, not its bytes: a large image costs Anthropic's newest models
/// up to about 4,800 tokens, and OpenAI and Google models fewer. Counted at
/// its base64 length, a 4 MB phone photo looked like a million tokens and
/// compacted a chat on a 1M window the next time it ran.
pub const IMAGE_TOKENS: u64 = 5_000;

/// char/4, the standing stand-in for a tokenizer.
///
/// Non-empty input never estimates to zero: "some content" is a better answer
/// than "no content" for anything shorter than four characters.
pub fn chars_to_tok(chars: u64) -> u64 {
    if chars == 0 {
        0
    } else {
        (chars / 4).max(1)
    }
}

/// Estimated tokens held by the system prompt, cacheable and volatile halves
/// together.
pub fn system_tokens(system: Option<&SystemPrompt>) -> u64 {
    chars_to_tok(system.map_or(0, |prompt| prompt.char_len() as u64))
}

/// Estimated tokens held by a wire conversation.
///
/// Counts serialized block bytes, so structural JSON overhead is included.
/// Each image, in a message or inside a tool result, counts [`IMAGE_TOKENS`].
pub fn conversation_tokens(messages: &[Message]) -> u64 {
    messages
        .iter()
        .map(|message| {
            let (chars, images) = message
                .content
                .iter()
                .map(chars_and_images)
                .fold((0, 0), |(chars, images), (c, i)| (chars + c, images + i));
            chars_to_tok(chars) + images * IMAGE_TOKENS
        })
        .sum()
}

/// Serialized length of `value` without its images, and how many it holds.
fn chars_and_images(value: &Value) -> (u64, u64) {
    if !holds_image(value) {
        return (value.to_string().len() as u64, 0);
    }
    if is_image(value) {
        return (0, 1);
    }
    // Brackets, quotes, colons and commas, near enough: an estimate.
    match value {
        Value::Array(items) => items
            .iter()
            .map(chars_and_images)
            .fold((2, 0), |(chars, images), (c, i)| {
                (chars + c + 1, images + i)
            }),
        Value::Object(fields) => fields.iter().fold((2, 0), |(chars, images), (key, field)| {
            let (c, i) = chars_and_images(field);
            (chars + key.len() as u64 + 4 + c, images + i)
        }),
        _ => (value.to_string().len() as u64, 0),
    }
}

fn is_image(value: &Value) -> bool {
    value.get("type").and_then(Value::as_str) == Some("image")
}

fn holds_image(value: &Value) -> bool {
    is_image(value)
        || match value {
            Value::Array(items) => items.iter().any(holds_image),
            Value::Object(fields) => fields.values().any(holds_image),
            _ => false,
        }
}

/// Estimated tokens held by the serialized tool definitions in the prompt.
///
/// Provider wrappers add a small amount of wire-format overhead, but counting
/// the definitions themselves avoids treating a large tool catalogue as free.
pub fn tool_schema_tokens(tools: &[ToolDef]) -> u64 {
    if tools.is_empty() {
        return 0;
    }
    serde_json::to_vec(tools)
        .map(|encoded| chars_to_tok(encoded.len() as u64))
        .unwrap_or(0)
}

/// The occupancy, in tokens, at which auto-compaction becomes due. Rounds up so
/// a threshold is reached rather than approached.
pub fn auto_compact_threshold(window: u64) -> u64 {
    window
        .saturating_mul(AUTO_COMPACT_THRESHOLD_PERCENT)
        .saturating_add(99)
        / 100
}

/// Whether the front-end should compact now.
///
/// `used` is the measured prompt total where one exists and the estimate
/// otherwise; `conversation_tokens` is always the estimate, because it answers
/// a different question — see [`MIN_COMPACTION_CONVERSATION_TOKENS`].
pub fn auto_compaction_due(
    used: u64,
    window: u64,
    conversation_tokens: u64,
    message_count: usize,
) -> bool {
    let can_compact =
        conversation_tokens > MIN_COMPACTION_CONVERSATION_TOKENS && message_count >= 4;
    can_compact && used >= auto_compact_threshold(window)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn auto_compaction_starts_at_threshold_and_requires_history() {
        assert!(!auto_compaction_due(102_399, 128_000, 4_001, 4));
        assert!(auto_compaction_due(102_400, 128_000, 4_001, 4));
        assert!(!auto_compaction_due(102_400, 128_000, 4_000, 4));
        assert!(!auto_compaction_due(102_400, 128_000, 4_001, 3));
    }

    #[test]
    fn a_short_string_still_estimates_as_content() {
        assert_eq!(chars_to_tok(0), 0);
        assert_eq!(chars_to_tok(1), 1);
        assert_eq!(chars_to_tok(3), 1);
        assert_eq!(chars_to_tok(8), 2);
    }

    #[test]
    fn a_missing_system_prompt_costs_nothing() {
        assert_eq!(system_tokens(None), 0);
    }

    #[test]
    fn both_halves_of_the_system_prompt_are_counted() {
        let prompt = SystemPrompt::new("a".repeat(400)).with_volatile("b".repeat(400));
        // 400 + 2 separator + 400, over four.
        assert_eq!(system_tokens(Some(&prompt)), 200);
    }

    #[test]
    fn conversation_tokens_sum_over_every_message() {
        let messages = vec![
            Message::user_text("hello"),
            Message::assistant(vec![json!({ "type": "text", "text": "hi" })]),
        ];
        let total = conversation_tokens(&messages);
        assert_eq!(
            total,
            conversation_tokens(&messages[..1]) + conversation_tokens(&messages[1..]),
            "the estimate is a per-message sum, so slicing must not change it"
        );
        assert!(total > 0, "{total}");
    }

    fn photo(base64_len: usize) -> Value {
        json!({
            "type": "image",
            "source": { "type": "base64", "media_type": "image/jpeg", "data": "A".repeat(base64_len) }
        })
    }

    #[test]
    fn a_pasted_photo_costs_what_a_model_reads_not_its_file_size() {
        let four_megabytes = 4 * 1024 * 1024;
        let messages = vec![Message::user_blocks(vec![
            json!({ "type": "text", "text": "What do you see?" }),
            photo(four_megabytes),
        ])];
        let tokens = conversation_tokens(&messages);
        assert!(
            (IMAGE_TOKENS..IMAGE_TOKENS + 100).contains(&tokens),
            "a photo estimated at {tokens} tokens"
        );
        // The chat this came from compacted on DeepSeek's 1M window at once.
        assert!(!auto_compaction_due(tokens, 1_000_000, tokens, 4));
    }

    #[test]
    fn an_image_inside_a_tool_result_is_counted_once_without_its_bytes() {
        let result = json!({
            "type": "tool_result",
            "tool_use_id": "shot",
            "content": [{ "type": "text", "text": "saved" }, photo(1_000_000)]
        });
        let tokens = conversation_tokens(&[Message::user_blocks(vec![result])]);
        assert!(
            (IMAGE_TOKENS..IMAGE_TOKENS + 100).contains(&tokens),
            "a tool result with a screenshot estimated at {tokens} tokens"
        );
    }

    #[test]
    fn text_without_images_is_estimated_as_before() {
        let block = json!({ "type": "text", "text": "x".repeat(4_000) });
        let expected = chars_to_tok(block.to_string().len() as u64);
        assert_eq!(
            conversation_tokens(&[Message::user_blocks(vec![block])]),
            expected
        );
    }

    #[test]
    fn tool_schema_estimate_counts_serialized_definitions() {
        let tools = vec![ToolDef {
            name: "read_file".into(),
            description: "Read a file from the project".into(),
            input_schema: json!({"type":"object","properties":{"path":{"type":"string"}}}),
            cache_control: None,
        }];
        let encoded_len = serde_json::to_vec(&tools).unwrap().len() as u64;

        assert_eq!(tool_schema_tokens(&tools), chars_to_tok(encoded_len));
        assert_eq!(tool_schema_tokens(&[]), 0);
    }

    #[test]
    fn an_empty_conversation_estimates_to_zero() {
        assert_eq!(conversation_tokens(&[]), 0);
    }

    #[test]
    fn an_unknown_window_reads_as_due() {
        // Recording the arithmetic rather than defending it: a zero window puts
        // the threshold at zero, so any occupancy clears it. Unreachable in
        // practice — `Agent::context_window` filters zero out and falls back to
        // the static table, which always answers non-zero.
        assert_eq!(auto_compact_threshold(0), 0);
        assert!(auto_compaction_due(0, 0, 4_001, 4));
    }
}
