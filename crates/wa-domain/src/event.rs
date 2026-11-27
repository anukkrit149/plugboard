use crate::ids::{AccountLabel, ChatRef, DomainError, Seq};
use crate::message::MessageView;
use crate::status::AccountStatus;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
pub enum EventType {
    #[serde(rename = "message.received")]
    MessageReceived,
    #[serde(rename = "message.updated")]
    MessageUpdated,
    #[serde(rename = "account.status_changed")]
    AccountStatusChanged,
}

/// Every `None` field matches everything. Fields combine with AND; values within a field with OR.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct EventFilter {
    pub accounts: Option<Vec<AccountLabel>>,
    /// Phone numbers, JIDs, or owner-made chat aliases (`alias` or `account/alias`).
    pub chats: Option<Vec<ChatRef>>,
    /// Phone numbers, JIDs, or owner-made chat aliases (`alias` or `account/alias`).
    pub senders: Option<Vec<ChatRef>>,
    pub types: Option<Vec<EventType>>,
}

/// What a filter needs to know about one event. Aliases are every known name for the chat/sender.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct EventFacts {
    pub account: AccountLabel,
    pub event_type: EventType,
    pub chat_aliases: Vec<String>,
    pub sender_aliases: Vec<String>,
}

impl fmt::Debug for EventFacts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EventFacts")
            .field("account", &self.account)
            .field("event_type", &self.event_type)
            .field("chat_aliases", &self.chat_aliases.len())
            .field("sender_aliases", &self.sender_aliases.len())
            .finish()
    }
}

fn any_alias(refs: &[ChatRef], aliases: &[String]) -> bool {
    refs.iter()
        .any(|r| aliases.iter().any(|a| r.matches_alias(a)))
}

impl EventFilter {
    pub fn matches(&self, facts: &EventFacts) -> bool {
        self.accounts
            .as_ref()
            .is_none_or(|v| v.contains(&facts.account))
            && self
                .types
                .as_ref()
                .is_none_or(|v| v.contains(&facts.event_type))
            && self
                .chats
                .as_ref()
                .is_none_or(|v| any_alias(v, &facts.chat_aliases))
            && self
                .senders
                .as_ref()
                .is_none_or(|v| any_alias(v, &facts.sender_aliases))
    }

    /// Rejects any field given as an empty list (use `None` for "everything").
    pub fn validate(&self) -> Result<(), DomainError> {
        let empty = self.accounts.as_ref().is_some_and(Vec::is_empty)
            || self.chats.as_ref().is_some_and(Vec::is_empty)
            || self.senders.as_ref().is_some_and(Vec::is_empty)
            || self.types.as_ref().is_some_and(Vec::is_empty);
        if empty {
            Err(DomainError::InvalidFilter)
        } else {
            Ok(())
        }
    }

    /// Channel subscriptions must narrow to specific chats or senders.
    pub fn validate_for_channel(&self) -> Result<(), DomainError> {
        self.validate()?;
        if self.chats.is_none() && self.senders.is_none() {
            return Err(DomainError::ChannelFilterRequired);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct EventRecord {
    pub seq: Seq,
    pub event_type: EventType,
    pub account: AccountLabel,
    pub ts_ms: i64,
    pub message: Option<MessageView>,
    pub status: Option<AccountStatus>,
}
