//! Pure mapping from library message types to domain inputs.
//!
//! Deletes and edits are honored only when the stanza proves the right to make
//! them, because a forged one could destroy someone else's message.

use wa_domain::{
    AccountLabel, IncomingMessage, MediaMeta, MessageKind, Mutation, Origin, SessionInput,
};
use whatsapp_rust::buffa::Message as _;
use whatsapp_rust::prelude::*;
use whatsapp_rust::wacore::types::message::EditAttribute;

type ProtocolType = wa::message::protocol_message::Type;

/// This account's own JIDs, used to attribute messages in history.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct OwnIdentity {
    pub pn: Option<String>,
    pub lid: Option<String>,
}

fn is_excluded_chat(chat: &str) -> bool {
    chat == "status@broadcast" || chat.ends_with("@newsletter")
}

struct Content {
    kind: MessageKind,
    text: Option<String>,
    quoted_id: Option<String>,
    media: Option<MediaMeta>,
}

fn quoted(context: &MessageField<wa::ContextInfo>) -> Option<String> {
    context.as_option().and_then(|c| c.stanza_id.clone())
}

/// Copies only what a download needs. Captions, thumbnails, and quoted messages
/// stay out of the stored reference, so a revoke or edit can't leave them behind.
macro_rules! download_fields {
    ($source:expr, $kind:ty) => {{
        let mut kept = <$kind>::default();
        kept.url = $source.url.clone();
        kept.mimetype = $source.mimetype.clone();
        kept.file_sha256 = $source.file_sha256.clone();
        kept.file_length = $source.file_length;
        kept.media_key = $source.media_key.clone();
        kept.file_enc_sha256 = $source.file_enc_sha256.clone();
        kept.direct_path = $source.direct_path.clone();
        kept.media_key_timestamp = $source.media_key_timestamp;
        MessageField::some(kept)
    }};
}

fn media_meta(mime: Option<&str>, size: Option<u64>, carrier: wa::Message) -> Option<MediaMeta> {
    Some(MediaMeta {
        mime: mime.unwrap_or("application/octet-stream").to_owned(),
        size: size.unwrap_or(0),
        media_ref: carrier.encode_to_vec(),
    })
}

fn carrier_with(set: impl FnOnce(&mut wa::Message)) -> wa::Message {
    let mut carrier = wa::Message::default();
    set(&mut carrier);
    carrier
}

#[allow(clippy::field_reassign_with_default)] // Generated protobuf types.
fn read_content(message: &wa::Message) -> Content {
    if message.is_view_once() {
        return Content {
            kind: MessageKind::ViewOnce,
            text: None,
            quoted_id: None,
            media: None,
        };
    }
    let base = message.get_base_message();
    let text = base
        .text_content()
        .or_else(|| base.get_caption())
        .map(str::to_owned);
    let (kind, quoted_id, media) = if let Some(m) = base.image_message.as_option() {
        let carrier =
            carrier_with(|c| c.image_message = download_fields!(m, wa::message::ImageMessage));
        (
            MessageKind::Image,
            quoted(&m.context_info),
            media_meta(m.mimetype.as_deref(), m.file_length, carrier),
        )
    } else if let Some(m) = base.video_message.as_option() {
        let carrier =
            carrier_with(|c| c.video_message = download_fields!(m, wa::message::VideoMessage));
        (
            MessageKind::Video,
            quoted(&m.context_info),
            media_meta(m.mimetype.as_deref(), m.file_length, carrier),
        )
    } else if let Some(m) = base.audio_message.as_option() {
        let carrier =
            carrier_with(|c| c.audio_message = download_fields!(m, wa::message::AudioMessage));
        (
            MessageKind::Audio,
            quoted(&m.context_info),
            media_meta(m.mimetype.as_deref(), m.file_length, carrier),
        )
    } else if let Some(m) = base.document_message.as_option() {
        let carrier = carrier_with(|c| {
            c.document_message = download_fields!(m, wa::message::DocumentMessage)
        });
        (
            MessageKind::Document,
            quoted(&m.context_info),
            media_meta(m.mimetype.as_deref(), m.file_length, carrier),
        )
    } else if let Some(m) = base.sticker_message.as_option() {
        let carrier =
            carrier_with(|c| c.sticker_message = download_fields!(m, wa::message::StickerMessage));
        (
            MessageKind::Sticker,
            quoted(&m.context_info),
            media_meta(m.mimetype.as_deref(), m.file_length, carrier),
        )
    } else if base.location_message.is_set() {
        (MessageKind::Location, None, None)
    } else if base.contact_message.is_set() {
        (MessageKind::Contact, None, None)
    } else if let Some(m) = base.extended_text_message.as_option() {
        (MessageKind::Text, quoted(&m.context_info), None)
    } else if base.conversation.is_some() {
        (MessageKind::Text, None, None)
    } else {
        (MessageKind::Other, None, None)
    };
    Content {
        kind,
        text,
        quoted_id,
        media,
    }
}

fn map_protocol(
    account: &AccountLabel,
    p: &wa::message::ProtocolMessage,
    info: &MessageInfo,
) -> SessionInput {
    let chat = info.source.chat.to_string();
    let stanza_sender = info.source.sender.to_string();
    let key = p.key.as_option();
    let target = key.and_then(|k| k.id.clone()).filter(|id| !id.is_empty());
    let by_author = key.and_then(|k| k.from_me) == Some(true);
    match p.r#type {
        Some(ProtocolType::REVOKE) => {
            let Some(target) = target else {
                return SessionInput::Ignored;
            };
            if info.source.is_group
                && key
                    .and_then(|k| k.remote_jid.as_deref())
                    .is_some_and(|remote| {
                        remote.parse::<Jid>().ok().as_ref() != Some(&info.source.chat)
                    })
            {
                return SessionInput::Ignored;
            }
            let author = if by_author {
                stanza_sender
            } else if info.source.is_group && info.edit == EditAttribute::AdminRevoke {
                // The adapter confirms admin rights before committing this.
                match key.and_then(|k| k.participant.clone()) {
                    Some(participant) => participant,
                    None => return SessionInput::Ignored,
                }
            } else {
                return SessionInput::Ignored;
            };
            SessionInput::Mutation(Mutation::Revoke {
                account: account.clone(),
                chat,
                sender: author,
                target_id: target,
            })
        }
        Some(ProtocolType::MESSAGE_EDIT) => {
            let new_text = p.edited_message.as_option().and_then(|m| {
                let base = m.get_base_message();
                base.text_content().or_else(|| base.get_caption())
            });
            match (target, new_text) {
                (Some(target), Some(text)) if by_author => SessionInput::Mutation(Mutation::Edit {
                    account: account.clone(),
                    chat,
                    sender: stanza_sender,
                    target_id: target,
                    text: text.to_owned(),
                }),
                _ => SessionInput::Ignored,
            }
        }
        // Group members can't be trusted to set the timer for everyone's
        // messages. Each group message carries its own.
        Some(ProtocolType::EphemeralSetting) if info.source.is_group => SessionInput::Ignored,
        Some(ProtocolType::EphemeralSetting) => SessionInput::Mutation(Mutation::ChatTimer {
            account: account.clone(),
            chat,
            secs: p.ephemeral_expiration.filter(|secs| *secs > 0),
        }),
        _ => SessionInput::Ignored,
    }
}

/// A delete of someone else's message, claimed by a group admin. The stanza
/// attribute alone doesn't prove the sender is an admin.
pub fn is_admin_revoke(m: &InboundMessage) -> bool {
    let info = m.info.as_ref();
    let Some(p) = m.message.get_base_message().protocol_message.as_option() else {
        return false;
    };
    let key = p.key.as_option();
    p.r#type == Some(ProtocolType::REVOKE)
        && info.source.is_group
        && info.edit == EditAttribute::AdminRevoke
        && key.and_then(|k| k.from_me) != Some(true)
        && key.and_then(|k| k.participant.as_ref()).is_some()
}

fn chat_alt(info: &MessageInfo) -> Option<String> {
    if info.source.is_group {
        return None;
    }
    let alt = if info.source.is_from_me {
        info.source.recipient_alt.as_ref()
    } else {
        info.source.sender_alt.as_ref()
    };
    alt.map(ToString::to_string)
}

fn push_name(info: &MessageInfo) -> Option<String> {
    let name = info.push_name.as_str();
    (!name.is_empty()).then(|| name.to_owned())
}

/// Maps one decrypted message. Alternate JIDs come only from stanza attributes
/// set by the server, never from decrypted content, because a learned mapping
/// can widen the send allowlist.
pub fn map_inbound(
    account: &AccountLabel,
    m: &InboundMessage,
    origin: BatchOrigin,
) -> SessionInput {
    let origin = match origin {
        BatchOrigin::Live => Origin::Live,
        BatchOrigin::OfflineDrain => Origin::Offline,
    };
    map_with_origin(account, m, origin)
}

/// Same as [`map_inbound`], for a message whose origin the caller already knows.
pub fn map_with_origin(account: &AccountLabel, m: &InboundMessage, origin: Origin) -> SessionInput {
    let info = m.info.as_ref();
    let chat = info.source.chat.to_string();
    if is_excluded_chat(&chat) {
        return SessionInput::Ignored;
    }
    let base = m.message.get_base_message();
    if let Some(p) = base.protocol_message.as_option() {
        return map_protocol(account, p, info);
    }
    let content = read_content(&m.message);
    SessionInput::Message(IncomingMessage {
        account: account.clone(),
        chat,
        chat_alt: chat_alt(info),
        sender: info.source.sender.to_string(),
        sender_alt: info.source.sender_alt.as_ref().map(ToString::to_string),
        id: info.id.to_string(),
        ts_ms: info.timestamp.timestamp_millis(),
        from_me: info.source.is_from_me,
        is_group: info.source.is_group,
        display_name: push_name(info),
        kind: content.kind,
        text: content.text,
        quoted_id: content.quoted_id,
        media: content.media,
        origin,
        ephemeral_secs: m.ephemeral_expiration.filter(|secs| *secs > 0),
    })
}

/// A placeholder for a message that could not be decrypted.
pub fn map_undecryptable(account: &AccountLabel, info: &MessageInfo) -> SessionInput {
    let chat = info.source.chat.to_string();
    if is_excluded_chat(&chat) {
        return SessionInput::Ignored;
    }
    SessionInput::Message(IncomingMessage {
        account: account.clone(),
        chat,
        chat_alt: chat_alt(info),
        sender: info.source.sender.to_string(),
        sender_alt: info.source.sender_alt.as_ref().map(ToString::to_string),
        id: info.id.to_string(),
        ts_ms: info.timestamp.timestamp_millis(),
        from_me: info.source.is_from_me,
        is_group: info.source.is_group,
        display_name: push_name(info),
        kind: MessageKind::Undecryptable,
        text: None,
        quoted_id: None,
        media: None,
        origin: if info.is_offline {
            Origin::Offline
        } else {
            Origin::Live
        },
        ephemeral_secs: None,
    })
}

fn own_jid(own: &OwnIdentity, chat: &str) -> Option<String> {
    if chat.ends_with("@lid") {
        own.lid.clone().or_else(|| own.pn.clone())
    } else {
        own.pn.clone().or_else(|| own.lid.clone())
    }
}

/// Maps a history conversation. Rows without a provable author are skipped so
/// they can't later collide with a real message's dedupe key.
pub fn map_history(
    account: &AccountLabel,
    own: &OwnIdentity,
    conversation: &wa::Conversation,
) -> Vec<SessionInput> {
    let chat = conversation.id.clone();
    if is_excluded_chat(&chat) {
        return Vec::new();
    }
    let is_group = chat.ends_with("@g.us");
    let group_name = conversation
        .name
        .as_ref()
        .or(conversation.display_name.as_ref())
        .filter(|name| is_group && !name.is_empty())
        .map(|name| {
            SessionInput::Mutation(Mutation::ChatName {
                account: account.clone(),
                chat: chat.clone(),
                name: name.clone(),
            })
        });
    let messages = conversation.messages.iter().filter_map(|item| {
        let web = item.message.as_option()?;
        let key = web.key.as_option()?;
        let id = key.id.clone().filter(|id| !id.is_empty())?;
        let message = web.message.as_option()?;
        if message.get_base_message().protocol_message.is_set() {
            return None;
        }
        let from_me = key.from_me == Some(true);
        let sender = if from_me {
            own_jid(own, &chat)?
        } else if is_group {
            web.participant
                .clone()
                .or_else(|| key.participant.clone())?
        } else {
            chat.clone()
        };
        let content = read_content(message);
        let ts_ms = web
            .message_timestamp
            .and_then(|secs| i64::try_from(secs).ok())
            .map_or(0, |secs| secs.saturating_mul(1000));
        Some(SessionInput::Message(IncomingMessage {
            account: account.clone(),
            chat: chat.clone(),
            chat_alt: None,
            sender,
            sender_alt: None,
            id,
            ts_ms,
            from_me,
            is_group,
            display_name: web.push_name.clone().filter(|name| !name.is_empty()),
            kind: content.kind,
            text: content.text,
            quoted_id: content.quoted_id,
            media: content.media,
            origin: Origin::History,
            ephemeral_secs: web.ephemeral_duration.filter(|secs| *secs > 0),
        }))
    });
    group_name.into_iter().chain(messages).collect()
}
