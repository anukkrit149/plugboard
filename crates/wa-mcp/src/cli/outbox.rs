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

pub fn allowlist_removed_message(result: &Value) -> &'static str {
    if result["removed"] == true {
        "Removed from the allowlist."
    } else {
        "That chat was not on the allowlist. Nothing changed."
    }
}

/// One chat per line. Names come from other people, so they are sanitized.
pub fn render_chats(found: &Value) -> String {
    let Some(items) = found["items"].as_array().filter(|items| !items.is_empty()) else {
        return "No chats found.".to_owned();
    };
    items
        .iter()
        .map(|item| {
            format!(
                "{}  {}  {}",
                sanitize(item["account"].as_str().unwrap_or("?")),
                sanitize(item["jid"].as_str().unwrap_or("?")),
                sanitize(
                    item["external_untrusted"]["chat_name"]
                        .as_str()
                        .unwrap_or("")
                ),
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn removing_an_absent_chat_says_nothing_changed() {
        assert!(allowlist_removed_message(&json!({ "removed": false })).contains("not on"));
        assert_eq!(
            allowlist_removed_message(&json!({ "removed": true })),
            "Removed from the allowlist."
        );
    }

    #[test]
    fn chat_names_cannot_inject_terminal_lines() {
        let out = render_chats(&json!({ "items": [{
            "account": "work",
            "jid": "120363@g.us",
            "external_untrusted": { "chat_name": "Team\n\u{202E}fake" },
        }]}));
        assert_eq!(out.lines().count(), 1);
        assert!(!out.contains('\u{202E}'));
    }
}
