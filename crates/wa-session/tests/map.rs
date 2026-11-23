// Protobuf and library structs are built by assigning fields to a default.
#![allow(clippy::field_reassign_with_default)]

use std::sync::Arc;
use wa_domain::{AccountLabel, MessageKind, Mutation, Origin, SessionInput};
use wa_session::real::{OwnIdentity, map_history, map_inbound, map_undecryptable};
use whatsapp_rust::prelude::*;
use whatsapp_rust::wacore::types::message::{EditAttribute, MessageSource};

const PEER: &str = "15551234567@s.whatsapp.net";
const PEER_LID: &str = "987654321@lid";
const ME: &str = "15550000000@s.whatsapp.net";
const GROUP: &str = "120363000000@g.us";
const MEMBER: &str = "15557777777@s.whatsapp.net";
const ADMIN: &str = "15558888888@s.whatsapp.net";

fn work() -> AccountLabel {
    AccountLabel::parse("work").unwrap()
}

fn jid(s: &str) -> Jid {
    s.parse().unwrap()
}

fn info(chat: &str, sender: &str, from_me: bool) -> MessageInfo {
    let mut info = MessageInfo::default();
    info.source = MessageSource {
        chat: jid(chat),
        sender: jid(sender),
        is_from_me: from_me,
        is_group: chat.ends_with("@g.us"),
        ..MessageSource::default()
    };
    info.id = "outer".into();
    info.push_name = "Asha".into();
    info.timestamp = chrono::DateTime::from_timestamp_millis(5_000).unwrap();
    info
}

fn inbound(message: wa::Message, info: MessageInfo, ephemeral: Option<u32>) -> InboundMessage {
    let mut m = InboundMessage::builder()
        .message(Arc::new(message))
        .info(Arc::new(info))
        .build();
    m.ephemeral_expiration = ephemeral;
    m
}

fn map(message: wa::Message, info: MessageInfo) -> SessionInput {
    map_inbound(&work(), &inbound(message, info, None), BatchOrigin::Live)
}

fn text(body: &str) -> wa::Message {
    let mut m = wa::Message::default();
    m.conversation = Some(body.to_owned());
    m
}

fn protocol(
    kind: wa::message::protocol_message::Type,
    target: &str,
    from_me: bool,
    participant: Option<&str>,
    remote: Option<&str>,
) -> wa::message::ProtocolMessage {
    let mut key = wa::MessageKey::default();
    key.id = Some(target.to_owned());
    key.from_me = Some(from_me);
    key.participant = participant.map(str::to_owned);
    key.remote_jid = remote.map(str::to_owned);
    let mut p = wa::message::ProtocolMessage::default();
    p.r#type = Some(kind);
    p.key = MessageField::some(key);
    p
}

fn with_protocol(p: wa::message::ProtocolMessage) -> wa::Message {
    let mut m = wa::Message::default();
    m.protocol_message = MessageField::some(p);
    m
}

fn revoke_msg(from_me: bool, participant: Option<&str>, remote: Option<&str>) -> wa::Message {
    with_protocol(protocol(
        wa::message::protocol_message::Type::REVOKE,
        "target",
        from_me,
        participant,
        remote,
    ))
}

fn edit_msg(from_me: bool, body: &str) -> wa::Message {
    let mut p = protocol(
        wa::message::protocol_message::Type::MESSAGE_EDIT,
        "target",
        from_me,
        None,
        None,
    );
    p.edited_message = MessageField::some(text(body));
    with_protocol(p)
}

fn message(input: SessionInput) -> wa_domain::IncomingMessage {
    match input {
        SessionInput::Message(m) => m,
        other => panic!("expected a message, got {other:?}"),
    }
}

#[test]
fn text_maps_to_message() {
    let mut i = info(PEER, PEER, false);
    i.source.sender_alt = Some(jid(PEER_LID));
    let m = message(map(text("héllo"), i));
    assert_eq!(m.kind, MessageKind::Text);
    assert_eq!(m.text.as_deref(), Some("héllo"));
    assert_eq!(m.sender_alt.as_deref(), Some(PEER_LID));
    assert_eq!(m.chat_alt.as_deref(), Some(PEER_LID));
    assert_eq!(m.ts_ms, 5_000);
    assert_eq!(m.origin, Origin::Live);
    assert_eq!(m.display_name.as_deref(), Some("Asha"));
}

#[test]
fn own_phone_text_is_kept() {
    let mut i = info(PEER, ME, true);
    i.source.recipient_alt = Some(jid(PEER_LID));
    let m = message(map(text("from my phone"), i));
    assert!(m.from_me);
    assert_eq!(m.chat, PEER);
    assert_eq!(m.chat_alt.as_deref(), Some(PEER_LID));
}

#[test]
fn group_chat_has_no_chat_alt() {
    let mut i = info(GROUP, MEMBER, false);
    i.source.sender_alt = Some(jid(PEER_LID));
    let m = message(map(text("hi"), i));
    assert!(m.is_group);
    assert_eq!(m.chat_alt, None);
    assert_eq!(m.sender_alt.as_deref(), Some(PEER_LID));
}

#[test]
fn unknown_content_becomes_other() {
    let m = message(map(wa::Message::default(), info(PEER, PEER, false)));
    assert_eq!(m.kind, MessageKind::Other);
    assert_eq!(m.text, None);
}

#[test]
fn offline_origin_is_preserved() {
    let m = message(map_inbound(
        &work(),
        &inbound(text("x"), info(PEER, PEER, false), None),
        BatchOrigin::OfflineDrain,
    ));
    assert_eq!(m.origin, Origin::Offline);
}

#[test]
fn protocol_revoke_by_author_maps_to_mutation() {
    let got = map(revoke_msg(true, None, None), info(PEER, PEER, false));
    match got {
        SessionInput::Mutation(Mutation::Revoke {
            chat,
            sender,
            target_id,
            ..
        }) => {
            assert_eq!((chat.as_str(), sender.as_str()), (PEER, PEER));
            assert_eq!(target_id, "target");
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn forged_revoke_of_someone_elses_message_is_ignored() {
    let mut i = info(GROUP, MEMBER, false);
    i.edit = EditAttribute::Empty;
    let got = map(revoke_msg(false, Some(ADMIN), Some(GROUP)), i);
    assert!(matches!(got, SessionInput::Ignored));
}

#[test]
fn group_admin_revoke_targets_original_author() {
    let mut i = info(GROUP, ADMIN, false);
    i.edit = EditAttribute::AdminRevoke;
    match map(revoke_msg(false, Some(MEMBER), Some(GROUP)), i) {
        SessionInput::Mutation(Mutation::Revoke { sender, .. }) => assert_eq!(sender, MEMBER),
        other => panic!("{other:?}"),
    }
}

#[test]
fn admin_revoke_outside_a_group_is_ignored() {
    let mut i = info(PEER, PEER, false);
    i.edit = EditAttribute::AdminRevoke;
    assert!(matches!(
        map(revoke_msg(false, Some(MEMBER), None), i),
        SessionInput::Ignored
    ));
}

#[test]
fn group_revoke_for_another_chat_is_ignored() {
    let got = map(
        revoke_msg(true, None, Some("120363999999@g.us")),
        info(GROUP, MEMBER, false),
    );
    assert!(matches!(got, SessionInput::Ignored));
}

#[test]
fn protocol_edit_maps_to_mutation() {
    match map(edit_msg(true, "new text"), info(PEER, PEER, false)) {
        SessionInput::Mutation(Mutation::Edit {
            sender,
            target_id,
            text,
            ..
        }) => {
            assert_eq!(sender, PEER);
            assert_eq!(target_id, "target");
            assert_eq!(text, "new text");
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn forged_edit_is_ignored() {
    assert!(matches!(
        map(edit_msg(false, "forged"), info(PEER, PEER, false)),
        SessionInput::Ignored
    ));
}

#[test]
fn view_once_never_carries_content() {
    let mut image = wa::message::ImageMessage::default();
    image.caption = Some("secret caption".to_owned());
    image.view_once = Some(true);
    image.mimetype = Some("image/jpeg".to_owned());
    let mut msg = wa::Message::default();
    msg.image_message = MessageField::some(image);
    let m = message(map(msg, info(PEER, PEER, false)));
    assert_eq!(m.kind, MessageKind::ViewOnce);
    assert_eq!(m.text, None);
    assert!(m.media.is_none());
}

#[test]
fn empty_own_device_protocol_message_is_ignored() {
    let p = protocol(
        wa::message::protocol_message::Type::AppStateSyncKeyShare,
        "x",
        true,
        None,
        None,
    );
    assert!(matches!(
        map(with_protocol(p), info(PEER, ME, true)),
        SessionInput::Ignored
    ));
}

#[test]
fn ephemeral_setting_maps_to_chat_timer() {
    let mut p = protocol(
        wa::message::protocol_message::Type::EphemeralSetting,
        "x",
        true,
        None,
        None,
    );
    p.ephemeral_expiration = Some(86_400);
    match map(with_protocol(p), info(PEER, PEER, false)) {
        SessionInput::Mutation(Mutation::ChatTimer { chat, secs, .. }) => {
            assert_eq!(chat, PEER);
            assert_eq!(secs, Some(86_400));
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn ephemeral_timer_is_preserved() {
    let m = message(map_inbound(
        &work(),
        &inbound(text("x"), info(PEER, PEER, false), Some(604_800)),
        BatchOrigin::Live,
    ));
    assert_eq!(m.ephemeral_secs, Some(604_800));
}

#[test]
fn media_maps_mime_size_and_reference() {
    let mut doc = wa::message::DocumentMessage::default();
    doc.mimetype = Some("application/pdf".to_owned());
    doc.file_length = Some(1234);
    doc.caption = Some("report".to_owned());
    doc.media_key = Some(vec![7; 32]);
    let mut msg = wa::Message::default();
    msg.document_message = MessageField::some(doc);
    let m = message(map(msg, info(PEER, PEER, false)));
    assert_eq!(m.kind, MessageKind::Document);
    assert_eq!(m.text.as_deref(), Some("report"));
    let media = m.media.unwrap();
    assert_eq!((media.mime.as_str(), media.size), ("application/pdf", 1234));
    assert!(!media.media_ref.is_empty());
}

#[test]
fn status_and_newsletter_are_ignored() {
    for chat in ["status@broadcast", "120363000000@newsletter"] {
        assert!(matches!(
            map(text("x"), info(chat, PEER, false)),
            SessionInput::Ignored
        ));
    }
}

#[test]
fn undecryptable_maps_to_placeholder() {
    let m = message(map_undecryptable(&work(), &info(PEER, PEER, false)));
    assert_eq!(m.kind, MessageKind::Undecryptable);
    assert_eq!(m.text, None);
}

fn history_message(
    id: &str,
    from_me: bool,
    participant: Option<&str>,
    message: wa::Message,
) -> wa::HistorySyncMsg {
    let mut key = wa::MessageKey::default();
    key.id = Some(id.to_owned());
    key.from_me = Some(from_me);
    let mut web = wa::WebMessageInfo::default();
    web.key = MessageField::some(key);
    web.message = MessageField::some(message);
    web.message_timestamp = Some(5);
    web.participant = participant.map(str::to_owned);
    let mut item = wa::HistorySyncMsg::default();
    item.message = MessageField::some(web);
    item
}

fn own() -> OwnIdentity {
    OwnIdentity {
        pn: Some(ME.to_owned()),
        lid: Some("111@lid".to_owned()),
    }
}

#[test]
fn history_conversation_maps_to_history_origin() {
    let mut conv = wa::Conversation::default();
    conv.id = PEER.to_owned();
    conv.messages = vec![
        history_message("a", false, None, text("one")),
        history_message("b", true, None, text("two")),
    ];
    let out = map_history(&work(), &own(), &conv);
    assert_eq!(out.len(), 2);
    let first = message(out[0].clone());
    let second = message(out[1].clone());
    assert_eq!(
        (first.origin, first.sender.as_str()),
        (Origin::History, PEER)
    );
    assert_eq!(first.ts_ms, 5_000);
    assert_eq!((second.sender.as_str(), second.from_me), (ME, true));
}

#[test]
fn history_group_uses_participant() {
    let mut conv = wa::Conversation::default();
    conv.id = GROUP.to_owned();
    conv.messages = vec![
        history_message("a", false, Some(MEMBER), text("one")),
        history_message("b", false, None, text("no author")),
    ];
    let out = map_history(&work(), &own(), &conv);
    assert_eq!(out.len(), 1);
    assert_eq!(message(out[0].clone()).sender, MEMBER);
}

#[test]
fn history_view_once_has_no_content() {
    let mut image = wa::message::ImageMessage::default();
    image.caption = Some("secret".to_owned());
    image.view_once = Some(true);
    let mut msg = wa::Message::default();
    msg.image_message = MessageField::some(image);
    let mut conv = wa::Conversation::default();
    conv.id = PEER.to_owned();
    conv.messages = vec![history_message("a", false, None, msg)];
    let m = message(map_history(&work(), &own(), &conv).remove(0));
    assert_eq!(m.kind, MessageKind::ViewOnce);
    assert_eq!(m.text, None);
    assert!(m.media.is_none());
}

#[test]
fn media_reference_keeps_only_download_fields() {
    use whatsapp_rust::buffa::Message as _;
    let mut quoted = wa::ContextInfo::default();
    quoted.stanza_id = Some("earlier".to_owned());
    quoted.quoted_message = MessageField::some(text("quoted secret"));
    let mut image = wa::message::ImageMessage::default();
    image.caption = Some("old caption".to_owned());
    image.jpeg_thumbnail = Some(vec![9; 16]);
    image.context_info = MessageField::some(quoted);
    image.mimetype = Some("image/jpeg".to_owned());
    image.file_length = Some(42);
    image.direct_path = Some("/path".to_owned());
    image.url = Some("https://example.invalid/m".to_owned());
    image.media_key = Some(vec![1; 32]);
    image.file_sha256 = Some(vec![2; 32]);
    image.file_enc_sha256 = Some(vec![3; 32]);
    let mut msg = wa::Message::default();
    msg.image_message = MessageField::some(image);
    let m = message(map(msg, info(PEER, PEER, false)));
    assert_eq!(m.quoted_id.as_deref(), Some("earlier"));
    let media = m.media.unwrap();
    let stored = wa::Message::decode_from_slice(&media.media_ref).unwrap();
    let kept = stored.image_message.as_option().unwrap();
    assert_eq!(kept.caption, None);
    assert_eq!(kept.jpeg_thumbnail, None);
    assert!(!kept.context_info.is_set());
    assert_eq!(kept.direct_path.as_deref(), Some("/path"));
    assert_eq!(kept.media_key.as_deref(), Some(&[1u8; 32][..]));
    assert_eq!(kept.file_sha256.as_deref(), Some(&[2u8; 32][..]));
    assert_eq!(kept.file_enc_sha256.as_deref(), Some(&[3u8; 32][..]));
    assert_eq!(kept.file_length, Some(42));
    let raw = String::from_utf8_lossy(&media.media_ref);
    assert!(!raw.contains("quoted secret") && !raw.contains("old caption"));
}

#[test]
fn every_media_type_strips_its_caption() {
    use whatsapp_rust::buffa::Message as _;
    let mut video = wa::message::VideoMessage::default();
    video.caption = Some("secret".to_owned());
    video.media_key = Some(vec![1; 32]);
    let mut doc = wa::message::DocumentMessage::default();
    doc.caption = Some("secret".to_owned());
    doc.file_name = Some("secret.pdf".to_owned());
    doc.media_key = Some(vec![1; 32]);
    let mut with_video = wa::Message::default();
    with_video.video_message = MessageField::some(video);
    let mut with_doc = wa::Message::default();
    with_doc.document_message = MessageField::some(doc);
    for msg in [with_video, with_doc] {
        let media = message(map(msg, info(PEER, PEER, false))).media.unwrap();
        assert!(!String::from_utf8_lossy(&media.media_ref).contains("secret"));
        assert!(wa::Message::decode_from_slice(&media.media_ref).is_ok());
    }
}

#[test]
fn group_ephemeral_setting_is_ignored() {
    let mut p = protocol(
        wa::message::protocol_message::Type::EphemeralSetting,
        "x",
        true,
        None,
        None,
    );
    p.ephemeral_expiration = Some(86_400);
    assert!(matches!(
        map(with_protocol(p), info(GROUP, MEMBER, false)),
        SessionInput::Ignored
    ));
}

#[test]
fn admin_revoke_is_held_for_verification() {
    let mut admin = info(GROUP, ADMIN, false);
    admin.edit = EditAttribute::AdminRevoke;
    let held = inbound(revoke_msg(false, Some(MEMBER), Some(GROUP)), admin, None);
    assert!(wa_session::real::is_admin_revoke(&held));
    let own = inbound(
        revoke_msg(true, None, Some(GROUP)),
        info(GROUP, MEMBER, false),
        None,
    );
    assert!(!wa_session::real::is_admin_revoke(&own));
    let plain = inbound(text("hi"), info(GROUP, MEMBER, false), None);
    assert!(!wa_session::real::is_admin_revoke(&plain));
}

#[test]
fn history_group_name_is_recorded_as_untrusted_name() {
    let mut conv = wa::Conversation::default();
    conv.id = GROUP.to_owned();
    conv.name = Some("Project Falcon".to_owned());
    conv.messages = vec![history_message("a", false, Some(MEMBER), text("one"))];
    let out = map_history(&work(), &own(), &conv);
    assert_eq!(out.len(), 2);
    match &out[0] {
        SessionInput::Mutation(Mutation::ChatName { chat, name, .. }) => {
            assert_eq!((chat.as_str(), name.as_str()), (GROUP, "Project Falcon"));
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn direct_chat_history_records_no_chat_name() {
    let mut conv = wa::Conversation::default();
    conv.id = PEER.to_owned();
    conv.name = Some("Asha".to_owned());
    assert!(map_history(&work(), &own(), &conv).is_empty());
}
