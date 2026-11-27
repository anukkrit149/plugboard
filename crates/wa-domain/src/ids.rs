use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::fmt;

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, thiserror::Error,
)]
pub enum DomainError {
    #[error("invalid account label")]
    InvalidLabel,
    #[error("invalid chat reference")]
    InvalidChatRef,
    #[error("invalid event filter")]
    InvalidFilter,
    #[error("channel filter must name at least one chat or sender")]
    ChannelFilterRequired,
    #[error("invalid account description")]
    InvalidDescription,
    #[error("invalid chat alias")]
    InvalidAlias,
}

/// Account label matching `^[a-z0-9][a-z0-9_-]{0,31}$`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "String", into = "String")]
#[schemars(with = "String")]
pub struct AccountLabel(String);

impl AccountLabel {
    pub fn parse(raw: &str) -> Result<Self, DomainError> {
        let mut chars = raw.chars();
        let first_ok = chars
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
        let rest_ok =
            chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-');
        if first_ok && rest_ok && raw.len() <= 32 {
            Ok(Self(raw.to_owned()))
        } else {
            Err(DomainError::InvalidLabel)
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for AccountLabel {
    type Error = DomainError;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(&value)
    }
}

impl From<AccountLabel> for String {
    fn from(value: AccountLabel) -> Self {
        value.0
    }
}

impl fmt::Display for AccountLabel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The longest account description, in characters.
pub const MAX_DESCRIPTION_CHARS: usize = 280;

/// An owner-written note on what an account is for, such as "Inbound leads
/// from Instagram ads". One line of 1 to 280 characters after trimming, with
/// no control or text-direction characters, so it reads the same in a
/// terminal, on the dashboard, and to an agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "String", into = "String")]
#[schemars(with = "String")]
pub struct AccountDescription(String);

impl AccountDescription {
    pub fn parse(raw: &str) -> Result<Self, DomainError> {
        let text = raw.trim();
        let clean = !text.chars().any(|c| {
            c.is_control() || matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
        });
        let length = text.chars().count();
        if clean && (1..=MAX_DESCRIPTION_CHARS).contains(&length) {
            Ok(Self(text.to_owned()))
        } else {
            Err(DomainError::InvalidDescription)
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for AccountDescription {
    type Error = DomainError;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(&value)
    }
}

impl From<AccountDescription> for String {
    fn from(value: AccountDescription) -> Self {
        value.0
    }
}

/// The longest chat alias, in characters.
pub const MAX_ALIAS_CHARS: usize = 32;

/// An owner-chosen name for a chat, such as `lead-ravi`: lowercase letters,
/// digits, and hyphens, 1 to 32 characters, starting with a letter. The
/// leading letter keeps it apart from phone numbers, and the missing `@`
/// keeps it apart from JIDs.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "String", into = "String")]
#[schemars(with = "String")]
pub struct ChatAlias(String);

impl ChatAlias {
    pub fn parse(raw: &str) -> Result<Self, DomainError> {
        let mut chars = raw.chars();
        let first_ok = chars.next().is_some_and(|c| c.is_ascii_lowercase());
        let rest_ok = chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
        if first_ok && rest_ok && raw.len() <= MAX_ALIAS_CHARS {
            Ok(Self(raw.to_owned()))
        } else {
            Err(DomainError::InvalidAlias)
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for ChatAlias {
    type Error = DomainError;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(&value)
    }
}

impl From<ChatAlias> for String {
    fn from(value: ChatAlias) -> Self {
        value.0
    }
}

impl fmt::Display for ChatAlias {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

const PHONE_JID_SUFFIX: &str = "@s.whatsapp.net";

/// A reference to a chat or person: a normalized phone number (digits only), a
/// raw JID, or an owner-made alias. Serializes as a plain string. `Debug` never
/// prints the value.
///
/// Parsing: a value with `@` is a JID, a value of digits (optionally with `+`,
/// spaces, `-`, and brackets) is a phone number, and anything matching the
/// alias pattern is an alias, optionally written `account/alias`. Only the
/// daemon turns an alias into a chat, after it has checked the grant.
#[derive(Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "String", into = "String")]
#[schemars(with = "String")]
pub enum ChatRef {
    Phone(String),
    Jid(String),
    Alias {
        /// Set when written `account/alias`.
        account: Option<AccountLabel>,
        alias: ChatAlias,
    },
}

impl ChatRef {
    pub fn parse(raw: &str) -> Result<Self, DomainError> {
        let raw = raw.trim();
        if let Some(user) = raw.strip_suffix(PHONE_JID_SUFFIX)
            && is_digits(user)
        {
            return Ok(Self::Phone(user.to_owned()));
        }
        if let Some((user, server)) = raw.split_once('@') {
            if user.is_empty() || server.is_empty() || raw.chars().any(char::is_whitespace) {
                return Err(DomainError::InvalidChatRef);
            }
            return Ok(Self::Jid(raw.to_owned()));
        }
        let digits: String = raw
            .chars()
            .filter(|c| !matches!(c, '+' | ' ' | '-' | '(' | ')'))
            .collect();
        if is_digits(&digits) {
            return Ok(Self::Phone(digits));
        }
        let (account, alias) = match raw.split_once('/') {
            Some((account, alias)) => (
                Some(AccountLabel::parse(account).map_err(|_| DomainError::InvalidChatRef)?),
                alias,
            ),
            None => (None, raw),
        };
        let alias = ChatAlias::parse(alias).map_err(|_| DomainError::InvalidChatRef)?;
        Ok(Self::Alias { account, alias })
    }

    /// True when `alias` (a bare number or a JID) names this reference. An
    /// owner-made alias never matches: it must be resolved to a chat first.
    pub fn matches_alias(&self, alias: &str) -> bool {
        match self {
            Self::Jid(jid) => jid == alias,
            Self::Phone(number) => {
                alias == number
                    || alias
                        .strip_suffix(PHONE_JID_SUFFIX)
                        .is_some_and(|user| user == number)
            }
            Self::Alias { .. } => false,
        }
    }

    pub fn is_alias(&self) -> bool {
        matches!(self, Self::Alias { .. })
    }
}

fn is_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

impl TryFrom<String> for ChatRef {
    type Error = DomainError;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(&value)
    }
}

impl From<ChatRef> for String {
    fn from(value: ChatRef) -> Self {
        match value {
            ChatRef::Phone(s) | ChatRef::Jid(s) => s,
            ChatRef::Alias {
                account: Some(account),
                alias,
            } => format!("{account}/{alias}"),
            ChatRef::Alias {
                account: None,
                alias,
            } => alias.into(),
        }
    }
}

impl fmt::Debug for ChatRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Phone(_) => f.write_str("ChatRef::Phone(<redacted>)"),
            Self::Jid(_) => f.write_str("ChatRef::Jid(<redacted>)"),
            Self::Alias { .. } => f.write_str("ChatRef::Alias(<redacted>)"),
        }
    }
}

/// Monotonic event sequence number.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
pub struct Seq(pub i64);
