//! Terminal output. Text from WhatsApp is cleaned first, because control
//! characters in a message could otherwise rewrite the owner's terminal.

use serde_json::Value;

/// Removes control and text-direction characters. Line breaks and tabs become spaces.
pub fn sanitize(text: &str) -> String {
    text.chars()
        .filter_map(|c| match c {
            '\n' | '\r' | '\t' => Some(' '),
            c if c.is_control() => None,
            '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' => None,
            c => Some(c),
        })
        .collect()
}

/// Shows the first two and last three digits, so the owner can tell numbers
/// apart without the whole number sitting on screen.
pub fn mask_phone(digits: &str) -> String {
    let digits: Vec<char> = digits.chars().filter(char::is_ascii_digit).collect();
    if digits.len() < 7 {
        return "+".to_owned() + &"\u{2022}".repeat(digits.len().max(1));
    }
    let head: String = digits[..2].iter().collect();
    let tail: String = digits[digits.len() - 3..].iter().collect();
    format!("+{head}{}{tail}", "\u{2022}".repeat(digits.len() - 5))
}

fn ago(delta_ms: i64) -> String {
    let minutes = delta_ms.max(0) / 60_000;
    match minutes {
        0 => "just now".to_owned(),
        1..=59 => format!("{minutes} min ago"),
        60..=1439 => format!("{} h ago", minutes / 60),
        _ => format!("{} d ago", minutes / 1440),
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

/// Prints only known fields, so a new field can't leak by accident.
pub fn render_status(status: &Value) -> String {
    render_status_at(status, now_ms())
}

/// `render_status` with a fixed clock, for tests.
pub fn render_status_at(status: &Value, now_ms: i64) -> String {
    let Some(accounts) = status["accounts"].as_array() else {
        return "No accounts.".to_owned();
    };
    if accounts.is_empty() {
        return "No accounts. Add one with `plugboard account add <label>`.".to_owned();
    }
    accounts
        .iter()
        .map(|account| {
            let label = sanitize(account["label"].as_str().unwrap_or("?"));
            let state = sanitize(account["status"]["state"].as_str().unwrap_or("unknown"));
            let undecryptable = account["undecryptable"].as_u64().unwrap_or(0);
            let mut line = format!("{label}: {state}");
            if let Some(until) = account["status"]["until_ms"].as_i64() {
                line.push_str(&format!(" (until {until} ms since epoch)"));
            }
            if let Some(phone) = account["phone"].as_str() {
                line.push_str(&format!(", {}", mask_phone(phone)));
            }
            if let Some(description) = account["description"].as_str() {
                line.push_str(&format!("\n  {}", sanitize(description)));
            }
            let counts = &account["counts"];
            if counts.is_object() {
                let n = |key: &str| counts[key].as_u64().unwrap_or(0);
                line.push_str(&format!(
                    "\n  {} chats ({} groups), {} messages, {} received today",
                    n("chats"),
                    n("groups"),
                    n("messages"),
                    n("received_today"),
                ));
                if let Some(last) = counts["last_message_ms"].as_i64() {
                    line.push_str(&format!(", last {}", ago(now_ms - last)));
                }
            }
            if undecryptable > 0 {
                line.push_str(&format!(", {undecryptable} undecryptable"));
            }
            line
        })
        .collect::<Vec<_>>()
        .join("\n")
}
