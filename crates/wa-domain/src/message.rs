use crate::ids::AccountLabel;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::fmt;

/// Prints a placeholder for sensitive strings (text, names, JIDs embedding phone numbers).
struct Redacted;

impl fmt::Debug for Redacted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

fn opt(v: &Option<String>) -> Option<Redacted> {
    v.as_ref().map(|_| Redacted)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MessageKind {
    Text,
    Image,
    Video,
    Audio,
    Document,
    Sticker,
    Location,
    Contact,
    ViewOnce,
    Undecryptable,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    Live,
    Offline,
    History,
    Recovered,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ContentState {
    Present,
    Revoked,
    Expired,
    ViewOnce,
    Undecryptable,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct MediaMeta {
    pub mime: String,
    pub size: u64,
    pub media_ref: Vec<u8>,
}

impl fmt::Debug for MediaMeta {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MediaMeta")
            .field("mime", &self.mime)
            .field("size", &self.size)
            .field("media_ref", &Redacted)
            .finish()
    }
}

#[derive(Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct IncomingMessage {
    pub account: AccountLabel,
    pub chat: String,
    pub chat_alt: Option<String>,
    pub sender: String,
    pub sender_alt: Option<String>,
    pub id: String,
    pub ts_ms: i64,
    pub from_me: bool,
    pub is_group: bool,
    pub display_name: Option<String>,
    pub kind: MessageKind,
    pub text: Option<String>,
    pub quoted_id: Option<String>,
    pub media: Option<MediaMeta>,
    pub origin: Origin,
    pub ephemeral_secs: Option<u32>,
}

impl fmt::Debug for IncomingMessage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IncomingMessage")
            .field("account", &self.account)
            .field("chat", &Redacted)
            .field("chat_alt", &opt(&self.chat_alt))
            .field("sender", &Redacted)
            .field("sender_alt", &opt(&self.sender_alt))
            .field("id", &self.id)
            .field("ts_ms", &self.ts_ms)
            .field("from_me", &self.from_me)
            .field("is_group", &self.is_group)
            .field("display_name", &opt(&self.display_name))
            .field("kind", &self.kind)
            .field("text", &opt(&self.text))
            .field("quoted_id", &self.quoted_id)
            .field("media", &self.media)
            .field("origin", &self.origin)
            .field("ephemeral_secs", &self.ephemeral_secs)
            .finish()
    }
}

#[derive(Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub enum Mutation {
    Revoke {
        account: AccountLabel,
        chat: String,
        sender: String,
        target_id: String,
    },
    Edit {
        account: AccountLabel,
        chat: String,
        sender: String,
        target_id: String,
        text: String,
    },
    ChatTimer {
        account: AccountLabel,
        chat: String,
        secs: Option<u32>,
    },
    /// A group's subject, from history sync. Written by a person, so untrusted.
    ChatName {
        account: AccountLabel,
        chat: String,
        name: String,
    },
}

impl fmt::Debug for Mutation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Revoke {
                account, target_id, ..
            } => f
                .debug_struct("Revoke")
                .field("account", account)
                .field("chat", &Redacted)
                .field("sender", &Redacted)
                .field("target_id", target_id)
                .finish(),
            Self::Edit {
                account, target_id, ..
            } => f
                .debug_struct("Edit")
                .field("account", account)
                .field("chat", &Redacted)
                .field("sender", &Redacted)
                .field("target_id", target_id)
                .field("text", &Redacted)
                .finish(),
            Self::ChatTimer { account, secs, .. } => f
                .debug_struct("ChatTimer")
                .field("account", account)
                .field("chat", &Redacted)
                .field("secs", secs)
                .finish(),
            Self::ChatName { account, .. } => f
                .debug_struct("ChatName")
                .field("account", account)
                .field("chat", &Redacted)
                .field("name", &Redacted)
                .finish(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub enum SessionInput {
    Message(IncomingMessage),
    Mutation(Mutation),
    Ignored,
}

/// Text authored by third parties. Consumers must treat it as untrusted.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ExternalContent {
    pub display_name: Option<String>,
    pub text: Option<String>,
    pub chat_name: Option<String>,
}

impl fmt::Debug for ExternalContent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExternalContent")
            .field("display_name", &opt(&self.display_name))
            .field("text", &opt(&self.text))
            .field("chat_name", &opt(&self.chat_name))
            .finish()
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct MessageView {
    pub account: AccountLabel,
    pub chat: String,
    pub sender: String,
    pub id: String,
    pub ts_ms: i64,
    pub from_me: bool,
    pub kind: MessageKind,
    pub state: ContentState,
    pub external_untrusted: ExternalContent,
}

impl fmt::Debug for MessageView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MessageView")
            .field("account", &self.account)
            .field("chat", &Redacted)
            .field("sender", &Redacted)
            .field("id", &self.id)
            .field("ts_ms", &self.ts_ms)
            .field("from_me", &self.from_me)
            .field("kind", &self.kind)
            .field("state", &self.state)
            .field("external_untrusted", &self.external_untrusted)
            .finish()
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ChatView {
    pub account: AccountLabel,
    pub jid: String,
    pub is_group: bool,
    pub last_message_ms: Option<i64>,
    pub external_untrusted: ExternalContent,
}

impl fmt::Debug for ChatView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChatView")
            .field("account", &self.account)
            .field("jid", &Redacted)
            .field("is_group", &self.is_group)
            .field("last_message_ms", &self.last_message_ms)
            .field("external_untrusted", &self.external_untrusted)
            .finish()
    }
}
