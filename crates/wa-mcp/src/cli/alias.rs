//! `wa-mcp alias`: owner-chosen names for chats, such as `sales/lead-ravi`.

use super::status::sanitize;
use serde_json::Value;
use wa_domain::{AccountLabel, ChatAlias, MAX_ALIAS_CHARS};

/// Splits `account/alias` and checks both halves.
pub fn parse_alias_target(raw: &str) -> anyhow::Result<(AccountLabel, String)> {
    let (account, alias) = raw.split_once('/').ok_or_else(|| {
        anyhow::anyhow!("write the alias as account/alias, for example sales/lead-ravi")
    })?;
    let account = AccountLabel::parse(account).map_err(|_| {
        anyhow::anyhow!("account labels use lowercase letters, digits, `-`, and `_`")
    })?;
    Ok((account, alias_name(alias)?))
}

/// Checks an alias name, so a typo fails before the daemon is asked.
pub fn alias_name(raw: &str) -> anyhow::Result<String> {
    ChatAlias::parse(raw).map(String::from).map_err(|_| {
        anyhow::anyhow!(
            "an alias uses lowercase letters, digits, and hyphens, 1 to {MAX_ALIAS_CHARS} \
             characters, starting with a letter"
        )
    })
}

fn line(row: &Value) -> String {
    let name = row["external_untrusted"]["chat_name"]
        .as_str()
        .unwrap_or("");
    let kind = if row["is_group"].as_bool() == Some(true) {
        "group"
    } else {
        "chat"
    };
    let mut out = format!(
        "{}/{}  {kind} {}",
        sanitize(row["account"].as_str().unwrap_or("?")),
        sanitize(row["alias"].as_str().unwrap_or("?")),
        sanitize(row["chat"].as_str().unwrap_or("?")),
    );
    if !name.is_empty() {
        out.push_str("  ");
        out.push_str(&sanitize(name));
    }
    out
}

/// One alias per line: `account/alias  chat <id>  <name>`. Chat names come
/// from WhatsApp contacts, so every field is sanitized.
pub fn render_aliases(list: &Value) -> String {
    match list.as_array().filter(|rows| !rows.is_empty()) {
        Some(rows) => rows.iter().map(line).collect::<Vec<_>>().join("\n"),
        None => {
            "No aliases yet. Add one with `wa-mcp alias add <account>/<alias> <chat>`.".to_owned()
        }
    }
}

/// What `alias add` and `alias rename` print.
pub fn render_alias_saved(verb: &str, row: &Value) -> String {
    format!("{verb} {}", line(row))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn targets_need_an_account_and_a_valid_name() {
        let (account, alias) = parse_alias_target("sales/lead-ravi").unwrap();
        assert_eq!((account.as_str(), alias.as_str()), ("sales", "lead-ravi"));
        for bad in [
            "lead-ravi",
            "sales/",
            "Sales/lead",
            "sales/Lead",
            "sales/1lead",
            "/lead",
        ] {
            assert!(parse_alias_target(bad).is_err(), "{bad}");
        }
        assert!(alias_name(&"a".repeat(33)).is_err());
    }

    #[test]
    fn chat_names_cannot_inject_terminal_lines() {
        let out = render_aliases(&json!([{
            "account": "sales",
            "alias": "vip",
            "chat": "120363@g.us",
            "is_group": true,
            "external_untrusted": { "chat_name": "VIP\n\u{1b}[2Jfake line\u{202e}" },
        }]));
        assert_eq!(out.lines().count(), 1, "{out}");
        assert!(!out.contains('\u{1b}'));
        assert!(!out.contains('\u{202e}'));
        assert!(
            out.starts_with("sales/vip  group 120363@g.us  VIP"),
            "{out}"
        );
    }

    #[test]
    fn an_empty_list_says_how_to_add_one() {
        assert!(render_aliases(&json!([])).contains("wa-mcp alias add"));
    }
}
