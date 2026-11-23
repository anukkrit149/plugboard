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

/// Prints only known fields, so a new field can't leak by accident.
pub fn render_status(status: &Value) -> String {
    let Some(accounts) = status["accounts"].as_array() else {
        return "No accounts.".to_owned();
    };
    if accounts.is_empty() {
        return "No accounts. Add one with `wa-mcp account add <label>`.".to_owned();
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
            if undecryptable > 0 {
                line.push_str(&format!(", {undecryptable} undecryptable"));
            }
            line
        })
        .collect::<Vec<_>>()
        .join("\n")
}
