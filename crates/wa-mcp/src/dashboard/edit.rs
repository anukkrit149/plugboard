//! Editing from the page: an account's description and label, and chat
//! aliases, with the chat picker aliases are chosen from.
//!
//! Every change is a PATCH, POST, or DELETE, so the gate makes it carry the
//! page's own `Origin` and the session cookie. Input is checked here with the
//! same domain types the daemon uses before anything is sent, and the daemon
//! checks it again. Renaming asks for Touch ID on the Mac, exactly as
//! `plugboard account rename` does; nothing else here does.
//!
//! Chat names come from WhatsApp, not the owner. They leave only as JSON
//! strings, which the page sets with `textContent`. Every reply is rebuilt
//! from known fields, so message text can't reach the page.

use super::Shared;
use super::api::{DAEMON_TIMEOUT, daemon_down};
use super::link::{LABEL_RULE, ask, bad_request, description_rule, error, refused};
use crate::cli::mask_phone;
use axum::Json;
use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::sync::Arc;
use std::time::Duration;
use wa_domain::{AccountDescription, AccountLabel, ChatAlias, ChatRef, MAX_ALIAS_CHARS};
use wa_ipc::{AdminRequest, ErrorCode, IpcClient, Role};

/// How long a rename waits for the owner to answer Touch ID. The prompt has
/// no limit of its own, so the page stops waiting here.
const RENAME_WAIT: Duration = Duration::from_secs(120);

/// The most chats one picker search returns.
const MAX_CHATS: usize = 25;

/// The longest picker search, in characters.
const MAX_QUERY_CHARS: usize = 64;

/// Chat names longer than this are cut short on the page.
const MAX_NAME_CHARS: usize = 100;

/// A chat ID longer than this isn't one WhatsApp made.
const MAX_CHAT_ID: usize = 128;

fn no_account() -> Response {
    error(StatusCode::NOT_FOUND, "There's no account with that label.")
}

fn no_alias() -> Response {
    error(
        StatusCode::NOT_FOUND,
        "There's no alias with that name on this account.",
    )
}

fn alias_rule() -> Response {
    bad_request(&format!(
        "An alias uses lowercase letters, digits, and hyphens, 1 to {MAX_ALIAS_CHARS} \
         characters, starting with a letter."
    ))
}

fn alias(raw: &str) -> Option<ChatAlias> {
    ChatAlias::parse(raw.trim()).ok()
}

/// A chat ID as WhatsApp writes it, like `447700900123@s.whatsapp.net` or
/// `120363…@g.us`. The picker only ever offers these, so a bare number or an
/// alias is refused.
fn chat_id(raw: &str) -> Option<ChatRef> {
    let plain = raw.len() <= MAX_CHAT_ID
        && raw.chars().all(|c| c.is_ascii_graphic())
        && raw.matches('@').count() == 1;
    if !plain {
        return None;
    }
    // A phone-number chat ID parses as the number, which names the same chat.
    match ChatRef::parse(raw).ok()? {
        ChatRef::Alias { .. } => None,
        chat => Some(chat),
    }
}

/// A WhatsApp-written name, cut short and with control characters removed.
/// Still untrusted: the page sets it as text only.
fn chat_name(raw: Option<&str>) -> Option<String> {
    let name: String = raw?
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_NAME_CHARS)
        .collect();
    (!name.is_empty()).then_some(name)
}

/// The masked number of a one-to-one chat, for chats with no name.
fn masked_number(id: &str) -> Option<String> {
    let user = id.strip_suffix("@s.whatsapp.net")?;
    let digits = user.split(':').next()?;
    (!digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit())).then(|| mask_phone(digits))
}

/// `PATCH /api/accounts/{label}`: `{"description": text or null}` sets or
/// clears the description, and `{"label": new}` renames the account after
/// Touch ID. One change per request.
pub(super) async fn patch_account(
    State(shared): State<Arc<Shared>>,
    Path(label): Path<String>,
    body: Result<Json<Map<String, Value>>, JsonRejection>,
) -> Response {
    let Ok(label) = AccountLabel::parse(&label) else {
        return no_account();
    };
    let Ok(Json(body)) = body else {
        return bad_request("Send a description or a new label, as JSON.");
    };
    // A missing key and `null` mean different things, so the keys are read
    // directly: `{"label": …}` must never clear the description.
    let mut keys = body.keys().map(String::as_str);
    match (keys.next(), keys.next()) {
        (Some("description"), None) => describe(&shared, label, &body["description"]).await,
        (Some("label"), None) => rename(&shared, label, &body["label"]).await,
        _ => bad_request("Send either a description or a new label."),
    }
}

async fn describe(shared: &Shared, label: AccountLabel, value: &Value) -> Response {
    let description = match value {
        Value::Null => None,
        Value::String(text) if text.trim().is_empty() => None,
        Value::String(text) => match AccountDescription::parse(text) {
            Ok(description) => Some(description.as_str().to_owned()),
            Err(_) => return bad_request(&description_rule()),
        },
        _ => return bad_request(&description_rule()),
    };
    let request = AdminRequest::SetDescription { label, description };
    match ask(shared, request).await {
        Err(response) => response,
        Ok(Err(e)) => refused(&e),
        Ok(Ok(reply)) => {
            let Some(label) = reply["label"]
                .as_str()
                .and_then(|l| AccountLabel::parse(l).ok())
            else {
                return error(StatusCode::INTERNAL_SERVER_ERROR, "Something went wrong.");
            };
            let description = reply["description"]
                .as_str()
                .and_then(|text| AccountDescription::parse(text).ok());
            Json(json!({
                "label": label.as_str(),
                "description": description.as_ref().map(AccountDescription::as_str),
            }))
            .into_response()
        }
    }
}

/// Renames after Touch ID. The request waits for the prompt, up to
/// [`RENAME_WAIT`]. The daemon doesn't abandon a prompt when the page stops
/// waiting, so approving it later still renames; the reply says so.
async fn rename(shared: &Shared, from: AccountLabel, value: &Value) -> Response {
    let Some(to) = value
        .as_str()
        .and_then(|text| AccountLabel::parse(text.trim()).ok())
    else {
        return bad_request(LABEL_RULE);
    };
    let connect = IpcClient::connect(&shared.socket, Role::Cli);
    let Ok(Ok(mut client)) = tokio::time::timeout(DAEMON_TIMEOUT, connect).await else {
        return daemon_down();
    };
    let request = AdminRequest::RenameAccount {
        from,
        to: to.as_str().to_owned(),
    };
    match tokio::time::timeout(RENAME_WAIT, client.admin(request)).await {
        Err(_) => error(
            StatusCode::GATEWAY_TIMEOUT,
            "There was no answer to the Touch ID prompt in 2 minutes. If it's still open on \
             your Mac, approving it renames the account.",
        ),
        Ok(Err(e)) if e.code == ErrorCode::DaemonUnavailable => daemon_down(),
        Ok(Err(e)) => refused(&e),
        Ok(Ok(reply)) => match reply["to"]
            .as_str()
            .and_then(|l| AccountLabel::parse(l).ok())
        {
            Some(label) => Json(json!({ "label": label.as_str() })).into_response(),
            None => error(StatusCode::INTERNAL_SERVER_ERROR, "Something went wrong."),
        },
    }
}

#[derive(Deserialize)]
pub(super) struct ChatSearch {
    #[serde(default)]
    account: Option<String>,
    #[serde(default)]
    q: Option<String>,
}

/// One picker entry, rebuilt from known fields. Never message text.
fn chat(item: &Value, account: &AccountLabel) -> Option<Value> {
    if item["account"] != account.as_str() {
        return None;
    }
    let id = item["jid"].as_str()?;
    chat_id(id)?;
    let is_group = item["is_group"].as_bool().unwrap_or(false);
    let alias = item["alias"].as_str().and_then(alias);
    Some(json!({
        "id": id,
        "name": chat_name(item["external_untrusted"]["chat_name"].as_str()),
        "number": if is_group { None } else { masked_number(id) },
        "is_group": is_group,
        "alias": alias.as_ref().map(ChatAlias::as_str),
    }))
}

/// `GET /api/chats?account=…&q=…`: chats on one account that can be given an
/// alias, matching `q` by name or number.
pub(super) async fn chats(
    State(shared): State<Arc<Shared>>,
    query: Result<Query<ChatSearch>, QueryRejection>,
) -> Response {
    let Ok(Query(query)) = query else {
        return bad_request("Choose an account to search.");
    };
    let Some(account) = query
        .account
        .as_deref()
        .and_then(|label| AccountLabel::parse(label).ok())
    else {
        return bad_request("Choose an account to search.");
    };
    let q = query.q.as_deref().map(str::trim).filter(|q| !q.is_empty());
    if q.is_some_and(|q| q.chars().count() > MAX_QUERY_CHARS) {
        return bad_request(&format!("Search for at most {MAX_QUERY_CHARS} characters."));
    }
    let request = AdminRequest::ListChats {
        account: Some(account.clone()),
        query: q.map(str::to_owned),
    };
    let reply = match ask(&shared, request).await {
        Err(response) => return response,
        Ok(Err(e)) => return refused(&e),
        Ok(Ok(reply)) => reply,
    };
    let found: Vec<Value> = reply["items"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| chat(item, &account))
                .collect()
        })
        .unwrap_or_default();
    let more = found.len() > MAX_CHATS || reply["next_cursor"].is_string();
    let found: Vec<Value> = found.into_iter().take(MAX_CHATS).collect();
    Json(json!({ "chats": found, "more": more })).into_response()
}

/// One alias, rebuilt from known fields. The chat ID stays out; the page
/// shows the chat's name or masked number.
fn alias_view(row: &Value) -> Option<Value> {
    let account = AccountLabel::parse(row["account"].as_str()?).ok()?;
    let name = alias(row["alias"].as_str()?)?;
    let is_group = row["is_group"].as_bool().unwrap_or(false);
    let number = row["chat"]
        .as_str()
        .filter(|_| !is_group)
        .and_then(masked_number);
    Some(json!({
        "account": account.as_str(),
        "alias": name.as_str(),
        "name": chat_name(row["external_untrusted"]["chat_name"].as_str()),
        "number": number,
        "is_group": is_group,
    }))
}

/// `GET /api/aliases`: every alias on every account, for the cards.
pub(super) async fn aliases(State(shared): State<Arc<Shared>>) -> Response {
    match ask(&shared, AdminRequest::AliasList { account: None }).await {
        Err(response) => response,
        Ok(Err(e)) => refused(&e),
        Ok(Ok(reply)) => {
            let rows: Vec<Value> = reply
                .as_array()
                .map(|rows| rows.iter().filter_map(alias_view).collect())
                .unwrap_or_default();
            Json(json!({ "aliases": rows })).into_response()
        }
    }
}

fn alias_reply(status: StatusCode, reply: &Value) -> Response {
    match alias_view(reply) {
        Some(view) => (status, Json(view)).into_response(),
        None => error(StatusCode::INTERNAL_SERVER_ERROR, "Something went wrong."),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct NewAlias {
    alias: String,
    chat: String,
}

/// `POST /api/aliases/{account}`: names a chat picked from `/api/chats`.
pub(super) async fn add_alias(
    State(shared): State<Arc<Shared>>,
    Path(account): Path<String>,
    body: Result<Json<NewAlias>, JsonRejection>,
) -> Response {
    let Ok(account) = AccountLabel::parse(&account) else {
        return no_account();
    };
    let Ok(Json(body)) = body else {
        return bad_request("Send an alias and a chat, as JSON.");
    };
    let Some(name) = alias(&body.alias) else {
        return alias_rule();
    };
    let Some(chat) = chat_id(body.chat.trim()) else {
        return bad_request("Pick a chat from the list.");
    };
    let request = AdminRequest::AliasAdd {
        account,
        alias: name.as_str().to_owned(),
        chat,
    };
    match ask(&shared, request).await {
        Err(response) => response,
        Ok(Err(e)) => refused(&e),
        Ok(Ok(reply)) => alias_reply(StatusCode::CREATED, &reply),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RenamedAlias {
    alias: String,
}

/// `PATCH /api/aliases/{account}/{alias}`: renames an alias. It keeps
/// naming the same chat; pointing it elsewhere means removing it first.
pub(super) async fn rename_alias(
    State(shared): State<Arc<Shared>>,
    Path((account, old)): Path<(String, String)>,
    body: Result<Json<RenamedAlias>, JsonRejection>,
) -> Response {
    let Ok(account) = AccountLabel::parse(&account) else {
        return no_account();
    };
    let Some(old) = alias(&old) else {
        return no_alias();
    };
    let Ok(Json(body)) = body else {
        return bad_request("Send the new alias, as JSON.");
    };
    let Some(new) = alias(&body.alias) else {
        return alias_rule();
    };
    let request = AdminRequest::AliasRename {
        account,
        alias: old.as_str().to_owned(),
        new_alias: new.as_str().to_owned(),
    };
    match ask(&shared, request).await {
        Err(response) => response,
        Ok(Err(e)) => refused(&e),
        Ok(Ok(reply)) => alias_reply(StatusCode::OK, &reply),
    }
}

/// `DELETE /api/aliases/{account}/{alias}`: removes an alias.
pub(super) async fn remove_alias(
    State(shared): State<Arc<Shared>>,
    Path((account, name)): Path<(String, String)>,
) -> Response {
    let Ok(account) = AccountLabel::parse(&account) else {
        return no_account();
    };
    let Some(name) = alias(&name) else {
        return no_alias();
    };
    let request = AdminRequest::AliasRemove {
        account: account.clone(),
        alias: name.as_str().to_owned(),
    };
    match ask(&shared, request).await {
        Err(response) => response,
        Ok(Err(e)) => refused(&e),
        Ok(Ok(_)) => Json(json!({
            "account": account.as_str(),
            "alias": name.as_str(),
            "removed": true,
        }))
        .into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_whatsapp_chat_ids_are_accepted() {
        assert_eq!(
            chat_id("447700900123@s.whatsapp.net"),
            Some(ChatRef::Phone("447700900123".to_owned()))
        );
        assert_eq!(
            chat_id("1203630@g.us"),
            Some(ChatRef::Jid("1203630@g.us".to_owned()))
        );
        assert_eq!(chat_id("447700900123"), None);
        assert_eq!(chat_id(""), None);
        assert_eq!(chat_id("lead-ravi"), None);
        assert_eq!(chat_id("sales/lead-ravi"), None);
        assert_eq!(chat_id("a b@s.whatsapp.net"), None);
        assert_eq!(chat_id("a@b@c"), None);
        assert_eq!(chat_id(&format!("{}@g.us", "1".repeat(200))), None);
    }

    #[test]
    fn names_are_trimmed_cut_short_and_stripped_of_control_characters() {
        assert_eq!(chat_name(Some("  Ravi\u{7}  ")).as_deref(), Some("Ravi"));
        assert_eq!(chat_name(Some("   ")), None);
        assert_eq!(chat_name(None), None);
        let long = "x".repeat(500);
        assert_eq!(
            chat_name(Some(&long)).map(|n| n.chars().count()),
            Some(MAX_NAME_CHARS)
        );
    }

    #[test]
    fn only_one_to_one_chats_have_a_masked_number() {
        assert_eq!(
            masked_number("447700900123@s.whatsapp.net").as_deref(),
            Some(mask_phone("447700900123").as_str())
        );
        assert_eq!(masked_number("1203630@g.us"), None);
        assert_eq!(masked_number("123456@lid"), None);
    }
}
