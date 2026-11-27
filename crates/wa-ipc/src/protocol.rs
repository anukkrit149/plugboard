//! The versioned protocol between the daemon, MCP bridges, and the CLI.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt;
use wa_domain::{AccountLabel, ChatRef, EventFilter, SendMode, Seq};

pub const IPC_VERSION: u32 = 5;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "role")]
pub enum Role {
    Bridge { grant_token: Option<String> },
    Cli,
}

impl fmt::Debug for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Bridge { grant_token } => f
                .debug_struct("Bridge")
                .field("has_token", &grant_token.is_some())
                .finish(),
            Self::Cli => f.write_str("Cli"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    pub version: u32,
    pub role: Role,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HelloReply {
    Ok,
    Refused(IpcError),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    NotConnected,
    Forbidden,
    VersionMismatch,
    AccountNotGranted,
    SubscriptionBusy,
    RateLimited,
    NotFound,
    Invalid,
    Unavailable,
    AuthDenied,
    TooLarge,
    DaemonUnavailable,
    Internal,
    /// A chat alias that doesn't exist on an account the caller may use.
    UnknownAlias,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[error("{message}")]
pub struct IpcError {
    pub code: ErrorCode,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<u64>,
}

impl IpcError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            retry_after_ms: None,
        }
    }
}

/// Requests an agent can make. Nothing here can approve, grant, unlink, or
/// change policy.
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "method")]
pub enum BridgeRequest {
    ListAccounts,
    ListChats {
        account: Option<AccountLabel>,
        query: Option<String>,
        limit: Option<u32>,
        cursor: Option<String>,
    },
    GetMessages {
        account: AccountLabel,
        chat: ChatRef,
        limit: Option<u32>,
        cursor: Option<String>,
    },
    SearchMessages {
        query: String,
        account: Option<AccountLabel>,
        chat: Option<ChatRef>,
        limit: Option<u32>,
    },
    GetContact {
        account: AccountLabel,
        contact: ChatRef,
    },
    DownloadMedia {
        account: AccountLabel,
        chat: ChatRef,
        message_id: String,
    },
    CreateSubscription {
        name: String,
        filter: EventFilter,
    },
    ListSubscriptions,
    DeleteSubscription {
        name: String,
    },
    WaitForEvents {
        subscription: String,
        holder: String,
        ack_through: Option<Seq>,
        timeout_seconds: Option<u64>,
    },
    GetEvents {
        subscription: String,
        holder: String,
        ack_through: Option<Seq>,
    },
    PeekSubscription {
        subscription: String,
    },
    /// Blocks until events newer than `after_seq` match. Takes no lease.
    WatchSubscription {
        subscription: String,
        after_seq: Seq,
        timeout_seconds: Option<u64>,
    },
    SendMessage {
        account: AccountLabel,
        chat: ChatRef,
        text: String,
    },
    GetSendStatus {
        outbox_id: i64,
    },
    LinkAccount {
        label: AccountLabel,
    },
}

/// Owner commands from the terminal.
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "method")]
pub enum AdminRequest {
    AddAccount {
        label: AccountLabel,
        phone: Option<String>,
    },
    Login {
        label: AccountLabel,
        use_phone: bool,
    },
    Logout {
        label: AccountLabel,
    },
    Connect {
        project: String,
        accounts: Vec<AccountLabel>,
        allow_send: bool,
    },
    /// Issues a new token for the project's grant, for re-registration.
    RotateGrant {
        project: String,
    },
    Disconnect {
        project: String,
    },
    /// Renames an account (Touch ID). Everything stored under the old label
    /// follows the new one, including grants, so connected projects keep
    /// working. `to` is raw text, so the daemon can refuse bad input with a
    /// clear error.
    RenameAccount {
        from: AccountLabel,
        to: String,
    },
    /// Restarts an account stopped as replaced or outdated.
    Reconnect {
        label: AccountLabel,
    },
    /// Finds chats on any account, for choosing allowlist entries.
    ListChats {
        account: Option<AccountLabel>,
        query: Option<String>,
    },
    /// Sets an account's description, or clears it with `None` or empty text.
    /// Raw text, so the daemon can refuse bad input with a clear error.
    SetDescription {
        label: AccountLabel,
        description: Option<String>,
    },
    /// Names a chat Plugboard has already seen. No Touch ID: an alias never
    /// changes who can be messaged. The alias is raw text, so the daemon can
    /// refuse bad input with a clear error.
    AliasAdd {
        account: AccountLabel,
        alias: String,
        chat: ChatRef,
    },
    /// Renames an alias. It keeps pointing at the same chat.
    AliasRename {
        account: AccountLabel,
        alias: String,
        new_alias: String,
    },
    AliasRemove {
        account: AccountLabel,
        alias: String,
    },
    AliasList {
        account: Option<AccountLabel>,
    },
    /// Per-account status, linked number, and counts. Never message content.
    Status,
    /// Streams `account.status_changed` and `account.counts_changed` notices
    /// until the client disconnects. Metadata only: no text, names, or IDs.
    Watch,
    OutboxList,
    OutboxApprove {
        id: i64,
    },
    OutboxDeny {
        id: i64,
    },
    SetSendMode {
        account: AccountLabel,
        mode: SendMode,
    },
    AllowlistAdd {
        account: AccountLabel,
        chat: ChatRef,
    },
    AllowlistRemove {
        account: AccountLabel,
        chat: ChatRef,
    },
    SubscriptionAdd {
        project: String,
        name: String,
        filter: EventFilter,
    },
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestBody {
    Bridge(BridgeRequest),
    Admin(AdminRequest),
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Request {
    pub id: u64,
    pub body: RequestBody,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResponseBody {
    Ok(Value),
    Err(IpcError),
    /// An intermediate update on a streaming request.
    Event(Value),
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Response {
    pub id: u64,
    pub body: ResponseBody,
}
