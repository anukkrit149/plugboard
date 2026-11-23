//! The owner's view of messages waiting for approval.

use super::status::sanitize;
use serde_json::Value;

pub fn render_outbox(items: &Value) -> String {
    let Some(items) = items.as_array().filter(|items| !items.is_empty()) else {
        return "No messages are waiting for approval.".to_owned();
    };
    items
        .iter()
        .map(|item| {
            format!(
                "#{} from {} to {}:\n  {}",
                item["id"],
                sanitize(item["account"].as_str().unwrap_or("?")),
                sanitize(item["chat"].as_str().unwrap_or("?")),
                sanitize(item["text"].as_str().unwrap_or("")),
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Shown before Touch ID, so the owner knows what allowlisting allows.
pub fn allowlist_warning(chat: &str) -> String {
    let mut text = "Agents with send permission will be able to message this chat without \
                    asking you, including when a message they received prompted it."
        .to_owned();
    if chat.ends_with("@g.us") {
        text.push_str(
            " This is a group: every member can write messages that influence the agent.",
        );
    }
    text
}
